# How it works

## Overview

fastbrowse separates **deciding what to do** from **enforcing safety and verifying answers**. One LLM conversation drives each run, a choice model (Jev) answers closed gate questions, and Rust code owns every security boundary, quote check, and calculation.

- **Isolated task executor:** Your agent or app sends a task with explicit guardrails and receives cited answers, schema-validated `data`, or a typed stop status without loading raw DOM into your context window.
- **HTTP-first, browser on demand:** Runs fetch pages over HTTP first and start Chrome when a page needs scripts, rendering, or interaction.
- **Deterministic gates in code:** Freshness checks, secret redaction, spend caps, verbatim quote matching, and arithmetic run in code, not in the LLM.
- **From agent to repeatable recipe:** Completed runs can be saved as JSON recipes that replay deterministic steps and fall back to the LLM when a page changes.

| Component | Owns | Does not own |
| :--- | :--- | :--- |
| **LLM driver** | Picks actions each turn, quotes evidence on `done`, composes multi-fact answers, proposes a start URL when none is given | Safety gates, secret values, arithmetic or tallies |
| **Jev (classifier)** | Closed gate questions: Is an action irreversible? Did the task ask for or forbid it? Which captured notes match a tally? | Picking browser steps or refusing `done` |
| **Rust core (code)** | Page indexing, hit-tests, authorization enforcement, secret redaction, verbatim quote matching, math/tallies, budgets | Open-ended navigation planning |

Both models can run through hosted APIs or locally on your own network (Ollama, LM Studio, vLLM, or a self-hosted Jev / System One endpoint) with no cloud API keys required. See [Local and self-hosted models](cli.md#local-and-self-hosted-models).

## How a browser agent works

A browser agent turns a plain-language goal into a loop across three parts: a **model** that chooses what to do next, a **harness** that drives the loop and enforces rules, and a **browser** that holds the live web session.

![How a fastbrowse browser agent works](assets/browser-agent-loop.svg)

### How the pieces connect to your task

- **Your task:** You describe the outcome you want rather than writing brittle CSS selectors or fixed scripts. Optional guardrails (`--start`, `--max-dollars`, `--max-steps`, `--authorize`, or an SDK output schema) bound what the run can spend, access, and return.
- **The model (LLM):** Sees your task, what its previous actions did, and the current page, then proposes the next actions or calls `done` with supporting quotes. Because the model reasons from the live page, it adapts when layouts shift, dialogs open, or forms vary.
- **The harness (fastbrowse core + Jev):** Bridges the model and the browser. It indexes each page into numbered controls, asks Jev closed gate questions before risky inputs, resolves secrets on their declared origin, enforces budgets, and verifies quotes and calculations before returning.
- **The browser (or HTTP):** Loads sites and maintains tabs, cookies, and signed-in sessions over Chrome DevTools Protocol (CDP). fastbrowse starts with plain HTTP fetch when possible and boots a real browser (your signed-in Chrome via extension, local Chrome, or an isolated cloud browser) when scripts or interaction are needed.

### How the agent reads a page

Before choosing an action, the harness turns the live page into a representation the model can act on:

- **Structured page data (default):** fastbrowse reads the DOM and accessibility structure into numbered controls (`[id] role "name" = value`) alongside visible text in reading order. The model acts on exact control IDs rather than guessing pixel coordinates.
- **Screenshots (on demand):** When a task asks how a page looks (colors, layout, artwork) or targets a drawn/canvas control without DOM labels, fastbrowse captures a screenshot and combines visual reading with the structured snapshot.

After every action that changes the page (opening a menu, triggering a dialog, loading new results), the harness captures a fresh view before the model decides again.

### Browser agent vs. script vs. API

Pick the layer that fits how stable the site and workflow are:

| | API | Browser script (Playwright, Puppeteer, Selenium) | fastbrowse agent |
| :--- | :--- | :--- | :--- |
| **How it runs** | Direct HTTP calls to documented endpoints | Fixed step-by-step code tied to CSS or XPath selectors | Goal-driven loop over live page controls |
| **When pages change** | Versioned contract | Breaks until you update selectors and flow logic | Adapts to layout changes, dialogs, and unfamiliar sites |
| **Predictability and cost** | Deterministic, lowest cost | Deterministic, no model cost | Bounded by dollar and step limits; claims verified by quotes |
| **Best for** | Services that expose an API for your task | Stable, unchanging workflows on one known site | Varying forms, multi-site research, and sites without APIs |

You do not have to choose permanently between flexibility and repeatability. Prototype a workflow with fastbrowse in agent mode, then save it as a [recipe](#recipes) (`--save-recipe`) so repeat runs replay verified steps deterministically and hand off to the LLM if the page changes.

**Bot checks and rate limits:** An AI model does not bypass website rate limits or CAPTCHAs on its own; access depends on the browser environment and network identity. Driving your signed-in Chrome (`--extension`) uses your residential IP and existing session, while cloud browsers (`--cloud`) rely on residential proxies. If a hard bot wall still blocks a page, fastbrowse stops cleanly with `blocked` or `unavailable` rather than hammering the site.

## How fastbrowse interacts with your agent or app

fastbrowse runs as a **single-task sub-agent** rather than a turn-by-turn browser remote. Your calling process defines the goal, budget, origin scope, and authorization policy, while fastbrowse runs the inner page loop and returns a structured result.

### Integration surfaces

Every interface talks to the same Rust core:

| Surface | How it connects | Best for | Guide |
| :--- | :--- | :--- | :--- |
| **CLI / Agent Skill** | Subprocess per task; returns text or `--json` and a status exit code | Coding agents (Claude Code, Codex) and shell workflows | [Agent skill](skill.md#use-fastbrowse-with-your-agent), [Flags](cli.md#flags) |
| **MCP (`fastbrowse-mcp`)** | Single `browse` tool over stdio or streamable HTTP; streams per-step progress | MCP clients (Claude Desktop, Cursor, Claude Code) | [MCP](../README.md#use-it-from-an-mcp-client) |
| **Python SDK** | In-process `await run_task(...)` with Pydantic schemas and async callbacks | Backend services and Python agent frameworks | [Python](../README.md#embed-it) |
| **JavaScript / TS SDK** | Spawns the native binary (`fastbrowse serve`) over JSON-RPC stdio; Zod, ArkType, or Valibot schemas | Node.js apps and TypeScript agents | [JavaScript](../README.md#use-it-from-javascript) |

### What stays in your process

- **Policy ceilings:** In MCP and embedded runs, the host sets hard limits (`max_dollars`, `max_steps`, `max_seconds`, `allowed_origins`, and whether `authorize` is allowed). A calling model can ask for stricter limits, never looser ones.
- **Live callbacks (SDKs):** Your process can hook into a run without exposing secrets or host logic to the page:
  - `on_event` / `onEvent`: streams `BrowserEvent` (including cloud live-view URLs), per-step results, and browser warnings.
  - `on_frame` *(Python)*: streams JPEG frames of the active tab on your event loop. A handler must honour cancellation so shutdown is not blocked.
  - `secrets.resolve`: resolves a secret value at the moment fastbrowse types it on its declared origin.
  - `until`: runs a custom completion check in your process against the final URL.
  - `check_access` *(Python)*: async gate awaited before browser startup and before every read or action.
- **Cancellation:** Cancelling a task or passing an `AbortSignal` tears down the browser and returns a receipt of steps taken and costs incurred.

### How callers handle stops and results

Every run ends with a typed `status` (and matching CLI exit code) so your agent or app can branch without parsing prose errors. See [Run statuses and exits](cli.md#results) for the full table.

- **`complete` (exit 0):** Read `answer` and `citations`, or schema-validated `data` and `evidence`.
- **`needs_confirmation` (exit 3):** Stopped before an irreversible action. Inspect the pending step, confirm with the user, and re-run with `--authorize` or `authorization`.
- **`needs_login` (exit 4) / `blocked` (exit 6):** Read `wall` (`password`, `one_time_code`, `sign_in`, or `bot_check`, plus `origin` and `fields`) to supply an origin-scoped secret, switch to `--extension`, or hand off to a person.
- **`needs_input` (exit 5):** A required value or file was not provided; re-run with it in the task or `--input`.
- **`budget_exceeded` (exit 7) / `stuck` (exit 9) / `unverified` (exit 10):** Inspect `failure_kind`, `budget`, and any cited partial `evidence` already gathered before retrying.

## How a run executes

Each run follows a gated loop:

```text
open(start or proposed URL)
while active:
  page = observe()             # index controls and capture page text
  actions = llm.plan(page)     # chain of tool actions, or done / give_up
  for action in actions:
    gate(action)               # freshness, hit-test, Jev authorization, secrets
    act_and_settle(action)     # stop chain if controls or page changed
verify_quotes_and_tallies()    # match quotes verbatim and compute math in code
```

1. **Start (HTTP-first by default):** Without `--start`, the LLM proposes a starting URL (or Exa search queries when `EXA_API_KEY` is set, returning up to 10 citable results). By default, fastbrowse reads pages over HTTP first and opens a browser automatically when a step needs one; `browser` starts Chrome right away, and `fetch` forbids browsers.
2. **Observe:** Code captures visible text and indexes interactive controls as `[id] role "name" = value` lines in page order. Controls new since the previous turn carry `*`.
3. **Act in chains:** The LLM returns a chain of actions (`click`, `type`, `edit`, `type_secret`, `select`, `key`, `scroll`, `drag`, `goto`, `wait`, `dialog`, `screenshot`, `done`, `give_up`). Actions run in order while the page keeps the same controls; once an action opens, closes, or loads content, the rest are dropped and the model gets a fresh view.
4. **Gate and settle:** Before every input, code re-checks that the target is current and unobstructed, runs authorization gates, sends the input over CDP, and waits for frames and short-lived timers to settle.
5. **Verify and finish:** On `done`, code matches every quote word-for-word against captured pages and computes requested tallies before returning.

## Built-in guards for browser-agent failures

Browser agents share five recurring failure modes. fastbrowse handles each in code rather than leaving verification to your application:

| Failure mode | How fastbrowse handles it |
| :--- | :--- |
| **Hallucinated extraction or unverified JSON** | Every `done` quote and non-null top-level `data` field must cite verbatim text from a captured page (`cites`). Counts, totals, and rankings are computed in code; unsupported answers end `unverified`. |
| **Duplicate submissions on retry** | Code never auto-retries a mutation. After a commit the task asked for, extra commit attempts are refused as failed steps rather than re-submitted. |
| **Prompt injection from page content** | Irreversibility and authorization questions see the task and page origin, never page text. Unauthorized commits stop at `needs_confirmation`, and `allowed_origins` blocks unapproved navigations. |
| **Runaway cost on open-ended loops** | `--max-dollars` and `--max-steps` on the CLI (plus `max_seconds` on `fastbrowse-mcp` and in SDK `Limits`) stop runs mid-flight while keeping collected citations. HTTP-first reads avoid booting Chrome unnecessarily, and JSON recipes replay repeated workflows without LLM steps. |
| **Login and MFA walls** | Runs stop with typed `needs_login` / `blocked` metadata (`wall`), keep secrets out of models and screenshots, and support `--extension` to run in your signed-in Chrome. |

## How fastbrowse reads and interacts with pages

- **Viewport windowing:** Long pages are sent to the driver as a window from one screen above to one screen below the viewport. The driver can inspect off-screen text or controls on request (`read_text`, `read_controls`), while quotes and tallies check the full capture.
- **Hidden, dynamic, and custom controls:** fastbrowse surfaces hover-revealed controls, elements with JavaScript click listeners (even without ARIA roles), disabled controls (marked `disabled` so the driver sees why Save cannot be clicked), native form validation messages, and keyboard widgets (sliders, tabs, trees, sortable cards).
- **Sticky banners and overlays:** If a fixed header or sticky footer covers a target, code scrolls it clear or triggers it from the keyboard instead of clicking the overlay. Blocking modals, menus, or backdrops are reported as `covered`.
- **Visual questions and drawn controls:** When a task asks how a page looks (colors, layout, artwork) or clicks inside a drawn/canvas control, fastbrowse captures and reads screenshots, unless images are withheld for secret protection.
- **Pagination and structured text:** `read_pages` follows `rel="next"` links in one turn without extra authorization prompts. JSON responses parse structurally by key path, `<time datetime="...">` keeps exact timestamps beside relative dates, and footnote markers are stripped from inline values.
- **Stall detection:** Progress requires a visible page change or new evidence. Repeating no-op steps warns the driver to try another path; exhausting `max_recoveries` ends the run as `stuck`.

## Why you can trust the answer

- **Verbatim quotes:** When the driver calls `done`, code locates every quoted passage word-for-word in a page shown during the run. Missing quotes are rejected back to the driver; `RunResult.citations` exposes matched quotes and text-fragment deep links.
- **Code-computed tallies:** Models never write or judge counts, totals, minimums, maximums, or rankings directly. Jev identifies qualifying records and numeric fields, and code performs the math while checking that currencies and units match.
- **Structured output (`output_schema` in Python, `output` in JS):** With an output schema, the driver writes `data` and cites supporting passages (`cites`) for each non-null top-level field. Schema errors or missing citations go back to the driver, and missing required fields cannot be invented.
- **`unverified` over guessing:** If a required field is absent from the page, a tally cannot be computed, or a paginated list has unread pages, the run ends `unverified` with the reason.

## Safety, authorization, and secrets

For the full policy and redaction scope, see [Safety model](../README.md#safety-model) and [Signed-in sites and secrets](cli.md#signed-in-sites).

- **Irreversible action gate:** Jev evaluates clicks, drags, key chords, Enter presses, file attachments, and confirm/prompt/before-unload dialogs using the task and page origin, never page content. Without `--authorize` (or if the task did not request the action), the run stops at `needs_confirmation`. Multi-password forms (credential changes) are always treated as irreversible.
- **Conditional and forbidden actions:** Conditional instructions ("reply if nobody has answered", "if rejected, use fallback X") trigger a second check against the masked page state and can refuse the step. Task prohibitions ("do not click Upload", read-only tasks) apply even with `--authorize`.
- **Classifier caveat:** Irreversibility detection is a classifier, not a guarantee. A hostile page can still label a destructive button to look harmless.
- **Secrets stay out of models and images:** Models see secret names (`type_secret`), resolved on their declared origin at typing time. Declared secrets and URL credentials (`https://user:pass@host`) are redacted across model requests, results, events, traces, and logs, and trigger a hold on live frames, recordings, and screenshots.
- **Private and local model routing:** Point both the LLM driver (`FASTBROWSE_LLM_PROVIDER`) and the decision model (`FASTBROWSE_DECISION_SOURCE=custom` or `ollama`) at local or internal endpoints with no API keys required. Cloud keys are never sent to local hosts, so prompts and page data stay on your network ([Local and self-hosted models](cli.md#local-and-self-hosted-models)).

## Budgets, events, and partial results

See [Run statuses and exits](cli.md#results) and [Troubleshooting](troubleshooting.md) for every status, exit code, and `failure_kind`.

- **Context trimming:** When a conversation nears the model's context window, older pages shrink to their title and URL first, followed by off-screen text and controls.
- **Partial cited answers:** Reaching a dollar, step, or time limit ends as `budget_exceeded` while retaining collected facts and citations. Runs that compose an answer stop browsing 10% of `max_seconds` (up to 60 s) early to finish reporting within the deadline.
- **Step artifacts:** `Config(step_frames=True)` attaches a PNG per step (unless a secret or credentialed URL is active), and `Config(step_choices=True)` records the controls shown and chosen on each step.
- **Cost attribution:** Every cost line records the model that served it, plus `purpose` (LLM) or `decision_purpose` (`action`, `authorization`, `verify`, `locate` for Jev).

## Files, downloads, and recipes

### Uploads and downloads

- **In-memory uploads and downloads:** File uploads inject bytes through in-page `DataTransfer` (no remote host path required). Downloads are intercepted over CDP up to `Config.max_download_bytes` (512 MiB default), including `blob:` and `data:` exports.
- **Automatic document text extraction:** Downloaded PDFs, XLSX workbooks, DOCX files, and ZIP archives (containing UTF-8 text, CSV, TSV, JSON, XML, Markdown, HTML, PDF, XLSX, or DOCX members) are parsed in an isolated, killable helper process so the agent can quote and cite them.

### Recipes

Recipes bridge flexible agents and deterministic scripts. Pass `--save-recipe FILE` to save a `complete` run's steps as JSON, matching pages by exact URL and controls by role, label, and context rather than fragile CSS selectors or node IDs.

- **Replay with live fallback:** On `--recipe FILE`, saved steps run first through the same freshness, hit-test, and authorization gates. At the first changed page or ambiguous control, replay stops and hands control to the LLM from that screen.
- **Reusable inputs:** Put values that vary between runs in `--input NAME=VALUE` so replay substitutes the new value while keeping the task text unchanged.
- **Privacy and verification:** Secrets are stored by name, password fields always run live credential checks, and runs containing resolved secrets or credentialed URLs in the task or start URL are not saved. Reading, answering, and completion always run live.

## Browser control

- **Background tabs by default:** Headed local runs open a background tab using focus emulation and a 16 px compositor keeper so Chrome does not steal window focus. Foreground activation is used for cloud live views, headless Chrome, or when you ask to watch.
- **Attaching and origin scoping:** With `attach` (see [Attach to a running browser](cli.md#open-windows-and-electron-apps)), fastbrowse connects to an existing tab without closing it on exit. `allowed_origins` blocks unapproved document navigations, redirects, iframes, and popups, bypasses service workers, and disables pixel streaming (`on_frame`, screenshots, recordings).
- **Visual cursor overlay:** Visible runs (extension, headed Chrome, cloud live view, `--record`) draw an ember focus cursor in an isolated world. It never moves your pointer, is hidden from page scripts, and is removed before model screenshots. Control it with `--cursor` or `--no-cursor`.

| Capability over plain CDP | Local Chrome | Cloud browser |
| :--- | :--- | :--- |
| Dedicated tab rendering | Pass | Pass |
| Background tab without stealing focus | Pass | Not used (live view) |
| In-memory file upload (`DataTransfer`) | Pass | Pass |
| Intercepted downloads and `blob:` / `data:` exports | Pass | Pass |
| Cross-origin iframes, popups, and JS dialogs | Pass | Pass |

---

For low-level implementation invariants (DOM caching, URL-userinfo parsing grammar, helper subprocess protocols, and Rust crates), see [docs/internals.md](internals.md).
