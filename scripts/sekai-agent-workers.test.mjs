import assert from 'node:assert/strict'
import { execFile, spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { delimiter, join, resolve, win32 } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { promisify } from 'node:util'

test('native Console recovers sessions and supervises Workers across a host crash', { timeout: 30000 }, async () => {
  const data = await mkdtemp(join(tmpdir(), 'sekai-agent-'))
  const workspace = join(data, 'workspace')
  await mkdir(workspace)
  const notes = join(workspace, 'notes.txt')
  await writeFile(notes, 'existing notes')
  let pendingPatchRequests = 0
  const model = createServer(async (request, response) => {
    const chunks = []
    for await (const chunk of request) chunks.push(chunk)
    const { messages, tools = [] } = JSON.parse(Buffer.concat(chunks))
    const goal = messages.findLast(message => message.role === 'user')?.content
    const outputs = messages.filter(message => message.role === 'tool')
    let message = { role: 'assistant', content: 'worker answer' }
    if (goal === 'Read packaged workspace') {
      message = outputs.length === 0
        ? { role: 'assistant', tool_calls: [{ id: 'read-cli', type: 'function',
          function: { name: 'read', arguments: '{"path":"notes.txt"}' } }] }
        : { role: 'assistant', content: outputs.at(-1).content }
    } else if (goal === 'Leave patch pending') {
      pendingPatchRequests++
      message = { role: 'assistant', tool_calls: [{ id: 'pending', type: 'function',
        function: { name: 'apply_patch', arguments: JSON.stringify({
          files: [{ path: 'notes.txt', contents: 'unexpected replay' }],
        }) } }] }
    } else if (goal === 'Update the workspace') {
      const steps = [
        ['grep', { pattern: 'existing', glob: '*.txt' }],
        ['read', { path: 'notes.txt' }],
        ['apply_patch', { files: [{ path: 'notes.txt', contents: 'updated notes' }] }],
        ['run_command', { command: 'echo verified', timeout_ms: 3000, purpose: 'verify output', verification: true }],
      ]
      if (outputs.length < steps.length) {
        const [name, args] = steps[outputs.length]
        assert.ok(tools.some(tool => tool.function.name === name))
        message = { role: 'assistant', tool_calls: [{ id: 'call-' + outputs.length, type: 'function',
          function: { name, arguments: JSON.stringify(args) } }] }
      } else {
        for (const output of outputs) assert.equal(JSON.parse(output.content).ok, true)
        message.content = outputs.at(-1).content
      }
    }
    response.setHeader('Content-Type', 'application/json')
    response.end(JSON.stringify({ model: 'fake', choices: [{ message }] }))
  })
  model.listen(0, '127.0.0.1')
  await once(model, 'listening')
  const suffix = process.platform === 'win32' ? '.exe' : ''
  const bin = resolve(process.env.SEKAI_TEST_BIN ?? 'target/debug')
  const system = process.env.SystemRoot ?? 'C:\\Windows'
  const runtimeEnv = process.env.SEKAI_TEST_CLEAN_ENV ? {
    PATH: process.platform === 'win32'
      ? [win32.join(system, 'System32'), system].join(delimiter)
      : '/usr/bin:/bin',
    ...(process.platform === 'win32' ? { SystemRoot: system, WINDIR: system } : {}),
    USERPROFILE: data, HOME: data, TMP: data, TEMP: data, TMPDIR: data,
  } : process.env
  const executable = join(bin, 'sekai-agent' + suffix)
  const env = {
    ...runtimeEnv,
    DEEPSEEK_API_KEY: 'test',
    DEEPSEEK_BASE_URL: 'http://127.0.0.1:' + model.address().port,
    SEKAI_AGENT_WORKER_LISTEN: '127.0.0.1:0',
  }
  let host
  let exited
  async function startHost() {
    host = spawn(executable, ['console', '--data-dir', data], {
      cwd: data,
      env,
      stdio: ['ignore', 'pipe', 'inherit'],
      windowsHide: true,
    })
    exited = once(host, 'exit')
    const lines = createInterface({ input: host.stdout })
    const line = await Promise.race([
      once(lines, 'line').then(([line]) => line),
      exited.then(([code]) => { throw new Error('Host exited with ' + code) }),
    ])
    const url = new URL(line)
    const token = new URLSearchParams(url.hash.slice(1)).get('token')
    return async (path, body) => {
      const response = await fetch(url.origin + '/api/' + path, {
        method: body === undefined ? 'GET' : 'POST',
        headers: { Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(4000),
      })
      if (response.status === 202) return undefined
      const value = await response.json()
      assert.ok(response.ok, JSON.stringify(value))
      return value
    }
  }
  const localIds = []
  let api
  let orphan
  try {
    const cli = await promisify(execFile)(executable, ['run', '--workspace', workspace, 'Read packaged workspace'],
      { cwd: data, env, timeout: 5000, windowsHide: true })
    assert.match(cli.stdout, /existing notes/)
    api = await startHost()
    async function wait(callback) {
      for (let attempt = 0; attempt < 100; attempt++) {
        const value = await callback()
        if (value) return value
        await delay(50)
      }
      assert.fail('Condition was not reached')
    }
    const space = await api('workspaces', { path: workspace })
    const session = await api('workspaces/' + space.id + '/sessions', { title: 'Packaged host' })
    const sessionPath = 'sessions/' + session.id
    const runInput = { request_id: crypto.randomUUID(), prompt: 'Update the workspace', allow_changes: true }
    const run = await api(sessionPath + '/runs', runInput)
    const pendingApproval = 'runs/' + run.id + '/approval'
    const patch = await wait(() => api(pendingApproval))
    assert.equal(patch.kind, 'patch')
    assert.match(patch.preview, /updated notes/)
    await writeFile(notes, 'changed while awaiting approval')
    await api(pendingApproval, { id: patch.id, approved: true })
    const updatedPatch = await wait(async () => {
      const approval = await api(pendingApproval)
      return approval?.kind === 'patch' && approval.id !== patch.id && approval
    })
    assert.match(updatedPatch.preview, /changed while awaiting approval/)
    assert.equal(await readFile(notes, 'utf8'), 'changed while awaiting approval')
    await api(pendingApproval, { id: updatedPatch.id, approved: true })
    const command = await wait(async () => {
      const approval = await api(pendingApproval)
      return approval?.kind === 'command' && approval
    })
    await api(pendingApproval, { id: command.id, approved: true })
    const saved = await wait(async () => {
      const value = await api(sessionPath)
      return value.runs.at(-1).status !== 'running' && value
    })
    assert.equal(saved.runs.at(-1).status, 'completed')
    assert.equal(JSON.parse(saved.messages.at(-1).text).result.exit_code, 0)
    assert.equal(await readFile(notes, 'utf8'), 'updated notes')
    assert.equal((await api(sessionPath + '/runs', runInput)).id, run.id)
    assert.equal((await api(sessionPath + '/requests?id=' + runInput.request_id)).id, run.id)
    assert.equal((await api('workspaces/' + space.id + '/file?path=notes.txt')).text, 'updated notes')
    const evidence = await api('runs/' + run.id + '/evidence')
    assert.match(evidence.find(item => item.kind === 'changes').detail.diff, /updated notes/)
    assert.match(evidence.find(item => item.kind === 'command').detail.result.output, /verified/)
    assert.equal(evidence.find(item => item.kind === 'command').detail.verification, true)

    const first = (await api('local/start', {})).id
    localIds.push(first)
    const second = (await api('local/start', {})).id
    localIds.push(second)
    const online = id => wait(async () => (await api('state')).devices.find(entry => entry.id === id && entry.online))
    const [a, b] = await Promise.all([online(first), online(second)])
    assert.notEqual(a.id, b.id)
    assert.ok(a.address && b.address)
    const inspections = await Promise.all([a, b].map(async ({ id, boot }) => {
      const request_id = crypto.randomUUID()
      await api('device-tasks', { id, boot, request_id, name: 'pc.info', args: '' })
      return [request_id, await wait(async () => {
        const task = await api('device-tasks/' + request_id)
        return task.status !== 'running' && task
      })]
    }))
    for (const [requestId, task] of inspections) {
      assert.equal(task.status, 'completed')
      assert.equal(task.name, 'pc.info')
      assert.match(task.result.payload, /disk_free_bytes=\d+/)
      assert.ok((await api('device-tasks')).some(([id]) => id === requestId))
    }
    const ask = {
      id: a.id, boot: a.boot, name: 'pc.ask', args: 'Reply with worker answer',
      request_id: crypto.randomUUID(),
    }
    await api('device-tasks', ask)
    const askPath = 'device-tasks/' + ask.request_id
    const answer = await wait(async () => {
      const task = await api(askPath)
      return task.status !== 'running' && task
    })
    assert.equal(answer.status, 'completed', JSON.stringify(answer))
    assert.equal(answer.result.payload, 'worker answer')
    assert.equal((await api('device-tasks', ask)).cmd_id, answer.cmd_id)

    const sleep = { id: b.id, boot: b.boot, name: 'sleep', args: '30000', request_id: crypto.randomUUID() }
    const sleepPath = 'device-tasks/' + sleep.request_id
    await api('device-tasks', sleep)
    assert.equal((await api(sleepPath, {})).cancel_requested, true)
    const terminal = await wait(async () => {
      const value = await api(sleepPath)
      return value.status !== 'running' && value
    })
    assert.equal(terminal.status, 'cancelled', JSON.stringify(terminal))

    const pending = { ...sleep, request_id: crypto.randomUUID() }
    const info = await api('inspect', { id: b.id, boot: b.boot })
    const pid = Number(/^pid:\s*(\d+)$/m.exec(info.payload)?.[1]
      ?? /^pid=(\d+)$/m.exec(info.payload)?.[1])
    assert.ok(Number.isInteger(pid) && pid > 0, info.payload)
    await api('device-tasks', pending)
    const killedAt = Date.now()
    process.kill(pid)
    const lost = await wait(async () => {
      const value = await api('device-tasks/' + pending.request_id)
      return value.status !== 'running' && value
    })
    assert.equal(lost.status, 'unknown', JSON.stringify(lost))
    const restarted = await wait(async () => (await api('state')).devices
      .find(entry => entry.id === b.id && entry.online && entry.boot !== b.boot))
    assert.ok(Date.now() - killedAt >= 200)
    assert.equal((await api('device-tasks', pending)).cmd_id, lost.cmd_id)
    assert.ok(restarted.address)
    await Promise.all([api('local/stop', { id: first }), api('local/stop', { id: second })])
    await wait(async () => !(await api('state')).devices.some(entry => entry.online))
    await delay(700)
    assert.ok(!(await api('state')).devices.some(entry => entry.online || entry.local))

    const crashWorker = (await api('local/start', {})).id
    localIds.push(crashWorker)
    const onlineAtCrash = await online(crashWorker)
    const crashInfo = await api('inspect', { id: crashWorker, boot: onlineAtCrash.boot })
    orphan = Number(/^pid\s*[:=]\s*(\d+)$/m.exec(crashInfo.payload)?.[1])
    assert.ok(Number.isInteger(orphan) && orphan > 0, crashInfo.payload)
    const inFlightTask = { ...sleep, id: crashWorker, boot: onlineAtCrash.boot, request_id: crypto.randomUUID() }
    const dispatched = await api('device-tasks', inFlightTask)
    assert.equal(dispatched.status, 'running')
    const interruptedInput = { ...runInput, request_id: crypto.randomUUID(), prompt: 'Leave patch pending' }
    const interrupted = await api(sessionPath + '/runs', interruptedInput)
    assert.equal((await wait(() => api('runs/' + interrupted.id + '/approval'))).kind, 'patch')

    host.kill('SIGKILL')
    await exited
    api = await startHost()
    const restored = await api(sessionPath)
    assert.deepEqual(restored.messages.slice(0, saved.messages.length), saved.messages)
    assert.equal(restored.runs[0].status, 'completed')
    assert.equal(restored.runs.at(-1).status, 'interrupted')
    const replay = await api(sessionPath + '/events?after=' + saved.cursor)
    assert.equal(replay.reset, false)
    assert.deepEqual(replay.events.map(({ run_id, status }) => [run_id, status]),
      [[interrupted.id, 'running'], [interrupted.id, 'interrupted']])
    assert.equal((await api(sessionPath + '/runs', runInput)).id, run.id)
    const duplicate = await api(sessionPath + '/runs', interruptedInput)
    assert.equal(duplicate.id, interrupted.id)
    assert.equal(duplicate.status, 'interrupted')
    assert.equal(pendingPatchRequests, 1)
    assert.equal(await readFile(notes, 'utf8'), 'updated notes')
    assert.deepEqual(await api(askPath), answer)
    assert.deepEqual(await api('runs/' + run.id + '/evidence'), evidence)
    const deviceHistory = await api('device-tasks')
    for (const [requestId, task] of inspections) {
      assert.deepEqual(deviceHistory.find(([id]) => id === requestId)?.[1], task)
    }
    const recoveredTask = await api('device-tasks/' + inFlightTask.request_id)
    assert.equal(recoveredTask.status, 'unknown')
    assert.equal(recoveredTask.cmd_id, dispatched.cmd_id)
    assert.deepEqual(await api('device-tasks', inFlightTask), recoveredTask)
  } finally {
    if (host?.exitCode === null && host.signalCode === null) {
      if (api) await Promise.allSettled(localIds.map(id => api('local/stop', { id })))
      host.kill()
    }
    await exited
    if (orphan && process.platform !== 'win32') {
      try { process.kill(orphan, 'SIGKILL') } catch (error) { if (error.code !== 'ESRCH') throw error }
    }
    model.closeAllConnections()
    model.close()
    await rm(data, { recursive: true, force: true })
  }
})
