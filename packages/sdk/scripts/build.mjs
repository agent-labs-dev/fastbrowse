// Compile the SDK and copy the extension's CDP method allowlist beside the Electron relay so the packaged tarball
// ships one self-contained copy that stays locked to the Rust core's list.

import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const sdk = join(dirname(fileURLToPath(import.meta.url)), '..');
const dist = join(sdk, 'dist');
const tsc = [join(sdk, 'node_modules/typescript/bin/tsc'), join(sdk, '../../node_modules/typescript/bin/tsc')].find(
  existsSync,
);
if (!tsc) throw new Error('typescript compiler not found; run npm ci at the repository root');

rmSync(dist, { recursive: true, force: true });
execFileSync(process.execPath, [tsc, '-p', 'tsconfig.build.json'], {
  cwd: sdk,
  stdio: 'inherit',
});

const electronDist = join(dist, 'electron');
mkdirSync(electronDist, { recursive: true });
cpSync(
  join(sdk, '../../crates/fastbrowse-browser/extension/allowed-methods.json'),
  join(electronDist, 'allowed-methods.json'),
);
