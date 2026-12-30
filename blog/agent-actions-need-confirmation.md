---
title: When a browser agent should stop, not act
description: fastbrowse stops before actions classified as irreversible, ending needs_input with exit 5. What that default protects, and when to use --authorize.
topic: How the agent acts
published: 2026-11-14
updated: 2026-12-30
verifiedAgainst: v0.14.1
verifiedOn: 2026-12-30
---

A browser agent needs to distinguish a price lookup from a purchase. fastbrowse stops before actions classified as irreversible, such as submitting an order, paying, deleting data, sending a message or signing out, unless the run is authorized. It can still fill fields and make reversible changes. Classification can miss a change, so state read-only constraints in your task and check important actions yourself.

## The default is to stop

When the next action is classified as irreversible, an unauthorized run ends with the status `needs_input` and exit 5 before dispatching that action, and its `failure_kind` is `Confirm/irreversible`, so a script can tell this stop from a missing value. A script that tests for a non-zero exit sees the stop without parsing the answer.

| Status | Exit | What it means |
|:--|--:|:--|
| `complete` | 0 | the driver ended the run with an answer that the pages it read back |
| `needs_login` | 4 | a sign-in wall that no `--secret` covers |
| `needs_input` | 5 | stopped before an irreversible action (`failure_kind` `Confirm/irreversible`), or a required value is missing; re-run with `--authorize` for the first |
| `blocked` | 6 | a bot check that did not clear |
| `budget_exceeded` | 7 | a resource limit was reached |

Only `complete` exits 0. The full table, including the statuses that stop before anything is typed, is in [run statuses and exit codes](/docs/results/).

## Opting in, one run at a time

`--authorize` lets a run submit, pay, delete, send or sign out when Jev judges that the task asks for the action. It does not override a task that says to change nothing, not to download, or not to take an action, such as "do not click Upload", so a task carrying its own constraint is still refused. A task that only calls itself read-only may still make a choice the page needs before it shows what was asked for, such as ticking a service to see its free times.

Read-only and "change nothing" both rule out uploads and actions Jev judges irreversible or stored by the site, such as saving a setting, holding a time or adding to a basket. This applies even with `--authorize`. In v0.14.1 these constraints also block entering a secret or a declared personal detail.

The development build makes one exception. When you explicitly ask to sign in with a saved login, fastbrowse can fill and submit an existing account's sign-in form. The page and the form destination must both match the saved login's origin. Jev checks what the form does. Once it submits, the ordinary read-only checks apply again.

That judgment can miss, so check important actions yourself, and say "change nothing" when no choice at all is wanted. A task that says not to mark anything as read also refuses a step that Jev judges would open a message or notification, by a click or by its address. When a commit depends on an earlier step, Jev checks the page and action outcomes to see whether that step happened and, when the task waits on the site's answer to it, whether the page shows that answer; the commit goes ahead only once both hold. The `requested` question receives the executed steps in order, so the task's word for a step reaches the button it names, and it counts a step that what the task asks cannot take effect without, such as the save button of a crop dialog that a requested upload opened. After a run makes a requested commit, it refuses an extra unrequested commit and tells the driver, which can choose another step or finish. A press that Chrome sent no click for, because the page replaced the button while it was held down, is not counted as a commit made: the run may press that control again, and the page check refuses the retry once the page shows it done. When the first press went ahead because a person approved it, the retry goes back to that person instead.

```sh
export SAUCE_PASSWORD=secret_sauce
fastbrowse "Log in as standard_user with the saved password and add the backpack to the cart." \
  --start https://www.saucedemo.com/ --secret password=SAUCE_PASSWORD --authorize
```

Without `--authorize`, the run stops if an action is classified as irreversible. The exact stopping point depends on that classification. Which flags the run accepts is in the [command-line reference](/docs/flags/).

## The same default behind an MCP server

`fastbrowse-mcp` is started without `--allow-authorize`, so every call that reaches an irreversible step stops at `needs_input` and the calling model cannot opt itself in. With the flag on, and `--max-steps`, `--max-dollars` and `--max-seconds` set, you know the most a call can do and the most it can cost before the first one runs. [Setting those limits server-side](/blog/mcp-browser-tool/) covers the flags.

## What to branch on in your own code

1. Stop the loop on exit 5 with `failure_kind` `Confirm/irreversible` rather than retrying it. A retry spends another run to arrive at the same refusal.
2. Inspect the stopped result and let a person complete the step, or re-run with `--authorize` once you have decided the task may complete on its own.
3. Keep `--json`. It carries the status, the step count, the cost and each quote behind the answer, which is what an audit of the run reads.

```sh
uvx fastbrowse "what is the current price of the pro plan" --start https://example.com/pricing
```

Next: [your first run](/docs/getting-started/).
