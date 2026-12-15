import assert from 'node:assert/strict';
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { type KeychainLike, SecretStore } from '../src/secrets.ts';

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

test('two stores on one folder keep each other\'s secrets', () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbs-'));
  try {
    const file = join(dir, 'secrets');
    const first = new SecretStore(file, keychain());
    const second = new SecretStore(file, keychain());
    first.set('one', ['https://a.com'], 'v1');
    second.set('two', ['https://b.com'], 'v2');
    assert.deepEqual(first.list().map(entry => entry.name).sort(), ['one', 'two']);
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
