# The desktop app is an Electron serve client whose main process relays CDP like the extension

A person who wants to watch and steer a run in a browser built for it gets a standalone fastbrowse app, which Nebula
desktop can embed (#1677). The app is Electron (#1678). Tauri renders with WebKit on macOS and Linux and has no CDP.
CEF has no updater, and Nebula desktop's Electron code could not share its work. Electron's `webContents.debugger`
forwards a `sessionId` both ways.

The core runs as a `fastbrowse serve` sidecar the app spawns over stdio (#1679). The app is one more serve client
(#1682). The app's main process plays the extension's part of the relay protocol over `webContents.debugger` through
the `fastbrowse/electron` subpath export of `packages/sdk` (#1700), with the pure browser-safe panel reducer exported
at `fastbrowse/electron/panel` and zero runtime dependency on `electron`, so Nebula desktop and the standalone app share
the same relay, host socket, secret store, run history and run controller while each owns its own window, partitions
and permission policy. The extension shim drives those tabs unchanged, under the same `ALLOWED_METHODS`. The authorization gate, secret
resolution and image gate stay in the core, where no transport can skip them. Each run uses a named persistent
partition. The app keeps secrets in the OS keychain through `safeStorage` and answers serve's `secrets/resolve`
(#1680). A person signing in by hand in the pane is preferred to storing a password.

The run panel sits beside the live pane, with an approval card above the step timeline (#1681). Serve gains
`run/authorize`, which asks the client about one irreversible step and carries why it is irreversible and Jev's
"task asked for it" answer. It also gains `run/steer`, the person's text for the driver's next turn. `StepEvent` names
who refused a step, an event tells the client when images are held, and a step names the steer it followed.

We accept Electron's costs:
- the app opens every tab itself, since `CreateNewTarget` returns null;
- Chromium runs 2 to 3 milestones behind Chrome stable;
- Linux has no auto-update and ships through packages;
- scoped runs are refused, as over the extension;
- a popup the app opens loses `window.opener`.

The minimal-app prototype (#1683) ran a real authorized task to `complete` through the unmodified shim. Child sessions
from `Target.setAutoAttach` with `flatten`, `Fetch`, screencast frames and a second session on one target all work over
Electron's debugger. The app must send `detached` when a renderer crashes, attach only to a view that has loaded, keep
run tabs open for the person, and never forward `Target.getTargets`, which lists the app's own window.

Evidence: `docs/research/browser-seam.md`, `nebula-desktop-host.md`, `desktop-shells.md`, `extension-cdp-coverage.md`.
