# fastbrowse

A browser agent for Node.js. An LLM acts on the numbered controls each page has, and each fact in its answer cites
a quote from a page it read. This package is the TypeScript SDK. It runs the agent as
a native binary, so the machine needs no Python.

Ask for the document title to cite the tab name. For a heading, check the quoted text against the page body.

## Install

```sh
npm install fastbrowse
export OPENROUTER_API_KEY=...
```

`OPENROUTER_API_KEY` is the recommended route for the default LLM and Jev, the default decision model; either can
be swapped for another ([Models](https://fastbrowse.ai/docs/models)). Without it, the LLM uses `AI_GATEWAY_API_KEY`
and Jev uses `TYPESAFE_API_KEY` when set. OpenRouter model pins in `FASTBROWSE_DECISION_MODEL` use the
model's catalog limits and image support.

With it npm installs the binary for your platform as an optional dependency: `@fastbrowse/darwin-arm64`,
`darwin-x64`, `linux-arm64`, `linux-x64` or `win32-x64`. No install script runs and nothing is downloaded on
first use. It needs Node.js 20 or newer, and on Linux it needs glibc.

The binary brings no browser. `local: true` drives your own Chrome through the
[fastbrowse extension](../../docs/cli.md#your-own-chrome), signed in as you are; add `launch: true` to start a separate
Chrome instead. A process inside a sandbox reaches the extension only when the sandbox lets it read the host's
directory and connect to its sockets; otherwise the run ends `error` and
[names the refusal](../../docs/troubleshooting.md#the-extension-is-not-connected). Without either a run starts a Browser Use Cloud browser, which needs `BROWSER_USE_API_KEY`.

If the extension fails to attach to an existing tab, use the tab ID in the error to find the target in the trace.

This SDK always runs the agent on your machine, with your model keys, whichever browser it drives. To send the whole
run to the hosted fastbrowse API instead, with its models and browser billed to your `FASTBROWSE_API_KEY` account, use
the command line's [`--hosted`](../../docs/cli.md).

`await fastbrowse.extensionStatus()` reads the extension's state without starting a run: whether this fastbrowse is registered as its host, which browsers are connected (by the label `extensionBrowser` takes) and which hosts this process could not reach. When the registry cannot be read, `registrationError` says why and `registered` is false. It spends nothing.

## First run

```ts
import { Fastbrowse } from 'fastbrowse';

const fb = await Fastbrowse.start({ local: true });
try {
  const result = await fb.run('Find the httpx package and report its latest released version.', {
    start: 'https://pypi.org/',
    limits: { maxDollars: 0.1 },
  });
  console.log(result.status, result.answer);
  for (const evidence of result.evidence) console.log(`  "${evidence.quote}" from ${evidence.url}`);
} finally {
  await fb.close();
}
```

`run` resolves with the result whatever status the run ended in, and only `complete` is success. Read
`result.status` before you use the answer. A `needs_login` result, and a `blocked` one at a bot check, says what
stopped it in `result.wall`: `kind` is `password`, `one_time_code`, `sign_in` or `bot_check`, with the page's
`origin`, the labels of the `fields` it asked for and `seen_at_ms`. Every result short of `complete` names its
cause in `result.failure_kind`, which holds no page text or secret: `Budget/seconds` for a time limit,
`Callback/run/event/error/-32603` when your `onEvent` callback threw, or a model failure's provider, purpose and status
such as `Llm.Rejected/openrouter/action/http-401`; `Llm.Refused/...` is a refused prompt, and the run still returns a partial answer from its notes.

An action decision can retry once after 45 seconds. Both requests can incur charges. The run estimates the cost
of a sent request that returned no receipt.

The SDK keeps no trace of a run, unlike the `fastbrowse` CLI, which keeps one for a run that ends short of `complete`.
To write one, set `FASTBROWSE_TRACE` to a file path in the environment the SDK starts fastbrowse with.

For a separate CLI run, `fastbrowse doctor` checks the local setup. `FASTBROWSE_STATS` and
`fastbrowse stats` enable and summarise the CLI's local run log.

## Turn-by-turn sessions

To drive each step with your own model while fastbrowse owns browser lifecycle, control numbering, Jev authorization,
secret resolution, frame holds, and quote-checked completion, open a session with `openSession`:

```ts
import { Fastbrowse } from 'fastbrowse';

const fb = await Fastbrowse.start({ local: true, launch: true });
try {
  const session = await fb.openSession('Read the headline.', { start: 'https://example.com' });
  try {
    console.log(session.initialPage.rendered);
    const acted = await session.act([{ tool: 'click', id: '1' }]);
    const done = await session.done({
      answer: [{ text: 'The page title is Example Domain.', quotes: ['Example Domain'] }],
    });
    console.log(done.accepted, done.result?.status, done.result?.answer);
  } finally {
    await session.close();
  }
} finally {
  await fb.close();
}
```

External sessions start a browser from the first step unless `fetch: true` is set, need only a decision model key
(`TYPESAFE_API_KEY` or `OPENROUTER_API_KEY`, no action LLM key required when passing cited claims to `done`), and keep
`onEvent`, `onFrame`, `approve`, `until`, and `secrets` callbacks active until `close()` or a terminal turn.
`openSession` requires the subprocess mode and rejects when `inProcess: true` is set.

## Processes and errors

`Fastbrowse.start` starts one fastbrowse process and `run` sends it a task. The process serves one run at a time:
a second `run` while one is active rejects with the busy error, so start more instances to run side by side.
`close()` shuts the process down and waits for it, and the process also exits when yours does.

`Fastbrowse.start({ inProcess: true })` runs on the native addon in your Node process. PDF reading still uses a
helper binary, selected by `binaryPath`, then `FASTBROWSE_BINARY`, then the installed platform package. Keep the
addon and helper on matching fastbrowse versions.

`run` rejects when no run took place or none finished: with `RpcError` when the server refuses the request before
a browser opens (a bad option, a missing key, a busy server), with `AbortError` when `signal` stopped the run, and
with `ProcessExitedError` when the process is gone. It also rejects with `OutputValidationError` when a run
finished but its data fails the `output` schema. A run that fails after it starts, including one whose
callback throws, resolves with status `error`.

Jev cost lines include `decision_purpose` when the agent named the decision: `action`, `authorization`,
`read`, or `verify`; receipts from older builds may also carry `relevance`. LLM lines keep their existing `purpose`. An unscoped decision
client call omits the optional field, and older receipts remain readable.

Cost lines also include `model`, the model that served the call, when one is known.

An `AbortError` carries `receipt` once the server has closed the browser: the steps it reported, known cost
lines and finished recordings. A cancelled `RpcError` carries the same receipt. A cancellation before the run
starts has none. The receipt has no status or answer, and an unpriced charge remains `unknown`.

## Options

The result is the `RunResult` the Python library returns. Its fields keep their Python names, such as
`final_url`, since the types are generated from the protocol's schema; the options are camelCase.

A step reports its duration in `duration_ms`. A scroll can include a `note` with the page or area offsets in pixels
and whether the scroll reached a boundary. After a wait the driver sees elapsed time since the previous action began.

A safe final screenshot is returned in `result.artifacts` with `kind: "screenshot"`, `mime_type: "image/png"`,
a SHA-256 digest and a base64 data URI in `uri`. A task can request the screenshot without enabling step frames.
If a resolved secret is visible, the image is withheld.
Without `downloads`, page captures and downloaded files are removed when the run ends, so `result.artifacts` lists none
of them and evidence has no `capture_artifact`.

`output` is `data` after a Zod (4.2 or newer) or ArkType schema's validation and transforms, or a Valibot schema
wrapped by `@valibot/to-json-schema`, typed as the schema's output. Data the schema refuses rejects with
`OutputValidationError`, which carries the result. A plain JSON Schema object is accepted too; `output` is then
`data`, typed `unknown`. The server accepts nested objects, arrays, `enum`, `const` and optional values and refuses
any other keyword by name. The driver writes the data itself when it finishes, and data the schema refuses is sent back
to it with the schema's error to rewrite.

`run` also takes `context`, `inputs`, `attachments` as bytes, `downloads`, `record`, `onFrame` (JPEG frames of the
active tab; none are sent without it), and the browser choices `chrome`, `cloudProfile`, `cdpUrl`, `cdpPort`,
`attach`, `targetMatch`, `foreground`, `proxyCountry`, `cloudNoProxy`, `viewport`, `cloudExtensions`,
`cloudTimeoutMinutes` (60 minutes by default, 1 to 240), `cloudRegion` (`'us'` or `'eu'`), `cloudAllowResizing`,
`cloudNetworkPolicyId`, `cloudSolveCaptchas`, `cloudPdfRendererEnabled` and `cloudMetadata` (up to 10 entries).
`Fastbrowse.start` takes the browser choices as defaults for every run, and a run passes `null` for one to go
without that default. `liveViewerUrl(liveUrl, { readOnly, ui, fit, stats })` formats a Browser Use Cloud 60fps
viewer URL with query parameters before `#wss=...` while preserving the fragment byte-for-byte.
When you set `record`, the closing card scales down to fit long answers in the frame.

A run reads pages over HTTP until the task needs a browser. `fetch: true` never starts one, and `browser: true`
starts one from the first step; the server refuses the two together. A fetched page can only follow links and scroll, so the
server also refuses `fetch: true` with the browser choices, `inputs`, `attachments`, any `secrets` or
`authorization.irreversibleActions`. `authorization.irreversibleActions` allows the run to commit actions code
judges irreversible, such as submitting, paying, deleting, sending or ending a signed-in session, when the task names
the step or its outcome cannot take effect without it; a task that asks only to fill a form in does not ask to send
it and is done once every field it names holds what it gives, and a step the task leaves for the person is not taken. Without it a run stops at `needs_input` before an
irreversible action. `allowedOrigins` limits the documents a run
may open, read and control to those exact origins: navigations, redirects, frames and popups elsewhere are refused
before they are sent, so a sign-in that redirects through another origin needs it listed too. It scopes documents,
not the network, and a scoped run sends no frames and cannot `record`.
`env` in `Fastbrowse.start` adds to the environment the process inherits.

For a read-only run that needs a login, ask for sign-in in the task and supply `secrets` scoped to the login
origin. Leave `authorization.irreversibleActions` off.

## Platforms

There is no binary for Alpine or another musl system, and none for a platform outside the five. There
`Fastbrowse.start` rejects with an error that names the platform; name a binary of your own with `binaryPath` or
`FASTBROWSE_BINARY`. The macOS binaries carry an ad-hoc signature and are not notarized, which a Mac that allows
programs only by the team that signed them refuses. The Windows binary is not signed. Bun and Deno are untested.

## Embedding in Electron

`fastbrowse/electron` exports the Electron host seam (`Relay`, `startHost`, `allowedMethods`, `partitionFor`,
`RunController`, `RunHistory`, `SecretStore`, `Surface`, `WebContentsLike`, `DebuggerLike`) with no runtime or peer
dependency on `electron`. A host app supplies its own `WebContentsView` surface, persistent partitions and permission
policy, starts `startHost(...)` on a private socket, and passes `FASTBROWSE_EXTENSION_DIR` to `Fastbrowse.start({ env })`.

`fastbrowse/electron/panel` exports the pure browser-safe run panel reducer (`initial`, `reduce`, `ledgerLine`) and its
domain types with no Node imports, so a sandboxed renderer can consume it directly.

## The rest

[Use it from JavaScript](https://github.com/agent-labs-dev/fastbrowse#use-it-from-javascript) in the repository
README has a fuller example: output typed by a Zod schema, secrets your own code resolves, the `until` check, `approve` for held steps, `steering` for text sent mid-run,
step events and stopping a run with an `AbortSignal`.

MIT licence.
