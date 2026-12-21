// What the run panel shows, as a function of what the main process has told it. Pure and browser-safe with zero
// runtime imports, so any renderer or test can consume it without Node or a bundler.

import type { ImagesHeldEvent, Refuser, StepResult } from '../protocol.ts';
import type {
  AuthorizeRequest,
  Ending,
  Ledger,
  PanelMessage,
  RunEventPayload,
  RunRecord,
  SecretSummary,
  StartRequest,
  TabView,
} from './types.ts';

export type {
  AuthorizeRequest,
  Ending,
  Ledger,
  PanelMessage,
  RunEventPayload,
  RunRecord,
  SecretSummary,
  StartRequest,
  TabView,
};

export type ImagesHeldReason = ImagesHeldEvent['reason'];
type StepOutcome = StepResult['outcome'];

export interface StepLine {
  index: number;
  operation: string;
  target: string | null;
  note: string | null;
  outcome: StepOutcome;
  /** Who refused the step, when it was refused: the core's own gate, or the person asked. */
  refusedBy: Refuser | null;
  /** The text of each steer this step is the first after, so the person sees what their words changed. */
  followed: string[];
}

export type TimelineItem = { kind: 'step'; step: StepLine } | { kind: 'steer'; steerId: string; text: string };

export interface PanelState {
  phase: 'idle' | 'running' | 'ended';
  task: string;
  profile: string;
  items: TimelineItem[];
  /** The step the run holds for the person, if one is waiting. */
  ask: { id: string; request: AuthorizeRequest } | null;
  /** Why the run reads pages as text only, once it does. */
  imagesHeld: ImagesHeldReason | null;
  ending: Ending | null;
  tabs: TabView[];
  sidecar: { state: 'ready' | 'failed'; message: string | null } | null;
}

export const initial: PanelState = {
  phase: 'idle',
  task: '',
  profile: 'default',
  items: [],
  ask: null,
  imagesHeld: null,
  ending: null,
  tabs: [],
  sidecar: null,
};

export function reduce(state: PanelState, message: PanelMessage): PanelState {
  switch (message.type) {
    case 'started':
      return {
        ...initial,
        tabs: state.tabs,
        sidecar: state.sidecar,
        phase: 'running',
        task: message.task,
        profile: message.profile,
      };
    case 'event': {
      const { event } = message;
      if (event.type === 'images_held') return { ...state, imagesHeld: event.reason };
      if (event.type !== 'step') return state;
      const { step } = event;
      const steers = new Map(
        state.items.flatMap(item => (item.kind === 'steer' ? [[item.steerId, item.text] as const] : [])),
      );
      const line: StepLine = {
        index: step.index,
        operation: step.operation,
        target: step.target,
        note: step.note,
        outcome: step.outcome,
        refusedBy: step.refused_by ?? null,
        followed: (step.steer_ids ?? []).flatMap(id => steers.get(id) ?? []),
      };
      return { ...state, items: [...state.items, { kind: 'step', step: line }] };
    }
    case 'authorize':
      return { ...state, ask: { id: message.id, request: message.request } };
    case 'authorize-settled':
      return state.ask?.id === message.id ? { ...state, ask: null } : state;
    case 'steer':
      return { ...state, items: [...state.items, { kind: 'steer', steerId: message.steerId, text: message.text }] };
    case 'ended':
      return { ...state, phase: 'ended', ask: null, ending: message.ending };
    case 'notice':
      return state;
    case 'tabs':
      return { ...state, tabs: message.tabs };
    case 'sidecar':
      return { ...state, sidecar: { state: message.state, message: message.message } };
  }
}

/** A run's ledger as one line: the calls, tokens and dollars the core counted. Lines the core did not price are said so, and a run the core reported no cost for is unknown, not free. */
export function ledgerLine(ledger: Ledger | null): string {
  if (ledger === null) return 'cost unknown';
  const parts = [
    `${ledger.llmCalls} model calls`,
    `${ledger.jevCalls} Jev calls`,
    `${ledger.inputTokens + ledger.outputTokens} tokens`,
    `$${ledger.dollars.toFixed(4)}`,
  ];
  if (ledger.unpriced > 0) parts.push(`${ledger.unpriced} unpriced`);
  return parts.join(', ');
}
