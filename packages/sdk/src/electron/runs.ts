// One run at a time, as a serve client. The run is the SDK's `run` with the host's relay as its extension browser;
// what the person sees and does about it (approve, decline, steer, stop) passes through here as the SDK's own
// callbacks. The controller only carries the person's answer to `run/authorize`: whether a step is held, and whether
// the task asked for it, is the core's to decide.

import { randomUUID } from 'node:crypto';
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';

import { AbortError, ProcessExitedError, RpcError } from '../errors.ts';
import type { RunResult } from '../protocol.ts';
import type { AuthorizeRequest, RunOptions } from '../run.ts';
import { Steering } from '../steering.ts';
import { entryOf, type RunHistory, type Spent } from './history.ts';
import { partitionFor } from './relay.ts';
import type { SecretStore } from './secrets.ts';
import type { Ending, PanelMessage, StartRequest } from './types.ts';

/** The part of the SDK's `Fastbrowse` the controller uses. */
export interface ServeClient {
  run(task: string, options: RunOptions): Promise<RunResult>;
}

export interface RunControllerOptions {
  /** The serve client, started on first use so a host that never runs a task starts no sidecar. */
  client: () => Promise<ServeClient>;
  /** Called when the serve process is gone, so the next run starts another rather than reuse a dead client. */
  dropClient: (reason: string) => void;
  secrets: SecretStore;
  history: RunHistory;
  /** The folder a run's recordings are written to. */
  recordingsDir: string;
  /** The label the host record carries, which the run names as its extension browser. */
  browserLabel: string;
  /** Make tabs open in the named profile's partition from now on. */
  useProfile: (partition: string) => void;
  emit: (message: PanelMessage) => void;
  newId?: () => string;
  now?: () => number;
}

function endingOf(result: RunResult): Ending {
  const parts = [result.answer, result.error].filter((part): part is string => part !== null && part !== '');
  return {
    status: result.status,
    message: parts.length === 0 ? null : parts.join('\n\n'),
    retryable: result.retryable,
  };
}

export class RunController {
  readonly #options: RunControllerOptions;
  readonly #waiting = new Map<string, (allow: boolean) => void>();
  #active: { abort: AbortController; steering: Steering } | undefined;
  #nextId = 0;

  constructor(options: RunControllerOptions) {
    this.#options = options;
  }

  /** Run a task to its end. It resolves when the run has ended, whatever its status: the panel is told, not this. */
  async start(request: StartRequest): Promise<void> {
    if (this.#active) throw new Error('a run is already under way');
    const abort = new AbortController();
    const steering = new Steering();
    this.#active = { abort, steering };
    const { emit, secrets, history } = this.#options;
    const now = this.#options.now ?? Date.now;
    const startedAt = now();
    // Every ending is remembered as what it is, with what the core reported it spent. The person is told the ending
    // first: a history that cannot be written is told separately and never changes how the run ended.
    const finish = (ending: Ending, spent: Spent | null) => {
      emit({ type: 'ended', ending });
      try {
        history.add(entryOf(request.task, request.profile, startedAt, now(), ending, spent));
      } catch (error) {
        const why = error instanceof Error ? error.message : String(error);
        emit({ type: 'notice', message: `This run could not be saved to the history: ${why}` });
      }
    };
    try {
      this.#options.useProfile(partitionFor(request.profile));
      emit({ type: 'started', task: request.task, profile: request.profile });
      const client = await this.#options.client();
      const refs = secrets.refs();
      const options: RunOptions = {
        extensionBrowser: this.#options.browserLabel,
        steering,
        signal: abort.signal,
        approve: askedOf => this.#ask(askedOf),
        onEvent: event => {
          emit({ type: 'event', event });
        },
      };
      if (request.start !== undefined) options.start = request.start;
      if (request.authorizeIrreversible) options.authorization = { irreversibleActions: true };
      if (request.record) {
        // A start time is not unique to a run: two app instances can begin in the same millisecond, and the core
        // replaces a recording that is already at its destination.
        mkdirSync(this.#options.recordingsDir, { recursive: true });
        options.record = join(this.#options.recordingsDir, `${randomUUID()}.mp4`);
      }
      if (refs.length > 0)
        options.secrets = {
          refs,
          resolve: name => secrets.resolve(name, refs.find(ref => ref.name === name)?.origins ?? []),
        };
      const result = await client.run(request.task, options);
      finish(endingOf(result), result);
    } catch (error) {
      // A stop is an ending the person asked for. Anything else the SDK rejects with, such as a server that refused the
      // run before it began, is an error and says why.
      if (error instanceof AbortError) {
        finish({ status: 'cancelled', message: null, retryable: false }, error.receipt ?? null);
      } else {
        const message = error instanceof Error ? error.message : String(error);
        if (error instanceof ProcessExitedError) this.#options.dropClient(message);
        finish(
          { status: 'error', message, retryable: false },
          error instanceof RpcError ? (error.receipt ?? null) : null,
        );
      }
    } finally {
      this.#active = undefined;
      // A question the run never got an answer to is closed, so the panel does not offer a step the run has left.
      for (const settle of [...this.#waiting.values()]) settle(false);
    }
  }

  stop(): void {
    this.#active?.abort.abort();
  }

  /** The person's answer to a held step. An id that is not waiting, such as one answered twice, changes nothing. */
  approve(id: string, allow: boolean): void {
    this.#waiting.get(id)?.(allow);
  }

  async steer(text: string): Promise<string> {
    if (!this.#active) throw new Error('no run is under way to steer');
    const steerId = await this.#active.steering.send(text);
    this.#options.emit({ type: 'steer', steerId, text });
    return steerId;
  }

  #ask(request: AuthorizeRequest): Promise<boolean> {
    const id = this.#options.newId?.() ?? `ask-${++this.#nextId}`;
    return new Promise(resolve => {
      this.#waiting.set(id, allow => {
        this.#waiting.delete(id);
        this.#options.emit({ type: 'authorize-settled', id });
        resolve(allow);
      });
      this.#options.emit({ type: 'authorize', id, request });
    });
  }
}
