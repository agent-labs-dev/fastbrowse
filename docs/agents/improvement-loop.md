# The improvement loop

How an agent improves fastbrowse against the evals without a person choosing each change
([#1667](https://github.com/agent-labs-dev/fastbrowse/issues/1667)). Read [evals.md](evals.md) first: every rule
there holds inside the loop, and the standing rules in [AGENTS.md](../../AGENTS.md) (no eval tuning, no heuristics,
fix the producer) are what a reviewer holds a loop PR to.

## What it costs

The evals are cheap next to the agent doing the work. A run of the `internal-fastbrowse` group (59 tasks, three
repeats) spent about $1.50 in model calls on the published 0.12.0 campaign, and the fixture suite costs a few cents a
repeat. The agent that reads failures, writes a change and reviews it costs more than all of it, so the loop spends
eval dollars freely and agent time carefully: it measures before it edits, and stops at the first gate a candidate
fails.

## One iteration

One candidate change per iteration, in its own worktree cut from `origin/main`.

1. **Pick a target.** Read the last nightly `evals.yml` run, the last campaign's rows for the `fastbrowse` arm
   (failed, slowest and costliest tasks) and the open issues labelled `bug`. Rank by what a fix would move: a task
   that fails in every repeat before one that fails in one, and a limit two or more tasks share before a single task.
   Read [the scoreboard](#the-scoreboard) first and skip a target an earlier iteration already tried, unless the
   code it touched has changed since.
2. **Name the limit.** Read what the model was given in the failing run's trace and replay that request, as
   "Fix the producer" in AGENTS.md asks. The candidate removes a limit of the design. A candidate that only the
   failing task would notice is a case patch and stops here.
3. **Make the change**, with its tests, docs and changelog line as any PR has.
4. **Gate it, cheapest first, stopping at the first failure:**
   - `just gate-changed`, and `just rust` when a crate changed;
   - cassette replay (`just bench replay`, then `just bench compare` against a replay of `origin/main`): a task
     outside the target whose result changes is a regression, unless the change is why it misses the cassette
     (then `just bench fill --only <task>` and compare again);
   - the fixture suite (`python -m fastbrowse.evals.runner --repeat 3`): no task that passes on `origin/main` may
     fail.
5. **Measure it live.** Run the `dev` suite with the `fastbrowse` harness, three repeats, on the candidate and on
   `origin/main` in the same hour, and the `core` suite before and after, as evals.md asks of any agent change.
   Keep the candidate only when it passes more `dev` tasks or matches the pass rate at lower median seconds or
   dollars, without losing a `core` task. The `heldout` and `stretch-dev` suites are never run inside the loop: they
   are how the weekly campaign tells a general gain from one fitted to `dev`.
6. **Open the PR** with the before and after table from step 5, the limit from step 2, and the run directories it
   came from. A person merges it; the loop does not.
7. **Record the result** on the scoreboard, kept or not.

## The scoreboard

Every iteration ends with one comment on [#1667](https://github.com/agent-labs-dev/fastbrowse/issues/1667): the
target, the limit it named, the gate it stopped at or the live numbers, the PR if one was opened, and the commit it
was measured on. A comment rather than a file keeps the loop's history out of the code, and the next iteration reads
it in step 1 so the loop does not try a dead end twice.

## Limits

- One iteration at a time, and at most one open loop PR per area label, so reviews keep up with the loop.
- A dollar budget on every paid step: `--budget` on the fixture runner and `--budget` and `--reserve` on
  `parallax run`. An iteration that reaches its budget stops and records what it measured.
- Nothing that publishes: a campaign for the benchmark page, a release and `publish-evals.yml` stay with the
  maintainer.
- Three iterations in a row that keep nothing end the loop until a person reads the scoreboard: the targets or the
  gates need a look, not more attempts.
