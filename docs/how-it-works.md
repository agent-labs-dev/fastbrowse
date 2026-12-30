# How it works

fastbrowse takes one task in plain language, works through the website itself, and returns an answer that cites
the page text it came from, or a status saying exactly why it stopped.

- **Your agent or app hands over the whole task.** fastbrowse runs the browser loop and returns the result. The
  page text and controls stay out of your agent's context.
- **An LLM drives, code holds the gates.** One LLM conversation picks each step. Code checks every action before it
  runs, stops irreversible ones you have not allowed, and types secrets the model never sees.
- **Answers are checked against the page.** Every quote is found word for word in a page the run read. Code also
  works out counts, totals and rankings, and tells the run where its own differ.
- **A run that cannot finish says why.** Each status has its own exit code, so a caller can branch on it.

## One run, step by step

![How a fastbrowse browser agent works](assets/browser-agent-loop.svg)

1. **Open.** With no `--start`, the driver is told no page is open and opens one with `goto`.
2. **Observe.** Code turns the page into numbered lines such as `[12] button "Add to cart"`, with its headings and
   text in page order. Controls that are new since the last turn are marked. The model reads that structured index
   first instead of guessing click coordinates from a screenshot; screenshots are taken only when a task asks a
   visual question.
3. **Act.** The LLM returns a chain of actions: click, type, select, key, scroll, drag, go to, wait and others.
   They run in order until one opens, closes or loads something. Then the rest are dropped and the LLM looks again.
   Reads change nothing, so reads planned together all run; an action planned behind a read waits and the LLM is told.
   A provider can keep a slow decision open by sending a few bytes at a time. After 45 seconds fastbrowse can
   abandon that request and retry once if the budget allows. The cost estimate includes a sent request even
   when the provider returns no receipt. The retry can finish a long answer as long as the provider keeps responding.
4. **Gate.** Before each input, code checks the control is still there and not covered. It asks whether the
   action is irreversible and whether you allowed it. Then it acts and waits for the page to settle.
   The next turn includes the step duration. After a wait the model also sees the time since the previous
   action began. A scroll reports the axis and offsets before and after the page settles. The page can stay
   still when a panel catches the wheel. A selected area reports its own offsets.
5. **Finish.** The LLM calls `done` with the passages that answer the task. Code finds each one in a page the run
   read. A quote no page holds goes back to the LLM to fix.

## How it fits your agent or app

fastbrowse is a single-task sub-agent, not a remote control for a browser. You send a goal and its limits. It
returns a cited answer, structured data, or a stop status. Every interface runs the same Rust core.

| Interface | How you call it | Good for |
|:--|:--|:--|
| [CLI](cli.md#flags) and the [agent skill](skill.md) | one process per task, text or `--json` out, the status as exit code | Claude Code, Codex and shell scripts |
| [MCP server](../README.md#use-it-from-an-mcp-client) | one `browse` tool over stdio or HTTP, with progress every step | Claude Desktop, Cursor and other MCP clients |
| [Python](../README.md#embed-it) | `await run_task(...)`, with a Pydantic `output_schema` | backend services and Python agents |
| [JavaScript](../README.md#use-it-from-javascript) | `Fastbrowse.start()` then `fb.run(...)`, with a Zod, ArkType, Valibot or JSON Schema `output` | Node.js apps and TypeScript agents |

**You keep control of policy.** The MCP server's own flags set ceilings for spend, steps and time, and whether
`authorize` is allowed at all. A calling model can ask for less, never more. The CLI and SDKs take the same limits per
run, plus allowed origins to restrict which sites a run may open.

**Your process can take part in a run.** The SDKs call back into your code while it runs:

- `on_event` (`onEvent` in JavaScript) receives the browser, including a cloud live-view URL, then each step, with any browser warning and notice that images are held back.
- `on_frame`, in Python, streams JPEG frames of the active tab.
- A secret resolver supplies a value only at the moment it is typed, on its own origin.
- `until` checks the final address in your code before the run counts as complete.
- `approve` (`authorize` over serve) asks your code about an irreversible step the task did not ask for, and a no refuses it and is remembered, while a throw or an unusable reply is no answer and refuses it once. A steer sends the person's own text to the driver's next turn, and the first step after that turn lists its id in `steer_ids`; a steer whose id appears on no step was not read before the run ended.
- `check_access`, in Python, is awaited before the browser starts and before every read and action.

**Every run ends with a status your code can act on.** The CLI also exits with the code in brackets. See
[Run statuses and exits](cli.md#results) for the full list.

| Status (CLI exit code) | What to do next |
|:--|:--|
| `complete` (0) | use `answer` and its citations, or the validated `data` and its evidence |
| `needs_login` (4) | read `wall` for the kind of sign-in and its origin; supply a secret for that origin, or run in your own Chrome |
| `needs_input` (5) | a required value or file was missing, or the run stopped before an irreversible action; pass the value with `--input` or `--file`, or ask the user and re-run with `--authorize` |
| `blocked` (6) | a bot check did not clear, or the site refused what the task asks; try your own Chrome or another route |
| `budget_exceeded` (7) | `budget` names the limit hit (steps default to 100); any answer gathered so far is kept, with its citations |
| `error` (1) | a model, browser or site failure; read `error` and the trace, and when `retryable` is true the same run later may pass |

A run you cancel ends `cancelled` (12) in the CLI. In Python, `run_task` raises `RunCancelled` instead, with a
`receipt` of the steps and charges. In JavaScript, `fb.run` rejects with an `AbortError`. In MCP, the `browse` call
returns a tool error.

## Who decides what

| | Decides | Never decides |
|:--|:--|:--|
| **The LLM driver** | which actions to take, when the task is done, which passages answer it; it writes an answer that needs composing | whether an action is allowed, secret values, arithmetic |
| **The decision model**, Jev by default | closed questions code gates on: is this action irreversible, did the task ask for it or forbid it, which captured records a count or total takes in | the next action on a page, or whether the run is done |
| **Code** | freshness and hit tests, authorization, secrets, quote matching, counts and totals, budgets | which action a new page needs |

## Why you can trust the answer

- **Quotes are checked, then copied.** The LLM writes each claim and names the passages behind it. Code finds each
  passage word for word in a page capture, and the citation carries the text cut from that capture, not the model's
  copy. Every claim links to the passage behind it.
- **Numbers are computed.** For "how many", "the total" or "the cheapest", the decision model says which records on the pages
  qualify. Code then counts, adds or compares them, checks the currencies match, and cites every record used. Where the driver
  wrote another value, it is told, and the value stands if it sends it again, citing what it quoted. A tallied value it changes
  is checked again.
- **Structured data cites its source.** With an output schema, data the schema refuses goes back to the driver to
  fix. Each top-level field cites the passages it came from. A required value the pages do not show is never
  invented.
- **A refusal instead of a guess.** A claim code cannot back is left out. If the answer cannot be backed at all, or a
  list was not fully read, the driver's done is refused with the reason and the driver plans again. The same done
  sent again on an unchanged page and refused for the same reason ends the run with what it read.

One limit to know: a cite on a structured field shows where a value came from, but code does not check the value
against that passage. Quotes in a written answer are checked word for word.

## Built-in guards for common browser-agent failures

| Failure | What fastbrowse does |
|:--|:--|
| Made-up or misread data | Quotes must match a page the run read, and a done with a claim that quotes nothing and computes nothing is refused. Code also works out counts and totals and tells the run once where its own differ; the run's answer stands. |
| Duplicate orders or submissions | A mutation is never retried automatically. Only an untouched opening page is reloaded. A run that already committed what the task asked for is refused a second commit. |
| Prompt injection from the page | The questions that allow an action see only the task and the page's origin, never the page text. Checks that do read the page can only refuse. |
| Runaway cost | `--max-dollars`, `--max-steps` and `--max-seconds` stop a run mid-way and keep what it found. A cost that cannot be priced stops a capped run. On a cloud browser the run starts, the spend limit also holds the browser and proxy cost the service has metered so far. |
| Sign-in walls and MFA | The run stops at `needs_login` and describes the wall. Secrets are typed only on their declared origin, and one-time codes come from Bitwarden or your own resolver. |
| Loops | A step that changes nothing is stated to the driver, which plans another way. A refused done sent again unchanged on an unchanged page ends the run. Every action spends a step, so the step limit (100 by default) ends any other run that never ends itself. |

## Agent or script?

You do not have to choose up front.

- **HTTP first.** Unless the run uses your own Chrome, it reads pages over plain HTTP and opens a browser only when
  a step needs one, such as a click or asking again for the address it has just read. `--fetch` never opens a browser,
  and `--browser` starts one from the first step.
Reading the page and checking the answer always run live.

**Bot checks and rate limits.** An AI model does not bypass website rate limits or CAPTCHAs on its own; access
depends on the browser environment and network identity. Driving your signed-in Chrome (`--extension`) uses your
residential IP and existing session, while cloud browsers (`--cloud`) rely on residential proxies. If a hard bot wall
still blocks a page, fastbrowse stops cleanly with `blocked` or a retryable `error` rather than hammering the site.

## What it can handle

- **Long pages.** The LLM sees the page around the viewport and can ask for any other part. Quotes and counts are
  checked against the whole page.
- **Custom and hidden controls.** Hover menus, elements with script click handlers, keyboard widgets such as
  sliders and sortable lists, and disabled buttons shown as disabled.
- **Overlays.** A sticky banner over a target is scrolled clear; a dialog in the way is reported as covered.
- **Visual questions.** When the task asks how a page looks, a screenshot is read as evidence, cited as the model's
  reading of the image.
- **Files.** Uploads are sent as bytes, so they work on a remote browser. Downloaded PDFs, spreadsheets, Word files
  and ZIP archives are read so their text can be quoted. In your own Chrome a PDF is saved and read rather than shown,
  since Chrome's PDF viewer would disconnect the run from its tab.
- **Your own browser.** Local runs work in a background tab without taking your window focus. A cursor drawn in the
  page shows where the agent acts; it never moves your mouse.
- **Local and self-hosted models.** Both the LLM driver (Ollama, LM Studio, vLLM or any OpenAI-compatible endpoint)
  and the decision model (self-hosted Jev, Ollama over System One, or the driver LLM itself) can run on your own machine or network with no
  cloud API keys. See [Local and self-hosted models](cli.md#local-and-self-hosted-models).

## Limits

- Irreversibility is judged by a classifier. A site can word a harmful button to look harmless, so state read-only
  constraints in the task.
- `allowed_origins` restricts the pages a run opens, not every network request those pages make.
- Once a secret is typed, live frames and recordings hold their last clean frame until the run ends.
- A fact read off a screenshot is the model's reading of the image, so code cannot match it word for word the way it
  matches a quote.
- A model that confidently misreads a page can still quote real text in support of a wrong conclusion. The citations
  let you check.

For safety details see the [Safety model](../README.md#safety-model) and
[Signed-in sites and secrets](cli.md#signed-in-sites). The full engineering specification, with every rule the
code follows, is [docs/design.md](design.md).
