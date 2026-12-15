// Secrets the person saved for runs to type. Values are encrypted with the operating system's keychain through
// Electron's `safeStorage` and answer only serve's `secrets/resolve`: they are never sent to the panel, to a model or
// into a log. Signing in by hand in the pane stays the default, so the store is empty until the person adds one.

import { createHash, randomUUID } from 'node:crypto';
import { linkSync, mkdirSync, readdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

import type { SecretRef } from 'fastbrowse';

/** The part of Electron's `safeStorage` the store uses. */
export interface KeychainLike {
  isEncryptionAvailable(): boolean;
  encryptString(plain: string): Buffer;
  decryptString(encrypted: Buffer): string;
  /** Linux only: which store holds the key. `basic_text` keeps it in plain text, which protects nothing. */
  getSelectedStorageBackend?(): string;
}

interface Stored {
  /** The secret's name: the filename is only a digest of it, so a long name still fits. */
  name: string;
  origins: string[];
  /** The value, encrypted by the keychain, in base64. */
  sealed: string;
}

const fileOf = (name: string): string => `${createHash('sha256').update(name, 'utf8').digest('hex')}.json`;

function readStored(path: string): Stored | null {
  try {
    return JSON.parse(readFileSync(path, 'utf8')) as Stored;
  } catch (error) {
    // Gone between listing and reading is a secret deleted by another instance. One that cannot be read is not.
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw error;
  }
}

function writeAtomic(path: string, content: string): void {
  const staged = `${path}.${process.pid}.tmp`;
  writeFileSync(staged, content, { mode: 0o600 });
  renameSync(staged, path);
}

/** Writes `path` only when nothing is there yet: the file appears whole or not at all, and an existing one stays. */
function writeIfAbsent(path: string, content: string): void {
  const staged = `${path}.${randomUUID()}.tmp`;
  writeFileSync(staged, content, { mode: 0o600 });
  try {
    linkSync(staged, path);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error;
  } finally {
    unlinkSync(staged);
  }
}

/**
 * One file per secret in `dir`, read on every list and resolve, so app instances sharing the folder never overwrite
 * each other's secrets: a save touches only its own name. `legacyFile` is the single `secrets.json` older versions
 * kept; its entries move into the folder on open, never replacing one already there.
 */
export class SecretStore {
  readonly #dir: string;
  readonly #keychain: KeychainLike;

  constructor(dir: string, keychain: KeychainLike, legacyFile?: string) {
    this.#dir = dir;
    this.#keychain = keychain;
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    if (legacyFile !== undefined) this.#migrate(legacyFile);
  }

  #migrate(legacyFile: string): void {
    // Renaming claims the file for this instance alone: any other instance finds it gone and moves nothing, so a
    // stale legacy value never overwrites what another instance has since saved or deleted.
    const claimed = `${legacyFile}.${randomUUID()}.migrating`;
    try {
      renameSync(legacyFile, claimed);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') return;
      throw error;
    }
    const saved = JSON.parse(readFileSync(claimed, 'utf8')) as Record<string, { origins: string[]; sealed: string }>;
    for (const [name, entry] of Object.entries(saved)) {
      writeIfAbsent(join(this.#dir, fileOf(name)), JSON.stringify({ name, origins: entry.origins, sealed: entry.sealed }));
    }
    unlinkSync(claimed);
  }

  #entries(): Map<string, Stored> {
    const entries = new Map<string, Stored>();
    for (const file of readdirSync(this.#dir)) {
      if (!file.endsWith('.json')) continue;
      const entry = readStored(join(this.#dir, file));
      if (entry !== null) entries.set(entry.name, entry);
    }
    return entries;
  }

  list(): { name: string; origins: string[] }[] {
    return [...this.#entries()].map(([name, entry]) => ({ name, origins: entry.origins }));
  }

  /** What a run is told it may type: names and the origins each is for, never a value. */
  refs(): SecretRef[] {
    return this.list();
  }

  set(name: string, origins: string[], value: string): void {
    if (name.trim() === '') throw new Error('a secret needs a name');
    if (origins.length === 0) throw new Error('a secret needs the origin it may be typed on');
    if (!this.#keychain.isEncryptionAvailable()) throw new Error('this system has no keychain to keep a secret in');
    if (this.#keychain.getSelectedStorageBackend?.() === 'basic_text') {
      throw new Error('the system keyring is not available, so a secret would be saved unencrypted: not saved');
    }
    const sealed = this.#keychain.encryptString(value).toString('base64');
    writeAtomic(join(this.#dir, fileOf(name)), JSON.stringify({ name, origins, sealed }));
  }

  delete(name: string): void {
    try {
      unlinkSync(join(this.#dir, fileOf(name)));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    }
  }

  /** The value of `name` for serve's `secrets/resolve`, or null when none is saved. */
  resolve(name: string): string | null {
    const entry = readStored(join(this.#dir, fileOf(name)));
    return entry ? this.#keychain.decryptString(Buffer.from(entry.sealed, 'base64')) : null;
  }

}
