import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

import { allowedMethods, Relay } from 'fastbrowse/electron';
import { FakeSurface } from './fakes.ts';

const allowed = new Set(['Page.navigate', 'Fetch.enable', 'Runtime.evaluate', 'Target.getTargets']);
const identity = { browserId: 'fbtest', label: 'Fastbrowse App', browser: 'Chromium', version: '1', userAgent: 'ua' };

function setup() {
  const surface = new FakeSurface();
  const relay = new Relay({ surface, allowed, identity, appVersion: '9.9.9' });
  const sent: Record<string, any>[] = [];
  const run = relay.connect(message => sent.push(message));
  let id = 0;
  const call = async (op: string, args: Record<string, unknown> = {}) => {
    const mine = ++id;
    await run.receive({ id: mine, op, ...args });
    return sent.find(message => message.id === mine) ?? null;
  };
  return { surface, relay, sent, run, call };
}

test('the real allowed list never forwards Target.getTargets and matches allowedMethods()', () => {
  const list = JSON.parse(
    readFileSync(
      new URL('../../../../crates/fastbrowse-browser/extension/allowed-methods.json', import.meta.url),
      'utf8',
    ),
  );
  assert.ok(list.length > 0);
  assert.ok(!list.includes('Target.getTargets'));
  const packaged = allowedMethods();
  assert.deepEqual([...packaged].sort(), [...list].sort());
  assert.notEqual(packaged, allowedMethods());
});

test('Relay defaults to the packaged allowedMethods() when allowed is omitted', async () => {
  const surface = new FakeSurface();
  const relay = new Relay({ surface, identity, appVersion: '9.9.9' });
  const sent: Record<string, any>[] = [];
  const run = relay.connect(message => sent.push(message));
  await run.receive({ id: 1, op: 'hello' });
  assert.deepEqual([...sent[0]?.result.methods].sort(), [...allowedMethods()].sort());
});

test('hello gives the shim the protocol, the identity and the methods', async () => {
  const { call } = setup();
  const reply = await call('hello');
  assert.equal(reply?.result.protocol, 1);
  assert.equal(reply?.result.label, 'Fastbrowse App');
  assert.equal(reply?.result.extensionVersion, '9.9.9');
  assert.equal(reply?.result.keepsRunTabs, true);
  assert.ok(reply?.result.methods.includes('Page.navigate'));
  assert.ok(!reply?.result.methods.includes('Target.getTargets'));
});

test('mutating the caller allowlist after Relay construction does not change relayed methods', async () => {
  const surface = new FakeSurface();
  const mutable = new Set(['Page.navigate']);
  const relay = new Relay({ surface, allowed: mutable, identity, appVersion: '9.9.9' });
  mutable.add('Runtime.evaluate');
  const sent: Record<string, any>[] = [];
  const run = relay.connect(message => sent.push(message));
  await run.receive({ id: 1, op: 'newTab', url: 'https://example.com' });
  const tabId = sent.find(m => m.id === 1)?.result.tabId as number;
  await run.receive({ id: 2, op: 'cdp', tabId, method: 'Runtime.evaluate', params: { expression: '1' } });
  assert.match(sent.find(m => m.id === 2)?.error ?? '', /not relayed/);
});

test('a tab loads before the debugger attaches, and opens in the profile partition', async () => {
  const { surface, relay, call } = setup();
  relay.useProfile('persist:fastbrowse-work');
  const reply = await call('newTab', { url: 'https://example.org/' });
  const tabId = reply?.result.tabId;
  const wc = surface.contents.get(tabId)!;
  assert.equal(surface.partitions.get(tabId), 'persist:fastbrowse-work');
  assert.equal(wc.loads[0], 'about:blank');
  assert.ok(wc.debugger.attached);
});

test('cdp passes an allowed method, with the session, and refuses the rest', async () => {
  const { surface, call } = setup();
  const { tabId } = (await call('newTab'))!.result;
  const ok = await call('cdp', { tabId, method: 'Runtime.evaluate', sessionId: 's1', params: { expression: '1' } });
  assert.deepEqual(ok?.result, { ok: 'Runtime.evaluate' });
  assert.equal(surface.contents.get(tabId)!.debugger.sent[0]?.sessionId, 's1');
  const outside = await call('cdp', { tabId, method: 'Browser.close' });
  assert.match(outside?.error, /not relayed/);
  const targets = await call('cdp', { tabId, method: 'Target.getTargets' });
  assert.match(targets?.error, /not relayed/);
  assert.equal(surface.contents.get(tabId)!.debugger.sent.length, 1);
});

test('a renderer crash sends detached once, and cdp then refuses the tab', async () => {
  const { surface, sent, call } = setup();
  const { tabId } = (await call('newTab'))!.result;
  const wc = surface.contents.get(tabId)!;
  wc.emit('render-process-gone');
  wc.emit('render-process-gone');
  const detached = sent.filter(message => message.event === 'detached');
  assert.equal(detached.length, 1);
  assert.equal(detached[0]?.reason, 'target_closed');
  assert.match((await call('cdp', { tabId, method: 'Runtime.evaluate' }))?.error, /detached/);
});

test("Electron's detach reason is worded as Chrome's", async () => {
  const { surface, sent, call } = setup();
  const { tabId } = (await call('newTab'))!.result;
  surface.contents.get(tabId)!.debugger.emit('detach', {}, 'target closed');
  assert.equal(sent.find(message => message.event === 'detached')?.reason, 'target_closed');
});

test('debugger messages reach the run tagged with the tab and session', async () => {
  const { surface, sent, call } = setup();
  const { tabId } = (await call('newTab'))!.result;
  surface.contents.get(tabId)!.debugger.emit('message', {}, 'Page.loadEventFired', { t: 1 }, 'sess');
  const event = sent.find(message => message.event === 'cdp');
  assert.equal(event?.tabId, tabId);
  assert.equal(event?.sessionId, 'sess');
  assert.equal(event?.method, 'Page.loadEventFired');
});

test('release leaves the run tabs open for the person and detaches the debugger', async () => {
  const { surface, relay, call, run } = setup();
  const { tabId } = (await call('newTab'))!.result;
  run.close();
  assert.deepEqual(surface.removed, []);
  assert.equal(surface.contents.get(tabId)!.debugger.attached, false);
  assert.equal(relay.tabs().length, 1);
});

test('a run whose socket closes while its tab loads leaves no attached tab and loads nothing', async () => {
  const { surface, relay, sent, run } = setup();
  let finish!: () => void;
  surface.loadGate = new Promise(resolve => (finish = resolve));
  const opening = run.receive({ id: 1, op: 'newTab', url: 'https://example.org/' });
  run.close();
  finish();
  await opening;
  assert.match(sent.find(message => message.id === 1)?.error, /ended before its tab opened/);
  assert.equal(relay.tabs().length, 0);
  for (const wc of surface.contents.values()) {
    assert.equal(wc.debugger.attached, false);
    assert.deepEqual(wc.loads, ['about:blank']);
  }
});

test('closeTab destroys the tab, and another run cannot touch it', async () => {
  const { surface, relay, call } = setup();
  const other = relay.connect(() => {});
  const { tabId } = (await call('newTab'))!.result;
  let denied: unknown;
  const sink: Record<string, any>[] = [];
  const second = relay.connect(message => sink.push(message));
  await second.receive({ id: 1, op: 'closeTab', tabId });
  denied = sink[0]?.error;
  assert.match(String(denied), /does not belong/);
  await call('closeTab', { tabId });
  assert.deepEqual(surface.removed, [tabId]);
  other.close();
});

test('a popup becomes an attached tab that copies Fetch.enable, announced to the run', async () => {
  const { surface, sent, call } = setup();
  const { tabId } = (await call('newTab'))!.result;
  await call('cdp', { tabId, method: 'Fetch.enable', params: { patterns: [{ urlPattern: '*' }] } });
  const opener = surface.contents.get(tabId)!;
  assert.deepEqual(opener.openHandler?.({ url: 'https://example.org/pop' }), { action: 'deny' });
  await new Promise(resolve => setImmediate(resolve));
  const popup = sent.find(message => message.event === 'popup');
  assert.equal(popup?.openerTabId, tabId);
  const popupContents = surface.contents.get(popup?.tabId)!;
  assert.ok(popupContents.debugger.attached);
  assert.equal(popupContents.debugger.sent[0]?.method, 'Fetch.enable');
});

test('a form that targets a new window keeps its fields, in a run and after handover', async () => {
  const { surface, sent, call, run } = setup();
  const { tabId } = (await call('newTab'))!.result;
  const postBody = {
    contentType: 'multipart/form-data',
    boundary: 'xyz',
    data: [{ type: 'rawData' as const, bytes: Buffer.from('a=1') }],
  };
  const opener = surface.contents.get(tabId)!;
  opener.openHandler?.({ url: 'https://example.org/post', postBody });
  await new Promise(resolve => setImmediate(resolve));
  const popup = surface.contents.get(sent.find(message => message.event === 'popup')?.tabId)!;
  assert.deepEqual(popup.loadOptions.at(-1), {
    postData: postBody.data,
    extraHeaders: 'Content-Type: multipart/form-data; boundary=xyz',
  });
  run.close();
  opener.openHandler?.({
    url: 'https://example.org/after',
    postBody: { contentType: 'application/x-www-form-urlencoded', data: postBody.data },
  });
  await new Promise(resolve => setImmediate(resolve));
  const last = [...surface.contents.values()].at(-1)!;
  assert.deepEqual(last.loadOptions.at(-1)?.extraHeaders, 'Content-Type: application/x-www-form-urlencoded');
});

test('a tab handed to the person opens windows as the person own tabs in its profile, unattached', async () => {
  const { surface, relay, sent, call, run } = setup();
  relay.useProfile('persist:fastbrowse-work');
  const { tabId } = (await call('newTab'))!.result;
  relay.useProfile('persist:fastbrowse-other');
  run.close();
  const before = sent.length;
  assert.deepEqual(surface.contents.get(tabId)!.openHandler?.({ url: 'https://example.org/sign-in' }), {
    action: 'deny',
  });
  await new Promise(resolve => setImmediate(resolve));
  const [opened] = relay.tabs().filter(tab => tab.tabId !== tabId);
  assert.equal(surface.partitions.get(opened!.tabId), 'persist:fastbrowse-work');
  const contents = surface.contents.get(opened!.tabId)!;
  assert.deepEqual(contents.loads, ['https://example.org/sign-in']);
  assert.equal(contents.debugger.attached, false);
  assert.equal(sent.length, before);
});

test('the person closing the last run tab stops the run; an earlier one does not', async () => {
  const { relay, sent, call } = setup();
  const first = (await call('newTab'))!.result.tabId;
  const second = (await call('newTab'))!.result.tabId;
  relay.personClosed(first);
  assert.ok(sent.some(message => message.event === 'tabRemoved' && message.tabId === first));
  assert.ok(!sent.some(message => message.event === 'stop'));
  relay.personClosed(second);
  assert.equal(sent.find(message => message.event === 'stop')?.by, 'last_tab_closed');
});

test('taken sends no reply, and an unknown op is an error', async () => {
  const { call } = setup();
  assert.equal(await call('taken'), null);
  assert.match((await call('nope'))?.error, /unknown operation/);
});

test("a run's first tab is shown even when the shim asks for it in the background", async () => {
  const { surface, call } = setup();
  await call('newTab', { background: true });
  await call('newTab', { background: true });
  assert.deepEqual(surface.backgrounds, [false, true]);
});

test('interleaved connections keep their own pinned partitions and popups stay in the opener partition', async () => {
  const surface = new FakeSurface();
  const relay = new Relay({ surface, allowed, identity, appVersion: '9.9.9' });
  relay.useProfile('persist:default');
  const sentA: Record<string, any>[] = [];
  const sentB: Record<string, any>[] = [];
  const connA = relay.connect(message => sentA.push(message), { partition: 'persist:tenant-a' });
  const connB = relay.connect(message => sentB.push(message), { partition: 'persist:tenant-b' });
  relay.useProfile('persist:changed-later');

  await connA.receive({ id: 1, op: 'newTab', url: 'https://a.example' });
  await connB.receive({ id: 1, op: 'newTab', url: 'https://b.example' });
  const tabA = sentA.find(m => m.id === 1)?.result.tabId as number;
  const tabB = sentB.find(m => m.id === 1)?.result.tabId as number;
  assert.equal(surface.partitions.get(tabA), 'persist:tenant-a');
  assert.equal(surface.partitions.get(tabB), 'persist:tenant-b');

  // Popup opened during the active run keeps its opener's partition.
  surface.contents.get(tabA)?.openHandler?.({ url: 'https://a.example/popup' });
  await new Promise(resolve => setImmediate(resolve));
  const popupA = sentA.find(m => m.event === 'popup')?.tabId as number;
  assert.equal(surface.partitions.get(popupA), 'persist:tenant-a');

  // Closing connA releases only connA's tabs; connB stays attached and functional.
  connA.close();
  assert.equal(surface.contents.get(tabA)?.debugger.isAttached(), false);
  assert.equal(surface.contents.get(tabB)?.debugger.isAttached(), true);
  await connB.receive({
    id: 2,
    op: 'cdp',
    tabId: tabB,
    method: 'Page.navigate',
    params: { url: 'https://b.example/2' },
  });
  assert.equal(sentB.find(m => m.id === 2)?.result?.ok, 'Page.navigate');

  // Post-handover popup on connA's tab still inherits connA's partition with nothing attached.
  const beforeTabs = surface.contents.size;
  surface.contents.get(tabA)?.openHandler?.({ url: 'https://a.example/after' });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(surface.contents.size, beforeTabs + 1);
  const handedPopupId = Math.max(...surface.contents.keys());
  assert.equal(surface.partitions.get(handedPopupId), 'persist:tenant-a');
  assert.equal(surface.contents.get(handedPopupId)?.debugger.isAttached(), false);
});
