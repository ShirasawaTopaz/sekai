#!/usr/bin/env node
/**
 * scripts/smoke.mjs — plugins/sekai-dsh 的无 Rust 冒烟。
 *
 * 不需要真实二进制：
 * - 用 node 写一个假 serve（按冻结的 JSONL 协议 v1 回放 ready/link_state/
 *   worker_online 通知与 link/workers/tool_call/task/policy.get/policy.set/
 *   status/shutdown 响应），验证 router 侧桥接（JsonlProcess 分帧、请求-
 *   响应、通知、丢弃告警、超时、本地中止、dispose、崩溃重启、autoLink
 *   重放、四个 sekai_* 工具、错误信封、schema 卫生）；另覆盖 link 响应的
 *   `addr` 兼容读取与「serve 不补发 link_state 时 status 轮询兜底」的
 *   幂等行为（B11）；
 * - 用一个假 worker 脚本（打印阶段化 stderr 后退出/长驻）验证 worker 侧
 *   的生命周期与状态工具（重启退避、环形 stderr、spawn 失败告警）；
 * - 用假 worker 的成功连接 / jump 切换行 + 临时状态文件验证 autoConnect
 *   开关与「上次连接的 Router」持久化：DSH 启动自动连上次地址、关闭开关时
 *   不自动连接、sekai_worker_connect/disconnect 手动启停与目标切换、无效
 *   地址信封、跨插件实例复用；
 * - 用一个假 prompt worker（stdout 发 prompt JSONL 请求行、stdin 收到的行
 *   回显到 stderr）+ 假 ingress（node net server 回放 prompt 响应）验证
 *   dsh 通道的 prompt 中转：成功回投、并发独立连接、不可达/超时错误信封、
 *   llm:'off' 不转发、dispose 清理；
 * - 用假 dsh 桥 worker + 直接驱动桥单元验证 worker→DSH 工具桥：dshTools
 *   配置默认值与归一化、spawn 的 --dsh-tools、dsh_tool/dsh_tools/dsh_cancel
 *   解析、allowlist/deny/硬拒绝、成功与 is_error 信封、bridge agent 懒创建
 *   与降级重试、超时/取消/串行化/清理、maxResponseBytes 截断、llm:'off' 仍处理；
 * - 覆盖二进制零配置解析顺序（config > env > $DSH_HOME/sekai/bin >
 *   仓库 target/release > PATH）：全部候选用注入的 env/home/moduleUrl/
 *   exists 构造，不依赖本机真实 exe，CI Linux 亦可跑。
 *
 * 全部断言通过 exit 0；任何失败 exit 1。
 */
import { strict as assert } from 'node:assert'
import { realpathSync } from 'node:fs'
import { mkdir, mkdtemp, readFile, rename, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import net from 'node:net'
import readline from 'node:readline'
import {
  dshBinDir,
  JsonlError,
  JsonlProcess,
  RESTART_BACKOFF_INITIAL_MS,
  RingBuffer,
  nextBackoffMs,
  repoLocalBin,
  repoRootFromModule,
  resolveBin,
  resolveDshHome,
} from '../lib/shared.js'
import { resolveRouterConfig, SekaiRouterPlugin } from '../lib/router.js'
import {
  DSH_TOOLS_DEFAULTS,
  SekaiWorkerPlugin,
  defaultWorkerStateFile,
  lastRouterFromState,
  parseConnectedLine,
  parseDshToolRequest,
  parsePromptRequest,
  parseReachedRouterLine,
  parseSwitchLine,
  readWorkerState,
  resolveWorkerConfig,
  splitHostPort,
  withLastRouter,
} from '../lib/worker.js'

// ---------------------------------------------------------------------------
// 假进程脚本（写入临时目录后以 node 运行）
// ---------------------------------------------------------------------------

/** 假 serve：按 JSONL 协议 v1 回放。注意保持无反引号/无 ${ }。 */
const FAKE_SERVE = `
import readline from 'node:readline'
const write = (obj) => process.stdout.write(JSON.stringify(obj) + '\\n')
const legacy = process.env.FAKE_LEGACY_ROUTER === '1'
const exactMismatch = process.env.FAKE_ROUTER_POLICY_MISMATCH
const args = process.argv.slice(2)
const exact = args.flatMap((arg, i) => arg === '--allow-task' ? [args[i + 1]] : [])
if (legacy && exact.length > 0) {
  console.error('unknown argument --allow-task')
  process.exit(2)
}
const allowAll = args.includes('--allow-tasks')
if (allowAll && exact.length > 0) process.exit(2)
let policy = { allow_write: false, allow_tasks: allowAll, allow_admin: false, worker_filter: null }
if (!legacy && exactMismatch !== 'startup') policy.allowed_tasks = [...new Set(exact)].sort()
const policyUpdates = []
let linked = false
let linkDesc = ''
write({ event: 'ready' })
process.stdout.write('this-line-is-not-json' + '\\n') // 客户端必须丢弃并告警
write({ event: 'bogus_event' })    // 未知名通知：router 侧应告警不崩
const rl = readline.createInterface({ input: process.stdin })
rl.on('line', (line) => {
  let msg = null
  try { msg = JSON.parse(line) } catch { return }
  if (!msg || typeof msg !== 'object' || typeof msg.method !== 'string') return
  const id = msg.id
  const params = msg.params ?? {}
  if (msg.method === 'link') {
    linked = true
    const requested = params.listen_addr ?? 'dynamic'
    // serve 返回的实际地址字段是 addr。用 :0 请求模拟系统分配的动态端口，
    // 验证插件优先读 addr 而不是请求参数 listen_addr。
    const actual = requested === '127.0.0.1:0' ? '127.0.0.1:41234' : requested
    linkDesc = (params.mode ?? 'tcp') + ' ' + actual
    write({ id, ok: true, result: { mode: params.mode ?? 'tcp', addr: actual, listen_addr: requested, linked: true } })
    setTimeout(() => write({ event: 'link_state', desc: linkDesc, ready: true }), 10)
    setTimeout(() => write({ event: 'worker_online', worker_id: 'pc-worker', worker: { worker_id: 'pc-worker', online: true } }), 20)
    return
  }
  if (msg.method === 'link_off') {
    linked = false
    write({ id, ok: true, result: { linked: false } })
    write({ event: 'link_state', desc: '', ready: false })
    return
  }
  if (msg.method === 'test_drop') {
    // 模拟 TCP 对端断开但 serve 不发 link_state：插件用 status 探测兜底（B11）。
    linked = false
    linkDesc = ''
    write({ id, ok: true, result: { dropped: true } })
    return
  }
  if (msg.method === 'workers') {
    if (!linked) { write({ id, ok: false, error: { code: 'link_error', message: 'not linked' } }); return }
    write({ id, ok: true, result: { count: 1, workers: [
      { worker_id: 'pc-worker', online: true, boot_id: 1, firmware: 'fake-1.0.0', uptime_ms: 42, unix_ms: 0,
        tools: ['sekai.info', 'gpio.info', 'gpio.check', 'gpio.read', 'gpio.write'], tasks: ['blink'], workers: [], active_tasks: [] },
    ] } })
    return
  }
  if (msg.method === 'tool_call' || msg.method === 'task') {
    if (!linked) { write({ id, ok: false, error: { code: 'link_error', message: 'not linked' } }); return }
    const name = msg.method === 'tool_call' ? params.tool : params.task
    const wantsWrite = name === 'gpio.write' || name === 'gpio.config'
    const taskDenied = msg.method === 'task' && !policy.allow_tasks && !policy.allowed_tasks?.includes(name)
    if ((wantsWrite && !policy.allow_write) || taskDenied) {
      write({ id, ok: true, result: { ok: false, worker_id: params.worker_id,
        kind: msg.method === 'tool_call' ? 'tool' : 'task', name, cmd_id: 1, elapsed_ms: 3,
        payload: '', encoding: 'utf8',
        error: { code: 'policy_denied', message: name + ' not allowed by policy', retryable: true } } })
      return
    }
    write({ id, ok: true, result: { ok: true, worker_id: params.worker_id,
      kind: msg.method === 'tool_call' ? 'tool' : 'task', name, cmd_id: 7, elapsed_ms: 12,
      payload: 'echo:' + (params.args ?? ''), encoding: 'utf8' } })
    return
  }
  if (msg.method === 'policy.get') {
    const reply = () => write({ id, ok: true, result: { ...policy } })
    if (exactMismatch === 'startup') setTimeout(reply, 100)
    else reply()
    return
  }
  if (msg.method === 'policy.set') {
    const hasList = 'allowed_tasks' in params
    if (hasList && exactMismatch === 'replay') {
      setTimeout(() => write({ id, ok: true, result: { ...policy, allow_tasks: true, allowed_tasks: [] } }), 100)
      return
    }
    if ((hasList && legacy) || (params.allow_tasks === true && params.allowed_tasks?.length > 0)) {
      write({ id, ok: false, error: { code: 'invalid_arguments', message: 'invalid Task policy' } })
      return
    }
    policyUpdates.push(params)
    if (typeof params.allow_write === 'boolean') policy.allow_write = params.allow_write
    if (typeof params.allow_tasks === 'boolean' || hasList) {
      policy.allow_tasks = params.allow_tasks === true
      if (!legacy) policy.allowed_tasks = hasList ? [...new Set(params.allowed_tasks)].sort() : []
    }
    if (typeof params.allow_admin === 'boolean') policy.allow_admin = params.allow_admin
    if ('worker_filter' in params) policy.worker_filter = params.worker_filter ?? null
    write({ id, ok: true, result: { ...policy } })
    return
  }
  if (msg.method === 'test_policy_updates') {
    write({ id, ok: true, result: { updates: policyUpdates } })
    return
  }
  if (msg.method === 'status') {
    write({ id, ok: true, result: { ready: linked, mode: 'tcp', link: linked ? linkDesc : '',
      workers: linked ? 1 : 0, policy: 'write=' + (policy.allow_write ? 'allow' : 'deny'),
      version: 'fake-serve-0.1.0', pid: process.pid } })
    return
  }
  if (msg.method === 'slow') return // 永不回应：验证超时/本地中止
  if (msg.method === 'shutdown') {
    write({ id, ok: true, result: { bye: true } })
    setTimeout(() => process.exit(0), 15)
    return
  }
  write({ id, ok: false, error: { code: 'unknown_method', message: 'unknown method: ' + msg.method } })
})
`

/** 假 worker：阶段化中文 stderr 进度行；按环境变量决定寿命/长驻。 */
const FAKE_WORKER = `
const lifetime = Number(process.env.FAKE_WORKER_LIFETIME_MS ?? 250)
const exitCode = Number(process.env.FAKE_WORKER_EXIT ?? 0)
process.stderr.write('[worker] 阶段1：连接路由器 ' + (process.argv[2] ?? '') + '\\n')
const reached = process.env.FAKE_WORKER_REACHED
if (reached) process.stderr.write('sekai-worker: TCP 已连接 ' + reached + '\\n')
const switched = process.env.FAKE_WORKER_SWITCHED
if (switched) process.stderr.write('sekai-worker: 切换到新端点 ' + switched + '\\n')
setTimeout(() => process.stderr.write('[worker] 阶段2：注册工具 pc.*\\n'), Math.floor(lifetime / 3))
setTimeout(() => process.stderr.write('[worker] 阶段3：进入命令循环\\n'), Math.floor((lifetime * 2) / 3))
setTimeout(() => process.exit(exitCode), lifetime)
if (process.env.FAKE_WORKER_HOLD === '1') setInterval(() => {}, 1000)
// stdout 保持静默（真实 worker connect 模式下 stdout 只承载 prompt JSONL）
`

/**
 * 假 prompt worker：启动即向 stdout 发 prompt 请求行（dsh 通道下插件应
 * 中转），stdin 收到的每一行回显到 stderr（前缀 [prompt-worker] stdin:）
 * 供断言响应确实回投。注意保持无反引号/无 ${ }。
 */
const FAKE_WORKER_PROMPT = `
import readline from 'node:readline'
const ids = String(process.env.FAKE_PROMPT_IDS ?? '7').split(',').map((s) => Number(s.trim())).filter((n) => Number.isInteger(n))
const emit = () => {
  for (const id of ids) process.stdout.write(JSON.stringify({ id, method: 'prompt', params: { text: 'hello-' + id } }) + '\\n')
}
const delay = Number(process.env.FAKE_PROMPT_DELAY_MS ?? 0)
if (delay > 0) setTimeout(emit, delay)
else emit()
const rl = readline.createInterface({ input: process.stdin })
rl.on('line', (line) => process.stderr.write('[prompt-worker] stdin:' + line + '\\n'))
setInterval(() => {}, 1000)
`

/**
 * 假 dsh 工具桥 worker：按 FAKE_DSH_LINES 发 JSONL 请求行（dsh_tools /
 * dsh_tool / dsh_cancel），stdin 收到的回包行回显到 stderr（前缀
 * [dsh-worker] stdin:）供断言。注意保持无反引号/无 ${ }。
 */
const FAKE_WORKER_DSH = `
import readline from 'node:readline'
const lines = JSON.parse(process.env.FAKE_DSH_LINES ?? '[]')
const emit = () => {
  for (const line of lines) console.log(JSON.stringify(line))
}
const delay = Number(process.env.FAKE_DSH_DELAY_MS ?? 0)
if (delay > 0) setTimeout(emit, delay)
else emit()
const rl = readline.createInterface({ input: process.stdin })
rl.on('line', (line) => console.error('[dsh-worker] stdin:' + line))
setInterval(() => {}, 1000)
`

// ---------------------------------------------------------------------------
// 微型测试架
// ---------------------------------------------------------------------------

const tests = []
function test(name, fn) {
  tests.push({ name, fn })
}

async function waitFor(predicate, { timeoutMs = 10000, label = 'condition' } = {}) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const value = predicate()
    if (value) return value
    if (Date.now() > deadline) throw new Error(`timeout waiting for ${label}`)
    await new Promise((resolve) => setTimeout(resolve, 25))
  }
}

/** 在 127.0.0.1 上监听临时端口，resolve 端口号。 */
function listen(server) {
  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => resolve(server.address().port))
  })
}

/** 关停 net server：先断存量连接再 close，1s 兜底保证绝不悬挂。 */
function closeServer(server) {
  return new Promise((resolve) => {
    let settled = false
    const done = () => {
      if (settled) return
      settled = true
      resolve()
    }
    try {
      server.close(done)
      server.closeAllConnections?.()
    } catch {
      // 已关闭。
    }
    setTimeout(done, 1000).unref?.()
  })
}

/**
 * 假 prompt ingress：TCP JSONL，请求一行回一行响应。prompt 立即应答
 * （id 见 delayForId 延迟），ping 回 {"pong":true}；记录全部请求行与连接数。
 */
function createFakeIngress(delayForId = () => 0) {
  const requests = []
  const connections = []
  const server = net.createServer((socket) => {
    connections.push(socket)
    const lines = readline.createInterface({ input: socket })
    // 客户端异常断开时 readline 可能把 socket 错误转发成 Interface 'error'。
    lines.on('error', () => {})
    lines.on('line', (line) => {
      const text = line.trim()
      if (!text) return
      requests.push(text)
      let msg = null
      try { msg = JSON.parse(text) } catch { return }
      if (msg === null || typeof msg !== 'object') return
      if (msg.method === 'ping') {
        socket.write('{"pong":true}\n')
        return
      }
      if (msg.method === 'prompt' && Number.isInteger(msg.id)) {
        const respond = () => socket.write(`${JSON.stringify({
          id: msg.id,
          ok: true,
          result: {
            answer: `pong:${msg.params?.text ?? ''}`,
            status: 'completed',
            steps: 2,
            usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
          },
        })}\n`)
        const delay = delayForId(msg.id)
        if (delay > 0) setTimeout(respond, delay)
        else respond()
      }
    })
  })
  return { server, requests, connections }
}

/** 默认的 DSH 工具清单：桥测试用（默认 allowlist 只读 read/glob/grep）。 */
const FAKE_DSH_TOOL_DEFINITIONS = Object.freeze([
  { name: 'read', description: 'Read a file from disk.' },
  { name: 'glob', description: 'Find files by path pattern.' },
  { name: 'grep', description: 'Search file contents.' },
  { name: 'shell', description: 'Run a shell command.' },
  { name: 'run_code', description: 'Execute arbitrary code.' },
  { name: 'sekai_worker_status', description: 'Fake worker plugin status tool.' },
])

/**
 * 模拟 Cordis 宿主：logger、tools 注册表（register / definitions /
 * execute）、agents 服务（create / list）与延迟执行的 effect 生成器。
 *
 * toolsService.definitionsImpl / toolsService.executeImpl 与
 * agents.createImpl 可注入假实现（桥测试用）：未注入时给出伪造的 DSH
 * 工具清单、成功的 execute 结果和可 dispose 的假 agent 句柄。
 */
function createFakeHost(root) {
  const tools = new Map()
  const disposers = []
  const entries = []
  const logger = {
    info: (m) => entries.push(['info', String(m)]),
    warn: (m) => entries.push(['warn', String(m)]),
    error: (m) => entries.push(['error', String(m)]),
  }
  const generators = []
  const agents = {
    created: [],
    disposed: [],
    listValue: [],
    createImpl: null,
  }
  agents.create = async (options) => {
    agents.created.push(options)
    if (typeof agents.createImpl === 'function') return agents.createImpl(options, agents)
    const agent = { id: options.sessionId, session: { header: { ...(options.meta ?? {}) } } }
    return { agent, dispose: async () => { agents.disposed.push(agent) } }
  }
  agents.list = () => agents.listValue
  const toolsService = {
    lastExecute: null,
    definitionsImpl: null,
    executeImpl: null,
    register(def) {
      if (tools.has(def.name)) throw new Error('duplicate tool: ' + def.name)
      tools.set(def.name, def)
      return () => tools.delete(def.name)
    },
    definitions() {
      if (typeof toolsService.definitionsImpl === 'function') return toolsService.definitionsImpl()
      return FAKE_DSH_TOOL_DEFINITIONS.map((definition) => ({ ...definition }))
    },
    async execute(input) {
      toolsService.lastExecute = input
      if (typeof toolsService.executeImpl === 'function') return toolsService.executeImpl(input)
      const call = input?.calls?.[0] ?? {}
      return {
        results: [{
          callId: call.id,
          result: { content: [{ type: 'text', text: 'executed ' + call.name }], value: { ok: true, name: call.name } },
        }],
        additionalContexts: [],
        concluded: false,
      }
    },
  }
  const ctx = {
    root,
    logger,
    get(name) {
      if (name === 'tools') return toolsService
      if (name === 'agents') return agents
      return undefined
    },
    effect(generator) {
      generators.push(generator)
    },
  }
  return {
    ctx,
    tools,
    toolsService,
    agents,
    entries,
    logger,
    /** 逐个执行收集到的 effect 生成器（收集 yield 的清理函数）。 */
    start() {
      for (const generator of generators) {
        const it = generator()
        for (;;) {
          const next = it.next()
          if (next.done) break
          if (typeof next.value === 'function') disposers.push(next.value)
        }
      }
    },
    teardown() {
      const cleanup = disposers.splice(0).reverse().map((dispose) => dispose())
      generators.length = 0
      return Promise.all(cleanup)
    },
  }
}

/** 宿主 JSON Schema 卫生检查：无 type 数组，required ⊆ properties。 */
function assertSchemaHygiene(schema, path) {
  assert.ok(schema !== null && typeof schema === 'object', `${path}: schema node must be an object`)
  if ('type' in schema) {
    assert.equal(typeof schema.type, 'string', `${path}.type must be a single string (type arrays are rejected by the host)`)
  }
  if (schema.properties !== undefined) {
    for (const [name, child] of Object.entries(schema.properties)) {
      assertSchemaHygiene(child, `${path}.properties.${name}`)
    }
  }
  if (schema.items !== undefined) assertSchemaHygiene(schema.items, `${path}.items`)
  if (schema.additionalProperties !== undefined && schema.additionalProperties !== null && typeof schema.additionalProperties === 'object') {
    assertSchemaHygiene(schema.additionalProperties, `${path}.additionalProperties`)
  }
  if (Array.isArray(schema.required)) {
    const names = Object.keys(schema.properties ?? {})
    for (const key of schema.required) {
      assert.ok(names.includes(key), `${path}: required key "${key}" must appear in properties`)
    }
  }
}

function assertToolDefinition(def) {
  assert.equal(typeof def.name, 'string', 'tool name')
  assert.equal(typeof def.description, 'string', 'tool description')
  assert.equal(def.parameters.additionalProperties, false, `${def.name}: parameters.additionalProperties must be false`)
  assertSchemaHygiene(def.parameters, `${def.name}.parameters`)
  assert.ok(def.output && typeof def.output.schema === 'object', `${def.name}: output.schema`)
  assert.equal(typeof def.output.render, 'function', `${def.name}: output.render`)
  assertSchemaHygiene(def.output.schema, `${def.name}.output.schema`)
  assert.equal(typeof def.execute, 'function', `${def.name}: execute`)
}

// ---------------------------------------------------------------------------
// 测试定义
// ---------------------------------------------------------------------------

test('RingBuffer：超容量丢最旧，顺序保持', () => {
  const ring = new RingBuffer(3)
  for (const item of ['a', 'b', 'c', 'd', 'e']) ring.push(item)
  assert.deepEqual(ring.toArray(), ['c', 'd', 'e'])
  ring.clear()
  assert.deepEqual(ring.toArray(), [])
})

test('nextBackoffMs：翻倍且封顶', () => {
  assert.equal(nextBackoffMs(500, 30000), 1000)
  assert.equal(nextBackoffMs(20000, 30000), 30000)
  assert.equal(nextBackoffMs(30000, 30000), 30000)
  assert.equal(RESTART_BACKOFF_INITIAL_MS, 500)
})

test('resolveBin：config 显式 > 环境变量 > 默认(PATH)', () => {
  const envKey = 'SEKAI_SMOKE_BIN'
  const saved = process.env[envKey]
  // 注入 exists=()=>false：本机 target/release 恰好有真实 exe 时也不能命中
  // 自动发现，这里只验证「无显式来源时回落到 PATH 默认名」的旧契约。
  const noDiscovery = { exists: () => false }
  try {
    delete process.env[envKey]
    assert.equal(resolveBin('/abs/sekai-router.exe', envKey, 'sekai-router', noDiscovery), '/abs/sekai-router.exe')
    assert.equal(resolveBin('sekai-router', envKey, 'sekai-router', noDiscovery), 'sekai-router')
    process.env[envKey] = '/from-env/sekai-router.exe'
    assert.equal(resolveBin('sekai-router', envKey, 'sekai-router', noDiscovery), '/from-env/sekai-router.exe')
    assert.equal(resolveBin('/abs/sekai-router.exe', envKey, 'sekai-router', noDiscovery), '/abs/sekai-router.exe')
    // 显式注入空 env + exists=false：PATH 兜底（离线，不受本机环境影响）。
    assert.equal(
      resolveBin('sekai-router', envKey, 'sekai-router', { exists: () => false, env: {} }),
      'sekai-router',
    )
  } finally {
    if (saved === undefined) delete process.env[envKey]
    else process.env[envKey] = saved
  }
})

test('resolveDshHome：DSH_HOME > ~/.dsh，worker 状态文件复用同一解析', () => {
  assert.equal(resolveDshHome({ DSH_HOME: '  D:/fake-dsh  ' }, 'C:/home'), 'D:/fake-dsh')
  assert.equal(resolveDshHome({ DSH_HOME: '   ' }, 'C:/home'), join('C:/home', '.dsh'))
  assert.equal(resolveDshHome({}, 'C:/home'), join('C:/home', '.dsh'))
  // 与 worker 默认状态文件保持同一套 home 解析（行为不变）。
  assert.equal(
    defaultWorkerStateFile({ DSH_HOME: 'D:/fake-dsh' }, 'C:/home'),
    join('D:/fake-dsh', 'sekai', 'worker-state.json'),
  )
  assert.equal(
    defaultWorkerStateFile({}, 'C:/home'),
    join(join('C:/home', '.dsh'), 'sekai', 'worker-state.json'),
  )
  assert.equal(
    defaultWorkerStateFile({ DSH_HOME: 'D:/fake-dsh' }),
    join(resolveDshHome({ DSH_HOME: 'D:/fake-dsh' }), 'sekai', 'worker-state.json'),
  )
})

test('resolveBin：自动发现 DSH_HOME/sekai/bin > 仓库 target/release > PATH', async () => {
  const envKey = 'SEKAI_SMOKE_DISCOVERY_BIN'
  const env = { DSH_HOME: 'D:/fake-dsh' }
  const home = 'C:/home'
  const dshCandidate = join(dshBinDir({ env, home }), 'sekai-router.exe')
  assert.equal(
    resolveBin('sekai-router', envKey, 'sekai-router', {
      env,
      home,
      platform: 'win32',
      exists: (file) => file === dshCandidate,
    }),
    dshCandidate,
    '$DSH_HOME/sekai/bin 命中时优先于仓库 target/release',
  )

  // 假仓库：用 mkdtemp + pathToFileURL 构造 moduleUrl，仓库根由模块路径上溯
  // 3 级得到；不依赖本机真实 target/release（CI Linux 可跑）。
  const fakeRepo = await mkdtemp(join(tmpdir(), 'sekai-dsh-repo-'))
  // realpath 归一：macOS 等平台 tmpdir 可能是符号链接，repoRootFromModule 按
  // 模块真实路径上溯，故期望值也用 realpath。
  const fakeRoot = realpathSync(fakeRepo)
  try {
    const fakeLib = join(fakeRepo, 'plugins', 'sekai-dsh', 'lib')
    await mkdir(fakeLib, { recursive: true })
    const fakeShared = join(fakeLib, 'shared.js')
    await writeFile(fakeShared, '', 'utf8')
    const moduleUrl = pathToFileURL(fakeShared).href
    const repoCandidate = join(fakeRoot, 'target', 'release', 'sekai-router.exe')
    assert.equal(repoRootFromModule(moduleUrl), fakeRoot, '仓库根 = 模块真实路径上溯 3 级')
    assert.equal(repoLocalBin('sekai-router', { moduleUrl, platform: 'win32' }), repoCandidate)
    assert.equal(
      resolveBin('sekai-router', envKey, 'sekai-router', {
        moduleUrl,
        env,
        home,
        platform: 'win32',
        exists: (file) => file === repoCandidate,
      }),
      repoCandidate,
      'DSH_HOME 候选 miss 后命中仓库 target/release',
    )

    // 真实模块路径同样上溯到本仓库根（shared.js 与 smoke.mjs 同深度）。
    const expectedRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', '..')
    assert.equal(repoRootFromModule(), expectedRoot, '默认 moduleUrl 指向本仓库真实根')
    assert.equal(
      repoLocalBin('sekai-worker', { platform: 'win32' }),
      join(expectedRoot, 'target', 'release', 'sekai-worker.exe'),
    )

    // env 优先于两个自动发现候选。
    assert.equal(
      resolveBin('sekai-router', envKey, 'sekai-router', {
        moduleUrl,
        env: { ...env, [envKey]: '/from-env/sekai-router.exe' },
        home,
        platform: 'win32',
        exists: () => true,
      }),
      '/from-env/sekai-router.exe',
    )
    // 显式 config 优先于 env 与自动发现。
    assert.equal(
      resolveBin('/abs/sekai-router.exe', envKey, 'sekai-router', {
        moduleUrl,
        env: { ...env, [envKey]: '/from-env/sekai-router.exe' },
        home,
        platform: 'win32',
        exists: () => true,
      }),
      '/abs/sekai-router.exe',
    )

    // 非 Windows 平台不补 .exe：linux 命中 $DSH_HOME/sekai/bin 的无后缀文件。
    const linuxCandidate = join(dshBinDir({ env, home }), 'sekai-router')
    assert.equal(
      resolveBin('sekai-router', envKey, 'sekai-router', {
        moduleUrl,
        env,
        home,
        platform: 'linux',
        exists: (file) => file === linuxCandidate,
      }),
      linuxCandidate,
    )
    // linux 下仓库候选同样无后缀。
    assert.equal(
      repoLocalBin('sekai-router', { moduleUrl, platform: 'linux' }),
      join(fakeRoot, 'target', 'release', 'sekai-router'),
    )

    // 所有候选都 miss → PATH 默认名。
    assert.equal(
      resolveBin('sekai-router', envKey, 'sekai-router', {
        moduleUrl,
        env,
        home,
        platform: 'win32',
        exists: () => false,
      }),
      'sekai-router',
    )
  } finally {
    await rm(fakeRepo, { recursive: true, force: true })
  }
})

function defineJsonlProcessTests(servePath) {
  test('JsonlProcess：ready 通知、垃圾行丢弃告警、请求-响应往返', async () => {
    const events = []
    const warns = []
    const exits = []
    const logger = { info: () => {}, warn: (m) => warns.push(String(m)), error: () => {} }
    const proc = new JsonlProcess({
      command: process.execPath,
      args: [servePath],
      logger,
      onEvent: (event) => events.push(event),
      onExit: (info) => exits.push(info),
    })
    try {
      await waitFor(() => events.some((event) => event.event === 'ready'), { label: 'ready notification' })
      await waitFor(() => warns.some((w) => w.includes('non-JSON')), { label: 'non-JSON line warn' })
      assert.ok(events.some((event) => event.event === 'bogus_event'), 'unknown notifications are still delivered to onEvent')

      const linked = await proc.request('link', { mode: 'tcp', listen_addr: '127.0.0.1:7421' })
      assert.equal(linked.linked, true)
      const workers = await proc.request('workers', {})
      assert.equal(workers.count, 1)
      assert.equal(workers.workers[0].worker_id, 'pc-worker')
      const call = await proc.request('tool_call', { worker_id: 'pc-worker', tool: 'gpio.read', args: 'x' })
      assert.equal(call.ok, true)
      assert.equal(call.payload, 'echo:x')

      await assert.rejects(
        proc.request('bogus', {}),
        (error) => error instanceof JsonlError && error.code === 'unknown_method',
      )
      const status = await proc.request('status', {})
      assert.equal(status.version, 'fake-serve-0.1.0')
    } finally {
      await proc.dispose()
    }
    assert.equal(proc.exited, true, 'serve should exit after shutdown')
    await proc.dispose() // 幂等
    await waitFor(() => exits.length === 1, { label: 'onExit fired once' })
  })

  test('JsonlProcess：超时与本地中止（exec.signal）', async () => {
    const proc = new JsonlProcess({ command: process.execPath, args: [servePath], logger: null })
    try {
      await waitFor(() => proc.pid !== null, { label: 'spawn' })
      await assert.rejects(
        proc.request('slow', {}, { timeoutMs: 150 }),
        (error) => error instanceof JsonlError && error.code === 'timeout' && /timed out/.test(error.message),
      )
      const controller = new AbortController()
      const slow = proc.request('slow', {}, { timeoutMs: 5000, signal: controller.signal })
      setTimeout(() => controller.abort(), 60)
      await assert.rejects(
        slow,
        (error) => error instanceof JsonlError && error.code === 'aborted' && /keeps running/.test(error.message),
      )
    } finally {
      await proc.dispose()
    }
  })

  test('JsonlProcess：dispose 期间未决请求被拒绝；崩溃触发 onExit 且未决请求拒绝', async () => {
    const exits = []
    const proc = new JsonlProcess({
      command: process.execPath,
      args: [servePath],
      logger: null,
      onExit: (info) => exits.push(info),
    })
    await waitFor(() => proc.pid !== null, { label: 'spawn' })
    const pending = proc.request('slow', {}, { timeoutMs: 5000 })
    const disposing = proc.dispose()
    await assert.rejects(
      pending,
      (error) => error instanceof JsonlError && (error.code === 'not_running' || error.code === 'not_ready'),
    )
    await disposing
    assert.equal(proc.exited, true)

    // 崩溃路径：外部 kill
    const exits2 = []
    const proc2 = new JsonlProcess({
      command: process.execPath,
      args: [servePath],
      logger: null,
      onExit: (info) => exits2.push(info),
    })
    await waitFor(() => proc2.pid !== null, { label: 'spawn 2' })
    const pending2 = proc2.request('slow', {}, { timeoutMs: 5000 })
    proc2.kill()
    await assert.rejects(pending2, (error) => error instanceof JsonlError && error.code === 'not_running')
    await waitFor(() => exits2.length === 1, { label: 'crash onExit' })
    assert.equal(proc2.exited, true)
  })

  test('JsonlProcess：spawn 失败 → spawn_error + onExit', async () => {
    const exits = []
    const warns = []
    const proc = new JsonlProcess({
      command: 'definitely-missing-sekai-serve-xyz',
      args: ['--serve'],
      logger: { info: () => {}, warn: (m) => warns.push(String(m)), error: () => {} },
      spawnHint: 'build it first',
      onExit: (info) => exits.push(info),
    })
    await waitFor(() => proc.exited, { timeoutMs: 5000, label: 'spawn failure' })
    assert.ok(exits.length === 1 && exits[0].spawnError, 'spawn error recorded in onExit')
    await assert.rejects(
      proc.request('status', {}),
      (error) => error instanceof JsonlError && error.code === 'spawn_error' && error.hint === 'build it first',
    )
  })
}

function defineRouterPluginTests(servePath) {
  test('resolveRouterConfig validates and canonicalizes the exact Task allowlist', () => {
    const config = (policy, extraArgs) => resolveRouterConfig({ policy, extraArgs })
    assert.deepEqual(config().policy.allowedTasks, [])
    assert.deepEqual(config({ allowedTasks: [' pc.ask  ', 'blink', 'pc.ask'] }).policy.allowedTasks, ['blink', 'pc.ask'])
    assert.deepEqual(config({ allowedTasks: ['a'.repeat(48), 'a_0.-'] }).policy.allowedTasks, ['a_0.-', 'a'.repeat(48)])
    const atLimit = Array.from({ length: 64 }, (_, i) => `task.${i}`)
    assert.equal(config({ allowedTasks: [...atLimit, ...atLimit] }).policy.allowedTasks.length, 64)
    assert.throws(() => config({ allowedTasks: [...atLimit, 'overflow'] }), /64 distinct/)
    for (const allowedTasks of [null, 'blink', [null], [3], [''], ['  '], ['Blink'], ['任务'], ['pc.*'], ['a b'], ['ab\ncd'], ['a'.repeat(49)]]) {
      assert.throws(() => config({ allowedTasks }), /policy\.allowedTasks/)
    }
    assert.throws(() => config({ allowTasks: true, allowedTasks: ['blink'] }), /conflicts/)
    assert.equal(config({ allowTasks: true, allowedTasks: [] }).policy.allowTasks, true)
    for (const extraArgs of [['--allow-tasks'], ['--allow-task', 'other'], ['--allow-task=other']]) {
      assert.throws(() => config({ allowedTasks: ['blink'] }, extraArgs), /extraArgs Task flags conflict/)
    }
    assert.deepEqual(config({}, ['--allow-tasks']).extraArgs, ['--allow-tasks'])
  })

  test('router 插件：工具注册、schema 卫生、autoLink、四工具转发、策略解锁', async () => {
    const host = createFakeHost()
    const plugin = new SekaiRouterPlugin(host.ctx, {
      routerBin: 'unused-sekai-router',
      link: 'tcp',
      listenAddr: '127.0.0.1:7421',
      requestTimeoutMs: 4000,
    })
    // seam：把真实 spawn 换成假 serve（node fake-serve.mjs --serve --link tcp ...）
    plugin.serveSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [servePath, ...args],
      env: { ...process.env, FAKE_LEGACY_ROUTER: '1' },
    })
    host.start()
    try {
      assert.deepEqual(
        [...host.tools.keys()].sort(),
        ['sekai_list_workers', 'sekai_status', 'sekai_worker_task', 'sekai_worker_tool'],
      )
      for (const def of host.tools.values()) assertToolDefinition(def)
      // B11：任务工具必须提示 pc.ask/pc.job 的 ddl_ms 下限（Router 默认 1s 会超时）。
      const taskTool = host.tools.get('sekai_worker_task')
      assert.match(taskTool.description, /60000/, 'task description must hint ddl_ms >= 60000')
      assert.match(taskTool.parameters.properties.ddl_ms.description, /60000/, 'ddl_ms field must hint 60000')
      assert.match(host.tools.get('sekai_worker_tool').parameters.properties.ddl_ms.description, /60000/)

      // autoLink：ready → link → link_state → worker_online
      await waitFor(() => plugin.state.ready === true, { label: 'autoLink ready' })
      assert.ok(host.entries.some(([level, message]) => level === 'warn' && message.includes('unknown event')), 'unknown event warned')
      assert.match(plugin.state.linkDesc, /tcp 127\.0\.0\.1:7421/)
      await waitFor(() => plugin.state.workerCount === 1, { label: 'worker_online counted' })
      assert.deepEqual(plugin.state.policy, { allowWrite: false, allowTasks: false, allowedTasks: [], allowAdmin: false, workerFilter: null })
      assert.deepEqual((await plugin.proc.request('test_policy_updates')).updates, [
        { allow_write: false, allow_tasks: false, allow_admin: false },
      ])

      // sekai_status：合并 status 响应
      const status = await host.tools.get('sekai_status').execute({}, {})
      assert.equal(status.ready, true)
      assert.equal(status.mode, 'tcp')
      assert.equal(status.version, 'fake-serve-0.1.0')
      assert.equal(status.workerCount, 1)
      assert.equal(status.routerPid, plugin.state.routerPid)
      assert.ok(typeof status.routerPid === 'number')

      // sekai_list_workers：原样透传
      const workersResult = await host.tools.get('sekai_list_workers').execute({}, {})
      assert.equal(workersResult.count, 1)
      assert.equal(workersResult.workers[0].worker_id, 'pc-worker')
      assert.deepEqual(workersResult.workers[0].tools.slice(0, 2), ['sekai.info', 'gpio.info'])

      // sekai_worker_tool：成功路径原样透传
      const read = await host.tools.get('sekai_worker_tool').execute(
        { worker_id: 'pc-worker', tool: 'gpio.read', args: 'port=2' },
        {},
      )
      assert.equal(read.ok, true)
      assert.equal(read.name, 'gpio.read')
      assert.equal(read.payload, 'echo:port=2')

      // 默认策略：gpio.write → policy_denied 原样透传（router 侧拒绝）
      const denied = await host.tools.get('sekai_worker_tool').execute(
        { worker_id: 'pc-worker', tool: 'gpio.write', args: 'port=2 level=1' },
        {},
      )
      assert.equal(denied.ok, false)
      assert.equal(denied.error.code, 'policy_denied')

      // policy.set 解锁后成功
      await plugin.proc.request('policy.set', { allow_write: true })
      const granted = await host.tools.get('sekai_worker_tool').execute(
        { worker_id: 'pc-worker', tool: 'gpio.write', args: 'port=2 level=1' },
        {},
      )
      assert.equal(granted.ok, true)
      assert.equal(granted.name, 'gpio.write')
      await plugin.proc.request('policy.set', { allow_write: false })

      // Legacy Router: default deny; the original boolean still allows every Task.
      const taskArgs = { worker_id: 'pc-worker', task: 'blink', args: '', ddl_ms: 1000 }
      assert.equal((await taskTool.execute(taskArgs, {})).error.code, 'policy_denied')
      await plugin.proc.request('policy.set', { allow_tasks: true })
      const task = await taskTool.execute(taskArgs, {})
      assert.equal((await host.tools.get('sekai_status').execute({}, {})).policy.allowTasks, true)
      assert.equal(task.ok, true)
      assert.equal(task.name, 'blink')
      assert.equal(task.kind, 'task')

      // exec.signal 预中止 → 本地 aborted 信封（router 侧照跑的提示）
      const controller = new AbortController()
      controller.abort()
      const aborted = await host.tools.get('sekai_worker_tool').execute(
        { worker_id: 'pc-worker', tool: 'gpio.read', args: '' },
        { signal: controller.signal },
      )
      assert.equal(aborted.error.code, 'aborted')
      assert.match(aborted.error.message, /keeps running/)

      // 崩溃重启：kill serve → 退避 500ms → 重生 → autoLink 重放
      const pidBefore = plugin.state.routerPid
      const crashedProc = plugin.proc
      crashedProc.child.kill()
      // 等待重启完成（新 pid + 重新 ready + worker 计数重建）
      await waitFor(
        () => plugin.state.ready === true
          && plugin.state.routerPid !== null
          && plugin.state.routerPid !== pidBefore
          && plugin.state.workerCount === 1,
        { timeoutMs: 15000, label: 'router respawn + autoLink replay' },
      )
      const status2 = await host.tools.get('sekai_status').execute({}, {})
      assert.equal(status2.ready, true)
      assert.equal(status2.workerCount, 1)
    } finally {
      host.teardown()
    }
    assert.equal(plugin.stopped, true)
    assert.equal(plugin.restartTimer, null)
    assert.equal(host.tools.size, 0, 'tools unregistered on teardown')
  })

  test('router plugin passes and replays the exact CLI and JSONL Task policy on restart', async () => {
    const host = createFakeHost()
    const plugin = new SekaiRouterPlugin(host.ctx, {
      routerBin: 'unused-sekai-router',
      policy: { allowedTasks: ['pc.ask', ' blink ', 'pc.ask'] },
      extraArgs: ['--max-steps', '10'],
      requestTimeoutMs: 4000,
    })
    const spawns = []
    plugin.serveSpawnTarget = (bin, args) => {
      spawns.push(args)
      return { command: process.execPath, args: [servePath, ...args] }
    }
    const argv = ['--serve', '--link', 'tcp', '--allow-task', 'blink', '--allow-task', 'pc.ask', '--max-steps', '10']
    const replay = { allow_write: false, allow_tasks: false, allowed_tasks: ['blink', 'pc.ask'], allow_admin: false }
    const verifyReplay = async () => {
      assert.deepEqual((await plugin.proc.request('test_policy_updates')).updates, [replay])
      const status = await host.tools.get('sekai_status').execute({}, {})
      assert.equal(status.ready, true)
      assert.equal(status.policy.allowTasks, false)
      assert.deepEqual(status.policy.allowedTasks, ['blink', 'pc.ask'])
    }
    const completed = () => host.entries.filter(([, message]) => message.includes('autoLink complete')).length
    host.start()
    try {
      await waitFor(() => completed() === 1, { label: 'exact policy applied' })
      assert.deepEqual(spawns, [argv])
      await verifyReplay()
      const task = host.tools.get('sekai_worker_task')
      const call = (name) => task.execute({ worker_id: 'pc-worker', task: name, args: '' }, {})
      assert.equal((await call('blink')).ok, true)
      assert.equal((await call('blink.fast')).error.code, 'policy_denied')

      await plugin.proc.request('policy.set', { allowed_tasks: ['other'] })
      const updated = await host.tools.get('sekai_status').execute({}, {})
      assert.deepEqual(updated.policy.allowedTasks, ['other'], 'status uses live policy, not the config snapshot')
      plugin.proc.kill()
      await waitFor(() => completed() === 2, { label: 'exact policy replayed after restart' })
      assert.deepEqual(spawns, [argv, argv])
      await verifyReplay()
    } finally {
      host.teardown()
    }
  })

  test('router plugin passes exact startup policy even without autoLink', async () => {
    const host = createFakeHost()
    const plugin = new SekaiRouterPlugin(host.ctx, {
      routerBin: 'unused-sekai-router',
      autoLink: false,
      policy: { allowedTasks: ['blink'] },
      requestTimeoutMs: 4000,
    })
    plugin.serveSpawnTarget = (bin, args) => ({ command: process.execPath, args: [servePath, ...args] })
    host.start()
    try {
      await waitFor(() => plugin.exactPolicyProc !== null, { label: 'manual Router policy confirmed' })
      const status = await host.tools.get('sekai_status').execute({}, {})
      assert.equal(status.ready, false)
      assert.deepEqual((await plugin.proc.request('policy.get')).allowed_tasks, ['blink'])
      assert.deepEqual(status.policy.allowedTasks, ['blink'])
      assert.deepEqual((await plugin.proc.request('test_policy_updates')).updates, [])
      await plugin.proc.request('policy.set', { allow_tasks: false })
      assert.deepEqual((await host.tools.get('sekai_status').execute({}, {})).policy.allowedTasks, [])
    } finally {
      host.teardown()
    }
  })

  test('router plugin does not downgrade an exact allowlist for an old Router', async () => {
    const host = createFakeHost()
    const plugin = new SekaiRouterPlugin(host.ctx, {
      routerBin: 'unused-sekai-router',
      policy: { allowedTasks: ['blink'] },
      requestTimeoutMs: 1000,
    })
    const spawns = []
    plugin.serveSpawnTarget = (bin, args) => {
      spawns.push(args)
      return { command: process.execPath, args: [servePath, ...args], env: { ...process.env, FAKE_LEGACY_ROUTER: '1' } }
    }
    host.start()
    try {
      await waitFor(() => spawns.length >= 2 && plugin.lastExitInfo?.code === 2, { label: 'unsupported Router restarts without fallback' })
      assert.ok(spawns.every((args) => args.includes('--allow-task') && !args.includes('--allow-tasks')))
      assert.equal(plugin.state.ready, false)
    } finally {
      host.teardown()
    }
  })

  for (const [phase, autoLink] of [['startup', false], ['replay', true]]) {
    test(`router plugin blocks Worker calls while verifying exact policy at ${phase}`, async () => {
      const host = createFakeHost()
      const plugin = new SekaiRouterPlugin(host.ctx, {
        routerBin: 'unused-sekai-router',
        autoLink,
        policy: { allowedTasks: ['blink'] },
        requestTimeoutMs: 1000,
      })
      plugin.serveSpawnTarget = (bin, args) => ({
        command: process.execPath,
        args: [servePath, ...args],
        env: { ...process.env, FAKE_ROUTER_POLICY_MISMATCH: phase },
      })
      host.start()
      try {
        await waitFor(() => autoLink ? plugin.state.ready : plugin.autoLinkBusy, { label: `${phase} verification pending` })
        const call = await host.tools.get('sekai_worker_task').execute({ worker_id: 'pc-worker', task: 'blink', args: '' }, {})
        assert.equal(call.error.code, 'policy_unverified')
        const workers = await host.tools.get('sekai_list_workers').execute({}, {})
        assert.equal(workers.error.code, 'policy_unverified')
        assert.equal(plugin.exactPolicyProc, null)
        await waitFor(() => plugin.lastExitInfo, { label: `${phase} verification failed and exited` })
        assert.ok(host.entries.some(([, message]) => message.includes('has not confirmed the configured exact Task allowlist')))
      } finally {
        host.teardown()
      }
    })
  }

  test('router 插件：link 读 addr；链路断开时 status 探测补发 link_state 且幂等', async () => {
    const host = createFakeHost()
    const plugin = new SekaiRouterPlugin(host.ctx, {
      routerBin: 'unused-sekai-router',
      link: 'tcp',
      // 请求 :0（动态端口），假 serve 返回实际地址 127.0.0.1:41234。
      listenAddr: '127.0.0.1:0',
      requestTimeoutMs: 4000,
    })
    plugin.serveSpawnTarget = (bin, args) => ({ command: process.execPath, args: [servePath, ...args] })
    host.start()
    try {
      await waitFor(() => plugin.state.ready === true, { label: 'autoLink ready (addr)' })
      // B11：serve 的 link 响应字段是 addr；只读 listen_addr 会得到请求值 :0。
      assert.equal(plugin.state.linkDesc, 'tcp 127.0.0.1:41234')
      await waitFor(() => plugin.state.workerCount === 1, { label: 'worker counted' })

      // 模拟 TCP 对端断开但 serve 不发 link_state：watcher 用 status 兜底修正。
      await plugin.proc.request('test_drop', {})
      await waitFor(() => plugin.state.ready === false, {
        timeoutMs: 15000,
        label: 'link down detected by status watch',
      })
      assert.equal(plugin.state.linkDesc, '')
      assert.equal(plugin.state.workerCount, 0)
      const downLogs = () => host.entries.filter(
        ([level, message]) => level === 'warn' && message.includes('status 探测补发'),
      ).length
      assert.equal(downLogs(), 1, 'link 断开应用 status 探测补发告警')

      // 幂等：后续轮询仍看到断开，不能重复告警/重复事件。
      await new Promise((resolve) => setTimeout(resolve, 7000))
      assert.equal(downLogs(), 1, '重复的断开状态不应重复告警')
      assert.equal(plugin.state.ready, false)
    } finally {
      host.teardown()
    }
    assert.equal(plugin.watchTimer, null, 'teardown 必须清掉兜底轮询定时器')
  })

  test('router 插件：二进制缺失 → spawn_error 信封（含可操作提示）', async () => {
    const host = createFakeHost()
    const plugin = new SekaiRouterPlugin(host.ctx, {
      routerBin: 'definitely-missing-sekai-router-xyz',
      requestTimeoutMs: 1000,
    })
    host.start()
    try {
      await waitFor(() => plugin.lastExitInfo?.spawnError, { timeoutMs: 5000, label: 'spawn error recorded' })
      const result = await host.tools.get('sekai_list_workers').execute({}, {})
      assert.equal(result.error.code, 'spawn_error')
      assert.match(result.error.hint ?? '', /cargo build --release/)
      assert.match(result.error.hint ?? '', /routerBin/)
      const status = await host.tools.get('sekai_status').execute({}, {})
      assert.equal(status.ready, false)
      assert.equal(status.error.code, 'spawn_error')
    } finally {
      host.teardown()
    }
  })

  test('router 插件：enabled=false 时不 spawn 不注册', () => {
    const host = createFakeHost()
    new SekaiRouterPlugin(host.ctx, { enabled: false }) // eslint-disable-line no-new
    host.start()
    assert.equal(host.tools.size, 0)
    host.teardown()
  })
}

function defineWorkerPluginTests(workerPath) {
  test('worker 插件：状态工具、stderr 环形缓冲、崩溃重启、稳定计数', async () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'unused-sekai-worker', restartBackoffMaxMs: 5000 })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPath, ...args],
      env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000' },
    })
    host.start()
    try {
      assert.deepEqual(
        [...host.tools.keys()],
        ['sekai_worker_status', 'sekai_worker_connect', 'sekai_worker_disconnect'],
      )
      for (const def of host.tools.values()) assertToolDefinition(def)
      await waitFor(() => plugin.child !== null, { label: 'worker spawn' })
      await waitFor(() => plugin.lastStderr.toArray().length >= 1, { label: 'stderr line buffered' })

      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(status.running, true)
      assert.equal(typeof status.pid, 'number')
      assert.equal(status.restarts, 0)
      assert.ok(status.uptimeMs >= 0)
      assert.ok(status.lastStderr.some((line) => line.includes('阶段1')))
      assert.equal(status.autoConnect, true)
      assert.equal(status.routerAddr, '127.0.0.1:7421')
      assert.equal(status.lastRouterAddr, undefined, 'no state file entry yet')

      // 崩溃重启：kill → 500ms 退避 → 新 pid
      const pidBefore = status.pid
      plugin.child.kill()
      await waitFor(
        () => plugin.child !== null && plugin.child.pid !== pidBefore,
        { timeoutMs: 15000, label: 'worker respawn' },
      )
      assert.equal(plugin.restarts, 1)
      const status2 = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(status2.running, true)
      assert.equal(status2.restarts, 1)
      assert.notEqual(status2.pid, pidBefore)
      assert.ok(status2.lastStderr.length >= 1, 'ring buffer kept across restarts')
    } finally {
      host.teardown()
    }
    assert.equal(plugin.stopped, true)
    assert.equal(plugin.child, null)
  })

  test('worker 插件：短命 worker 反复退出 → 退避重启循环', async () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'unused-sekai-worker', restartBackoffMaxMs: 2000 })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPath, ...args],
      env: { ...process.env, FAKE_WORKER_LIFETIME_MS: '80' },
    })
    host.start()
    try {
      await waitFor(() => plugin.restarts >= 2, { timeoutMs: 20000, label: 'two backoff restarts' })
      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(typeof status.restarts, 'number')
      assert.ok(status.restarts >= 2)
      assert.ok(Array.isArray(status.lastStderr))
    } finally {
      host.teardown()
    }
  })

  test('worker 插件：二进制缺失 → 告警 + 状态工具可用不崩', async () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'definitely-missing-sekai-worker-xyz' })
    host.start()
    try {
      await waitFor(
        () => host.entries.some(([level, message]) => level === 'warn' && message.includes('spawn failed')),
        { timeoutMs: 5000, label: 'spawn failure warn' },
      )
      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(status.running, false)
      assert.equal(status.restarts >= 1, true)
      assert.deepEqual(status.lastStderr, [])
    } finally {
      host.teardown()
    }
  })

  test('worker 插件：publishStatusTool=false 且 publishControlTools=false 时不注册工具', () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      publishStatusTool: false,
      publishControlTools: false,
    })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPath, ...args],
      env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000' },
    })
    host.start()
    assert.equal(host.tools.size, 0)
    host.teardown()
    assert.equal(plugin.stopped, true)
  })

  test('worker 插件：publishStatusTool=false 时仍发布手动控制工具', () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      publishStatusTool: false,
      autoConnect: false,
    })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPath, ...args],
      env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000' },
    })
    host.start()
    try {
      assert.deepEqual(
        [...host.tools.keys()],
        ['sekai_worker_connect', 'sekai_worker_disconnect'],
      )
    } finally {
      host.teardown()
    }
  })
}

// ---------------------------------------------------------------------------
// autoConnect 开关 / 上次连接的 Router 持久化
// ---------------------------------------------------------------------------

function defineAutoConnectTests(workerPath, dir) {
  /** 假 worker spawn 目标：长驻 + 可选成功连接 / jump 切换行。 */
  function spawnTarget(extraEnv = {}, args = []) {
    return {
      command: process.execPath,
      args: [workerPath, ...args],
      env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000', ...extraEnv },
    }
  }

  test('resolveWorkerConfig：autoConnect / publishControlTools / stateFile 归一化', () => {
    const cfg = resolveWorkerConfig({})
    assert.equal(cfg.autoConnect, true)
    assert.equal(cfg.publishControlTools, true)
    assert.equal(cfg.stateFile, '')
    assert.equal(resolveWorkerConfig({ autoConnect: false }).autoConnect, false)
    assert.equal(resolveWorkerConfig({ autoConnect: 0 }).autoConnect, true, 'only literal false disables')
    assert.equal(resolveWorkerConfig({ publishControlTools: false }).publishControlTools, false)
    assert.equal(resolveWorkerConfig({ stateFile: ' D:/x/state.json ' }).stateFile, 'D:/x/state.json')
    assert.equal(resolveWorkerConfig({ stateFile: '' }).stateFile, '', 'blank stays default')
  })

  test('上次连接的 Router：stderr 行解析与状态文件纯函数', () => {
    assert.equal(parseConnectedLine('sekai-worker: TCP 已连接 10.0.0.5:7421'), '10.0.0.5:7421')
    assert.equal(parseConnectedLine('sekai-worker: 正在连接 10.0.0.5:7421 …（第 1 次）'), null)
    assert.equal(parseSwitchLine('sekai-worker: 切换到新端点 10.0.0.6:7421'), '10.0.0.6:7421')
    assert.equal(parseSwitchLine('sekai-worker: TCP 已连接 10.0.0.5:7421'), null)
    assert.equal(parseReachedRouterLine('sekai-worker: TCP 已连接 [::1]:7421'), '[::1]:7421')
    assert.equal(parseReachedRouterLine('sekai-worker: TCP 已连接 not-an-address'), null)
    assert.equal(parseReachedRouterLine('[worker] 阶段1：连接路由器 127.0.0.1:7421'), null)

    const state = withLastRouter(
      { version: 1, workers: { other: { lastRouterAddr: '127.0.0.1:7000' } } },
      'pc-worker',
      '192.0.2.9:7421',
      42,
    )
    assert.deepEqual(state, {
      version: 1,
      workers: {
        other: { lastRouterAddr: '127.0.0.1:7000' },
        'pc-worker': { lastRouterAddr: '192.0.2.9:7421', updatedAt: 42 },
      },
    })
    assert.equal(lastRouterFromState(state, 'pc-worker'), '192.0.2.9:7421')
    assert.equal(lastRouterFromState(state, 'other'), '127.0.0.1:7000')
    assert.equal(lastRouterFromState(state, 'missing'), null)
    assert.equal(lastRouterFromState({ workers: { 'pc-worker': { lastRouterAddr: 'bogus' } } }, 'pc-worker'), null)
    assert.equal(lastRouterFromState(null, 'pc-worker'), null)

    assert.equal(
      defaultWorkerStateFile({ DSH_HOME: 'C:/dsh-home' }, 'C:/home').replaceAll('\\', '/'),
      'C:/dsh-home/sekai/worker-state.json',
    )
    assert.ok(
      defaultWorkerStateFile({}, 'C:/home').replaceAll('\\', '/').endsWith('/.dsh/sekai/worker-state.json'),
      'DSH_HOME 未设置时回退 ~/.dsh',
    )
  })

  test('worker 插件：autoConnect=true 自动连接状态文件里的上次 Router', async () => {
    const stateFile = join(dir, 'auto-remembered.json')
    await writeFile(
      stateFile,
      JSON.stringify({ version: 1, workers: { 'pc-worker': { lastRouterAddr: '192.0.2.9:7421' } } }),
      'utf8',
    )
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'unused-sekai-worker', stateFile })
    const seen = []
    plugin.workerSpawnTarget = (bin, args) => {
      seen.push(args)
      return spawnTarget({}, args)
    }
    host.start()
    try {
      await waitFor(() => seen.length >= 1, { label: 'worker spawn' })
      assert.equal(seen[0][1], '192.0.2.9:7421', 'auto-connect target = last connected router')
      assert.ok(
        host.entries.some(([, message]) => message.includes('autoConnect') && message.includes('last connected router')),
        'log explains the remembered target',
      )
      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(status.autoConnect, true)
      assert.equal(status.routerAddr, '192.0.2.9:7421')
      assert.equal(status.lastRouterAddr, '192.0.2.9:7421')
    } finally {
      host.teardown()
    }
  })

  test('worker 插件：stderr 成功连接行 → 写状态文件，下次插件实例复用', async () => {
    const stateFile = join(dir, 'auto-persist.json')
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'unused-sekai-worker', stateFile })
    plugin.workerSpawnTarget = (bin, args) => spawnTarget({ FAKE_WORKER_REACHED: '198.51.100.7:7421' }, args)
    host.start()
    try {
      await waitFor(
        () => lastRouterFromState(readWorkerState(stateFile), 'pc-worker') === '198.51.100.7:7421',
        { label: 'state file remembers connected router' },
      )
      assert.equal(plugin.lastRouterAddr, '198.51.100.7:7421')
      assert.equal(plugin.routerAddr, '198.51.100.7:7421')
      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(status.lastRouterAddr, '198.51.100.7:7421')
      const raw = JSON.parse(await readFile(stateFile, 'utf8'))
      assert.equal(raw.workers['pc-worker'].lastRouterAddr, '198.51.100.7:7421')
      assert.equal(typeof raw.workers['pc-worker'].updatedAt, 'number')
    } finally {
      host.teardown()
    }

    // 第二个插件实例（模拟 DSH 重启）：自动连到持久化地址，无需再次成功连接行。
    const host2 = createFakeHost()
    const plugin2 = new SekaiWorkerPlugin(host2.ctx, { workerBin: 'unused-sekai-worker', stateFile })
    const seen = []
    plugin2.workerSpawnTarget = (bin, args) => {
      seen.push(args)
      return spawnTarget({}, args)
    }
    host2.start()
    try {
      await waitFor(() => seen.length >= 1, { label: 'second instance spawn' })
      assert.equal(seen[0][1], '198.51.100.7:7421')
    } finally {
      host2.teardown()
    }
  })

  test('worker 插件：jump 切换行同样更新「上次连接的 Router」', async () => {
    const stateFile = join(dir, 'auto-switched.json')
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'unused-sekai-worker', stateFile })
    plugin.workerSpawnTarget = (bin, args) => spawnTarget({ FAKE_WORKER_SWITCHED: '203.0.113.5:7421' }, args)
    host.start()
    try {
      await waitFor(
        () => lastRouterFromState(readWorkerState(stateFile), 'pc-worker') === '203.0.113.5:7421',
        { label: 'jump target remembered' },
      )
      assert.equal(plugin.routerAddr, '203.0.113.5:7421')
    } finally {
      host.teardown()
    }
  })

  test('worker 插件：autoConnect=false 不自动连接；connect/disconnect 手动启停', async () => {
    const stateFile = join(dir, 'auto-manual.json')
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      stateFile,
      autoConnect: false,
    })
    const seen = []
    plugin.workerSpawnTarget = (bin, args) => {
      seen.push(args)
      return spawnTarget({}, args)
    }
    host.start()
    try {
      assert.ok(host.entries.some(([, message]) => message.includes('autoConnect=false')))
      await new Promise((resolve) => setTimeout(resolve, 150))
      assert.equal(seen.length, 0, 'autoConnect=false must not spawn at startup')
      assert.equal(plugin.child, null)

      const connected = await host.tools.get('sekai_worker_connect').execute({}, {})
      assert.equal(connected.started, true)
      assert.equal(connected.running, true)
      assert.equal(connected.routerAddr, '127.0.0.1:7421', 'falls back to config routerAddr')
      assert.equal(seen.length, 1)
      assert.equal(seen[0][1], '127.0.0.1:7421')

      // 幂等：已在连同一目标时不再 spawn。
      const again = await host.tools.get('sekai_worker_connect').execute({}, {})
      assert.equal(again.started, false)
      assert.equal(seen.length, 1)

      const disconnected = await host.tools.get('sekai_worker_disconnect').execute({}, {})
      assert.equal(disconnected.disconnected, true)
      assert.equal(disconnected.running, false)
      await new Promise((resolve) => setTimeout(resolve, 700))
      assert.equal(plugin.child, null, 'manual disconnect suppresses auto-restart')
      assert.equal(plugin.restarts, 0)

      // 再次连接可指定新 Router（手动切换）；并写入 lastRouterAddr 之外的独立目标。
      const restarted = await host.tools.get('sekai_worker_connect').execute({ router_addr: '198.51.100.9:7421' }, {})
      assert.equal(restarted.started, true)
      assert.equal(restarted.running, true)
      assert.equal(seen.length, 2)
      assert.equal(seen[1][1], '198.51.100.9:7421')

      // 运行中切换到另一个 Router：断旧连新。
      const switched = await host.tools.get('sekai_worker_connect').execute({ router_addr: '198.51.100.10:7421' }, {})
      assert.equal(switched.started, true)
      assert.equal(seen.length, 3)
      assert.equal(seen[2][1], '198.51.100.10:7421')

      const invalid = await host.tools.get('sekai_worker_connect').execute({ router_addr: 'not-an-address' }, {})
      assert.equal(invalid.error.code, 'invalid_arguments')
      assert.match(invalid.error.message, /HOST:PORT/)
    } finally {
      host.teardown()
    }
  })
}

// ---------------------------------------------------------------------------
// prompt 中转（dsh 通道）与配置解析
// ---------------------------------------------------------------------------

function definePromptRelayTests(workerPath, workerPromptPath) {
  const STDIN_PREFIX = '[prompt-worker] stdin:'

  /** 从 lastStderr 里取出 worker 回显的 stdin 响应信封。 */
  function echoedEnvelopes(plugin) {
    return plugin.lastStderr.toArray()
      .filter((line) => line.startsWith(STDIN_PREFIX))
      .map((line) => JSON.parse(line.slice(STDIN_PREFIX.length)))
  }

  test('resolveWorkerConfig：新键默认值与 family→gpio 兼容映射', () => {
    const cfg = resolveWorkerConfig({})
    assert.equal(cfg.llm, 'dsh')
    assert.equal(cfg.promptAddr, '127.0.0.1:7422')
    assert.equal(cfg.promptTimeoutMs, 300000)
    assert.equal(cfg.gpio, null)
    assert.equal(resolveWorkerConfig({ family: 'esp32' }).gpio, 'esp32')
    assert.equal(resolveWorkerConfig({ family: 'esp32', gpio: 'stm32f1' }).gpio, 'stm32f1')
    assert.equal(resolveWorkerConfig({ gpio: '' }).gpio, null)
    assert.equal(resolveWorkerConfig({ llm: 'router' }).llm, 'router')
    assert.equal(resolveWorkerConfig({ llm: 'bogus' }).llm, 'dsh')
    assert.equal(resolveWorkerConfig({ promptTimeoutMs: 10 }).promptTimeoutMs, 300000)
    assert.equal(resolveWorkerConfig({ promptTimeoutMs: 1500 }).promptTimeoutMs, 1500)
    assert.equal(resolveWorkerConfig({ promptAddr: '  ' }).promptAddr, '127.0.0.1:7422')
  })

  test('splitHostPort / parsePromptRequest：纯函数行为', () => {
    assert.deepEqual(splitHostPort('127.0.0.1:7422'), { host: '127.0.0.1', port: 7422 })
    assert.deepEqual(splitHostPort('[::1]:7422'), { host: '::1', port: 7422 })
    assert.equal(splitHostPort('localhost'), null)
    assert.equal(splitHostPort(':7422'), null)
    assert.equal(splitHostPort('host:'), null)
    assert.equal(splitHostPort('host:0'), null)
    assert.equal(splitHostPort('host:99999'), null)
    assert.deepEqual(parsePromptRequest('  {"id":7,"method":"prompt","params":{"text":"hi"}}  '), {
      id: 7,
      raw: '{"id":7,"method":"prompt","params":{"text":"hi"}}',
    })
    assert.equal(parsePromptRequest('this-line-is-not-json'), null)
    assert.equal(parsePromptRequest('{"id":7,"method":"workers","params":{}}'), null)
    assert.equal(parsePromptRequest('{"method":"prompt","params":{}}'), null)
    assert.equal(parsePromptRequest('{"id":"x","method":"prompt","params":{}}'), null)
    assert.equal(parsePromptRequest('{"id":7,"method":"prompt"}'), null)
    assert.equal(parsePromptRequest('{"id":7,"method":"prompt","params":"text"}'), null)
  })

  test('worker 插件（dsh 通道）：prompt 请求经假 ingress 中转，响应原样回投 worker stdin', async () => {
    const ingress = createFakeIngress()
    const port = await listen(ingress.server)
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'dsh',
      promptAddr: `127.0.0.1:${port}`,
      promptTimeoutMs: 5000,
    })
    let seenArgs = null
    plugin.workerSpawnTarget = (bin, args) => {
      seenArgs = args
      return {
        command: process.execPath,
        args: [workerPromptPath, ...args],
        env: { ...process.env, FAKE_PROMPT_IDS: '7' },
      }
    }
    host.start()
    try {
      await waitFor(() => plugin.child !== null, { label: 'worker spawn' })
      // argv：默认通道 dsh、不带 --prompt-addr、GPIO 默认关闭（无 --gpio/--family）。
      assert.deepEqual(seenArgs, ['connect', '127.0.0.1:7421', '--worker-id', 'pc-worker', '--llm', 'dsh'])
      await waitFor(() => ingress.requests.length >= 1, { label: 'ingress received request' })
      assert.equal(ingress.requests[0], '{"id":7,"method":"prompt","params":{"text":"hello-7"}}')
      await waitFor(() => echoedEnvelopes(plugin).length >= 1, { label: 'response echoed from worker stdin' })
      const envelopes = echoedEnvelopes(plugin)
      assert.deepEqual(envelopes[0], {
        id: 7,
        ok: true,
        result: {
          answer: 'pong:hello-7',
          status: 'completed',
          steps: 2,
          usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
        },
      })
      assert.equal(plugin.pendingPrompts.size, 0, 'prompt finished; no pending entry left')
      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.equal(status.llm, 'dsh')
    } finally {
      host.teardown()
      await closeServer(ingress.server)
    }
    assert.equal(plugin.stopped, true)
    assert.equal(plugin.pendingPrompts.size, 0)
  })

  test('worker 插件（dsh 通道）：并发 prompt 各自独立连接、id 各自匹配', async () => {
    const ingress = createFakeIngress((id) => (id === 3 ? 200 : 0))
    const port = await listen(ingress.server)
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'dsh',
      promptAddr: `127.0.0.1:${port}`,
      promptTimeoutMs: 5000,
    })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPromptPath, ...args],
      env: { ...process.env, FAKE_PROMPT_IDS: '3,9' },
    })
    host.start()
    try {
      await waitFor(() => plugin.child !== null, { label: 'worker spawn' })
      await waitFor(() => echoedEnvelopes(plugin).length >= 2, { label: 'both responses echoed' })
      const envelopes = echoedEnvelopes(plugin)
      const byId = new Map(envelopes.map((env) => [env.id, env]))
      assert.equal(byId.size, 2)
      assert.equal(byId.get(9).result.answer, 'pong:hello-9')
      assert.equal(byId.get(3).result.answer, 'pong:hello-3')
      assert.equal(ingress.connections.length, 2, 'one connection per prompt request')
      assert.equal(plugin.pendingPrompts.size, 0)
    } finally {
      host.teardown()
      await closeServer(ingress.server)
    }
  })

  test('worker 插件（dsh 通道）：ingress 不可达 → unreachable 错误信封回投', async () => {
    // 先占一个临时端口再关掉监听，保证连接被拒绝。
    const probe = net.createServer(() => {})
    const port = await listen(probe)
    await closeServer(probe)
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'dsh',
      promptAddr: `127.0.0.1:${port}`,
      promptTimeoutMs: 5000,
    })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPromptPath, ...args],
      env: { ...process.env, FAKE_PROMPT_IDS: '9' },
    })
    host.start()
    try {
      await waitFor(() => plugin.child !== null, { label: 'worker spawn' })
      await waitFor(
        () => echoedEnvelopes(plugin).some((env) => env.error?.code === 'unreachable'),
        { timeoutMs: 15000, label: 'unreachable envelope written back' },
      )
      const envelope = echoedEnvelopes(plugin).find((env) => env.error?.code === 'unreachable')
      assert.equal(envelope.id, 9)
      assert.equal(envelope.ok, false)
      assert.ok(typeof envelope.error.message === 'string' && envelope.error.message.length > 0)
      assert.equal(plugin.pendingPrompts.size, 0)
    } finally {
      host.teardown()
    }
  })

  test('worker 插件（dsh 通道）：ingress 不应答 → timeout 错误信封回投', async () => {
    const server = net.createServer(() => { /* 接受连接但永不回答 */ })
    const port = await listen(server)
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'dsh',
      promptAddr: `127.0.0.1:${port}`,
      promptTimeoutMs: 1000,
    })
    plugin.workerSpawnTarget = (bin, args) => ({
      command: process.execPath,
      args: [workerPromptPath, ...args],
      env: { ...process.env, FAKE_PROMPT_IDS: '11' },
    })
    host.start()
    try {
      await waitFor(() => plugin.child !== null, { label: 'worker spawn' })
      await waitFor(
        () => echoedEnvelopes(plugin).some((env) => env.error?.code === 'timeout'),
        { timeoutMs: 15000, label: 'timeout envelope written back' },
      )
      const envelope = echoedEnvelopes(plugin).find((env) => env.error?.code === 'timeout')
      assert.equal(envelope.id, 11)
      assert.equal(envelope.ok, false)
      assert.match(envelope.error.message, /1000ms/)
      assert.equal(plugin.pendingPrompts.size, 0)
    } finally {
      host.teardown()
      await closeServer(server)
    }
  })

  test('worker 插件（off 通道）：stdout 的 prompt JSON 行只记日志，不建连接', async () => {
    const ingress = createFakeIngress()
    const port = await listen(ingress.server)
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'off',
      promptAddr: `127.0.0.1:${port}`,
    })
    let seenArgs = null
    plugin.workerSpawnTarget = (bin, args) => {
      seenArgs = args
      return {
        command: process.execPath,
        args: [workerPromptPath, ...args],
        env: { ...process.env, FAKE_PROMPT_IDS: '5' },
      }
    }
    host.start()
    try {
      await waitFor(() => plugin.child !== null, { label: 'worker spawn' })
      assert.deepEqual(seenArgs, ['connect', '127.0.0.1:7421', '--worker-id', 'pc-worker', '--llm', 'off'])
      await waitFor(
        () => host.entries.some(([level, message]) => level === 'info' && message.includes('[worker stdout] {"id":5,"method":"prompt"')),
        { label: 'prompt line logged instead of relayed' },
      )
      await new Promise((resolve) => setTimeout(resolve, 150))
      assert.equal(ingress.connections.length, 0, 'no ingress connection in off mode')
      assert.equal(plugin.pendingPrompts.size, 0)
    } finally {
      host.teardown()
      await closeServer(ingress.server)
    }
  })

  test('worker 插件：argv 反映 llm=router 的 --prompt-addr 与 --gpio（family 兼容）', async () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'router',
      promptAddr: '192.0.2.10:7422',
      family: 'esp32',
    })
    let seenArgs = null
    plugin.workerSpawnTarget = (bin, args) => {
      seenArgs = args
      return {
        command: process.execPath,
        args: [workerPath, ...args],
        env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000' },
      }
    }
    host.start()
    try {
      await waitFor(() => seenArgs !== null, { label: 'worker spawn' })
      assert.deepEqual(seenArgs, [
        'connect', '127.0.0.1:7421', '--worker-id', 'pc-worker',
        '--llm', 'router', '--prompt-addr', '192.0.2.10:7422',
        '--gpio', 'esp32',
      ])
    } finally {
      host.teardown()
    }
  })

  test('prompt 中转单元：timeout 触发与 dispose 清理（aborted）不泄漏挂起项', async () => {
    const server = net.createServer(() => { /* 接受但不回答 */ })
    const port = await listen(server)
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      llm: 'dsh',
      promptAddr: `127.0.0.1:${port}`,
      promptTimeoutMs: 1000,
    })
    // 不跑 effect（不 spawn）：直接驱动中转单元。
    plugin.relayPrompt({ id: 43, raw: '{"id":43,"method":"prompt","params":{"text":"x"}}' })
    assert.equal(plugin.pendingPrompts.size, 1)
    await waitFor(
      () => host.entries.some(([level, message]) => level === 'warn' && message.includes('#43 failed') && message.includes('timed out')),
      { label: 'timeout failure logged' },
    )
    assert.equal(plugin.pendingPrompts.size, 0)
    plugin.relayPrompt({ id: 44, raw: '{"id":44,"method":"prompt","params":{"text":"y"}}' })
    assert.equal(plugin.pendingPrompts.size, 1)
    plugin.stop()
    assert.equal(plugin.pendingPrompts.size, 0, 'dispose clears pending prompts')
    await closeServer(server)
  })
}

// ---------------------------------------------------------------------------
// worker→DSH 工具桥（config.dshTools）
// ---------------------------------------------------------------------------

function defineDshToolsBridgeTests(workerPath, workerDshPath) {
  /** 桥 worker 回显的 stdin 行前缀。 */
  const DSH_STDIN_PREFIX = '[dsh-worker] stdin:'

  /** 直接驱动桥单元（不 spawn）：覆写 stdin 写入以截获回投信封。 */
  function createBridgePlugin(host, config = {}, dshTools = {}) {
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      autoConnect: false,
      ...config,
      dshTools: { enabled: true, ...dshTools },
    })
    const written = []
    plugin.writeWorkerStdin = (chunk) => {
      written.push(String(chunk))
      return true
    }
    const envelopes = () => written.map((chunk) => JSON.parse(chunk))
    const waitEnvelope = async (id) => {
      await waitFor(() => envelopes().some((envelope) => envelope.id === id), { label: 'bridge response #' + id })
      return envelopes().find((envelope) => envelope.id === id)
    }
    return { plugin, written, envelopes, waitEnvelope }
  }

  /** 成功 execute 结果（value + content text）。 */
  function successResult(input, { value = { ok: true }, text = 'ok' } = {}) {
    return {
      results: [{ callId: input.calls[0].id, result: { content: [{ type: 'text', text }], value } }],
      additionalContexts: [],
      concluded: false,
    }
  }

  test('resolveWorkerConfig：dshTools 默认值与归一化（含空 preset 语义）', () => {
    const defaults = resolveWorkerConfig({}).dshTools
    assert.deepEqual(defaults, {
      enabled: false,
      allow: ['read', 'glob', 'grep'],
      deny: [],
      cwd: '',
      agentPreset: 'standard',
      maxConcurrent: 1,
      timeoutMs: 300000,
      maxResponseBytes: 65536,
    })
    assert.deepEqual(defaults.allow, [...DSH_TOOLS_DEFAULTS.allow])
    assert.deepEqual(defaults.deny, [])
    assert.equal(resolveWorkerConfig({ dshTools: { enabled: true } }).dshTools.enabled, true)
    assert.equal(resolveWorkerConfig({ dshTools: { enabled: 1 } }).dshTools.enabled, false, 'only literal true enables')
    assert.deepEqual(resolveWorkerConfig({ dshTools: { allow: [' read ', '', 7, 'grep'] } }).dshTools.allow, ['read', 'grep'])
    assert.deepEqual(resolveWorkerConfig({ dshTools: { allow: [] } }).dshTools.allow, [], 'explicit empty allow = allow nothing')
    assert.deepEqual(resolveWorkerConfig({ dshTools: { allow: 'read' } }).dshTools.allow, ['read', 'glob', 'grep'], 'non-array falls back to default')
    assert.deepEqual(resolveWorkerConfig({ dshTools: { deny: ['shell', ''] } }).dshTools.deny, ['shell'])
    assert.equal(resolveWorkerConfig({ dshTools: { cwd: ' D:/proj ' } }).dshTools.cwd, 'D:/proj')
    assert.equal(resolveWorkerConfig({ dshTools: { cwd: '  ' } }).dshTools.cwd, '')
    assert.equal(resolveWorkerConfig({ dshTools: { agentPreset: '' } }).dshTools.agentPreset, '', 'explicit empty preset = no preset')
    assert.equal(resolveWorkerConfig({ dshTools: { agentPreset: '  ' } }).dshTools.agentPreset, '')
    assert.equal(resolveWorkerConfig({ dshTools: { maxConcurrent: 0 } }).dshTools.maxConcurrent, 1)
    assert.equal(resolveWorkerConfig({ dshTools: { maxConcurrent: 99 } }).dshTools.maxConcurrent, 8)
    assert.equal(resolveWorkerConfig({ dshTools: { maxConcurrent: 2.7 } }).dshTools.maxConcurrent, 2)
    assert.equal(resolveWorkerConfig({ dshTools: { timeoutMs: 10 } }).dshTools.timeoutMs, 1000)
    assert.equal(resolveWorkerConfig({ dshTools: { timeoutMs: 9999999 } }).dshTools.timeoutMs, 600000)
    assert.equal(resolveWorkerConfig({ dshTools: { maxResponseBytes: 1 } }).dshTools.maxResponseBytes, 1024)
    assert.equal(resolveWorkerConfig({ dshTools: { maxResponseBytes: 9999999 } }).dshTools.maxResponseBytes, 262144)
    assert.deepEqual(resolveWorkerConfig({ dshTools: true }).dshTools, resolveWorkerConfig({}).dshTools)
    // 其余键保持旧行为（回归）
    assert.equal(resolveWorkerConfig({ dshTools: { enabled: true } }).autoConnect, true)
  })

  test('parseDshToolRequest：dsh_tool / dsh_tools / dsh_cancel 解析', () => {
    assert.deepEqual(
      parseDshToolRequest('{"id":7,"method":"dsh_tool","params":{"tool":"read","arguments":{"path":"a"},"timeout_ms":60000}}'),
      { kind: 'tool', id: 7, tool: 'read', arguments: { path: 'a' }, timeoutMs: 60000 },
    )
    assert.deepEqual(
      parseDshToolRequest('{"id":10,"method":"dsh_tool","params":{"tool":"read"}}'),
      { kind: 'tool', id: 10, tool: 'read', arguments: {}, timeoutMs: null },
    )
    assert.deepEqual(parseDshToolRequest('  {"id":8,"method":"dsh_tools","params":{}}  '), { kind: 'tools', id: 8 })
    assert.deepEqual(parseDshToolRequest('{"id":9,"method":"dsh_tools"}'), { kind: 'tools', id: 9 })
    assert.deepEqual(parseDshToolRequest('{"method":"dsh_cancel","params":{"id":7}}'), { kind: 'cancel', id: null, targetId: 7 })
    assert.deepEqual(parseDshToolRequest('{"id":11,"method":"dsh_cancel","params":{"id":7}}'), { kind: 'cancel', id: 11, targetId: 7 })
    assert.equal(parseDshToolRequest('{"id":2,"method":"dsh_tool","params":{"tool":""}}').tool, '')
    assert.equal(parseDshToolRequest('{"id":3,"method":"dsh_tool","params":{"tool":"read","timeout_ms":5}}').timeoutMs, 1000)
    assert.equal(parseDshToolRequest('{"id":4,"method":"dsh_tool","params":{"tool":"read","timeout_ms":9e9}}').timeoutMs, 600000)
    // 非桥行 / 无法回投的行一律 null（prompt 行不受影响）
    assert.equal(parseDshToolRequest('not-json'), null)
    assert.equal(parseDshToolRequest('{"id":1,"method":"prompt","params":{"text":"hi"}}'), null)
    assert.equal(parseDshToolRequest('{"method":"dsh_tool","params":{"tool":"read"}}'), null)
    assert.equal(parseDshToolRequest('{"id":1,"method":"dsh_cancel","params":{}}'), null)
    assert.equal(parseDshToolRequest('{"id":1,"method":"dsh_cancel"}'), null)
    assert.equal(parseDshToolRequest('{"id":1,"method":"other","params":{}}'), null)
  })

  test('worker 插件：dshTools.enabled 追加 --dsh-tools 且 status 暴露桥状态', async () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      dshTools: { enabled: true, allow: ['read'], maxConcurrent: 2 },
    })
    let seenArgs = null
    plugin.workerSpawnTarget = (bin, args) => {
      seenArgs = args
      return {
        command: process.execPath,
        args: [workerPath, ...args],
        env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000' },
      }
    }
    host.start()
    try {
      await waitFor(() => seenArgs !== null, { label: 'worker spawn with dshTools' })
      assert.deepEqual(seenArgs, ['connect', '127.0.0.1:7421', '--worker-id', 'pc-worker', '--llm', 'dsh', '--dsh-tools'])
      for (const def of host.tools.values()) assertToolDefinition(def)
      const status = await host.tools.get('sekai_worker_status').execute({}, {})
      assert.deepEqual(status.dshTools, { enabled: true, allow: ['read'], inFlight: 0 })
    } finally {
      host.teardown()
    }
  })

  test('DSH 工具桥：dsh_tools 清单 + 成功 dsh_tool 信封（bridge agent 懒创建）', async () => {
    const host = createFakeHost()
    host.agents.listValue = [{ session: { header: { cwd: 'D:/work/main' } } }]
    const executed = []
    host.toolsService.executeImpl = async (input) => {
      executed.push(input)
      return successResult(input, { value: { lines: 3 }, text: 'file body' })
    }
    const { plugin, envelopes, waitEnvelope } = createBridgePlugin(host)
    try {
      plugin.handleWorkerStdoutLine('{"id":10,"method":"dsh_tools","params":{}}')
      const listed = await waitEnvelope(10)
      assert.equal(listed.ok, true)
      assert.deepEqual(listed.result.tools.map((tool) => tool.name).sort(), ['glob', 'grep', 'read'])
      assert.equal(listed.result.count, 3)
      assert.equal(host.agents.created.length, 1)
      assert.equal(host.agents.created[0].meta.cwd, 'D:/work/main', 'bridge agent cwd = main session cwd')
      assert.equal(host.agents.created[0].meta.agentPreset, 'standard')
      assert.ok(host.agents.created[0].sessionId.startsWith('sekai-dsh-tools-'))

      plugin.handleWorkerStdoutLine('{"id":11,"method":"dsh_tool","params":{"tool":"read","arguments":{"path":"README.md"}}}')
      const called = await waitEnvelope(11)
      assert.equal(called.ok, true)
      assert.deepEqual(called.result, { is_error: false, value: { lines: 3 }, text: 'file body', truncated: false })
      assert.equal(executed.length, 1)
      assert.equal(executed[0].agent.id, host.agents.created[0].sessionId)
      assert.deepEqual(executed[0].calls, [{ id: 'dsh-11', name: 'read', arguments: '{"path":"README.md"}' }])
      assert.equal(executed[0].maxParallelToolCalls, 1)
      assert.ok(executed[0].signal instanceof AbortSignal)

      plugin.handleWorkerStdoutLine('{"id":12,"method":"dsh_tool","params":{"tool":"glob"}}')
      await waitEnvelope(12)
      assert.equal(host.agents.created.length, 1, 'bridge agent 懒创建且复用')
      assert.equal(envelopes().length, 3)
    } finally {
      plugin.stop()
    }
  })

  test('DSH 工具桥：工具自身失败 → ok:true + is_error:true', async () => {
    const host = createFakeHost()
    let attempt = 0
    host.toolsService.executeImpl = async (input) => {
      attempt += 1
      if (attempt === 1) {
        return {
          results: [{
            callId: input.calls[0].id,
            result: {
              isError: true,
              content: [{ type: 'text', text: 'boom: denied' }],
              error: { message: 'boom: denied', info: { name: 'PermissionError', code: 'E_PERM' } },
            },
          }],
        }
      }
      return { results: [{ callId: input.calls[0].id, result: { isError: true, content: [], error: { message: 'no text blocks' } } }] }
    }
    const { plugin, waitEnvelope } = createBridgePlugin(host)
    try {
      plugin.handleWorkerStdoutLine('{"id":13,"method":"dsh_tool","params":{"tool":"read"}}')
      const failed = await waitEnvelope(13)
      assert.equal(failed.ok, true, 'tool failure stays in a success envelope')
      assert.deepEqual(failed.result, { is_error: true, error: { name: 'PermissionError', code: 'E_PERM' }, text: 'boom: denied', truncated: false })
      plugin.handleWorkerStdoutLine('{"id":14,"method":"dsh_tool","params":{"tool":"read"}}')
      const fallback = await waitEnvelope(14)
      assert.equal(fallback.result.error.name, 'ToolError')
      assert.equal(fallback.result.error.code, 'tool_error')
      assert.equal(fallback.result.text, 'no text blocks')
    } finally {
      plugin.stop()
    }
  })

  test('DSH 工具桥：allowlist / deny / 硬拒绝 / 空工具名', async () => {
    const host = createFakeHost()
    let executed = 0
    host.toolsService.executeImpl = async (input) => { executed += 1; return successResult(input) }
    const a = createBridgePlugin(host, {}, { allow: ['glob'] })
    try {
      a.plugin.handleWorkerStdoutLine('{"id":20,"method":"dsh_tool","params":{"tool":"read"}}')
      const denied = await a.waitEnvelope(20)
      assert.equal(denied.ok, false)
      assert.equal(denied.error.code, 'policy_denied')
      assert.match(denied.error.message, /dshTools[.]allow/)
      assert.equal(executed, 0)
    } finally {
      a.plugin.stop()
    }

    const host2 = createFakeHost()
    const b = createBridgePlugin(host2, {}, { allow: ['read', 'glob'], deny: ['glob'] })
    try {
      b.plugin.handleWorkerStdoutLine('{"id":21,"method":"dsh_tool","params":{"tool":"glob"}}')
      const deniedByDeny = await b.waitEnvelope(21)
      assert.equal(deniedByDeny.ok, false)
      assert.equal(deniedByDeny.error.code, 'policy_denied')
      assert.match(deniedByDeny.error.message, /dshTools[.]deny/)
      b.plugin.handleWorkerStdoutLine('{"id":22,"method":"dsh_tools"}')
      const listed = await b.waitEnvelope(22)
      assert.deepEqual(listed.result.tools.map((tool) => tool.name), ['read'])
    } finally {
      b.plugin.stop()
    }

    const host3 = createFakeHost()
    const c = createBridgePlugin(host3, {}, { allow: ['run_code', 'sekai_worker_status', 'read'] })
    try {
      for (const [id, tool] of [[23, 'run_code'], [24, 'sekai_worker_status']]) {
        c.plugin.handleWorkerStdoutLine(JSON.stringify({ id, method: 'dsh_tool', params: { tool } }))
        const hard = await c.waitEnvelope(id)
        assert.equal(hard.ok, false)
        assert.equal(hard.error.code, 'policy_denied')
        assert.match(hard.error.message, /always denied/)
      }
      c.plugin.handleWorkerStdoutLine('{"id":25,"method":"dsh_tools"}')
      const listed = await c.waitEnvelope(25)
      assert.deepEqual(listed.result.tools.map((tool) => tool.name), ['read'])
      c.plugin.handleWorkerStdoutLine('{"id":26,"method":"dsh_tool","params":{}}')
      const invalid = await c.waitEnvelope(26)
      assert.equal(invalid.ok, false)
      assert.equal(invalid.error.code, 'invalid_arguments')
    } finally {
      c.plugin.stop()
    }
  })

  test('DSH 工具桥：definitions 不可见 → unknown_tool', async () => {
    const host = createFakeHost()
    host.toolsService.definitionsImpl = () => [{ name: 'read', description: 'Read a file.' }]
    let executed = 0
    host.toolsService.executeImpl = async (input) => { executed += 1; return successResult(input) }
    const { plugin, waitEnvelope } = createBridgePlugin(host, {}, { allow: ['read', 'grep'] })
    try {
      plugin.handleWorkerStdoutLine('{"id":30,"method":"dsh_tools"}')
      const listed = await waitEnvelope(30)
      assert.deepEqual(listed.result.tools.map((tool) => tool.name), ['read'])
      plugin.handleWorkerStdoutLine('{"id":31,"method":"dsh_tool","params":{"tool":"grep"}}')
      const missing = await waitEnvelope(31)
      assert.equal(missing.ok, false)
      assert.equal(missing.error.code, 'unknown_tool')
      assert.equal(executed, 0)
    } finally {
      plugin.stop()
    }
  })

  test('DSH 工具桥：disabled 拒答；llm=off 仍处理桥请求', async () => {
    const host = createFakeHost()
    const plugin = new SekaiWorkerPlugin(host.ctx, { workerBin: 'unused-sekai-worker', autoConnect: false })
    const written = []
    plugin.writeWorkerStdin = (chunk) => { written.push(String(chunk)); return true }
    try {
      plugin.handleWorkerStdoutLine('{"id":40,"method":"dsh_tools"}')
      plugin.handleWorkerStdoutLine('{"id":41,"method":"dsh_tool","params":{"tool":"read"}}')
      plugin.handleWorkerStdoutLine('{"method":"dsh_cancel","params":{"id":40}}')
      assert.equal(written.length, 2, '无 id 的 cancel 通知不回包')
      assert.deepEqual(written.map((chunk) => JSON.parse(chunk).error.code), ['disabled', 'disabled'])
      assert.equal(host.agents.created.length, 0)
      assert.equal(host.toolsService.lastExecute, null)
    } finally {
      plugin.stop()
    }

    const host2 = createFakeHost()
    host2.toolsService.executeImpl = async (input) => successResult(input)
    const off = createBridgePlugin(host2, { llm: 'off' })
    try {
      off.plugin.handleWorkerStdoutLine('{"id":42,"method":"dsh_tool","params":{"tool":"read"}}')
      const ok = await off.waitEnvelope(42)
      assert.equal(ok.ok, true)
      assert.equal(ok.result.is_error, false)
    } finally {
      off.plugin.stop()
    }
  })

  test('DSH 工具桥：超时 → timeout 信封并 abort signal', async () => {
    const host = createFakeHost()
    let signal = null
    host.toolsService.executeImpl = (input) => {
      signal = input.signal
      return new Promise((resolve, reject) => {
        input.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })))
      })
    }
    const { plugin, waitEnvelope } = createBridgePlugin(host, {}, { timeoutMs: 1000 })
    try {
      plugin.handleWorkerStdoutLine('{"id":50,"method":"dsh_tool","params":{"tool":"read"}}')
      const envelope = await waitEnvelope(50)
      assert.equal(envelope.ok, false)
      assert.equal(envelope.error.code, 'timeout')
      assert.match(envelope.error.message, /1000ms/)
      assert.ok(signal.aborted, 'timeout aborts the tool signal')
      assert.equal(plugin.pendingDshTools.size, 0)
    } finally {
      plugin.stop()
    }
  })

  test('DSH 工具桥：dsh_cancel abort 在途请求；未知目标回 cancelled:false', async () => {
    const host = createFakeHost()
    let started = false
    let signal = null
    host.toolsService.executeImpl = (input) => {
      started = true
      signal = input.signal
      return new Promise((resolve, reject) => {
        input.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })))
      })
    }
    const { plugin, written, waitEnvelope } = createBridgePlugin(host)
    try {
      plugin.handleWorkerStdoutLine('{"id":60,"method":"dsh_tool","params":{"tool":"read"}}')
      await waitFor(() => started, { label: 'execute started' })
      plugin.handleWorkerStdoutLine('{"method":"dsh_cancel","params":{"id":60}}')
      const cancelled = await waitEnvelope(60)
      assert.equal(cancelled.ok, false)
      assert.equal(cancelled.error.code, 'cancelled')
      assert.ok(signal.aborted)
      assert.equal(written.length, 1, '无顶层 id 的 cancel 通知不回包')
      plugin.handleWorkerStdoutLine('{"id":61,"method":"dsh_cancel","params":{"id":60}}')
      const ack = await waitEnvelope(61)
      assert.deepEqual(ack, { id: 61, ok: true, result: { cancelled: false } })
      assert.equal(plugin.pendingDshTools.size, 0)
    } finally {
      plugin.stop()
    }
  })

  test('DSH 工具桥：bridge agent 创建失败 → 去 preset 重试 / no_agent', async () => {
    const host = createFakeHost()
    let attempts = 0
    host.agents.createImpl = async (options) => {
      attempts += 1
      if (attempts === 1) throw new Error('unknown agent preset standard')
      return { agent: { id: options.sessionId, session: { header: { ...(options.meta ?? {}) } } }, dispose: async () => {} }
    }
    host.toolsService.executeImpl = async (input) => successResult(input)
    const { plugin, waitEnvelope } = createBridgePlugin(host)
    try {
      plugin.handleWorkerStdoutLine('{"id":70,"method":"dsh_tool","params":{"tool":"read"}}')
      const ok = await waitEnvelope(70)
      assert.equal(ok.ok, true)
      assert.equal(attempts, 2)
      assert.equal(host.agents.created[0].meta.agentPreset, 'standard')
      assert.equal(host.agents.created[1].meta.agentPreset, undefined, 'retry drops the preset')
    } finally {
      plugin.stop()
    }

    const host2 = createFakeHost()
    let attempts2 = 0
    host2.agents.createImpl = async () => { attempts2 += 1; throw new Error('agent service boom') }
    const failed = createBridgePlugin(host2)
    try {
      failed.plugin.handleWorkerStdoutLine('{"id":71,"method":"dsh_tool","params":{"tool":"read"}}')
      const envelope = await failed.waitEnvelope(71)
      assert.equal(envelope.ok, false)
      assert.equal(envelope.error.code, 'no_agent')
      assert.equal(attempts2, 2, 'preset 失败后不带 preset 重试一次')
      assert.equal(host2.toolsService.lastExecute, null)
    } finally {
      failed.plugin.stop()
    }
  })

  test('DSH 工具桥：maxConcurrent 串行化，stop/退出清理在途请求', async () => {
    const host = createFakeHost()
    const resolvers = []
    host.toolsService.executeImpl = (input) => new Promise((resolve) => {
      resolvers.push(() => resolve(successResult(input)))
    })
    const { plugin, waitEnvelope } = createBridgePlugin(host, {}, { maxConcurrent: 1 })
    try {
      plugin.handleWorkerStdoutLine('{"id":80,"method":"dsh_tool","params":{"tool":"read"}}')
      plugin.handleWorkerStdoutLine('{"id":81,"method":"dsh_tool","params":{"tool":"grep"}}')
      await waitFor(() => resolvers.length === 1, { label: 'first tool started' })
      assert.equal(plugin.pendingDshTools.size, 2)
      assert.equal(plugin.dshToolsRunning, 1)
      resolvers[0]()
      await waitEnvelope(80)
      await waitFor(() => resolvers.length === 2, { label: 'second tool started after first finished' })
      resolvers[1]()
      await waitEnvelope(81)
      assert.equal(plugin.pendingDshTools.size, 0)
    } finally {
      plugin.stop()
    }

    const host2 = createFakeHost()
    host2.toolsService.executeImpl = (input) => new Promise((resolve, reject) => {
      input.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })))
    })
    const disposing = createBridgePlugin(host2)
    disposing.plugin.handleWorkerStdoutLine('{"id":82,"method":"dsh_tool","params":{"tool":"read"}}')
    await waitFor(() => disposing.plugin.dshToolsRunning === 1, { label: 'tool running before dispose' })
    disposing.plugin.stop()
    const cancelled = await disposing.waitEnvelope(82)
    assert.equal(cancelled.error.code, 'cancelled')
    assert.equal(disposing.plugin.pendingDshTools.size, 0)
    assert.equal(host2.agents.disposed.length, 1, 'bridge agent disposed on stop')

    const host3 = createFakeHost()
    host3.toolsService.executeImpl = (input) => new Promise((resolve, reject) => {
      input.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })))
    })
    const exited = createBridgePlugin(host3)
    exited.plugin.handleWorkerStdoutLine('{"id":83,"method":"dsh_tool","params":{"tool":"read"}}')
    await waitFor(() => exited.plugin.dshToolsRunning === 1, { label: 'tool running before exit' })
    exited.plugin.stopped = true
    exited.plugin.manualStopped = true
    exited.plugin.handleChildExit(null, { code: 1, signal: null })
    assert.equal(exited.plugin.pendingDshTools.size, 0)
    assert.equal(exited.written.length, 0, 'worker 已亡不回投')
    exited.plugin.disposeBridgeAgent()
  })

  test('DSH 工具桥：maxResponseBytes 截断超长结果', async () => {
    const host = createFakeHost()
    host.toolsService.executeImpl = async (input) => successResult(input, { value: { big: 'v'.repeat(20000) }, text: 'x'.repeat(20000) })
    const { plugin, written, waitEnvelope } = createBridgePlugin(host, {}, { maxResponseBytes: 1024 })
    try {
      plugin.handleWorkerStdoutLine('{"id":90,"method":"dsh_tool","params":{"tool":"read"}}')
      const envelope = await waitEnvelope(90)
      assert.equal(envelope.ok, true)
      assert.equal(envelope.result.is_error, false)
      assert.equal(envelope.result.truncated, true)
      assert.equal(envelope.result.value, undefined)
      assert.ok(envelope.result.text.length < 20000)
      assert.ok(Buffer.byteLength(written[0], 'utf8') <= 1025, 'single JSONL line stays within maxResponseBytes')
    } finally {
      plugin.stop()
    }
  })

  test('DSH 工具桥：假 worker 端到端（--dsh-tools spawn → 回投 stdin）', async () => {
    const host = createFakeHost()
    host.toolsService.executeImpl = async (input) => successResult(input, { value: { ok: 1 }, text: 'e2e-ok' })
    const plugin = new SekaiWorkerPlugin(host.ctx, {
      workerBin: 'unused-sekai-worker',
      dshTools: { enabled: true },
    })
    let seenArgs = null
    plugin.workerSpawnTarget = (bin, args) => {
      seenArgs = args
      return {
        command: process.execPath,
        args: [workerDshPath, ...args],
        env: {
          ...process.env,
          FAKE_DSH_LINES: JSON.stringify([
            { id: 1, method: 'dsh_tools', params: {} },
            { id: 2, method: 'dsh_tool', params: { tool: 'read', arguments: { path: 'a.txt' } } },
          ]),
        },
      }
    }
    host.start()
    try {
      await waitFor(() => seenArgs !== null, { label: 'dsh worker spawn' })
      assert.ok(seenArgs.includes('--dsh-tools'))
      const echoed = () => plugin.lastStderr.toArray()
        .filter((line) => line.startsWith(DSH_STDIN_PREFIX))
        .map((line) => JSON.parse(line.slice(DSH_STDIN_PREFIX.length)))
      await waitFor(() => echoed().length >= 2, { label: 'two bridge responses echoed' })
      const byId = new Map(echoed().map((envelope) => [envelope.id, envelope]))
      assert.equal(byId.get(1).result.count, 3)
      assert.deepEqual(byId.get(2).result.value, { ok: 1 })
      assert.equal(byId.get(2).result.text, 'e2e-ok')
      assert.equal(byId.get(2).result.is_error, false)
    } finally {
      host.teardown()
    }
  })
}

function defineHotUpdateTests(servePath, workerPath, dir) {
  const home = join(dir, 'updates')
  const managed = (name) => join(home, 'sekai', 'bin', 'profiles', name)
  const hex = (character) => character.repeat(64)
  async function publish(profile, id, bundle, router = id, worker = id) {
    const base = managed(profile)
    const generation = hex(id)
    const deployed = join(base, 'generations', generation)
    const ext = process.platform === 'win32' ? '.exe' : ''
    await mkdir(deployed, { recursive: true })
    await Promise.all([
      writeFile(join(deployed, `sekai-router${ext}`), router),
      writeFile(join(deployed, `sekai-worker${ext}`), worker),
      writeFile(join(deployed, 'manifest.json'), JSON.stringify({
        version: 1, bundle: hex(bundle), binaries: { 'sekai-router': hex(router), 'sekai-worker': hex(worker) },
      })),
    ])
    await writeFile(join(base, 'next.json'), JSON.stringify({ version: 1, generation }))
    await rename(join(base, 'next.json'), join(base, 'current.json'))
    return generation
  }

  test('hot deployment: changed binary replaces Router after exit and replays policy', async () => {
    const profile = 'binary-only'
    const initial = await publish(profile, '1', 'a')
    const root = { get: (key) => key === 'profileContext' ? { home, name: profile } : undefined }
    const host = createFakeHost(root)
    const portServer = net.createServer()
    const port = await listen(portServer)
    await closeServer(portServer)
    const boundServePath = join(dir, 'bound-serve.mjs')
    const script = await readFile(servePath, 'utf8')
    await writeFile(boundServePath, `import net from 'node:net'\nconst owner = net.createServer()\nawait new Promise((ok, fail) => owner.once('error', fail).listen(${port}, '127.0.0.1', ok))\n` + script)
    const router = new SekaiRouterPlugin(host.ctx, { policy: { allowedTasks: ['blink'] } })
    const worker = new SekaiWorkerPlugin(host.ctx, { autoConnect: true })
    const spawns = []
    router.serveSpawnTarget = (bin, args) => {
      spawns.push(bin)
      return { command: process.execPath, args: [boundServePath, ...args] }
    }
    worker.workerSpawnTarget = (_, args) => ({
      command: process.execPath, args: [workerPath, ...args],
      env: { ...process.env, FAKE_WORKER_HOLD: '1', FAKE_WORKER_LIFETIME_MS: '600000' },
    })
    host.start()
    try {
      await waitFor(() => router.state.ready && worker.child?.pid, { label: 'both started' })
      const oldRouter = router.proc
      const oldWorker = worker.child
      assert.equal((await router.statusValue()).binaryGeneration, initial)
      await publish('other-profile', '9', 'f')
      const generation = await publish(profile, '2', 'a', '2', '1')
      await waitFor(() => router.binaryTarget?.generation === generation && router.state.ready, { label: 'updated Router reclaimed port' })
      assert.ok(oldRouter.exited)
      assert.notEqual(router.proc.pid, oldRouter.pid)
      assert.equal(worker.child, oldWorker, 'unchanged Worker binary is not interrupted')
      assert.equal(spawns.length, 2)
      assert.deepEqual((await router.proc.request('policy.get', {})).allowed_tasks, ['blink'])
      assert.equal((await router.statusValue()).binaryGeneration, generation)
    } finally {
      await host.teardown()
    }
  })

  test('hot bundle update hands over a manually connected Worker and preserves a manual disconnect', async () => {
    const profile = 'bundle-update'
    await publish(profile, '1', 'a')
    const stateFile = join(dir, 'manual-hot-worker-state.json')
    const address = '127.0.0.1:7411'
    let refresh, hostReady, current, reloads = 0, spawns = 0, fail = false, ready = false
    const entries = []
    const hmr = {
      async watchConfig(_, callback) { refresh = callback; return () => { refresh = undefined } },
      async reconcileProfile() {
        reloads++
        if (fail) throw new Error('synthetic HMR failure')
        const old = current.worker.child
        await current.host.teardown()
        if (old) assert.ok(old.exitCode != null || old.signalCode != null)
        mount(reloads === 1 ? false : true)
        return { warnings: [], pending: [] }
      },
    }
    const appReady = { onReady(callback) { hostReady = callback; return () => { hostReady = undefined } } }
    const root = {
      get: (key) => ({ profileContext: { home, name: profile }, appReady, hmr: ready ? hmr : undefined })[key],
      logger: { warn: (line) => entries.push(line) },
    }
    function mount(autoConnect) {
      const host = createFakeHost(root)
      const worker = new SekaiWorkerPlugin(host.ctx, { autoConnect, stateFile })
      worker.workerSpawnTarget = (_, args) => {
        spawns++
        return { command: process.execPath, args: [workerPath, ...args] }
      }
      current = { host, worker }
      host.start()
    }
    mount(false)
    try {
      assert.equal(refresh, undefined, 'wait for DSH services before choosing the watcher')
      ready = true
      hostReady()
      assert.equal(typeof refresh, 'function')
      assert.ok(!current.worker.child)
      await current.worker.connectWorker(address)
      const initial = await waitFor(() => current.worker.child?.pid, { label: 'manually started Worker' })
      fail = true
      await publish(profile, '2', 'b')
      await refresh()
      assert.equal(current.worker.child.pid, initial)
      assert.ok(entries.some((line) => line.includes('synthetic HMR failure')))
      fail = false
      const generation = await publish(profile, '3', 'c')
      await refresh()
      const replacement = await waitFor(() => current.worker.child?.pid, { label: 'manual Worker restarted by HMR' })
      assert.notEqual(replacement, initial)
      assert.equal(current.worker.routerAddr, address)
      assert.equal(current.worker.statusValue().binaryGeneration, generation)
      assert.equal(spawns, 2)
      await current.worker.disconnectWorker()
      await publish(profile, '4', 'd')
      await refresh()
      assert.equal(current.worker.child, null)
      assert.equal(spawns, 2)
    } finally {
      await current.host.teardown()
    }
  })
}

// ---------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------

async function main() {
  // 看门狗：保持事件循环存活。若某个测试的 await 永不返回且不再有定时器，
  // 事件循环会静默排空并以 exit 0 结束——看门狗把这种停滞变成显式失败。
  const watchdog = setTimeout(() => {
    console.error('smoke harness stalled: suite did not finish within 300s')
    process.exit(1)
  }, 300000)

  const dir = await mkdtemp(join(tmpdir(), 'sekai-dsh-smoke-'))
  // 隔离默认状态文件路径（$DSH_HOME/sekai/worker-state.json），绝不读写真实 ~/.dsh。
  process.env.DSH_HOME = join(dir, 'dsh-home')
  const servePath = join(dir, 'fake-serve.mjs')
  const workerPath = join(dir, 'fake-worker.mjs')
  const workerPromptPath = join(dir, 'fake-prompt-worker.mjs')
  const workerDshPath = join(dir, 'fake-dsh-worker.mjs')
  await writeFile(servePath, FAKE_SERVE, 'utf8')
  await writeFile(workerPath, FAKE_WORKER, 'utf8')
  await writeFile(workerPromptPath, FAKE_WORKER_PROMPT, 'utf8')
  await writeFile(workerDshPath, FAKE_WORKER_DSH, 'utf8')

  defineJsonlProcessTests(servePath)
  defineRouterPluginTests(servePath)
  defineWorkerPluginTests(workerPath)
  defineAutoConnectTests(workerPath, dir)
  definePromptRelayTests(workerPath, workerPromptPath)
  defineDshToolsBridgeTests(workerPath, workerDshPath)
  defineHotUpdateTests(servePath, workerPath, dir)

  const failures = []
  for (const { name, fn } of tests) {
    try {
      await fn()
      console.log(`ok - ${name}`)
    } catch (error) {
      failures.push({ name, error })
      console.error(`FAIL - ${name}`)
      console.error(`  ${error?.stack ?? error}`)
    }
  }

  await rm(dir, { recursive: true, force: true }).catch(() => {})

  if (failures.length > 0) {
    console.error(`\n${failures.length}/${tests.length} smoke tests failed`)
    clearTimeout(watchdog)
    process.exit(1)
  }
  console.log(`\nall ${tests.length} smoke tests passed`)
  clearTimeout(watchdog)
  process.exit(0)
}

main().catch((error) => {
  console.error(`smoke harness error: ${error?.stack ?? error}`)
  process.exit(1)
})
