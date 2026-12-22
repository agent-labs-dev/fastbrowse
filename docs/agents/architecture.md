# Architecture

The core is Rust, in [crates/](../../crates) ([ADR 0004](../../docs/adr/0004-rust-core-by-default.md)), and the `fastbrowse`
wheel carries it as `fastbrowse._native`. The Python package is the thin layer over it:
[native.py](../../src/fastbrowse/native.py) hands `run_task`, `connect_cdp`, `open_cloud_browser`, `stop_cloud_browser` and the commands to it, and the pydantic models
in `src/fastbrowse` are the shapes a caller passes and gets back. A behaviour change lands in the crates.

The run loop is [crates/fastbrowse-agent/src/agent](../../crates/fastbrowse-agent/src/agent), and everything else is a seam it calls.

- **[fastbrowse](../../crates/fastbrowse/src/lib.rs)** is the crate a Rust caller depends on: `run_task` and the
  result's types, re-exported. The crates under it share its version and stay publishable, though none is on crates.io yet.
- **[fastbrowse-run](../../crates/fastbrowse-run/src/lib.rs)** opens the browser and builds the LLM and Jev clients from the
  environment, then hands control to the loop. Python's `run_task(...)` is this, in process. The browser is one of
  three, in this order: one the caller hands over (`cdp_url` or `cdp_port`, neither started nor stopped here; `attach`
  drives a window already open instead of a new tab, and `connect_cdp` yields that page without the agent), a Browser
  Use Cloud browser (`browser_api_key`), or local Chrome. `start` is optional; without one the driver is told no page is open
  and opens one with `goto`. The HTTP reader supplies that same empty first observation before fetching any page.
- **[fastbrowse-browser](../../crates/fastbrowse-browser/src)** indexes the page. [browser/snapshot.js](../../crates/fastbrowse-browser/js/snapshot.js) runs in an isolated world of each document, on the browser's own built-ins, asks [page_world.js](../../crates/fastbrowse-browser/js/page_world.js) in the page's world what only that world sees, and returns the controls
  with what tells them apart (role, label, the card or row that disambiguates twins, whether a field blocks
  its form); [browser/capture.js](../../crates/fastbrowse-browser/js/capture.js) returns the text as source blocks with stable spans, so a reader can cite them.
- **[driver.rs](../../crates/fastbrowse-agent/src/agent/driver.rs)** is the loop: one LLM conversation (purpose `action`) names a chain of tool actions each turn, and [render.rs](../../crates/fastbrowse-agent/src/agent/render.rs) shows it the page as `[id] role "name" = value` lines. Every action runs through the gates, and a `done` is checked against the quotes it cites.
- **[policy.rs](../../crates/fastbrowse-agent/src/policy.rs)** holds the questions Jev answers for the gates. [decision.rs](../../crates/fastbrowse-core/src/decision.rs) is the client's shape;
  [system_one.rs](../../crates/fastbrowse-clients/src/system_one.rs) serves the System One API: OpenRouter when keyed, the recommended route for Jev and the LLM, otherwise direct TypeSafe, or Telnyx, Ollama or another host when chosen; [vercel.rs](../../crates/fastbrowse-clients/src/vercel.rs) serves the
  Vercel AI Gateway, which is also the Jev primary when no other Jev key is set. [llm_decisions.rs](../../crates/fastbrowse-clients/src/llm_decisions.rs) asks the run's own LLM instead when `FASTBROWSE_DECISION_SOURCE=llm`. [environment.rs](../../crates/fastbrowse-clients/src/environment.rs) selects routes; [failover.rs](../../crates/fastbrowse-clients/src/failover.rs) switches after retries.
- **[retrieval](../../crates/fastbrowse-agent/src/retrieval)** cuts the spans a `done` quotes from the capture and holds a composed answer the LLM writes from the notes when Jev says one is needed. [memory.rs](../../crates/fastbrowse-agent/src/memory.rs) holds notes with citation ids, and [citations.rs](../../crates/fastbrowse-core/src/citations.rs) builds deep links.
- **[verification](../../crates/fastbrowse-agent/src/verification)** reads the page state a gate judges. A caller's `output_schema` is filled by the driver itself, as `done`'s `data`, checked against the schema. A run ends when the driver calls `done` and the checks on its answer accept it.
- **[safety.rs](../../crates/fastbrowse-core/src/safety.rs)** owns secrets and irreversible actions. **[effects.rs](../../crates/fastbrowse-core/src/effects.rs)** says what an action actually did,
  which is how a no-op is told from progress. **[telemetry.rs](../../crates/fastbrowse-core/src/telemetry.rs)** is the ledger: steps, calls, dollars.
- **[cli.rs](../../crates/fastbrowse-cli/src/cli.rs)**, **[mcp](../../crates/fastbrowse-cli/src/mcp)**, **[serve.rs](../../crates/fastbrowse-cli/src/serve.rs)** and **`run_task`** are the four entry points; [options.rs](../../crates/fastbrowse-cli/src/options.rs) holds the rules
  they share, so a flag means the same thing in all of them. `serve` is `fastbrowse serve --stdio`: it calls
  `run_task` for another process over JSON-RPC, one run at a time, and adds no agent logic. Its messages are the
  types in [protocol.rs](../../crates/fastbrowse-core/src/protocol.rs), written as JSON Schema to [protocol/schema.json](../../protocol/schema.json); [output_schema.rs](../../crates/fastbrowse-core/src/output_schema.rs) turns a caller's JSON Schema into an `output_schema`.
- **[go](../../go)**, **[java](../../java)** and **[dotnet](../../dotnet)** are the Go, Java (`dev.agentlabs:fastbrowse`) and .NET
  (`Fastbrowse`) clients, built from a checkout and not published. Each starts `serve` as the SDK does, with types generated from `protocol/schema.json`
  (`go generate`, [java_types.py](../../scripts/java_types.py), [dotnet_types.py](../../scripts/dotnet_types.py)). The release pins
  the Go module's binary archives by SHA-256 ([go_binaries.py](../../scripts/go_binaries.py)).
- **[apps/desktop](../../apps/desktop)** is the Electron desktop app: a serve client through the TypeScript SDK that also plays the extension's side of the relay over `webContents.debugger`, and answers `run/authorize` and `run/steer` for the person. It carries no agent logic ([ADR 0006](../adr/0006-desktop-app-on-electron-over-serve.md)), and the extension backend stays beside it ([ADR 0007](../adr/0007-extension-backend-kept-beside-the-desktop-app.md)).
- **[packages/sdk](../../packages/sdk)** is the TypeScript SDK, `fastbrowse` on npm. It starts `serve` and knows the agent by
  the protocol alone; [its types](../../packages/sdk/src/protocol.ts) are generated from `protocol/schema.json` (`npm run generate:sdk`).
  What it starts is the Rust `fastbrowse` binary ([crates/fastbrowse-cli](../../crates/fastbrowse-cli)), with the Node addon beside it
  for `inProcess`, shipped as one `@fastbrowse/<os>-<arch>` npm package per platform.

## The Rust and Python seam

A Rust value crosses to Python as the JSON serde writes, so a field marked `#[serde(skip)]` is not in it and a
caller of the protocol never sees it. `RunResult.final_frame` is one, and it reaches Python only because the
binding hands the frame's bytes over beside the JSON and `native.run` puts them back on the result. A change to a
type that crosses the binding or the protocol tests the value on the far side of the seam, not only in the crate
that builds it.
