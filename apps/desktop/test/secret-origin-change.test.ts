import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import type { RunResult } from 'fastbrowse';

import { RunHistory } from '../src/history.ts';
import { RunController } from '../src/runs.ts';
import { SecretStore } from '../src/secrets.ts';

test('a running instance never resolves a replacement credential for its previous origin', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'fb-secret-origin-'));
  try {
    const keychain = {
      isEncryptionAvailable: () => true,
      encryptString: (plain: string) => Buffer.from(plain),
      decryptString: (sealed: Buffer) => sealed.toString(),
    };
    const secrets = new SecretStore(join(dir, 'secrets'), keychain);
    const peer = new SecretStore(join(dir, 'secrets'), keychain);
    secrets.set('password', ['https://old.example'], 'old-password');
    let before: string | null | undefined;
    let after: string | null | undefined;
    const controller = new RunController({
      client: async () => ({
        run: async (_task, options) => {
          assert.deepEqual(options.secrets?.refs, [{ name: 'password', origins: ['https://old.example'] }]);
          before = await options.secrets!.resolve('password', 'https://old.example');
          peer.set('password', ['https://new.example'], 'new-site-password');
          after = await options.secrets!.resolve('password', 'https://old.example');
          return {
            status: 'complete',
            answer: null,
            error: null,
            retryable: false,
            steps: [],
            cost: { lines: [] },
            recordings: [],
          } as unknown as RunResult;
        },
      }),
      dropClient: () => {},
      secrets,
      history: new RunHistory(join(dir, 'runs.json')),
      recordingsDir: join(dir, 'recordings'),
      browserLabel: 'Fastbrowse App',
      useProfile: () => {},
      emit: () => {},
    });
    await controller.start({ task: 'sign in', profile: 'work', authorizeIrreversible: false, record: false });
    assert.equal(before, 'old-password');
    assert.equal(after, null, 'the new credential must never be typed on the old origin');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
