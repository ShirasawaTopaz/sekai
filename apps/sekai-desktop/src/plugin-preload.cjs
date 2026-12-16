const { contextBridge, ipcRenderer } = require('electron');
contextBridge.exposeInMainWorld('sekaiPlugin', {
  context: () => ipcRenderer.invoke('sekai-plugin:context'),
  invokePanelAction: (panel, action) => ipcRenderer.invoke('sekai-plugin:action', panel, action),
});
