import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import type { CostLine } from 'fastbrowse';

import { entryOf, ledgerOf, RunHistory } from '../src/history.ts';
import { ledgerLine } from '../src/panel.ts';

const line = (over: Partial<CostLine>): CostLine =>
  ({
    component: 'llm',
    basis: 'metered',
    dollars: 0.01,
    purpose: null,
    input_tokens: 100,
    output_tokens: 10,
    seconds: 1,
    ...over,
  }) as CostLine;

const ending = { status: 'complete', message: 'ok', retryable: false } as const;

function withFile(run: (file: string) => void) {
  const dir = mkdtempSync(join(tmpdir(), 'fbhist-'));
  try {
    run(join(dir, 'runs.json'));
  } finally {
    rmSync(dir, { recursive: true });
  }
}

test('the ledger adds the core cost lines and says what was not priced', () => {
  const ledger = ledgerOf({
    lines: [
      line({}),
      line({ physical_requests: 2, dollars: 0.02 }),
      line({ component: 'jev', dollars: null, input_tokens: 5, output_tokens: 1 }),
      line({ component: 'browser', dollars: 0.5, input_tokens: 0, output_tokens: 0 }),
    ],
  });
  assert.deepEqual(ledger, {
    jevCalls: 1,
    llmCalls: 3,
    inputTokens: 205,
    outputTokens: 21,
    dollars: 0.53,
    unpriced: 1,
  });
  assert.match(ledgerLine(ledger), /3 model calls, 1 Jev calls, 226 tokens, \$0\.5300, 1 unpriced/);
});

test('runs are listed newest first and survive a restart', () =>
  withFile(file => {
    let n = 0;
    const history = new RunHistory(file, () => `r${++n}`);
    history.add(entryOf('first', 'p', 1, 2, ending, null));
    history.add(
      entryOf('second', 'p', 3, 4, ending, { steps: [{}, {}] as never, cost: { lines: [] }, recordings: ['/v/a.mp4'] }),
    );
    const again = new RunHistory(file);
    assert.deepEqual(
      again.list().map(run => [run.id, run.task, run.steps, run.recordings]),
      [
        ['r2', 'second', 2, ['/v/a.mp4']],
        ['r1', 'first', 0, []],
      ],
    );
  }));

test('a recording is found by its run and place, and nothing else', () =>
  withFile(file => {
    const history = new RunHistory(file, () => 'r1');
    history.add(
      entryOf('t', 'p', 1, 2, ending, { steps: [], cost: { lines: [] }, recordings: ['/v/a.mp4', '/v/b.mp4'] }),
    );
    assert.equal(history.recording('r1', 1), '/v/b.mp4');
    assert.equal(history.recording('r1', 2), null);
    assert.equal(history.recording('other', 0), null);
  }));

test('a history file that cannot be read is an error, not an empty history', () =>
  withFile(file => {
    new RunHistory(file, () => 'r1').add(entryOf('t', 'p', 1, 2, ending, null));
    assert.throws(() => new RunHistory(join(file, 'inside')), /ENOTDIR|not a directory/i);
  }));
