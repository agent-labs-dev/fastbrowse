// The relay's socket: where the core's extension shim finds an Electron host. It writes a host record next to a
// private socket, as the extension's native host does, and speaks the shim's JSON lines on every connection.

import { mkdirSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { chmod } from 'node:fs/promises';
import { createServer, type Server, type Socket } from 'node:net';
import { join } from 'node:path';

import { RELAY_PROTOCOL, type Relay } from './relay.ts';

export interface HostIdentity {
  browserId: string;
  label: string;
  browser: string;
  version: string;
}

export interface HostOptions {
  /** Partition to bind to each incoming connection. Defaults to the relay's current profile partition. */
  partition?: string | (() => string);
}

/** Where a host listens: a Unix socket in the host directory, or a named pipe on Windows. */
export function socketPath(dir: string, browserId: string, platform: NodeJS.Platform = process.platform): string {
  return platform === 'win32' ? `\\\\.\\pipe\\fastbrowse-${browserId}` : join(dir, `${browserId}.sock`);
}

/** Split a byte stream into the lines of JSON the shim sends. A line that is not JSON is not a message. */
export class Lines {
  #pending = '';
  readonly #onMessage: (message: unknown) => void;

  constructor(onMessage: (message: unknown) => void) {
    this.#onMessage = onMessage;
  }

  push(chunk: string): void {
    this.#pending += chunk;
    for (let end = this.#pending.indexOf('\n'); end >= 0; end = this.#pending.indexOf('\n')) {
      const line = this.#pending.slice(0, end);
      this.#pending = this.#pending.slice(end + 1);
      let message: unknown;
      try {
        message = JSON.parse(line);
      } catch {
        continue;
      }
      this.#onMessage(message);
    }
  }
}

export interface Host {
  socket: string;
  /** Stop listening, drop every run's connection, and remove the record and the socket. */
  stop(): Promise<void>;
}

/**
 * Listen for runs in `dir`, which must be private to this user, and serve each connection from `relay`. The record is
 * written to a dot file and renamed into place once the socket listens, so a scan never reads half of one.
 */
export async function startHost(
  dir: string,
  identity: HostIdentity,
  relay: Relay,
  options?: HostOptions,
): Promise<Host> {
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const socket = socketPath(dir, identity.browserId);
  const record = join(dir, `${identity.browserId}.json`);
  const connections = new Set<Socket>();
  const server: Server = createServer(connection => {
    connections.add(connection);
    connection.setEncoding('utf8');
    const send = (message: Record<string, unknown>) => {
      if (!connection.destroyed) connection.write(`${JSON.stringify(message)}\n`);
    };
    const partition = typeof options?.partition === 'function' ? options.partition() : options?.partition;
    const run = partition === undefined ? relay.connect(send) : relay.connect(send, { partition });
    const lines = new Lines(message => void run.receive(message));
    connection.on('data', (chunk: string) => lines.push(chunk));
    connection.on('close', () => {
      connections.delete(connection);
      run.close();
    });
    // A run that vanishes mid-write is the same as one that closed.
    connection.on('error', () => {});
  });
  await new Promise<void>((resolve, reject) => {
    server.once('error', reject);
    server.listen(socket, resolve);
  });
  if (process.platform !== 'win32') await chmod(socket, 0o600);
  const staged = join(dir, `.${identity.browserId}.json.${process.pid}`);
  writeFileSync(staged, JSON.stringify({ ...identity, protocol: RELAY_PROTOCOL, pid: process.pid, socket }));
  renameSync(staged, record);
  return {
    socket,
    async stop() {
      rmSync(record, { force: true });
      for (const connection of connections) connection.destroy();
      await new Promise<void>(resolve => server.close(() => resolve()));
      rmSync(socket, { force: true });
    },
  };
}
