// Turn-by-turn browser session handle backed by `fastbrowse serve --stdio`.

import { abortable } from './abort.ts';
import { FastbrowseError } from './errors.ts';
import {
  Method,
  type RunResult,
  type SessionAction,
  type SessionActParams,
  type SessionActResult,
  type SessionClaim,
  type SessionCloseParams,
  type SessionCloseResult,
  type SessionDataCite,
  type SessionDoneParams,
  type SessionDoneResult,
  type SessionGiveUpParams,
  type SessionGiveUpResult,
  type SessionGiveUpStatus,
  type SessionOpenResult,
  type SessionPage,
} from './protocol.ts';
import type { Connection } from './rpc.ts';

/** Input passed to `FastbrowseSession.done`. */
export interface SessionDoneInput {
  answer?: SessionClaim[];
  numbered?: boolean;
  data?: unknown;
  cites?: SessionDataCite[];
}

/**
 * An externally driven browser session returned by `Fastbrowse.openSession`.
 *
 * The caller drives each turn (`act`, `done`, `giveUp`) while fastbrowse owns page observation, control numbering,
 * Jev authorization gates, secret resolution/redaction, frame holds, quote-checked completion, and budget tracking.
 */
export class FastbrowseSession {
  readonly sessionId: string;
  readonly initialPage: SessionPage;
  readonly terminalResult: RunResult | null;
  readonly #connection: Connection;
  readonly #signal: AbortSignal | undefined;
  readonly #cancel: () => void;
  readonly #cleanup: () => void;
  #cleanedUp = false;
  #closed: Promise<SessionCloseResult> | undefined;

  constructor(
    opened: SessionOpenResult,
    connection: Connection,
    signal: AbortSignal | undefined,
    cancel: () => void,
    cleanup: () => void,
  ) {
    this.sessionId = opened.session_id;
    this.initialPage = opened.page;
    this.terminalResult = opened.terminal_result;
    this.#connection = connection;
    this.#signal = signal;
    this.#cancel = cancel;
    this.#cleanup = cleanup;
    if (opened.terminal_result !== null) this.#release();
  }

  /** Execute one or more browser actions in order and return the resulting masked page state. */
  async act(actions: SessionAction[]): Promise<SessionActResult> {
    if (actions.length === 0) throw new FastbrowseError('actions must not be empty');
    const [first, ...rest] = actions;
    const params: SessionActParams = { session_id: this.sessionId, actions: [first!, ...rest] };
    const result = await abortable(
      this.#signal,
      () => this.#connection.request(Method.SESSION_ACT, params) as Promise<SessionActResult>,
      this.#cancel,
    );
    if (result.terminal_result !== null) this.#release();
    return result;
  }

  /**
   * Propose completion with cited claims and optional structured data.
   *
   * When `accepted` is `false` and `result` is `null`, the session remains open and `page.notices` states why
   * completion was refused so the caller can continue acting or rewrite its claims.
   */
  async done(input: SessionDoneInput = {}): Promise<SessionDoneResult> {
    const params: SessionDoneParams = {
      session_id: this.sessionId,
      answer: input.answer ?? [],
      numbered: input.numbered ?? false,
      data: input.data ?? null,
      cites: input.cites ?? [],
    };
    const result = await abortable(
      this.#signal,
      () => this.#connection.request(Method.SESSION_DONE, params) as Promise<SessionDoneResult>,
      this.#cancel,
    );
    if (result.result !== null) this.#release();
    return result;
  }

  /** End the session with a non-complete status and reason. */
  async giveUp(status: SessionGiveUpStatus, reason: string): Promise<SessionGiveUpResult> {
    const params: SessionGiveUpParams = { session_id: this.sessionId, status, reason };
    try {
      return await abortable(
        this.#signal,
        () => this.#connection.request(Method.SESSION_GIVE_UP, params) as Promise<SessionGiveUpResult>,
        this.#cancel,
      );
    } finally {
      this.#release();
    }
  }

  /**
   * Idempotently close the session, release its browser and recording, and unregister its callbacks.
   *
   * Returns the terminal `RunResult` if the session already reached one, or a `CancellationReceipt` otherwise.
   */
  close(): Promise<SessionCloseResult> {
    this.#closed ??= (async () => {
      try {
        const params: SessionCloseParams = { session_id: this.sessionId };
        return (await this.#connection.request(Method.SESSION_CLOSE, params)) as SessionCloseResult;
      } finally {
        this.#release();
      }
    })();
    return this.#closed;
  }

  #release(): void {
    if (this.#cleanedUp) return;
    this.#cleanedUp = true;
    this.#cleanup();
  }
}
