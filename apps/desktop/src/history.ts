// Runs the person has made, kept on disk so the app remembers them. Each record holds what the run ended as, its
// recordings and its ledger (calls, tokens, dollars) from the core's own cost lines. A recording is a file the core
// wrote, so only its path is kept and the panel opens it by the run and its place in the list, never by a path.

import { randomUUID } from 'node:crypto';
import { mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';

import type { CostBreakdown, RunResult } from 'fastbrowse';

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

/** What a run that ended with `result` leaves in the history, before the store gives it an id. */
export type RunEntry = Omit<RunRecord, 'id'>;

export function entryOf(
  task: string,
  profile: string,
  startedAt: number,
  endedAt: number,
  ending: Ending,
  result: Pick<RunResult, 'steps' | 'cost' | 'recordings'> | null,
): RunEntry {
  return {
    task,
    profile,
    startedAt,
    endedAt,
    ending,
    steps: result?.steps.length ?? 0,
    recordings: result?.recordings ?? [],
    ledger: ledgerOf(result?.cost ?? { lines: [] }),
  };
}

export class RunHistory {
  readonly #file: string;
  readonly #records: RunRecord[] = [];
  readonly #newId: () => string;

  constructor(file: string, newId: () => string = randomUUID) {
    this.#file = file;
    this.#newId = newId;
    try {
      this.#records.push(...(JSON.parse(readFileSync(file, 'utf8')) as RunRecord[]));
    } catch (error) {
      // No file is an empty history. One that cannot be read is not: it is left alone for the person to see.
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    }
  }

  /** Every run, the newest first. */
  list(): RunRecord[] {
    return [...this.#records].reverse();
  }

  add(entry: RunEntry): RunRecord {
    const record = { id: this.#newId(), ...entry };
    this.#records.push(record);
    mkdirSync(dirname(this.#file), { recursive: true, mode: 0o700 });
    const staged = `${this.#file}.${process.pid}`;
    writeFileSync(staged, JSON.stringify(this.#records), { mode: 0o600 });
    renameSync(staged, this.#file);
    return record;
  }

  /** The path of a run's `index`th recording, or null when the run or the recording is not in the history. */
  recording(runId: string, index: number): string | null {
    return this.#records.find(record => record.id === runId)?.recordings[index] ?? null;
  }
}
