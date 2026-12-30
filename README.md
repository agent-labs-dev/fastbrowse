<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.svg">
  <img src="assets/wordmark.svg" alt="fastbrowse" width="360">
</picture>

**Give your agent a browser.**

A browser agent that picks from the controls a page has, cites the page for every claim, and keeps
credentials, irreversible actions and spending under the control of code.

[![ci](https://img.shields.io/github/actions/workflow/status/agent-labs-dev/fastbrowse/ci.yml?branch=main&style=flat-square&label=ci)](https://github.com/agent-labs-dev/fastbrowse/actions/workflows/ci.yml)
[![pypi](https://img.shields.io/pypi/v/fastbrowse?style=flat-square&color=6366F1)](https://pypi.org/project/fastbrowse/)
![python](https://img.shields.io/badge/python-3.13%20%7C%203.14-475569?style=flat-square)
![license](https://img.shields.io/badge/license-MIT-475569?style=flat-square)
![status](https://img.shields.io/badge/status-beta-6366F1?style=flat-square)

</div>

---

## Why fastbrowse

- **It acts on what the page has.** Each page is indexed into the controls it has, and an LLM is shown them by number,
  with what its last actions did, and names the actions to take. It cannot click something that is not on the page,
  and there are no selectors to maintain. A decision model answers the questions code gates on, such as whether a
  click is irreversible and whether the task asked for it.
- **Your models.** Both are yours to pick: any LLM from a hosted provider, a local server or any OpenAI-compatible
  endpoint drives the run, and any supported decision model judges the gates, with [Jev](https://typesafe.ai) as the
  default. One local model can do both. See [Choose your models](#choose-your-models).
- **Answers you can check.** Every claim in a complete answer cites a verbatim quote from the page, with a link
  that scrolls to it. Pass a schema and get validated data back.
  A total a list states answers a count from the page that states it.
  Ask for the document title to get the tab name, or for a heading to get words from the page body.
- **Code holds the keys.** Submit, pay, delete and send stop until you allow them. A secret is typed only on the
  origin it was declared for, and models only see its name. Step, time and dollar limits are enforced in code.
- **Your own Chrome.** The CLI runs in the Chrome you are signed in to, through the
  [fastbrowse extension](https://chromewebstore.google.com/detail/fastbrowse/ghodfgfhbfaghhfdabopagbfopdjgpop),
  or in a Browser Use Cloud browser with `--cloud`. The SDKs also drive local Chrome and any Chromium browser or
  Electron app that is already running. If the extension cannot attach to a selected tab, the error
  includes its [tab ID](docs/cli.md#your-own-chrome).
- **One agent, every interface.** A CLI, a Python library, Node and Go SDKs that need no Python, an MCP
  server, and a skill for coding agents.

![fastbrowse signing in to Sauce Demo, adding a backpack and a bike light to the cart, checking out as Ada Lovelace, and answering with the order total cited to the page](docs/assets/demo.gif)

Recorded on fastbrowse 0.13.0 through its Chrome extension against Sauce Demo, a public practice store: 31.8
seconds, 12 steps and $0.0025 in model calls. The full-resolution recording is
[docs/assets/demo.mp4](docs/assets/demo.mp4).

On 53 live tasks run three times each, against three other agents under the same limits on Browser Use cloud
browsers, fastbrowse 0.10.0 passed 89.9% of its 159 attempts to the hosted Browser Use agent's 94.1%, Browser
Harness's 88.2% and Jev Ultrafast's 4.6%, and cost $0.0150 a run to the hosted agent's $0.5508, 36.6x less. It
was fastest on 35 of the 50 tasks two or more agents passed, against 11 for the hosted agent. That is the
published campaign, release-0.10.0: 53 tasks at three repeats, run 2026-11-09, fastbrowse-evals at commit
`2e94d24`, judged by anthropic/claude-opus-5.5 through OpenRouter. The hosted agent passed more attempts than
fastbrowse on this suite; cost and speed are the measures fastbrowse leads. See
[How it compares](#how-it-compares) and [Benchmark results](docs/benchmarks.md) for the runs each arm's figure
excludes.

## Try it

This page takes you from install to a first answer, then to a task that signs in. A run drives a real browser to
finish a task you describe in a sentence, and returns a cited answer, a status and a cost.

### Run it yourself vs. fastbrowse Cloud

fastbrowse is MIT-licensed open source software. Choose whether to run the agent yourself or call the managed API:

| | Run it yourself (local / self-hosted) | fastbrowse Cloud (hosted API) |
|:--|:--|:--|
| **Where it runs** | Your machine via the CLI, MCP server or Python, JS or Go SDK | Managed, isolated Chrome per run behind `api.fastbrowse.ai`, from its SDK or `fastbrowse --hosted` |
| **Browser** | Your signed-in Chrome (via extension), local Chrome or a Browser Use Cloud browser (`--cloud`, which is not fastbrowse Cloud) | Operated by Agent Labs; sealed sessions persist logins across runs |
| **Keys and billing** | Bring your own model key (`OPENROUTER_API_KEY`), or point both models at local endpoints with no API key | One console account; pay per run (free tier includes $2.00/month in run credit) |
| **Extra features** | Direct access to desktop sessions, local files and custom SDK callbacks | Schedules, webhooks, stored vaults, multi-user isolation and run history |
| **Best for** | Local development, coding agents and tasks using your own signed-in Chrome | Production apps, parallel jobs and tasks that run while your laptop is closed |

To start on **fastbrowse Cloud**, create an account in the [console](https://console.fastbrowse.ai), review
[fastbrowse Cloud](https://www.fastbrowse.ai/cloud/), or browse the [API reference](https://api.fastbrowse.ai/docs).

To **run it yourself**, follow the quickstart below.

### Quickstart (run locally)

You need:

- [uv](https://docs.astral.sh/uv/), which fetches Python 3.13 or newer itself.
- An [OpenRouter](https://openrouter.ai/) key, which pays for the default models: the LLM that drives the run and
  Jev, the decision model that judges what code gates on. [Choose your models](#choose-your-models) to use others.
- The [fastbrowse extension](https://chromewebstore.google.com/detail/fastbrowse/ghodfgfhbfaghhfdabopagbfopdjgpop)
  in Chrome. Register it once with `uvx fastbrowse extension install`.

```sh
export OPENROUTER_API_KEY=...
uvx fastbrowse "What is the title of the top story right now?" --start https://news.ycombinator.com/
```

A browser task runs in your own Chrome, signed in as you are, through the extension. With no extension connected the
command stops before it spends anything.

The starting address stays with the task in later model decisions and reads, so a phrase such as "the whole site"
keeps its starting context after navigation. A task can still ask to visit other sites.

Other keys and what they do:

| Variable | What it does |
|:--|:--|
| `BROWSER_USE_API_KEY` | with `--cloud`, runs in a Browser Use Cloud browser, which passes bot checks and prints a URL to watch the run live |
| `AI_GATEWAY_API_KEY` | serves the LLM through Vercel AI Gateway when `OPENROUTER_API_KEY` is unset; with both set, the automatically selected OpenRouter LLM moves to the gateway for the rest of the run if OpenRouter refuses its key |
| `FASTBROWSE_LLM_PROVIDER`, `FASTBROWSE_LLM_MODEL` | picks the LLM that drives the run: a hosted provider, a local server or any OpenAI-compatible endpoint |
| `FASTBROWSE_DECISION_SOURCE`, `FASTBROWSE_DECISION_MODEL` | picks the decision model: another Jev route, another decision host, or `llm` to ask the run's own LLM instead; the gateway also serves Jev as a last resort |

[Jev routing](docs/jev.md#provider-failover) covers the order and [other hosts](docs/jev.md#other-decision-hosts).
OpenRouter decision model pins use the catalog's context, price and image support, including for aliases.

Keys can live in a `.env` file in the working directory ([`.env.example`](.env.example) lists every setting), but
values named by `--secret` must be in the process environment.

Ways to install the command:

- `uv tool install fastbrowse` keeps the command on your PATH.
- `uv add fastbrowse` adds it to a project.
- `npm install fastbrowse` gives Node.js the same agent with no Python.
- `fastbrowse self-update` names how a copy was installed and prints the command that upgrades it.

### Choose your models

A run uses two models, and you pick each one:

- **The LLM driver** picks actions and composes answers. `FASTBROWSE_LLM_PROVIDER` selects OpenRouter (the default),
  the Vercel AI Gateway, OpenAI, Anthropic, Gemini, Groq, Together, Mistral, DeepSeek, xAI, Fireworks, Azure, a local
  Ollama, LM Studio or vLLM server, or any OpenAI-compatible endpoint, and `FASTBROWSE_LLM_MODEL` names the model
  ([LLM providers](docs/llm-providers.md)).
- **The decision model** answers the closed questions code gates on. Jev is the default.
  `FASTBROWSE_DECISION_MODEL` pins any decision model OpenRouter serves on the OpenRouter route, such as `google/gemini-decision-1`, and
  `FASTBROWSE_DECISION_SOURCE` selects Telnyx, OpenAI's Decisions API, Perplexity, AIMLAPI, Ollama, any System One
  server, or the driver LLM itself
  ([other decision hosts](docs/jev.md#other-decision-hosts)).

The gates' thresholds were measured on Jev; a run on a decision model they were not measured on says so in its trace
with a `decision_unvalidated` event.

Both models can run locally or on your internal network, so prompts and page data stay on your network. The simplest
setup asks one local model for both:

```sh
export FASTBROWSE_LLM_PROVIDER=ollama          # or lmstudio, vllm, custom
export FASTBROWSE_LLM_MODEL=qwen4:35b-a3b      # the model your server serves
export FASTBROWSE_DECISION_SOURCE=llm          # the same model answers the gates' questions
```

Or keep a separate decision model:

```sh
# Decision model (self-hosted Jev or another System One host)
export FASTBROWSE_DECISION_SOURCE=custom       # or ollama (defaults to http://localhost:11434)
export FASTBROWSE_DECISION_BASE_URL=http://localhost:8080
export FASTBROWSE_DECISION_MODEL=jev-1.16
```

- **No API keys required:** Leave `FASTBROWSE_LLM_API_KEY` and `FASTBROWSE_DECISION_API_KEY` unset if your servers
  take no bearer token. Cloud keys such as `OPENROUTER_API_KEY` are never sent to local or custom endpoints.
- **Keep browser traffic local:** Pair local models with your own Chrome (`--extension`, the CLI default) or SDK
  `LocalChrome`, and omit `--cloud`.
- **Use step or time limits instead of dollar caps:** Local endpoints report tokens rather than dollars, so
  `--max-dollars` stops after the first unpriced call. Bound local runs with `--max-steps` or `--max-seconds` instead.

See [Local and self-hosted models](docs/cli.md#local-and-self-hosted-models) for endpoint overrides, strict JSON
settings and provider details.

To work on fastbrowse itself:

```sh
git clone https://github.com/agent-labs-dev/fastbrowse.git && cd fastbrowse
uv sync --all-extras   # builds the Rust core, so it needs cargo (rustup installs the pinned toolchain)
cp .env.example .env   # then fill in the keys
uv run fastbrowse "What is the title of the top story right now?" --start https://news.ycombinator.com/
```

Steps go to stderr; the status, cost, step count, why a run stopped short, and the answer go to stdout. `--json`
prints the full result: every step, the quotes behind the answer, cost by component, and the build that ran it.

The exit code is the status, and only `complete` exits 0. A run that ends short of `complete` keeps its trace (every
model request and reply, with the pages it read) in a file only you can read, names it as `trace:`, and removes it
after 14 days; `FASTBROWSE_TRACE=0` in the environment keeps none ([docs/cli.md](docs/cli.md#results)).

To sign in, give the run a secret by name. Models see the name only, and the value is typed on the page's origin:

```sh
export SAUCE_PASSWORD=secret_sauce
uvx fastbrowse "Log in as standard_user with the saved password and add the backpack to the cart." \
  --start https://www.saucedemo.com/ --secret password=SAUCE_PASSWORD --authorize
```

For a read-only check that needs a saved login, explicitly ask the agent to sign in and supply the credentials
as named secrets for that origin. Signing in leaves the rest of the task read-only.

`--authorize` lets the run take irreversible actions, such as submitting, paying, deleting, sending or signing out, when the task asks for them; without it the
run stops at `needs_input` before one.

The [command-line reference](docs/cli.md#flags) has every flag, your own signed-in Chrome and Bitwarden logins,
driving open windows, model and provider settings, and every status with its exit code.

Run `fastbrowse doctor` to check the local setup. Set `FASTBROWSE_STATS` to a local log path and use
`fastbrowse stats` to summarise recorded runs.

## Use your own Chrome

Run fastbrowse in the Chrome you already use, where you are already signed in. You need
[uv](https://docs.astral.sh/uv/), Chrome and an [OpenRouter](https://openrouter.ai/) API key. Model calls are
billed by your provider; this mode needs no Browser Use Cloud key.

Extension versions:

- **0.1.2 or later** has the full command set.
- **0.1.1** can still run tasks, and releases request interception when the run closes.
- A run that finds an extension missing a required command stops before it spends anything and names the version to
  install.

If the Store does not list the version you need yet, run `fastbrowse extension path`, open `chrome://extensions`,
enable **Developer mode**, choose **Load unpacked** and select the printed folder.

1. Install the CLI and register it with your browser:

   ```sh
   uv tool install fastbrowse
   export OPENROUTER_API_KEY=...  # replace with your key
   fastbrowse extension install
   ```

2. [Add fastbrowse to Chrome](https://chromewebstore.google.com/detail/fastbrowse/ghodfgfhbfaghhfdabopagbfopdjgpop).
   Open it from Chrome's Extensions menu to see runs and their **Stop** buttons.
3. Start a task from your terminal:

   ```sh
   fastbrowse "What is the title of the top story?" --start https://news.ycombinator.com/ --extension --browser
   ```

A run that reaches the page confirms the connection. If it ends `error` with no browser connected,
[follow the setup checks](docs/troubleshooting.md#the-extension-is-not-connected). From inside an agent's sandbox,
the run must be able to read the extension's host directory and connect to its sockets; when the sandbox refuses
them, the run ends `error` with `no browser's fastbrowse extension can be reached from this process` and names
the refusal. Chrome shows a debugging bar while fastbrowse works.
The [setup and usage guide](docs/cli.md#your-own-chrome) covers signed-in tasks, browser selection,
permissions and stopping a run.

## Desktop app

`apps/desktop` is an Electron app that runs a task in its own window and shows the run beside the page: the step
timeline, a card that holds an irreversible step for your approval, a box to steer the run, the history of past runs with their ledger and, when you ask for one and `ffmpeg` is installed, their recordings, and each ending (`needs_login`,
`needs_input` and the rest) as what it is. It starts `fastbrowse serve` as a sidecar through the [TypeScript
SDK](packages/sdk/README.md) and plays the extension's part of the relay over `webContents.debugger`, so the same shim
drives its tabs. Each named profile keeps its own sign-ins between runs, and secrets you save are kept in the system
keychain and typed only on the origin you give. Gates stay in the core: the app carries your answer to `run/authorize`
and decides nothing itself. It runs on macOS and Linux; see the [desktop app guide](docs/desktop.md). Another Electron
app can embed the same relay, host, controller, history, secret store, and zero-import panel reducer through the
`fastbrowse/electron` and `fastbrowse/electron/panel` subpaths in the [TypeScript SDK](packages/sdk/README.md).

## How it compares

| | Browser Use agent (hosted) and BU Ultrafast | fastbrowse |
|:--|:--|:--|
| Choosing an action | hosted model and tools | an LLM you choose picks from indexed controls, and a decision model (Jev by default) judges what code gates on |
| Returns | an answer | an answer with quotes, or why it stopped |
| Cited answers | not graded for citations here | answers backed by captured quotes |
| Signing in | yes | `--secret` or a Bitwarden vault item; models see names only |
| Irreversible actions | explicit task instructions in our fixture tests | classifier plus a code-enforced authorization gate |
| Browser | cloud | your own Chrome through the extension (CLI default) or cloud with `--cloud`; the SDKs add local Chrome |

BU Ultrafast (`browser-use-ultrafast`) is the same hosted agent on Browser Use Cloud API V4 with the `bu-ultrafast`
model; `browser-use` runs it on the API's default model.

Benchmarking makes three comparisons:

- **C1, agent against agent:** fastbrowse against the hosted Browser Use agent on its default model and on
  `bu-ultrafast`, and Browser Harness, on the same tasks under identical limits with each agent at its own
  defaults. On the same 53-task catalog, fastbrowse alone passed 90.5% of its 159 attempts at $0.0149 a run. The
  published release-0.10.0 campaign also ran Jev Ultrafast, an open source agent the suite no longer measures: it
  passed 4.6% of 129 attempts at $0.0017 a run, since it returns no answer and cannot be given login credentials.
- **C2, browser against browser:** the same fastbrowse build on its own browser pool and on a Browser Use Cloud
  browser. In an earlier record (release-0.5.25), not on the published page, the pool passed fewer tasks.
- **C3, fastbrowse on its own browser pool against BU Ultrafast (`browser-use-ultrafast`):** not yet measured. It
  pairs `fastbrowse-pool` with the hosted agent on `bu-ultrafast`, each product on its own backend, over the 52
  tasks both run, three repeats each. Browser Use's vendor-reported 22 seconds and $0.0064 a task for Ultrafast
  cover the model only, with the browser and proxy billed separately, so they are not comparable
  with our figures.

The [benchmark page](https://fastbrowse.ai/benchmarks) publishes campaign release-0.10.0 (fastbrowse-evals at
commit `2e94d24`, run 2026-11-09, judged by anthropic/claude-opus-5.5 through OpenRouter). It measures 0.10.0,
whose agent had Jev pick each step; the LLM-driven agent in this release has not been through a published campaign,
so none of the figures above describe it.
[Benchmark results](docs/benchmarks.md) gives the sources, cost basis, each arm's excluded runs and the
limitations, and [eval results and workflow](docs/evals.md) covers the diagnostic suites.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg">
  <img src="assets/architecture.svg" alt="The run opens its start page, or the LLM opens one; each turn indexes the page, the LLM names the actions to take, code gates them and acts; done quotes the page word for word, and the answer cites every claim.">
</picture>

One LLM conversation drives every run: each turn it is told what its last actions did, shown the page, and names the actions to take. Its `done` quotes the page word for word. The decision model, Jev by default, judges what code gates on: whether an action is irreversible and which records a count, total or extreme takes in. The LLM also opens the first page itself when none is given and writes an answer that has to be composed. Code owns the gates: irreversible actions stop without
`--authorize`, secrets reach models by name only, and supported cookie banners are refused through autoconsent.
The model sees how long each step took and how far a scroll moved the page or a selected area.
If the model takes more than 45 seconds to choose an action, fastbrowse can retry once. Both requests can cost money.
More in [How it works](docs/how-it-works.md).

The core is Rust, in [crates/](crates), and every interface hands its work to it; the wheel carries it as
`fastbrowse._native` ([ADR 0004](docs/adr/0004-rust-core-by-default.md)). Against the Python core it replaced, it
reached the same result on all 36 fixture tasks with 18x less agent CPU, 54x faster startup and 5.4x less peak
memory ([measurements](bench/results/rust-vs-python.md)).

## Embed it

`run_task` runs one browser task from Python and returns a `RunResult`: the status, the answer, the quotes behind it
and what it cost. `uv add fastbrowse` first, then:

```python
import asyncio

from pydantic import BaseModel

from fastbrowse import run_task
from fastbrowse.models import Limits


class Release(BaseModel):
    package: str
    version: str


async def main() -> None:
    result = await run_task(
        "Find the httpx package and report its name and latest released version.",
        start="https://pypi.org/",
        output_schema=Release,
        limits=Limits(max_dollars=0.10),
    )
    print(result.status, result.data, f"${result.cost.known_dollars:.4f}")
    for evidence in result.evidence:
        print(f'  "{evidence.quote}" from {evidence.url}')


asyncio.run(main())
```

### Choosing the browser

With no browser argument, `run_task` starts a Browser Use Cloud browser with `BROWSER_USE_API_KEY`, or the key in
`browser_api_key=`. The CLI defaults to your own Chrome through the extension instead.

- `chrome=LocalChrome()` runs local Chrome instead.
- `cloud_extensions=[...]` loads up to three of your account's Browser Use Cloud extensions into a cloud browser.
- `cloud_region="eu"` runs the cloud browser in Browser Use Cloud's EU region (default `us`, or `FASTBROWSE_CLOUD_REGION`).
- `cloud_timeout_minutes=` sets the cloud browser lifetime from 1 to 240 minutes (default 60 for runs, 15 for `open_cloud_browser`).
- `cloud_no_proxy=True` disables the cloud proxy for a direct connection (cannot be combined with `proxy_country=`).
- `cloud_network_policy_id=` attaches a Browser Use Cloud network policy UUID, and `cloud_metadata={...}` attaches up to 10 key-value labels (credentials are refused).
- `cloud_allow_resizing=True` lets the 60fps live viewer resize the remote viewport (off by default to keep stealth dimensions fixed). `cloud_solve_captchas=` and `cloud_pdf_renderer_enabled=` default to `True`.
- `cdp_url=` or `cdp_port=` drives a browser already running: the run opens and closes its own tab and leaves the
  rest, though cookies the task sets can persist.
- `attach=True`, `target_match=` and `foreground=True` work as the matching flags do.

Passing a cloud key and a CDP address together is an error.

### Recordings

`record=Path("run.mp4")` writes captioned and plain videos, and needs ffmpeg. Both show the agent's cursor, which
the page draws. A long closing card shrinks to keep the task and outcome in the frame.

### A cloud browser that outlives a run

`open_cloud_browser(browser_api_key=...)` starts a Browser Use Cloud
browser no run owns and returns a `CloudBrowser` with its `id`, `cdp_url`, `live_url` and `region`. It takes `run_task`'s
cloud options without the `cloud_` prefix (`profile=`, `extensions=`, `timeout_minutes=`, `region=`, `allow_resizing=`, `network_policy_id=`, `solve_captchas=`, `pdf_renderer_enabled=`, `metadata=`; pass `proxy_country=None` for a direct connection). Runs given
its `cdp_url` with `attach=True` leave it running, and `stop_cloud_browser(browser, browser_api_key=...)` stops
it in its region; until then it bills, up to its timeout. A start that fails or is cancelled stops the browser it created.
`cloud_browser_proxy`, `update_cloud_browser_proxy` and `cloud_browser_downloads` inspect or update proxy routing and list downloads on a kept browser without stopping it.
`live_viewer_url(browser.live_url, read_only=True, ui=False, fit=False, stats=False)` formats the 60fps live viewer URL with query parameters before `#wss=...` while preserving the fragment byte-for-byte.

```python
from fastbrowse import open_cloud_browser, run_task, stop_cloud_browser


async def main() -> None:
    browser = await open_cloud_browser(browser_api_key=KEY, profile=PROFILE_ID, timeout_minutes=60)
    print("watch at", browser.live_url)
    try:
        await run_task("Open my inbox.", cdp_url=browser.cdp_url, attach=True)
    finally:
        await stop_cloud_browser(browser, browser_api_key=KEY)
```

### Your own script on the page

`connect_cdp()` hands you the attached page without the agent:

```python
from fastbrowse import connect_cdp


async def main() -> None:
    async with connect_cdp(9222, target_match="my-project") as page:
        print(await page.observe())
```

`page.artifacts` holds the files the page kept. `page.downloads` lists every file it offered to save, with
why one was not kept or its text not read.

### Access controls

- `allowed_origins=["https://app.example.com"]` limits the documents a run may read and control to those exact
  origins. Navigations, redirects, frames and popups elsewhere are refused before they are sent, so a sign-in
  that redirects through another origin needs it listed too. It scopes documents, not the network, and a scoped
  run sends no live frames or screenshots and cannot record. The JavaScript, Go, Java and .NET clients take it as
  `allowedOrigins` or `AllowedOrigins`.
- `check_access=`, which only the Python API offers, is an async callback awaited before the browser starts and
  before every read, navigation and action. If it raises, the run ends with status `error` (`connect_cdp` raises `BrowserError`), naming only the
  exception's type.

### Citations

`result.citations` holds a `Citation` per numbered link in `result.answer`: `id`, `text`, `url`, `quote` and
`deep_link`.

- Each claim cites the notes it states. A count, total, cheapest or largest value is also worked out in code from
  every note read, and cites each record it rests on when both agree. Code's value only advises the run: when they
  differ the run is told, and a value it keeps stands, citing the passages it quotes. A tallied value it changes is checked again.
- The text a site shows in reply to a step the run sent, such as a save confirmation, is a note too, and a claim
  about it cites it.
- A `quote` is the page's text, a table row as its cells separated by spaces.
- A `deep_link` is a [text fragment](https://wicg.github.io/scroll-to-text-fragment/#syntax) URL that scrolls to the
  quote; it may not resolve on a page that changes or needs a session. A quote of a field's value or of a checkbox or
  radio button's state, such as `Pizza Size: Medium: checked`, is a line written from the control, so its `deep_link`
  is the page's address with no text fragment added.

Each page a quote was read from is kept as a `capture` artifact in `result.artifacts`, holding the masked page text.
The quote's `Evidence` names it in `capture_artifact`, and `start` and `end` index into that text. Its `links` lists
each link inside the quote: the link's `text`, where that text sits as `start` and `end`, and the `href` it leads to.

Captures go where downloads go, so pass `downloads` (`--downloads DIR` on the command line) to keep them. Without it a
run's files are removed when it ends, so its result lists none of them and leaves `capture_artifact` unset. A page
fetched over HTTP keeps none.

Secret-safe screenshots used for image reads use the same storage, and are kept and listed on the same terms. A storage
failure or deadline can leave an image unavailable; a result reference is not a durability guarantee. This applies to
browser pages with screenshot storage, not HTTP-only or other pages whose artifact sink does not support screenshots.

### Watching a run

- `on_event=` gets a `BrowserEvent` with a cloud browser's live-view URL, then a `StepEvent` per step, carrying the
  facts that step added. It also receives `BrowserWarningEvent` objects with closed `operation`, `failure` and `reason` codes,
  without page content or transport error text. An `ImagesHeldEvent` comes once, when the driver is first told no
  image of the page is shown, with the reason (`address_credential`, `secret_typed` or `start_secret`).
  `Config(step_frames=True)` adds a PNG of each step's page.
- `approve=` is awaited with an `AuthorizeRequest` for an irreversible step the task did not ask for. True sends it;
  False refuses it as the person's, the step's `refused_by` is `person`, and the run does not ask about it again. A
  raise or a non-bool is no answer: the step is refused once by code, with the reason that the person did not answer.
  `steer=` takes a `fastbrowse._native.Steer`: `send(steer_id, text)` gives the driver the person's own text at its
  next turn, and the first step recorded after it lists the id in `steer_ids`. A steer whose id appears on no step was
  not read before the run ended: the run's end is the signal.
- A task requesting a final screenshot receives a safe PNG in `result.final_frame` without enabling step frames.
  JSON clients receive a `screenshot` artifact with a base64 data URI. A missing requested image ends a
  finished task `error` (`FinalFrame/uncaptured` or `FinalFrame/withheld`).
- `Config(step_choices=True)` adds `choices` to each step the driver took: the controls it was shown, each with its
  `id`, `role`, masked `label` and `context` (the card or row that tells twins apart) and `operations`, and the ones
  it acted on marked `chosen` (a drag marks its destination too). It shows whether the element a run should have
  used was there to pick. Off, a step has no `choices` key.
- `on_frame=` gets JPEG frames of the active tab as they render. The handler runs on your event loop, so it
  must honour cancellation: one that swallows `CancelledError` keeps `asyncio.run` waiting at shutdown.
- `with traced() as events:` collects the run's trace in-process, as `--trace` writes it.

No frame or screenshot is sent while a resolved secret may show on the page.

### Cancellation and receipts

A cancelled `run_task` raises `fastbrowse.models.RunCancelled`, an `asyncio.CancelledError` with a `receipt` of
reported steps, known cost lines and finished recordings once the browser closes. A cancellation before the core
starts may have no receipt. The receipt has no status or answer; unpriced charges stay `unknown`.

- `ConfigurationError` and `RecordingError` also carry a `receipt` when they stop a run after work or charges have
  accrued; otherwise their `receipt` is `None`.
- JSON-RPC preserves this receipt in error data, or in the error result for recording failures.
- MCP keeps it in `_meta["fastbrowse.ai/receipt"]` beside the tool error.
- A callback failure raises the original exception with a `receipt` attribute when the core retains one, including
  when the callback fails as the run completes.

### Your own models and HTTP client

`run_task(llm=...)` and `run_task(jev=...)` take your own LLM client and decision model client. A `jev` client is asked
at Jev's limits and thresholds whatever model it calls; to have fastbrowse apply another decision model's own profile,
choose it with `FASTBROWSE_DECISION_SOURCE` instead. See [Jev routing](docs/jev.md#provider-failover) and
`fastbrowse.llm`.

`run_task(http=...)` sends the run's requests through your own `httpx.AsyncClient`.

- Runs on one client keep no more of them in flight than its `max_connections`, on HTTP/2 as on HTTP/1.1. The rest
  wait in fastbrowse, each no longer than its timeout. A request dropped while it waits was never sent, so it costs
  nothing.
- When a run stops waiting for a request the client already has, because it was cancelled or a batch beside it
  failed, the request stops at the next chunk of its answer, which goes unread. Cancelling a request inside httpx's
  pool can leave the connection stuck, until every later request on the client fails with `PoolTimeout`.
- fastbrowse counts its own requests and no others, so give the runs a client of their own: requests your code sends
  on it at the same time can still queue fastbrowse's inside httpx.

### Choosing the model backend without the environment

`run_task(settings={...})` takes the same names as the environment variables (`OPENROUTER_API_KEY`,
`AI_GATEWAY_API_KEY`, `TYPESAFE_API_KEY`, `FASTBROWSE_DECISION_SOURCE`, `FASTBROWSE_LLM_PROVIDER`,
`FASTBROWSE_LLM_MODEL` and the rest) and reads them instead of the environment and `.env`, so a service that keeps
its credentials elsewhere hands the run exactly the keys it means to:

```python
result = await run_task("Find the latest httpx release", settings={"OPENROUTER_API_KEY": my_key})
```

### The same rules outside a run

- `fastbrowse.origins` (`origin_of`, `parse_origin`) parses `allowed_origins` as the run does.
- `fastbrowse.safety` (`secret_allowed`, `origin_of`, `ScopedSecrets`) answers where a secret may be typed, `*.`
  patterns included.
- `fastbrowse.totp.one_time_code(key)` makes the codes an authenticator key gives.

Each wraps the core's own rule, so the answer before a run is the one the run gives.

### Moving from 0.8

The Python modules that 0.9 removed with the Python core have these replacements:

| 0.8 import | Now |
|---|---|
| `fastbrowse.adapters.browser_use_cloud.BrowserUseCloudBrowser` | `open_cloud_browser` to start one and `stop_cloud_browser` to stop it, without the `http=` argument |
| `fastbrowse.models.BrowserConnection` | `fastbrowse.CloudBrowser`, holding `id`, `cdp_url`, `live_url` and `region` |
| `fastbrowse.clients.environment.Settings` | `run_task(settings={...})`, keyed by the environment variable names |
| `fastbrowse.adapters.totp` (`TotpError`, `one_time_code`) | `fastbrowse.totp` |

## Use it from JavaScript

`npm install fastbrowse` gives a Node.js 20+ program the same agent with no Python on the machine. The SDK has no
dependencies. npm also installs a native binary for your platform (`@fastbrowse/darwin-arm64`, `darwin-x64`,
`linux-arm64`, `linux-x64` or `win32-x64`); no install script runs and nothing downloads on first use.

It reads the same keys from your environment, and finds local Chrome, starts a cloud browser or drives one already
running, as the CLI does.

```sh
npm install fastbrowse zod
export OPENROUTER_API_KEY=...
```

```ts
import { Fastbrowse } from 'fastbrowse';
import { z } from 'zod';

const Release = z.object({ package: z.string(), version: z.string() });

const fb = await Fastbrowse.start({ local: true });
try {
  const result = await fb.run('Find the httpx package and report its name and latest released version.', {
    start: 'https://pypi.org/',
    output: Release,
    limits: { maxDollars: 0.1 },
    onEvent: event => {
      if (event.type === 'step') console.error(event.step.operation, event.step.target);
    },
    signal: AbortSignal.timeout(120_000),
  });
  console.log(result.status, result.answer);
  if (result.status === 'complete') console.log(result.output.package, result.output.version);
  for (const evidence of result.evidence) console.log(`  "${evidence.quote}" from ${evidence.url}`);
} finally {
  await fb.close();
}
```

- One instance runs one task at a time; start more instances to run side by side. The process exits with yours.
- `run` resolves with the result whatever the status. It rejects when no run finished (`RpcError` for a refused
  request, `AbortError` when `signal` stopped it, `ProcessExitedError` when the process is gone), and with
  `OutputValidationError` when the data fails your schema.
- The result is Python's `RunResult`, with Python field names.
- `output` is `data` validated by your Zod (4.2+), ArkType or Valibot schema, or a plain JSON Schema. The driver
  writes the data itself when it finishes, and data the schema refuses is sent back to it to rewrite; if it still
  fails, `run` rejects with `OutputValidationError`.

Secrets and the final check stay in your code:

```ts
await fb.run('Log in as standard_user with the saved password and add the backpack to the cart.', {
  start: 'https://www.saucedemo.com/',
  authorization: { irreversibleActions: true },
  secrets: {
    refs: [{ name: 'password', origins: ['https://www.saucedemo.com'] }],
    resolve: name => vault.get(name),
  },
  until: url => url.endsWith('/cart.html'),
});
```

`resolve` is called each time a value is typed, only on an origin its ref covers. `until` gets the final address,
and anything but `true` keeps the run from `complete`. `approve` is asked about an irreversible step the task did not
ask for: `true` sends it, `false` declines it for good, and a throw or any other value is no answer, so the step is refused
once and may be asked about again. A `Steering` passed as `steering` sends the person's text while the run goes on:
`await steering.send('use the second address')`. The id it returns appears in a step's `steer_ids`; an id on no step was
not read before the run ended. The other options are `run_task`'s in camelCase; the
[SDK README](packages/sdk/README.md) lists them with the error model.

To drive browser actions turn by turn with your own model while fastbrowse keeps its authorization, secret, citation,
and budget gates, call `fb.openSession(task, options)` and step through `session.act`, `session.done`, `session.giveUp`,
and `session.close` (see the [SDK README](packages/sdk/README.md#turn-by-turn-sessions)).

There is no binary for musl systems such as Alpine; point `binaryPath` or `FASTBROWSE_BINARY` at your own. The
macOS binaries are ad-hoc signed, not notarized, and the Windows binary is unsigned. Bun and Deno are untested.

## Use it from Go

The [Go module](go) starts the fastbrowse binary and runs tasks over the same protocol the JavaScript SDK uses:

```sh
go get github.com/agent-labs-dev/fastbrowse/go
```

```go
client, err := fastbrowse.Start(ctx, fastbrowse.Options{})
if err != nil {
	return err
}
defer client.Close(context.Background())
result, err := client.Run(ctx, "What is the top story's title?", fastbrowse.RunOptions{
	Start: "https://news.ycombinator.com/",
})
```

The first `Start` downloads the release's binary for the platform into the user cache directory, checked against
the SHA-256 the module pins; `Options.BinaryPath` or `FASTBROWSE_BINARY` names another. Cancelling `ctx` stops a run
once its browser has closed. `RunOptions` takes the same options as the SDK: `OutputSchema`, `Secrets`, `Until`,
`OnEvent` and `OnFrame`. One client runs one task at a time.

## Rust, Java and .NET

Clients for Rust ([crates/fastbrowse](crates/fastbrowse)), Java and Kotlin ([java](java)) and .NET
([dotnet](dotnet)) are in this repository and run tasks the way the JavaScript and Go SDKs do. None is on
crates.io, Maven Central or NuGet, so `cargo add fastbrowse`, the Maven coordinates and
`dotnet add package Fastbrowse` do not resolve. Build each from a checkout and give it a fastbrowse binary of your own.

## Use fastbrowse with your agent

Install the [fastbrowse skill](docs/skill.md) to delegate website tasks from any agent that supports Agent
Skills, such as Codex or Claude Code. It uses the MCP server when connected, or the CLI, and keeps the task's
citations, status, authorization and budget. [Nebula](https://www.nebula.gg/) also runs fastbrowse in its agent
harness, with Bitwarden or 1Password logins scoped to authorized websites.

## Use it from an MCP client

`fastbrowse-mcp` serves one `browse` tool over [MCP](https://modelcontextprotocol.io) to Claude Code, Claude
Desktop, Cursor or any MCP client, so the model in that client can delegate a website task. It reports progress every
step and returns:

- the answer, with numbered citation links, and typed `fields` if asked for;
- the quotes behind the answer;
- the status and what to do next;
- its cost and the browser it ran in.

By default the server runs each call in a Browser Use Cloud browser, which needs `BROWSER_USE_API_KEY`; the flags
below choose your own Chrome instead.

```sh
claude mcp add fastbrowse -e OPENROUTER_API_KEY=... -e BROWSER_USE_API_KEY=... \
  -- uvx --from fastbrowse fastbrowse-mcp --max-dollars 0.25
```

For a client configured by JSON, such as Claude Desktop:

```json
{
  "mcpServers": {
    "fastbrowse": {
      "command": "uvx",
      "args": ["--from", "fastbrowse", "fastbrowse-mcp"],
      "env": { "OPENROUTER_API_KEY": "...", "BROWSER_USE_API_KEY": "..." }
    }
  }
}
```

The server's flags set what a calling model may do; a call can ask for less, never more.

| Flag | Effect |
|:--|:--|
| `--launch`, `--headed`, `--profile DIR` | start separate Chrome; a headed window or kept profile implies launch |
| `--foreground`, `--downloads DIR`, `--cursor`, `--no-cursor` | fixed for every call |
| `--cloud-profile ID` | every call runs as that cloud profile |
| `--local`, `--extension`, `--extension-browser LABEL` | every call runs in your own Chrome through the fastbrowse extension; see [Your own Chrome](docs/cli.md#your-own-chrome) |
| `--allow-authorize` | let a call pass `authorize`; without it irreversible actions always stop at `needs_input` |
| `--secret NAME=ENV_VAR@ORIGIN` | typed when a call's start page is on `ORIGIN`; the model sees `NAME` only |
| `--bitwarden ITEM` | a vault login a call may name in `bitwarden` |
| `--max-steps N`, `--max-dollars N`, `--max-seconds N` | ceilings per call; the dollar ceiling covers a cloud browser's charges as the service meters them; steps default to 100, the others to unlimited; with no step limit and no other limit, nothing bounds a run |
| `--max-concurrent N` | runs at once, default 1; more calls wait |
| `--transport http`, `--host`, `--port` | streamable HTTP at `/mcp` instead of stdio |

Over HTTP, set `FASTBROWSE_MCP_TOKEN` and every request but `/healthz` needs `Authorization: Bearer <token>`; the
server refuses to bind beyond loopback without one.

A run takes seconds to minutes, so raise the client's tool timeout if it has one (`MCP_TOOL_TIMEOUT` in Claude
Code).

## Safety model

Three rules keep a run from doing harm or leaking a credential.

- **Irreversible actions.** Jev judges each click, key chord, file attached to an input and dialog acceptance,
  including Enter presses.
  - Without authorization, an irreversible action stops at `needs_input`.
  - Authorization covers what the task asks for: a step it names, or one its outcome cannot take effect without, such
    as a crop dialog's save or a wizard's next. A task that asks only to fill a form in does not ask to send it: the
    run is done once every field the task names holds what it gives, and a step the task leaves for you is not taken.
  - An action the task says not to take ("do not click Upload") is refused, authorized or not. So is opening one
    of your messages or notifications when the task says to leave them as they are, since a site can mark it as read.
  - This is a classifier, not a guarantee: a page can word a harmful control to look harmless.
  - Each question about a save names the fields the run replaced, with their values before and after, so an edit of
    an item the task never named is judged as it is.
- **Secrets.** Models see names only. A value is resolved at the moment it is typed, only on its declared origin, and
  redacted from everything the run returns. A password field is typed only from a stored secret.
  - The user name and password of every address (`https://user:pass@host/`), in the start, the task, the context,
    the inputs or a page the run reaches, are blanked from everything models are shown and everything the run writes
    out, however the address is encoded, while the browser opens the address as written.
  - Elsewhere in text only the credential is blanked: the password, or the user name when there is no password,
    wherever its letters appear, so a short one also blanks them inside other words.
  - Live frames and recordings are held for the rest of the run once an address with credentials is seen.
  - A token in an address's path or query is shown as written.
- **Page content is data.** Every prompt says so, and what a run reports is copied from quotes on the page.

## Evals and development

[Eval commands](docs/evals.md) cover running suites, publishing results and regenerating evidence; the
[compact results feed](docs/results/summary.json) is generated from published rows. See
[CONTRIBUTING.md](CONTRIBUTING.md) for setup and checks, [docs/design.md](docs/design.md) for the browser layer,
and [docs/jev.md](docs/jev.md) for the Jev assumptions checked against Typesafe's documentation. Report a
vulnerability privately, as [SECURITY.md](SECURITY.md) describes.

## Changelog

[CHANGELOG.md](CHANGELOG.md) records each release, and every
[GitHub release](https://github.com/agent-labs-dev/fastbrowse/releases) publishes its entry.

## Credits

Thanks to Dhaiwat10, jmclark-lab and imranye for code, to Adam13y for the known-answer safety scenarios, and to
everyone who reported a bug or asked for a feature, here or on Product Hunt. [CREDITS.md](CREDITS.md) has the full
list.

## License

MIT, copyright Agent Labs. Adapted third-party code is credited in [NOTICE](NOTICE).
