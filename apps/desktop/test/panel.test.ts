import assert from 'node:assert/strict';
import { test } from 'node:test';

import type { PanelMessage } from '../src/ipc.ts';
import { initial, type PanelState, reduce } from '../src/panel.ts';

const run = (messages: PanelMessage[]): PanelState => messages.reduce(reduce, initial);
const step = (over: Record<string, unknown>): PanelMessage => ({
  type: 'event',
  event: {
    type: 'step',
    step: { index: 1, operation: 'click', target: 'Go', outcome: 'executed', note: null, ...over },
  } as never,
});

test('a run starts clean, and an authorize request shows until it settles', () => {
  const asked = run([
    { type: 'started', task: 'find it', profile: 'p' },
    {
      type: 'authorize',
      id: 'a1',
      request: { operation: 'click', target: 'Pay', reason: 'r', irreversible: 0.9, requested: 0.2 },
    },
  ]);
  assert.equal(asked.task, 'find it');
  assert.equal(asked.ask?.id, 'a1');
  assert.equal(reduce(asked, { type: 'authorize-settled', id: 'a1' }).ask, null);
  assert.equal(reduce(asked, { type: 'authorize-settled', id: 'other' }).ask?.id, 'a1');
});

test('a refused step says who refused it', () => {
  const state = run([{ type: 'started', task: 't', profile: 'p' }, step({ outcome: 'refused', refused_by: 'person' })]);
  const item = state.items[0];
  assert.ok(item?.kind === 'step');
  assert.equal(item.step.outcome, 'refused');
  assert.equal(item.step.refusedBy, 'person');
});

test('a step shows the steer it followed', () => {
  const state = run([
    { type: 'started', task: 't', profile: 'p' },
    { type: 'steer', steerId: 's1', text: 'use the second tab' },
    step({ steer_ids: ['s1'] }),
  ]);
  const last = state.items.at(-1);
  assert.ok(last?.kind === 'step');
  assert.deepEqual(last.step.followed, ['use the second tab']);
});

test('images held and each ending are kept as what they are', () => {
  const state = run([
    { type: 'started', task: 't', profile: 'p' },
    { type: 'event', event: { type: 'images_held', reason: 'secret_typed' } as never },
    { type: 'ended', ending: { status: 'needs_input', message: 'which one?', retryable: false, steps: 3 } },
  ]);
  assert.equal(state.imagesHeld, 'secret_typed');
  assert.equal(state.ending?.status, 'needs_input');
  assert.equal(state.phase, 'ended');
});
