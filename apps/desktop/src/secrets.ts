// Secrets the person saved for runs to type. Values are encrypted with the operating system's keychain through
// Electron's `safeStorage` and answer only serve's `secrets/resolve`: they are never sent to the panel, to a model or
// into a log. Signing in by hand in the pane stays the default, so the store is empty until the person adds one.

import { mkdirSync, readFileSync, renameSync, writeFileSync } from 'node:fs';
import { dirname } from 'node:path';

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
  origins: string[];
  /** The value, encrypted by the keychain, in base64. */
  sealed: string;
}

export class SecretStore {
  readonly #file: string;
  readonly #keychain: KeychainLike;
  readonly #entries = new Map<string, Stored>();

  constructor(file: string, keychain: KeychainLike) {
    this.#file = file;
    this.#keychain = keychain;
    try {
      const saved = JSON.parse(readFileSync(file, 'utf8')) as Record<string, Stored>;
      for (const [name, entry] of Object.entries(saved)) this.#entries.set(name, entry);
    } catch (error) {
      // No file is an empty store. One that cannot be read is not: it is left alone for the person to see.
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
    }
  }

  list(): { name: string; origins: string[] }[] {
    return [...this.#entries].map(([name, entry]) => ({ name, origins: entry.origins }));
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
    this.#entries.set(name, { origins, sealed });
    this.#save();
  }

  delete(name: string): void {
    if (this.#entries.delete(name)) this.#save();
  }

  /** The value of `name` for serve's `secrets/resolve`, or null when none is saved. */
  resolve(name: string): string | null {
    const entry = this.#entries.get(name);
    return entry ? this.#keychain.decryptString(Buffer.from(entry.sealed, 'base64')) : null;
  }

  #save(): void {
    mkdirSync(dirname(this.#file), { recursive: true, mode: 0o700 });
    const staged = `${this.#file}.${process.pid}`;
    writeFileSync(staged, JSON.stringify(Object.fromEntries(this.#entries)), { mode: 0o600 });
    renameSync(staged, this.#file);
  }
}
