const { contextBridge, ipcRenderer } = require('electron');

const methods = [
  'listWorkspaces', 'addWorkspace', 'relocateWorkspace', 'closeWorkspace', 'previewFile', 'openFile',
  'modelStatus', 'configureModel', 'pickWorkspace', 'openWindow', 'openRun', 'listRecentRuns',
  'listSessions', 'addSession', 'readSession', 'lookupRequest', 'renameSession', 'readSessionEvents',
  'submitRun', 'readEvidence', 'cancelRun', 'readRunText', 'readApproval', 'decideApproval',
  'readDevices', 'startWorker', 'startImportedWorker', 'stopWorker', 'inspectWorker',
  'listDeviceTasks', 'submitDeviceTask', 'readDeviceTask', 'cancelDeviceTask',
  'listPlugins', 'listPluginChanges', 'installPlugin', 'changePlugin', 'invokePanel', 'restartHost',
  'importProfile', 'selectScope', 'showPlugin', 'placePlugin', 'hidePlugin', 'listBuiltinUi',
];
const api = Object.fromEntries(methods.map(method => [method, values => ipcRenderer.invoke('sekai:' + method, values)]));
api.subscribe = listener => {
  const handler = (_, message) => listener(message);
  ipcRenderer.on('sekai:update', handler);
  return () => ipcRenderer.removeListener('sekai:update', handler);
};
contextBridge.exposeInMainWorld('sekaiDesktop', api);
