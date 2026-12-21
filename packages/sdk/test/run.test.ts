import assert from 'node:assert/strict';
import { test } from 'node:test';

import {
  type BrowserEvent,
  type BrowserWarningEvent,
  type ImagesHeldEvent,
  Fastbrowse,
  FastbrowseError,
  liveViewerUrl,
  ProcessExitedError,
  RpcError,
  type RunOptions,
  type RunResult,
  type StartOptions,
  type Status,
  type StepEvent,
} from '../src/index.ts';
import { processOnly, scriptedRun } from './server.ts';

// The codes `ErrorCode` gives them in `src/fastbrowse/protocol.py`.
const INVALID_PARAMS = -32602;
const BUSY = -32001;
const CONFIGURATION = -32003;

// A browser the caller already runs, which is the one choice a run is not refused for on a machine with no
// Chrome and no cloud key. Nothing connects to it: the scripted runs open no browser.
const ownBrowser = { cdpUrl: 'ws://127.0.0.1:9222/devtools/browser/none' };

async function withServer<T>(options: StartOptions, use: (fb: Fastbrowse) => Promise<T>): Promise<T> {
  const fb = await Fastbrowse.start(options);
  try {
    return await use(fb);
  } finally {
    await fb.close();
  }
}

function withResolvers(): { promise: Promise<void>; resolve: () => void } {
  let resolve = () => {};
  const promise = new Promise<void>(settle => {
    resolve = settle;
  });
  return { promise, resolve };
}

interface Echo {
  params: Record<string, unknown>;
  attachments: number[][];
}

/** What the server was sent for a run with these options: the params of the `run` request, as written. */
async function sent(fb: Fastbrowse, options: RunOptions): Promise<Record<string, unknown>> {
  const result = await fb.run('Add the kettle to the cart', options);
  const { run_id: runId, ...params } = (result.data as Echo).params;
  assert.equal(typeof runId, 'string');
  return params;
}

test('run resolves with the result of the run', async () => {
  await withServer(scriptedRun('echo'), async fb => {
    const result: RunResult = await fb.run('Add the kettle to the cart', ownBrowser);
    const status: Status = result.status;
    assert.equal(status, 'complete');
    assert.equal(result.answer, 'Add the kettle to the cart');
    assert.deepEqual(result.steps, []);
  });
});

test('each option reaches the server under its wire name with its value intact', async () => {
  await withServer(scriptedRun('echo'), async fb => {
    const onLocalChrome = await sent(fb, {
      start: 'https://shop.example/',
      inputs: { size: 'large', deliveryNote: 'Leave it with a neighbour' },
      limits: { maxSteps: 5, maxJevCalls: 7, maxLlmCalls: 3, maxDollars: 0.5, maxSeconds: 30 },
      authorization: { irreversibleActions: true },
      downloads: '/tmp/fastbrowse-downloads',
      record: '/tmp/fastbrowse-downloads/run.mp4',
      cursor: true,
      local: true,
      launch: true,
      chrome: { binary: process.execPath, headed: true, profile: '/tmp/fastbrowse-profile' },
      viewport: [1280, 720],
    });
    assert.deepEqual(onLocalChrome, {
      task: 'Add the kettle to the cart',
      start: 'https://shop.example/',
      inputs: { size: 'large', deliveryNote: 'Leave it with a neighbour' },
      limits: { max_steps: 5, max_jev_calls: 7, max_llm_calls: 3, max_dollars: 0.5, max_seconds: 30 },
      authorization: { irreversible_actions: true },
      downloads: '/tmp/fastbrowse-downloads',
      record: '/tmp/fastbrowse-downloads/run.mp4',
      cursor: true,
      local: true,
      launch: true,
      chrome: { binary: process.execPath, headed: true, profile: '/tmp/fastbrowse-profile' },
      viewport: [1280, 720],
    });

    const attached = await sent(fb, { ...ownBrowser, attach: true, targetMatch: 'Checkout' });
    assert.deepEqual(attached, {
      task: 'Add the kettle to the cart',
      cdp_url: ownBrowser.cdpUrl,
      attach: true,
      target_match: 'Checkout',
    });

    assert.deepEqual(await sent(fb, { cdpPort: 9222 }), { task: 'Add the kettle to the cart', cdp_port: 9222 });

    const extension = '0f4c7a52-3b1e-4d8a-9c6f-2e5b8d1a7c30';
    const policy = '11111111-2222-4333-8444-555555555555';
    assert.deepEqual(
      await sent(fb, {
        cloudProfile: 'signed-in',
        proxyCountry: 'de',
        cloudExtensions: [extension],
        cloudTimeoutMinutes: 60,
        cloudRegion: 'eu',
        cloudAllowResizing: true,
        cloudNetworkPolicyId: policy,
        cloudSolveCaptchas: false,
        cloudPdfRendererEnabled: false,
        cloudMetadata: { env: 'staging' },
        browser: true,
      }),
      {
        task: 'Add the kettle to the cart',
        cloud_profile: 'signed-in',
        proxy_country: 'de',
        cloud_extensions: [extension],
        cloud_timeout_minutes: 60,
        cloud_region: 'eu',
        cloud_allow_resizing: true,
        cloud_network_policy_id: policy,
        cloud_solve_captchas: false,
        cloud_pdf_renderer_enabled: false,
        cloud_metadata: { env: 'staging' },
        browser: true,
      },
    );

    assert.deepEqual(await sent(fb, { cloudNoProxy: true }), {
      task: 'Add the kettle to the cart',
      cloud_no_proxy: true,
    });

    assert.deepEqual(await sent(fb, { fetch: true, allowedOrigins: ['https://shop.example'] }), {
      task: 'Add the kettle to the cart',
      fetch: true,
      allowed_origins: ['https://shop.example'],
    });
  });
});

test('liveViewerUrl preserves the fragment byte-for-byte and replaces duplicate query params', () => {
  const raw =
    'https://live.browser-use.com/view?keep=1&readOnly=false&ui=true#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3Da%2Bb';
  const preview = liveViewerUrl(raw, { readOnly: true, ui: false });
  assert.equal(
    preview,
    'https://live.browser-use.com/view?keep=1&readOnly=true&ui=false#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3Da%2Bb',
  );
  const fitted = liveViewerUrl(preview, { fit: true, stats: true });
  assert.equal(
    fitted,
    'https://live.browser-use.com/view?keep=1&ui=false&fit=1&stats=true#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3Da%2Bb',
  );
  const bare = 'https://live.browser-use.com/#wss=wss://x?token=t';
  assert.equal(liveViewerUrl(bare), bare);
  const encoded =
    'https://live.browser-use.com/view?keep=a%20b&read%4Fnly=false&u%69=true&f%69t=0&st%61ts=false#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3D1';
  assert.equal(
    liveViewerUrl(encoded, { readOnly: true, ui: false, fit: true, stats: true }),
    'https://live.browser-use.com/view?keep=a%20b&readOnly=true&ui=false&fit=1&stats=true#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3D1',
  );
});

test('the server refuses fetch and browser together, so both reach it', async () => {
  await withServer(scriptedRun('echo'), async fb => {
    await assert.rejects(fb.run('Add the kettle to the cart', { fetch: true, browser: true }), (error: unknown) => {
      assert.ok(error instanceof RpcError);
      assert.equal(error.code, INVALID_PARAMS);
      assert.match(error.message, /fetch never starts a browser and browser always does/);
      return true;
    });
  });
});

test('cloud browser defaults given to start reach every run, and a per-run null takes them out', async () => {
  const defaults = { cloudExtensions: ['0f4c7a52-3b1e-4d8a-9c6f-2e5b8d1a7c30'], cloudTimeoutMinutes: 90 };
  await withServer({ ...scriptedRun('echo'), ...defaults }, async fb => {
    assert.deepEqual(await sent(fb, {}), {
      task: 'Add the kettle to the cart',
      cloud_extensions: defaults.cloudExtensions,
      cloud_timeout_minutes: 90,
    });
    assert.deepEqual(await sent(fb, { cloudTimeoutMinutes: 30 }), {
      task: 'Add the kettle to the cart',
      cloud_extensions: defaults.cloudExtensions,
      cloud_timeout_minutes: 30,
    });
    // An attached browser is refused beside cloud extensions, so the null is what lets this run attach.
    assert.deepEqual(await sent(fb, { ...ownBrowser, cloudExtensions: null, cloudTimeoutMinutes: null }), {
      task: 'Add the kettle to the cart',
      cdp_url: ownBrowser.cdpUrl,
    });
  });
});

test('browser defaults given to start are part of every run, and a per-run option wins', async () => {
  const defaults = { launch: true, chrome: { binary: process.execPath }, viewport: [800, 600] as [number, number] };
  await withServer({ ...scriptedRun('echo'), ...defaults }, async fb => {
    assert.deepEqual(await sent(fb, {}), {
      task: 'Add the kettle to the cart',
      launch: true,
      chrome: { binary: process.execPath },
      viewport: [800, 600],
    });
    assert.deepEqual(await sent(fb, { viewport: [1024, 768], start: 'https://shop.example/' }), {
      task: 'Add the kettle to the cart',
      start: 'https://shop.example/',
      launch: true,
      chrome: { binary: process.execPath },
      viewport: [1024, 768],
    });
  });
});

test('a per-run option left undefined leaves the default from start in place', async () => {
  await withServer({ ...scriptedRun('echo'), cdpPort: 9222 }, async fb => {
    // What a caller without `exactOptionalPropertyTypes` can write, and what `{ cdpPort: maybePort }` comes to.
    const options = { cdpPort: undefined as unknown as number };
    assert.deepEqual(await sent(fb, options), { task: 'Add the kettle to the cart', cdp_port: 9222 });
  });
});

test('a per-run null takes a default from start out of that run, and the next run has it again', async () => {
  const defaults = { cdpPort: 9222, attach: true, targetMatch: 'Checkout' };
  await withServer({ ...scriptedRun('echo'), ...defaults }, async fb => {
    // The server refuses `cdp_port` beside `cdp_url`, so without the null this run could not name its own browser.
    assert.deepEqual(await sent(fb, { cdpPort: null, attach: null, ...ownBrowser }), {
      task: 'Add the kettle to the cart',
      cdp_url: ownBrowser.cdpUrl,
      target_match: 'Checkout',
    });
    assert.deepEqual(await sent(fb, {}), {
      task: 'Add the kettle to the cart',
      cdp_port: 9222,
      attach: true,
      target_match: 'Checkout',
    });
  });
});

test('a null for an option start gave no default for sends nothing', async () => {
  await withServer(scriptedRun('echo'), async fb => {
    const params = await sent(fb, { ...ownBrowser, chrome: null, proxyCountry: null });
    assert.deepEqual(params, { task: 'Add the kettle to the cart', cdp_url: ownBrowser.cdpUrl });
  });
});

test('an attachment passed as bytes arrives intact', async () => {
  // Every byte value, so one the encoding mangles is one the run would not get back.
  const content = Uint8Array.from({ length: 256 }, (_, byte) => byte);
  await withServer(scriptedRun('echo'), async fb => {
    const result = await fb.run('Upload the scan', {
      ...ownBrowser,
      attachments: [{ name: 'scan.bin', mimeType: 'application/octet-stream', content }],
    });
    const { params, attachments } = result.data as Echo;
    assert.deepEqual(attachments, [Array.from(content)]);
    const [attachment] = params.attachments as Record<string, unknown>[];
    assert.equal(attachment?.name, 'scan.bin');
    assert.equal(attachment?.mime_type, 'application/octet-stream');
  });
});

test('onEvent receives the browser event and every step event, in order and before run resolves', async () => {
  await withServer(scriptedRun('three_events'), async fb => {
    const events: (StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent)[] = [];
    await fb.run('Add the kettle to the cart', { ...ownBrowser, onEvent: event => events.push(event) });
    assert.deepEqual(
      events.map(event =>
        event.type === 'browser' ? event.live_url : event.type === 'step' ? event.step.index : undefined,
      ),
      ['https://live.example/1', 0, 1],
    );
  });
});

test('a run that ends in a failing status resolves with its result', async () => {
  await withServer(scriptedRun('needs_login'), async fb => {
    const result = await fb.run('Read my orders', ownBrowser);
    assert.equal(result.status, 'needs_login');
    assert.equal(result.error, 'the site asked for a password');
  });
});

test('a missing key rejects with the configuration error code', async () => {
  const server = scriptedRun('echo');
  await withServer({ ...server, env: { ...server.env, BROWSER_USE_API_KEY: '' } }, async fb => {
    await assert.rejects(fb.run('Add the kettle to the cart'), (error: unknown) => {
      assert.ok(error instanceof RpcError);
      assert.equal(error.code, CONFIGURATION);
      assert.match(error.message, /BROWSER_USE_API_KEY/);
      return true;
    });
  });
});

test('a bad option rejects with the invalid params error code, and the next run goes ahead', async () => {
  await withServer(scriptedRun('echo'), async fb => {
    await assert.rejects(fb.run('Add the kettle to the cart', { limits: { maxSteps: 0 } }), (error: unknown) => {
      assert.ok(error instanceof RpcError);
      assert.equal(error.code, INVALID_PARAMS);
      assert.match(error.message, /max_steps/);
      return true;
    });
    assert.equal((await fb.run('Add the kettle to the cart', ownBrowser)).status, 'complete');
  });
});

test('a second run while one is active rejects with the busy error, and hears nothing of the first', async () => {
  const fb = await Fastbrowse.start(scriptedRun('never_ends'));
  const { promise: started, resolve: onEvent } = withResolvers();
  const firstEnded = assert.rejects(fb.run('Wait for the sale to open', { ...ownBrowser, onEvent }), FastbrowseError);
  await started;

  const heardBySecond: unknown[] = [];
  const second = fb.run('Add the kettle to the cart', { ...ownBrowser, onEvent: event => heardBySecond.push(event) });
  await assert.rejects(second, (error: unknown) => {
    assert.ok(error instanceof RpcError);
    assert.equal(error.code, BUSY);
    return true;
  });
  assert.deepEqual(heardBySecond, []);

  await fb.close();
  await firstEnded;
});

test('a server that exits mid-run rejects the run with its exit code', { skip: processOnly }, async () => {
  const fb = await Fastbrowse.start(scriptedRun('exits'));
  await assert.rejects(fb.run('Add the kettle to the cart', ownBrowser), (error: unknown) => {
    assert.ok(error instanceof ProcessExitedError);
    assert.equal(error.exitCode, 7);
    assert.equal(error.signal, null);
    assert.match(error.message, /exited with code 7/);
    return true;
  });
  // The process is gone, so a later run has the same answer and does not wait on anything.
  await assert.rejects(fb.run('Add the kettle to the cart', ownBrowser), ProcessExitedError);
  await fb.close();
});

test('a server that is killed mid-run rejects the run with the signal', { skip: processOnly }, async () => {
  const fb = await Fastbrowse.start(scriptedRun('killed'));
  await assert.rejects(fb.run('Add the kettle to the cart', ownBrowser), (error: unknown) => {
    assert.ok(error instanceof ProcessExitedError);
    assert.equal(error.exitCode, null);
    assert.equal(error.signal, 'SIGKILL');
    assert.match(error.message, /killed by SIGKILL/);
    return true;
  });
  await fb.close();
});
