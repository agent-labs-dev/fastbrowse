import assert from 'node:assert/strict';
import { writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { Fastbrowse, FastbrowseError, RpcError, type SessionAction } from '../src/index.ts';
import { PROTOCOL_VERSION } from '../src/protocol.ts';
import { launcher } from './server.ts';

/**
 * Minimal JSON-RPC server speaking protocol v12 `session/*` methods and callbacks (`run/event`, `run/authorize`,
 * `secrets/resolve`, `run/until`) over stdio so the TypeScript SDK's session lifecycle can be tested end to end.
 */
function sessionServer() {
  const script = join(tmpdir(), `fastbrowse-session-mock-${process.pid}-${Date.now()}-${Math.random()}.mjs`);
  writeFileSync(
    script,
    `
import { createInterface } from 'node:readline';

let active = null;
let reqId = 0;
const pending = new Map();

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + '\\n');
}

function ask(method, params) {
  const id = ++reqId;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    send({ jsonrpc: '2.0', id, method, params });
  });
}

function makeResult(status, answer = null, data = null) {
  return {
    status,
    budget: null,
    answer,
    data,
    evidence: [],
    steps: [],
    cost: { lines: [] },
    artifacts: [],
    citations: [],
    error: null,
    failure_kind: null,
    final_url: 'https://example.test/done',
    recordings: [],
    wall: null,
    browser: null,
    retryable: false,
  };
}

const rl = createInterface({ input: process.stdin });
rl.on('line', async line => {
  const msg = JSON.parse(line);
  if (!msg.method && (Object.hasOwn(msg, 'result') || Object.hasOwn(msg, 'error'))) {
    const waiter = pending.get(msg.id);
    if (waiter) {
      pending.delete(msg.id);
      if (msg.error) waiter.reject(msg.error);
      else waiter.resolve(msg.result);
    }
    return;
  }
  const { id, method, params } = msg;
  if (method === 'initialize') {
    return send({ jsonrpc: '2.0', id, result: { protocol_version: ${PROTOCOL_VERSION}, fastbrowse_version: '0.13.1' } });
  }
  if (method === 'shutdown') {
    send({ jsonrpc: '2.0', id, result: null });
    process.exit(0);
  }
  if (method === 'run/cancel') {
    return send({ jsonrpc: '2.0', id, result: null });
  }
  if (method === 'session/open') {
    if (active) {
      return send({ jsonrpc: '2.0', id, error: { code: -32001, message: 'busy' } });
    }
    active = { id: params.session_id, closed: false, step: 0 };
    send({
      jsonrpc: '2.0',
      method: 'run/event',
      params: { run_id: active.id, event: { type: 'browser', live_url: null, browser_id: null } },
    });
    return send({
      jsonrpc: '2.0',
      id,
      result: {
        session_id: active.id,
        page: { url: 'https://example.test/', title: 'Home', rendered: '[1] button "Go"', notices: [], screenshot: null, step: 0 },
        terminal_result: null,
      },
    });
  }
  if (method === 'session/act') {
    if (!active || active.id !== params.session_id) {
      return send({ jsonrpc: '2.0', id, error: { code: -32602, message: 'session is not active' } });
    }
    active.step += 1;
    const action = params.actions[0];
    if (action.tool === 'type_secret') {
      const val = await ask('secrets/resolve', { run_id: active.id, name: action.name, origin: 'https://example.test' });
      return send({
        jsonrpc: '2.0',
        id,
        result: {
          session_id: active.id,
          stop_reason: 'completed',
          stopped_at: null,
          ran: [{ index: 0, action, outcome: 'executed' }],
          page: { url: 'https://example.test/', title: 'Home', rendered: val ? 'typed' : 'missing', notices: [], screenshot: null, step: active.step },
          terminal_result: null,
        },
      });
    }
    if (action.tool === 'click' && action.id === 'confirm') {
      const ok = await ask('run/authorize', {
        run_id: active.id,
        operation: 'click',
        target: 'Place order',
        reason: 'irreversible',
        irreversible: 0.95,
        requested: 0.1,
      });
      return send({
        jsonrpc: '2.0',
        id,
        result: {
          session_id: active.id,
          stop_reason: ok ? 'completed' : 'refused',
          stopped_at: ok ? null : 0,
          ran: [{ index: 0, action, outcome: ok ? 'executed' : 'refused' }],
          page: { url: 'https://example.test/', title: 'Home', rendered: ok ? 'ordered' : 'held', notices: [], screenshot: null, step: active.step },
          terminal_result: null,
        },
      });
    }
    return send({
      jsonrpc: '2.0',
      id,
      result: {
        session_id: active.id,
        stop_reason: 'page_changed',
        stopped_at: params.actions.length > 1 ? 1 : null,
        ran: [{ index: 0, action, outcome: 'executed' }],
        page: { url: 'https://example.test/next', title: 'Next', rendered: 'Answer: 42', notices: [], screenshot: null, step: active.step },
        terminal_result: null,
      },
    });
  }
  if (method === 'session/done') {
    if (!active || active.id !== params.session_id) {
      return send({ jsonrpc: '2.0', id, error: { code: -32602, message: 'session is not active' } });
    }
    if (!params.answer?.length) {
      return send({
        jsonrpc: '2.0',
        id,
        result: {
          session_id: active.id,
          accepted: false,
          page: { url: 'https://example.test/next', title: 'Next', rendered: 'Answer: 42', notices: ['done was refused: no claims'], screenshot: null, step: active.step },
          result: null,
        },
      });
    }
    const passed = await ask('run/until', { run_id: active.id, url: 'https://example.test/next' });
    if (!passed) {
      return send({
        jsonrpc: '2.0',
        id,
        result: {
          session_id: active.id,
          accepted: false,
          page: { url: 'https://example.test/next', title: 'Next', rendered: 'Answer: 42', notices: ['until failed'], screenshot: null, step: active.step },
          result: null,
        },
      });
    }
    const res = makeResult('complete', params.answer[0].text, params.data ?? null);
    active.result = res;
    return send({ jsonrpc: '2.0', id, result: { session_id: active.id, accepted: true, page: null, result: res } });
  }
  if (method === 'session/give_up') {
    if (params.reason === 'busy-once' && !active.retriedBusy) {
      active.retriedBusy = true;
      return send({ jsonrpc: '2.0', id, error: { code: -32001, message: 'session is busy' } });
    }
    const res = makeResult(params.status === 'needs_login' ? 'needs_login' : 'blocked', null);
    active.result = res;
    return send({ jsonrpc: '2.0', id, result: { session_id: active.id, result: res } });
  }
  if (method === 'session/close') {
    const result = active?.result ?? null;
    const receipt = result ? null : { steps: [], cost: { lines: [] }, recordings: [], browser: null };
    const sid = params.session_id;
    active = null;
    return send({ jsonrpc: '2.0', id, result: { session_id: sid, result, receipt } });
  }
});
`,
  );
  return launcher(process.execPath, script);
}

test('openSession drives act, callbacks across turns, refused then accepted done, and idempotent close', async () => {
  const server = sessionServer();
  const fb = await Fastbrowse.start({ binaryPath: server.path });
  try {
    const events: string[] = [];
    const approvals: string[] = [];
    const secretsAsked: [string, string][] = [];
    const untilUrls: string[] = [];

    const session = await fb.openSession('Read the answer', {
      onEvent: event => events.push(event.type),
      approve: req => {
        approvals.push(req.target);
        return true;
      },
      secrets: {
        refs: [{ name: 'TOKEN', origins: ['https://example.test'] }],
        resolve: (name, origin) => {
          secretsAsked.push([name, origin]);
          return 'secret-123';
        },
      },
      until: url => {
        untilUrls.push(url);
        return true;
      },
    });

    assert.equal(session.initialPage.url, 'https://example.test/');
    assert.deepEqual(events, ['browser']);

    const actions: SessionAction[] = [
      { tool: 'click', id: '1' },
      { tool: 'click', id: '2' },
    ];
    const acted = await session.act(actions);
    assert.equal(acted.stop_reason, 'page_changed');
    assert.equal(acted.stopped_at, 1);

    // Callbacks remain registered across subsequent act and done turns.
    const typed = await session.act([{ tool: 'type_secret', id: '1', name: 'TOKEN' }]);
    assert.equal(typed.page.rendered, 'typed');
    assert.deepEqual(secretsAsked, [['TOKEN', 'https://example.test']]);

    const confirmed = await session.act([{ tool: 'click', id: 'confirm' }]);
    assert.equal(confirmed.stop_reason, 'completed');
    assert.deepEqual(approvals, ['Place order']);

    const refused = await session.done();
    assert.equal(refused.accepted, false);
    assert.ok(refused.page?.notices[0]?.includes('refused'));

    const accepted = await session.done({
      answer: [{ text: 'The answer is 42.', quotes: ['Answer: 42'] }],
    });
    assert.equal(accepted.accepted, true);
    assert.equal(accepted.result?.status, 'complete');
    assert.equal(accepted.result?.answer, 'The answer is 42.');
    assert.deepEqual(untilUrls, ['https://example.test/next']);

    // close() is idempotent and returns the cached result.
    const c1 = await session.close();
    const c2 = await session.close();
    assert.deepEqual(c1, c2);
    assert.equal(c1.result?.status, 'complete');
  } finally {
    await fb.close();
  }
});

test('openSession rejects empty act batch before sending and supports giveUp + busy errors', async () => {
  const server = sessionServer();
  const fb = await Fastbrowse.start({ binaryPath: server.path });
  try {
    const session = await fb.openSession('Check login');
    await assert.rejects(session.act([]), FastbrowseError);
    await assert.rejects(fb.openSession('Second concurrent session'), RpcError);

    const gaveUp = await session.giveUp('needs_login', 'Sign in required');
    assert.equal(gaveUp.result.status, 'needs_login');
    const closed = await session.close();
    assert.equal(closed.result?.status, 'needs_login');
  } finally {
    await fb.close();
  }
});

test('openSession validates Standard Schema output on done and keeps callbacks alive after BUSY giveUp', async () => {
  const server = sessionServer();
  const fb = await Fastbrowse.start({ binaryPath: server.path });
  try {
    const outputSchema = {
      '~standard': {
        version: 1 as const,
        vendor: 'test',
        validate: (value: unknown) => {
          const record = value as { price: number };
          return { value: { priceCents: record.price * 100 } };
        },
        jsonSchema: {
          input: () => ({
            type: 'object',
            properties: { price: { type: 'number' } },
            required: ['price'],
          }),
          output: () => ({
            type: 'object',
            properties: { price: { type: 'number' } },
            required: ['price'],
          }),
        },
      },
    };
    let untilCalls = 0;
    const session = await fb.openSession('Read price', {
      output: outputSchema,
      until: () => {
        untilCalls += 1;
        return true;
      },
    });

    // A non-terminal BUSY error on giveUp must not unregister callbacks for subsequent turns.
    await assert.rejects(session.giveUp('needs_login', 'busy-once'), RpcError);

    const done = await session.done({
      answer: [{ text: 'Price is 42', quotes: ['Answer: 42'] }],
      data: { price: 42 },
    });
    assert.equal(done.accepted, true);
    assert.equal(untilCalls, 1);
    assert.deepEqual(done.result?.output, { priceCents: 4200 });
  } finally {
    await fb.close();
  }
});
