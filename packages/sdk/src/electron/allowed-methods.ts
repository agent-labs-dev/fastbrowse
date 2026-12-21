// The CDP methods the Electron relay passes on, copied from the extension's own allowlist when the SDK builds so the
// two cannot drift and an installed package carries the list inside its tarball.

import { readFileSync } from 'node:fs';

/**
 * The CDP methods the relay allows, read from the packaged `allowed-methods.json`. Returns a fresh set on every call
 * so callers cannot mutate a shared allowlist.
 */
export function allowedMethods(): ReadonlySet<string> {
  const raw: unknown = JSON.parse(readFileSync(new URL('./allowed-methods.json', import.meta.url), 'utf8'));
  if (!Array.isArray(raw) || !raw.every(item => typeof item === 'string')) {
    throw new Error('allowed-methods.json must hold a list of CDP method names');
  }
  return new Set(raw);
}
