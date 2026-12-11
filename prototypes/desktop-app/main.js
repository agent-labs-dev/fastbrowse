// Throwaway spike for fastbrowse#1683. This process plays two parts:
//  1. the Chrome extension + native host of the extension backend: it listens on the per-user host socket, writes a
//     HostRecord and serves the relay protocol (crates/fastbrowse-browser/src/extension/protocol.rs, PROTOCOL 1) by
//     mapping it onto WebContentsViews and webContents.debugger. Port of extension/background.js.
//  2. a `fastbrowse serve` client that starts runs against that host and draws run/event in the side panel.
const { app, BrowserWindow, WebContentsView, ipcMain, session } = require('electron');
const net = require('net');
const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');

const PROTOCOL = 1;
const HOST_DIR = process.env.FASTBROWSE_EXTENSION_DIR;
const FASTBROWSE = process.env.FASTBROWSE_BIN || 'fastbrowse';
const PARTITION = 'persist:fastbrowse-default';
const PANEL = 380;
const TOP = 80;
const allowed = new Set(JSON.parse(fs.readFileSync(path.join(__dirname, 'allowed-methods.json'), 'utf8')));
const T0 = Date.now();
const log = (...a) => console.log(`[app +${((Date.now() - T0) / 1000).toFixed(2)}s]`, ...a);

if (!HOST_DIR) throw new Error('set FASTBROWSE_EXTENSION_DIR to a private directory');
if (process.env.FB_USER_DATA) app.setPath('userData', process.env.FB_USER_DATA);
if (process.env.FB_NO_SHM) app.commandLine.appendSwitch('disable-dev-shm-usage');
app.commandLine.appendSwitch('no-sandbox'); // Xvfb container: no setuid sandbox helper

let win = null;
let nextTab = 1;
/** tabId -> { view, conn, adopted } */
const tabs = new Map();
/** conn -> { conn, tabs:Set, sock } */
const runs = new Map();
const fetchParams = new Map();
let visible = null;
let nextConn = 0;
const send = (sock, msg) => sock.write(JSON.stringify(msg) + '\n');
const ui = (ch, data) => win && !win.isDestroyed() && win.webContents.send(ch, data);

function layout() {
  if (!win) return;
  const [w, h] = win.getContentSize();
  for (const [id, t] of tabs) {
    t.view.setBounds(id === visible ? { x: 0, y: TOP, width: w - PANEL, height: h - TOP } : { x: 0, y: 0, width: 0, height: 0 });
  }
}

function show(tabId) {
  visible = tabId;
  layout();
}

function summary(id) {
  const t = tabs.get(id);
  const wc = t.view.webContents;
  return { tabId: id, url: wc.getURL(), title: wc.getTitle(), openerTabId: t.opener };
}

const owner = id => tabs.get(id)?.conn;

async function createTab(conn, { url, opener, background }) {
  const run = runs.get(conn);
  const id = nextTab++;
  const view = new WebContentsView({ webPreferences: { partition: PARTITION, sandbox: true, contextIsolation: true } });
  const wc = view.webContents;
  tabs.set(id, { view, conn, opener, adopted: false });
  run.tabs.add(id);
  win.contentView.addChildView(view);
  if (!background || visible === null) show(id);
  else layout();
  // A view that never loaded has no renderer, and every renderer-side command (Page.enable, Runtime.enable) waits for
  // one forever: load about:blank first, as Chrome's new tab already has one.
  await wc.loadURL('about:blank');
  wc.debugger.attach('1.3');
  wc.debugger.on('message', (_e, method, params, sessionId) => {
    const c = owner(id);
    if (c === undefined) return;
    send(runs.get(c).sock, { conn: c, event: 'cdp', tabId: id, sessionId: sessionId || undefined, method, params });
  });
  wc.debugger.on('detach', (_e, reason) => {
    const c = owner(id);
    if (c !== undefined && runs.get(c)) send(runs.get(c).sock, { conn: c, event: 'detached', tabId: id, reason });
  });
  const changed = () => {
    const c = owner(id);
    if (c === undefined || !runs.get(c)) return;
    send(runs.get(c).sock, { conn: c, event: 'tabUpdated', tabId: id, url: wc.getURL(), title: wc.getTitle() });
    if (id === visible) ui('url', wc.getURL());
  };
  wc.on('render-process-gone', (_e, d) => log(`tab ${id} renderer gone`, JSON.stringify(d)));
  wc.on('did-start-navigation', (_e, u, inPlace, main) => main && log(`tab ${id} navigating`, u));
  wc.on('did-navigate', changed);
  wc.on('did-navigate-in-page', changed);
  wc.on('page-title-updated', changed);
  // A page that opens a window: the app makes the tab itself, since a WebContents cannot adopt a native popup. The
  // extension attaches it before the run hears of it and copies Fetch.enable, and so does this.
  wc.setWindowOpenHandler(({ url: target }) => {
    createPopup(conn, id, target).catch(e => log('popup failed', e.message));
    return { action: 'deny' };
  });
  if (url && url !== 'about:blank') wc.loadURL(url).catch(() => {});
  return id;
}

async function createPopup(conn, openerId, url) {
  const run = runs.get(conn);
  if (!run) return;
  const id = await createTab(conn, { url: 'about:blank', opener: openerId });
  const fetch = fetchParams.get(openerId);
  if (fetch) {
    await tabs.get(id).view.webContents.debugger.sendCommand('Fetch.enable', fetch);
    fetchParams.set(id, fetch);
  }
  send(run.sock, { conn, event: 'popup', tabId: id, openerTabId: openerId, url });
  tabs.get(id).view.webContents.loadURL(url).catch(() => {});
}

function dropTab(id) {
  const t = tabs.get(id);
  if (!t) return;
  fetchParams.delete(id);
  try { t.view.webContents.debugger.detach(); } catch {}
  win.contentView.removeChildView(t.view);
  t.view.webContents.close();
  tabs.delete(id);
  if (visible === id) { visible = [...tabs.keys()].pop() ?? null; layout(); }
}

function release(conn) {
  const run = runs.get(conn);
  if (!run) return;
  runs.delete(conn);
  for (const id of [...run.tabs]) dropTab(id);
}

const ops = {
  async hello(conn, m) {
    runs.get(conn).task = m.task;
    ui('status', { text: 'relay: run connected', cls: '' });
    return { protocol: PROTOCOL, extensionVersion: '0.1.2', methods: [...allowed], browserId: BROWSER_ID, label: 'Fastbrowse App', browser: 'Chromium', version: process.versions.chrome, userAgent: session.fromPartition(PARTITION).getUserAgent() };
  },
  async ping() { return {}; },
  async newTab(conn, { url, background }) { return { tabId: await createTab(conn, { url, background }) }; },
  async adopt() { throw new Error('the app has no tabs of the user to adopt'); },
  async listTabs(conn, { all }) { return { tabs: [...tabs.keys()].filter(id => all || tabs.get(id).conn === conn).map(summary) }; },
  async getTab(conn, { tabId }) { own(conn, tabId); return summary(tabId); },
  async closeTab(conn, { tabId }) { own(conn, tabId); dropTab(tabId); runs.get(conn)?.tabs.delete(tabId); return {}; },
  async keepTab(conn, { tabId }) { own(conn, tabId); tabs.get(tabId).adopted = true; return {}; },
  async activate(conn, { tabId }) { own(conn, tabId); show(tabId); win.focus(); return {}; },
  async cdp(conn, { tabId, sessionId, method, params }) {
    own(conn, tabId);
    if (!allowed.has(method)) throw new Error(`${method} is not relayed by the fastbrowse app`);
    if (method === 'Fetch.enable' && !sessionId) fetchParams.set(tabId, params);
    if (method === 'Fetch.disable' && !sessionId) fetchParams.delete(tabId);
    const t0 = Date.now();
    try {
      const out = (await tabs.get(tabId).view.webContents.debugger.sendCommand(method, params || {}, sessionId || undefined)) ?? {};
      seen(method, sessionId, 'ok', Date.now() - t0);
      return out;
    } catch (e) {
      seen(method, sessionId, `ERR ${e.message}`, Date.now() - t0);
      throw e;
    }
  },
  async release(conn) { release(conn); return null; },
  async taken() { return null; },
};

const compat = new Map();
function seen(method, sessionId, outcome, ms) {
  const key = `${sessionId ? 'child' : 'top'} ${method}`;
  const c = compat.get(key) || { ok: 0, err: new Map(), ms: 0 };
  c.ms += ms;
  if (outcome === 'ok') c.ok++; else c.err.set(outcome, (c.err.get(outcome) || 0) + 1);
  compat.set(key, c);
}
function own(conn, tabId) {
  if (owner(tabId) !== conn) throw new Error(`tab ${tabId} does not belong to this run`);
}

let BROWSER_ID = 'fbapp0001';
let server = null;
function listen() {
  fs.mkdirSync(HOST_DIR, { recursive: true, mode: 0o700 });
  const socket = path.join(HOST_DIR, `${BROWSER_ID}.sock`);
  try { fs.unlinkSync(socket); } catch {}
  server = net.createServer(sock => {
    const conn = ++nextConn;
    runs.set(conn, { conn, tabs: new Set(), sock });
    let buf = '';
    sock.on('data', async chunk => {
      buf += chunk;
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl); buf = buf.slice(nl + 1);
        let m; try { m = JSON.parse(line); } catch { continue; }
        try {
          if (!ops[m.op]) throw new Error(`unknown operation ${m.op}`);
          const result = await ops[m.op](conn, m);
          if (result !== null) send(sock, { id: m.id, conn, result });
        } catch (e) {
          send(sock, { id: m.id, conn, error: String(e.message || e) });
        }
      }
    });
    sock.on('close', () => release(conn));
    sock.on('error', () => {});
  });
  server.listen(socket, () => {
    fs.chmodSync(socket, 0o600);
    const record = { browserId: BROWSER_ID, label: 'Fastbrowse App', browser: 'Chromium', version: process.versions.chrome, protocol: PROTOCOL, pid: process.pid, socket };
    const staged = path.join(HOST_DIR, `.${BROWSER_ID}.json.${process.pid}`);
    fs.writeFileSync(staged, JSON.stringify(record));
    fs.renameSync(staged, path.join(HOST_DIR, `${BROWSER_ID}.json`));
    log('host listening', socket);
  });
}

// ---- the serve client ----
let serve = null;
let rpcId = 0;
const pending = new Map();
let runId = null;
let runStart = 0;
const stamps = { spawn: 0, initialized: 0, firstStep: 0, steps: [] };

function rpc(method, params) {
  const id = ++rpcId;
  serve.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
}

function startServe() {
  stamps.spawn = Date.now();
  serve = spawn(FASTBROWSE, ['serve', '--stdio'], { env: process.env, stdio: ['pipe', 'pipe', 'inherit'] });
  let buf = '';
  serve.stdout.on('data', chunk => {
    buf += chunk;
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl); buf = buf.slice(nl + 1);
      let m; try { m = JSON.parse(line); } catch { log('serve said', line.slice(0, 200)); continue; }
      onServe(m);
    }
  });
  serve.on('exit', code => { log('serve exited', code); serve = null; });
  return rpc('initialize', { protocol_version: 9 }).then(r => { stamps.initialized = Date.now(); log('serve ready', JSON.stringify(r)); });
}

function onServe(m) {
  if (m.id !== undefined && (m.result !== undefined || m.error) && pending.has(m.id)) {
    const p = pending.get(m.id); pending.delete(m.id);
    return m.error ? p.reject(m.error) : p.resolve(m.result);
  }
  if (m.method === 'run/event') {
    const e = m.params.event;
    if (e.step) {
      const now = Date.now();
      if (!stamps.firstStep) stamps.firstStep = now;
      stamps.steps.push(e.step.duration_ms);
      log(`step ${e.step.index} ${JSON.stringify(e.step.operation)} ${e.step.target ?? ''} -> ${e.step.outcome} (${e.step.duration_ms} ms)${e.step.note ? ' | ' + e.step.note : ''}`);
      ui('step', { step: e.step });
      if (/refus|gate|authoriz/i.test(`${e.step.outcome} ${e.step.note ?? ''}`)) ui('ask', { text: e.step.note || e.step.outcome });
    } else {
      log('event', JSON.stringify(e).slice(0, 300));
    }
  }
  if (m.method === 'secrets/resolve' && m.id !== undefined) {
    const value = process.env[`FBAPP_SECRET_${m.params.name.toUpperCase()}`] ?? null;
    serve.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result: value }) + '\n');
  } else if (m.method && m.id !== undefined) {
    log('unhandled server request', m.method);
    serve.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, error: { code: -32601, message: 'not handled' } }) + '\n');
  }
}

async function startRun(task, start) {
  runStart = Date.now();
  runId = `app-${Date.now()}`;
  ui('status', { text: 'running', cls: 'wait' });
  const secrets = process.env.FB_SECRET_ORIGIN ? [{ name: 'password', origins: [process.env.FB_SECRET_ORIGIN] }] : [];
  try {
    const result = await rpc('run', {
      run_id: runId, task, start: start || process.env.FB_START || undefined, secrets, frames: false, until: false,
      extension_browser: 'Fastbrowse App', authorization: { irreversible_actions: process.env.FB_AUTHORIZE !== '0' },
      ...(process.env.FB_LAUNCH ? { extension_browser: undefined, launch: true } : {}),
    });
    const end = Date.now();
    log('RESULT', JSON.stringify({ ...result, cost: undefined }).slice(0, 1500));
    log('TIMING', JSON.stringify({ serve_spawn_to_initialized_ms: stamps.initialized - stamps.spawn, run_to_first_step_ms: stamps.firstStep ? stamps.firstStep - runStart : null, run_total_ms: end - runStart, steps: stamps.steps.length, mean_step_ms: stamps.steps.length ? Math.round(stamps.steps.reduce((a, b) => a + b, 0) / stamps.steps.length) : null }));
    ui('status', { text: result.status, cls: result.status === 'complete' ? 'done' : 'wait' });
    return result;
  } catch (e) {
    log('RUN ERROR', JSON.stringify(e));
    ui('status', { text: 'error: ' + (e.message || e), cls: 'wait' });
  }
}

app.whenReady().then(async () => {
  win = new BrowserWindow({ width: 1280, height: 800, show: true, webPreferences: { preload: path.join(__dirname, 'preload.js'), contextIsolation: true, sandbox: true } });
  win.on('resize', layout);
  ipcMain.handle('config', () => ({ task: process.env.FB_TASK || '' }));
  await win.loadFile(path.join(__dirname, 'renderer/index.html'));
  ipcMain.on('run:start', (_e, { task, start }) => startRun(task, start));
  ipcMain.on('run:stop', () => runId && serve && rpc('run/cancel', { run_id: runId }).catch(() => {}));
  listen();
  await startServe();
  if (process.env.FB_TASK && process.env.FB_AUTORUN === '1') {
    const result = await startRun(process.env.FB_TASK, null);
    if (win && !win.isDestroyed() && process.env.FB_SHOT) fs.writeFileSync(process.env.FB_SHOT + '-end.png', (await win.capturePage()).toPNG());
    log('COMPAT', JSON.stringify([...compat].map(([k, v]) => ({ method: k, ok: v.ok, errors: Object.fromEntries(v.err), mean_ms: Math.round(v.ms / Math.max(1, v.ok + [...v.err.values()].reduce((a, b) => a + b, 0))) }))));
    setTimeout(() => app.quit(), Number(process.env.FB_LINGER_MS || 3000));
    return result;
  }
});

app.on('before-quit', () => {
  try { serve?.kill(); } catch {}
  try { fs.unlinkSync(path.join(HOST_DIR, `${BROWSER_ID}.json`)); fs.unlinkSync(path.join(HOST_DIR, `${BROWSER_ID}.sock`)); } catch {}
});
app.on('window-all-closed', () => app.quit());
