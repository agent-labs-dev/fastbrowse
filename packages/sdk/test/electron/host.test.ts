import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { Lines, Relay, socketPath, startHost } from 'fastbrowse/electron';
import { FakeSurface } from './fakes.ts';

test('Lines joins split chunks and drops what is not JSON', () => {
  const seen: unknown[] = [];
  const lines = new Lines(message => seen.push(message));
  lines.push('{"a":1}\nnot json\n{"b"');
  lines.push(':2}\n');
  assert.deepEqual(seen, [{ a: 1 }, { b: 2 }]);
});

test('a Windows host is a named pipe', () => {
  assert.equal(socketPath('/x', 'id', 'win32'), '\\\\.\\pipe\\fastbrowse-id');
});

test('the host writes its record and answers the shim over its private socket', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbt-'));
  const identity = { browserId: 'fbhost', label: 'Fastbrowse App', browser: 'Chromium', version: '1' };
  const relay = new Relay({
    surface: new FakeSurface(),
    allowed: new Set(['Page.navigate']),
    identity: { ...identity, userAgent: 'ua' },
    appVersion: '1.0.0',
  });
  const host = await startHost(dir, identity, relay);
  try {
    const record = JSON.parse(readFileSync(join(dir, 'fbhost.json'), 'utf8'));
    assert.equal(record.protocol, 1);
    assert.equal(record.socket, host.socket);
    assert.equal(record.label, 'Fastbrowse App');
    assert.equal(statSync(host.socket).mode & 0o777, 0o600);
    assert.equal(statSync(dir).mode & 0o777, 0o700);
    const reply = await new Promise<any>((resolve, reject) => {
      const client = connect(host.socket);
      client.setEncoding('utf8');
      client.on('error', reject);
      client.on('data', (chunk: string) => {
        client.end();
        resolve(JSON.parse(chunk.trim()));
      });
      client.write(`${JSON.stringify({ id: 1, op: 'hello' })}\n`);
    });
    assert.equal(reply.id, 1);
    assert.deepEqual(reply.result.methods, ['Page.navigate']);
  } finally {
    await host.stop();
    rmSync(dir, { recursive: true, force: true });
  }
  assert.throws(() => statSync(join(dir, 'fbhost.json')));
});

test('startHost binds a per-connection partition when options.partition is supplied', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbt-part-'));
  const surface = new FakeSurface();
  const identity = { browserId: 'fbpart', label: 'Nebula Host', browser: 'Chromium', version: '1' };
  const relay = new Relay({
    surface,
    allowed: new Set(['Page.navigate']),
    identity: { ...identity, userAgent: 'ua' },
    appVersion: '1.0.0',
  });
  let seq = 0;
  const host = await startHost(dir, identity, relay, { partition: () => `persist:nebula-${++seq}` });
  try {
    const openOne = () =>
      new Promise<number>((resolve, reject) => {
        const client = connect(host.socket);
        client.setEncoding('utf8');
        client.on('error', reject);
        client.on('data', (chunk: string) => {
          const reply = JSON.parse(chunk.trim());
          client.end();
          resolve(reply.result.tabId as number);
        });
        client.write(`${JSON.stringify({ id: 1, op: 'newTab', url: 'https://example.com' })}\n`);
      });
    const first = await openOne();
    const second = await openOne();
    assert.equal(surface.partitions.get(first), 'persist:nebula-1');
    assert.equal(surface.partitions.get(second), 'persist:nebula-2');
  } finally {
    await host.stop();
    rmSync(dir, { recursive: true, force: true });
  }
});
