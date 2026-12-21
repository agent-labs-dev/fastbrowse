# Desktop app

`apps/desktop` is an Electron app that runs a fastbrowse task in its own window. The page is on the left and the run
is beside it: the step timeline, a card for each step the core holds, a box to steer the run, and how the run ended.
Its design, and the costs accepted, are in [ADR 0006](adr/0006-desktop-app-on-electron-over-serve.md). The Chrome extension backend stays beside it ([ADR 0007](adr/0007-extension-backend-kept-beside-the-desktop-app.md)).

## Run it

```sh
npm ci --ignore-scripts && npm --prefix packages/sdk run build
npm --prefix apps/desktop ci
npm --prefix apps/desktop start
```

The app runs the `fastbrowse` on `PATH`; `FASTBROWSE_BINARY` names another binary, as it does for the SDKs. The binary must
speak serve protocol 11. Model keys come from the environment, as for any run ([`.env.example`](../.env.example)).

## What it shows

- **A held step.** When the core holds a step because it cannot be undone and the task did not ask for it, a card
  shows the step, the core's reason, how likely Jev judged it irreversible and requested, and your task. Allow once
  covers that step only. Refuse tells the agent you declined it, and it is not asked about that step again.
- **Steering.** A note you send is read by the driver at its next turn as an instruction, and the step that followed it
  shows "Followed your note".
- **Refusals.** A refused step says whether the person or the code refused it.
- **Images held.** A notice appears when the run stops sending images of the page, with the reason.
- **Past runs.** Every run is kept between launches with its task, profile, ending, steps and ledger: model and Jev
  calls, tokens and dollars from the core's cost lines. A figure the core did not report is shown as unknown, not zero.
- **Recordings.** Tick "Record a video of the run" before starting to film it into the `recordings` folder of the app's
  data directory; each recording opens from its run in the history. It is off by default because the core needs
  `ffmpeg` on the `PATH` for it and refuses the run without it, ending `error` with that reason.- **Endings.** `needs_login`, `needs_input`, `blocked`, `budget_exceeded`, `cancelled` and `error` are shown as what
  they are. Only `complete` is shown as done.

Tabs stay open when a run ends, so you can read the answer's page or sign in and run the task again.

## Profiles and secrets

Each profile name is one persistent partition: its cookies and storage stay between runs, and two names never share
them. Sign in by hand in the pane, or save a secret. A secret is encrypted with the system keychain, listed by name
and origin only, and answers `secrets/resolve` for the origin you gave. A model never sees its value.

## How it fits together

The main process is a serve client through the [TypeScript SDK](../packages/sdk/README.md), and it plays the
extension's part of the relay protocol on a private socket, so the core's extension shim drives its tabs with the
extension's allowed CDP methods. Its `hello` adds `keepsRunTabs: true`, so the core names each tab a run opened to
the app with `Fastbrowse.keepTarget` when the run ends and closes none; the extension's `hello` does not, and the
core still closes its tabs. The core decides authorization and the image gate. The app carries your answer to
`run/authorize` and decides nothing itself.
