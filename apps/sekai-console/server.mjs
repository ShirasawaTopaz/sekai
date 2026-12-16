import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { isIPv4 } from 'node:net'
import { basename, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'

const { values } = parseArgs({
  options: {
    port: { type: 'string', default: '4173' },
    'worker-listen': { type: 'string', default: '127.0.0.1:0' },
    'router-bin': { type: 'string' },
    'worker-bin': { type: 'string' },
  },
})
const port = Number(values.port)
const [workerHost, workerPort, extra] = values['worker-listen'].split(':')
if (!/^\d+$/.test(values.port) || port > 65535) {
  throw new Error('--port 必须是 0–65535 的整数')
}
if (!isIPv4(workerHost) || workerHost === '0.0.0.0' ||
    !/^\d+$/.test(workerPort ?? '') || Number(workerPort) > 65535 || extra !== undefined) {
  throw new Error('--worker-listen 需要指定具体的 IPv4 地址与端口，例如 127.0.0.1:7421')
}

const root = fileURLToPath(new URL('../../', import.meta.url))
const exe = process.platform === 'win32' ? '.exe' : ''
const routerBin = resolve(values['router-bin'] ?? resolve(root, 'target/release', 'sekai-router' + exe))
const workerBin = resolve(values['worker-bin'] ?? resolve(root, 'target/release', 'sekai-worker' + exe))
const workerIdPattern = /^[a-zA-Z0-9._-]{1,64}$/
const assets = new Map([
  ['/', ['index.html', 'text/html']],
  ['/app.js', ['app.js', 'text/javascript']],
  ['/desktop.js', ['desktop.js', 'text/javascript']],
  ['/style.css', ['style.css', 'text/css']],
])
for (const [path, [name, type]] of assets) {
  assets.set(path, [await readFile(new URL(name, import.meta.url)), type + '; charset=utf-8'])
}

class RequestError extends Error {
  constructor(status, message) {
    super(message)
    this.status = status
  }
}

const router = spawn(routerBin, ['--serve', '--prompt-addr', 'off'], {
  cwd: root, stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true,
})
const pending = new Map()
const localWorkers = new Map()
const devices = new Map()
let sequence = 0
let routerError
let closing = false
let workerAddress
let snapshot

function failRouter(message) {
  routerError ??= message
  for (const finish of pending.values()) finish(new RequestError(503, routerError))
}

router.on('error', (error) => failRouter(`Router 启动失败（${basename(routerBin)}）：${error.message}`))
router.on('close', (code) => failRouter(`Router 已退出（${code ?? '已终止'}）`))
router.stdin.on('error', () => failRouter('无法写入 Router'))
createInterface({ input: router.stdout }).on('line', (line) => {
  let response
  try {
    response = JSON.parse(line)
  } catch {
    failRouter('Router 返回了无法解析的数据')
    return
  }
  const finish = pending.get(response.id)
  if (!finish) return
  finish(response.ok ? null : new RequestError(502, response.error?.message ?? 'Router 请求失败'), response.result)
})

function rpc(method, params = {}) {
  if (routerError) return Promise.reject(new RequestError(503, routerError))
  return new Promise((resolve, reject) => {
    const id = ++sequence
    const timeout = setTimeout(() => finish(new RequestError(504, 'Router 响应超时')), 12_000)
    function finish(error, result) {
      clearTimeout(timeout)
      pending.delete(id)
      if (error) reject(error)
      else resolve(result)
    }
    pending.set(id, finish)
    router.stdin.write(JSON.stringify({ id, method, params }) + '\n')
  })
}

function refresh() {
  snapshot ??= rpc('workers').then(({ workers }) => {
    const seen = new Set(workers.map((worker) => worker.worker_id))
    for (const [id, device] of devices) {
      if (!seen.has(id) && device.online) {
        devices.set(id, { ...device, online: false, lastSeen: Date.now() })
      }
    }
    for (const worker of workers) {
      const previous = devices.get(worker.worker_id)
      devices.set(worker.worker_id, {
        id: worker.worker_id,
        online: worker.online,
        boot: worker.boot_id_hex ?? String(worker.boot_id),
        firmware: worker.firmware,
        canInspect: worker.tools.includes('pc.info'),
        lastSeen: worker.online || previous?.online ? Date.now() : previous?.lastSeen,
      })
    }
    return devices
  }).finally(() => { snapshot = undefined })
  return snapshot
}

async function readJson(request) {
  if (request.headers['content-type'] !== 'application/json') {
    throw new RequestError(415, '需要 JSON 请求')
  }
  const chunks = []
  let size = 0
  for await (const chunk of request.iterator({ destroyOnReturn: false })) {
    size += chunk.length
    if (size > 4096) {
      request.resume()
      throw new RequestError(413, '请求过大')
    }
    chunks.push(chunk)
  }
  try {
    return JSON.parse(Buffer.concat(chunks))
  } catch {
    throw new RequestError(400, '无法读取请求')
  }
}

async function startLocalWorker(id) {
  const known = await refresh()
  if (known.get(id)?.online || localWorkers.has(id)) {
    throw new RequestError(409, '该设备 ID 已在使用')
  }
  const worker = spawn(workerBin, ['connect', workerAddress, '--worker-id', id, '--llm', 'off'], {
    cwd: root, stdio: ['ignore', 'ignore', 'inherit'], windowsHide: true,
  })
  localWorkers.set(id, worker)
  worker.once('close', () => localWorkers.delete(id))
  await new Promise((resolve, reject) => {
    worker.once('spawn', resolve)
    worker.once('error', (error) => reject(new RequestError(503, `Worker 启动失败：${error.message}`)))
  })
  const until = Date.now() + 5000
  while (localWorkers.get(id) === worker && Date.now() < until) {
    const current = await refresh()
    if (current.get(id)?.online) return { id }
    await new Promise((resolve) => setTimeout(resolve, 150))
  }
  worker.kill()
  throw new RequestError(503, '本机 Worker 未能上线，请查看启动终端')
}

async function handle(request, response) {
  const host = `127.0.0.1:${server.address().port}`
  if (request.headers.host !== host) throw new RequestError(403, '请通过控制台显示的本机地址打开')
  const asset = request.method === 'GET' && assets.get(request.url)
  if (asset) {
    response.setHeader('Content-Type', asset[1])
    response.end(asset[0])
    return
  }
  if (request.method === 'GET' && request.url === '/api/state') {
    try {
      await refresh()
    } catch (error) {
      return { error: error.message, workerAddress, devices: [] }
    }
    return {
      workerAddress,
      devices: Array.from(devices.values(), (device) => ({
        ...device, local: localWorkers.has(device.id),
      })),
    }
  }
  if (request.method !== 'POST' || !['/api/inspect', '/api/local/start', '/api/local/stop'].includes(request.url)) {
    throw new RequestError(404, '页面不存在')
  }
  if (request.headers.origin !== `http://${host}`) throw new RequestError(403, '请求需来自当前控制台')
  const body = await readJson(request)
  if (request.url === '/api/local/start') {
    return startLocalWorker(`local-${randomUUID().slice(0, 8)}`)
  }
  const id = body?.id
  if (typeof id !== 'string' || !workerIdPattern.test(id)) throw new RequestError(400, '设备 ID 无效')
  if (request.url === '/api/local/stop') {
    const worker = localWorkers.get(id)
    if (!worker) throw new RequestError(409, '该连接已结束，或来自其他电脑')
    worker.kill()
    return { id }
  }
  const device = (await refresh()).get(id)
  if (!device?.online) throw new RequestError(409, '设备已离线')
  if (device.boot !== body.boot) throw new RequestError(409, '设备已重新连接，请重新确认目标')
  if (!device.canInspect) throw new RequestError(409, '该设备不支持系统信息查询')
  const result = await rpc('tool_call', { worker_id: id, tool: 'pc.info', args: '', ddl_ms: 3000 })
  if (!result.ok) throw new RequestError(409, result.error?.message ?? '设备返回错误')
  return { payload: result.payload, elapsedMs: result.elapsed_ms }
}

const server = createServer({ requestTimeout: 15_000 }, async (request, response) => {
  response.setHeader('Cache-Control', 'no-store')
  response.setHeader('X-Content-Type-Options', 'nosniff')
  response.setHeader('Content-Security-Policy', "default-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
  try {
    const result = await handle(request, response)
    if (result !== undefined) sendJson(response, 200, result)
  } catch (error) {
    if (!(error instanceof RequestError)) console.error(error)
    sendJson(response, error.status ?? 500, { error: error.status ? error.message : '控制台请求失败' })
  }
})

function sendJson(response, status, data) {
  response.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8' })
  response.end(JSON.stringify(data))
}

function close() {
  if (closing) return
  closing = true
  server.close()
  for (const worker of localWorkers.values()) worker.kill()
  router.stdin.end()
  const cleanup = setTimeout(() => router.kill(), 2000)
  cleanup.unref()
}

process.on('SIGINT', close)
process.on('SIGTERM', close)
process.on('exit', () => {
  for (const worker of localWorkers.values()) worker.kill()
  if (router.exitCode === null) router.kill()
})

try {
  const link = await rpc('link', { mode: 'tcp', listen_addr: values['worker-listen'] })
  workerAddress = link.listen_addr ?? link.addr
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(port, '127.0.0.1', resolve)
  })
  console.log(`Sekai 控制台  http://127.0.0.1:${server.address().port}/`)
  console.log(`Worker 地址  ${workerAddress}`)
} catch (error) {
  console.error(error.message)
  process.exitCode = 1
  close()
}
