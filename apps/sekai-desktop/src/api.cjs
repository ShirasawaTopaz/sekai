const id = value => {
  if (!Number.isSafeInteger(Number(value)) || !/^[1-9]\d*$/.test(String(value))) throw new Error('无效的记录 ID');
  return Number(value);
};
const text = (value, max, empty = false) => {
  if (typeof value !== 'string' || (!empty && !value.length) || value.includes('\0') ||
      Buffer.byteLength(value) > max) throw new Error('无效的文本参数');
  return value;
};
const bool = value => {
  if (typeof value !== 'boolean') throw new Error('无效的选项');
  return value;
};
const named = value => {
  if (!/^[a-z0-9][a-z0-9_-]{0,47}$/.test(text(value, 48))) throw new Error('无效的插件标识');
  return value;
};
const token = value => encodeURIComponent(text(value, 128));
const scope = value => ({
  workspace_id: value.workspace_id ? id(value.workspace_id) : null,
  session_id: value.session_id ? id(value.session_id) : null,
});
const query = values => new URLSearchParams(Object.entries(values).filter(([, value]) => value != null));
const target = value => ({ id: text(value.id, 256), boot: text(value.boot, 40) });
const choose = (value, values) => {
  if (!values.includes(value)) throw new Error('无效的操作');
  return value;
};
const permits = ['tools', 'model', 'panels', 'events', 'services', 'desktop_ui'];
const grants = values => {
  if (!Array.isArray(values) || values.length > permits.length) throw new Error('无效的权限');
  return values.map(value => choose(value, permits));
};

const routes = {
  listWorkspaces: () => ['workspaces'],
  addWorkspace: v => ['workspaces', { path: text(v.path, 8192) }],
  relocateWorkspace: v => ['workspaces/' + id(v.id) + '/relocate', { path: text(v.path, 8192) }],
  closeWorkspace: v => ['workspaces/' + id(v.id) + '/close', {}],
  previewFile: v => ['workspaces/' + id(v.id) + '/file?' + query({ path: text(v.path, 8192) })],
  openFile: v => ['workspaces/' + id(v.id) + '/file', { path: text(v.path, 8192) }],
  modelStatus: () => ['settings/model'],
  configureModel: v => ['settings/model', { key: text(v.key, 4096) }],
  listRecentRuns: () => ['runs?limit=1000'],
  listSessions: v => ['workspaces/' + id(v.id) + '/sessions'],
  addSession: v => ['workspaces/' + id(v.id) + '/sessions', { title: text(v.title, 1024) }],
  readSession: v => ['sessions/' + id(v.id)],
  lookupRequest: v => ['sessions/' + id(v.id) + '/requests?' + query({ id: text(v.request, 128) })],
  renameSession: v => ['sessions/' + id(v.id) + '/rename', { title: text(v.title, 1024) }],
  readSessionEvents: v => {
    if (!Number.isSafeInteger(v.after) || v.after < 0) throw new Error('无效的事件游标');
    return ['sessions/' + id(v.id) + '/events?after=' + v.after];
  },
  submitRun: v => ['sessions/' + id(v.id) + '/runs', {
    request_id: text(v.request_id, 128), prompt: text(v.prompt, 16384), allow_changes: bool(v.allow_changes),
    model: v.model == null ? null : { plugin: named(v.model.plugin), model: named(v.model.model) },
  }],
  readEvidence: v => ['runs/' + id(v.id) + '/evidence'],
  cancelRun: v => ['runs/' + id(v.id) + '/cancel', {}],
  readRunText: v => ['runs/' + id(v.id) + '/text'],
  readApproval: v => ['runs/' + id(v.id) + '/approval'],
  decideApproval: v => ['runs/' + id(v.id) + '/approval', { id: text(v.approval, 128), approved: bool(v.approved) }],
  readDevices: () => ['state'],
  startWorker: () => ['local/start', {}],
  startImportedWorker: () => ['local/imported', {}],
  stopWorker: v => ['local/stop', { id: text(v.id, 256) }],
  inspectWorker: v => ['inspect', target(v)],
  listDeviceTasks: () => ['device-tasks?limit=1000'],
  submitDeviceTask: v => ['device-tasks', {
    ...target(v), request_id: text(v.request_id, 36), name: text(v.name, 128), args: text(v.args, 3500, true),
  }],
  readDeviceTask: v => ['device-tasks/' + token(v.id)],
  cancelDeviceTask: v => ['device-tasks/' + token(v.id), {}],
  listPlugins: v => ['plugins?' + query(scope(v))],
  listBuiltinUi: v => ['desktop-extensions?' + query(scope(v))],
  listPluginChanges: () => ['plugin-changes'],
  installPlugin: v => ['plugins', { manifest: text(v.manifest, 8192), trusted: bool(v.trusted), grants: grants(v.grants) }],
  changePlugin: v => ['plugins/' + named(v.id), { action: choose(v.action, ['enable', 'disable', 'remove']) }],
  invokePanel: v => {
    if (!Number.isSafeInteger(v.action) || v.action < 0 || v.action > 255) throw new Error('无效的面板操作');
    return ['plugins/' + named(v.id) + '/panels/' + named(v.panel), { ...scope(v), action: v.action }];
  },
};

module.exports = { routes, id, bool, named, scope, query };
