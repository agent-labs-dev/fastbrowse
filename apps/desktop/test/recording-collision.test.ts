import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import type { RunResult } from 'fastbrowse';

import { RunHistory } from '../src/history.ts';
import { RunController } from '../src/runs.ts';
import { SecretStore } from '../src/secrets.ts';

test('app instances starting in the same millisecond preserve each recording', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'fb-recording-collision-'));
  try {
    const file = join(dir, 'runs.json');
    const secrets = new SecretStore(join(dir, 'secrets.json'), {
      isEncryptionAvailable: () => true,
      encryptString: plain => Buffer.from(plain),
      decryptString: sealed => sealed.toString(),
    });
    const controllers = ['first', 'second'].map(
      () =>
        new RunController({
          client: async () => ({
            run: async (task, options) => {
              assert.ok(options.record);
              // The core replaces the destination with its finished video, even when it already exists.
              writeFileSync(options.record, task);
              return {
                status: 'complete',
                answer: null,
                error: null,
                retryable: false,
                steps: [],
                cost: { lines: [] },
                recordings: [options.record],
              } as unknown as RunResult;
            },
          }),
          dropClient: () => {},
          secrets,
          history: new RunHistory(file),
          recordingsDir: join(dir, 'recordings'),
          now: () => 1000,
          browserLabel: 'Fastbrowse App',
          useProfile: () => {},
          emit: () => {},
        }),
    );
    await Promise.all(
      controllers.map((controller, index) =>
        controller.start({
          task: index === 0 ? 'first' : 'second',
          profile: `profile-${index}`,
          authorizeIrreversible: false,
          record: true,
        }),
      ),
    );
    const records = new RunHistory(file).list();
    assert.equal(records.length, 2);
    for (const record of records) {
      assert.equal(
        readFileSync(record.recordings[0]!, 'utf8'),
        record.task,
        'opening a past recording must show that run, even when another run shared its start time',
      );
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
