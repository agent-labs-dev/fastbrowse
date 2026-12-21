# The extension backend is kept beside the desktop app

The desktop app ([ADR 0006](0006-desktop-app-on-electron-over-serve.md)) plays the extension's side of the relay, so we
asked whether the Chrome extension backend should stay, be retired or be merged with the app's relay (#1703). It stays
as it is.

The extension is the only way a run drives the Chrome a person already uses, with the sign-ins and profile they
already have ([ADR 0005](0005-extension-relays-cdp-through-chrome-debugger.md)). The app opens its own tabs in named
persistent partitions, so a run there starts signed out unless the person signs in inside the app. The CLI's
`--extension` is the default backend for a browser task, so retiring it would change the default path for every
user, not only for people who skip the app.

What the two share is already shared. The core's extension shim ([shim.rs](../../crates/fastbrowse-browser/src/extension/shim.rs)),
the relay messages ([protocol.rs](../../crates/fastbrowse-browser/src/extension/protocol.rs)) and `allowed-methods.json`
are one implementation. The Electron relay ([relay.ts](../../packages/sdk/src/electron/relay.ts)) answers the same
messages over `webContents.debugger`, and its host socket ([host.ts](../../packages/sdk/src/electron/host.ts)) writes
its own host record and listens on its own socket, so it does not use `fastbrowse native-host`. Retiring the extension would remove only the extension itself
([background.js](../../crates/fastbrowse-browser/extension/background.js), its popup and store listing) and
`fastbrowse native-host`. The shim and protocol stay, because the app depends on them.

Merging the two behind one module would join hosts that differ where it matters. The extension owns tabs through
`chrome.tabs` and tab groups, attaches with `chrome.debugger.attach`, hears a popup from `chrome.tabs.onCreated`, and
reaches the core through Chrome's native messaging. The app creates every tab itself because `CreateNewTarget` returns
null, builds a popup from `setWindowOpenHandler`, and listens on its own socket. A shared module would carry both sets
of tab, popup and attach rules behind one interface, with nothing left to share that the shim and protocol do not
already hold.

No usage figures for either backend were available to weigh, so the decision rests on the code. Revisit it with
usage numbers if the extension's maintenance cost outgrows its use.
