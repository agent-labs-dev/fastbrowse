import assert from 'node:assert/strict';
import { test } from 'node:test';

import { type AppApi, Channel, type IpcMainLike, registerIpc } from '../src/ipc.ts';

function setup() {
  const handlers = new Map<string, (event: { sender: unknown }, ...args: unknown[]) => unknown>();
  const ipc: IpcMainLike = { handle: (channel, listener) => void handlers.set(channel, listener) };
  const calls: unknown[][] = [];
  const record =
    (name: string) =>
    (...args: unknown[]) =>
      void calls.push([name, ...args]);
  const api = {
    start: async (request: unknown) => void calls.push(['start', request]),
    stop: record('stop'),
    approve: record('approve'),
    steer: async (text: string) => (calls.push(['steer', text]), 'steer-1'),
    listRuns: () => [],
    openRecording: async (...args: unknown[]) => void calls.push(['openRecording', ...args]),
    listSecrets: () => [],
    setSecret: record('setSecret'),
    deleteSecret: record('deleteSecret'),
    showTab: record('showTab'),
    closeTab: record('closeTab'),
  } as unknown as AppApi;
  const panel = {};
  registerIpc(ipc, api, sender => sender === panel);
  return { handlers, calls, panel };
}

test('every channel answers the panel and nothing else', () => {
  const { handlers } = setup();
  for (const channel of Object.values(Channel)) {
    if (channel === Channel.panel) continue;
    assert.throws(() => handlers.get(channel)!({ sender: {} }), /own panel/, channel);
  }
});

test('start is validated into a request and a blank start address is dropped', async () => {
  const { handlers, calls, panel } = setup();
  await handlers.get(Channel.start)!(
    { sender: panel },
    { task: 't', profile: 'p', authorizeIrreversible: 'yes', record: 'yes', start: ' ' },
  );
  assert.deepEqual(calls[0], ['start', { task: 't', profile: 'p', authorizeIrreversible: false, record: false }]);
  assert.throws(() => handlers.get(Channel.start)!({ sender: panel }, { profile: 'p' }), /task/);
});

test('approve carries only a real yes as allow', () => {
  const { handlers, calls, panel } = setup();
  handlers.get(Channel.approve)!({ sender: panel }, 'ask-1', 'true');
  handlers.get(Channel.approve)!({ sender: panel }, 'ask-2', true);
  assert.deepEqual(calls, [
    ['approve', 'ask-1', false],
    ['approve', 'ask-2', true],
  ]);
});

test('steer and secrets are checked for their types', async () => {
  const { handlers, panel } = setup();
  assert.equal(await handlers.get(Channel.steer)!({ sender: panel }, 'go left'), 'steer-1');
  assert.throws(() => handlers.get(Channel.steer)!({ sender: panel }, 5), /string/);
  assert.throws(() => handlers.get(Channel.setSecret)!({ sender: panel }, 'n', 'https://a', 'v'), /list/);
  assert.throws(() => handlers.get(Channel.closeTab)!({ sender: panel }, '3'), /integer/);
});

test('a recording is named by run and place, never by a path', async () => {
  const { handlers, calls, panel } = setup();
  await handlers.get(Channel.openRecording)!({ sender: panel }, 'r1', 0);
  assert.deepEqual(calls, [['openRecording', 'r1', 0]]);
  assert.throws(() => handlers.get(Channel.openRecording)!({ sender: panel }, 'r1', '/etc/passwd'), /integer/);
});
