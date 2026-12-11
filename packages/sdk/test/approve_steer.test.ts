import assert from 'node:assert/strict';
import { test } from 'node:test';

import { Fastbrowse, type RunOptions, Steering, type StepEvent } from '../src/index.ts';
import { scriptedRun } from './server.ts';

// A browser the caller already runs, so no run is refused for a missing Chrome. Nothing connects to it.
const ownBrowser = { cdpUrl: 'ws://127.0.0.1:9222/devtools/browser/none' };

async function withRun<T>(run: string, use: (fb: Fastbrowse) => Promise<T>): Promise<T> {
  const fb = await Fastbrowse.start(scriptedRun(run));
  try {
    return await use(fb);
  } finally {
    await fb.close();
  }
}

/** What the run reports the person said, for the reply `approve` gives. */
async function approvedWith(approve: NonNullable<RunOptions['approve']>): Promise<unknown> {
  return withRun('asks_approval', async fb => (await fb.run('Order', { ...ownBrowser, approve })).data);
}

test('approve: true approves the held step', async () => {
  assert.equal(await approvedWith(() => true), 'approved');
});

test('approve: false declines it', async () => {
  assert.equal(await approvedWith(async () => false), 'declined');
});

test('approve: a throw leaves the question unanswered, not declined', async () => {
  assert.equal(
    await approvedWith(() => {
      throw new Error('the dialog closed');
    }),
    'unanswered',
  );
});

test('approve: a reply that is not a boolean leaves the question unanswered', async () => {
  for (const reply of ['yes', 1, undefined, null]) {
    assert.equal(
      await approvedWith((() => reply) as unknown as NonNullable<RunOptions['approve']>),
      'unanswered',
      String(reply),
    );
  }
});

test('approve is given the held step', async () => {
  let asked: unknown;
  await approvedWith(request => {
    asked = request;
    return true;
  });
  assert.deepEqual(asked, {
    operation: 'click',
    target: 'Place order',
    reason: 'the click cannot be undone',
    irreversible: 0.9,
    requested: 0.4,
  });
});

test('Steering.send during a run reaches the driver, and its id is on the step that follows', async () => {
  await withRun('reads_a_steer', async fb => {
    const steering = new Steering();
    const events: StepEvent[] = [];
    let started!: () => void;
    const running = new Promise<void>(resolve => (started = resolve));
    const run = fb.run('Browse', {
      ...ownBrowser,
      steering,
      onEvent: event => {
        if (event.type === 'browser') started();
        if (event.type === 'step') events.push(event);
      },
    });
    await running;
    const steerId = await steering.send('pick the blue one');
    const result = await run;
    assert.equal(result.data, 'pick the blue one');
    assert.deepEqual(
      events.map(event => event.step.steer_ids),
      [[steerId]],
    );
  });
});

test('Steering.send before a run rejects, and after it rejects', async () => {
  await withRun('reads_a_steer', async fb => {
    const steering = new Steering();
    await assert.rejects(steering.send('too early'), /not attached/);
    let started!: () => void;
    const running = new Promise<void>(resolve => (started = resolve));
    const run = fb.run('Browse', {
      ...ownBrowser,
      steering,
      onEvent: event => {
        if (event.type === 'browser') started();
      },
    });
    await running;
    await steering.send('go on');
    await run;
    await assert.rejects(steering.send('too late'), /not attached/);
  });
});

test('a steer sent as soon as the run is under way is not refused as not active', async () => {
  await withRun('reads_a_steer', async fb => {
    const steering = new Steering();
    const run = fb.run('Browse', { ...ownBrowser, steering });
    // Sent the moment the run is attached: the request is already written, so the server does not refuse it as
    // "not active". Before the attach, `send` rejects on this side and is tried again.
    for (;;) {
      try {
        await steering.send('at once');
        break;
      } catch (error) {
        if (!/not attached/.test(String(error))) throw error;
        await new Promise(resolve => setImmediate(resolve));
      }
    }
    assert.equal((await run).data, 'at once');
  });
});
