const { contextBridge, ipcRenderer } = require('electron');
contextBridge.exposeInMainWorld('app', {
  start: (task, start) => ipcRenderer.send('run:start', { task, start }),
  stop: () => ipcRenderer.send('run:stop'),
  on: (channel, fn) => ipcRenderer.on(channel, (_e, data) => fn(data)),
  config: () => ipcRenderer.invoke('config'),
});
