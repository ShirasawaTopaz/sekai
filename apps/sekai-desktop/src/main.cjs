const {
  app, BrowserWindow, dialog, globalShortcut, ipcMain, Menu, nativeImage, Notification, protocol, Tray,
} = require('electron');
const fs = require('node:fs/promises');
const { mkdirSync } = require('node:fs');
const { join } = require('node:path');
const { Host } = require('./host.cjs');
const { routes, id, bool, scope } = require('./api.cjs');
const { importProfile } = require('./profile.cjs');
const { PluginView } = require('./plugin-view.cjs');

protocol.registerSchemesAsPrivileged([
  { scheme: 'app', privileges: { standard: true, secure: true, supportFetchAPI: true } },
  { scheme: 'sekai-plugin', privileges: { standard: true, secure: true, supportFetchAPI: true } },
]);
const customProfile = app.commandLine.getSwitchValue('user-data-dir');
const profile = customProfile || join(app.getPath('appData'), 'Sekai Desktop');
mkdirSync(profile, { recursive: true });
app.setPath('userData', profile);
app.setAppUserModelId('com.sekai.desktop');
const staged = join(app.getAppPath(), '.staged');
const assets = new Map([
  ['/', ['sessions.html', 'text/html']], ['/devices', ['index.html', 'text/html']],
  ...['sessions.js', 'app.js', 'desktop.js', 'profile.js', 'virtual-list.js', 'compact-layout.js']
    .map(file => ['/' + file, [file, 'text/javascript']]),
  ['/style.css', ['style.css', 'text/css']],
]);
const policies = {
  'Content-Security-Policy': "default-src 'self'; connect-src 'none'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
  'Referrer-Policy': 'no-referrer',
  'X-Content-Type-Options': 'nosniff',
};
const local = (url, pages) => {
  try {
    const value = new URL(url);
    return value.protocol === 'app:' && value.hostname === 'console' && !value.port &&
      !value.username && !value.password && (!pages || ['/', '/devices'].includes(value.pathname));
  } catch { return false; }
};

let main;
let quick;
let tray;
let host;
let plugins;
let quitting = false;
let currentScope = {};
let approvalActive = false;
let notificationState = new Set();
let notificationQueue = Promise.resolve();
let notifyReady = false;
let balloonDestination;

function send(window, message) {
  if (window && !window.isDestroyed() && local(window.webContents.getURL(), true)) {
    window.webContents.send('sekai:update', message);
  }
}
function broadcast(message) {
  send(main, message);
  send(quick, message);
}
function createWindow(isQuick, search = '') {
  const window = new BrowserWindow({
    width: isQuick ? 760 : 1310, height: isQuick ? 540 : 870,
    minWidth: isQuick ? 490 : 730, minHeight: isQuick ? 300 : 540,
    show: false, alwaysOnTop: isQuick, skipTaskbar: isQuick, autoHideMenuBar: true,
    webPreferences: {
      preload: join(__dirname, 'preload.cjs'), sandbox: true, contextIsolation: true,
      nodeIntegration: false, webSecurity: true, spellcheck: false,
    },
  });
  const contents = window.webContents;
  contents.session.setPermissionRequestHandler((_, __, callback) => callback(false));
  contents.session.setPermissionCheckHandler(() => false);
  contents.setWindowOpenHandler(() => ({ action: 'deny' }));
  contents.on('will-frame-navigate', event => {
    if (!event.isMainFrame || !local(event.url, true) ||
        (isQuick && new URL(event.url).searchParams.get('quick') !== '1')) event.preventDefault();
  });
  contents.on('will-redirect', event => event.preventDefault());
  contents.on('will-attach-webview', event => event.preventDefault());
  contents.on('did-start-navigation', event => {
    if (!isQuick && event.isMainFrame && !event.isSameDocument) {
      plugins?.close();
      currentScope = {};
    }
  });
  contents.on('render-process-gone', () => { if (!isQuick) plugins?.close(); });
  contents.on('dom-ready', () => send(window, { kind: 'connection', status: host.status, detail: host.lastError }));
  window.on('close', event => {
    if (!quitting) {
      event.preventDefault();
      window.hide();
      if (!isQuick) plugins?.close();
    }
  });
  window.on('hide', () => {
    if (!isQuick) plugins?.close();
  });
  window.on('show', () => send(window, { kind: 'reset' }));
  window.once('ready-to-show', () => { if (!quitting) window.show(); });
  void window.loadURL('app://console/' + search);
  return window;
}

function front(window) {
  if (window.isMinimized()) window.restore();
  window.show();
  window.focus();
}
function openMain(destination = {}) {
  const { workspace, session, run, task } = destination;
  if (!main) {
    const query = new URLSearchParams();
    if (workspace) query.set('workspace', workspace);
    if (session) query.set('session', session);
    if (run) query.set('run', run);
    main = createWindow(false, query.size ? '?' + query : '');
    return;
  }
  if (task) void main.loadURL('app://console/devices?' + new URLSearchParams({ task }));
  else if (!local(main.webContents.getURL(), true) || new URL(main.webContents.getURL()).pathname !== '/') {
    if (workspace) void main.loadURL('app://console/?' + new URLSearchParams({ workspace, session: session || '', run: run || '' }));
    else if (main.webContents.getURL()) void main.loadURL('app://console/');
  } else if (workspace) send(main, { kind: 'navigate', workspace, session, run });
  if (main.webContents.getURL()) front(main);
}
function openQuick(destination = currentScope) {
  const workspace = destination.workspace_id;
  const session = destination.session_id;
  if (!quick) {
    const query = new URLSearchParams({ quick: 1 });
    if (workspace) query.set('workspace', workspace);
    if (session) query.set('session', session);
    quick = createWindow(true, '?' + query);
    return;
  }
  front(quick);
  send(quick, { kind: 'quick-focus', workspace, session });
}
function sender(event) {
  const window = [main, quick].find(candidate => candidate?.webContents === event.sender);
  if (!window || event.senderFrame !== event.sender.mainFrame || !local(event.senderFrame?.url, true)) {
    throw new Error('无效的调用窗口');
  }
  return window;
}
function handle(name, fn) {
  ipcMain.handle('sekai:' + name, async (event, values = {}) => {
    try { return { ok: true, value: await fn(values, sender(event), event) }; }
    catch (error) {
      return { ok: false, error: error.message, status: error.status };
    }
  });
}
function registerHandlers() {
  for (const [name, action] of Object.entries(routes)) {
    handle(name, values => host.request(...action(values)));
  }
  handle('pickWorkspace', async (_, window) => (await dialog.showOpenDialog(window, { properties: ['openDirectory'] })).filePaths[0]);
  handle('openWindow', (values, window) => {
    const workspace = values.workspace ? id(values.workspace) : undefined;
    const session = values.session ? id(values.session) : undefined;
    if (bool(values.quick)) openQuick({ workspace_id: workspace, session_id: session });
    else { openMain({ workspace, session }); if (window === quick) quick.hide(); }
  });
  handle('openRun', (values, window) => {
    openMain({ workspace: id(values.workspace), session: id(values.session), run: id(values.run) });
    if (window === quick) quick.hide();
  });
  handle('restartHost', () => { if (host.status === 'offline') host.start(); });
  handle('importProfile', (_, window) => importProfile(window, dialog));
  handle('selectScope', (values, window) => {
    if (window !== main) return;
    const next = scope(values);
    if (next.workspace_id !== currentScope.workspace_id || next.session_id !== currentScope.session_id) plugins.close();
    currentScope = next;
  });
  handle('showPlugin', (values, window) => {
    if (window !== main || approvalActive) throw new Error('当前窗口无法打开插件页面');
    return plugins.open(main, currentScope, values);
  });
  handle('placePlugin', (values, window) => { if (window === main) plugins.place(values); });
  handle('hidePlugin', (_, window) => { if (window === main) plugins.close(); });
}

function notify(body, destination) {
  const balloon = () => {
    if (!tray || tray.isDestroyed()) return;
    balloonDestination = destination;
    tray.displayBalloon({ title: 'Sekai', content: body });
  };
  if (!Notification.isSupported()) return balloon();
  const alert = new Notification({ title: 'Sekai', body });
  alert.once('click', () => openMain(destination));
  alert.once('failed', balloon);
  alert.show();
}

async function notifications() {
  const [runs, tasks] = await Promise.all([host.request('runs'), host.request('device-tasks')]);
  const items = [
    ...runs.map(({ run, waiting }) => ({
      key: 'run-' + run.id, status: waiting ? 'waiting' : run.status,
      destination: { workspace: run.workspace_id, session: run.session_id, run: run.id },
    })),
    ...tasks.map(([id, task]) => ({ key: 'device-' + id, status: task.status, destination: { task: id } })),
  ];
  approvalActive = runs.some(item => item.waiting);
  if (approvalActive) plugins.close();
  const labels = { waiting: '任务待审批', completed: '任务已完成', failed: '任务失败', cancelled: '任务已取消', unknown: '设备任务状态未知' };
  const next = new Set();
  for (const item of items) {
    if (!Object.hasOwn(labels, item.status)) continue;
    const key = item.key + ':' + item.status;
    next.add(key);
    if ((!notifyReady && item.status !== 'waiting') || notificationState.has(key) || main?.isFocused()) continue;
    notify(labels[item.status], item.destination);
  }
  notificationState = next;
  notifyReady = true;
}

function shortcuts() {
  const key = (process.env.SEKAI_DESKTOP_QUICK_KEY ?? 'SPACE').toUpperCase();
  const accelerator = key === 'SPACE' ? 'Ctrl+Alt+Space' : /^[A-Z0-9]$/.test(key) ? 'Ctrl+Alt+' + key : undefined;
  let registered = false;
  if (accelerator) {
    try { registered = globalShortcut.register(accelerator, () => openQuick()); }
    catch (error) { console.error('Quick shortcut:', error.message); }
  }
  const icon = nativeImage.createFromPath(join(__dirname, 'tray.png'));
  tray = new Tray(icon);
  tray.setToolTip(registered ? 'Sekai · ' + accelerator : 'Sekai');
  tray.setContextMenu(Menu.buildFromTemplate([
    { label: '打开 Sekai', click: () => openMain() },
    { label: registered ? '快捷输入 (' + accelerator + ')' : '快捷输入', click: () => openQuick() },
    { type: 'separator' }, { label: '退出', click: () => app.quit() },
  ]));
  tray.on('double-click', () => openMain());
  tray.on('balloon-click', () => { if (balloonDestination) openMain(balloonDestination); });
}

if (!app.requestSingleInstanceLock()) app.quit();
else {
  app.on('second-instance', (_, argv) => { if (host && !quitting) argv.includes('--quick') ? openQuick() : openMain(); });
  app.on('window-all-closed', () => {});
  app.on('before-quit', event => {
    if (quitting) return;
    event.preventDefault();
    quitting = true;
    globalShortcut.unregisterAll();
    plugins?.close();
    Promise.resolve(host?.stop()).finally(() => app.quit());
  });
  app.whenReady().then(() => {
    Menu.setApplicationMenu(null);
    protocol.handle('app', async request => {
      if (!local(request.url) || request.method !== 'GET') return new Response(null, { status: 404 });
      const asset = assets.get(new URL(request.url).pathname);
      if (!asset) return new Response(null, { status: 404 });
      const [file, type] = asset;
      return new Response(await fs.readFile(join(staged, 'console', file)), {
        headers: { ...policies, 'Content-Type': type + '; charset=utf-8' },
      });
    });
    const data = process.argv.indexOf('--data-dir');
    if (data >= 0 && !process.argv[data + 1]) throw new Error('Use --data-dir PATH');
    const args = data >= 0 ? ['--data-dir', process.argv[data + 1]] : [];
    const bin = app.isPackaged ? join(process.resourcesPath, 'bin') : join(app.getAppPath(), '../../target/debug');
    host = new Host(join(bin, process.platform === 'win32' ? 'sekai-agent.exe' : 'sekai-agent'), args);
    plugins = new PluginView(host, message => send(main, message));
    host.on('update', message => {
      if (message.kind === 'connection' && message.status !== 'ready') {
        approvalActive = false;
        plugins.close();
      }
      if (message.kind === 'approval' || message.kind === 'reset') plugins.close();
      if (message.kind === 'plugins' || message.kind === 'plugin-health') void plugins.revalidate();
      if (['reset', 'runs', 'approval', 'device-tasks'].includes(message.kind)) {
        notificationQueue = notificationQueue.then(notifications).catch(() => {});
      }
      broadcast(message);
    });
    registerHandlers();
    host.start();
    shortcuts();
    const startId = name => {
      const value = app.commandLine.getSwitchValue(name);
      return value ? id(value) : undefined;
    };
    openMain({ workspace: startId('workspace'), session: startId('session'), run: startId('run') });
    if (process.argv.includes('--quick')) openQuick();
  }).catch(error => { console.error(error); app.exit(1); });
}
