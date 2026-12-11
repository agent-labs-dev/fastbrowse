import assert from 'node:assert/strict';
import { test } from 'node:test';

import { HEADER_HEIGHT, PANEL_WIDTH, paneBounds } from '../src/layout.ts';

test('the pane fills what the header and run panel leave, and never goes negative', () => {
  assert.deepEqual(paneBounds(1360, 840), {
    x: 0,
    y: HEADER_HEIGHT,
    width: 1360 - PANEL_WIDTH,
    height: 840 - HEADER_HEIGHT,
  });
  assert.deepEqual(paneBounds(100, 10), { x: 0, y: HEADER_HEIGHT, width: 0, height: 0 });
});
