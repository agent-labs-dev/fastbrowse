---
title: Add a browser skill to Claude Code and Codex
description: Install the fastbrowse skill so Claude Code or Codex can browse a site and come back with an answer, its quotes and a run status.
topic: Coding agents and MCP
published: 2026-11-01
updated: 2026-12-30
verifiedAgainst: v0.14.0
verifiedOn: 2026-12-30
---

The fastbrowse skill lets a coding agent hand a browser task to fastbrowse and get back an answer, the quotes behind it and a run status it can branch on.

The skill is a set of instructions. It tells the agent when to use fastbrowse, which command or tool to call, which browser to prefer, and how to read a result that is not `complete`. You still configure the model key and install the extension, plus a browser key if the agent may use a cloud browser.

## Install it

The Skills CLI installs it from GitHub:

```sh
npx skills add agent-labs-dev/fastbrowse --skill fastbrowse
```

- The installer asks which agent the skill is for, and installs for the current project by default.
- `--global` installs it for every project.
- `--agent codex claude-code` names the agents without the prompt.

Read the skill before you install it, since it decides when your agent acts on a website.

To install by hand, copy `skills/fastbrowse` to `.claude/skills/fastbrowse` for Claude Code or `.agents/skills/fastbrowse` for Codex, keeping its `references` directory beside `SKILL.md`. Start a new session afterwards, because skills load when a session starts.

## Use it

The agent picks fastbrowse up from the skill's description, or you name it. In Claude Code: `/fastbrowse Find the top story on Hacker News and return its title with a citation.`

The skill picks a browser in this order:

1. The browser you name, if you name one.
2. Otherwise your own Chrome through the [fastbrowse extension](https://chromewebstore.google.com/detail/fastbrowse/ghodfgfhbfaghhfdabopagbfopdjgpop), signed in as you are and able to reach your localhost.
3. A Browser Use Cloud browser (`--cloud`), which passes most bot checks and needs `BROWSER_USE_API_KEY`, when the task needs a clean browser or no extension is connected.
4. The hosted fastbrowse API (`--hosted`), which runs the whole task on the service and bills the account of `FASTBROWSE_API_KEY`, only when you ask for fastbrowse Cloud.

The command line refuses `--headed`, `--profile`, `--cdp-url` or `--cdp-port`, so a DevTools address, a kept profile or a headless Chrome goes through an SDK. Your own Chrome needs only the model key and the extension, and no browser credential.

For a list, say whether the task covers the shown records, every page or a numbered range. fastbrowse can follow observed next-page links while checking each page and keeping its citations.

For a widget, describe the operation you need, such as stepping a slider or moving through tabs. Name the chord when the site requires a specific keyboard shortcut.

Behind the skill, the agent calls the CLI or an MCP server. Either way the run reports a status. `complete` means the answer is backed by quotes from the pages the run read, and the other statuses say what was missing: an input or a confirmation, a sign-in, access to the page, or budget.

## Limits and writes

The skill does not authorize writes or actions that end a session. For a form, give the agent the URL and the values, and say whether to stop before submitting or to submit. Without that, an irreversible action stops at the confirmation step. To keep messages and notifications unread, say so in the task: a click that could mark an item as read can be refused. Check the run status before relying on the previews.

The skill sets no spending limits. Pass limits yourself, or put a budget in the task. A dollar cap includes the cloud browser charges the service has metered so far. Metering can lag, so the final charge can exceed the cap and settle after the run.

[Use fastbrowse with your agent](/docs/skill/) is the install reference. [MCP browser server with spending limits](/blog/mcp-browser-tool/) covers the same tool with its limits fixed on a server.

Next: [your first run](/docs/getting-started/).
