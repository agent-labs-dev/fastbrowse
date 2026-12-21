// Secrets the person saved for runs to type. Values are encrypted with the operating system's keychain through
// Electron's `safeStorage` and answer only serve's `secrets/resolve`: they are never sent to the panel, to a model or
// into a log. Signing in by hand in the pane stays the default, so the store is empty until the person adds one.

import { createHash, randomUUID } from 'node:crypto';
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join } from 'node:path';

import type { SecretRef } from '../protocol.ts';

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

/** The entries of the legacy `secrets.json`, checked whole before any of them is moved. */
function readLegacy(path: string): Stored[] | null {
  let text: string;
  try {
    text = readFileSync(path, 'utf8');
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw error;
  }
  const saved: unknown = JSON.parse(text);
  if (typeof saved !== 'object' || saved === null || Array.isArray(saved))
    throw new Error(`${path} is not a secrets file`);
  return Object.entries(saved).map(([name, entry]: [string, unknown]) => {
    const { origins, sealed } = (entry ?? {}) as Partial<Stored>;
    if (!Array.isArray(origins) || !origins.every(origin => typeof origin === 'string') || typeof sealed !== 'string') {
      throw new Error(`${path} holds a malformed secret ${JSON.stringify(name)}`);
    }
    return { name, origins, sealed };
  });
}

/** Marks a committed folder. The folder is never empty, so renaming a staged folder onto it always fails. */
const MARKER = '.store';

function sameOrigins(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((origin, i) => origin === b[i]);
}

/**
 * One file per secret in `dir`, read on every list and resolve, so app instances sharing the folder never overwrite
 * each other's secrets: a save touches only its own name. `legacyFile` is the single `secrets.json` older versions
 * kept; its entries go into the folder when the folder is created.
 */
export class SecretStore {
  readonly #dir: string;
  readonly #keychain: KeychainLike;

  constructor(dir: string, keychain: KeychainLike, legacyFile?: string) {
    this.#dir = dir;
    this.#keychain = keychain;
    this.#create(legacyFile);
  }

  /**
   * The folder appears in one rename, already holding the legacy entries, so no instance serves a save or delete
   * before the move is complete. Renaming onto a folder that holds anything fails, and a committed folder always holds
   * its marker, so a slower instance's stale copy of the legacy file never lands after a peer changed a secret. The
   * legacy file is removed only once the folder holds its entries: a crash before then leaves it for the next start.
   */
  #create(legacyFile: string | undefined): void {
    if (!this.#committed()) {
      const legacy = legacyFile === undefined ? null : readLegacy(legacyFile);
      const staging = `${this.#dir}.${randomUUID()}.staging`;
      mkdirSync(dirname(this.#dir), { recursive: true });
      try {
        mkdirSync(staging, { mode: 0o700 });
        writeFileSync(join(staging, MARKER), '', { mode: 0o600 });
        for (const entry of legacy ?? []) {
          writeFileSync(join(staging, fileOf(entry.name)), JSON.stringify(entry), { mode: 0o600 });
        }
        renameSync(staging, this.#dir);
      } catch (error) {
        // Another instance committed the folder first, with the same legacy entries.
        const code = (error as NodeJS.ErrnoException).code;
        if ((code !== 'ENOTEMPTY' && code !== 'EEXIST') || !this.#committed()) throw error;
      } finally {
        rmSync(staging, { recursive: true, force: true });
      }
    }
    if (legacyFile !== undefined) rmSync(legacyFile, { force: true });
  }

  #committed(): boolean {
    return existsSync(join(this.#dir, MARKER));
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

  /**
   * The value of `name` for serve's `secrets/resolve`, or null when none is saved. A run is told the origins it may
   * type each secret on when it starts; when `origins` is given and a peer instance has since rescoped the record,
   * the new value is not what the run was permitted, so it resolves to null.
   */
  resolve(name: string, origins?: readonly string[]): string | null {
    const entry = readStored(join(this.#dir, fileOf(name)));
    if (!entry) return null;
    if (origins !== undefined && !sameOrigins(entry.origins, origins)) return null;
    return this.#keychain.decryptString(Buffer.from(entry.sealed, 'base64'));
  }
}
