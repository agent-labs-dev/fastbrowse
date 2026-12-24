import { type ChildProcess, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import type { Writable } from 'node:stream';

import { abortable } from './abort.ts';
import { InProcess, loadAddon, readPdfsWith } from './addon.ts';
import { Callbacks } from './callbacks.ts';
import { resolveBinary } from './binary.ts';
import { FastbrowseError, ProcessExitedError, RpcError } from './errors.ts';
import { type ExtensionStatus, readExtensionStatus } from './extension.ts';
import { type OutputSchema, type TypedRunResult, withOutput } from './output.ts';
import {
  ErrorCode,
  type InitializeParams,
  type InitializeResult,
  Method,
  PROTOCOL_VERSION,
  type RunCancelParams,
  type RunParams,
  type RunResult,
  type RunSteerParams,
  type SessionOpenParams,
  type SessionOpenResult,
} from './protocol.ts';
import { Connection } from './rpc.ts';
import { type BrowserOptions, browserParams, type RunOptions, runParams, sessionOpenParams } from './run.ts';
import { FastbrowseSession } from './session.ts';

// Three times the 10 s the server gives Chrome to exit before it kills it: a server killed first orphans that Chrome.
const DEFAULT_GRACE_PERIOD_MS = 30_000;

/** How to start the fastbrowse process, and the browser every run uses unless that run says otherwise. */
export interface StartOptions extends BrowserOptions {
  /**
   * The fastbrowse executable to run. Without it, the `FASTBROWSE_BINARY` environment variable names one, and
   * without that it is the one in the `@fastbrowse/<platform>-<arch>` package installed with this package.
   */
  binaryPath?: string;
  /** Environment variables for the fastbrowse process, on top of the ones this process has. */
  env?: Record<string, string>;
  /**
   * Where the fastbrowse process's stderr goes, which is where it logs. `'inherit'`, the default, is this
   * process's own stderr. A stream receives it and is left open when the process ends.
   */
  stderr?: 'inherit' | 'ignore' | Writable;
  /**
   * Run the agent inside this process, on the fastbrowse addon, instead of starting a fastbrowse process. Runs
   * and their results are the same; `env` then adds to the environment the settings are read from, and
   * `binaryPath` selects its PDF helper process; `stderr` has no effect.
   */
  inProcess?: boolean;
  /**
   * The addon to load with `inProcess`. Without it, the `FASTBROWSE_ADDON` environment variable names one, and
   * without that it is the `fastbrowse.node` in the platform package.
   */
  addonPath?: string;
}

export interface CloseOptions {
  /** How long the process gets to exit after `shutdown` before it is killed. Thirty seconds by default. */
  gracePeriodMs?: number;
}

/** Where runs go: a fastbrowse process, or the addon in this one. */
interface Backend {
  run(runId: string, params: RunParams, options: RunOptions): Promise<RunResult>;
  openSession<Schema extends OutputSchema | undefined = undefined>(
    sessionId: string,
    params: SessionOpenParams,
    options: RunOptions & { output?: Schema },
  ): Promise<FastbrowseSession<Schema>>;
  close(gracePeriodMs: number): Promise<void>;
}

function mismatch(version: string, where: string, protocolVersion: number): FastbrowseError {
  return new FastbrowseError(
    `this SDK speaks protocol version ${PROTOCOL_VERSION}, and fastbrowse ${version} at ${where} speaks protocol ` +
      `version ${protocolVersion}: install matching versions of the two`,
  );
}

export class Fastbrowse {
  /** The version of the fastbrowse binary this instance drives. */
  readonly fastbrowseVersion: string;
  readonly #backend: Backend;
  readonly #browser: Partial<RunParams>;
  readonly #binary: () => string;
  readonly #env: NodeJS.ProcessEnv;
  #closed: Promise<void> | undefined;

  private constructor(
    backend: Backend,
    fastbrowseVersion: string,
    browser: Partial<RunParams>,
    binary: () => string,
    env: NodeJS.ProcessEnv,
  ) {
    this.#backend = backend;
    this.#binary = binary;
    this.#env = env;
    this.fastbrowseVersion = fastbrowseVersion;
    this.#browser = browser;
  }

  /**
   * Start a fastbrowse process and check that it speaks this SDK's protocol version. With `inProcess`, load the
   * addon instead and run in this process.
   */
  static async start(options: StartOptions = {}): Promise<Fastbrowse> {
    const env = { ...process.env, ...options.env };
    if (options.inProcess) {
      const addon = loadAddon(options.addonPath, env);
      if (addon.protocolVersion() !== PROTOCOL_VERSION) {
        throw mismatch(addon.version(), 'the addon', addon.protocolVersion());
      }
      readPdfsWith(addon, env, options.binaryPath);
      return new Fastbrowse(
        new InProcess(addon, options.env ?? {}),
        addon.version(),
        browserParams(options),
        () => resolveBinary(options.binaryPath, env),
        // An in-process run reads the host records from this process's environment, not `options.env`.
        process.env,
      );
    }
    const binary = resolveBinary(options.binaryPath, env);
    const server = new Server(binary, env, options.stderr ?? 'inherit');
    try {
      const hello: InitializeParams = { protocol_version: PROTOCOL_VERSION };
      const reply = (await server.connection.request(Method.INITIALIZE, hello)) as InitializeResult;
      if (reply.protocol_version !== PROTOCOL_VERSION) {
        throw mismatch(reply.fastbrowse_version, binary, reply.protocol_version);
      }
      return new Fastbrowse(
        new Subprocess(server),
        reply.fastbrowse_version,
        browserParams(options),
        () => binary,
        env,
      );
    } catch (error) {
      await server.kill();
      throw error;
    }
  }

  /**
   * Run a task and resolve with its result, whatever status it ended in: a run that needs a login or gave up
   * is read from `status`, and is not an exception.
   *
   * Rejects with `RpcError` when the server refuses the request, which it does before a browser opens: for a
   * bad option, for a missing key, and with the busy code while another run on this instance is active. A run
   * that fails after that resolves with status `error`. Rejects with `ProcessExitedError` when the fastbrowse
   * process is gone. Rejects with `AbortError` when `signal` stopped the run.
   *
   * With `output`, the result's `output` is the data as that schema validated it. A schema that cannot be sent
   * rejects before anything is, a keyword the server cannot enforce rejects with its `unsupported_schema` code,
   * and data the schema refuses rejects with `OutputValidationError`, which carries the result.
   */
  async run<Schema extends OutputSchema>(
    task: string,
    options: RunOptions & { output?: Schema } = {},
  ): Promise<TypedRunResult<Schema>> {
    // The server names the run in every event it sends, which is how a run refused as busy hears nothing of
    // the one that is active.
    const runId = randomUUID();
    const params = runParams(runId, task, this.#browser, options);
    const result = await this.#backend.run(runId, params, options);
    return withOutput(result, options.output);
  }

  /**
   * Open an externally driven turn-by-turn session.
   *
   * The caller drives each turn via `session.act`, `session.done`, and `session.giveUp`, while fastbrowse owns
   * browser lifecycle, page observation, control numbering, Jev authorization gates, secret resolution/redaction,
   * frame holds, and quote-checked completion. No action LLM key is required.
   */
  async openSession<Schema extends OutputSchema | undefined = undefined>(
    task: string,
    options: RunOptions & { output?: Schema } = {},
  ): Promise<FastbrowseSession<Schema>> {
    const sessionId = randomUUID();
    const params = sessionOpenParams(sessionId, task, this.#browser, options);
    return this.#backend.openSession(sessionId, params, options);
  }

  /**
   * Read the browser extension's state without starting a run: whether this fastbrowse is registered as its native
   * host, which browsers are connected (by the label `extensionBrowser` takes), and which hosts are present but
   * unreachable from this process. It spends nothing and may be polled. It reads the same host records a run does.
   */
  async extensionStatus(): Promise<ExtensionStatus> {
    return readExtensionStatus(this.#binary(), this.#env);
  }

  /**
   * Ask the fastbrowse process to shut down and wait until it has exited. A process still running when the
   * grace period ends is killed. In-process, stop the run under way and wait until its browser has closed.
   * Every call after the first returns the first one's promise.
   */
  close(options: CloseOptions = {}): Promise<void> {
    this.#closed ??= this.#backend.close(options.gracePeriodMs ?? DEFAULT_GRACE_PERIOD_MS);
    return this.#closed;
  }
}

/** Runs sent to a fastbrowse process over its stdin and stdout. */
class Subprocess implements Backend {
  readonly #server: Server;
  readonly #callbacks: Callbacks;

  constructor(server: Server) {
    this.#server = server;
    this.#callbacks = new Callbacks(server.connection);
  }

  run(runId: string, params: RunParams, options: RunOptions): Promise<RunResult> {
    const { connection } = this.#server;
    // The reply says only that the request was read, and a process that has gone rejects the run itself.
    const cancel = () =>
      void connection.request(Method.RUN_CANCEL, { run_id: runId } satisfies RunCancelParams).catch(() => {});
    let detach: (() => void) | undefined;
    const send = () => {
      const reply = connection.request(Method.RUN, params) as Promise<RunResult>;
      // Attached once the request is written, so a steer sent at once follows it on the wire; the server refuses text
      // for a run that is not the active one, which is how a steer after the end is told.
      detach = options.steering?.attach(async (steerId, text) => {
        await connection.request(Method.RUN_STEER, { run_id: runId, steer_id: steerId, text } satisfies RunSteerParams);
      });
      return reply;
    };
    return this.#callbacks
      .during(runId, options, cancel, () => abortable(options.signal, send, cancel))
      .finally(() => detach?.());
  }

  async openSession<Schema extends OutputSchema | undefined = undefined>(
    sessionId: string,
    params: SessionOpenParams,
    options: RunOptions & { output?: Schema },
  ): Promise<FastbrowseSession<Schema>> {
    const { connection } = this.#server;
    const cancel = () =>
      void connection.request(Method.RUN_CANCEL, { run_id: sessionId } satisfies RunCancelParams).catch(() => {});
    const registered = this.#callbacks.register(sessionId, options, cancel);
    let detach: (() => void) | undefined;
    const cleanup = () => {
      detach?.();
      registered.unregister();
    };
    const send = () => {
      const reply = connection.request(Method.SESSION_OPEN, params) as Promise<SessionOpenResult>;
      detach = options.steering?.attach(async (steerId, text) => {
        await connection.request(Method.RUN_STEER, {
          run_id: sessionId,
          steer_id: steerId,
          text,
        } satisfies RunSteerParams);
      });
      return reply;
    };
    try {
      const opened = await abortable(options.signal, send, cancel);
      const failedResult = opened.terminal_result !== null ? registered.errorResult(opened.terminal_result) : undefined;
      const rawTerminal = failedResult ?? opened.terminal_result;
      const terminal =
        rawTerminal !== null && options.output !== undefined
          ? await withOutput(rawTerminal, options.output)
          : rawTerminal;
      return new FastbrowseSession(
        opened,
        terminal as Schema extends OutputSchema ? TypedRunResult<Schema> | null : RunResult | null,
        connection,
        options.signal,
        options.output as Schema,
        cancel,
        cleanup,
        registered.errorResult,
      );
    } catch (error) {
      const failure = registered.failure();
      cleanup();
      if (failure !== undefined && error instanceof RpcError && error.code === ErrorCode.CANCELLED) {
        throw new FastbrowseError(failure.message);
      }
      throw error;
    }
  }

  async close(gracePeriodMs: number): Promise<void> {
    // The reply says nothing the exit does not, and a process that died earlier answers with a rejection.
    this.#server.connection.request(Method.SHUTDOWN).catch(() => {});
    const overdue = setTimeout(() => void this.#server.kill(), gracePeriodMs);
    await this.#server.exited;
    clearTimeout(overdue);
  }
}

/** The fastbrowse process and the connection over its stdin and stdout. */
class Server {
  readonly connection: Connection;
  /** Resolves once the process is gone and its output has been read to the end. Never rejects. */
  readonly exited: Promise<void>;
  readonly #process: ChildProcess;

  constructor(binary: string, env: NodeJS.ProcessEnv, stderr: 'inherit' | 'ignore' | Writable) {
    const child = spawn(binary, ['serve', '--stdio'], {
      env,
      // `spawn` takes a stream only when a file descriptor backs it, so any other stream is fed from a pipe.
      stdio: ['pipe', 'pipe', typeof stderr === 'string' ? stderr : 'pipe'],
      windowsHide: true,
    });
    if (typeof stderr !== 'string') child.stderr!.pipe(stderr, { end: false });
    this.#process = child;
    this.connection = new Connection(child.stdout!, child.stdin!);
    this.exited = new Promise(resolve => {
      // A binary that cannot be started gets `error` and no `close`.
      child.once('error', error => {
        this.connection.end(new FastbrowseError(`could not start ${binary}: ${error.message}`, { cause: error }));
        resolve();
      });
      child.once('close', (code, signal) => {
        this.connection.end(new ProcessExitedError(code, signal));
        resolve();
      });
    });
  }

  async kill(): Promise<void> {
    this.#process.kill('SIGKILL');
    await this.exited;
  }
}
