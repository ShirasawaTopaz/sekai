import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'

test('prebuilt Console loads independent SDK plugins', { timeout: 25000 }, async () => {
  const directory = await mkdtemp(join(tmpdir(), 'sekai-plugin-'))
  const data = join(directory, 'data')
  const workspacePath = join(directory, 'workspace')
  const suffix = process.platform === 'win32' ? '.exe' : ''
  const entry = 'sekai-plugin-example' + suffix
  const source = process.env.SEKAI_TEST_PLUGIN ?? resolve('target/sekai-plugin-example/debug', entry)
  const template = JSON.parse(await readFile('examples/sekai-plugin/manifest.json', 'utf8'))
  const manifest = join(directory, 'manifest.json')
  await copyFile(source, join(directory, entry))
  await mkdir(workspacePath)
  const env = { ...process.env, SEKAI_TIMEOUT_MS: '1800', SEKAI_AGENT_WORKER_LISTEN: '127.0.0.1:0' }
  delete env.DEEPSEEK_API_KEY
  delete env.API_KEY
  if (process.env.SEKAI_TEST_CLEAN_ENV) {
    const system = process.env.SystemRoot ?? 'C:\\Windows'
    for (const key of Object.keys(env)) delete env[key]
    Object.assign(env, process.platform === 'win32' ? { SystemRoot: system, WINDIR: system } : {},
      { HOME: directory, USERPROFILE: directory, TMP: directory, TEMP: directory, TMPDIR: directory,
        SEKAI_TIMEOUT_MS: '1800' })
  }
  const host = spawn(join(resolve(process.env.SEKAI_TEST_BIN ?? 'target/debug'), 'sekai-agent' + suffix),
    ['console', '--data-dir', data], { env, cwd: directory, stdio: ['ignore', 'pipe', 'inherit'], windowsHide: true })
  const exited = once(host, 'exit')
  const lines = createInterface({ input: host.stdout })
  try {
    const url = new URL(await Promise.race([
      once(lines, 'line').then(([line]) => line),
      exited.then(([code]) => { throw new Error('Host exited with ' + code) }),
    ]))
    const token = new URLSearchParams(url.hash.slice(1)).get('token')
    async function api(path, body, status = 200) {
      const response = await fetch(url.origin + '/api/' + path, {
        method: body === undefined ? 'GET' : 'POST',
        headers: { Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(5000),
      })
      const value = await response.text()
      assert.equal(response.status, status, value)
      return value && JSON.parse(value)
    }
    async function wait(callback) {
      for (let attempt = 0; attempt < 120; attempt++) {
        const value = await callback()
        if (value) return value
        await delay(30)
      }
      assert.fail('Condition was not reached')
    }
    async function install(fields, status = 200, grants = template.permissions, trusted = true) {
      await writeFile(manifest, JSON.stringify({ ...template, entry, ...fields }))
      return api('plugins', { manifest, grants, trusted }, status)
    }
    const panel = (plugin = 'example') => api('plugins/' + plugin + '/panels/status', { action: 0, workspace_id: workspace.id })
    const workspace = await api('workspaces', { path: workspacePath })
    const session = await api('workspaces/' + workspace.id + '/sessions', { title: 'SDK' })
    const sessionPath = 'sessions/' + session.id
    const start = () => api(sessionPath + '/runs', {
      request_id: crypto.randomUUID(), prompt: 'Check the example', model: { plugin: 'example', model: 'demo' },
    })
    const terminal = id => wait(async () => {
      const snapshot = await api(sessionPath)
      const run = snapshot.runs.find(entry => entry.id === id)
      return ['completed', 'failed', 'cancelled'].includes(run?.status) && { run, snapshot }
    })
    await install({ sdk_version: 2 }, 409)
    await install({}, 403, ['tools'])
    await install({}, 403, template.permissions, false)
    const dependent = { id: 'dependent', provides: [], requires: template.provides }
    const restricted = template.permissions.filter(item => item !== 'services')
    assert.equal((await install({ ...dependent, permissions: restricted }, 200, restricted))[0].active, false)
    assert.ok((await install({})).every(plugin => plugin.active))
    const original = (await panel()).result.data.pid
    assert.equal((await panel('dependent')).error.code, 'permission_denied')
    await install(dependent)
    assert.equal((await panel('dependent')).result.data.pid, original)
    const complete = await terminal((await start()).id)
    assert.equal(complete.run.status, 'completed', JSON.stringify(complete.run))
    assert.equal(complete.snapshot.messages.at(-1).text, 'Example model received the tool result.')
    assert.ok((await panel()).result.data.events > 0)
    await install({ version: '0.2.0', config: { test_behavior: 'reject' } }, 409)
    const rolledBack = (await api('plugins')).find(plugin => plugin.id === 'example')
    assert.equal(rolledBack.version, '0.1.0')
    assert.match(rolledBack.error, /upgrade failed/)
    assert.equal((await panel()).result.data.pid, original)

    await install({ version: '0.2.0', config: { test_behavior: 'crash' } })
    assert.notEqual((await panel()).result.data.pid, original)
    assert.equal((await terminal((await start()).id)).run.status, 'failed')
    await wait(async () => (await api('plugins')).every(plugin => !plugin.active))
    await install({ version: '0.3.0', config: { test_behavior: 'stall' } })
    const expired = await terminal((await start()).id)
    assert.equal(expired.run.status, 'failed')
    assert.match(expired.run.error, /cancelled or expired/)
    await install({ version: '0.3.1', config: { test_behavior: 'stall' } })
    const cancelled = await start()
    await wait(async () => (await api('runs/' + cancelled.id + '/text')).includes('Waiting for cancellation'))
    await api('runs/' + cancelled.id + '/cancel', {}, 202)
    assert.equal((await terminal(cancelled.id)).run.status, 'cancelled')

    await install({ version: '0.4.0' })
    const pid = (await panel()).result.data.pid
    const disabled = await api('plugins/example', { action: 'disable' })
    assert.ok(disabled.every(plugin => !plugin.active))
    await wait(async () => {
      try { process.kill(pid, 0); return false } catch (error) { return error.code === 'ESRCH' }
    })
    assert.ok((await api('plugins/example', { action: 'enable' })).every(plugin => plugin.active))
    const removedPid = (await panel()).result.data.pid
    assert.equal((await panel('dependent')).result.data.pid, removedPid)
    const remaining = await api('plugins/example', { action: 'remove' })
    assert.equal(remaining.length, 1)
    assert.equal(remaining[0].id, 'dependent')
    assert.equal(remaining[0].active, false)
    await wait(async () => {
      try { process.kill(removedPid, 0); return false } catch (error) { return error.code === 'ESRCH' }
    })
    await api('plugins/dependent', { action: 'remove' })

    const scoped = { id: 'workspace-plugin', scope: 'workspace', provides: [] }
    const request = { manifest, trusted: true, grants: template.permissions, config: { label: 'User' },
      workspaces: { [workspace.id]: { config: { label: 'Workspace' }, grants: ['tools', 'panels'] } } }
    await writeFile(manifest, JSON.stringify({ ...template, entry, ...scoped,
      config_schema: { type: 'object', properties: { label: { type: 'string' } } } }))
    await api('plugins', { ...request, config: { label: 123 } }, 409)
    await api('plugins', request)
    const listInWorkspace = await api('plugins?session_id=' + session.id)
    assert.equal(listInWorkspace[0].registration.panels[0].title, 'Workspace')
    assert.deepEqual(listInWorkspace[0].registration.models, [])
    const otherPath = join(directory, 'other')
    await mkdir(otherPath)
    const other = await api('workspaces', { path: otherPath })
    const otherList = await api('plugins?workspace_id=' + other.id)
    assert.equal(otherList[0].registration.panels[0].title, 'User')
    assert.equal(otherList[0].registration.models.length, 1)
    const firstScope = (await panel('workspace-plugin')).result.data
    const otherScope = (await api('plugins/workspace-plugin/panels/status', { action: 0, workspace_id: other.id })).result.data
    assert.notEqual(firstScope.pid, otherScope.pid)
    assert.equal(firstScope.scope, String(workspace.id))
    await writeFile(manifest, JSON.stringify({ ...template, entry, id: 'app-plugin', provides: [] }))
    await api('plugins', request)
    const override = (await api('plugins?workspace_id=' + workspace.id)).find(plugin => plugin.id === 'app-plugin')
    assert.equal(override.scope, 'application')
    assert.equal(override.registration.panels[0].title, 'Workspace')
    assert.deepEqual(override.registration.models, [])
    const overriddenApp = (await panel('app-plugin')).result.data
    const globalApp = (await api('plugins/app-plugin/panels/status', { action: 0, workspace_id: other.id })).result.data
    assert.notEqual(overriddenApp.pid, globalApp.pid)
    assert.equal(overriddenApp.scope, String(workspace.id))
    await install({ id: 'session-plugin', scope: 'session', provides: [] })
    const secondSession = await api('workspaces/' + workspace.id + '/sessions', { title: 'Separate' })
    const sessionPanel = async id => (await api('plugins/session-plugin/panels/status', { action: 0, session_id: id })).result.data
    const scopedSessions = await Promise.all([sessionPanel(session.id), sessionPanel(secondSession.id)])
    assert.notEqual(scopedSessions[0].pid, scopedSessions[1].pid)
    assert.equal(scopedSessions[1].scope, String(secondSession.id))
    await api('sessions/' + secondSession.id + '/close', {})
    const processGone = pid => {
      try { process.kill(pid, 0); return false } catch (error) { return error.code === 'ESRCH' }
    }
    await wait(() => processGone(scopedSessions[1].pid))
    assert.equal((await sessionPanel(session.id)).pid, scopedSessions[0].pid)
    await api('workspaces/' + workspace.id + '/close', {})
    await wait(() => processGone(scopedSessions[0].pid) && processGone(firstScope.pid) && processGone(overriddenApp.pid))
    assert.equal((await api(sessionPath)).session.id, session.id)
    assert.equal((await api('plugins/workspace-plugin/panels/status',
      { action: 0, workspace_id: other.id })).result.data.pid, otherScope.pid)
    assert.equal((await api('plugins/app-plugin/panels/status',
      { action: 0, workspace_id: other.id })).result.data.pid, globalApp.pid)
    assert.notEqual((await sessionPanel(session.id)).pid, scopedSessions[0].pid)
    await api('plugins/workspace-plugin', { action: 'remove' })
    await api('plugins/session-plugin', { action: 'remove' })
    await api('plugins/app-plugin', { action: 'remove' })
    const changes = await api('plugin-changes')
    assert.equal(changes[0].kind, 'remove')
    assert.equal(changes[0].label, 'app-plugin')
    assert.ok(changes.some(change => change.kind === 'install' && change.detail.includes('tools')))
  } finally {
    if (host.exitCode === null) host.kill()
    await exited
    await rm(directory, { recursive: true, force: true })
  }
})
