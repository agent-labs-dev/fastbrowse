---
title: Why an AI agent clicks the wrong button
description: An agent that clicks screen coordinates can hit a control that is not there. How an indexed control set bounds what fastbrowse can click.
topic: How the agent acts
published: 2026-10-31
updated: 2026-12-11
verifiedAgainst: v0.12.1
verifiedOn: 2026-12-11
---

An agent that clicks screen coordinates can hit a control that is not there. The click lands on something real, just not the button the task meant, and the run reports a wrong answer.

fastbrowse takes the coordinate out of the loop. The agent can only name a control the page offered it.

## What the agent chooses from

One model conversation drives the run. Each turn it is shown the page's indexed buttons, links and fields by number, with the ones new since its last look marked, and it acts by naming a number. A number the page did not show is told back to it and nothing is clicked.

The driver can plan more than one action in a turn, such as filling each field of a form. They run in order and stop at the first one that changes the page, so the next turn sees the new controls before anything else is clicked.

- Hit-testing runs before every input. A control that moved or was covered between the read and the click is caught at the click.

## The authorization gate

Jev judges model-selected clicks, drags and key chords, navigation to a supplied address, and acceptance of confirm, prompt and before-unload dialogs. Code-selected pagination is exempt. A refusal is recorded as a `refused` step with a reason.

Code permits an action when Jev judges it not irreversible, or when the run is authorized and Jev judges the task asked for it. When confirmation is required, the run stops at `needs_input` with exit code 5 and `failure_kind` `Confirm/irreversible`. In a browser that stays open, such as a running Chrome reached over its DevTools port or through the extension, a run stopped there leaves its tab on the step it stopped at. The judge can be wrong, so read the step before you authorize it.

## See what the agent was offered

`Config(step_choices=True)` adds `StepResult.choices` to each step: the controls the driver was shown that turn, with the one it acted on marked.

For a run that clicked something unexpected, check whether the right control was in that list:

- It was offered but not picked: reword the task.
- It was never offered: inspect the capture to see whether the control was missing, hidden or left out of the index.

The control the agent clicked and the quote a result is checked against come from one reading of the page. [How it works](/docs/design/) covers the loop, [run statuses and exit codes](/docs/results/) lists each ending, and [the comparison page](/compare/) shows how other agents read a page.

```sh
uvx fastbrowse "cancel the subscription and confirm the page says cancelled" --start https://example.com/account
```

Next: [your first run](/docs/getting-started/).
