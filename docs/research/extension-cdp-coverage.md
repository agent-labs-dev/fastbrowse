# CDP coverage under a Chrome MV3 extension backend

Research for #786, feeding the extension backend in #630. It lists every CDP method and event fastbrowse uses, says whether `chrome.debugger` allows it from an extension, which extension API can stand in, and what breaks a run.

Code read: `origin/main` at `c89639b9b`. Only `crates/fastbrowse-browser` sends CDP. No other crate does, and no code calls the `Accessibility`, `DOMSnapshot`, `Browser.setDownloadBehavior` or `Page.printToPDF` methods, and the engine no longer sends `SystemInfo.getProcessInfo`. The element tree, hit tests and geometry all run as page JavaScript through `Runtime.evaluate` (`page/scripts.rs`, `page/mod.rs`, `js/`), and the agent cursor is drawn by the page too (`cursor.rs`, `js/cursor.js`).

## How chrome.debugger differs from a DevTools socket

Sources: the [API reference](https://developer.chrome.com/docs/extensions/reference/api/debugger) and Chromium `main` files [`chrome/browser/extensions/api/debugger/debugger_api.cc`](https://source.chromium.org/chromium/chromium/src/+/main:chrome/browser/extensions/api/debugger/debugger_api.cc) (`debugger_api.cc` below), `content/browser/devtools/render_frame_devtools_agent_host.cc` (`rfdah.cc`), `content/browser/devtools/protocol/target_handler.cc` (`target_handler.cc`), and `page_handler.cc`, `browser_handler.cc`, `emulation_handler.cc` and `dom_handler.cc` in the same folder.

1. **No browser target.** An extension attaches to `{tabId}`, `{targetId}` or `{extensionId}`. Only the Perfetto UI extension may attach to the `"browser"` target (`ExtensionIsTrusted`, `debugger_api.cc`). So every command runs on a tab's root session or on one of its child sessions. fastbrowse sends its `Target.*` and `Browser.getVersion` calls with no session (`session_id: None`), which means browser level, and none of those can stay as they are.
2. **The Target domain is in auto-attach-only mode.** `rfdah.cc` creates the tab's `TargetHandler` with `AccessMode::kAutoAttachOnly` unless the client is trusted. In that mode `target_handler.cc` answers "Not allowed" to `setDiscoverTargets`, `attachToTarget`, `createTarget`, `activateTarget` and `getTargets`. `getTargetInfo` works only for the session's own target, and `closeTarget` works only for the own target or an auto-attached one. `setAutoAttach` (with `flatten`) and `detachFromTarget` work.
3. **Flat child sessions** have been supported since Chrome 125 (API reference, `DebuggerSession.sessionId`). OOPIF and worker sessions from `Target.setAutoAttach {flatten:true}` reach `onEvent` with `source.sessionId`, and `sendCommand` accepts the same field.
4. **Restricted targets.** `ExtensionMayAttachToURL` and `ExtensionMayAttachToRenderFrameHost` (`debugger_api.cc`) refuse the following: chrome:// and other WebUI pages (the new tab page included), chrome-untrusted:// and devtools:// pages, any other extension's chrome-extension:// URL, file:// unless the user allows file access, Web Store pages (`IsRestrictedUrl`), hosts blocked by the ExtensionsSettings policy, privileged WebContents, and the PDF content frame. The check runs on **every frame in the tab**: one cross-extension iframe anywhere in the page makes the whole tab unattachable, with the PDF viewer and MimeHandlerView guests exempt when attaching. An attached session is still lost when the viewer opens in its tab, with `target_closed` (seen on Chrome for Testing 160, #1945). `rfdah.cc` (`OnNavigationRequestWillBeSent`, `RevalidateSessionAccess`) force-detaches a session as soon as the tab navigates to such a URL or gains such a frame. Child targets the extension may not see are hidden: their `attachedToTarget` is dropped, and the target is resumed and detached (`debugger_api.cc`, around lines 983 to 1075).
5. **One client per extension per target** (`kAlreadyAttachedError`). A second session on the same tab is impossible.
6. **Other limits.** The client is untrusted (`IsTrusted` is false, and V8 runs in `kUntrusted` mode), `MayWriteLocalFiles` is false, and `MayReadLocalFiles` follows the file-access toggle. The infobar "<extension> started debugging this browser" appears unless the extension is installed by policy or Chrome runs with `--silent-debugger-extension-api`. If the user dismisses it, the extension detaches. This infobar takes the place of the remote-debugging approval dialog in #630. It does not remove the warning.
7. The documented domain list is Accessibility, Audits, CacheStorage, Console, CSS, Database, Debugger, DOM, DOMDebugger, DOMSnapshot, Emulation, Fetch, IO, Input, Inspector, Log, Network, Overlay, Page, Performance, Runtime, Storage, Target, Tracing, WebAudio and WebAuthn. `Browser` is not on it. The source has no domain allowlist: it gates each handler instead, as described above.

Legend: **Yes** means allowed as fastbrowse sends it. **Moved** means it works once sent to the tab session instead of the browser. **No** means refused. Paths are under `crates/fastbrowse-browser/src`.

## Navigation and lifecycle

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Page.enable`, `Runtime.enable`, `DOM.enable`, `Network.enable` | `session.rs` `ENABLE_DOMAINS` (`:148`), `prepare_session` (`:1403`, `:1434`, `:1494`) | Yes | none needed |
| `Page.navigate` | `page/mod.rs:1756`, `recording.rs:248` (result card, about:blank) | Yes for web and about:blank; top-frame data: URLs are refused (ERR_ABORTED). Restricted URLs fail in `PageHandler::Navigate` (`page_handler.cc`), and when a page itself goes to one, the session detaches | `chrome.tabs.update(tabId,{url})` can open some chrome:// pages, but the run cannot see them |
| `Page.getNavigationHistory`, `Page.navigateToHistoryEntry` | `page/act.rs:1725,1739`, `page/mod.rs:990` | Yes | `chrome.tabs.goBack` (no entry ids) |
| `Page.setLifecycleEventsEnabled`, events `Page.lifecycleEvent`, `frameAttached`, `frameNavigated`, `frameRequestedNavigation`, `frameStartedLoading`, `frameStoppedLoading`, `navigatedWithinDocument`, `frameDetached` | `session.rs:1441`, `:1719-1782` | Yes | `chrome.webNavigation` events, coarser |
| `Page.addScriptToEvaluateOnNewDocument` (main world and `worldName`) | `session.rs:1443,1483` | Yes | `chrome.scripting.registerContentScripts` with `runAt: document_start`, in a MAIN or ISOLATED world |
| `Page.getFrameTree`, `Page.createIsolatedWorld` | `session.rs:1351,1354,1981,2618`, `page/mod.rs:1663,1667`, `cursor.rs:109,113` | Yes | `chrome.scripting.executeScript` with `world: ISOLATED` |
| `Page.javascriptDialogOpening` / `Closed`, `Page.handleJavaScriptDialog` | `session.rs:1896,1928,1563` | Yes | none: no extension API answers an alert or confirm dialog |

## Script, DOM and the element tree

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Runtime.evaluate` (snapshot, hit tests, geometry, cursor, liveness probe, recording result card) | `page/mod.rs:2126-2178`, `page/act.rs:134,853`, `session.rs:1302-1365,1987,2624`, `cursor.rs:128`, `cdp.rs:545,567`, `recording.rs:280` | Yes (V8 untrusted mode, normal evaluation works) | `chrome.scripting.executeScript` (all frames, MAIN or ISOLATED world). This needs host permissions and cannot reach a context by id |
| `Runtime.addBinding`, event `Runtime.bindingCalled` | `session.rs:1442,1925` | Yes | content script plus `chrome.runtime.sendMessage` |
| `Runtime.releaseObject`, events `Runtime.executionContextCreated`, `executionContextDestroyed`, `executionContextsCleared` | `page/act.rs:857`, `session.rs:2234,2629`, `:1686-1716` | Yes | n/a |
| `DOM.describeNode` (frame behind a hit) | `page/act.rs:856` | Yes | read the iframe's `src` from JS, or `webNavigation.getAllFrames` |
| `DOM.resolveNode` (turn the file chooser's `backendNodeId` into an object) | `session.rs:2217` | Yes: `dom_handler.cc` holds no DOM commands, so the renderer's inspector answers and no client check applies | none: a content script cannot map a backend node id to an element |
| `Runtime.callFunctionOn` (store the chooser's input in the page registry; read a `blob:` or `data:` download back in an isolated world) | `session.rs:2223,2648,2669` | Yes, handled by V8 in the same untrusted mode as `Runtime.evaluate` | `chrome.scripting.executeScript` for the page registry write. A blob object id has no other route |
| `Runtime.runIfWaitingForDebugger` | `session.rs:1431,2003,2020,2356,2365` | Yes on child sessions | n/a |

## Input

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Input.dispatchMouseEvent` (click, move, wheel, drag) | `page/act.rs:302,1492,1821,1845,2009,2200,2307,2312` | Yes. The events are trusted (`isTrusted`), as they are today | none: script-built events are untrusted |
| `Input.dispatchKeyEvent`, `Input.insertText` | `page/act.rs:1454,1459,1222` | Yes | none |
| `Input.cancelDragging` | `page/act.rs:2274,2299` | Yes. Drags that carry files need file access (`input_handler.cc`) | none |

## Screenshots, screencast and recording

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Page.captureScreenshot` | `page/mod.rs:1561`, `recording.rs:370` | Yes when taken from the surface, which is the default. `fromSurface:false` needs a trusted client (`page_handler.cc`) | `chrome.tabs.captureVisibleTab`: visible tab only, rate-limited, needs `<all_urls>` |
| `Page.startScreencast`, `stopScreencast`, `screencastFrameAck`, event `screencastFrame` | `recording.rs:596,598`, `session.rs:619,1936,2117,2469,2483` | Yes for the page. Casting the browser window is refused (`page_handler.cc`) | `chrome.tabCapture` / `getMediaStreamId` plus an offscreen document (video, not JPEG frames) |
| Paint keeper: a second `Target.attachToTarget` on the same tab to run a one-frame cast (`show`, `wake`) | `session.rs:1171,1175,1198,1217`, params at `:168` | **No**: `attachToTarget` is refused, and a second client gives `kAlreadyAttachedError` | Run the keep-painting cast on the one session, or rely on focus emulation alone |
| `Emulation.setFocusEmulationEnabled` | `session.rs:1466` | Yes | none |
| `Emulation.setDeviceMetricsOverride` (width and height from the task's `viewport`, top-level session only) | `session.rs:1468-1478` | Yes: `emulation_handler.cc` has no client check, and the override is cleared when the client detaches | `chrome.windows.update({width, height})` resizes the user's whole window, which also changes its other tabs |
| `Page.getLayoutMetrics` (screenshot clip) | `page/mod.rs:1560` | Yes | JS `visualViewport` |

## Frames, targets and popups

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Target.setDiscoverTargets` | `session.rs:554,560` | **No** | `chrome.tabs.onCreated` (`openerTabId`), `onUpdated`, `onRemoved`, `webNavigation.onCreatedNavigationTarget` (`sourceTabId`) |
| `Target.getTargets` | `session.rs:1223` | **No** | `chrome.debugger.getTargets()` (has `tabId`, `url`, `title`, `attached`) or `chrome.tabs.query` |
| `Target.createTarget` (`background`) | `session.rs:1384` | **No** | `chrome.tabs.create({url, active:false})`, then `debugger.attach` |
| `Target.attachToTarget` (`flatten`) | `session.rs:1175,1279,1298,1387,2264` | **No**. The extension host also checks the target (`SendMessageToBackend`) | `chrome.debugger.attach({tabId})`, once for each tab |
| `Target.setAutoAttach` on the browser (popup pause with `filter: page`) | `session.rs:569` | **No**: there is no browser session, and the tab auto-attacher does not cover new tabs | none that pauses a new tab before its first request |
| `Target.setAutoAttach` on a page (OOPIFs, workers) | `session.rs:1444`, teardown `:679,688` | Yes (Chrome 125+). Hidden children are dropped | n/a |
| `Target.detachFromTarget` | `session.rs:1307,2021,2319,2366` | Yes for child sessions. Use `chrome.debugger.detach` for tabs | n/a |
| `Target.getTargetInfo` (by id, from the browser) | `session.rs:775,784,2291` | **Moved**: works only for the session's own target, sent on that tab's session | `chrome.tabs.get(tabId).url`, which still answers while the renderer is hung |
| `Target.activateTarget` | `session.rs:1140` | **No** | `chrome.tabs.update({active:true})` plus `chrome.windows.update({focused:true})` |
| `Target.closeTarget` | `page/mod.rs:1730`, `session.rs:663,2334` | Yes for the own or an auto-attached target only | `chrome.tabs.remove` |
| events `Target.attachedToTarget`, `detachedFromTarget`, `targetInfoChanged`, `targetDestroyed` | `session.rs:1850-1895`, `cdp.rs:645` | Only child sessions arrive, filtered and synthesized by the extension host. No browser-wide stream exists | `chrome.tabs` / `webNavigation` events |
| event `Page.windowOpen` | `session.rs:1718` | Yes | `webNavigation.onCreatedNavigationTarget` |

## Downloads, PDF and file choosers

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Fetch.enable` (Document requests at the Response stage, plus the Request stage for scoped runs) | `session.rs:1427`, patterns `download_pattern` `:158` and `scope_pattern` `:164` | Yes, for the tab and its auto-attached children | `declarativeNetRequest` can block but not read |
| event `Fetch.requestPaused`, `Fetch.continueRequest`, `Fetch.failRequest`, `Fetch.disable` (teardown, best-effort) | `session.rs:1937,2177,2184,2560,675` | Yes | DNR block rules for scope refusal |
| `Fetch.getResponseBody` (download capture) | `session.rs:2587` | Yes | `chrome.downloads` reports the file and its path but cannot read the bytes. A `fetch()` from the extension with the user's cookies can re-download them |
| event `Page.downloadWillBegin` (`blob:` and `data:` downloads, which `Fetch` never pauses, and a `download` attribute that saves a response `Fetch` let through as a page; the bytes are read back with `Page.createIsolatedWorld`, `Runtime.evaluate` and `Runtime.callFunctionOn`) | `session.rs:1938,2125,2618-2669` | Yes: `PageHandler::DownloadWillBegin` (`page_handler.cc`) sends it to any session with `Page` enabled, and the code records that Chrome for Testing 1255 announced these downloads through `chrome.debugger` | `chrome.downloads.onCreated` sees the download but not its bytes |
| `Page.setInterceptFileChooserDialog` (`enabled:true`, no `mode`), event `Page.fileChooserOpened` (the opener's input is kept so the agent can offer it as the upload) | `session.rs:1452,1914`, `pin_chooser` `:2217` | Yes in this form: `SetInterceptFileChooserDialog` (`page_handler.cc`) selects the legacy mode with no client check. Only `mode:"handle"` and `Page.handleFileChooser` need `MayReadLocalFiles` and `MayWriteLocalFiles`, and fastbrowse uses neither: it builds the `File` in page script. Best-effort in the extension relay (`BEST_EFFORT` in `extension/protocol.rs`) | none: with the chooser not intercepted, the click opens a native picker in the user's browser |
| Saving to disk | none (a response the run kept is failed with `Aborted` so Chrome saves no second copy; a `blob:` or `data:` download, or a file a `download` attribute saves, is saved by Chrome as well) | `Browser.setDownloadBehavior` is refused because `MayWriteLocalFiles` is false (`browser_handler.cc`). fastbrowse does not call it | `chrome.downloads.onCreated` with `cancel`/`erase` to stop the duplicate save in the user's profile |

## Network

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Network.setBypassServiceWorker` | `session.rs:1495` | Yes | none |
| events `Network.requestWillBeSent` (Fetch, XHR and Script only), `responseReceived`, `dataReceived`, `loadingFinished`, `loadingFailed` | `session.rs:1783-1848` | Yes | `chrome.webRequest` (observe only) |

## Browser and system

| Method | Where | chrome.debugger | Non-CDP cover |
|---|---|---|---|
| `Browser.getVersion` (liveness check, browser level) | `cdp.rs:556` | **Moved**: the tab session's `BrowserHandler` answers it, though the docs do not list the domain. In an extension the transport itself shows liveness | `navigator.userAgentData`, `chrome.runtime` port liveness |

`SystemInfo.getProcessInfo` is no longer sent. The desktop cursor overlay it once served is now drawn by the page in an isolated world (`cursor.rs`), so it needs no browser pid. The extension shim still answers the method with an error (`extension/shim.rs:277`) for older callers.

## Gaps that break a fastbrowse run, and how the code answers each

1. **Transport (closed).** Browser-level traffic (`session_id: None`) has no browser target to reach. `extension/shim.rs` presents the extension as a browser-level CDP endpoint: it answers `ANSWERED` methods itself (`shim.rs:25-40`), maps `Target.*` to `chrome.tabs` and `chrome.debugger`, and relays the rest over native messaging to the host (`extension/host.rs`). Prior art: Puppeteer's `ExtensionTransport` and the Playwright MCP bridge extension both relay CDP over `chrome.debugger`.
2. **Scoped popup gate (refused).** Scoped runs rely on browser `setAutoAttach {waitForDebuggerOnStart}` so a popup's first request cannot go out before Fetch blocks it. Nothing can replace that pause: by the time `tabs.onCreated` arrives and `debugger.attach` runs, the first request may already be on the network. The code refuses the combination: `fastbrowse-run/src/lib.rs:499-507` rejects `allowed_origins` with the extension. A `declarativeNetRequest` rule set would be the way to lift the refusal; nothing uses `declarativeNetRequest` today.
3. **Restricted tabs and frames.** A user's tab cannot be attached while it shows chrome://newtab or another WebUI page, or while any frame in it comes from another extension (password managers and Grammarly-style iframes). The session is also dropped mid-run when such a frame appears or the page moves to one. Workaround: open run-owned tabs with `chrome.tabs.create`, navigate a WebUI tab with `tabs.update` before attaching, and treat `onDetach` as a recoverable "page became restricted" error that names the cause. The Bitwarden adapter's inline menu is one such iframe, so check it.
4. **Background painting (closed).** The paint keeper needs a second session, which an extension cannot have. Under the extension it runs as one cast per tab instead: `keep_painting` casts on the tab's own session unless a live-frame cast or recording is already running there (`session.rs:1160-1172`). Focus emulation stays on.
5. **Infobar.** The approval dialog becomes the "started debugging this browser" bar on every attached tab. Dismissing it ends the run. Only policy install or `--silent-debugger-extension-api` hides it.
6. **Downloads land in the user's profile.** CDP capture still works, but Chrome then saves the file too, maybe with a Save As prompt. Cancel or erase it through `chrome.downloads`, or fail the request after capture.
7. **Hung renderer recovery.** `active_url` (`session.rs:783`) uses browser-level `getTargetInfo`, and `wedged` (`cdp.rs:545-567`) probes with `Runtime.evaluate` and a browser-level `Browser.getVersion`. The shim answers both (`shim.rs:25-40`), and opening a replacement tab goes through its `Target.createTarget`.

Everything else (Runtime, DOM, Input, Page navigation, dialogs, file chooser interception, screenshots, screencast, Emulation, Fetch, Network, OOPIF child sessions on Chrome 125+) works as it is, sent on the tab's session.
