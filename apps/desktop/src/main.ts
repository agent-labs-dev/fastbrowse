// The fastbrowse desktop app. This process is two things at once: the extension's side of the relay, for the tabs the
// person watches, and a serve client, through the SDK, for the runs. The core decides what a run may do; this opens
// the tabs it drives, shows what it did, and carries the person's answers back.

import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { randomBytes } from 'node:crypto';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { app, ipcMain, safeStorage, session, shell } from 'electron';
import { Fastbrowse } from 'fastbrowse';

import { RunHistory } from './history.ts';
import { startHost } from './host.ts';
import { Channel, type AppApi, type PanelMessage, registerIpc } from './ipc.ts';
import { Relay } from './relay.ts';
import { RunController } from './runs.ts';
import { SecretStore } from './secrets.ts';
import { startOptions } from './sidecar.ts';
import { AppWindow } from './window.ts';

const LABEL = 'Fastbrowse App';
const dist = import.meta.dirname;

async function main(): Promise<void> {
  await app.whenReady();
  const allowed = new Set<string>(JSON.parse(readFileSync(join(dist, 'allowed-methods.json'), 'utf8')));
  const browserId = `fbapp${randomBytes(6).toString('hex')}`;
  // A private directory of its own, so no other fastbrowse on this machine finds this app by scanning for browsers, and
  // short, since a Unix socket's path may not be long.
  const hostDir = mkdtempSync(join(tmpdir(), 'fbapp-'));

  const win = new AppWindow(dist);
  const emit = (message: PanelMessage) => {
    if (!win.panel.isDestroyed()) win.panel.send(Channel.panel, message);
  };
  const identity = {
    browserId,
    label: LABEL,
    browser: 'Chromium',
    version: process.versions.chrome,
  };
  const relay = new Relay({
    surface: win,
    allowed,
    identity: { ...identity, userAgent: session.defaultSession.getUserAgent() },
    appVersion: app.getVersion(),
  });
  const tabs = () => {
    const active = win.active;
    emit({ type: 'tabs', tabs: relay.tabs().map(tab => ({ ...tab, active: tab.tabId === active })) });
  };
  relay.onChange(tabs);
  const host = await startHost(hostDir, identity, relay);

  // One sidecar at a time, started on a run's first use. A start that fails, or a process that later exits, is dropped
  // so the next run spawns another; the panel is told each change once.
  let client: Promise<Fastbrowse> | undefined;
  const sidecar = () => {
    if (client) return client;
    const started = Fastbrowse.start(startOptions(process.env, hostDir));
    client = started;
    started.then(
      () => emit({ type: 'sidecar', state: 'ready', message: null }),
      (error: Error) => {
        if (client === started) client = undefined;
        emit({ type: 'sidecar', state: 'failed', message: error.message });
      },
    );
    return started;
  };
  const dropSidecar = (reason: string) => {
    const dead = client;
    client = undefined;
    emit({ type: 'sidecar', state: 'failed', message: reason });
    void dead
      ?.then(
        fastbrowse => fastbrowse.close(),
        () => {},
      )
      .catch(() => {});
  };

  const secrets = new SecretStore(
    join(app.getPath('userData'), 'secrets'),
    safeStorage,
    join(app.getPath('userData'), 'secrets.json'),
  );
  const history = new RunHistory(join(app.getPath('userData'), 'runs.json'));
  for (const problem of history.problems) console.error(problem);
  const controller = new RunController({
    client: sidecar,
    dropClient: dropSidecar,
    secrets,
    history,
    recordingsDir: join(app.getPath('userData'), 'recordings'),
    browserLabel: LABEL,
    useProfile: partition => relay.useProfile(partition),
    emit,
  });
  const api: AppApi = {
    start: request => controller.start(request),
    stop: () => controller.stop(),
    approve: (id, allow) => controller.approve(id, allow),
    steer: text => controller.steer(text),
    listRuns: () => history.list(),
    openRecording: async (runId, index) => {
      const path = history.recording(runId, index);
      if (path === null) throw new Error('that recording is not in the history');
      const failed = await shell.openPath(path);
      if (failed !== '') throw new Error(failed);
    },
    listSecrets: () => secrets.list(),
    setSecret: (name, origins, value) => secrets.set(name, origins, value),
    deleteSecret: name => secrets.delete(name),
    showTab: tabId => {
      relay.show(tabId);
      tabs();
    },
    closeTab: tabId => relay.personClosed(tabId),
  };
  registerIpc(ipcMain, api, sender => sender === win.panel);
  await win.panel.loadFile(join(dist, 'index.html'));
  tabs();
  if (process.env.FASTBROWSE_APP_SMOKE === '1') {
    // CI's check that the built app starts and its panel draws, with no sidecar and no model.
    const status = await win.panel.executeJavaScript("document.getElementById('status')?.textContent");
    console.log(`panel status: ${status}`);
    app.exit(status === 'Ready' ? 0 : 1);
  }

  let ending: Promise<void> | undefined;
  app.on('before-quit', event => {
    if (ending) return;
    // The sidecar closes its browser and the host drops its socket before the process goes.
    event.preventDefault();
    controller.stop();
    ending = (async () => {
      await host.stop();
      await (await client?.catch(() => undefined))?.close();
      rmSync(hostDir, { recursive: true, force: true });
    })().finally(() => app.quit());
  });
  app.on('window-all-closed', () => app.quit());
}

main().catch(error => {
  console.error(error);
  app.exit(1);
});
