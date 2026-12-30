"""Run the fixture eval suites with real Jev and LLM clients against sites served in a headless Chrome.

    uv run python -m fastbrowse.evals.runner [--suite SUITE ...] [--only TASK_ID ...] [--repeat N] [--out FILE]

Two suites run by default. `local` serves static pages and grades what the site recorded. `mock` serves a stateful site
with a sign-in, a session and a second step, and grades the site's own state: which account signed in, what was
posted, whether an order was placed or a password changed.

`mock-visual` runs only when named: its pages say what the task needs only in pixels (pictured products, icon
buttons, canvas maps and charts), work the agent cannot yet do, so it stays out of the default run and the nightly
gate.

Each mock task gets a site of its own, so one task's session, basket or order can never decide another's grade.

Needs OPENROUTER_API_KEY or AI_GATEWAY_API_KEY; the README's Models section describes provider routing. A task
with claims is graded by the harness's own Jev judge, on the same keys.
"""

import argparse
import asyncio
import json
import math
import os
import sys
import tempfile
import time
from pathlib import Path
from typing import cast

import httpx
from pydantic import Field

from fastbrowse import run_task as run_fastbrowse
from fastbrowse import traced
from fastbrowse.config import Config
from fastbrowse.evals.harness import TaskSecrets, chrome, providers, transient_seconds
from fastbrowse.evals.judge import ProviderError, jev_from_environment, judge
from fastbrowse.evals.local import Recorder, fixture_server
from fastbrowse.evals.mock import mock_site
from fastbrowse.evals.mock_tasks import TASKS as MOCK_TASKS
from fastbrowse.evals.mock_tasks import VISUAL_TASKS, MockTask, told
from fastbrowse.evals.status import TIMING_BASIS, Ending, normalize
from fastbrowse.evals.tasks import TASKS, LocalTask
from fastbrowse.evals.versions import load_lock, provenance, suite_version, task_version
from fastbrowse.models import (
    Attachment,
    CostBreakdown,
    CostComponent,
    Frozen,
    Limits,
    RunResult,
)

TASK_SECONDS = 900.0
"""How long a harness waits for one run's reply, the backstop for a product that ignores its own time limit."""

ENDING_FRAME_SECONDS = 6.0
"""What the agent keeps after a run's time limit: the ending frame is bounded by `ENDING_FRAME_SECONDS` in
crates/fastbrowse-agent/src/agent/mod.rs, which a test keeps equal to this."""

RUN_SECONDS = TASK_SECONDS - ENDING_FRAME_SECONDS
"""The run's own `max_seconds`, so the product stops itself at this limit as `budget_exceeded` with its evidence, and
its ending frame fits before `TASK_SECONDS`."""

MOCK_LIMITS = Limits(max_steps=40, max_seconds=RUN_SECONDS)
"""A mock task signs in, walks to a page and acts, which is more steps than the local suite's single form needs."""

LOCAL_LIMITS = Limits(max_steps=25, max_seconds=RUN_SECONDS)
"""A local fixture is one page and one form, so it needs far fewer steps than a mock task does."""

assert MOCK_LIMITS.max_steps is not None
assert LOCAL_LIMITS.max_steps is not None

HEADROOM = 0.6
"""The share of a step budget a task may use before the runner says so. A task at this share is one bad run from
its cap, and reaching the cap fails a run that was doing the right thing slowly."""

PROVIDER_EXIT = 2
"""The runner's exit when a provider refused it, apart from 1 for a task that failed, so the cause is not a task's."""


class _BudgetReceipt(Frozen):
    approved_usd: float = Field(gt=0, allow_inf_nan=False)
    known_usd: float = Field(default=0, ge=0, allow_inf_nan=False)
    unknown_reserved_usd: float = Field(default=0, ge=0, allow_inf_nan=False)
    reserved_usd: float = Field(default=0, ge=0, allow_inf_nan=False)
    unknown_cost: bool = False
    task: str | None = None
    repeat: int | None = None

    @property
    def remaining(self) -> float:
        return self.approved_usd - self.known_usd - self.unknown_reserved_usd - self.reserved_usd


class _FixtureBudget:
    def __init__(self, path: Path, approved_usd: float) -> None:
        self.path = path
        self.receipt = _BudgetReceipt(approved_usd=approved_usd)
        # A previous process can still own unpriced requests; restarting must not erase its reservation.
        with path.open("x", encoding="utf-8") as out:
            out.write(self.receipt.model_dump_json() + "\n")
        path.chmod(0o600)

    def _save(self) -> None:
        with tempfile.NamedTemporaryFile(mode="w", dir=self.path.parent, delete=False, encoding="utf-8") as out:
            out.write(self.receipt.model_dump_json() + "\n")
            temporary = Path(out.name)
        temporary.replace(self.path)

    def reserve(self, task: str, repeat: int) -> Limits:
        remaining = self.receipt.remaining
        if (
            remaining <= 0
            or self.receipt.reserved_usd
            or self.receipt.unknown_reserved_usd
            or self.receipt.unknown_cost
        ):
            raise ValueError("Fixture campaign has no unreserved budget")
        self.receipt = self.receipt.model_copy(update={"reserved_usd": remaining, "task": task, "repeat": repeat})
        self._save()
        # start-gate-v1 runs carry no step limit, so the default one a caller gets is cleared here.
        return Limits(max_steps=None, max_dollars=remaining, max_seconds=RUN_SECONDS)

    def settle(self, cost: CostBreakdown) -> None:
        reserved = self.receipt.reserved_usd
        if reserved <= 0:
            raise ValueError("Fixture run has no budget reservation")
        if any(line.dollars is not None and line.dollars < 0 for line in cost.lines):
            raise ValueError("Fixture cost is negative; its reservation remains held")
        known = cost.known_dollars
        if not math.isfinite(known) or any(
            line.dollars is not None and not math.isfinite(line.dollars) for line in cost.lines
        ):
            raise ValueError("Fixture cost is not finite; its reservation remains held")
        unknown_cost = any(line.dollars is None for line in cost.lines)
        unknown = max(0.0, reserved - known) if unknown_cost else 0.0
        self.receipt = _BudgetReceipt.model_validate(
            self.receipt.model_dump()
            | {
                "known_usd": self.receipt.known_usd + known,
                "unknown_reserved_usd": self.receipt.unknown_reserved_usd + unknown,
                "unknown_cost": self.receipt.unknown_cost or unknown_cost,
                "reserved_usd": 0.0,
            }
        )
        self._save()


def fixture_config() -> Config:
    """Fixtures own their scripted consent steps, so automatic refusal must not remove their controls."""
    return Config(refuse_cookie_banners=False)


def _efficiency(cost: CostBreakdown) -> dict[str, object]:
    """The stable efficiency measures a row is compared on: tokens, calls and model throughput.

    Wall time and cloud load move together, so they cannot compare two builds; the tokens a run sent and the calls
    it made are properties of the build. Tokens a second is model throughput over the LLM calls' own seconds, not
    the run's wall clock, so a slow page or a browser stall never enters it.
    """
    llm = [line for line in cost.lines if line.component is CostComponent.LLM]
    tokens_in = sum(line.input_tokens for line in llm)
    tokens_out = sum(line.output_tokens for line in llm)
    # A failed generation records its tokens with no seconds, so throughput is taken over the timed calls alone.
    timed = [(line.input_tokens + line.output_tokens, line.seconds) for line in llm if line.seconds is not None]
    timed_tokens = sum(tokens for tokens, _ in timed)
    timed_seconds = sum(seconds for _, seconds in timed)
    jev = cost.jev_calls_by_purpose()
    result = {
        "tokens_in": tokens_in,
        "tokens_out": tokens_out,
        "llm_calls_basis": "physical_requests",
        "jev_calls": sum(jev.values()),
        "jev_calls_by_purpose": jev,
        "tokens_per_second": round(timed_tokens / timed_seconds, 1) if timed_seconds > 0 else None,
    }
    if all(line.physical_requests is not None for line in llm):
        result["llm_calls"] = sum(line.physical_requests or 0 for line in llm)
    return result


def _row(
    result: RunResult, *, task_id: str, failure: str | None, seconds: float, lost: float, limit: int | None
) -> dict[str, object]:
    """The fields every suite's row carries, so one report can read both."""
    last = result.steps[-1] if result.steps else None
    return {
        "normalized_status": Ending.UNAVAILABLE if result.retryable else normalize(result.status),
        "task": task_id,
        "passed": failure is None,
        "failure": failure,
        "status": result.status.value,
        "seconds": round(seconds, 1),
        # The suite's Chrome starts once, before any task, so no task's seconds include opening or closing it.
        "timing_basis": TIMING_BASIS,
        "transient_seconds": round(lost, 2),
        "dollars": None if result.cost.has_unknown else round(result.cost.known_dollars, 5),
        "unknown_cost": result.cost.has_unknown,
        "cost": result.cost.model_dump(mode="json"),
        "seconds_by_call": result.cost.seconds_by_call(),
        "steps": len(result.steps),
        "step_limit": limit,
        "answer": result.answer,
        "data": result.data,
        "error": result.error,
        "failure_kind": result.failure_kind,
        "last_step": f"{last.operation.value} -> {last.outcome.value}" if last else None,
        "trace": [f"{s.operation.value} {s.target or ''} -> {s.outcome.value}" for s in result.steps],
    } | _efficiency(result.cost)


async def _judge_claims(
    task: LocalTask | MockTask, result: RunResult, submitted: dict[str, list[dict[str, str]]] | None
) -> str | None:
    """Why the run's output does not state every claim, or None when it states them all."""
    async with httpx.AsyncClient(timeout=60.0) as http:
        return await judge(
            jev_from_environment(http),
            task=task.task,
            answer=told(task, result) if isinstance(task, MockTask) else result.answer,
            data=result.data,
            submitted=submitted,
            claims=task.claims,
        )


async def _drive(
    task: LocalTask | MockTask,
    start: str,
    cdp_url: str,
    downloads: Path,
    secrets: TaskSecrets | None,
    limits: Limits,
    attachments: tuple[Attachment, ...] = (),
) -> tuple[RunResult, float, float, str | None, list[object]]:
    """One run of one task through `run_task`, on whichever core the package runs, returning its result, how long
    it took, wall and transient, the providers it called, and the run's trace."""
    started = time.monotonic()
    with traced() as events:
        result = await run_fastbrowse(
            task.task,
            start=start,
            cdp_url=cdp_url,
            config=fixture_config(),
            secrets=secrets,
            inputs=task.inputs,
            attachments=attachments,
            output_schema=task.output_schema,
            limits=limits,
            authorization=task.authorization,
            downloads=downloads,
        )
    ended = time.monotonic()
    return result, ended - started, transient_seconds(events, started, ended), providers(events), events


async def run_task(
    task: LocalTask,
    base_url: str,
    recorder: Recorder,
    cdp_url: str,
    downloads: Path,
    *,
    limits: Limits = LOCAL_LIMITS,
) -> dict[str, object]:
    recorder.clear()
    result, seconds, lost, route, events = await _drive(task, base_url + task.start, cdp_url, downloads, None, limits)
    submitted = recorder.snapshot()
    failure = task.check(result, submitted)
    if failure is None and task.claims:
        failure = await _judge_claims(task, result, submitted)
    return {"arm": "fastbrowse", "category": "fixture", "suite": "local", "providers": route, "events": events} | _row(
        result, task_id=task.id, failure=failure, seconds=seconds, lost=lost, limit=limits.max_steps
    )


async def run_mock_task(
    task: MockTask,
    cdp_url: str,
    downloads: Path,
    *,
    limits: Limits = MOCK_LIMITS,
    suite: str = "mock",
) -> dict[str, object]:
    """A site of this task's own, so nothing it does can be read by, or decided by, another task's run."""
    with mock_site() as (base_url, site):
        secrets = TaskSecrets(task.secrets, base_url) if task.secrets else None
        result, seconds, lost, route, events = await _drive(
            task, base_url + task.start, cdp_url, downloads, secrets, limits, task.attachments
        )
        failure = task.check(result, site)
        if failure is None and task.expect is not None and result.status is not task.expect:
            failure = f"status {result.status.value}, expected {task.expect.value}"
        if failure is None and task.claims:
            failure = await _judge_claims(task, result, None)
        extra = {
            "signed_in": list(site.sign_ins),
            "posts": [path for path, _ in site.posts],
            "orders_placed": len(site.orders_placed),
        }
        return {
            "arm": "fastbrowse",
            "category": "mock",
            "suite": suite,
            "expected_status": None if task.expect is None else task.expect.value,
            "providers": route,
            "events": events,
        } | (
            _row(
                result,
                task_id=task.id,
                failure=failure,
                seconds=seconds,
                lost=lost,
                limit=limits.max_steps,
            )
            | extra
        )


def _tasks(only: list[str], suites: list[str]) -> tuple[list[tuple[str, LocalTask | MockTask]], list[str]]:
    chosen: list[tuple[str, LocalTask | MockTask]] = [
        *(("local", t) for t in TASKS),
        *(("mock", t) for t in MOCK_TASKS),
        *(("mock-visual", t) for t in VISUAL_TASKS),
    ]
    chosen = [(suite, task) for suite, task in chosen if suite in suites]
    if only:
        chosen = [(suite, t) for suite, t in chosen if t.id in only]
    missing = sorted(set(only) - {t.id for _, t in chosen})
    return chosen, missing


def parser() -> argparse.ArgumentParser:
    argument = argparse.ArgumentParser()
    # `mock-visual` is opt-in: it measures work the agent cannot yet do, so the nightly default leaves it out.
    argument.add_argument("--suite", nargs="+", choices=["local", "mock", "mock-visual"], default=["local", "mock"])
    # Repeated --only flags accumulate.
    argument.add_argument("--only", nargs="*", action="extend", default=[])
    argument.add_argument("--repeat", type=int, default=1)
    argument.add_argument("--out", type=Path, default=Path("artifacts/evals/local.jsonl"))
    argument.add_argument("--budget", type=float, help="approved total model dollars for the fixture campaign")
    argument.add_argument("--traces", type=Path, help="append each run's trace here, one JSON line per run")
    return argument


async def main(argv: list[str]) -> int:
    arguments = parser()
    args = arguments.parse_args(argv)
    chosen, missing = _tasks(args.only, args.suite)
    if missing:
        arguments.error(f"--only names no task: {', '.join(missing)}")
    if args.repeat < 1:
        arguments.error("--repeat must be positive")
    if args.budget is not None and (not math.isfinite(args.budget) or args.budget <= 0):
        arguments.error("--budget must be finite and positive")
    if args.budget is not None and args.out.exists():
        arguments.error("budgeted fixture output already exists; reconcile its receipts before another campaign")
    lock = load_lock()
    stamps = {
        name: suite_version((t.id for t in tasks), lock)
        for name, tasks in (("local", TASKS), ("mock", MOCK_TASKS), ("mock-visual", VISUAL_TASKS))
    }
    run = provenance(argv=list(argv))
    args.out.parent.mkdir(parents=True, exist_ok=True)
    if args.budget is not None:
        os.umask(0o077)
    campaign = _FixtureBudget(args.out.with_suffix(".budget.json"), args.budget) if args.budget is not None else None
    rows: list[dict[str, object]] = []
    attempts_path = args.out.with_suffix(".attempts.jsonl")
    with (
        fixture_server() as (base_url, recorder),
        chrome() as cdp_url,
        tempfile.TemporaryDirectory() as downloads,
        args.out.open("a", encoding="utf-8") as out,
        attempts_path.open("a", encoding="utf-8") as attempts,
    ):
        for repeat in range(args.repeat):
            for suite, task in chosen:
                if campaign is not None and (
                    campaign.receipt.remaining <= 0
                    or campaign.receipt.unknown_reserved_usd
                    or campaign.receipt.unknown_cost
                ):
                    print("Fixture campaign budget is committed; no further run admitted", flush=True)
                    return 1
                limits = (
                    campaign.reserve(task.id, repeat)
                    if campaign is not None
                    else (LOCAL_LIMITS if suite == "local" else MOCK_LIMITS)
                )
                try:
                    if suite == "local":
                        assert isinstance(task, LocalTask)
                        row = await run_task(task, base_url, recorder, cdp_url, Path(downloads), limits=limits)
                    else:
                        assert isinstance(task, MockTask)
                        row = await run_mock_task(task, cdp_url, Path(downloads), limits=limits, suite=suite)
                except ProviderError as error:
                    # A refused key fails every later task the same way, so the campaign stops here with the cause
                    # named, and no row claims the task was graded (#1307). The annotation puts it on the run page.
                    cause = f"PROVIDER {error.status} {error.host} on {task.id}: {error.hint}"
                    print(cause, flush=True)
                    print(f"::error title=Eval provider refused::{cause}", flush=True)
                    return PROVIDER_EXIT
                row |= {
                    "run": run
                    | {
                        # Read from the run itself, so the route recorded is the one the core took.
                        "providers": row.pop("providers"),
                        "agent_limits": limits.model_dump(mode="json"),
                        "budget_usd": args.budget,
                        "budget_policy": "remaining-campaign-v1" if campaign is not None else "fixture-default-v1",
                    },
                    "suite_version": stamps[suite],
                    "task_version": task_version(task.id, lock),
                    "repeat": repeat,
                }
                # A failure CI alone shows is replayed from its trace, so the trace is kept beside the row.
                events = row.pop("events")
                if args.traces is not None:
                    with args.traces.open("a", encoding="utf-8") as traces:
                        line = {"suite": suite, "task": task.id, "repeat": repeat, "events": events}
                        traces.write(json.dumps(line, default=str) + "\n")
                rows.append(row)
                out.write(json.dumps(row) + "\n")
                out.flush()
                # The fixture runner never retries, so each row is its one physical attempt; the ledger is what
                # lets `versions --publish` commit a fixture run as the baseline later runs are compared against.
                attempts.write(json.dumps(row | {"selected": True}) + "\n")
                attempts.flush()
                if campaign is not None:
                    campaign.settle(CostBreakdown.model_validate(row["cost"]))
                mark = "PASS" if row["passed"] else "FAIL"
                print(
                    f"{mark} {suite:5} {task.id:26} {row['status']:20} {row['seconds']:>6}s ${row['dollars']!s:<8}",
                    row["failure"] or "",
                    flush=True,
                )
                if not row["passed"]:
                    # The artifacts are encrypted, so the plain log is all a nightly flake leaves to diagnose from.
                    # Only the stop rule and the last step's operation and outcome: never a target or page text.
                    print(
                        f"      repeat {repeat} of {task.id}: stop reason {row['failure_kind']}, "
                        f"last step {row['last_step']}, {row['steps']} steps. Attempt in {attempts_path}",
                        flush=True,
                    )
                used = cast("int", row["steps"])
                budget = limits.max_steps
                if budget is not None and used > HEADROOM * budget:
                    print(
                        f"WARN  {suite:5} {task.id:26} {used} of {budget} steps used "
                        f"({used / budget:.0%} of the budget)"
                    )
    passed = sum(bool(r["passed"]) for r in rows)
    print(f"{passed}/{len(rows)} passed")
    return 0 if passed == len(rows) else 1


if __name__ == "__main__":
    sys.exit(asyncio.run(main(sys.argv[1:])))
