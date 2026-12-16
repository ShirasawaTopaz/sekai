const { spawn, execFileSync } = require('node:child_process');
const { once } = require('node:events');
const { readFile, mkdir, mkdtemp, writeFile } = require('node:fs/promises');
const { join, resolve, dirname } = require('node:path');
const { tmpdir, totalmem, release, availableParallelism } = require('node:os');
const { createInterface } = require('node:readline');
const { performance } = require('node:perf_hooks');
const { DatabaseSync } = require('node:sqlite');
const { connect, evaluate, sleep, waitFor } = require('./smoke.cjs');

const appPath = resolve(process.env.SEKAI_SMOKE_EXE || join(__dirname, '../out/sekai-desktop-win32-x64/Sekai.exe'));
const rust = join(dirname(appPath), 'resources/bin/sekai-agent.exe');
const edge = process.env.SEKAI_BENCH_EDGE || 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe';
const manifest = process.argv[2] && resolve(process.argv[2]);
const desktopArgs = profile => [
  '--remote-debugging-port=0', '--user-data-dir=' + profile, '--enable-logging=stderr',
];
const p95 = samples => samples.slice().sort((a, b) => a - b)[Math.ceil(samples.length * .95) - 1];
const round = number => Math.round(number * 100) / 100;
const fingerprint = '--- notes.txt\n+++ notes.txt\n' +
  Array.from({ length: 19_998 }, (_, index) => (index % 2 ? '+' : '-') + 'Line ' + (index + 1)).join('\n');

function launchRust(data, managed) {
  const child = spawn(rust, ['console', ...(managed ? ['--desktop-managed'] : []), '--data-dir', data],
    { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true });
  const lines = createInterface({ input: child.stdout });
  const online = Promise.race([once(lines, 'line').then(([line]) => line),
    once(child, 'exit').then(([code]) => { throw new Error('Rust exited ' + code); })]);
  return { child, online };
}

async function seed(data, workspace) {
  const { child, online } = launchRust(data, true);
  await online;
  child.stdin.end();
  await once(child, 'exit');
  const database = new DatabaseSync(join(data, 'sessions.sqlite3'));
  database.exec('BEGIN');
  database.prepare('INSERT INTO workspaces(id,path) VALUES (1,?)').run(workspace);
  const addSession = database.prepare('INSERT INTO sessions(id,workspace_id,title) VALUES (?,1,?)');
  const addRun = database.prepare("INSERT INTO runs(id,session_id,request_id,status) VALUES (?,?,?,'completed')");
  for (let index = 1; index <= 500; index++) addSession.run(index, '会话 ' + index);
  for (let index = 1; index <= 1000; index++) addRun.run(index, (index - 1) % 500 + 1, 'fixture-' + index);
  database.prepare("INSERT INTO run_evidence(run_id,kind,label,detail) VALUES (501,'changes','Diff',?)")
    .run(JSON.stringify({ diff: fingerprint }));
  database.exec('COMMIT');
  database.close();
}

function processMetrics(roots) {
  const command = `
    $ids = @(${roots.join(',')})
    $processes = Get-CimInstance Win32_Process
    do {
      $count = $ids.Count
      $ids += @($processes | Where-Object { $_.ParentProcessId -in $ids -and $_.ProcessId -notin $ids } | ForEach-Object ProcessId)
    } while ($ids.Count -ne $count)
    $rows = Get-CimInstance Win32_PerfRawData_PerfProc_Process | Where-Object { $_.IDProcess -in $ids }
    @{ privateBytes = ($rows | Measure-Object WorkingSetPrivate -Sum).Sum
       cpuTime = ($rows | Measure-Object PercentProcessorTime -Sum).Sum } | ConvertTo-Json -Compress
  `;
  return JSON.parse(execFileSync('powershell.exe', ['-NoProfile', '-Command', command], {
    encoding: 'utf8', windowsHide: true, timeout: 14000,
  }));
}

function keyboard() {
  const source = `
    Add-Type -TypeDefinition @'
    using System;
    using System.Runtime.InteropServices;
    using System.Threading;
    public static class SekaiKeys {
      [DllImport("user32.dll")]
      static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
      [DllImport("user32.dll", SetLastError=true)]
      static extern bool RegisterHotKey(IntPtr window, int id, uint modifiers, uint key);
      [DllImport("user32.dll")]
      static extern bool UnregisterHotKey(IntPtr window, int id);
      static void Key(byte key, uint flags) { keybd_event(key, 0, flags, UIntPtr.Zero); }
      public static bool IsRegistered() {
        if (!RegisterHotKey(IntPtr.Zero, 73, 3, 32)) return Marshal.GetLastWin32Error() == 1409;
        UnregisterHotKey(IntPtr.Zero, 73);
        return false;
      }
      public static long Press() {
        Key(17, 0);
        Key(18, 0);
        Thread.Sleep(30);
        long stamp = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        Key(32, 0);
        Thread.Sleep(25);
        Key(32, 2);
        Key(18, 2);
        Key(17, 2);
        return stamp;
      }
    }
'@
    $ProgressPreference = 'SilentlyContinue'
    Write-Output ([SekaiKeys]::IsRegistered().ToString())
    while ([Console]::ReadLine() -eq 'send') {
      Write-Output ([SekaiKeys]::Press())
    }
  `;
  const child = spawn('powershell.exe', ['-NoProfile', '-EncodedCommand',
    Buffer.from(source, 'utf16le').toString('base64')], { windowsHide: true, stdio: ['pipe', 'pipe', 'inherit'] });
  const lines = createInterface({ input: child.stdout });
  const next = () => Promise.race([
    once(lines, 'line').then(([line]) => line),
    once(child, 'exit').then(() => { throw new Error('Windows keyboard helper exited'); }),
  ]);
  return {
    ready: next(),
    async press() {
      const stamp = once(lines, 'line');
      child.stdin.write('send\n');
      return Number((await stamp)[0]);
    },
    close() { child.stdin.end(); },
  };
}

async function start(kind, data, profile) {
  await mkdir(profile);
  const begin = performance.now();
  const backend = kind === 'edge' ? launchRust(data, false) : null;
  const url = backend && new URL(await backend.online);
  if (url) url.search = '?workspace=1&session=1';
  const launch = kind === 'edge'
    ? [edge, [...desktopArgs(profile), '--no-first-run', '--app=' + url]]
    : [appPath, [...desktopArgs(profile), '--data-dir', data, '--workspace=1', '--session=1']];
  const child = spawn(...launch, { stdio: ['ignore', 'ignore', 'pipe'] });
  let logs = '';
  child.stderr.setEncoding('utf8').on('data', line => { logs = (logs + line).slice(-4096); });
  const roots = [child.pid, ...(backend ? [backend.child.pid] : [])];
  let page;
  let json;
  async function close() {
    page?.close();
    if (json) {
      const browser = await json('/json/version').then(value => connect(value.webSocketDebuggerUrl)).catch(() => null);
      if (browser) {
        await browser.send('Browser.close').catch(() => {});
        browser.close();
      }
    }
    for (const pid of roots) {
      if (!pid || (pid === child.pid && child.exitCode !== null)) continue;
      if (pid === child.pid) await Promise.race([sleep(1000), once(child, 'exit')]);
      if (pid !== child.pid || child.exitCode === null) {
        await once(spawn('taskkill.exe', ['/PID', String(pid), '/T', '/F'], { windowsHide: true }), 'close');
      }
    }
  }
  try {
    const port = await waitFor(async () => {
      const logPort = /DevTools listening on ws:\/\/127\.0\.0\.1:(\d+)/.exec(logs)?.[1];
      return logPort || (await readFile(join(profile, 'DevToolsActivePort'), 'utf8')).split(/\r?\n/)[0];
    }, 'browser port');
    json = path => fetch('http://127.0.0.1:' + port + path, {
      signal: AbortSignal.timeout(1500),
    }).then(response => response.json());
    const target = await waitFor(async () => (await json('/json/list'))
      .find(item => item.type === 'page' && (item.url.startsWith('app://console/') || item.url.startsWith('http://127.0.0.1:'))), 'Console');
    page = await connect(target.webSocketDebuggerUrl);
    await waitFor(() => evaluate(page, "document.querySelector('#session-title')?.textContent === '会话 1' && !document.querySelector('#run [type=submit]').disabled"), 'ready input');
    return { kind, page, json, roots, close, startupMs: performance.now() - begin, url };
  } catch (error) {
    if (logs) console.error(logs);
    await close();
    throw error;
  }
}

async function quickSamples(app, native) {
  const { page, json } = app;
  const args = { quick: true, workspace: 1, session: 1 };
  const open = () => evaluate(page, 'sekaiDesktop.openWindow(' + JSON.stringify(args) + ')');
  await open();
  const target = await waitFor(async () => (await json('/json/list')).find(item => item.url.includes('quick=1')), 'quick window');
  const quick = await connect(target.webSocketDebuggerUrl);
  const keys = native && keyboard();
  const hide = () => evaluate(quick, 'sekaiDesktop.openWindow({quick:false,workspace:1,session:1})');
  const inputFocused = "document.hasFocus() && document.activeElement === document.querySelector('#run textarea')";
  try {
    if (keys && (await keys.ready).trim() !== 'True') throw new Error('Windows has no Ctrl+Alt+Space registration');
    await waitFor(() => evaluate(quick, "document.querySelector('#session-title')?.textContent === '会话 1'"), 'quick target');
    await evaluate(quick, `(() => {
      const mark = () => {
        if (document.hasFocus() && document.activeElement === document.querySelector('#run textarea')) {
          window.quickFocusTime ||= Date.now();
        }
      };
      window.addEventListener('focus', mark, true);
      document.addEventListener('visibilitychange', mark);
    })()`);
    const samples = [];
    for (let index = 0; index < 30; index++) {
      await hide();
      await waitFor(() => evaluate(page, 'document.hasFocus()'), 'main focus', 3000);
      await evaluate(quick, 'window.quickFocusTime = 0');
      let started;
      if (keys) started = await keys.press();
      else {
        started = performance.now();
        await open();
      }
      const focused = await waitFor(() => evaluate(quick, inputFocused + ' && (window.quickFocusTime || Date.now())'),
        'quick focus', 3000).catch(async error => {
        const state = await evaluate(quick, '[document.visibilityState, document.hasFocus(), document.activeElement.tagName]');
        throw new Error('Quick window state after trigger ' + JSON.stringify(state), { cause: error });
      });
      samples.push(keys ? focused - started : performance.now() - started);
    }
    await hide();
    return round(p95(samples));
  } finally { keys?.close(); quick.close(); }
}

async function sample(app) {
  const { page, json, roots } = app;
  const invoke = (method, value = {}) => evaluate(page, 'sekaiDesktop.' + method + '(' + JSON.stringify(value) + ')');
  const edgeApi = async (path, method = 'GET') => {
    const token = new URLSearchParams(app.url.hash.slice(1)).get('token');
    const response = await fetch(new URL('/api/' + path, app.url), {
      method, headers: { Authorization: 'Bearer ' + token },
    });
    if (!response.ok) throw new Error('Worker fixture failed with HTTP ' + response.status);
    return response.json();
  };
  const worker = app.kind === 'electron' ? (await invoke('startWorker')).value : await edgeApi('local/start', 'POST');
  if (!worker?.id) throw new Error('Unable to start benchmark Worker');
  await waitFor(async () => {
    const state = app.kind === 'electron' ? (await invoke('readDevices')).value : await edgeApi('state');
    return state?.devices.some(device => device.id === worker.id && device.online);
  }, 'benchmark Worker online');
  await evaluate(page, "document.querySelector('#show-details').click()");
  const frameMs = await evaluate(page, `new Promise((resolve, reject) => {
    let tries = 0;
    function begin() {
      const diff = document.querySelector('#evidence .diff-output');
      if (!diff) {
        if (++tries < 120) return requestAnimationFrame(begin);
        return reject(new Error('Diff did not load'));
      }
      diff.scrollIntoView();
      const times = [];
      let previous = performance.now();
      function step(stamp) {
        times.push(stamp - previous);
        previous = stamp;
        diff.scrollTop += 360;
        if (times.length < 120) requestAnimationFrame(step);
        else resolve(times.slice(2));
      }
      requestAnimationFrame(step);
    }
    begin();
  })`);
  const before = processMetrics(roots);
  const idleStart = performance.now();
  await sleep(60_000);
  const after = processMetrics(roots);
  const idleMs = performance.now() - idleStart;
  const idleCpu = (after.cpuTime - before.cpuTime) / (idleMs * 10_000 * availableParallelism()) * 100;
  const result = { diffP95Ms: round(p95(frameMs)), idleCpuPct: round(idleCpu), privateWorkingSetMiB: round(after.privateBytes / 2 ** 20) };
  if (app.kind === 'electron') {
    const native = process.env.SEKAI_BENCH_NATIVE_HOTKEY === '1';
    result[native ? 'quickWindowHotkeyP95Ms' : 'quickWindowIpcP95Ms'] = await quickSamples(app, native);
    if (manifest) {
      const plugin = JSON.parse(await readFile(manifest, 'utf8'));
      const installed = await invoke('installPlugin', { manifest, trusted: true, grants: plugin.permissions });
      if (!installed.ok) throw new Error(installed.error);
      const baseline = processMetrics(roots).privateBytes;
      for (let index = 0; index < 50; index++) {
        const opened = await invoke('showPlugin', { id: plugin.id, contribution: plugin.desktop_ui.contributions[0].id });
        if (!opened.ok) throw new Error(opened.error);
        await invoke('hidePlugin');
      }
      await sleep(30_000);
      result.pluginCycleRemainingViews = (await json('/json/list')).filter(item => item.url.startsWith('sekai-plugin://')).length;
      result.pluginCycleWorkingSetDeltaMiB = round((processMetrics(roots).privateBytes - baseline) / 2 ** 20);
    }
  }
  return result;
}

async function main() {
  const directory = await mkdtemp(join(tmpdir(), 'sekai-benchmark-'));
  const workspace = join(directory, 'workspace');
  await mkdir(workspace);
  const result = { windows: release(), memoryGiB: round(totalmem() / 2 ** 30), logicalProcessors: availableParallelism() };
  if (process.env.SEKAI_BENCH_QUICK_ONLY === '1') {
    const data = join(directory, 'electron-data');
    await seed(data, workspace);
    const app = await start('electron', data, join(directory, 'electron'));
    try {
      const latency = await quickSamples(app, true);
      console.log('Ctrl+Alt+Space P95: ' + latency + ' ms');
    } finally { await app.close(); }
    return;
  }
  for (const kind of ['electron', 'edge']) {
    const data = join(directory, kind + '-data');
    await seed(data, workspace);
    const cold = [];
    for (let index = 0; index < 20; index++) {
      const app = await start(kind, data, join(directory, kind + '-' + index));
      cold.push(app.startupMs);
      try {
        if (index === 19) result[kind] = { coldP95Ms: round(p95(cold)), ...await sample(app) };
      } finally { await app.close(); }
    }
    console.log(kind, result[kind]);
  }
  const path = resolve('target/sekai-desktop-benchmark.json');
  await writeFile(path, JSON.stringify(result, null, 2) + '\n');
  console.log(path);
}
main().catch(error => { console.error(error); process.exitCode = 1; });
