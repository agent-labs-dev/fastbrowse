// Compile the app and put beside it what it loads: the panel's page, its styles and fonts, and the CDP methods the relay
// passes on, which are the extension's own list so the two cannot drift.

import { execFileSync } from 'node:child_process';
import { cpSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const app = join(dirname(fileURLToPath(import.meta.url)), '..');
const dist = join(app, 'dist');
rmSync(dist, { recursive: true, force: true });
execFileSync(process.execPath, [join(app, 'node_modules/typescript/bin/tsc'), '-p', 'tsconfig.build.json'], {
  cwd: app,
  stdio: 'inherit',
});
for (const file of ['index.html', 'styles.css', 'assets'])
  cpSync(join(app, 'src', file), join(dist, file), { recursive: true });
cpSync(join(app, '../../crates/fastbrowse-browser/extension/allowed-methods.json'), join(dist, 'allowed-methods.json'));
