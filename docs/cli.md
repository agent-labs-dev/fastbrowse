# Command-line reference

Every flag, browser option, model setting and exit status of the `fastbrowse` command. The examples assume
`uv tool install fastbrowse`; in a checkout, prefix them with `uv run`. The
[README](../README.md#try-it) has the first run; [troubleshooting](troubleshooting.md) takes each status
from cause to next step.

A task must contain non-whitespace text. Empty tasks are refused before model or browser setup.

## Flags

The flags fall into six groups: the task, the browser, safety and sign-in, limits and output, and the cursor.

Steps go to stderr; the status, cost, step count, why a run stopped short, and the answer go to stdout. `--json`
prints the full result: every step, the quotes behind the answer, and cost by component, with the total in `dollars`
beside `status` and `cost_complete` false when a line reported no cost or has not settled, and on a cloud browser the
`live_url` printed as `watch live` when the run gave one. The plain line names
those lines after the total, such as `no reported cost for llm:action` or `not yet settled: proxy`.

A document title names the browser tab. A heading comes from the page body. If the agent cannot find a
heading, it is asked to quote the opening words and describe what it sees. A heading can appear as plain
text when the page groups it with other content.

This example passes a secret and authorizes irreversible actions:

```sh
export SAUCE_PASSWORD=secret_sauce
fastbrowse "Log in as standard_user with the saved password and add the backpack to the cart." \
  --start https://www.saucedemo.com/ --secret password=SAUCE_PASSWORD --authorize
```

### The task

| Flag | Effect |
|:--|:--|
| `--start URL` | the first page; a missing scheme gets `https`, or `http` for `localhost` and a loopback address, and an explicit scheme is never rewritten; when omitted, the run opens an address the task writes, or the LLM opens a page |
| `--context TEXT` | background the run may use but never treats as the task |
| `--input NAME=VALUE` | a named value the task refers to ("the TEXT input"), stated to the models by name and value and typed into a field by name (repeatable) |
| `--file PATH` | a local file the run may attach to a file input on the page, offered under its file name, so a task can say "upload shrike_lid.stl"; the file is read when the run starts and sent to the page as bytes, also to a browser on another machine (repeatable) |

### Browser

| Flag | Effect |
|:--|:--|
| `--extension` | run in your own Chrome, signed in as you are, through the fastbrowse extension; this is the default for a browser task, see [Your own Chrome](#your-own-chrome) |
| `--local` | an alias for `--extension` |
| `--extension-browser LABEL` | with the extension connected in more than one browser, use the one its popup labels `LABEL` |
| `--open-chrome` | with the extension, start Chrome (or the browser `FASTBROWSE_CHROME` names) when no browser has it connected, and wait up to a minute for it to connect; a shell with no display still ends `error` |
| `--cloud` | run in a Browser Use Cloud browser instead, which needs `BROWSER_USE_API_KEY`. The run, its models and its billing stay on this machine; it does not call the hosted fastbrowse Cloud API |
| `--hosted` | send the whole run to the hosted fastbrowse API, which runs the agent, its models and the browser and bills the account of the key in `FASTBROWSE_API_KEY` (`FASTBROWSE_BASE_URL` points it at another deployment); both are read from the process environment, then from `.env` in the working directory. The task, `--start`, `--context`, `--authorize`, `--secret`, `--input`, `--max-steps`, `--max-seconds`, `--max-dollars`, `--output-schema`, `--allowed-origin` and `--json` go with it, and a secret's value is sent for the run, typed only on its origin. Ctrl-C cancels the run on the service, waiting up to a minute for a submission still in flight to name its run and up to a minute for the cancel to be answered. `--json` prints the run as the API returns it |
| `--cloud-profile ID` | with `--cloud`, run on a signed-in Browser Use Cloud profile |
| `--proxy-country CC` | with `--cloud`, browse from that country (`uk`, `de`, ...; default `us`); starts the cloud browser before reading |
| `--no-proxy` | with `--cloud`, disable the Browser Use Cloud proxy for a direct connection; cannot be combined with `--proxy-country`; starts the cloud browser before reading |
| `--viewport WIDTHxHEIGHT` | with `--cloud`, the screen size requested from the cloud Chrome (320x320 to 6144x3456); does not emulate mobile, touch, device scale or user agent. Refused without `--cloud` |
| `--cloud-region REGION` | with `--cloud`, select the Browser Use Cloud region: `us` or `eu` (default `us`, or `FASTBROWSE_CLOUD_REGION`) |
| `--cloud-allow-resizing` | with `--cloud`, let the 60fps live viewer resize the remote viewport (off by default to keep stealth dimensions fixed) |
| `--cloud-network-policy-id ID` | with `--cloud`, attach a Browser Use Cloud network policy UUID; starts the cloud browser before reading |
| `--no-cloud-solve-captchas` | with `--cloud`, disable Browser Use Cloud's built-in CAPTCHA solver |
| `--no-cloud-pdf-renderer` | with `--cloud`, disable Browser Use Cloud's built-in PDF renderer |
| `--cloud-timeout-minutes MINUTES` | with `--cloud`, set how long the cloud browser may live, 1 to 240 minutes (default 60) |
| `--cloud-extension ID` | with `--cloud`, load a Browser Use Cloud extension UUID (repeatable, up to 3); starts the cloud browser before reading |
| `--fetch` | read pages over HTTP with no browser, for a task that only reads; a page it cannot read, such as one scripts build, ends the run `blocked` and says to use a browser |
| `--browser` | start a cloud browser from the first step, rather than reading over HTTP until the task needs one; extension runs already start in Chrome |
| `--attach` | with the extension, drive the window you have open instead of a tab of its own |
| `--target-match TEXT` | with the extension, attach to the first window whose title or URL contains `TEXT` (implies `--attach`) |
| `--foreground` | bring the run's tab to the front instead of working behind the current one |

### Safety and sign-in

| Flag | Effect |
|:--|:--|
| `--authorize` | allow submit, pay, delete, send and sign out; otherwise the run stops at `needs_input`. It does not override a task that says to change nothing, not to download, or not to take an action |
| `--secret NAME=ENV_VAR[@ORIGIN]` | let the agent type `$ENV_VAR` on `ORIGIN` (`https://*.site.com` covers its hosts), or on the `--start` origin; models see `NAME` only |
| `--bitwarden ITEM` | use a vault login on the origin its saved URIs match, including its one-time code |

### Limits and output

| Flag | Effect |
|:--|:--|
| `--max-steps N`, `--max-dollars N` | bound steps and spend: model calls and, on a cloud browser the run starts, its browser and proxy charges; steps default to 100, spend to unlimited; with no step limit and no other limit, nothing bounds a run |
| `--max-seconds N` | bound elapsed time; step and dollar limits do not. Set one for a run nobody watches |
| `--max-llm-calls N`, `--max-jev-calls N` | bound the driver LLM's and Jev's calls |
| `--output-schema FILE` | a JSON Schema file; a `complete` run returns `data` that fills it, printed after the answer and in `--json` |
| `--allowed-origin ORIGIN` | the only origins the run may open (repeatable). Needs `--cloud` or `--fetch`, and cannot be combined with `--record` |
| `--downloads DIR` | keep downloaded files, page captures and screenshots; without it they are removed when the run ends and the result lists none |
| `--json` | print the full result |
| `--trace FILE` | append each model call with its full request and reply, read and check, and with `--extension` every message to and from the extension (image data left out), to `FILE` as JSON lines (`-` for stderr); `FASTBROWSE_TRACE` does the same for `serve` and MCP. See [Traces](#traces) |
| `--record FILE` | save a captioned MP4 of the run, and the same video without captions beside it with `.plain` before the extension (`run.mp4` and `run.plain.mp4`); needs `ffmpeg`. It shows what the pages showed, so watch it before sharing. The closing card scales down when its task, answer, sources and outcome exceed the frame height. `--fetch` starts no browser, so it cannot be combined with `--record` |

### Cursor

| Flag | Effect |
|:--|:--|
| `--no-cursor` | don't draw the agent's cursor. By default fastbrowse draws its focus marker inside the page wherever the page can be seen: your own Chrome, a headed or attached browser, a cloud browser's live view, or a `--record` video. It glides to each action point, closes its brackets as it lands and pulses on each press, and is never in what the model reads |
| `--cursor` | draw the cursor in every run, including a headless one nobody watches |

### Flags that cannot be combined

Some flags are refused together, with exit status 1 before the run starts. `fastbrowse --help` ends with the same list.

- `--fetch` starts no browser and its pages can only follow links and scroll, so it refuses every browser flag: `--browser`,
  `--cloud`, `--local`, `--extension`, `--extension-browser`, `--headed`, `--profile`, `--cloud-profile`, `--cdp-url`,
  `--cdp-port`, `--attach`, `--target-match`, `--foreground`, `--proxy-country`, `--no-proxy`, `--viewport`,
  `--cloud-region`, `--cloud-allow-resizing`, `--cloud-network-policy-id`, `--no-cloud-solve-captchas`,
  `--no-cloud-pdf-renderer`, `--cloud-timeout-minutes`, `--cloud-extension`, `--record`, `--downloads`, `--cursor` and
  `--open-chrome`.
- `--fetch` also refuses every flag that types, attaches or submits: `--secret`, `--bitwarden`, `--input`, `--file`
  and `--authorize`.
- `--hosted` refuses every flag that picks or shapes a browser on this machine or writes a file here, and the flags
  the API has no field for: `--cloud`, `--local`, `--extension`, `--extension-browser`, `--headed`, `--profile`,
  `--cloud-profile`, `--cdp-url`, `--cdp-port`, `--attach`, `--target-match`, `--foreground`, `--proxy-country`,
  `--no-proxy`, `--viewport`, `--cloud-region`, `--cloud-allow-resizing`, `--cloud-network-policy-id`,
  `--no-cloud-solve-captchas`, `--no-cloud-pdf-renderer`, `--cloud-timeout-minutes`, `--cloud-extension`, `--fetch`,
  `--browser`, `--open-chrome`, `--record`, `--downloads`, `--trace`, `--cursor`, `--no-cursor`, `--bitwarden`, `--file`,
  `--max-llm-calls` and `--max-jev-calls`.
- `--cloud` refuses `--headed`, `--profile`, `--cdp-url`, `--cdp-port`, `--extension`, `--extension-browser`,
  `--attach`, `--target-match` and `--open-chrome`.
- `--no-proxy` cannot be combined with `--proxy-country`.

The CLI refuses `--headed`, `--profile`, `--cdp-url` and `--cdp-port`. A profile of its own, a headless Chrome or a
DevTools endpoint is the Python, Node and Go SDKs' job: see [A profile of its own](#a-profile-of-its-own) and
[Open windows and Electron apps](#open-windows-and-electron-apps).

### Traces

A trace is a JSON-lines record of a run for debugging. `--trace FILE` (or `FASTBROWSE_TRACE=FILE`) writes it to a
file you choose, and `-` writes it to stderr. The requests in it carry page text, so treat a trace as you would the
pages. Without either, a run that ends short of `complete` keeps its trace anyway (see [Results](#results)).

Trace events also record code state: `authorization_gate` records the authorization flag, thresholds and branch
outcome; `run_finished` records the final status after spend and screenshot checks. These events describe internal
state, not which facts a model saw; use the recorded model request for that. They add no page text, URLs or secret
values.

## Signed-in sites

### Your own Chrome

A browser task runs in the Chrome you already use, where you are already signed in, so it can read pages that need
your account. `--extension` is the default and `--local` is an alias for it. Pass `--cloud` for a Browser Use Cloud
browser, or `--fetch` to read over HTTP. You start tasks from your terminal; the extension connects fastbrowse to
Chrome and shows the runs you can stop.

You need Chrome, [uv](https://docs.astral.sh/uv/) and an [OpenRouter](https://openrouter.ai/) API key.
Model calls are billed by your provider. You do not need a Browser Use Cloud key for this mode.

Extension versions:

- **0.1.2 or later** has the full command set.
- **0.1.1** can still run tasks, and releases request interception when the run closes.
- A run that finds an extension missing a required command stops before it spends anything and names the version to
  install.

If the Store does not list the version you need yet, run `fastbrowse extension path`, open `chrome://extensions`,
enable **Developer mode**, choose **Load unpacked** and select the printed folder.

#### Set up

1. Install fastbrowse and configure your model key:

   ```sh
   uv tool install fastbrowse
   export OPENROUTER_API_KEY=...  # replace with your key
   ```

2. Run `fastbrowse extension install`. It registers the installed program with the Chromium browsers it finds
   for your user. Chrome, Chromium, Edge and Brave are supported on Linux, macOS and Windows.

   Every fastbrowse that runs `install`, such as an app's bundled copy and your own, stays registered. The extension
   starts the newest one still present, judged by the version each reports now, and `fastbrowse extension status`
   lists them in that order. `fastbrowse extension status --json` prints the same installs (or `registrationError` when the registry cannot be read, which does not stop the connection scan) with the browsers whose
   extension is connected (by the label `--extension-browser` takes) and the hosts it could not reach; the
   TypeScript SDK's `extensionStatus()` returns that without starting a run.
3. [Add fastbrowse to Chrome](https://chromewebstore.google.com/detail/fastbrowse/ghodfgfhbfaghhfdabopagbfopdjgpop).
   Open it from Chrome's Extensions menu to see runs and their **Stop** buttons.
4. Run a task that reads a public page:

   ```sh
   fastbrowse "What is the title of the top story?" --start https://news.ycombinator.com/ --extension --browser
   ```

A run that reaches the page confirms the connection. If it ends `error` with no browser connected,
restart Chrome or turn the extension off and on, then
[check the connection](troubleshooting.md#the-extension-is-not-connected). The terminal prints the answer and status.
Only `complete` means the whole task was verified.

#### Read a signed-in site

Use the site's address and describe what you need:

```sh
fastbrowse "Find my last order's delivery date. Do not change anything." \
  --start https://www.amazon.com/ --extension
```

`--attach` drives the window you have open instead of a tab of its own, and `--target-match TEXT` picks the window
whose title or URL contains `TEXT`. If the extension cannot attach, the error identifies the selected tab
by ID (such as `fbx-tab-7`) and includes the browser's reason. Open the page in a fresh tab and narrow
the match so only the new tab matches.

#### Watching and stopping a run

Each run works in a tab group of its own, named after the task, and closes its tabs when it ends. A run that stops at
`needs_input` or `needs_login` leaves the tab it stopped in open, out of the group, so you can
finish the step in the page it filled.

While a run is attached, Chrome shows a bar saying an extension started debugging the browser. Each run has three
ways to stop it, and each ends the run `cancelled` with an error that says which one stopped it:

- **Stop** in the extension's popup.
- **Cancel** on that bar, which stops every run in that browser.
- Closing all of the run's tabs.

#### What the extension can reach

The extension relays page-level commands, including reading page content and carrying out clicks and typing. It
cannot read cookies, saved passwords or other sites' storage through browser APIs, and fastbrowse accepts
connections only from the extension's own ID, over a socket only your user can open.

The extension sends page content to the local fastbrowse program, which can send it to the model providers you
configure. The run's [authorization](#safety-and-sign-in) rules still apply: actions classified as irreversible wait
for `--authorize`. Classification can miss a change, so state read-only constraints in your task and check important
actions yourself.

A run with `--file` needs an extension that can intercept the browser's file chooser. If the run reports that
interception failed, update the extension. For an unpacked extension, run `fastbrowse extension path` with the
current CLI and click **Reload** on the extension's card in `chrome://extensions`.

#### Choosing and managing the browser

- With no browser connected, the run ends `error` before it spends anything; it never falls back to another
  browser.
- `--open-chrome` starts Chrome first on a desktop and waits for its extension to connect.
- A run also ends `error` when the extension is older than fastbrowse and cannot relay a command fastbrowse
  sends. The error names the commands: update the extension from the Chrome Web Store.
- With the extension in more than one browser, label each one in its popup and pick one with
  `--extension-browser LABEL`.
- `fastbrowse extension install --policy` (Linux) prints a Chrome policy for you to write as root. It installs the
  extension for every profile with no debugging bar and marks Chrome as managed by your organization.
- `fastbrowse extension uninstall` unregisters the fastbrowse it runs from, and removes what `install` wrote once no
  other fastbrowse is registered. Remove the extension separately in Chrome.

For extension development, `fastbrowse extension path` writes an unpacked copy. Open `chrome://extensions`,
turn on Developer mode, choose **Load unpacked** and select that folder. Use the store version for ordinary runs.

#### Known interactions with Chrome and other extensions

**A tab the page opens can take keyboard focus.** A run works behind the window's current tab, and opens a link's
new tab there too, behind your tab. Chrome raises and activates its window for any other tab a page opens:

- one a script opens with `window.open`;
- one from a `javascript:` link, or a link whose own click handler opens it or stops the click there;
- one a form submits into.

`--foreground` and `--cursor` bring the window forward on purpose. A desktop that hands keyboard focus to a window
that asks to be activated then moves your typing into Chrome. On Hyprland that is `misc:focus_on_activate = true`;
turn it off and Hyprland marks the window urgent instead:

```ini
misc {
    focus_on_activate = false
}
```

With a Lua config, set `misc = { focus_on_activate = false }`. Other window managers have a similar setting, often
called focus stealing prevention.

**Other extensions can take the run's tab away.** Chrome lets no extension debug a tab while the page holds a frame
from another extension, and some extensions add one to every page: screen recorders, password managers and writing
assistants are common ones. When that happens the run ends `error` and names the address of the frame, which is the
extension's id unless that extension loads its frames from a per-session address. Open
`chrome://extensions`, choose **Details** on that extension, and set **Site access** to **On click**: it then adds
its frame only where you click it, and runs work again. See
[Another extension's frame takes the tab away](troubleshooting.md#another-extensions-frame-takes-the-tab-away).

**Other extensions also see the run's pages.** A run's tabs are ordinary tabs, so every extension with site access
reads and can change them as it does any other tab, signed-in pages included: a coupon finder is sent the address,
an ad blocker or a translation overlay changes what the run reads. For sensitive work, or runs you want to
reproduce, use a separate Chrome profile with only fastbrowse installed.

### A profile of its own

The extension uses the profile of the Chrome it is installed in, so sign in there. The CLI refuses `--profile` and
`--headed`. For a Chrome apart from your everyday one, such as a disposable browser for an app served on
`localhost`, use the Python SDK. This script reads a page from `http://localhost:3000` in headless Chrome, which
needs no display and no extension:

```python
import asyncio

from fastbrowse import run_task
from fastbrowse.models import Limits, LocalChrome


async def main() -> None:
    result = await run_task(
        "Read the page title",
        start="http://localhost:3000",
        chrome=LocalChrome(),  # headless, with a fresh profile deleted after the run
        browser=True,  # start Chrome at once rather than reading the page over HTTP first
        limits=Limits(max_dollars=0.10),
    )
    print(result.status, result.answer)


asyncio.run(main())
```

Save it as `read_title.py`, set the CLI's model keys in the environment or `.env`, and run it with Chrome installed:

```sh
uv run --no-project --python 3.13 --with fastbrowse python read_title.py
```

To keep a sign-in between runs, pass `LocalChrome(profile=Path("chrome-profile"))` (`from pathlib import Path`).

On a cloud browser, `--cloud --cloud-profile prof_1234` runs as a [Browser Use Cloud](https://cloud.browser-use.com)
profile someone signed in once. The run inherits its cookies and no model sees a credential.

`--bitwarden ITEM` types a Bitwarden vault login. The item's saved URIs must match `--start`. Models see only
`username`, `password` and, when the item holds an authenticator key, `one_time_code`, computed as it is typed.
With [rbw](https://github.com/doy/rbw) installed, fastbrowse reads the item through it, and a locked vault asks
for your password through rbw's pinentry. rbw reads its local copy of the vault, so run `rbw sync` after adding
an item, and pass the item's id when its name matches more than one entry:

```sh
fastbrowse "Add a UGREEN USB-A to USB-C cable, 2m, to my cart." \
  --start https://www.amazon.com/ --bitwarden Amazon
```

Without rbw, fastbrowse reads the item through the [Bitwarden CLI](https://bitwarden.com/help/cli/), unlocked
first:

```sh
export BW_SESSION="$(bw unlock --raw)"
fastbrowse "Add a UGREEN USB-A to USB-C cable, 2m, to my cart." \
  --start https://www.amazon.com/ --bitwarden Amazon
```

To change a password, add the replacement as an origin-scoped secret named `new_password`, refer to it in the
task, and pass `--authorize`. fastbrowse never generates a password or reuses the old one. A single field marked
`autocomplete=new-password` can also appear on a sign-in page. The driver types a secret only by the name it gives,
so the task decides which secret goes in which field; when it does not say, the driver ends the run `needs_input`.

## Open windows and Electron apps

The CLI drives a window you have open through the extension: `--attach` takes over the first window and
`--target-match TEXT` picks one by title or URL, and neither opens a DevTools port. Without `--start` the run begins
on whatever the window shows, and the window stays open afterwards. Popups the window opens join the run.

An Electron app, or a browser you start with `--remote-debugging-port`, has no extension, so drive it from an SDK
with `cdp_url=` or `cdp_port=`, `attach=True` and `target_match=` (see [Embed it](../README.md#embed-it)). The CLI
refuses `--cdp-url` and `--cdp-port`. A DevTools port gives any program on the machine full control of the app and
its sessions: close the app, or restart it without the flag, when you are done.

## Models

A run uses two models, and you pick each one. The LLM drives every turn of the run, opens a page with `goto` when no
start page is given, and writes an answer that must be composed from more than one fact. The decision model judges
what code gates on, such as whether an action is irreversible; it is Jev unless you pick another. The LLM defaults to `openai/gpt-6-luna` at low
reasoning.

| Setting | Effect |
|:--|:--|
| `FASTBROWSE_LLM_MODEL` | the model for every purpose |
| `FASTBROWSE_LLM_REASONING` | `none`, `low`, `medium` or `high`; `none` turns reasoning off for a model such as DeepSeek V4.1 Flash that otherwise reasons at every effort |
| `FASTBROWSE_LLM_PROVIDER` | `openrouter`, `gateway`, `openai`, `anthropic`, `gemini`, `groq`, `together`, `mistral`, `deepseek`, `xai`, `fireworks`, `azure`, `ollama`, `lmstudio`, `vllm` or `custom`; each reads its own key, such as `OPENAI_API_KEY`, and sends it to that provider alone (`openrouter` with a proxy address reads `FASTBROWSE_LLM_API_KEY` instead) |
| `FASTBROWSE_LLM_BASE_URL`, `FASTBROWSE_LLM_API_KEY` | any OpenAI-compatible endpoint, such as a local vLLM at `http://127.0.0.1:8000/v1`; it needs `FASTBROWSE_LLM_MODEL` unless the provider is `openrouter`, and never receives the OpenRouter or gateway key. With `FASTBROWSE_LLM_PROVIDER=openrouter`, the address is a proxy in front of OpenRouter and gets OpenRouter's requests |
| `FASTBROWSE_LLM_STRICT=0`, `FASTBROWSE_LLM_EXTRA_BODY` | for that endpoint: send schemas in non-strict form, and add a JSON object to every request |

[LLM providers](llm-providers.md) lists what each preset sends and its default models. The decision model is
configured separately below: hosted routes need a key, while local `ollama` and `custom` routes do not. An endpoint
that reports no price leaves those calls' cost unknown, so `--max-dollars` stops the run after the first one.

The decision model has settings of its own:

| Setting | Effect |
|:--|:--|
| `FASTBROWSE_DECISION_SOURCE` | `typesafe`, `openrouter` or `gateway` picks Jev's first provider; `telnyx`, `openai`, `perplexity`, `aimlapi`, `ollama` or `custom` picks another decision model; `llm` asks the run's own LLM every question instead (one model, no Jev key; see [Jev](jev.md#the-runs-own-llm)) |
| `FASTBROWSE_DECISION_BASE_URL` | retargets the selected source, and turns off automatic failover |
| `FASTBROWSE_DECISION_MODEL` | pins the decision model, and turns off automatic failover |
| `FASTBROWSE_DECISION_API_KEY` | the key for a decision host that takes one |

[Jev routing](jev.md#provider-failover) gives the provider order and failover, and
[other decision hosts](jev.md#other-decision-hosts) lists each host with its key and models.

### Local and self-hosted models

fastbrowse always uses two models: an **LLM driver** for planning and answers, and a **decision model** (Jev, another
decision model, or the driver LLM itself) for safety gates and tallies. You can run both locally or on your internal network
with no cloud API keys.

1. **Point the LLM driver at a local OpenAI-compatible server:** Set `FASTBROWSE_LLM_PROVIDER` to `ollama`
   (`http://localhost:11434/v1`), `lmstudio` (`http://localhost:1234/v1`), `vllm` (`http://localhost:8000/v1`) or
   `custom` (requires `FASTBROWSE_LLM_BASE_URL`), and name the served model in `FASTBROWSE_LLM_MODEL`.
   `FASTBROWSE_LLM_BASE_URL` also overrides the default localhost address for `ollama`, `lmstudio` and `vllm`.
2. **Point the decision model at a local System One host (`POST /v1/systemone`):**
   - **Self-hosted Jev or another custom System One server:** Set `FASTBROWSE_DECISION_SOURCE=custom`,
     `FASTBROWSE_DECISION_BASE_URL` and `FASTBROWSE_DECISION_MODEL` (for example `jev-1.16`).
   - **Ollama decision model:** Set `FASTBROWSE_DECISION_SOURCE=ollama` (defaults to `http://localhost:11434`;
     override with `FASTBROWSE_DECISION_BASE_URL`) and `FASTBROWSE_DECISION_MODEL`.
   - **The driver LLM:** Set `FASTBROWSE_DECISION_SOURCE=llm`, and the local LLM answers the gates' questions too.

```sh
# Example: local vLLM for the driver + self-hosted Jev on your network
export FASTBROWSE_LLM_PROVIDER=vllm
export FASTBROWSE_LLM_BASE_URL=http://127.0.0.1:8000/v1
export FASTBROWSE_LLM_MODEL=Qwen/Qwen3-32B

export FASTBROWSE_DECISION_SOURCE=custom
export FASTBROWSE_DECISION_BASE_URL=http://127.0.0.1:8080
export FASTBROWSE_DECISION_MODEL=jev-1.16
```

Key details for local and private-network runs:

- **No API keys required:** `FASTBROWSE_LLM_API_KEY` and `FASTBROWSE_DECISION_API_KEY` are optional. Leave them unset
  or empty when your servers take no bearer token; fastbrowse sends no `Authorization` header and never forwards
  `OPENROUTER_API_KEY`, `TYPESAFE_API_KEY` or `AI_GATEWAY_API_KEY` to local or custom hosts.
- **All page data stays on-network:** Pair local models with your local Chrome (`--extension` on the CLI, or
  `LocalChrome` in the SDKs) and omit `--cloud`. Run `fastbrowse doctor` to verify settings without
  making network calls.
- **Bound runs with steps or time, not dollars:** Local endpoints report tokens rather than dollars, so calls have
  unknown cost and `--max-dollars` ends the run with `budget_exceeded` after the first unpriced call. Use
  `--max-steps` or `--max-seconds` on the CLI (or `Limits(max_steps=..., max_seconds=...)` in the SDKs).
- **Schema and reasoning tweaks:** Set `FASTBROWSE_LLM_STRICT=0` if a local vLLM build mangles strict structured
  output, and use `FASTBROWSE_LLM_EXTRA_BODY` to pass endpoint-specific JSON options (for example disabling thinking
  tokens when they break JSON replies).

## Results

Every run ends with one status, and the exit code is that status. Only `complete` exits 0; configuration refusals
exit 1 and bad syntax exits 2. [Troubleshooting](troubleshooting.md) takes each status from cause to next step.

| Status | Exit | Meaning |
|:--|--:|:--|
| `complete` | 0 | the driver ended the run with an answer that the pages it read back |
| `needs_login` | 4 | a sign-in wall that no `--secret` covers |
| `blocked` | 6 | a bot check (a CAPTCHA) that did not clear, or the site refused what the task asks; not a sign-in, so no secret passes it |
| `needs_input` | 5 | a required value or file is missing, an upload exceeds the configured size limit, or the run stopped before an irreversible action (`failure_kind` `Confirm/irreversible` or `Confirm/unsent-form`); re-run with `--authorize` for the last |
| `budget_exceeded` | 7 | a resource limit was reached (`steps`, `seconds`, `dollars`, model calls, or a page longer than the driver model's context), or a missing cost prevents enforcing the dollar cap |
| `cancelled` | 12 | you stopped an `--extension` run in your browser: from its popup, the debugging bar or by closing its tabs |
| `error` | 1 | a model, browser or site failure; with `retryable` true, an outage the run did not cause, so the same run later may pass |

With `--json`, the result says why a run stopped in fields a caller can act on:

- `budget` names the limit a `budget_exceeded` run hit (`steps`, `seconds`, `dollars`, `jev_calls`, `llm_calls`
  or `context`) and its value. `steps` counts every action, a read or a refused done included, and defaults to 100.
- `retryable` is true on an `error` that is an outage the run did not cause: a provider that stayed down through
  every retry, a browser that could not be started, or a site answering 408, 419, 429 or 5xx. The same run later may pass.
- `failure_kind` names why a run ended short of `complete`, in parts joined by `/`. It holds no page text, address,
  prompt or secret, so it can be logged where `error` cannot. A `complete` run has none. What each kind names:
  - A model failure: the error, provider, purpose and HTTP status or error class
    (`Llm.Rejected/openrouter/action/http-401`, `Jev.RetriesExhausted/openrouter/read/http-503`). Any other 4xx
    is `Llm.Refused`, such as a moderation flag (`Llm.Refused/openrouter/action/http-400`); a run that composes its
    answer then writes a cited partial answer from its notes and ends `error`. `host` is the provider of a client the
    embedder passed in.
  - A browser failure: the command and its reason (`Failed/Page.navigate/net::ERR_ABORTED`).
  - A limit: its resource (`Budget/seconds`).
  - A callback that threw: its method and the internal error code (`Callback/run/event/error/-32603`, the same from
    every SDK and transport).
  - A stop: the rule that made it (`SiteFailure/http-503`, `Chat/give-up`, `Confirm/irreversible`, or
    `Chat/repeated-done` for a done sent again unchanged on an unchanged page and refused for the same reason).
- `trace` is the file holding the run's trace, when it ended short of `complete` and neither `--trace` nor
  `FASTBROWSE_TRACE` chose where traces go. The plain output names it on stderr as `trace:`.
  - Every CLI and MCP run writes its trace to a file of its own under `$XDG_STATE_HOME/fastbrowse/traces`
    (`~/.local/state` without it; `~/Library/Application Support` on macOS, `%LOCALAPPDATA%` on Windows) as it goes,
    readable only by you, and deletes it when the run completes. A failure can then be read afterwards without
    having run it traced.
  - A kept trace holds the pages the run read, like any trace, and is removed by the first CLI or MCP run started 14
    days after it. `FASTBROWSE_TRACE=0` keeps none.
  - `serve`, the SDKs and the Python package keep no trace unless asked.
- `browser` says which browser the run drove: `via` is `cloud`, `launched`, `attached` or `extension`, with the
  `profile` and the `browser` product and version where known. A run that read every page over HTTP has none.
- `wall` describes a `needs_login` or `blocked` page: its `kind` (`password`, `one_time_code`, `sign_in` or
  `bot_check`), `origin`, the `fields` it asked for and `seen_at_ms`. A caller that can read the user's email or
  texts can answer a `one_time_code` wall with a secret scoped to that origin and run again.
- A run that stops before completion can retain a cited partial answer from checked claims while their
  source evidence remains unchanged. Partial answers may start with `Partial evidence only.`; the status
  determines whether the task completed.

### Cost and timing

- A cost a provider omits is looked up from its receipt, or bounded from OpenRouter's listed prices. A cost that
  cannot be bounded is unknown, and a run with a dollar cap then stops with `budget_exceeded`.
- A page that stops answering (15 seconds for an input event, 120 for any other command) is reopened once during an
  action; a second hang ends the run `error` with `retryable` true.
- Step and dollar limits do not bound elapsed time: `--max-seconds` does.

A run's `proxy` cost line on a Browser Use Cloud browser has the basis `unsettled`: the service meters proxy data
about 30 seconds after a browser stops, and a run returns without waiting, so the figure can read low. An unsettled
line makes the total incomplete, even when it carries a provisional dollar figure. The `browser_id` in the run's
browser event reads the settled figure from `GET /browsers/{id}` once that time has passed.

With `--max-dollars`, a run on a cloud browser it starts reads the browser's cost so far from the service every five
seconds while it runs and holds it, with the model calls, against the limit, so a page that keeps loading video or
animated images ends the run `budget_exceeded` with what it found. The reading is the service's own figure, not a count
of ours, and the reading that reaches the limit ends the run at once, even during a long step. It trails the traffic:
the service meters proxy data some seconds after it flows, in steps of about 10 MB on the media-heavy pages measured
(about $0.05 at $5/GB), so a run can pass the limit by one such step plus what was still unmetered when it stopped. A
reading that fails keeps the last one, logs a warning and is tried again, after the delay a throttled reply asks for
but never past the run's `--max-seconds`. A browser handed to the run (`--cdp-url`, `--cdp-port`) is billed outside it and not read. Loading is not
changed: a cloud run fetches every image and video a page asks for, as a person's browser would, so screenshots, the
live view and recordings show the page as it is.

## Updating

`fastbrowse self-update` prints how this copy was installed and the command or link that upgrades it, then exits 0.
It reads what the installer recorded and makes no network call, and it never replaces the running binary.

| Installed with | It prints |
| --- | --- |
| `uv tool install fastbrowse` | `uv tool upgrade fastbrowse` |
| `uvx fastbrowse` | `uvx fastbrowse@latest` |
| `uv add` or `uv pip install` | `uv lock --upgrade-package fastbrowse && uv sync`, or `uv pip install --upgrade fastbrowse` |
| `pip install fastbrowse` | `python -m pip install --upgrade fastbrowse` |
| `npm install fastbrowse` | `npm install fastbrowse@latest` |
| A release binary | the latest release link and this platform's `fastbrowse-rust-<target>.tar.gz` |
| A checkout | `git pull && uv sync --all-extras` |

Another installer, or one that left no record, gets the [PyPI page](https://pypi.org/project/fastbrowse/).

## Diagnostics

`fastbrowse doctor` checks what a run needs and prints one line per check, each prefixed `ok`, `FAIL` or `skip`, then
exits 1 when any check failed: the model keys (named by variable, never by value), the Chrome binary and its version,
the extension host (a browser connected to it, which a run needs, and separately whether `fastbrowse extension install` left a registration, which fails only when nothing is connected; a host this process cannot reach is reported with the reason instead), and whether the temporary directory is writable. Memory is reported where the kernel
offers it. It is the first thing to run when a setup problem surfaces as a bare CDP error.

`fastbrowse stats` summarises an opt-in local run log. Set `FASTBROWSE_STATS` to a JSON Lines file, in the environment
or in `.env` in the working directory, and each run appends one object to it: a status, a step count, a duration, a cost
and when it started, and nothing about the task, the page or a secret. A run you stop with Ctrl-C is logged as
`cancelled` with its cost unknown. `fastbrowse stats` then reports how many runs there are, the p50 and p95 duration,
the error rate and the mean priced cost; `--file PATH` reads a log other than the one the variable names, and `--json`
prints the summary as JSON.

## Turn-by-turn sessions

`fastbrowse serve --stdio` also supports externally driven turn-by-turn sessions (`session/open`, `session/act`,
`session/done`, `session/give_up`, and `session/close`) so another caller or model can pick each browser step while
fastbrowse enforces observation, control numbering, Jev authorization gates, secret resolution and redaction, frame
holds, quote-checked completion, and budget limits.

- **Lifecycle:** `session/open` starts a browser (unless `fetch` is true) and returns the initial masked page.
  `session/act` runs one or more actions in order, stopping early on page change, refusal, screenshot, or a terminal
  outcome. `session/done` verifies cited claims and structured data against shown pages (a refusal keeps the session
  open and returns notices on `page`). `session/give_up` ends the session with a non-complete status, and
  `session/close` releases browser and recording resources idempotently. `run/cancel` and client EOF also tear down an
  active session, and `max_seconds` / `max_dollars` limits stop the browser even while waiting between turns.
- **Decision-only setup:** because the caller supplies its own driver LLM, `session/*` requires only a decision model
  key (such as `TYPESAFE_API_KEY`, or another `FASTBROWSE_DECISION_SOURCE` in [docs/jev.md](jev.md)) and needs no
  action LLM key. If an action LLM is configured, it stays available for fallback operations; malformed explicit LLM
  settings are still refused.
- **SDK:** in Node and TypeScript, call `Fastbrowse.openSession(task, options)` on a subprocess `Fastbrowse` client
  (`packages/sdk/README.md`).

## Troubleshooting

[Troubleshooting](troubleshooting.md) covers each status: what it means, common causes and the next step.
