import { EventEmitter } from 'node:events';

import type { LoadURLOptions } from 'electron';

import type { DebuggerLike, Surface, WebContentsLike, WindowOpen } from '../src/relay.ts';

export class FakeDebugger extends EventEmitter implements DebuggerLike {
  attached = false;
  readonly sent: { method: string; params: object | undefined; sessionId: string | undefined }[] = [];
  attach(): void {
    this.attached = true;
  }
  detach(): void {
    this.attached = false;
  }
  isAttached(): boolean {
    return this.attached;
  }
  async sendCommand(method: string, params?: object, sessionId?: string): Promise<unknown> {
    this.sent.push({ method, params, sessionId });
    return { ok: method };
  }
}

export class FakeContents extends EventEmitter implements WebContentsLike {
  readonly debugger = new FakeDebugger();
  url = 'about:blank';
  title = '';
  destroyed = false;
  readonly loads: string[] = [];
  readonly loadOptions: (LoadURLOptions | undefined)[] = [];
  /** Held until a test lets the load finish, to close a run's socket while its tab loads. */
  loadGate: Promise<void> | undefined;
  openHandler: ((details: WindowOpen) => { action: 'deny' }) | undefined;
  getURL(): string {
    return this.url;
  }
  getTitle(): string {
    return this.title;
  }
  async loadURL(url: string, options?: LoadURLOptions): Promise<void> {
    await this.loadGate;
    this.loads.push(url);
    this.loadOptions.push(options);
    this.url = url;
  }
  setWindowOpenHandler(handler: (details: WindowOpen) => { action: 'deny' }): void {
    this.openHandler = handler;
  }
  isDestroyed(): boolean {
    return this.destroyed;
  }
  close(): void {
    this.destroyed = true;
  }
}

export class FakeSurface implements Surface {
  readonly contents = new Map<number, FakeContents>();
  readonly partitions = new Map<number, string>();
  readonly removed: number[] = [];
  readonly shown: number[] = [];
  readonly backgrounds: boolean[] = [];
  loadGate: Promise<void> | undefined;
  open(tabId: number, partition: string, background: boolean): WebContentsLike {
    this.backgrounds.push(background);
    const wc = new FakeContents();
    wc.loadGate = this.loadGate;
    this.contents.set(tabId, wc);
    this.partitions.set(tabId, partition);
    return wc;
  }
  show(tabId: number): void {
    this.shown.push(tabId);
  }
  remove(tabId: number): void {
    this.removed.push(tabId);
  }
}
