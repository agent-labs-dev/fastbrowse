// Compile the app and put beside it what the unbundled renderer loads: the panel's page, styles, fonts, and the
// browser-safe `fastbrowse/electron/panel` reducer resolved from the installed SDK.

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
cpSync(fileURLToPath(import.meta.resolve('fastbrowse/electron/panel')), join(dist, 'panel.js'));
