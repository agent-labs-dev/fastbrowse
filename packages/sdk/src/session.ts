// Turn-by-turn browser session handle backed by `fastbrowse serve --stdio`.

import { abortable } from './abort.ts';
import { AbortError, FastbrowseError, ProcessExitedError, RpcError } from './errors.ts';
import { type OutputSchema, type TypedRunResult, withOutput } from './output.ts';
import {
  type CancellationReceipt,
  ErrorCode,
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

export type TypedSessionActResult<Schema extends OutputSchema | undefined> = Omit<
  SessionActResult,
  'terminal_result'
> & {
  terminal_result: Schema extends OutputSchema ? TypedRunResult<Schema> | null : RunResult | null;
};

export type TypedSessionDoneResult<Schema extends OutputSchema | undefined> = Omit<SessionDoneResult, 'result'> & {
  result: Schema extends OutputSchema ? TypedRunResult<Schema> | null : RunResult | null;
};

export type TypedSessionGiveUpResult<Schema extends OutputSchema | undefined> = Omit<SessionGiveUpResult, 'result'> & {
  result: Schema extends OutputSchema ? TypedRunResult<Schema> : RunResult;
};

export type TypedSessionCloseResult<Schema extends OutputSchema | undefined> = Omit<SessionCloseResult, 'result'> & {
  result: Schema extends OutputSchema ? TypedRunResult<Schema> | null : RunResult | null;
};

/**
 * An externally driven browser session returned by `Fastbrowse.openSession`.
 *
 * The caller drives each turn (`act`, `done`, `giveUp`) while fastbrowse owns page observation, control numbering,
 * Jev authorization gates, secret resolution/redaction, frame holds, quote-checked completion, and budget tracking.
 */
export class FastbrowseSession<Schema extends OutputSchema | undefined = undefined> {
  readonly sessionId: string;
  readonly initialPage: SessionPage;
  readonly terminalResult: Schema extends OutputSchema ? TypedRunResult<Schema> | null : RunResult | null;
  readonly #connection: Connection;
  readonly #signal: AbortSignal | undefined;
  readonly #output: Schema;
  readonly #cancel: () => void;
  readonly #cleanup: () => void;
  readonly #callbackErrorResult: (spent?: CancellationReceipt) => RunResult | undefined;
  readonly #onAbort: () => void;
  #cleanedUp = false;
  #closed: Promise<TypedSessionCloseResult<Schema>> | undefined;

  constructor(
    opened: SessionOpenResult,
    terminalResult: Schema extends OutputSchema ? TypedRunResult<Schema> | null : RunResult | null,
    connection: Connection,
    signal: AbortSignal | undefined,
    output: Schema,
    cancel: () => void,
    cleanup: () => void,
    callbackErrorResult: (spent?: CancellationReceipt) => RunResult | undefined = () => undefined,
  ) {
    this.sessionId = opened.session_id;
    this.initialPage = opened.page;
    this.terminalResult = terminalResult;
    this.#connection = connection;
    this.#signal = signal;
    this.#output = output;
    this.#cancel = cancel;
    this.#cleanup = cleanup;
    this.#callbackErrorResult = callbackErrorResult;
    // Lifetime abort handler: cancelling between turns while idle still cancels and closes the server session.
    this.#onAbort = () => {
      this.#cancel();
      this.#release();
    };
    if (opened.terminal_result !== null) {
      this.#release();
    } else if (signal) {
      if (signal.aborted) this.#onAbort();
      else signal.addEventListener('abort', this.#onAbort, { once: true });
    }
  }

  /** Execute one or more browser actions in order and return the resulting masked page state. */
  async act(actions: SessionAction[]): Promise<TypedSessionActResult<Schema>> {
    if (actions.length === 0) throw new FastbrowseError('actions must not be empty');
    const [first, ...rest] = actions;
    const params: SessionActParams = { session_id: this.sessionId, actions: [first!, ...rest] };
    try {
      const result = await abortable(
        this.#signal,
        () => this.#connection.request(Method.SESSION_ACT, params) as Promise<SessionActResult>,
        this.#cancel,
      );
      if (result.terminal_result !== null) {
        const raw = this.#callbackErrorResult(result.terminal_result) ?? result.terminal_result;
        this.#release();
        const typed = await this.#validate(raw);
        return { ...result, terminal_result: typed };
      }
      return result as TypedSessionActResult<Schema>;
    } catch (error) {
      if (error instanceof RpcError && error.code === ErrorCode.CANCELLED) {
        const failed = this.#callbackErrorResult(error.receipt);
        if (failed !== undefined) {
          this.#release();
          const typed = await this.#validate(failed);
          return {
            session_id: this.sessionId,
            stop_reason: 'terminal',
            stopped_at: null,
            ran: [],
            page: emptyPage(),
            terminal_result: typed,
          };
        }
      }
      this.#releaseIfTerminalError(error);
      throw error;
    }
  }

  /**
   * Propose completion with cited claims and optional structured data.
   *
   * When `accepted` is `false` and `result` is `null`, the session remains open and `page.notices` states why
   * completion was refused so the caller can continue acting or rewrite its claims.
   */
  async done(input: SessionDoneInput = {}): Promise<TypedSessionDoneResult<Schema>> {
    const params: SessionDoneParams = {
      session_id: this.sessionId,
      answer: input.answer ?? [],
      numbered: input.numbered ?? false,
      data: input.data ?? null,
      cites: input.cites ?? [],
    };
    try {
      const result = await abortable(
        this.#signal,
        () => this.#connection.request(Method.SESSION_DONE, params) as Promise<SessionDoneResult>,
        this.#cancel,
      );
      if (result.result !== null) {
        const raw = this.#callbackErrorResult(result.result) ?? result.result;
        this.#release();
        const typed = await this.#validate(raw);
        return { ...result, result: typed };
      }
      return result as TypedSessionDoneResult<Schema>;
    } catch (error) {
      if (error instanceof RpcError && error.code === ErrorCode.CANCELLED) {
        const failed = this.#callbackErrorResult(error.receipt);
        if (failed !== undefined) {
          this.#release();
          const typed = await this.#validate(failed);
          return { session_id: this.sessionId, accepted: false, page: null, result: typed };
        }
      }
      this.#releaseIfTerminalError(error);
      throw error;
    }
  }

  /** End the session with a non-complete status and reason. */
  async giveUp(status: SessionGiveUpStatus, reason: string): Promise<TypedSessionGiveUpResult<Schema>> {
    const params: SessionGiveUpParams = { session_id: this.sessionId, status, reason };
    try {
      const result = await abortable(
        this.#signal,
        () => this.#connection.request(Method.SESSION_GIVE_UP, params) as Promise<SessionGiveUpResult>,
        this.#cancel,
      );
      const raw = this.#callbackErrorResult(result.result) ?? result.result;
      this.#release();
      const typed = await this.#validate(raw);
      return { ...result, result: typed };
    } catch (error) {
      if (error instanceof RpcError && error.code === ErrorCode.CANCELLED) {
        const failed = this.#callbackErrorResult(error.receipt);
        if (failed !== undefined) {
          this.#release();
          const typed = await this.#validate(failed);
          return { session_id: this.sessionId, result: typed };
        }
      }
      this.#releaseIfTerminalError(error);
      throw error;
    }
  }

  /**
   * Idempotently close the session, release its browser and recording, and unregister its callbacks.
   *
   * Returns the terminal `RunResult` if the session already reached one, or a `CancellationReceipt` otherwise.
   */
  close(): Promise<TypedSessionCloseResult<Schema>> {
    this.#closed ??= (async () => {
      try {
        const params: SessionCloseParams = { session_id: this.sessionId };
        const result = (await this.#connection.request(Method.SESSION_CLOSE, params)) as SessionCloseResult;
        const failed = this.#callbackErrorResult(result.result ?? result.receipt ?? undefined);
        if (failed !== undefined) {
          const typed = await this.#validate(failed);
          return { session_id: result.session_id, result: typed, receipt: null };
        }
        if (result.result !== null) {
          const typed = await this.#validate(result.result);
          return { ...result, result: typed };
        }
        return result as TypedSessionCloseResult<Schema>;
      } finally {
        this.#release();
      }
    })();
    return this.#closed;
  }

  async #validate(result: RunResult): Promise<Schema extends OutputSchema ? TypedRunResult<Schema> : RunResult> {
    if (this.#output === undefined) {
      return result as Schema extends OutputSchema ? TypedRunResult<Schema> : RunResult;
    }
    return (await withOutput(result, this.#output)) as Schema extends OutputSchema ? TypedRunResult<Schema> : RunResult;
  }

  #releaseIfTerminalError(error: unknown): void {
    if (error instanceof ProcessExitedError || error instanceof AbortError) {
      this.#release();
    } else if (error instanceof RpcError && error.code === ErrorCode.CANCELLED) {
      this.#release();
    }
  }

  #release(): void {
    if (this.#cleanedUp) return;
    this.#cleanedUp = true;
    this.#signal?.removeEventListener('abort', this.#onAbort);
    this.#cleanup();
  }
}

function emptyPage(): SessionPage {
  return {
    url: '',
    title: '',
    rendered: '',
    notices: [],
    screenshot: null,
    step: 0,
  };
}
