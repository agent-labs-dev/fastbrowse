import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const made: string[] = [];
// node:test runs each file in its own process, so this runs once the file's tests and the servers they started are done.
process.on('exit', () => {
  for (const directory of made) rmSync(directory, { recursive: true, force: true });
});

/** A new temporary directory, removed when this process exits. */
export function scratch(): string {
  const directory = mkdtempSync(join(tmpdir(), 'fastbrowse-sdk-'));
  made.push(directory);
  return directory;
}
