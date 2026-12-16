export const desktop = globalThis.sekaiDesktop;

export async function invoke(method, values) {
  const result = await desktop[method](values);
  if (!result.ok) throw Object.assign(new Error(result.error), { status: result.status });
  return result.value;
}

const operations = [
  ['workspaces', 'listWorkspaces', 'addWorkspace'],
  ['workspaces/pick', null, 'pickWorkspace'],
  ['workspaces/(\\d+)/relocate', null, 'relocateWorkspace'],
  ['workspaces/(\\d+)/close', null, 'closeWorkspace'],
  ['workspaces/(\\d+)/file', 'previewFile', 'openFile'],
  ['settings/model', 'modelStatus', 'configureModel'],
  ['desktop/window', null, 'openWindow'],
  ['runs', 'listRecentRuns'],
  ['workspaces/(\\d+)/sessions', 'listSessions', 'addSession'],
  ['sessions/(\\d+)', 'readSession'],
  ['sessions/(\\d+)/requests', 'lookupRequest'],
  ['sessions/(\\d+)/rename', null, 'renameSession'],
  ['sessions/(\\d+)/events', 'readSessionEvents'],
  ['sessions/(\\d+)/runs', null, 'submitRun'],
  ['runs/(\\d+)/evidence', 'readEvidence'],
  ['runs/(\\d+)/cancel', null, 'cancelRun'],
  ['runs/(\\d+)/text', 'readRunText'],
  ['runs/(\\d+)/approval', 'readApproval', 'decideApproval'],
  ['state', 'readDevices'],
  ['local/start', null, 'startWorker'],
  ['local/imported', null, 'startImportedWorker'],
  ['local/stop', null, 'stopWorker'],
  ['inspect', null, 'inspectWorker'],
  ['device-tasks', 'listDeviceTasks', 'submitDeviceTask'],
  ['device-tasks/([^/]+)', 'readDeviceTask', 'cancelDeviceTask'],
  ['plugins', 'listPlugins', 'installPlugin'],
  ['plugin-changes', 'listPluginChanges'],
  ['plugins/([^/]+)', null, 'changePlugin'],
  ['plugins/([^/]+)/panels/([^/]+)', null, 'invokePanel'],
].map(([path, get, post]) => [new RegExp('^' + path + '$'), get, post]);

export function desktopApi(path, data) {
  const [route, search] = path.split('?');
  const params = Object.fromEntries(new URLSearchParams(search));
  for (const [pattern, get, post] of operations) {
    const match = pattern.exec(route);
    if (!match) continue;
    const method = data === undefined ? get : post;
    if (!method) break;
    const [, id, panel] = match;
    const values = { ...params, ...data };
    if (id) {
      if (method === 'lookupRequest') values.request = values.id;
      if (method === 'decideApproval') values.approval = values.id;
      values.id = decodeURIComponent(id);
    }
    if (panel) values.panel = decodeURIComponent(panel);
    if (method === 'readSessionEvents') values.after = Number(values.after);
    return invoke(method, values);
  }
  throw new Error('未知的桌面操作');
}

export function connectionControls(change) {
  let connected = false;
  const button = document.querySelector('#restart-host');
  button.onclick = () => invoke('restartHost');
  desktop.subscribe(message => {
    if (message.kind !== 'connection') return;
    connected = message.status === 'ready';
    button.hidden = message.status !== 'offline';
    const connection = document.querySelector('#connection') ?? document.querySelector('#connection-text');
    connection.textContent = connected ? '已连接本机' : message.status === 'offline' ? '本机宿主已断开' : '正在启动本机宿主';
    connection.title = message.detail ?? '';
    change(connected);
  });
  return () => connected;
}
