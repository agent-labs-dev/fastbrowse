// The Rust core loaded in-process as a Node addon.
// Build first: cargo build -p fastbrowse-node --release && cp target/release/libfastbrowse_node.dylib crates/fastbrowse-node/fastbrowse.node

import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { test } from 'node:test';

type HostFunction<Argument> = (argument: Argument) => Promise<string>;

interface Host {
  onEvent?: HostFunction<string>;
  onFrame?: HostFunction<Buffer>;
  until?: HostFunction<string>;
  resolveSecret?: HostFunction<string>;
}

interface RunCancel {
  cancel(): void;
}

interface Core {
  runTask(params: string, host?: Host, cancel?: RunCancel): Promise<string>;
  Core: new (env?: Record<string, string>) => { runTask(params: string, host?: Host, cancel?: RunCancel): Promise<string> };
  RunCancel: new () => RunCancel;
  version(): string;
  protocolVersion(): number;
  setPdfHelper(path: string): boolean;
}

const core = createRequire(import.meta.url)('../fastbrowse.node') as Core;

test('the first PDF helper set stands', () => {
  assert.equal(core.setPdfHelper('/opt/fastbrowse/bin/fastbrowse'), true);
  assert.equal(core.setPdfHelper('/elsewhere/fastbrowse'), false);
});

// The stand-in runs the binary's tests use, with the keys a run is refused without and a browser nothing connects to.
function scripted(run: string): InstanceType<Core['Core']> {
  const keys = { OPENROUTER_API_KEY: 'unused', AI_GATEWAY_API_KEY: 'unused', BROWSER_USE_API_KEY: 'unused' };
  return new core.Core({ ...keys, FASTBROWSE_TEST_SERVER: 'scripted_run', FASTBROWSE_TEST_RUN: run });
}

function params(fields: Record<string, unknown> = {}): string {
  return JSON.stringify({ run_id: 'r', task: 'Add the kettle', cdp_url: 'ws://127.0.0.1:9/devtools/browser/x', ...fields });
}

const ok = (value: unknown) => async () => JSON.stringify({ ok: value });

test('runTask refuses what serve refuses, with its code and message', async () => {
  const reply = JSON.parse(await core.runTask(params({ tsak: 1 })));
  assert.equal(reply.error.code, -32602);
  assert.match(reply.error.message, /^run: tsak: unknown field `tsak`/);
  assert.equal(core.protocolVersion(), 11);
});

test('a run hands each event to onEvent, in order, before it resolves', async () => {
  const events: string[] = [];
  const onEvent = async (event: string) => {
    events.push(JSON.parse(event).type);
    return JSON.stringify({ ok: null });
  };
  const reply = JSON.parse(await scripted('three_events').runTask(params(), { onEvent }));
  assert.equal(reply.result.status, 'complete');
  assert.deepEqual(events, ['browser', 'step', 'step']);
});

test('a RunCancel stops the run, which settles with the cancelled error once it has closed', async () => {
  const cancel = new core.RunCancel();
  const reply = scripted('never_ends').runTask(params(), { onEvent: async () => (cancel.cancel(), '{"ok":null}') }, cancel);
  const { error } = JSON.parse(await reply);
  assert.equal(error.code, -32002);
  assert.equal(error.message, "run 'r' was cancelled");
  // What the run did and spent before it stopped, the unpriced browser left unpriced.
  assert.equal(error.data.steps.length, 1);
  assert.deepEqual(error.data.cost.lines.map((line: { dollars: number | null }) => line.dollars), [0.004, null]);
  assert.deepEqual(error.data.recordings, []);
});

test('an error other than a cancellation has no data', async () => {
  const reply = JSON.parse(await core.runTask(params({ tsak: 1 })));
  assert.equal('data' in reply.error, false);
});

test('until and resolveSecret answer the run, and a failed one ends it as an error that hides what was thrown', async () => {
  const refused = JSON.parse(await scripted('ends_on_an_order').runTask(params({ until: true }), { until: ok(false) }));
  assert.equal(refused.result.status, 'error');

  const secrets = { secrets: [{ name: 'password', origins: ['https://shop.example'] }] };
  const inputs = { inputs: { name: 'password', origin: 'https://shop.example' }, ...secrets };
  const typed = JSON.parse(await scripted('types_secrets').runTask(params(inputs), { resolveSecret: ok('hunter2') }));
  assert.deepEqual(typed.result.data, ['hunter2', 'hunter2']);

  const resolveSecret = async () => JSON.stringify({ error: 'vault says hunter2 is wrong' });
  const failed = JSON.parse(await scripted('types_secrets').runTask(params(inputs), { resolveSecret }));
  assert.equal(failed.result.status, 'error');
  assert.equal(failed.result.error, "secrets/resolve: the client could not resolve the secret 'password'");
});
