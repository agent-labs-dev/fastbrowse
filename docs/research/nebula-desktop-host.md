# Nebula desktop as a host for a fastbrowse browser pane

Ticket: agent-labs-dev/fastbrowse#1676 (part of #1673). Source read: `agent-labs-dev/nebula-desktop` at `origin/main` 0569f3e8 (2026-12-11), read with `git show` and `git grep` after a fetch. The local checkout was 14 commits behind, so every path and line below is the `origin/main` version, not the working tree. Paths are relative to `apps/desktop/` unless they start with `.github/`, `apps/`, `libs/`, `packages/` or `tools/`, or name `bun.lock`. Nothing was checked out or changed there.

## Shell and version

- Electron `^45.5.0`, locked at 45.5.0 (`apps/desktop/package.json:81`, `bun.lock:2369`). Packaged with electron-builder `^26.18.0` (`package.json:82`), updated with electron-updater `^6.8.12` (`package.json:137`). The app is `nebula-desktop` 0.0.6 (`package.json:2-3`), entry `dist-electron/boot.js` (`package.json:5`).
- Not Tauri. TypeScript on Bun, with the Effect library (`effect` 4.1.6) in main. React 19 renderer.
- Monorepo: `apps/cli`, `apps/desktop`, and about 30 `packages/*` (daemon, host, harness, hitl, local-device, terminal and others).

## Process model and IPC

- Main process plus one renderer per window. Every window runs `contextIsolation: true`, `nodeIntegration: false`, `sandbox: true` (for example `src/electron-main/miniapps/popout.ts:232-238`, `surfaces/chat/chat-window.ts:92-94`).
- Child processes:
  - Local-device daemon: a Node child of the app binary, `process.execPath` with `ELECTRON_RUN_AS_NODE=1` and `ipc: true`, started from `dist-electron/daemon.js` (`src/electron-main/local-device/daemon-supervisor.ts:358-372`). It is asar-unpacked (`electron-builder.yml:15-18`). `apps/desktop/README.md:99` calls it "a Node child of the app, ADR-0178". Restarts are supervised (`local-device/daemon-child.ts:4-7`).
  - PTY host: `utilityProcess.fork(dist-electron/pty-host.cjs)` (`src/electron-main/terminal/capabilities.ts:35-39`).
  - Smaller exec calls: LibreOffice-style file preview (`files/office-preview-node.ts:65`), a Secure Enclave helper (`user-key/secure-enclave-keys.ts`).
- IPC, called the Bridge (`apps/desktop/docs/bridge.md:1-13`): each file in `src/shared/ipc/` declares a namespace of entries (`invokeExit`, `send`, `push`, `sync`, `syncExit`) with a channel name, an audience of windows and a schema. Main registers bodies through `electron-main/ipc/registrar.ts`. The preload exposes them as `window.nebula` through `contextBridge`.
- Sender checks: a request must come from a top-level frame on an app URL, in a window of the entry's audience, else `AudienceRefused` (`bridge.md:55-59`). Audiences include `app-window`, `app-surfaces` (the only one that sees the bearer token) and `capsule-family` (`bridge.md:103-113`).

## How web content is embedded today

- `WebContentsView`: only for miniapps. `popout.ts:221-251` makes a `BrowserWindow` whose top bar is the app's renderer, then adds a `WebContentsView` with no preload, `sandbox: true`, `contextIsolation: true`, and `session: deps.miniappSessionFor(owner)`. It is laid out under a fixed band (`popout.ts:254-264`). `docs/main/miniapps.md:77-83` states the intent: a third-party page that shares no cookies, storage, cache or permission answers with the app, and cannot speak the Bridge (`bridge.md:110-113`).
- Session partitions: `miniappPartition(userId)` returns `persist:miniapps-<hex user id>`, or the in-memory `miniapps-unclaimed` (`src/electron-main/miniapps/miniapp-sessions.ts:30-34`). It is persistent per account, cleared on that account's sign-out, with the last sign-out clearing every leftover under `Partitions` (`miniapps.md:46-56`). The app's own windows use `session.defaultSession` (for example `analytics/layer.ts:49`, `call-host/layer.ts:49`).
- Permission policy per session: `docs/main/permissions.md:5-10, 27-46`. Electron grants everything until a session has handlers, so the policy is installed first. `guardMiniappSession` guards each account's miniapp partition before its page loads, with consent answers held in memory (`permissions.md:31-43`).
- Navigation and window control: `miniapps/popout-navigation.ts` (`setWindowOpenHandler`, line 62). `setWindowOpenHandler` denies every new window and sends `https?:` links to the OS browser (`popout-navigation.ts:60-64`); separately, the mint's answer must name an `https` page or the open fails (`miniapps.md:84-87`).
- Iframes in the renderer, not a webview: a CSP allows `frame-src 'self' https: blob: data: nebula-page:` (`src/electron-main/csp/renderer-csp.ts:172-175`). The Browser Use "kept browser" is shown in an `<iframe src={liveUrl} sandbox="allow-scripts allow-same-origin allow-forms">` (`src/electron-renderer/features/hitl/browser-sign-in-card.tsx:363-370`; docs `docs/features/hitl.md:233-260`). Other iframes: `browse-card.tsx:102`, `website-sign-in-step.tsx:145`.
- `<webview>` tags and `BrowserView`: none. A grep for `webviewTag`, `<webview` and `BrowserView` across `apps/desktop/src` returns no code hit. In source files `WebContentsView` appears only in `popout.ts` (docs and `scripts/test-setup.ts:154` also name it).

## Existing browser pane or CDP use

- No in-app browser pane that Nebula controls. The agent's browser is remote (Browser Use, via `live_url` and `preview_url`), shown read-only or interactive in an iframe (`hitl.md:233-246`, `live-browsers.tsx:379-439`).
- `webContents.debugger`: no hit anywhere in `apps` or `packages`. No code attaches the in-process debugger.
- Remote debugging flag, dev only: `app.commandLine.appendSwitch("remote-debugging-port", ...)`, address `127.0.0.1`, and `remote-allow-origins`, only when `!isProdRuntime` (`src/electron-main/lib/app-host/main.ts:28-42`). Default port 9224 (`electron-main/config/dev-ports.ts:2`), derived per worktree. `scripts/cdp.ts:1-31` drives windows over raw CDP, and `tools/e2e/src/lib/launch/environments.ts` launches with it. A packaged build, which is the only one users run, has no CDP port.
- Computer use, not a browser: the daemon bundles `@trycua/cua-driver` 0.73.7 (`package.json:133`) to drive native apps and shows a glow and a Stop chip (`permissions.md:12-17`, `permissions/control-frame.ts`).

## Native or Rust code

- Rust: yes, indirectly. `scripts/pack-mac-cua-sdk.cjs` runs `rustup target add` and cargo for `libs/cua-driver/rust` for each mac arch (`pack-mac-cua-sdk.cjs:40-41, 81, 106-107`). `electron-builder.yml:29-33` ships the Cua Node-API addon and the Rust library it `dlopen`s, unpacked from the asar. No `.rs` or `Cargo.toml` is in the repo itself.
- Other native pieces: `uiohook-napi` compiled from patched source (`scripts/build-uiohook.ts`, `electron-builder.yml:19-23, 80-86`), `node-pty` prebuilds (`:24-28`), a Swift Secure Enclave helper (`apps/desktop/native/user-key/main.swift`, `package.json:15`), and a pinned `llama.cpp` server staged per OS and arch into `dist-native/llama.cpp` and shipped as a resource, so a packaged app downloads no runtime (`scripts/stage-llama-server.ts:1-14`). That script is the existing pattern for bundling a prebuilt executable.

## Platforms and build

- Release matrix (`.github/release-desktop-targets.json`): mac arm64 (Blacksmith), mac x64 (stable only, `macos-15-intel`), linux x64, windows x64, and linux arm64 as a one-off only (`full_release: false`). Workflow comment `release-desktop.yml:75-85`.
- Targets: mac `dmg` + `zip` (`electron-builder.yml:169-174`), Windows `nsis` per-user one-click (`:248-249, 284-290`), Linux `AppImage` + `pacman` (`:304-306`), plus an AUR package `nebula-desktop-bin` (`docs/linux.md:3-11`).
- Build: `bun run build` runs workspace packages, the renderer, main and the native Swift helper (`package.json:17`). Packing stages llama.cpp and uiohook first (`:18-21`).

## Signing, notarization, update

- macOS: hardened runtime, identity "Agent Labs, Inc. (NB7WY9RD32)", `notarize: true`, entitlements in `resources/entitlements.mac.plist` (`electron-builder.yml:176-181`). The entitlements allow JIT, unsigned executable memory, disabled library validation, network client, audio input, camera and Apple events (`entitlements.mac.plist:5-30`). CI passes `CSC_LINK` and `APPLE_ID`, `APPLE_APP_SPECIFIC_PASSWORD`, `APPLE_TEAM_ID` (`release-desktop.yml:926-930`). Extra executables in `extraResources` are signed by the same pass (`electron-builder.yml:182-187`).
- Windows and Linux: unsigned (`electron-builder.yml:291-295, 300-303`; `release-desktop.yml:101-104`). Windows shows SmartScreen's interstitial.
- Update: electron-updater feeds from Cloudflare R2 (ADR `docs/adr/0035-auto-update-via-r2.md`). Channels are stable, nightly, dev and alpha, with per-channel `latest*.yml` (`release-desktop.yml:3-33, 94-104`). The check runs on the launch splash, every 5 minutes and on wake (`docs/main/auto-update.md:3-9`, ADR-0035 amendments). Downloads are manual and apply on quit. A backend version floor can block a build (`auto-update.md:40-63`). AUR installs update through the AUR helper (`auto-update.md:32-37`). Stable ships about every 48 hours (`release-desktop.yml:9-13`).

## What a fastbrowse pane needs, and what is there

| Need | Status | Evidence and gap |
|---|---|---|
| A page `webContents` with its own profile | Present as a pattern | `WebContentsView` with a per-account persistent partition, sandboxed, no preload (`popout.ts:244-251`, `miniapp-sessions.ts:30-34`). A pane would copy this with its own partition name, so its cookies stay out of the app and the miniapps. |
| Permission guard on that partition | Present | `guardMiniappSession` and the consent dialog (`permissions.md:5-10, 31-43`). Needs reuse for a new partition. |
| A CDP endpoint to that `webContents` | Missing | The CDP port exists only in dev (`app-host/main.ts:35-42`). Nothing uses `webContents.debugger`. Two routes exist: a main-process `webContents.debugger` relayed to the Rust core over the daemon's IPC, or a loopback `remote-debugging-port` made available in packaged builds. The second exposes every window, including the app's renderer, to anything local, so it needs a token or an off-by-default switch. fastbrowse's `cdp_url` must be a `ws://` or `wss://` URL (`crates/fastbrowse-core/src/models.rs:996`), and `cdp_port` resolves one from `/json/version` (`crates/fastbrowse-run/src/lib.rs:564-567`). Over Electron's DevTools port `Target.createTarget` cannot open a tab, because Electron's `CreateNewTarget` returns `nullptr` (`docs/research/desktop-shells.md:24`), so a run that opens its own tab fails and an `attach` run works. Whether the browser-level endpoint supports `setAutoAttach(flatten)` and `Fetch` (`docs/design.md:578-585`), and whether `webContents.debugger` allows a second CDP session on a target, were not tested and need a spike. |
| A place to run the fastbrowse core | Missing, but patterned | Rust is built for mac in CI only for Cua. A fastbrowse binary would be a new `extraResources` entry staged like `stage-llama-server.ts`, signed and notarized by the existing pass on mac, with a new per-OS and per-arch staging step on four legs. The daemon (`daemon-supervisor.ts:358-372`) is the existing spawn-and-supervise model with IPC, and `fastbrowse serve` over stdio or loopback would fit it. `packages/daemon` and `packages/harness` own agent runs, and where the browse tool joins them was not read. |
| An approval UI | Present, needs a new card kind | HITL cards render in the task view, including a write approval and a computer-use card (`docs/features/hitl.md:27-34`), and an OS-level indicator with Stop exists (`permissions.md:12-17`). A fastbrowse authorization or credential ask maps to a new card kind. The run-wide `needs_login` and `needs_input` statuses (fastbrowse `AGENTS.md` invariants) map to the existing sign-in card. |
| A visible pane | Missing | No in-app browser surface is shown to the user other than the remote iframe. A pane is a new `WebContentsView` placement, either a popout like miniapps (`popout.ts:221-264`) or a view inside the task window, which needs main-side bounds sync from a renderer placeholder. Today's popout is a separate window under a fixed top band. |
| Secret handling | No equivalent found | The Secure Enclave helper (`native/user-key/main.swift`, ADR-0221) holds the user's encryption key, not secrets typed into pages. fastbrowse requires secrets be resolved at typing time by name and never reach a model (`AGENTS.md`); resolution would sit in the daemon beside the core. The daemon and `packages/*` were not searched for a secret store. |
| Image gating | Needs design | fastbrowse withholds screenshots and frames once a secret shows (`AGENTS.md`, `docs/design.md:451-452`). A pane the user sees shows the page, as a headed window does, and any host-side `capturePage` is outside the gate. |
| Cross-platform | Mixed | Mac signed and notarized; Linux and Windows unsigned, so a new executable there needs no signing change but gets SmartScreen on Windows. Linux arm64 is not shipped, so a Rust binary for it is optional. |

## Open points to check before building

- Electron CDP surface: `Target.createTarget` is known not to work over the remote port (`desktop-shells.md:24`). Confirm over `webContents.debugger` and over the remote port which of the other `docs/design.md:578-585` capabilities pass on a `WebContentsView` (auto-attach, `Fetch`, screencast, isolated worlds, a second session on one target). Chromium target semantics for an embedded `WebContentsView` differ from a normal tab.
- Keep the `app://` renderer unreachable: bridge audiences refuse non-app frames (`bridge.md:55-59`), but an open loopback CDP port would not. Use the debugger API in-process, or a one-time token.
