# How the benchmarks are measured

The [benchmark page](https://fastbrowse.ai/benchmarks) publishes the results, with the fastbrowse build, the other
agents' versions and models, the run date and the judge behind them. This file says what a campaign compares and how
it is counted. It quotes no result, so read every figure from the page.

## What is compared

| Publication group | Comparison | Arms |
|:--|:--|:--|
| `internal-fastbrowse` | fastbrowse on every live task | `fastbrowse` |
| `internal-hosted` | agent against agent on the live task suite | `fastbrowse`, `browser-use`, `browser-use-ultrafast`, `browser-use-oss`, `browser-use-1-luna`, `browser-harness` and `agent-browser` |
| `internal-backend` | browser against browser: the same fastbrowse build on its own pool and on a Browser Use Cloud browser | `fastbrowse-pool` and `fastbrowse` |
| `internal-ultrafast` | each product on its own backend | `fastbrowse-pool` and `browser-use-ultrafast` |
| `bu-bench` and `online-mind2web` | upstream suites, scored by their pinned judges | `fastbrowse` and, where publishable, `browser-use` |

A group appears on the page once a campaign that measured it is approved.
[Publish benchmark results](agents/publish-evals.md) maps each arm to the harness that runs it, and
[measuring fastbrowse](evals.md) covers the diagnostic suites.

`browser-use` is the hosted Browser Use agent on its API's default model, and `browser-use-ultrafast` is the same
hosted agent on `bu-ultrafast`. Some tasks need login credentials or a pause before an irreversible step, which some
agents' interfaces cannot provide. The catalog states why an arm skips a task, and the page reports success both over
all tasks and over the tasks every agent can attempt.

## How it is counted

- **Attempts passed** is the share of attempts the judge accepted. Each task runs three times in the live suite.
  A run that could not be judged because the harness failed is left out of the score.
- **Cost per run** is the mean over every run, failures included. It is metered provider spend, except where the page
  marks a figure as an estimate from list prices applied to token counts. The hosted fastbrowse product's customer
  price is separate.
- **Median time** is over the passing runs, from the browser session being ready to the final answer. Opening and
  closing the session are outside it. The page marks a time that covers a whole dispatch instead, session opening and
  teardown included, as when an attempt was interrupted and retried on a different clock.
- **Fastest on** counts the tasks where a system's median passing time was the lowest, out of the tasks at least two
  systems passed.

## Reading the figures

These are recorded comparisons, not a controlled experiment, so they do not establish cause. Arms run different
models. Tasks, judges and builds change between campaigns, so compare systems within one campaign and one benchmark.
A vendor's own published speed or cost figures are not measurements from this harness and are not comparable with it.
