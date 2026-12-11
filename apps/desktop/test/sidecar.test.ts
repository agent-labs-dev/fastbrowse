import assert from 'node:assert/strict';
import { test } from 'node:test';

import { startOptions } from '../src/sidecar.ts';

test('the sidecar is the fastbrowse on PATH unless FASTBROWSE_BINARY names another', () => {
  assert.equal(startOptions({}, '/h').binaryPath, 'fastbrowse');
  assert.equal(startOptions({ FASTBROWSE_BINARY: '' }, '/h').binaryPath, 'fastbrowse');
  assert.equal(startOptions({ FASTBROWSE_BINARY: '/opt/fb' }, '/h').binaryPath, '/opt/fb');
  assert.equal(startOptions({}, '/h').env?.FASTBROWSE_EXTENSION_DIR, '/h');
});
