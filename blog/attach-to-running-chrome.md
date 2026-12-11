---
title: Connect an agent to a running Chrome over CDP
description: "Drive signed-in Chrome through the fastbrowse extension, or connect an SDK to an Electron app over its DevTools port."
topic: Browsers and logins
published: 2026-11-01
updated: 2026-12-11
verifiedAgainst: v0.12.2
verifiedOn: 2026-12-11
---

fastbrowse can drive a browser you already have open, signed in with your profile. From the command line that is your own Chrome, through the extension. Any other Chromium app, including an Electron app, needs its DevTools port and an SDK.

## Drive a window in your own Chrome

The command line runs in your own Chrome through the [fastbrowse extension](https://chromewebstore.google.com/detail/fastbrowse/ghodfgfhbfaghhfdabopagbfopdjgpop). Run `fastbrowse extension install` once and add the extension from the Chrome Web Store. Then name the window the run should use:

```sh
fastbrowse "Report my open orders." --start https://www.amazon.com/ --target-match amazon
```

- `--target-match` picks a window by title or URL, and implies `--attach`.
- `--attach` drives the window you have open instead of a tab of its own.
- Without `--start`, the run begins on whatever the window shows, and the window stays open afterwards.
- Popups the window opens join the run.

Without `--attach`, each run works in a tab group of its own and closes its tabs afterwards. A run that stops for you to confirm a step, fill in a value or sign in leaves that tab open, so you can finish in the page it filled. The agent never holds the password, because the session is already in your Chrome. For runs that need credentials handed over, see [browser agent logins without sharing passwords](/blog/agent-credentials-scoped/).

## Connect an Electron app, debugging port or hosted Chrome from an SDK

The command line refuses `--cdp-url` and `--cdp-port`. An Electron app, or a Chrome you start with a debugging port, has no extension, so connect from the Python, Node or Go SDK with `cdp_port=` or `cdp_url=`.

`--remote-debugging-port` is read at launch. A running app ignores it, so quit the app and start it again with the flag.

```sh
open -a "Visual Studio Code" --args --remote-debugging-port=9222 ~/code/my-project
```

On Linux and Windows, pass the same flag to the binary. Then point a run at that port:

```python
from fastbrowse import run_task

await run_task(
    "Open the Extensions view and report how many extensions are installed.",
    cdp_port=9222,
    attach=True,
    target_match="my-project",
)
```

Chrome can still ask you to allow remote debugging on each connection, and the run waits for that approval. Chrome ignores the debugging port on its default profile, so for a signed-in browser that stays open, give it a data directory of its own, sign in once by hand and leave it running:

```sh
google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.fastbrowse/chrome"
```

Without `attach=True`, each run opens a background tab in that browser and closes it afterwards.

If the browser is hosted elsewhere, pass its complete browser-level WebSocket URL as `cdp_url`. Keep the URL and any access token in the environment:

```python
import asyncio
import os

from fastbrowse import connect_cdp


async def main() -> None:
    async with connect_cdp(
        cdp_url=os.environ["BROWSER_CDP_URL"],
        target_match="Reports",
    ) as page:
        print(await page.observe())


asyncio.run(main())
```

Replace `Reports` with text from the prepared tab's title or URL. The target-match check prevents attached, model-backed work from starting against the wrong tab. For a hosted example, the [Cloudbrowser virtual browser guide](https://cloudbrowser.tv/virtual-browser) shows how to prepare a profile and issue a CDP URL.

## Focus while a run works

A run in a visible window works in a tab behind the current one and does not raise the window. A link the run follows to a new tab opens behind the current one too. Four things still bring it forward:

- Chrome raises its window when it starts headed.
- A popup opens a new window at the front.
- Chrome activates its window for a tab the page opens itself: by script, from a `javascript:` link or a link whose own handler opens it, or by submitting a form into a new tab. On Hyprland with `misc:focus_on_activate = true`, that also takes your keyboard focus; set it to `false` and Hyprland marks the window urgent instead.
- With `--attach` or `attach=True`, clicking a tab in that window makes the run follow your click.

To keep a run out of sight, run it headed in a separate session.

## Close the port when you are done

A DevTools port is for SDK runs. Anything on the machine that can reach one can read every page, cookie and signed-in session in that browser. Bind the port to loopback only, and close the app or restart it without the flag when you finish.

[The attach guide](/docs/attach/) is the reference for the flags, and [run statuses and exit codes](/docs/results/) lists how a run ends.

Next: [your first run](/docs/getting-started/).
