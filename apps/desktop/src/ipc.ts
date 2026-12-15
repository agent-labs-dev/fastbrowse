// What the panel and the main process say to each other. The panel is the window's own page and holds no secret and no
// browser: it sends the person's choices and draws what the main process sends back.

import type {
  AuthorizeRequest,
  BrowserEvent,
  BrowserWarningEvent,
  ImagesHeldEvent,
  Status,
  StepEvent,
} from 'fastbrowse';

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

export interface StartRequest {
  task: string;
  /** The address to start on; without one the run proposes it from the task. */
  start?: string;
  /** The named profile whose cookies and storage the run's tabs use. */
  profile: string;
  /** Ask the core to treat irreversible steps the task asks for as authorized, so they are not held for the person. */
  authorizeIrreversible: boolean;
  /** Film the run into the app's recordings folder. The core needs ffmpeg for it and refuses the run without it. */
  record: boolean;
}

/** A stored secret as the panel may see it: never its value. */
export interface SecretSummary {
  name: string;
  origins: string[];
}

export interface TabView {
  tabId: number;
  title: string;
  url: string;
  active: boolean;
}

/** How a run ended, as the panel shows it. `status` is the core's own, never rounded up. */
export interface Ending {
  status: Status;
  /** The answer, or the question or reason the run stopped with. */
  message: string | null;
  retryable: boolean;
}

/** What a run cost, from the core's cost lines. `dollars` is the priced lines' sum; `unpriced` counts the lines with no price. */
export interface Ledger {
  jevCalls: number;
  llmCalls: number;
  inputTokens: number;
  outputTokens: number;
  dollars: number;
  unpriced: number;
}

/** A run the app remembers. Recordings are paths the core wrote; the panel names one by `id` and its place. `steps` and `ledger` are null when the core reported nothing for the ending, which is unknown and not zero. */
export interface RunRecord {
  id: string;
  task: string;
  profile: string;
  /** Milliseconds since the epoch. */
  startedAt: number;
  endedAt: number;
  ending: Ending;
  steps: number | null;
  recordings: string[];
  ledger: Ledger | null;
}

export type RunEventPayload = StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent;

/** One thing the main process tells the panel, in the order it happened. */
export type PanelMessage =
  | { type: 'started'; task: string; profile: string }
  | { type: 'event'; event: RunEventPayload }
  | { type: 'authorize'; id: string; request: AuthorizeRequest }
  | { type: 'authorize-settled'; id: string }
  | { type: 'steer'; steerId: string; text: string }
  | { type: 'ended'; ending: Ending }
  /** Something the person should know that is not part of the run, such as a run that could not be saved. */
  | { type: 'notice'; message: string }
  | { type: 'tabs'; tabs: TabView[] }
  | { type: 'sidecar'; state: 'ready' | 'failed'; message: string | null };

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
