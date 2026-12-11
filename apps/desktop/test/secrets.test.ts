import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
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
  const file = join(dir, 'secrets.json');
  try {
    const store = new SecretStore(file, keychain());
    store.set('password', ['https://site.com'], 'hunter2');
    assert.ok(!readFileSync(file, 'utf8').includes('hunter2'));
    assert.equal(statSync(file).mode & 0o777, 0o600);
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
    const file = join(dir, 's.json');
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
