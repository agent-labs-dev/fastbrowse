# fastbrowse desktop

An Electron app that runs a fastbrowse task in its own window, with the run beside the live page. Design and the costs
accepted are in [ADR 0006](../../docs/adr/0006-desktop-app-on-electron-over-serve.md).

The main process does two jobs. It starts `fastbrowse serve` over stdio through the [TypeScript SDK](../../packages/sdk)
and runs tasks as a serve client. It also plays the extension's part of the relay protocol on a private socket through
`fastbrowse/electron`, mapping tab operations and CDP commands onto the app's tabs through `webContents.debugger`, so
the core's extension shim drives the app unchanged. The relay passes only the packaged allowlist from
`allowedMethods()` (copied from the extension's own `allowed-methods.json`), and never `Target.getTargets`. The
renderer uses the browser-safe `fastbrowse/electron/panel` reducer.

The run panel shows:

- a card for each step the core holds (`run/authorize`), with the reason and your task, to allow once or refuse;
- the step timeline, with `refused_by` on refused steps and the steer each step followed;
- a box that steers the run (`run/steer`);
- a notice when images are held (`images_held`);
- past runs, kept between launches as one file per run in the `runs` folder of the app's data directory, so two app instances never overwrite each other's runs (a `runs.json` from an earlier version is moved into it on open), each with its ending, steps, recordings (opened from the list; filmed only when the start form's "Record a video of the run" is ticked, which needs ffmpeg on the PATH) and ledger: model and Jev calls, tokens and dollars from the core's cost lines (unknown, not zero, when the core reported nothing for an ending); a `runs.json` that cannot be read starts an empty history and is kept aside as `runs.json.corrupt-<time>`;
- each ending as what it is: `needs_login`, `needs_input`, `blocked`, `budget_exceeded`, `cancelled`, `error`.

The app decides nothing about authorization and never reads a secret into anything a model sees. Secrets you save are
encrypted with the system keychain through `safeStorage` and answer only serve's `secrets/resolve`. Signing in by hand in
the pane stays the default, and each named profile is one persistent partition.

## Run it

```sh
npm ci --ignore-scripts && npm --prefix packages/sdk run build   # at the repository root
npm --prefix apps/desktop ci
npm --prefix apps/desktop start
```

The app finds `fastbrowse` on `PATH`, or set `FASTBROWSE_BINARY`. It needs a build with serve protocol 12 and an LLM key
in the environment, as any run does. On Linux a headless session runs under `xvfb-run` with `--no-sandbox`; pass
`--user-data-dir` for a profile of its own.

## Check it

```sh
npm run check:desktop   # at the repository root: lint, types and unit tests against fakes
```
