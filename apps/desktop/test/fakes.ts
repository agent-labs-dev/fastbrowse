import { EventEmitter } from 'node:events';

import type { DebuggerLike, Surface, WebContentsLike } from '../src/relay.ts';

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
  openHandler: ((details: { url: string }) => { action: 'deny' }) | undefined;
  getURL(): string {
    return this.url;
  }
  getTitle(): string {
    return this.title;
  }
  async loadURL(url: string): Promise<void> {
    this.loads.push(url);
    this.url = url;
  }
  setWindowOpenHandler(handler: (details: { url: string }) => { action: 'deny' }): void {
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
  open(tabId: number, partition: string, background: boolean): WebContentsLike {
    this.backgrounds.push(background);
    const wc = new FakeContents();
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
