// Domain types shared between an Electron host's main process and its run panel renderer. Type-only so browser
// renderers can import them without pulling in any Node modules.

import type {
  BrowserEvent,
  BrowserWarningEvent,
  ImagesHeldEvent,
  RunAuthorizeParams,
  Status,
  StepEvent,
} from '../protocol.ts';

/** A step the run holds for the person: what it would do, and why it is held. */
export type AuthorizeRequest = Omit<RunAuthorizeParams, 'run_id'>;

export interface StartRequest {
  task: string;
  start?: string;
  profile: string;
  authorizeIrreversible: boolean;
  record: boolean;
}

export interface TabView {
  tabId: number;
  url: string;
  title: string;
  active: boolean;
  openerTabId?: number;
}

export interface SecretSummary {
  name: string;
  origins: string[];
}

export interface Ending {
  status: Status;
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

/** A run kept in history. Recordings are paths the core wrote; `steps` and `ledger` are null when the core reported nothing for the ending, which is unknown and not zero. */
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

/** One thing the main process tells the run panel, in the order it happened. */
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
