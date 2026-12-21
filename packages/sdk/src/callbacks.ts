// What the server sends while a run is under way, handed to the callbacks of the run it names.

import { FastbrowseError, messageOf, RpcError } from './errors.ts';
import {
  type BrowserEvent,
  type BrowserWarningEvent,
  type ImagesHeldEvent,
  type RunAuthorizeParams,
  type CancellationReceipt,
  ErrorCode,
  type RunEvent,
  type RunFrame,
  type RunResult,
  type RunUntilParams,
  type SecretsResolveParams,
  ServerMethod,
  type StepEvent,
} from './protocol.ts';
import type { Connection } from './rpc.ts';
import type { AuthorizeRequest, RunOptions } from './run.ts';

/** Handle returned by `Callbacks.register` for a long-lived session. */
export interface RegisteredCallbacks {
  unregister: () => void;
  /** Non-null when `onEvent` or `onFrame` threw and cancelled the session. */
  failure: () => { message: string; kind: string } | undefined;
  /** Build the server-shaped error `RunResult` for a callback failure, preserving steps/cost/recordings when present. */
  errorResult: (spent?: CancellationReceipt) => RunResult | undefined;
}
/** A run that is waiting on its reply. */
interface Served {
  options: RunOptions;
  cancel: () => void;
  /** What ended the run from this side: the first `onEvent` or `onFrame` that threw. */
  failure?: string;
  /** The callback that threw, as the result's `failure_kind` names it, never with what it threw. */
  failureKind?: string;
}

export class Callbacks {
  readonly #runs = new Map<string, Served>();

  /** Without a connection, the in-process core calls the four methods below itself. */
  constructor(connection?: Connection) {
    if (!connection) return;
    connection.onNotification(ServerMethod.RUN_EVENT, params => {
      const { run_id: runId, event } = params as unknown as RunEvent;
      this.event(runId, event);
    });
    connection.onNotification(ServerMethod.RUN_FRAME, params => {
      const { run_id: runId, frame } = params as unknown as RunFrame;
      this.frame(runId, Uint8Array.from(Buffer.from(frame, 'base64')));
    });
    connection.onRequest(ServerMethod.RUN_UNTIL, params => {
      const { run_id: runId, url } = params as unknown as RunUntilParams;
      return this.until(runId, url);
    });
    connection.onRequest(ServerMethod.RUN_AUTHORIZE, params => {
      const { run_id: runId, ...request } = params as unknown as RunAuthorizeParams;
      return this.approve(runId, request);
    });
    connection.onRequest(ServerMethod.SECRETS_RESOLVE, params => {
      const { run_id: runId, name, origin } = params as unknown as SecretsResolveParams;
      return this.resolve(runId, name, origin);
    });
  }

  event(runId: string, event: StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent): void {
    this.#tell(runId, ServerMethod.RUN_EVENT, options => options.onEvent?.(event));
  }

  frame(runId: string, jpeg: Uint8Array): void {
    this.#tell(runId, ServerMethod.RUN_FRAME, options => options.onFrame?.(jpeg));
  }

  async until(runId: string, url: string): Promise<boolean> {
    // The server ends the run as an error on any reply but a boolean, and a check in plain JavaScript can
    // return anything.
    return (await this.#asked(runId, 'until')(url)) === true;
  }

  async approve(runId: string, request: AuthorizeRequest): Promise<boolean> {
    // True and false are the person's yes and no. Anything else is no answer, and so is a throw: the callback's error
    // reaches the run as an error reply, which it treats as a question left unanswered, not as a no.
    const answer = await this.#asked(runId, 'approve')(request);
    if (typeof answer !== 'boolean') throw new FastbrowseError('approve must return true or false');
    return answer;
  }

  async resolve(runId: string, name: string, origin: string): Promise<string | null> {
    const secrets = this.#asked(runId, 'secrets');
    try {
      return (await secrets.resolve(name, origin)) ?? null;
    } catch {
      // What a resolver throws may quote the value, so it stays in this process.
      throw new FastbrowseError(`the resolver threw for the secret '${name}'`);
    }
  }

  /**
   * Register callbacks for a long-lived session before `session/open`, returning a handle that unregisters them once
   * the session ends or closes and exposes any notification callback failure (`onEvent`/`onFrame`).
   */
  register(sessionId: string, options: RunOptions, cancel: () => void): RegisteredCallbacks {
    const served: Served = { options, cancel };
    this.#runs.set(sessionId, served);
    return {
      unregister: () => {
        if (this.#runs.get(sessionId) === served) this.#runs.delete(sessionId);
      },
      failure: () =>
        served.failure !== undefined
          ? { message: served.failure, kind: served.failureKind ?? `Callback/error/${ErrorCode.INTERNAL_ERROR}` }
          : undefined,
      errorResult: (spent?: CancellationReceipt) => (served.failure !== undefined ? endedBy(served, spent) : undefined),
    };
  }

  /**
   * Hand the server's calls for run `runId` to `options` until `run` settles, and settle as it does.
   *
   * A request the server makes is answered with an error when its callback throws, and the server ends the
   * run for that. `onEvent` and `onFrame` are notifications with no reply to fail, so one that throws has the
   * run cancelled from here and resolved as the server would have: status `error`, and the text naming the
   * method and the message.
   */
  async during(
    runId: string,
    options: RunOptions,
    cancel: () => void,
    run: () => Promise<RunResult>,
  ): Promise<RunResult> {
    const served: Served = { options, cancel };
    this.#runs.set(runId, served);
    try {
      const result = await run();
      // A run can finish before the cancellation reaches it, and its callback failed all the same.
      return served.failure === undefined ? result : endedBy(served, result);
    } catch (error) {
      if (served.failure !== undefined && error instanceof RpcError && error.code === ErrorCode.CANCELLED) {
        return endedBy(served, error.receipt);
      }
      throw error;
    } finally {
      this.#runs.delete(runId);
    }
  }

  #tell(runId: string, method: ServerMethod, call: (options: RunOptions) => unknown): void {
    const served = this.#runs.get(runId);
    if (!served || served.failure !== undefined) return;
    const fail = (error: unknown) => {
      // An async callback can reject after its run was answered, and then there is no run left to end.
      if (served.failure !== undefined || this.#runs.get(runId) !== served) return;
      // Named as the core names a request callback that threw, so a kind reads the same whichever callback failed.
      served.failureKind = `Callback/${method}/error/${ErrorCode.INTERNAL_ERROR}`;
      served.failure = `${method}: ${messageOf(error)}`;
      served.cancel();
    };
    // A callback that throws is known to have failed before the next line is read, so it is not called again.
    try {
      Promise.resolve(call(served.options)).catch(fail);
    } catch (error) {
      fail(error);
    }
  }

  #asked<Name extends 'until' | 'secrets' | 'approve'>(runId: string, name: Name): NonNullable<RunOptions[Name]> {
    const callback = this.#runs.get(runId)?.options[name];
    if (!callback) throw new FastbrowseError(`run '${runId}' has no ${name} callback waiting`);
    return callback;
  }
}

/**
 * The result of a run that a throwing callback ended, in the shape the server gives one, with the steps, cost
 * and videos of what it did: its receipt, or its own result when it finished before the cancellation reached it.
 */
function endedBy({ failure, failureKind }: Served, spent?: CancellationReceipt): RunResult {
  return {
    status: 'error',
    budget: null,
    answer: null,
    data: null,
    evidence: [],
    steps: spent?.steps ?? [],
    cost: spent?.cost ?? { lines: [] },
    artifacts: [],
    citations: [],
    error: failure ?? null,
    failure_kind: failureKind ?? null,
    retryable: false,
    final_url: null,
    recordings: spent?.recordings ?? [],
    wall: null,
    browser: spent?.browser ?? null,
  };
}
