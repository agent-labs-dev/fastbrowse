import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { type KeychainLike, SecretStore } from 'fastbrowse/electron';

const keychain = (over: Partial<KeychainLike> = {}): KeychainLike => ({
  isEncryptionAvailable: () => true,
  encryptString: plain => Buffer.from(plain.split('').reverse().join('')),
  decryptString: sealed => sealed.toString().split('').reverse().join(''),
  ...over,
});

test('a value is stored sealed, resolved by name, and never listed', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  const file = join(dir, 'secrets');
  try {
    const store = new SecretStore(file, keychain());
    store.set('password', ['https://site.com'], 'hunter2');
    const [saved] = readdirSync(file);
    assert.ok(!readFileSync(join(file, saved!), 'utf8').includes('hunter2'));
    assert.equal(statSync(join(file, saved!)).mode & 0o777, 0o600);
    assert.deepEqual(store.list(), [{ name: 'password', origins: ['https://site.com'] }]);
    assert.ok(!JSON.stringify(store.refs()).includes('hunter2'));
    assert.equal(new SecretStore(file, keychain()).resolve('password'), 'hunter2');
    assert.equal(store.resolve('missing'), null);
    store.delete('password');
    assert.equal(new SecretStore(file, keychain()).list().length, 0);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('nothing is saved without a real keychain', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const file = join(dir, 's');
    assert.throws(
      () => new SecretStore(file, keychain({ isEncryptionAvailable: () => false })).set('a', ['https://x'], 'v'),
      /no keychain/,
    );
    assert.throws(
      () =>
        new SecretStore(file, keychain({ getSelectedStorageBackend: () => 'basic_text' })).set('a', ['https://x'], 'v'),
      /unencrypted/,
    );
    assert.throws(() => new SecretStore(file, keychain()).set('a', [], 'v'), /origin/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("two stores on one folder keep each other's secrets", () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const file = join(dir, 'secrets');
    const first = new SecretStore(file, keychain());
    const second = new SecretStore(file, keychain());
    first.set('one', ['https://a.com'], 'v1');
    second.set('two', ['https://b.com'], 'v2');
    assert.deepEqual(
      first
        .list()
        .map(entry => entry.name)
        .sort(),
      ['one', 'two'],
    );
    assert.equal(first.resolve('two'), 'v2');
    second.delete('one');
    assert.equal(first.resolve('one'), null);
    assert.equal(second.resolve('two'), 'v2');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('the single secrets file older versions kept moves into the folder', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const legacy = join(dir, 'secrets.json');
    const sealed = Buffer.from('2retnuh').toString('base64');
    writeFileSync(legacy, JSON.stringify({ password: { origins: ['https://site.com'], sealed } }));
    const store = new SecretStore(join(dir, 'secrets'), keychain(), legacy);
    assert.equal(store.resolve('password'), 'hunter2');
    assert.deepEqual(store.list(), [{ name: 'password', origins: ['https://site.com'] }]);
    assert.throws(() => readFileSync(legacy), /ENOENT/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a long name is kept: the filename is a bounded digest and the record holds the name', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const file = join(dir, 'secrets');
    const store = new SecretStore(file, keychain());
    const name = 'n'.repeat(128);
    store.set(name, ['https://a.com'], 'v');
    assert.ok(readdirSync(file).every(entry => entry.length <= 255));
    assert.equal(store.resolve(name), 'v');
    assert.deepEqual(new SecretStore(file, keychain()).list(), [{ name, origins: ['https://a.com'] }]);
    store.delete(name);
    assert.equal(store.resolve(name), null);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('only one instance moves the legacy file, and a later change is not undone by it', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const legacy = join(dir, 'secrets.json');
    const file = join(dir, 'secrets');
    const old = Buffer.from('dlo').toString('base64');
    writeFileSync(legacy, JSON.stringify({ a: { origins: ['https://a.com'], sealed: old } }));
    const first = new SecretStore(file, keychain(), legacy);
    first.set('a', ['https://a.com'], 'new');
    const second = new SecretStore(file, keychain(), legacy);
    assert.equal(second.resolve('a'), 'new');
    first.delete('a');
    assert.equal(new SecretStore(file, keychain(), legacy).resolve('a'), null);
    assert.ok(!existsSync(legacy));
    assert.deepEqual(readdirSync(dir), ['secrets']);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a legacy entry never replaces one already in the folder', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const legacy = join(dir, 'secrets.json');
    const file = join(dir, 'secrets');
    new SecretStore(file, keychain()).set('a', ['https://a.com'], 'kept');
    writeFileSync(
      legacy,
      JSON.stringify({ a: { origins: ['https://a.com'], sealed: Buffer.from('dlo').toString('base64') } }),
    );
    assert.equal(new SecretStore(file, keychain(), legacy).resolve('a'), 'kept');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a malformed legacy file stops the open and stays where it was', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const legacy = join(dir, 'secrets.json');
    const file = join(dir, 'secrets');
    for (const content of ['{not json', JSON.stringify({ a: { origins: 'https://a.com', sealed: 'x' } })]) {
      writeFileSync(legacy, content);
      assert.throws(() => new SecretStore(file, keychain(), legacy));
      assert.equal(readFileSync(legacy, 'utf8'), content);
      assert.deepEqual(readdirSync(dir), ['secrets.json']);
    }
    writeFileSync(
      legacy,
      JSON.stringify({ a: { origins: ['https://a.com'], sealed: Buffer.from('v').toString('base64') } }),
    );
    assert.equal(new SecretStore(file, keychain(), legacy).resolve('a'), 'v');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a stale copy of the legacy file never brings back a secret deleted since', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const legacy = join(dir, 'secrets.json');
    const file = join(dir, 'secrets');
    const content = JSON.stringify({
      a: { origins: ['https://a.com'], sealed: Buffer.from('dlo').toString('base64') },
    });
    writeFileSync(legacy, content);
    const first = new SecretStore(file, keychain(), legacy);
    first.delete('a');
    assert.deepEqual(first.list(), []);
    // A slower instance read the legacy file before the first removed it, and opens only now.
    writeFileSync(legacy, content);
    const late = new SecretStore(file, keychain(), legacy);
    assert.equal(late.resolve('a'), null);
    assert.equal(first.resolve('a'), null);
    assert.deepEqual(readdirSync(dir), ['secrets']);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
