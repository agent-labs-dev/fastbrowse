// The panel's only door to the main process. A sandboxed preload can load nothing but Electron, so the channel names
// are written here and checked against the app's own by their type.

const { contextBridge, ipcRenderer } = require('electron') as typeof import('electron');

import type { ChannelName, PanelBridge, PanelMessage } from './ipc.ts';

const call = <Answer extends unknown = void>(channel: ChannelName, ...args: unknown[]) =>
  ipcRenderer.invoke(channel, ...args) as Promise<Answer>;

const bridge: PanelBridge = {
  start: request => call('run:start', request),
  stop: () => call('run:stop'),
  approve: (id, allow) => call('run:approve', id, allow),
  steer: text => call<string>('run:steer', text),
  listRuns: () => call<Awaited<ReturnType<PanelBridge['listRuns']>>>('history:list'),
  openRecording: (runId, index) => call('history:recording', runId, index),
  listSecrets: () => call<Awaited<ReturnType<PanelBridge['listSecrets']>>>('secrets:list'),
  setSecret: (name, origins, value) => call('secrets:set', name, origins, value),
  deleteSecret: name => call('secrets:delete', name),
  showTab: tabId => call('tab:show', tabId),
  closeTab: tabId => call('tab:close', tabId),
  onPanel: listener => void ipcRenderer.on('panel', (_event, message: PanelMessage) => listener(message)),
};

contextBridge.exposeInMainWorld('fastbrowse', bridge);
