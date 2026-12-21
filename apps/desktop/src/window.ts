// The app's window: the panel's own page, and one native view per tab the relay opens, laid out beside the run panel.

import { join } from 'node:path';

import { BrowserWindow, session, WebContentsView } from 'electron';

import type { Surface, WebContentsLike } from 'fastbrowse/electron';

import { paneBounds } from './layout.ts';

export class AppWindow implements Surface {
  readonly window: BrowserWindow;
  readonly #views = new Map<number, WebContentsView>();
  #active: number | undefined;

  constructor(dist: string) {
    this.window = new BrowserWindow({
      width: 1360,
      height: 840,
      title: 'fastbrowse',
      webPreferences: {
        preload: join(dist, 'preload.cjs'),
        contextIsolation: true,
        sandbox: true,
        nodeIntegration: false,
      },
    });
    this.window.on('resize', () => this.#layout());
  }

  get panel(): Electron.WebContents {
    return this.window.webContents;
  }

  get active(): number | undefined {
    return this.#active;
  }

  open(tabId: number, partition: string, background: boolean): WebContentsLike {
    // A page asks for the camera, location or notifications as it would in a browser, but no one is asked here: the run
    // never needs them, and a prompt would hang a run on a person who is not looking.
    session.fromPartition(partition).setPermissionRequestHandler((_contents, _permission, answer) => answer(false));
    const view = new WebContentsView({ webPreferences: { partition, sandbox: true, contextIsolation: true } });
    this.#views.set(tabId, view);
    this.window.contentView.addChildView(view);
    if (background && this.#active !== undefined) view.setVisible(false);
    else this.show(tabId);
    this.#layout();
    return view.webContents;
  }

  show(tabId: number): void {
    if (!this.#views.has(tabId)) return;
    this.#active = tabId;
    for (const [id, view] of this.#views) view.setVisible(id === tabId);
    this.#layout();
  }

  remove(tabId: number): void {
    const view = this.#views.get(tabId);
    if (!view) return;
    this.#views.delete(tabId);
    this.window.contentView.removeChildView(view);
    if (!view.webContents.isDestroyed()) view.webContents.close();
    if (this.#active === tabId) {
      const [last] = [...this.#views.keys()].reverse();
      this.#active = last;
      if (last !== undefined) this.show(last);
    }
  }

  #layout(): void {
    if (this.window.isDestroyed()) return;
    const [width, height] = this.window.getContentSize();
    const bounds = paneBounds(width ?? 0, height ?? 0);
    for (const view of this.#views.values()) view.setBounds(bounds);
  }
}
