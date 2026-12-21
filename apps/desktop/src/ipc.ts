// What the panel and the main process say to each other. The panel is the window's own page and holds no secret and no
// browser: it sends the person's choices and draws what the main process sends back.

import type {
  Ending,
  Ledger,
  PanelMessage,
  RunEventPayload,
  RunRecord,
  SecretSummary,
  StartRequest,
  TabView,
} from 'fastbrowse/electron/panel';

export type { Ending, Ledger, PanelMessage, RunEventPayload, RunRecord, SecretSummary, StartRequest, TabView };

export const Channel = {
  start: 'run:start',
  stop: 'run:stop',
  approve: 'run:approve',
  steer: 'run:steer',
  listRuns: 'history:list',
  openRecording: 'history:recording',
  listSecrets: 'secrets:list',
  setSecret: 'secrets:set',
  deleteSecret: 'secrets:delete',
  showTab: 'tab:show',
  closeTab: 'tab:close',
  panel: 'panel',
} as const;
export type ChannelName = (typeof Channel)[keyof typeof Channel];

/** What the panel can ask of the main process. */
export interface AppApi {
  start(request: StartRequest): Promise<void>;
  stop(): void;
  approve(id: string, allow: boolean): void;
  steer(text: string): Promise<string>;
  listRuns(): RunRecord[];
  openRecording(runId: string, index: number): Promise<void>;
  listSecrets(): SecretSummary[];
  setSecret(name: string, origins: string[], value: string): void;
  deleteSecret(name: string): void;
  showTab(tabId: number): void;
  closeTab(tabId: number): void;
}

/** `AppApi` as the panel holds it: every call crosses a process boundary, so each answers with a promise. */
export type PanelBridge = {
  [Call in keyof AppApi]: (...args: Parameters<AppApi[Call]>) => Promise<Awaited<ReturnType<AppApi[Call]>>>;
} & { onPanel(listener: (message: PanelMessage) => void): void };

/** The part of Electron's `ipcMain` the wiring uses. */
export interface IpcMainLike {
  handle(channel: string, listener: (event: { sender: unknown }, ...args: unknown[]) => unknown): void;
}

function text(value: unknown, what: string): string {
  if (typeof value !== 'string') throw new TypeError(`${what} must be a string`);
  return value;
}

function id(value: unknown, what: string): number {
  if (typeof value !== 'number' || !Number.isInteger(value)) throw new TypeError(`${what} must be an integer`);
  return value;
}

function startRequest(value: unknown): StartRequest {
  const given = (typeof value === 'object' && value !== null ? value : {}) as Record<string, unknown>;
  const request: StartRequest = {
    task: text(given.task, 'task'),
    profile: text(given.profile, 'profile'),
    authorizeIrreversible: given.authorizeIrreversible === true,
    record: given.record === true,
  };
  if (typeof given.start === 'string' && given.start.trim() !== '') request.start = given.start.trim();
  return request;
}

/** Answer the panel's calls from `api`, and only the panel's: a page a run opened never reaches this. */
export function registerIpc(ipc: IpcMainLike, api: AppApi, isPanel: (sender: unknown) => boolean): void {
  const on = (channel: ChannelName, call: (...args: unknown[]) => unknown) => {
    ipc.handle(channel, (event, ...args) => {
      if (!isPanel(event.sender)) throw new Error(`${channel} is answered only to the app's own panel`);
      return call(...args);
    });
  };
  on(Channel.start, request => api.start(startRequest(request)));
  on(Channel.stop, () => api.stop());
  on(Channel.approve, (approval, allow) => api.approve(text(approval, 'id'), allow === true));
  on(Channel.steer, message => api.steer(text(message, 'text')));
  on(Channel.listRuns, () => api.listRuns());
  on(Channel.openRecording, (run, index) => api.openRecording(text(run, 'run'), id(index, 'recording')));
  on(Channel.listSecrets, () => api.listSecrets());
  on(Channel.setSecret, (name, origins, value) => {
    if (!Array.isArray(origins)) throw new TypeError('origins must be a list');
    api.setSecret(
      text(name, 'name'),
      origins.map(origin => text(origin, 'origin')),
      text(value, 'value'),
    );
  });
  on(Channel.deleteSecret, name => api.deleteSecret(text(name, 'name')));
  on(Channel.showTab, tab => api.showTab(id(tab, 'tab')));
  on(Channel.closeTab, tab => api.closeTab(id(tab, 'tab')));
}
