// Runs the person has made, kept on disk so the app remembers them. Each record holds what the run ended as, its
// recordings and its ledger (calls, tokens, dollars) from the core's own cost lines. A recording is a file the core
// wrote, so only its path is kept and the panel opens it by the run and its place in the list, never by a path.

import { randomUUID } from 'node:crypto';
import { copyFileSync, mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';

import type { CostBreakdown, RunResult, Status } from 'fastbrowse';

import type { Ending, Ledger, RunRecord } from './ipc.ts';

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
  readonly #file: string;
  readonly #records: RunRecord[] = [];
  readonly #newId: () => string;
  /** What was wrong with the file on disk when the history was opened, for the app to log. Empty when nothing was. */
  readonly problems: string[] = [];

  constructor(file: string, newId: () => string = randomUUID) {
    this.#file = file;
    this.#newId = newId;
    this.#records.push(...this.#load());
  }

  /** The runs the file holds now, reporting in `problems` whatever was wrong with it. */
  #load(): RunRecord[] {
    const file = this.#file;
    let raw: string;
    try {
      raw = readFileSync(file, 'utf8');
    } catch (error) {
      // No file is an empty history. One that cannot be read starts empty too, so the app still opens.
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT')
        this.problems.push(`${file} could not be read: ${String(error)}`);
      return [];
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch (error) {
      this.#setAside(`is not valid JSON (${String(error)})`, renameSync);
      return [];
    }
    if (!Array.isArray(parsed)) {
      this.#setAside('does not hold a list of runs', renameSync);
      return [];
    }
    const records = parsed.filter(isRecord);
    const dropped = parsed.length - records.length;
    if (dropped > 0) this.#setAside(`held ${dropped} entries that are not runs, which are dropped`, copyFileSync);
    return records;
  }

  /** Keep the file as it was beside the original, named for what was wrong with it, and say so in `problems`. */
  #setAside(why: string, keep: (from: string, to: string) => void): void {
    const aside = `${this.#file}.corrupt-${Date.now()}`;
    try {
      keep(this.#file, aside);
      this.problems.push(`${this.#file} ${why}; the file is kept as ${aside}`);
    } catch (error) {
      this.problems.push(`${this.#file} ${why}, and could not be kept aside: ${String(error)}`);
    }
  }

  /** Every run, the newest first. */
  list(): RunRecord[] {
    return [...this.#records].reverse();
  }

  add(entry: RunEntry): RunRecord {
    const record = { id: this.#newId(), ...entry };
    // Another history on the same file may have added runs since this one last read it, so write on top of the file.
    this.#records.splice(0, this.#records.length, ...this.#load());
    mkdirSync(dirname(this.#file), { recursive: true, mode: 0o700 });
    const staged = `${this.#file}.${process.pid}`;
    writeFileSync(staged, JSON.stringify([...this.#records, record]), { mode: 0o600 });
    renameSync(staged, this.#file);
    this.#records.push(record);
    return record;
  }

  /** The path of a run's `index`th recording, or null when the run or the recording is not in the history. */
  recording(runId: string, index: number): string | null {
    return this.#records.find(record => record.id === runId)?.recordings[index] ?? null;
  }
}
