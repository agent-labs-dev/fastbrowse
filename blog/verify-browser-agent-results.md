---
title: How to verify browser agent results
description: What each fastbrowse run status and exit code means, how citations back an answer, and what to do when a run does not complete.
topic: Results and cost
published: 2026-10-31
updated: 2026-12-08
verifiedAgainst: v0.12.2
verifiedOn: 2026-12-08
---

fastbrowse ends a run `complete` only when the answer the driver gave is backed by quotes from the pages the run read. A `done` whose answer the pages do not back goes back to the driver with the reason, and the run goes on. A caller that checks the exit code never mistakes a guess for a result.

A fact the page states comes back with the quote it came from, as a numbered link and as an entry in `RunResult.citations`. A fact the page does not state, such as a count or a winner, is derived: it is backed by the records it draws on, and each of those is cited.

## The three endings to branch on

- `complete` (exit 0): the driver ended the run with an answer the pages it read back, and every action that changes the site is confirmed on the page.
- `budget_exceeded` (exit 7): a resource limit was reached, such as the step limit, which counts every refused `done`, or a missing cost prevented enforcing the dollar cap.
- `error` (exit 1): the run failed. When `retryable` is true, the site or the network failed the run before it changed anything, and the same call can be tried again.

Only `complete` exits 0, so a script can test for zero instead of parsing the status. The full table, including the statuses that stop before an irreversible action, is in [run statuses and exit codes](/docs/results/).

## How the agent picks a control

At each step the agent reads the page's buttons, links and fields and picks one of them. It never clicks a screen coordinate, so it cannot click something the page does not have. The quote an answer is checked against comes from the same reading of the page. [The design](/docs/design/) covers the loop.

When a site changes its layout, the run sees a different set of controls instead of clicking the wrong one.

`StepResult.failure` optionally identifies a browser action failure, such as a missing target or an interrupted dialog. The field may be absent in older results; `note` remains diagnostic text. It does not replace the run status.

## What to check in your own integration

1. Branch on the run status before reading the answer.
2. Keep the citations. They are the record of what the agent read and did.
3. Read the trace of a run that ran out of steps before retrying. Each refused `done` names the claim the pages did not back and the check it failed. Either the page did not hold the fact, which a different start page or a narrower task fixes, or the run could not find, read or check it, which is worth investigating first.

```sh
uvx fastbrowse "what is the current price of the pro plan" --start https://example.com/pricing
```

Next: [your first run](/docs/getting-started/).
