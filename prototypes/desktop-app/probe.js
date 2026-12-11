// CDP compatibility probe: what Electron's webContents.debugger does on a WebContentsView, without the core.
const { app, BrowserWindow, WebContentsView } = require('electron');
const http = require('http');
app.commandLine.appendSwitch('no-sandbox');
app.commandLine.appendSwitch('disable-gpu');
const out = [];
const rec = (name, v) => { out.push([name, v]); console.log('PROBE', name, typeof v === 'string' ? v : JSON.stringify(v)); };
const sleep = ms => new Promise(r => setTimeout(r, ms));

app.whenReady().then(async () => {
  const srv = http.createServer((req, res) => {
    res.setHeader('content-type', 'text/html');
    if (req.url === '/popup') return res.end('<title>popup</title><h1>popup</h1>');
    if (req.url === '/frame') return res.end('<h1 id=f>iframe content</h1>');
    res.end(`<h1>top</h1><iframe src="http://localhost:${srv.address().port}/frame" width=300 height=100></iframe>
      <button id=b onclick="window.open('/popup')">open</button>`);
  }).listen(0, '127.0.0.1');
  await new Promise(r => srv.once('listening', r));
  const base = `http://127.0.0.1:${srv.address().port}`;
  const win = new BrowserWindow({ width: 900, height: 600, show: true });
  const view = new WebContentsView({ webPreferences: { partition: 'persist:probe' } });
  win.contentView.addChildView(view);
  view.setBounds({ x: 0, y: 0, width: 900, height: 600 });
  const wc = view.webContents;
  await wc.loadURL('about:blank');
  const d = wc.debugger;
  d.attach('1.3');
  const events = [];
  d.on('message', (_e, method, params, sessionId) => events.push({ method, params, sessionId }));
  const cmd = async (m, p, s) => { try { return await Promise.race([d.sendCommand(m, p || {}, s), sleep(5000).then(() => { throw new Error('timeout 5s'); })]); } catch (e) { return { __error: e.message }; } };
  rec('Page.enable', await cmd('Page.enable'));
  rec('Target.setAutoAttach flatten', await cmd('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true }));
  rec('Target.setDiscoverTargets', await cmd('Target.setDiscoverTargets', { discover: true }));
  rec('Target.getTargets (page)', await cmd('Target.getTargets'));
  rec('Target.createTarget (page)', await cmd('Target.createTarget', { url: 'about:blank' }));
  const info = await cmd('Target.getTargetInfo');
  rec('Target.getTargetInfo (page)', info);
  rec('Browser.getVersion', await cmd('Browser.getVersion'));
  const tid = info.targetInfo?.targetId;
  if (tid) {
    rec('Target.attachToTarget self flatten (second session on one target)', await cmd('Target.attachToTarget', { targetId: tid, flatten: true }));
  }
  rec('Fetch.enable', await cmd('Fetch.enable', { patterns: [{ urlPattern: '*', resourceType: 'Document', requestStage: 'Response' }] }));
  d.on('message', async (_e, method, params) => { if (method === 'Fetch.requestPaused') { events.push({ paused: params.request.url }); try { await d.sendCommand('Fetch.continueRequest', { requestId: params.requestId }); } catch (e) { events.push({ continueErr: e.message }); } } });
  rec('Page.startScreencast', await cmd('Page.startScreencast', { format: 'jpeg', quality: 50, maxWidth: 400, maxHeight: 300, everyNthFrame: 1 }));
  d.on('message', (_e, method, params) => { if (method === 'Page.screencastFrame') d.sendCommand('Page.screencastFrameAck', { sessionId: params.sessionId }).catch(() => {}); });
  await wc.loadURL(base);
  await sleep(1500);
  const attached = events.filter(e => e.method === 'Target.attachedToTarget').map(e => ({ type: e.params.targetInfo.type, url: e.params.targetInfo.url, sessionId: e.params.sessionId, waiting: e.params.waitingForDebugger }));
  rec('auto-attached children (cross-origin iframe)', attached);
  rec('screencast frames after load', events.filter(e => e.method === 'Page.screencastFrame').length);
  rec('Fetch.requestPaused seen', events.filter(e => e.paused).map(e => e.paused));
  const frameSession = attached.find(a => a.type === 'iframe')?.sessionId;
  if (frameSession) {
    rec('Runtime.evaluate in child session', await cmd('Runtime.evaluate', { expression: 'document.getElementById("f") && document.getElementById("f").textContent' }, frameSession));
    rec('Page.enable in child session', await cmd('Page.enable', {}, frameSession));
    rec('Runtime.runIfWaitingForDebugger child', await cmd('Runtime.runIfWaitingForDebugger', {}, frameSession));
  }
  // popup
  let popup = null;
  wc.setWindowOpenHandler(({ url }) => { popup = url; return { action: 'deny' }; });
  const r = (await cmd('Runtime.evaluate', { expression: 'JSON.stringify(document.getElementById("b").getBoundingClientRect())' })).result.value; const bb = JSON.parse(r); const bx = bb.x + 5, by = bb.y + 5;
  await cmd('Input.dispatchMouseEvent', { type: 'mousePressed', x: bx, y: by, button: 'left', clickCount: 1 });
  await cmd('Input.dispatchMouseEvent', { type: 'mouseReleased', x: bx, y: by, button: 'left', clickCount: 1 });
  await sleep(800);
  rec('window.open via real click: setWindowOpenHandler url', popup);
  rec('events Target.* seen', [...new Set(events.filter(e => e.method?.startsWith('Target.')).map(e => e.method))]);
  rec('Page.captureScreenshot', (await cmd('Page.captureScreenshot', { format: 'png' })).data ? 'ok (png data)' : 'failed');
  rec('Page.navigate', await cmd('Page.navigate', { url: base + '/popup' }));
  console.log('PROBE-DONE');
  srv.close();
  app.quit();
});
