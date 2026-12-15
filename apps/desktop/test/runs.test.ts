import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import {
  AbortError,
  ProcessExitedError,
  RpcError,
  type AuthorizeRequest,
  type RunOptions,
  type RunResult,
} from 'fastbrowse';

import type { PanelMessage } from '../src/ipc.ts';
import { partitionFor } from '../src/relay.ts';
import { RunHistory } from '../src/history.ts';
import { RunController, type ServeClient } from '../src/runs.ts';
import { SecretStore } from '../src/secrets.ts';

const result = (status: RunResult['status'], over: Partial<RunResult> = {}) =>
  ({
    status,
    answer: null,
    error: null,
    retryable: false,
    steps: [],
    cost: { lines: [] },
    recordings: [],
    ...over,
  }) as unknown as RunResult;
const request: AuthorizeRequest = {
  operation: 'click',
  target: 'Pay now',
  reason: 'It places an order.',
  irreversible: 0.9,
  requested: 0.1,
};

function setup(run: (task: string, options: RunOptions) => Promise<RunResult>) {
  const dir = mkdtempSync(join(tmpdir(), 'fbr-'));
  const messages: PanelMessage[] = [];
  const profiles: string[] = [];
  const dropped: string[] = [];
  const secrets = new SecretStore(join(dir, 's.json'), {
    isEncryptionAvailable: () => true,
    encryptString: plain => Buffer.from(plain),
    decryptString: sealed => sealed.toString(),
  });
  let runs = 0;
  const history = new RunHistory(join(dir, 'h.json'), () => `run-${++runs}`);
  const controller = new RunController({
    client: async () => ({ run }) as ServeClient,
    dropClient: reason => void dropped.push(reason),
    secrets,
    history,
    recordingsDir: join(dir, 'recordings'),
    now: () => 1000,
    browserLabel: 'Fastbrowse App',
    useProfile: partition => void profiles.push(partition),
    emit: message => void messages.push(message),
  });
  return {
    controller,
    messages,
    profiles,
    dropped,
    secrets,
    history,
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

test('a profile name is one persistent partition', () => {
  assert.equal(partitionFor('work'), partitionFor(' work '));
  assert.equal(partitionFor(''), partitionFor('default'));
  const names = ['a b', 'a-b', 'a_b', 'A b', 'a%20b', 'a b!'];
  assert.equal(new Set(names.map(partitionFor)).size, names.length);
  assert.match(partitionFor('a b!'), /^persist:fastbrowse-[0-9a-f]+$/);
});

test('a run names the app as its browser, in the profile, and ends as the core says', async () => {
  let seen: RunOptions | undefined;
  const { controller, messages, profiles, cleanup } = setup(async (_task, options) => {
    seen = options;
    return result('needs_login', { error: 'sign in' });
  });
  await controller.start({
    task: 'look',
    profile: 'work',
    authorizeIrreversible: false,
    record: false,
    start: 'https://news.ycombinator.com',
  });
  assert.equal(seen?.extensionBrowser, 'Fastbrowse App');
  assert.equal(seen?.start, 'https://news.ycombinator.com');
  assert.equal(seen?.authorization, undefined);
  assert.deepEqual(profiles, [partitionFor('work')]);
  const ended = messages.find(message => message.type === 'ended');
  assert.deepEqual(ended?.type === 'ended' && ended.ending, {
    status: 'needs_login',
    message: 'sign in',
    retryable: false,
  });
  cleanup();
});

test('authorizing irreversible steps is passed to the core, which decides', async () => {
  let seen: RunOptions | undefined;
  const { controller, cleanup } = setup(async (_task, options) => ((seen = options), result('complete')));
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: true, record: false });
  assert.deepEqual(seen?.authorization, { irreversibleActions: true });
  cleanup();
});

test('a run is filmed only when the person asked, into the recordings folder', async () => {
  const seen: (string | undefined)[] = [];
  const { controller, cleanup } = setup(async (_task, options) => (seen.push(options.record), result('complete')));
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: true });
  assert.equal(seen[0], undefined);
  assert.match(seen[1] ?? '', /recordings[\\/][0-9a-f-]{36}\.mp4$/);
  cleanup();
});

test('a run the core refuses for a missing ffmpeg ends as an error that says so', async () => {
  const { controller, messages, cleanup } = setup(async () => {
    throw new RpcError(-32000, 'record needs ffmpeg on PATH');
  });
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: true });
  const ended = messages.find(message => message.type === 'ended');
  assert.deepEqual(ended?.type === 'ended' && [ended.ending.status, ended.ending.message], [
    'error',
    'record needs ffmpeg on PATH',
  ]);
  cleanup();
});

test('a held step waits for the person: approve allows, refuse declines', async () => {
  for (const allow of [true, false]) {
    let answer: boolean | undefined;
    const { controller, messages, cleanup } = setup(async (_task, options) => {
      answer = await options.approve!(request);
      return result('complete');
    });
    const done = controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
    await new Promise(resolve => setImmediate(resolve));
    const asked = messages.find(message => message.type === 'authorize');
    assert.ok(asked?.type === 'authorize');
    assert.deepEqual(asked.request, request);
    controller.approve(asked.id, allow);
    controller.approve(asked.id, !allow);
    await done;
    assert.equal(answer, allow);
    assert.ok(messages.some(message => message.type === 'authorize-settled' && message.id === asked.id));
    cleanup();
  }
});

test('the run is given the steering channel, and a steer after it ends is refused', async () => {
  let release!: () => void;
  let sent: string | undefined;
  const { controller, messages, cleanup } = setup(async (_task, options) => {
    await new Promise<void>(resolve => (release = resolve));
    sent = options.steering ? 'attached' : undefined;
    return result('complete');
  });
  const done = controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  await new Promise(resolve => setImmediate(resolve));
  release();
  await done;
  assert.equal(sent, 'attached');
  await assert.rejects(controller.steer('late'), /no run/);
  assert.ok(!messages.some(message => message.type === 'steer' && message.text === 'late'));
  cleanup();
});

test('stop ends the run as cancelled and closes a question left open', async () => {
  const { controller, messages, cleanup } = setup(async (_task, options) => {
    const pending = options.approve!(request);
    await new Promise((_resolve, reject) =>
      options.signal!.addEventListener('abort', () => reject(new AbortError('stopped'))),
    );
    return (await pending) ? result('complete') : result('cancelled');
  });
  const done = controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  await new Promise(resolve => setImmediate(resolve));
  controller.stop();
  await done;
  const ended = messages.find(message => message.type === 'ended');
  assert.equal(ended?.type === 'ended' && ended.ending.status, 'cancelled');
  assert.ok(messages.some(message => message.type === 'authorize-settled'));
  cleanup();
});

test('an error from serve is shown as an error, and a second run is refused while one is under way', async () => {
  let release!: () => void;
  const { controller, messages, cleanup } = setup(async () => {
    await new Promise<void>(resolve => (release = resolve));
    throw new Error('serve exited');
  });
  const done = controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  await new Promise(resolve => setImmediate(resolve));
  await assert.rejects(
    controller.start({ task: 'u', profile: 'p', authorizeIrreversible: false, record: false }),
    /already/,
  );
  release();
  await done;
  const ended = messages.find(message => message.type === 'ended');
  assert.deepEqual(ended?.type === 'ended' && [ended.ending.status, ended.ending.message], ['error', 'serve exited']);
  cleanup();
});

test('saved secrets reach serve by name and origin, and resolve through the store', async () => {
  let seen: RunOptions | undefined;
  const { controller, secrets, cleanup } = setup(async (_task, options) => ((seen = options), result('complete')));
  secrets.set('password', ['https://site.com'], 'hunter2');
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  assert.deepEqual(seen?.secrets?.refs, [{ name: 'password', origins: ['https://site.com'] }]);
  assert.equal(await seen?.secrets?.resolve('password', 'https://site.com'), 'hunter2');
  cleanup();
});

test('a serve process that exited is dropped, so the next run starts another', async () => {
  const { controller, messages, dropped, cleanup } = setup(async () => {
    throw new ProcessExitedError(1, null);
  });
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  assert.equal(dropped.length, 1);
  const ended = messages.find(message => message.type === 'ended');
  assert.equal(ended?.type === 'ended' && ended.ending.status, 'error');
  cleanup();
});

test('every ending is remembered with its recordings and ledger', async () => {
  const { controller, history, cleanup } = setup(async () =>
    result('complete', {
      answer: 'done',
      steps: [{}] as never,
      recordings: ['/v/a.mp4'],
      cost: { lines: [{ component: 'llm', dollars: 0.25, input_tokens: 10, output_tokens: 2 }] } as never,
    }),
  );
  await controller.start({ task: 'go', profile: 'p', authorizeIrreversible: false, record: false });
  const [run] = history.list();
  assert.equal(run?.task, 'go');
  assert.equal(run?.ending.status, 'complete');
  assert.equal(run?.steps, 1);
  assert.deepEqual(run?.recordings, ['/v/a.mp4']);
  assert.equal(run?.ledger?.llmCalls, 1);
  assert.ok(Math.abs((run?.ledger?.dollars ?? 0) - 0.25) < 1e-9);
  cleanup();
});

test('a stopped run is remembered with what its receipt says it spent', async () => {
  const receipt = {
    steps: [{}, {}] as never,
    cost: { lines: [{ component: 'llm', dollars: 0.5, input_tokens: 40, output_tokens: 4 }] } as never,
    recordings: ['/v/stopped.mp4'],
    browser: null,
  };
  const { controller, history, cleanup } = setup(async () => {
    throw new AbortError('stopped', receipt);
  });
  await controller.start({ task: 'stop', profile: 'p', authorizeIrreversible: false, record: false });
  const [run] = history.list();
  assert.equal(run?.ending.status, 'cancelled');
  assert.equal(run?.steps, 2);
  assert.deepEqual(run?.recordings, ['/v/stopped.mp4']);
  assert.equal(run?.ledger?.llmCalls, 1);
  assert.equal(run?.ledger?.inputTokens, 40);
  cleanup();
});

test('an ending the core reported nothing for is remembered as unknown, not zero', async () => {
  const { controller, history, cleanup } = setup(async task => {
    if (task === 'stop') throw new AbortError('stopped');
    throw new Error('serve exited');
  });
  await controller.start({ task: 'stop', profile: 'p', authorizeIrreversible: false, record: false });
  await controller.start({ task: 'boom', profile: 'p', authorizeIrreversible: false, record: false });
  const runs = history.list();
  assert.deepEqual(
    runs.map(run => [run.ending.status, run.steps, run.ledger]),
    [
      ['error', null, null],
      ['cancelled', null, null],
    ],
  );
  cleanup();
});

test('a server error that carries a receipt is remembered with it', async () => {
  const receipt = { steps: [{}] as never, cost: { lines: [] }, recordings: ['/v/e.mp4'], browser: null };
  const { controller, history, cleanup } = setup(async () => {
    throw new RpcError(-32000, 'the run failed', receipt);
  });
  await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
  const [run] = history.list();
  assert.equal(run?.ending.status, 'error');
  assert.equal(run?.steps, 1);
  assert.deepEqual(run?.recordings, ['/v/e.mp4']);
  cleanup();
});

test('a history that cannot be written does not change how the run ended', async () => {
  for (const run of [async () => result('complete'), async () => Promise.reject(new Error('serve exited'))]) {
    const { controller, messages, history, cleanup } = setup(run);
    history.add = () => {
      throw new Error('disk full');
    };
    await controller.start({ task: 't', profile: 'p', authorizeIrreversible: false, record: false });
    assert.equal(messages.filter(message => message.type === 'ended').length, 1);
    const notice = messages.find(message => message.type === 'notice');
    assert.match(notice?.type === 'notice' ? notice.message : '', /could not be saved.*disk full/);
    cleanup();
  }
});
