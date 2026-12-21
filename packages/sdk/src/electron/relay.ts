// The extension's half of the relay protocol, played by an Electron host's main process (crates/fastbrowse-browser/src/
// extension/protocol.rs). The core's extension shim dials the host socket and sends tab operations and CDP commands;
// this maps them onto the host's tabs and their `webContents.debugger`, so the shim drives the host unchanged under
// the same allowed methods. It decides nothing about authorization or secrets: those gates stay in the core.
//
// Connections on one `Relay` share one pane (so `listTabs({ all: true })` sees every tab on that relay). A host that
// wants strict tab isolation between concurrent sessions creates one `Relay` and `startHost` per boundary.

import { allowedMethods } from './allowed-methods.ts';

/** The relay contract's version, which the core compares in `hello`. */
export const RELAY_PROTOCOL = 1;

/**
 * Never forwarded, whatever the allowed list says. On an Electron tab it lists the host's own window and its panel
 * as targets a run could attach to; the shim answers it itself from the run's tabs.
 */
const NEVER_RELAYED = new Set(['Target.getTargets']);

/** An event emitter, as far as the relay listens. Electron types each event's arguments on its own, so a listener's are not. */
type Listener = (...args: any[]) => void;
export interface Emitter {
  on(event: string, listener: Listener): unknown;
}

/** The part of Electron's `webContents.debugger` the relay uses. */
export interface DebuggerLike extends Emitter {
  attach(protocolVersion?: string): void;
  detach(): void;
  isAttached(): boolean;
  sendCommand(method: string, params?: object, sessionId?: string): Promise<unknown>;
}

/** Raw bytes posted to a popup window, structurally matching Electron's `UploadRawData`. */
export interface UploadRawDataLike {
  type: 'rawData';
  bytes: Buffer;
}

/** File payload posted to a popup window, structurally matching Electron's `UploadFile`. */
export interface UploadFileLike {
  type: 'file';
  filePath: string;
  length?: number;
  modificationTime?: number;
  offset?: number;
}

export type PostDataItem = UploadRawDataLike | UploadFileLike;

/** Structurally matches Electron's `PostBody` without depending on the `electron` package. */
export interface PostBodyLike {
  boundary?: string;
  contentType: string;
  data: PostDataItem[];
}

/** Structurally matches the subset of Electron's `LoadURLOptions` the relay passes to `loadURL`. */
export interface LoadURLOptionsLike {
  extraHeaders?: string;
  postData?: PostDataItem[];
}

/** What a page's request for a window carries: the address, and the form it submitted when it targeted the window. */
export interface WindowOpen {
  url: string;
  postBody?: PostBodyLike;
}

/** How a form that targets a new window loads there: the fields it posted, under the content type it was sent with. */
function loadOptions(postBody: PostBodyLike | undefined): LoadURLOptionsLike | undefined {
  if (!postBody) return undefined;
  const type = postBody.boundary ? `${postBody.contentType}; boundary=${postBody.boundary}` : postBody.contentType;
  return { postData: postBody.data, extraHeaders: `Content-Type: ${type}` };
}

/** The part of Electron's `WebContents` the relay uses. */
export interface WebContentsLike extends Emitter {
  debugger: DebuggerLike;
  getURL(): string;
  getTitle(): string;
  loadURL(url: string, options?: LoadURLOptionsLike): Promise<void>;
  setWindowOpenHandler(handler: (details: WindowOpen) => { action: 'deny' }): void;
  isDestroyed(): boolean;
  close(): void;
}

/** Where the host's tabs live: the window or view container that shows them. */
export interface Surface {
  /** Make a tab in the window, in the persistent partition `partition`, and return its page. */
  open(tabId: number, partition: string, background: boolean): WebContentsLike;
  /** Bring a tab to the front of the window. */
  show(tabId: number): void;
  /** Take a tab off the window and destroy it. */
  remove(tabId: number): void;
}

export interface TabSummary {
  tabId: number;
  url: string;
  title: string;
  openerTabId?: number;
}

export interface RelayIdentity {
  browserId: string;
  label: string;
  browser: string;
  version: string;
  userAgent: string;
}

export interface RelayOptions {
  surface: Surface;
  /** The CDP methods the relay passes on. Defaults to the packaged `allowedMethods()`. */
  allowed?: ReadonlySet<string>;
  /** Identifies this host to the core, as the extension's popup label does. */
  identity: RelayIdentity;
  appVersion: string;
}

export interface ConnectOptions {
  /** Persistent partition for tabs opened on this connection. Defaults to the relay's current profile partition. */
  partition?: string;
}

export interface RelayConnection {
  receive: (message: unknown) => Promise<void>;
  close: () => void;
}

type Message = Record<string, unknown> & { id?: number; op?: string };
export type Send = (message: Record<string, unknown>) => void;

interface Tab {
  id: number;
  wc: WebContentsLike;
  /** The run that owns the tab, until it ends. A tab no run owns is the person's: nothing from it is relayed. */
  conn: number | undefined;
  opener: number | undefined;
  /** The profile partition the tab was opened in, so a window it opens is in the same profile. */
  partition: string;
  /** Whether the debugger is attached, so that `detached` is sent once for an attachment that ended. */
  attached: boolean;
  /** The request interception a run enabled, copied to a popup the tab opens as the extension does. */
  fetch: object | undefined;
}

interface Run {
  conn: number;
  send: Send;
  /** Partition pinned to this connection when `connect` named one; otherwise `#partition` is read on open. */
  partition: string | undefined;
  tabs: Set<number>;
}

/**
 * A profile name as a partition: persistent, one per name. The name is hex-encoded, not cleaned, so two names that
 * differ in case or punctuation never share cookies; an empty name is the default profile.
 */
export function partitionFor(profile: string): string {
  return `persist:fastbrowse-${Buffer.from(profile.trim() || 'default').toString('hex')}`;
}

export class Relay {
  readonly #surface: Surface;
  readonly #allowed: ReadonlySet<string>;
  readonly #identity: RelayIdentity;
  readonly #appVersion: string;
  readonly #tabs = new Map<number, Tab>();
  readonly #runs = new Map<number, Run>();
  readonly #listeners = new Set<() => void>();
  #partition = partitionFor('');
  #nextTab = 1;
  #nextConn = 1;

  constructor(options: RelayOptions) {
    this.#surface = options.surface;
    const source = options.allowed ?? allowedMethods();
    this.#allowed = new Set([...source].filter(method => !NEVER_RELAYED.has(method)));
    this.#identity = options.identity;
    this.#appVersion = options.appVersion;
  }

  /** The default persistent partition new connections open tabs in when `connect` does not specify one. */
  useProfile(partition: string): void {
    this.#partition = partition;
  }

  /** Be told when the set of tabs, or one tab's address or title, changes. */
  onChange(listener: () => void): void {
    this.#listeners.add(listener);
  }

  tabs(): TabSummary[] {
    return [...this.#tabs.values()].map(tab => this.#summary(tab));
  }

  /** A run's connection. `receive` takes each message the run sends; `close` is its socket ending. */
  connect(send: Send, options?: ConnectOptions): RelayConnection {
    const conn = this.#nextConn++;
    this.#runs.set(conn, { conn, send, partition: options?.partition, tabs: new Set() });
    return {
      receive: message => this.#receive(conn, message as Message),
      close: () => this.#release(conn),
    };
  }

  /** The person picked a tab. */
  show(tabId: number): void {
    if (this.#tabs.has(tabId)) this.#surface.show(tabId);
  }

  /**
   * The person closed a tab. The run is told as the extension tells it, and when that was the run's last tab the
   * run is stopped, as closing a run's last tab stops it in Chrome.
   */
  personClosed(tabId: number): void {
    const tab = this.#tabs.get(tabId);
    if (!tab) return;
    const run = tab.conn === undefined ? undefined : this.#runs.get(tab.conn);
    this.#destroy(tab);
    if (!run) return;
    run.send({ conn: run.conn, event: 'tabRemoved', tabId });
    if (run.tabs.size === 0) run.send({ conn: run.conn, event: 'stop', by: 'last_tab_closed' });
  }

  async #receive(conn: number, message: Message): Promise<void> {
    const run = this.#runs.get(conn);
    if (!run) return;
    try {
      const handler = this.#ops[message.op ?? ''];
      if (!handler) throw new Error(`unknown operation ${message.op}`);
      const result = await handler(run, message);
      if (result !== null) run.send({ id: message.id, conn, result });
    } catch (error) {
      run.send({ id: message.id, conn, error: error instanceof Error ? error.message : String(error) });
    }
  }

  readonly #ops: Record<string, (run: Run, message: Message) => Promise<Record<string, unknown> | null>> = {
    hello: async () => ({
      protocol: RELAY_PROTOCOL,
      extensionVersion: this.#appVersion,
      // Tells the core not to close a run's tabs when it ends: they stay for the person, and keepTab is its notice.
      keepsRunTabs: true,
      methods: [...this.#allowed],
      ...this.#identity,
    }),
    ping: async () => ({}),
    newTab: async (run, { url, background }) => {
      const tab = await this.#open(run, undefined, background === true);
      // The core reads the page through CDP events, so a load that is cut short (a redirect, a download) is its news
      // and not this call's.
      if (typeof url === 'string' && url !== 'about:blank') tab.wc.loadURL(url).catch(() => {});
      return { tabId: tab.id };
    },
    adopt: async () => {
      throw new Error('the fastbrowse app has no tabs of the person to adopt');
    },
    listTabs: async (run, { all }) => ({
      tabs: [...this.#tabs.values()]
        .filter(tab => all === true || tab.conn === run.conn)
        .map(tab => this.#summary(tab)),
    }),
    getTab: async (run, { tabId }) => ({ ...this.#summary(this.#owned(run, tabId)) }),
    closeTab: async (run, { tabId }) => {
      const tab = this.#owned(run, tabId);
      this.#destroy(tab);
      return {};
    },
    // A tab the run hands to the person stays open, as every tab does when the run ends.
    keepTab: async (run, { tabId }) => {
      this.#owned(run, tabId);
      return {};
    },
    activate: async (run, { tabId }) => {
      this.#surface.show(this.#owned(run, tabId).id);
      return {};
    },
    cdp: async (run, { tabId, sessionId, method, params }) => {
      const tab = this.#owned(run, tabId);
      if (typeof method !== 'string' || NEVER_RELAYED.has(method) || !this.#allowed.has(method)) {
        throw new Error(`${method} is not relayed by the fastbrowse app`);
      }
      if (!tab.attached) throw new Error(`tab ${tab.id} is detached`);
      const session = typeof sessionId === 'string' && sessionId !== '' ? sessionId : undefined;
      if (session === undefined && method === 'Fetch.enable') tab.fetch = (params ?? {}) as object;
      if (session === undefined && method === 'Fetch.disable') tab.fetch = undefined;
      return ((await tab.wc.debugger.sendCommand(method, (params ?? {}) as object, session)) ?? {}) as Record<
        string,
        unknown
      >;
    },
    // Only the extension's popup shows why a run lost a tab to another extension's frame; the app has none.
    taken: async () => null,
  };

  #owned(run: Run, tabId: unknown): Tab {
    const tab = typeof tabId === 'number' ? this.#tabs.get(tabId) : undefined;
    if (!tab || tab.conn !== run.conn) throw new Error(`tab ${String(tabId)} does not belong to this run`);
    return tab;
  }

  #summary(tab: Tab): TabSummary {
    const summary: TabSummary = { tabId: tab.id, url: tab.wc.getURL(), title: tab.wc.getTitle() };
    if (tab.opener !== undefined) summary.openerTabId = tab.opener;
    return summary;
  }

  /** A tab and its view, owned by a run or, with no `conn`, by the person. */
  #create(conn: number | undefined, opener: number | undefined, partition: string, background: boolean): Tab {
    const id = this.#nextTab++;
    const wc = this.#surface.open(id, partition, background);
    const tab: Tab = { id, wc, conn, opener, partition, attached: false, fetch: undefined };
    this.#tabs.set(id, tab);
    this.#watch(tab);
    this.#changed();
    return tab;
  }

  /** Make a tab, load a blank page, and only then attach: a view with no renderer answers no renderer command. */
  async #open(run: Run, opener: number | undefined, background: boolean, partition?: string): Promise<Tab> {
    // A hidden view is not rendered, so a run that sees no page cannot read it. The run's first tab is always shown,
    // whatever tab of an earlier run the person left in front; a later background tab stays behind the one on show.
    const tab = this.#create(
      run.conn,
      opener,
      partition ?? run.partition ?? this.#partition,
      background && run.tabs.size > 0,
    );
    const { wc } = tab;
    run.tabs.add(tab.id);
    try {
      await wc.loadURL('about:blank');
      if (wc.isDestroyed()) throw new Error('the tab was closed before it loaded');
      // The run's socket may have closed during the load: the tab is then the person's, with no run to relay for.
      if (tab.conn !== run.conn || this.#runs.get(run.conn) !== run)
        throw new Error('the run ended before its tab opened');
      wc.debugger.attach('1.3');
    } catch (error) {
      this.#destroy(tab);
      throw error;
    }
    tab.attached = true;
    return tab;
  }

  #watch(tab: Tab): void {
    const { wc } = tab;
    wc.debugger.on('message', (_event: unknown, method: string, params: unknown, sessionId: string) => {
      this.#tell(tab, { event: 'cdp', tabId: tab.id, sessionId: sessionId || undefined, method, params });
    });
    // Electron words a reason as "target closed"; the shim matches Chrome's "target_closed".
    wc.debugger.on('detach', (_event: unknown, reason: string) => this.#detached(tab, reason.replaceAll(' ', '_')));
    // A crashed renderer sends no detach, so the run would wait on a tab that cannot answer.
    wc.on('render-process-gone', () => this.#detached(tab, 'target_closed'));
    const updated = () => {
      this.#tell(tab, { event: 'tabUpdated', tabId: tab.id, url: wc.getURL(), title: wc.getTitle() });
      this.#changed();
    };
    wc.on('did-navigate', updated);
    wc.on('did-navigate-in-page', updated);
    wc.on('page-title-updated', updated);
    // A page that opens a window gets a tab the host makes, since a WebContents cannot adopt a native popup. As in the
    // extension it is attached, and given the opener's request interception, before the run hears of it.
    wc.setWindowOpenHandler(open => {
      this.#popup(tab, open).catch(() => {});
      return { action: 'deny' };
    });
  }

  async #popup(opener: Tab, { url, postBody }: WindowOpen): Promise<void> {
    const run = opener.conn === undefined ? undefined : this.#runs.get(opener.conn);
    if (!run) {
      // A tab the person has, such as a sign-in page a run handed over, opens windows as a browser does: another tab of
      // the person's in the same profile, with nothing attached and nothing relayed.
      this.#create(undefined, opener.id, opener.partition, false)
        .wc.loadURL(url, loadOptions(postBody))
        .catch(() => {});
      return;
    }
    const tab = await this.#open(run, opener.id, false, opener.partition);
    if (opener.fetch) {
      await tab.wc.debugger.sendCommand('Fetch.enable', opener.fetch);
      tab.fetch = opener.fetch;
    }
    run.send({ conn: run.conn, event: 'popup', tabId: tab.id, openerTabId: opener.id, url });
    tab.wc.loadURL(url, loadOptions(postBody)).catch(() => {});
  }

  #detached(tab: Tab, reason: string): void {
    if (!tab.attached) return;
    tab.attached = false;
    this.#tell(tab, { event: 'detached', tabId: tab.id, reason });
  }

  #tell(tab: Tab, message: Record<string, unknown>): void {
    const run = tab.conn === undefined ? undefined : this.#runs.get(tab.conn);
    run?.send({ conn: run.conn, ...message });
  }

  #destroy(tab: Tab): void {
    tab.attached = false;
    this.#tabs.delete(tab.id);
    if (tab.conn !== undefined) this.#runs.get(tab.conn)?.tabs.delete(tab.id);
    tab.conn = undefined;
    this.#surface.remove(tab.id);
    this.#changed();
  }

  /**
   * A run's end, or its socket's. The tabs stay open for the person, who may be reading the answer's page or finishing
   * a sign-in, but nothing from them is relayed and the debugger lets go.
   */
  #release(conn: number): void {
    const run = this.#runs.get(conn);
    if (!run) return;
    this.#runs.delete(conn);
    for (const id of run.tabs) {
      const tab = this.#tabs.get(id);
      if (!tab) continue;
      tab.conn = undefined;
      tab.attached = false;
      tab.fetch = undefined;
      if (!tab.wc.isDestroyed() && tab.wc.debugger.isAttached()) tab.wc.debugger.detach();
    }
    run.tabs.clear();
  }

  #changed(): void {
    for (const listener of this.#listeners) listener();
  }
}
