import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { RunHistory } from 'fastbrowse/electron';

test('separate app processes preserve every run when their writes overlap', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'fbhist-writers-'));
  const file = join(dir, 'runs.json');
  const writers = 4;
  const runsPerWriter = 50;
  const source = `
    import { RunHistory, entryOf } from ${JSON.stringify(new URL('../../dist/electron/index.js', import.meta.url).href)};
    const history = new RunHistory(process.argv[1]);
    process.send('ready');
    process.once('message', () => {
      for (let i = 0; i < ${runsPerWriter}; i++) {
        history.add(entryOf(process.pid + ':' + i, 'default', i, i + 1,
          { status: 'complete', message: null, retryable: false }, null));
      }
      process.disconnect();
    });
  `;
  const children = Array.from({ length: writers }, () =>
    spawn(process.execPath, ['--input-type=module', '--eval', source, file], {
      stdio: ['ignore', 'ignore', 'pipe', 'ipc'],
    }),
  );
  const completed = children.map(async child => {
    let stderr = '';
    child.stderr?.on('data', chunk => {
      stderr += chunk;
    });
    const [code] = await once(child, 'exit');
    assert.equal(code, 0, stderr);
  });
  try {
    await Promise.all(children.map(child => once(child, 'message')));
    for (const child of children) child.send('start');
    await Promise.all(completed);
    const records = new RunHistory(file).list();
    assert.equal(records.length, writers * runsPerWriter, 'every completed run must survive on disk');
    assert.equal(new Set(records.map(record => record.task)).size, writers * runsPerWriter);
  } finally {
    for (const child of children) child.kill();
    rmSync(dir, { recursive: true, force: true });
  }
});
