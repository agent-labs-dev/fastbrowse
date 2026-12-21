// Runs the person has made, kept on disk so the host remembers them. Each record holds what the run ended as, its
// recordings and its ledger (calls, tokens, dollars) from the core's own cost lines. A recording is a file the core
// wrote, so only its path is kept and the panel opens it by the run and its place in the list, never by a path.

import { randomUUID } from 'node:crypto';
import {
  copyFileSync,
  linkSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { basename, dirname, join } from 'node:path';

import type { CostBreakdown, RunResult, Status } from '../protocol.ts';
import type { Ending, Ledger, RunRecord } from './types.ts';

/** What a run cost, added up from the core's cost lines. A line without a price adds to `unpriced`, not to dollars. */
export function ledgerOf(cost: CostBreakdown): Ledger {
  const ledger: Ledger = { jevCalls: 0, llmCalls: 0, inputTokens: 0, outputTokens: 0, dollars: 0, unpriced: 0 };
  for (const line of cost.lines) {
    const calls = line.physical_requests ?? 1;
    if (line.component === 'jev') ledger.jevCalls += calls;
    if (line.component === 'llm') ledger.llmCalls += calls;
    ledger.inputTokens += line.input_tokens;
    ledger.outputTokens += line.output_tokens;
    if (line.dollars === null) ledger.unpriced += 1;
    else ledger.dollars += line.dollars;
  }
  return ledger;
}

/** What the core reported a run did and spent: its result's, or the receipt a stopped run carries. */
export type Spent = Pick<RunResult, 'steps' | 'cost' | 'recordings'>;

/** What a run that ended leaves in the history, before the store gives it an id. `spent` is null when the core reported none. */
export type RunEntry = Omit<RunRecord, 'id'>;

export function entryOf(
  task: string,
  profile: string,
  startedAt: number,
  endedAt: number,
  ending: Ending,
  spent: Spent | null,
): RunEntry {
  return {
    task,
    profile,
    startedAt,
    endedAt,
    ending,
    steps: spent === null ? null : spent.steps.length,
    recordings: spent?.recordings ?? [],
    ledger: spent === null ? null : ledgerOf(spent.cost),
  };
}

const STATUSES: Record<Status, true> = {
  complete: true,
  needs_login: true,
  blocked: true,
  needs_input: true,
  budget_exceeded: true,
  cancelled: true,
  error: true,
};

const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);
const isNumber = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value);
const isText = (value: unknown): value is string => typeof value === 'string';

function isLedger(value: unknown): value is Ledger {
  return (
    isObject(value) &&
    [value.jevCalls, value.llmCalls, value.inputTokens, value.outputTokens, value.dollars, value.unpriced].every(
      isNumber,
    )
  );
}

/** Whether a value read from disk is a record the panel can draw. This is the one place the file's shape is checked. */
function isRecord(value: unknown): value is RunRecord {
  if (!isObject(value)) return false;
  const { ending } = value;
  return (
    isText(value.id) &&
    isText(value.task) &&
    isText(value.profile) &&
    isNumber(value.startedAt) &&
    isNumber(value.endedAt) &&
    isObject(ending) &&
    isText(ending.status) &&
    Object.hasOwn(STATUSES, ending.status) &&
    (ending.message === null || isText(ending.message)) &&
    typeof ending.retryable === 'boolean' &&
    (value.steps === null || isNumber(value.steps)) &&
    Array.isArray(value.recordings) &&
    value.recordings.every(isText) &&
    (value.ledger === null || isLedger(value.ledger))
  );
}

export class RunHistory {
  readonly #legacy: string;
  readonly #dir: string;
  readonly #newId: () => string;
  /** What was wrong with the history on disk when it was opened, for the host to log. Empty when nothing was. */
  readonly problems: string[] = [];

  /**
   * `file` names the `runs.json` an earlier version kept every run in. Each run now has a file of its own in the
   * directory beside it, because two app instances that each replaced one shared file lost one another's runs: with a
   * file per run, nothing is read, changed and written back, so there is no window for a writer to lose.
   */
  constructor(file: string, newId: () => string = randomUUID) {
    this.#legacy = file;
    this.#dir = join(dirname(file), basename(file, '.json'));
    this.#newId = newId;
    this.#migrate();
    this.#read(this.problems);
  }

  /** Move the runs of an earlier `runs.json` into files of their own, then remove it. Safe to run in two instances at once. */
  #migrate(): void {
    const file = this.#legacy;
    let raw: string;
    try {
      raw = readFileSync(file, 'utf8');
    } catch (error) {
      // No file is nothing to move. One that cannot be read starts empty too, so the app still opens.
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT')
        this.problems.push(`${file} could not be read: ${String(error)}`);
      return;
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch (error) {
      this.#setAside(`is not valid JSON (${String(error)})`, renameSync);
      return;
    }
    if (!Array.isArray(parsed)) {
      this.#setAside('does not hold a list of runs', renameSync);
      return;
    }
    const records = parsed.filter(isRecord);
    const dropped = parsed.length - records.length;
    if (dropped > 0) this.#setAside(`held ${dropped} entries that are not runs, which are dropped`, copyFileSync);
    try {
      for (const record of records) this.#write(record, 'wx');
      unlinkSync(file);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT')
        this.problems.push(`${file} could not be moved into the history: ${String(error)}`);
    }
  }

  /** Keep the file as it was beside the original, named for what was wrong with it, and say so in `problems`. */
  #setAside(why: string, keep: (from: string, to: string) => void): void {
    const aside = `${this.#legacy}.corrupt-${Date.now()}`;
    try {
      keep(this.#legacy, aside);
      this.problems.push(`${this.#legacy} ${why}; the file is kept as ${aside}`);
    } catch (error) {
      this.problems.push(`${this.#legacy} ${why}, and could not be kept aside: ${String(error)}`);
    }
  }

  /** Stage a run's file beside its place and move it there whole, so a reader never sees half of one. `wx` keeps a file that is already there. */
  #write(record: RunRecord, flag: 'w' | 'wx'): void {
    mkdirSync(this.#dir, { recursive: true, mode: 0o700 });
    const target = join(this.#dir, `${encodeURIComponent(record.id)}.json`);
    const staged = `${target}.${process.pid}.${randomUUID()}.tmp`;
    try {
      writeFileSync(staged, JSON.stringify(record), { mode: 0o600 });
      if (flag === 'wx') linkSync(staged, target);
      else renameSync(staged, target);
    } catch (error) {
      if (flag === 'wx' && (error as NodeJS.ErrnoException).code === 'EEXIST') return;
      throw error;
    } finally {
      rmSync(staged, { force: true });
    }
  }

  /** Every run file now in the directory, oldest first, saying in `problems` which cannot be read as a run. */
  #read(problems: string[]): RunRecord[] {
    let names: string[];
    try {
      names = readdirSync(this.#dir);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') return [];
      problems.push(`${this.#dir} could not be read: ${String(error)}`);
      return [];
    }
    const records: RunRecord[] = [];
    for (const name of names.filter(entry => entry.endsWith('.json'))) {
      try {
        const parsed: unknown = JSON.parse(readFileSync(join(this.#dir, name), 'utf8'));
        if (isRecord(parsed)) records.push(parsed);
        else problems.push(`${join(this.#dir, name)} is not a run and is left out`);
      } catch (error) {
        problems.push(`${join(this.#dir, name)} could not be read and is left out: ${String(error)}`);
      }
    }
    return records.sort((a, b) => a.endedAt - b.endedAt || a.startedAt - b.startedAt || (a.id < b.id ? -1 : 1));
  }

  /** Every run, the newest first, including those another instance has saved since this one opened. */
  list(): RunRecord[] {
    return this.#read([]).reverse();
  }

  add(entry: RunEntry): RunRecord {
    const record = { id: this.#newId(), ...entry };
    this.#write(record, 'w');
    return record;
  }

  /** The path of a run's `index`th recording, or null when the run or the recording is not in the history. */
  recording(runId: string, index: number): string | null {
    return this.list().find(record => record.id === runId)?.recordings[index] ?? null;
  }
}
