const assert = require('node:assert/strict');
const { spawn, execFileSync } = require('node:child_process');
const { once } = require('node:events');
const { createServer } = require('node:http');
const { mkdir, mkdtemp, readFile, writeFile } = require('node:fs/promises');
const { join, resolve } = require('node:path');
const { performance } = require('node:perf_hooks');

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function waitFor(read, label, timeout = 15_000) {
  const end = performance.now() + timeout;
  let error;
  while (performance.now() < end) {
    try { const value = await read(); if (value) return value; }
    catch (problem) { error = problem; }
    await sleep(50);
  }
  throw new Error('Timed out waiting for ' + label, { cause: error });
}

async function connect(url) {
  const socket = new WebSocket(url);
  const pending = new Map();
  let next = 0;
  await new Promise((accept, reject) => {
    socket.addEventListener('open', accept, { once: true });
    socket.addEventListener('error', reject, { once: true });
  });
  socket.addEventListener('message', event => {
    const reply = JSON.parse(event.data);
    const listener = pending.get(reply.id);
    if (!listener) return;
    pending.delete(reply.id);
    if (reply.error) listener.reject(Error(reply.error.message));
    else listener.accept(reply.result);
  });
  socket.addEventListener('close', () => {
    for (const listener of pending.values()) listener.reject(Error('DevTools connection closed'));
    pending.clear();
  });
  return {
    async send(method, params) {
      const id = ++next;
      return new Promise((accept, reject) => {
        pending.set(id, { accept, reject });
        socket.send(JSON.stringify({ method, params, id }));
      });
    },
    close() { socket.close(); },
  };
}

async function evaluate(cdp, expression) {
  const { result, exceptionDetails } = await cdp.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
  if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
  return result.value;
}

async function main() {
  const repo = resolve(__dirname, '../../..');
  const app = process.env.SEKAI_SMOKE_EXE
    ? resolve(process.env.SEKAI_SMOKE_EXE) : resolve(__dirname, '../out/sekai-desktop-win32-x64/Sekai.exe');
  const folder = await mkdtemp(join(repo, 'target', 'electron-smoke-'));
  const profile = join(folder, 'profile');
  const data = join(folder, 'data');
  const workspace = join(folder, 'workspace');
  await Promise.all([mkdir(profile), mkdir(workspace)]);
  const fakeModel = createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const { messages } = JSON.parse(Buffer.concat(chunks));
    const pending = messages.at(-1).role === 'user';
    const message = pending ? {
      role: 'assistant',
      tool_calls: [{ id: 'patch', type: 'function',
        function: { name: 'apply_patch', arguments: JSON.stringify({
          files: [{ path: 'notes.txt', contents: 'approved changes' }],
        }) },
      }],
    } : { role: 'assistant', content: 'Done' };
    response.setHeader('Content-Type', 'application/json');
    response.end(JSON.stringify({ model: 'preview-fixture', choices: [{ message }] }));
  });
  fakeModel.listen(0, '127.0.0.1');
  await once(fakeModel, 'listening');
  const system = process.env.SystemRoot ?? 'C:\\Windows';
  const env = { ...process.env,
    PATH: join(system, 'System32') + ';' + system,
    DEEPSEEK_API_KEY: 'preview-fixture',
    DEEPSEEK_BASE_URL: 'http://127.0.0.1:' + fakeModel.address().port,
    SEKAI_AGENT_WORKER_LISTEN: '127.0.0.1:0',
  };
  const begin = performance.now();
  const child = spawn(app, [
    '--remote-debugging-port=0', '--user-data-dir=' + profile, '--data-dir', data, '--enable-logging=stderr',
    ...(process.env.SEKAI_SMOKE_DPI ? ['--force-device-scale-factor=' + process.env.SEKAI_SMOKE_DPI] : []),
  ], { stdio: ['ignore', 'ignore', 'pipe'], env });
  let logs = '';
  child.stderr.setEncoding('utf8').on('data', line => { logs = (logs + line).slice(-8192); });
  let page;
  let browser;
  try {
    const port = await waitFor(async () => {
      if (child.exitCode !== null) throw new Error('Electron exited with 0x' + child.exitCode.toString(16));
      const fromLog = /DevTools listening on ws:\/\/127\.0\.0\.1:(\d+)/.exec(logs)?.[1];
      return fromLog || (await readFile(join(profile, 'DevToolsActivePort'), 'utf8')).split(/\r?\n/)[0];
    }, 'DevTools port');
    const json = path => fetch('http://127.0.0.1:' + port + path).then(response => response.json());
    const target = await waitFor(async () => (await json('/json/list')).find(item => item.url.startsWith('app://console/')), 'Console');
    page = await connect(target.webSocketDebuggerUrl);
    await waitFor(() => evaluate(page, "document.querySelector('#connection')?.textContent === '已连接本机'"), 'Rust readiness');
    console.log('Packaged startup and DevTools readiness: ' + Math.round(performance.now() - begin) + ' ms');
    assert.equal(await evaluate(page, 'typeof require + ":" + typeof process'), 'undefined:undefined');
    if (process.env.SEKAI_SMOKE_DPI) {
      assert.equal(await evaluate(page, 'devicePixelRatio'), Number(process.env.SEKAI_SMOKE_DPI));
      assert.equal(await evaluate(page, 'document.documentElement.scrollWidth <= window.innerWidth'), true);
    }
    const invoke = (method, args) => evaluate(page, 'window.sekaiDesktop[' + JSON.stringify(method) + '](' + JSON.stringify(args ?? {}) + ')');
    const added = await invoke('addWorkspace', { path: workspace });
    assert.ok(added.ok, added.error);
    const workspaceId = added.value.id;
    const session = await invoke('addSession', { id: workspaceId, title: '中文输入与会话' });
    assert.ok(session.ok, session.error);
    const sessionId = session.value.id;
    await waitFor(() => evaluate(page, "document.querySelector('#workspaces option[value=\"" + workspaceId + "\"]') !== null"), 'SSE workspace refresh');
    await evaluate(page, "(() => { const input = document.querySelector('#workspaces'); input.value = '" + workspaceId + "'; input.dispatchEvent(new Event('change')); })()");
    await waitFor(() => evaluate(page, "document.querySelector('#session-title')?.textContent === '中文输入与会话'"), 'workspace selection');
    const secure = await invoke('readSession', { id: '../state' });
    assert.equal(secure.ok, false);
    assert.equal((await invoke('listBuiltinUi', { workspace_id: workspaceId })).value[0].id, 'compact');
    await waitFor(() => evaluate(page, "document.querySelector('#plugin-toolbar button')?.textContent === '切换工作区布局'"), 'built-in toolbar');
    await evaluate(page, "document.querySelector('#plugin-toolbar button').click()");
    await waitFor(() => evaluate(page, "document.querySelector('.desktop-grid').dataset.layout === 'compact'"), 'built-in layout');
    await evaluate(page, "document.querySelector('#plugin-toolbar button').click()");
    assert.ok((await invoke('readDevices')).ok);
    assert.ok((await invoke('listDeviceTasks')).ok);
    assert.ok((await invoke('startWorker')).ok);
    const worker = await waitFor(async () => (await invoke('readDevices')).value?.devices.find(device => device.online), 'local Worker');
    const request = crypto.randomUUID();
    const task = await invoke('submitDeviceTask', { id: worker.id, boot: worker.boot, name: 'pc.info', args: '', request_id: request });
    assert.ok(task.ok, task.error);
    await waitFor(async () => (await invoke('readDeviceTask', { id: request })).value?.status === 'completed', 'device task');
    const submission = { id: sessionId, request_id: 'approval', prompt: 'Apply sample patch', allow_changes: true };
    const started = await invoke('submitRun', submission);
    assert.ok(started.ok, started.error);
    const runId = started.value.id;
    await waitFor(() => evaluate(page, "!document.querySelector('#approval').hidden"), 'approval signal');
    const approval = await invoke('readApproval', { id: runId });
    assert.ok(approval.value?.id);
    const approved = await invoke('decideApproval', { id: runId, approval: approval.value.id, approved: true });
    assert.ok(approved.ok, approved.error);
    await waitFor(async () => (await invoke('lookupRequest', { id: sessionId, request: 'approval' })).value?.status === 'completed', 'completed run');
    assert.equal(await readFile(join(workspace, 'notes.txt'), 'utf8'), 'approved changes');
    assert.ok((await invoke('readEvidence', { id: runId })).value.some(item => item.kind === 'changes'));
    assert.ok((await invoke('openWindow', { quick: true, workspace: workspaceId, session: sessionId })).ok);
    const quick = await waitFor(async () => (await json('/json/list')).find(item => item.url.includes('quick=1')), 'quick window');
    const quickPage = await connect(quick.webSocketDebuggerUrl);
    try {
      await waitFor(() => evaluate(quickPage, "document.querySelector('#session-title')?.textContent === '中文输入与会话'"), 'quick target');
      assert.equal(await evaluate(quickPage, "document.body.hasAttribute('data-quick')"), true);
      await evaluate(quickPage, "document.querySelector('#run textarea').focus()");
      await quickPage.send('Input.imeSetComposition', { text: 'zhong', selectionStart: 5, selectionEnd: 5 });
      await quickPage.send('Input.imeSetComposition', { text: '中文', selectionStart: 2, selectionEnd: 2 });
      await quickPage.send('Input.insertText', { text: '中文' });
      assert.equal(await evaluate(quickPage, "document.querySelector('#run textarea').value"), '中文');
      assert.ok((await evaluate(quickPage, 'sekaiDesktop.openWindow({quick:false,workspace:' + workspaceId + ',session:' + sessionId + '})')).ok);
    } finally { quickPage.close(); }
    if (process.argv[2]) {
      const manifest = resolve(process.argv[2]);
      const value = JSON.parse(await readFile(manifest, 'utf8'));
      const installed = await invoke('installPlugin', { manifest, trusted: true, grants: value.permissions });
      assert.ok(installed.ok, installed.error);
      const open = await invoke('showPlugin', { id: value.id, contribution: value.desktop_ui.contributions[0].id });
      assert.ok(open.ok, open.error);
      const plugin = await waitFor(async () => (await json('/json/list')).find(item => item.url.startsWith('sekai-plugin://')), 'plugin view');
      const pluginPage = await connect(plugin.webSocketDebuggerUrl);
      try {
        assert.equal(await evaluate(pluginPage, 'typeof require + ":" + typeof sekaiDesktop'), 'undefined:undefined');
        const context = await evaluate(pluginPage, 'sekaiPlugin.context()');
        assert.equal(context.scope.workspace_id, workspaceId);
        assert.ok(context.panels.length);
        assert.ok((await evaluate(pluginPage, 'sekaiPlugin.invokePanelAction(' + JSON.stringify(context.panels[0].id) + ', 0)')).ok);
      } finally { pluginPage.close(); }
      assert.ok((await invoke('changePlugin', { id: value.id, action: 'disable' })).ok);
      await waitFor(async () => !(await json('/json/list')).some(item => item.url.startsWith('sekai-plugin://')), 'view destruction');
      assert.ok((await invoke('changePlugin', { id: value.id, action: 'enable' })).ok);
      const candidate = join(folder, 'plugin-candidate');
      await mkdir(candidate);
      const { cp } = require('node:fs/promises');
      await cp(join(resolve(manifest, '..'), value.entry), join(candidate, value.entry));
      await cp(join(resolve(manifest, '..'), value.desktop_ui.resources), join(candidate, value.desktop_ui.resources), { recursive: true });
      value.desktop_ui.contributions[0].entry = 'missing.html';
      const invalid = join(candidate, 'manifest.json');
      await writeFile(invalid, JSON.stringify(value));
      assert.equal((await invoke('installPlugin', { manifest: invalid, trusted: true, grants: value.permissions })).ok, false);
      assert.ok((await invoke('showPlugin', { id: value.id, contribution: value.desktop_ui.contributions[0].id })).ok);
      const crashed = await waitFor(async () => (await json('/json/list')).find(item => item.url.startsWith('sekai-plugin://')), 'candidate fallback page');
      const crashPage = await connect(crashed.webSocketDebuggerUrl);
      void crashPage.send('Page.crash').catch(() => {});
      await waitFor(async () => !(await json('/json/list')).some(item => item.url.startsWith('sekai-plugin://')), 'crashed view destruction');
      crashPage.close();
      assert.ok((await invoke('showPlugin', { id: value.id, contribution: value.desktop_ui.contributions[0].id })).ok);
      const other = join(folder, 'other-workspace');
      await mkdir(other);
      const alternate = await invoke('addWorkspace', { path: other });
      assert.ok(alternate.ok, alternate.error);
      await evaluate(page, '(() => { const picker = document.querySelector("#workspaces"); picker.value = ' + alternate.value.id +
        '; picker.dispatchEvent(new Event("change")); })()');
      await waitFor(async () => !(await json('/json/list')).some(item => item.url.startsWith('sekai-plugin://')), 'scope change revocation');
      await invoke('openWindow', { quick: false, workspace: workspaceId, session: sessionId });
      await waitFor(() => evaluate(page, "document.querySelector('#session-title')?.textContent === '中文输入与会话'"), 'restore session');
    }
    const agent = Number(execFileSync('powershell.exe', ['-NoProfile', '-Command',
      'Get-CimInstance Win32_Process -Filter "ParentProcessId=' + child.pid + ' AND Name=\'sekai-agent.exe\'" | Select-Object -ExpandProperty ProcessId'
    ], { encoding: 'utf8', windowsHide: true }).trim());
    assert.ok(Number.isInteger(agent) && agent > 0);
    process.kill(agent);
    await waitFor(() => evaluate(page, "!document.querySelector('#restart-host').hidden && document.querySelector('#run [type=submit]').disabled"), 'host restart control');
    assert.ok((await invoke('restartHost')).ok);
    await waitFor(() => evaluate(page, "document.querySelector('#connection').textContent === '已连接本机'"), 'restarted host');
    assert.equal((await invoke('lookupRequest', { id: sessionId, request: 'approval' })).value.id, runId);
    assert.equal(await evaluate(page, "document.querySelector('#run textarea').value"), '中文');
    console.log('Packaged desktop smoke passed.');
    browser = await connect((await json('/json/version')).webSocketDebuggerUrl);
    await browser.send('Browser.close').catch(() => {});
  } catch (error) {
    if (logs) console.error(logs);
    throw error;
  } finally {
    page?.close();
    browser?.close();
    fakeModel.close();
    if (child.exitCode === null) {
      await Promise.race([new Promise(resolve => child.once('exit', resolve)), sleep(2000)]);
      if (child.exitCode === null) {
        const killer = spawn('taskkill.exe', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' });
        await new Promise(resolve => killer.once('close', resolve));
      }
    }
  }
}
if (require.main === module) main().catch(error => { console.error(error); process.exitCode = 1; });
module.exports = { connect, evaluate, sleep, waitFor };
