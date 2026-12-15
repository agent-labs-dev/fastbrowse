import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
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
        ['r1', 'first', null, []],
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

const record = (over: Record<string, unknown> = {}) => ({
  id: 'ok',
  task: 't',
  profile: 'p',
  startedAt: 1,
  endedAt: 2,
  ending: ending,
  steps: 0,
  recordings: [],
  ledger: null,
  ...over,
});

function asides(file: string): string[] {
  return readdirSync(dirname(file)).filter(name => name.startsWith('runs.json.corrupt-'));
}

test('a run with nothing reported by the core is unknown, not zero', () => {
  const entry = entryOf('t', 'p', 1, 2, ending, null);
  assert.equal(entry.steps, null);
  assert.equal(entry.ledger, null);
  assert.equal(ledgerLine(entry.ledger), 'cost unknown');
});

test('two histories on one file keep both histories runs', () =>
  withFile(file => {
    const a = new RunHistory(file);
    const b = new RunHistory(file);
    const entry = entryOf('t', 'p', 1, 2, ending, null);
    a.add(entry);
    b.add(entry);
    assert.equal(new RunHistory(file).list().length, 2);
    assert.equal(b.list().length, 2);
  }));

test('a file that is not JSON starts empty and is kept aside, not overwritten', () =>
  withFile(file => {
    writeFileSync(file, '[{"id":');
    const history = new RunHistory(file, () => 'r1');
    assert.deepEqual(history.list(), []);
    assert.equal(history.problems.length, 1);
    const [aside] = asides(file);
    assert.ok(aside);
    assert.equal(readFileSync(join(dirname(file), aside), 'utf8'), '[{"id":');
    history.add(entryOf('t', 'p', 1, 2, ending, null));
    assert.equal(new RunHistory(file).list().length, 1);
    assert.equal(readFileSync(join(dirname(file), aside), 'utf8'), '[{"id":');
  }));

test('JSON that is not a list starts empty and is kept aside', () =>
  withFile(file => {
    writeFileSync(file, '{"runs":[]}');
    const history = new RunHistory(file);
    assert.deepEqual(history.list(), []);
    assert.equal(asides(file).length, 1);
  }));

test('a file that cannot be read starts empty and says why', () =>
  withFile(file => {
    writeFileSync(file, '[]');
    const history = new RunHistory(join(file, 'inside'));
    assert.deepEqual(history.list(), []);
    assert.match(history.problems.join('\n'), /could not be read/);
  }));

test('records that are not runs are dropped and the rest are kept', () =>
  withFile(file => {
    const { recordings: _missing, ...noRecordings } = record({ id: 'a' });
    writeFileSync(
      file,
      JSON.stringify([
        record({ id: 'good' }),
        noRecordings,
        record({ id: 'b', ending: { status: 'exploded', message: null, retryable: false } }),
        record({ id: 'c', ledger: { jevCalls: 'many' } }),
        null,
        7,
      ]),
    );
    const history = new RunHistory(file);
    assert.deepEqual(
      history.list().map(run => run.id),
      ['good'],
    );
    assert.equal(asides(file).length, 1);
    assert.equal(history.problems.length, 1);
  }));

test('an earlier runs.json moves into the history once, in any number of instances', () =>
  withFile(file => {
    writeFileSync(file, JSON.stringify([record({ id: 'a', endedAt: 2 }), record({ id: 'b', endedAt: 3 })]));
    const first = new RunHistory(file);
    const second = new RunHistory(file);
    assert.deepEqual(
      first.list().map(run => run.id),
      ['b', 'a'],
    );
    assert.deepEqual(
      second.list().map(run => run.id),
      ['b', 'a'],
    );
    assert.deepEqual(first.problems, []);
    assert.equal(existsSync(file), false);
  }));

test('a run file that is not a run is left out and reported, and the others are kept', () =>
  withFile(file => {
    new RunHistory(file, () => 'r1').add(entryOf('t', 'p', 1, 2, ending, null));
    writeFileSync(join(dirname(file), 'runs', 'bad.json'), '{"id":');
    const history = new RunHistory(file);
    assert.deepEqual(
      history.list().map(run => run.id),
      ['r1'],
    );
    assert.equal(history.problems.length, 1);
  }));

test('a clean file reports no problem and keeps nothing aside', () =>
  withFile(file => {
    new RunHistory(file, () => 'r1').add(entryOf('t', 'p', 1, 2, ending, null));
    const history = new RunHistory(file);
    assert.deepEqual(history.problems, []);
    assert.deepEqual(asides(file), []);
  }));

test('an add that cannot be written leaves the history as it was', () =>
  withFile(file => {
    const history = new RunHistory(file, () => 'r1');
    writeFileSync(join(dirname(file), 'runs'), 'in the way');
    assert.throws(() => history.add(entryOf('t', 'p', 1, 2, ending, null)));
    assert.equal(readFileSync(join(dirname(file), 'runs'), 'utf8'), 'in the way');
  }));
