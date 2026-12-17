# The browser seam: what the engine needs from a browser host

Research for #1675 (part of #1673). Code read at `main` `c89639b9b`. Paths are under `crates/` unless noted. Only `fastbrowse-browser` sends CDP; `fastbrowse-run` and the adapters in `fastbrowse-browser/src/adapters/` only read `/json/version` over HTTP. `docs/research/extension-cdp-coverage.md` covers the same traffic from the `chrome.debugger` side; this file lists it from the host side. `SystemInfo.getProcessInfo` is no longer sent by the engine (only the shim still answers it, `extension/shim.rs:30,277`).

## 1. Inventory of CDP traffic

`B` = browser-level (sent with no `sessionId`). `S` = on a flat target session. All sends go through `BrowserSession::send` (`fastbrowse-browser/src/session.rs:798`) into `Cdp::send` (`cdp.rs:431`). Events arrive in `Shared::on_event` (dispatch table `session.rs:1686-1938`).

### Targets and sessions

| Item | Level | Where |
|---|---|---|
| `Target.setDiscoverTargets` | B | `session.rs:554,560` |
| `Target.setAutoAttach` browser, `waitForDebuggerOnStart:true`, `flatten`, page-only `filter` (popup pause) | B | `session.rs:569` |
| `Target.setAutoAttach` per page (OOPIFs, workers; paused when scoped) | S | `session.rs:1444`; teardown `session.rs:679,688` |
| `Target.createTarget` (`background`) | B | `session.rs:1384` |
| `Target.attachToTarget` `flatten:true` (attach to existing window, own tab, popup, blank probe, paint keeper) | B | `session.rs:1175,1279,1298,1387,2264` |
| `Target.detachFromTarget` | B | `session.rs:1307,2021,2319,2366` |
| `Target.getTargets` (attach: find a window by `target_match`) | B | `session.rs:1223` |
| `Target.getTargetInfo` (scope check `assert_clear`, `active_url`, popup URL) | B | `session.rs:775,784,2291` |
| `Target.activateTarget` (foreground runs only) | B | `session.rs:1140` |
| `Target.closeTarget` (own tabs at close, hung tab replacement) | B | `session.rs:663,2334`; `page/mod.rs:1730` |
| events `Target.attachedToTarget`, `detachedFromTarget`, `targetInfoChanged`, `targetDestroyed` | - | `session.rs:1850-1895`, `on_attached` `session.rs:1955`; `Target.detachedFromTarget` also read in `cdp.rs:645` to clear a session's deadline count |
| `Runtime.runIfWaitingForDebugger` (resume a paused popup or child) | S | `session.rs:1431,2003,2020,2356,2365` |

`Target.targetCreated` is never handled by name: a popup arrives as a paused `attachedToTarget` with no parent session (`session.rs:1960-1966`), which is why browser-level auto-attach is load-bearing.

### Session setup (`prepare_session`, `session.rs:1403-1488`)

`Fetch.enable` (`:1427`), optional `Network.setBypassServiceWorker` (`:1495`), `Runtime.runIfWaitingForDebugger` (`:1431`), then in parallel `Page.enable`, `Runtime.enable`, `DOM.enable`, `Network.enable` (`ENABLE_DOMAINS`, `:148,1434`), `Page.setLifecycleEventsEnabled` (`:1441`), `Runtime.addBinding` (`:1442`), `Page.addScriptToEvaluateOnNewDocument` for the input-history script in its own world (`:1443`) and for every new-document script (`:1483`, includes the snapshot.js installer, `SnapshotScript`, `session.rs:56-80`), `Target.setAutoAttach` (`:1444`), `Page.setInterceptFileChooserDialog` (`:1452`, best-effort unless files are attached over the extension), `Emulation.setFocusEmulationEnabled` (`:1466`), `Emulation.setDeviceMetricsOverride` when a viewport is set (`:1471`).

### Observation (read the page)

| Item | Where |
|---|---|
| `Runtime.evaluate` with `returnByValue`/`awaitPromise`, optional `contextId`/`uniqueContextId`: every snapshot.js look, capture.js read, hit test, geometry read, settle probe | `page/mod.rs:2126-2178`; `session.rs:1302,1315,1330,1343,1365,1987,2624`; `cursor.rs:128`; `page/act.rs:134,853` |
| snapshot.js delivery: one expression installs `globalThis.__fastbrowseScripts[key]` and returns the function; a document that predates the session gets a second evaluate that installs it (`SNAPSHOT_UNINSTALLED` retry) | `session.rs:56-80`, `page/mod.rs:2126-2133` |
| `Page.getFrameTree`, `Page.createIsolatedWorld` (per-frame worlds for snapshot, input history, download reads, cursor) | `session.rs:1351,1354,1981,2618`; `page/mod.rs:1663,1667`; `cursor.rs:109,113` |
| `Page.getNavigationHistory` | `page/mod.rs:990`; `page/act.rs:1725` |
| `Page.getLayoutMetrics` (viewport for screenshot clip) | `page/mod.rs:1560` |
| `DOM.describeNode` (frame behind a hit-test node) | `page/act.rs:856` |
| `DOM.resolveNode` + `Runtime.callFunctionOn` + `Runtime.releaseObject` (pin a file chooser's input; download reads) | `session.rs:2217,2223,2234,2648,2669,2629`; `page/act.rs:857` |
| events `Runtime.executionContextCreated`/`Destroyed`/`Cleared` (world ids), `Runtime.bindingCalled` (input-caused navigation) | `session.rs:1686-1716,1925` |
| events `Page.frameAttached`, `frameNavigated`, `frameRequestedNavigation`, `frameStartedLoading`, `frameStoppedLoading`, `navigatedWithinDocument`, `frameDetached`, `lifecycleEvent`, `windowOpen` | `session.rs:1718-1782` |
| events `Network.requestWillBeSent` (Fetch/XHR/Script only), `responseReceived`, `dataReceived`, `loadingFinished`, `loadingFailed`: in-flight request tracking for settle | `session.rs:1783-1848` |

DOMSnapshot, Accessibility and `Page.printToPDF` are never used: the element tree is page JavaScript, so any host that evaluates JS in each frame's world gets it.

### Action

| Item | Where |
|---|---|
| `Page.navigate` (with retries; `errorText` read from the reply) | `page/mod.rs:1756`; `recording.rs:248` |
| `Page.navigateToHistoryEntry` | `page/act.rs:1739` |
| `Input.dispatchMouseEvent` (move, press, release, wheel, drag) | `page/act.rs:302,1492,1821,1845,2009,2200,2307,2312` |
| `Input.dispatchKeyEvent` | `page/act.rs:1454,1459` |
| `Input.insertText` | `page/act.rs:1222` |
| `Input.cancelDragging` | `page/act.rs:2274,2299` |
| File upload: `DataTransfer` + `File` built in page script, no host path and no `DOM.setFileInputFiles` | `page/act.rs:1745-1792`; `docs/design.md:574-586` |

Input commands get a 15 s deadline (`CDP_INPUT_SECONDS`, `cdp.rs:39`, chosen by the `Input.` prefix at `cdp.rs:87`), the rest 120 s (`CDP_COMMAND_SECONDS`, `cdp.rs:36`). Trusted input is the reason the engine does not use content scripts (ADR 0005).

### Screenshots and frames

| Item | Where |
|---|---|
| `Page.captureScreenshot` (model screenshot, from-surface) | `page/mod.rs:1561` |
| `Page.captureScreenshot` jpeg q95 (recording stills, result card) | `recording.rs:370` |
| `Page.startScreencast`, `stopScreencast`, `screencastFrameAck`, event `Page.screencastFrame` (live frames, recording) | `session.rs:619,2117,2423-2425,2469,2483,1936`; `recording.rs:596,598` |
| Paint keeper: a 16 px cast, every 1000th frame, on a second session of the same tab (`keep_painting`) so a background tab composites | `session.rs:1171,1175,1198,1217`; params `session.rs:168` |
| `Page.navigate` to `about:blank`, then `Runtime.evaluate` writing the recording result card | `recording.rs:248,280` |

### Secrets gating (image side)

All gating is engine-side state, and only three CDP touch points depend on it:

- `Shared` flags `frames_withheld`, `frames_sealed`, `cursor_hidden`, `images_held`, plus `grant` (`session.rs:328-340,708-736`). `frames_withheld()` is true for `frames_withheld`, `frames_sealed`, `cursor_hidden` or a scoped run (`session.rs:708-710`); `hold_images` sets `frames_sealed` as well as `images_held`, and `CdpPage::screenshot` reads `images_held` itself.
- Frames: `on_screencast_frame` always acks (`session.rs:2080-2127`) and delivers to `on_frame` only when not withheld (`session.rs:2501-2503`); recording keeps its last clean frame (`recording.rs:168-170,361-388`).
- Screenshots: `CdpPage::screenshot` refuses when scoped or `images_held` (`page/mod.rs:1535-1546`); `Agent::image` (`fastbrowse-agent/src/agent/driving.rs:872-900`) is the single place any model image is taken, takes a `glance` observation in parallel with the capture, and drops the image if the glance reveals a secret or an address credential.
- `Page::withhold_frames`/`hold_images` (`fastbrowse-core/src/page.rs:942,947`) are called from `fastbrowse-agent/src/agent/mod.rs:270,515`, `driving.rs:275,1064` and `fastbrowse-run/src/lib.rs:1505`.
- The cursor overlay is hidden around a model screenshot by page script (`cursor.rs`, `page/mod.rs:1548`).

An embedded host that hands frames out by another route (`webContents.capturePage`, `paint` events) bypasses this gate; the invariant in AGENTS.md already carves out embedders that hold the browser, so a host must route its frames through `on_frame`/`FrameTap` or give the engine the only frame path.

### Downloads, PDFs, file choosers

| Item | Where |
|---|---|
| `Fetch.enable` patterns: Document at Response stage always, Document at Request stage when scoped (`download_pattern`, `scope_pattern`) | `session.rs:158,164,1427` |
| event `Fetch.requestPaused` -> decide, then `Fetch.continueRequest` or `Fetch.failRequest` (scope refusal as `ERR_ABORTED`) | `session.rs:1937,2160-2184,2560` |
| `Fetch.getResponseBody` (download/PDF bytes, over the socket whole) | `session.rs:2587` |
| event `Page.downloadWillBegin` (blob:/data:, and a `download` attribute on a response `Fetch` did not read; bytes read back with `callFunctionOn` in an isolated world, 16 MiB chunks) | `session.rs:1938,2125,2618-2669` |
| `Fetch.disable` at teardown (best-effort) | `session.rs:675`; `extension/protocol.rs:43` |
| `Page.setInterceptFileChooserDialog`, event `Page.fileChooserOpened` | `session.rs:1452,1914` |

No `Browser.setDownloadBehavior` is sent. The engine never needs a host filesystem path.

### Dialogs

`Page.javascriptDialogOpening` and `Page.javascriptDialogClosed` events (`session.rs:1896,1928`), `Page.handleJavaScriptDialog` (`session.rs:1563`). Dialog acceptance is a classified action: the agent asks Jev and code refuses irreversible ones (`fastbrowse-agent/src/agent/acting.rs:448-466`, `dialog_question` in `fastbrowse-agent/src/agent/helpers.rs:41`); that gate is above `Page` and issues no CDP.

### Liveness

`Browser.getVersion` with no session (`cdp.rs:556`), and `Runtime.evaluate` `1`/`0` probes on the page session (`cdp.rs:545,567`). These decide `PageUnresponsive` vs `BrowserUnresponsive`.

## 2. What ties the engine to a remote debugging websocket

1. **The browser address is a `ws(s)://` URL string.** `BrowserConnection.cdp_url` (`fastbrowse-core/src/models.rs:996`, documented as a `ws://` or `wss://` URL) is the only thing `BrowserSession::open` receives; it calls `Cdp::connect(&url)` (`session.rs:530`). Extension mode is a second scheme on the same string (`fastbrowse-extension:`, `extension/mod.rs`, branch at `cdp.rs:244-246`). `session.rs:472,1147` test the scheme prefix to change behaviour.
2. **`Cdp` is a concrete struct, not a trait.** `Cdp::connect` (`cdp.rs:243`) and `connect_extension` (`cdp.rs:346`) both build the same `Inner` with an `mpsc` of `Outgoing::Text(String)` and a reader task that parses JSON `Incoming`. The real seam is therefore "a duplex of CDP JSON text frames", not a Rust interface. Websocket-only parts: ping/pong keepalive (`cdp.rs:327`), the 100 MiB frame limit (`cdp.rs:65`), TLS provider install, handshake error mapping and `APPROVAL_HINT` text (`cdp.rs:57,229-241`).
3. **Browser-level methods are assumed.** Roughly twenty call sites send `Target.*` with `session = None`. A host with one page and no browser target has to synthesise these (the extension shim does: `extension/shim.rs:25-40,268-362`).
4. **Flat sessions with string ids.** Every page command carries a `sessionId`; child frames and popups are separate sessions found through `Target.attachedToTarget`; per-session state (`prepared_sessions`, `frame_parents`, `frame_sessions`, `documents`, `main_worlds`) is keyed by session id (`session.rs:1850-1866`).
5. **Event order matters.** `cdp.rs:1-10` promises handlers see events in socket order and before the reply that follows. Settling, popup adoption and download capture depend on it.
6. **A second session on the same target.** The paint keeper (`session.rs:1175`) and the blank-page probe (`session.rs:1298`) attach again. Impossible under `chrome.debugger` (one client per tab; the extension runs one cast per tab instead, `session.rs:1160-1172`). Unconfirmed for an Electron `webContents.debugger`: Electron rejects a second `attach()` on the same `Debugger` object, but whether a second CDP session can be opened through `Target.attachToTarget` on that one client has not been tested (`docs/research/desktop-shells.md`, section 7).
7. **Pause-on-start popups.** The scoped gate relies on `waitForDebuggerOnStart` plus `Fetch.enable` before `Runtime.runIfWaitingForDebugger` (`session.rs:1427-1431`, `docs/design.md` "Attached windows").
8. **Process and URL assumptions outside `Cdp`.** `fastbrowse-run` resolves `cdp_port` by HTTP `GET /json/version` (`fastbrowse-run/src/lib.rs:564-595`; same in `fastbrowse-browser/src/adapters/local_chrome.rs:565-583` and `fastbrowse-browser/src/adapters/browser_use_cloud.rs:296-323`). `is_loopback(cdp_url)` (`lib.rs:698`, used `:1517`) decides whether the cursor is drawn. `Owned::Handed` vs `Owned::Extension` vs local Chrome vs cloud (`lib.rs:895-960`) decide who closes the browser.
9. **Whole bodies over the socket.** Downloads and PDFs use `Fetch.getResponseBody` and are bounded by `max_download_bytes` (`session.rs:149-153`); a transport with a frame limit needs chunking (extension: 64 MiB, `extension/protocol.rs:28`).
10. **Real Chrome semantics for input and focus.** Trusted `Input.*`, focus emulation and background tabs not painting (`session.rs:1155-1200`) are Blink/Chrome facts, not transport facts; any Chromium-based embedded host keeps them, a non-Blink host does not.

## 3. The seams that exist today

- **`Page` trait** (`fastbrowse-core/src/page.rs:832`): the agent's only view of a browser. Implemented by `CdpPage` (`page/mod.rs:2258`), `FetchedPage` (`fastbrowse-run/src/fetch/mod.rs:453`, HTTP with no browser) and many test fakes. It is high level (`observe`, `act`, `screenshot`, `capture`, `withhold_frames`, `hold_images`, `lifecycle_mark`), so a host that implements `Page` directly skips CDP entirely, but must then reproduce snapshot indexing, settling, hit-testing, secret masking, download capture and the dialog/popup state that `CdpPage` + `BrowserSession` hold (about 17k lines in `fastbrowse-browser`). That is the wrong place for a host to plug in.
- **`ArtifactSink`** (`fastbrowse-core/src/models.rs:1254`), **`SecretResolver`** (`:1240`), **`CheckAccess`**, **`FrameTap`/`FrameHandler`**, **`OnStop`** (`session.rs:187-204`): already host-pluggable callbacks around the session.
- **`Host`** in `fastbrowse-run` (`lib.rs:145-162`): `open_browser` (a callback that returns a `cdp_url` lazily, `lib.rs:910-921`), `on_frame`, `browser_api_key`. This is the existing embedder hook, but it still returns a websocket string.
- **Extension relay (ADR 0005)**: the one non-websocket transport. `extension/shim.rs` presents the extension as a browser-level CDP endpoint (`Endpoint { commands, replies }`, `shim.rs:524-528`), reached by a unix socket to `fastbrowse native-host` (`extension/host.rs`), allow-listed by `extension/protocol.rs` `ALLOWED_METHODS`. It shows what a transport must emulate: `ANSWERED` browser-level methods (`shim.rs:25-40`), synthetic `fbx-tab-N` target ids and `fbx-session-N` sessions (`shim.rs:47-52`), re-emitted `Target.*` events (`shim.rs:410-505`) and `Fastbrowse.stoppedByUser` (`extension/mod.rs`). The cost is `over_extension()` branches in `session.rs` (`:472,665,1160,1213,2318`) and one `starts_with(SCHEME)` in `Cdp::connect`.
- **Missing:** no `trait Transport` in the browser crate. (`fastbrowse-cli/src/serve.rs:40` and `fastbrowse-clients/src/http.rs:205` have unrelated `Transport` traits for JSON-RPC and HTTP.)

## 4. What an in-process or embedded-host transport must provide

The smallest change is to turn the `Outgoing`/`Incoming` text duplex into a trait and leave everything above it alone. Proposed shape (design sketch, not in the repo):

```text
trait CdpTransport {
    fn send(&self, frame: String) -> Result<()>;      // {"id","method","params","sessionId"?}
    fn recv(&mut self) -> Option<String>;              // reply, event, or {"closed": why}
}
```

`Cdp::connect_extension` already is this, minus the trait. A host then implements, in order of cost:

1. **Framing and ids.** Replies by `id`; events by `method` + optional `sessionId`, delivered in order, replies after the events that preceded them. Close signalled once, with a reason (`cdp.rs:166-200` closed state).
2. **The page commands in section 1**, relayed unchanged to the page's DevTools agent. Electron `webContents.debugger.sendCommand(method, params, sessionId)` and `debugger.on('message', (e, method, params, sessionId))` accept a `sessionId` (`debugger.md` gives no version for it). A CEF host would use `CefBrowserHost::SendDevToolsMessage`/`CefDevToolsMessageObserver`; whether child `sessionId`s pass through that API is unconfirmed (`desktop-shells.md`, section 7), so a CEF pump is not known to be thin. A host that does not speak CDP (WebView2 `CallDevToolsProtocolMethod` does, WKWebView does not) cannot use this engine without reimplementing section 1.
3. **Browser-level emulation**, as `extension/shim.rs` does, for a host where one `webContents` or `CefBrowser` is the whole world: `Target.setDiscoverTargets`, `Target.getTargets`, `Target.getTargetInfo`, `Target.createTarget`, `Target.attachToTarget`, `Target.activateTarget`, `Target.closeTarget`, `Target.detachFromTarget`, browser-level `Target.setAutoAttach`, `Browser.getVersion`, with stable target ids, and `Target.attachedToTarget`/`targetInfoChanged`/`targetDestroyed` events. Whether a host needs this emulation at all depends on two points that are not confirmed. Electron's `Debugger` client is trusted, so it may serve `Target.attachToTarget` itself (`desktop-shells.md:23`). Over Electron's DevTools port, `Target.createTarget` fails because `CreateNewTarget` returns `nullptr` (`desktop-shells.md:24`); `session.rs:1384` (`open_owned_tab`) is the only place the engine sends it, so a run that opens its own tab fails there while an `attach` run, which never sends it, works. Popups need the host's window-open hook (Electron `setWindowOpenHandler` / `did-create-window`, CEF `OnBeforePopup`) to create and attach the new contents and emit a paused `attachedToTarget` with `waitingForDebugger:true`, then honour `Runtime.runIfWaitingForDebugger`. Without the pause, a scoped run's first-request gate has a hole (`session.rs:1427-1431`); the extension has the same hole, so `fastbrowse-run/src/lib.rs:499-507` refuses a scoped run on the extension outright.
4. **Frames and OOPIFs.** `Target.setAutoAttach {flatten:true}` on the page and `attachedToTarget` for each iframe/worker target with parent `sessionId`. Chromium delivers these with site isolation on; whether Electron's debugger and CEF's `SendDevToolsMessage` forward child `attachedToTarget` events with a parent `sessionId` is unconfirmed; with `--disable-site-isolation-trials` same-process frames come through `Page.getFrameTree`/`createIsolatedWorld` only, which the engine also handles.
5. **Interception.** `Fetch.enable` with `Response`-stage patterns, `requestPaused`, `getResponseBody`, `continueRequest`, `failRequest`. Electron's debugger is assumed to support Fetch (unconfirmed); `session.webRequest` is not a substitute because it cannot read bodies.
6. **Screencast.** `Page.startScreencast` and ack. Electron's offscreen or `capturePage` paths are not CDP; use the debugger's. If the host hides the window, `Emulation.setFocusEmulationEnabled` and a paint source are needed. The paint keeper's second session has to be mapped to a second cast on the same session or dropped (as the extension did).
7. **Second attach on the same target.** Either allow it, or let `show()`/`still_blank()` take a `capabilities().second_session == false` path (`over_extension()` is today's flag).
8. **Dialogs and file choosers.** `Page.javascriptDialogOpening`/`handleJavaScriptDialog` and `Page.setInterceptFileChooserDialog`/`fileChooserOpened`; whether Electron's debugger still raises these when the host handles `dialog` or `will-prevent-unload` itself is unconfirmed.
9. **Liveness.** A cheap `Browser.getVersion` answer, or the equivalent "host process is alive" signal (the extension shim answers it with a round trip, `cdp.rs:365`).
10. **Lifetime and ownership.** Who creates and closes the `webContents`, what "own tab" means (`Owned::Handed` in `lib.rs:895-960`), `foreground`, and the user-stop signal (`OnStop`, `STOPPED_EVENT`).
11. **No websocket-flavoured config.** `BrowserConnection` needs a non-URL variant (an opaque host handle) so `cdp_url`, `is_loopback`, `/json/version` and the `remote` flag stop being the only way in. `is_loopback` and the redaction learning of `cdp_url` (`lib.rs:913-919`) should key on the variant.

Cost notes: no change is needed in `fastbrowse-agent` or `Page` for a transport swap; snapshot.js, capture.js, cursor.js and autoconsent run as page scripts and need only `Runtime.evaluate` plus `Page.addScriptToEvaluateOnNewDocument` (`session.rs:56-80,455-470`). The work is the trait extraction in `cdp.rs` (about 130 lines of connect code duplicated between `connect` and `connect_extension`), moving the `over_extension()` branches to capability flags, and the target/session emulation, which would be the extension shim's job again unless the host can expose real targets. Whether it is needed, and so its size, is not known until the two points in item 3 are tested.

## 5. Where #1544's session API sits

#1544 wraps `chat_loop` and `dispatch` in `fastbrowse-run`/`fastbrowse-agent`, above `Page`. It does not touch this seam:

- `open` constructs what `run_task` constructs today up to the loop: it resolves `Host`/`BrowserConnection` (`fastbrowse-run/src/lib.rs:895-960`), opens `BrowserSession` and `CdpPage` (`lib.rs:1503-1525`), and holds them in a session table instead of tearing them down. The transport choice (websocket, extension, an embedded host) is an `open` option and is invisible to `act`, `done`, `give_up` and `close`.
- `act` feeds the same `Action` batch into `Page::act`/`observe`; the gates (`acting.rs:157` authorization, `driving.rs:872-900` images, secret blanking in render) stay in the agent crate, so they hold whichever transport the session uses and whoever drives.
- Per-session state that the seam already isolates: `BrowserSession` "holds no global state, so many sessions can run in one process" (`session.rs:435` doc), and owns only its tabs. Multiple concurrent API sessions on one browser therefore work with the websocket transport (one `Cdp` per session, each owning its tabs) and with the extension, whose host tags each run's lines with its connection id (`extension/host.rs:4`) and whose background script gives each tab one owning run (`extension/background.js:14-16,67,136`). What the extension rules out is two sessions on the same tab (one client per target, `extension-cdp-coverage.md`). A single `webContents` host has one tab, so it holds one session at a time.
- Lifetime hazards that only the seam can answer: a dropped client must run `BrowserSession::close` (teardown at `session.rs:587-700`, `OpenGuard` at `:440` is the existing drop pattern); a handed browser must never be closed (`Owned::Handed`); pop-up pause and `Fetch` state live in the `Cdp` connection, so an idle session holds a websocket (keepalive at `cdp.rs:327`) or an extension attachment and its infobar. The idle timeout in #1544's open questions is really the idle timeout of that connection.
- Embedded hosts make #1544 more useful: a host (Electron app) can `open` a session on its own `webContents` and drive it with its own model, with the engine's gates and quote checks still server-side. That needs the opaque-host-handle variant of `BrowserConnection` from section 4, so `open` can accept it over the protocol (`protocol/schema.json`) or in-process only (`fastbrowse-py/src/host.rs`, napi `fastbrowse-node`). A host handle cannot cross JSON-RPC, so over MCP/serve an embedded session must be created host-side and addressed by id.
