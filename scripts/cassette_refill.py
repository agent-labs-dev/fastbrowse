"""The automatic cassette refill (`.github/workflows/cassette-refill.yml`): the decisions, and the steps that use them.

A pull request that changes what the agent asks makes the `replay` check miss. The check records each missed task as
a file (`record_misses`); the workflow reads them (`missed_tasks`), decides whether to spend anything
(`refill_decision`), fills only those tasks under a small cap, judges the result (`fill_verdict`), and commits the
cassettes only when every task is accepted (`validate_cassettes`).

The decisions use the standard library alone, so the jobs that hold the write token run without building the
package. Every step's input arrives in the environment, never in a command line, so a branch name or a title cannot
become code.

    resolve   which pull request, head commit and CI run the refill is about
    plan      the missed tasks, and whether to spend on them; claims the head commit before any spend
    fill      one matrix job per shard of the missed tasks: `bench fill --only` them under their share of the cap,
              keeping each finished cassette as it completes; runs the pull request's code and holds no write token
    publish   judge the shards together, commit the cassettes of every task that passed, and tell the pull request
              either way and what is left
"""

import base64
import contextlib
import hashlib
import json
import math
import os
import re
import shutil
import subprocess
import sys
import time
from collections.abc import Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

TASK_ID = re.compile(r"[a-z0-9][a-z0-9-]*")
"""What a task id looks like. A misses file comes from the code of the pull request under test, so its names are
checked before they reach a path or a command line."""

CASSETTE_VERSION = 2
"""The cassette format `fastbrowse.evals.replay` reads. The jobs that judge a fill do not build the package, so they
keep their own copy, which a test holds equal to the package's."""

CASSETTE_HEAD = "cassette.json"
CASSETTE_PATH = re.compile(
    r"cassette\.json|exchanges/(?P<exchange>[0-9a-f]{64})\.json|images/(?P<image>[0-9a-f]{64})\.[a-z0-9.+-]+"
)
"""Every file a cassette directory may hold, relative to it: the head, and exchanges and images named by the sha256 of
their bytes. The image suffix is the data URL subtype `fastbrowse.evals.replay` names it by."""

IMAGE_REF = "cassette_image"
"""The member that stands for a stored image in a recorded request, as `fastbrowse.evals.replay` writes it."""

EXCHANGE_FIELDS: Mapping[str, type | tuple[type, ...]] = {
    "path": str,
    "purpose": str,
    "status": int,
    "content_type": str,
    "body": str,
    "latency": (int, float),
}
"""The typed fields `Exchange.from_json` requires of a cassette line, besides `request`, which may be any JSON."""

SHARD_TASKS = 8
"""The most tasks one fill job takes. `bench fill` runs a task for up to six passes, about 40 to 70 seconds on a
runner (#1786), so eight tasks take about ten minutes: three times that still fits the job's timeout, however large the
suite grows, because the miss list is split into more jobs and not into a longer one."""

REFILL_SUBJECT = "chore(bench): refill cassettes for "

TRAILER = "Cassette-Refill"
"""The commit trailer that marks a refill commit, valued with the head commit it refilled."""

MARKER = "<!-- cassette-refill -->"
"""Identifies the one pull request comment the refill keeps up to date."""

_ATTEMPTED = re.compile(r"<!-- cassette-refill-attempted: ([0-9a-f,]*) -->")
_REFILL_SOURCE = re.compile(rf"^{TRAILER}: ([0-9a-f]{{40}})$", re.MULTILINE)


# What the replay check found


def shard_budgets(shards: Sequence[Sequence[str]], cap: float) -> list[float]:
    """The cap is the whole refill's, shared out by task count."""
    total = sum(len(shard) for shard in shards) or 1
    return [cap * len(shard) / total for shard in shards]


def split_shards(tasks: Sequence[str], size: int = SHARD_TASKS) -> list[list[str]]:
    """`tasks` in order, as the fewest shards of at most `size` whose lengths differ by at most one."""
    count = math.ceil(len(tasks) / size)
    return [list(tasks[index * len(tasks) // count : (index + 1) * len(tasks) // count]) for index in range(count)]


def record_misses(directory: Path, task: str, misses: Sequence[Mapping[str, Any]]) -> None:
    """Write `<task>.json` for a task whose replay missed, so a later job reads the ids without parsing a log."""
    if not misses:
        return
    directory.mkdir(parents=True, exist_ok=True)
    listed = [{"purpose": miss["purpose"], "model": miss["model"]} for miss in misses]
    (directory / f"{task}.json").write_text(json.dumps({"task": task, "misses": listed}, indent=1) + "\n", "utf-8")


def missed_tasks(directory: Path) -> list[str]:
    """The tasks whose replay missed, sorted, from the files `record_misses` wrote. A directory that is absent holds
    none: the replay check failed for another reason, or passed."""
    if not directory.is_dir():
        return []
    tasks: set[str] = set()
    for path in sorted(directory.glob("*.json")):
        record = json.loads(path.read_text(encoding="utf-8"))
        task = record.get("task") if isinstance(record, dict) else None
        if not isinstance(task, str) or not TASK_ID.fullmatch(task) or path.name != f"{task}.json":
            raise ValueError(f"{path.name}: not a record of a missed task")
        if record.get("misses"):
            tasks.add(task)
    return sorted(tasks)


# Whether to refill


@dataclass(frozen=True)
class PullFacts:
    """What the refill reads about a pull request before it spends anything."""

    number: int
    open: bool
    head_sha: str
    head_repo: str
    base_repo: str
    head_message: str


@dataclass(frozen=True)
class Decision:
    run: bool
    reason: str


def attempted_shas(comment: str) -> list[str]:
    """The head commits the refill has already been tried for, from its comment's hidden record."""
    found = _ATTEMPTED.search(comment)
    return [sha for sha in found.group(1).split(",") if sha] if found else []


def refill_source(message: str) -> str | None:
    """The original head named by the terminal batch, which may survive a rebase."""
    found = _REFILL_SOURCE.search(message)
    return found.group(1) if found else None


def refill_decision(
    pull: PullFacts, *, run_sha: str, tasks: Sequence[str], attempted: Iterable[str], retry: bool = False
) -> Decision:
    """Whether to spend on a refill of `tasks` for the check run on `run_sha`.

    The guards come first and each stops everything after it: a branch of a fork is never run with the model key, a
    closed or moved-on pull request is not worth the spend, and the refill only tries a head once.
    `retry` is a maintainer's explicit rerun and lifts only the last guard.
    """
    if pull.head_repo != pull.base_repo:
        return Decision(
            False, f"the pull request comes from a fork ({pull.head_repo}); its code is not run with the model key"
        )
    if not pull.open:
        return Decision(False, "the pull request is not open")
    if pull.head_sha != run_sha:
        return Decision(False, f"the check ran on {run_sha[:12]} but the branch is now at {pull.head_sha[:12]}")
    if not tasks:
        return Decision(False, "the replay check recorded no missed task")
    if not retry and pull.head_sha in set(attempted):
        return Decision(False, f"a refill was already tried for {pull.head_sha[:12]}")
    return Decision(True, f"refill {', '.join(tasks)}")


# Whether the fill worked


@dataclass(frozen=True)
class TaskResult:
    task: str
    cost: float | None
    reasons: tuple[str, ...]
    reached: bool = True
    """False when the fill never got to the task (a job cut short), as against one it ran and rejected."""

    @property
    def passed(self) -> bool:
        return not self.reasons


@dataclass(frozen=True)
class FillVerdict:
    tasks: tuple[TaskResult, ...]
    spent: float
    budget: float
    reasons: tuple[str, ...]
    """What is wrong with the fill as a whole, apart from any one task."""
    complete: bool
    """Every requested task, and no other, was filled."""
    converged: bool
    """No task kept a miss or failed its grade."""
    unpriced: bool

    @property
    def accepted(self) -> bool:
        return not self.reasons and all(task.passed for task in self.tasks)

    @property
    def committable(self) -> tuple[str, ...]:
        """The tasks to commit: each one that passed, when nothing is wrong with the fill as a whole. A fill cut
        short or holding a rejected task still keeps the rest."""
        return () if self.reasons else tuple(result.task for result in self.tasks if result.passed)

    @property
    def unreached(self) -> tuple[str, ...]:
        return tuple(result.task for result in self.tasks if not result.reached)


def positive(value: str) -> float:
    dollars = float(value)
    if not math.isfinite(dollars) or dollars <= 0:
        raise ValueError("a budget must be finite and positive")
    return dollars


def _spent(entry: Mapping[str, Any]) -> float | None:
    """What a task paid, a fill pass that was not kept included; a report without `spent_usd` has only what it kept.

    The report comes from the job that ran the pull request's code, so a spend that is not a dollar amount (not a
    number, not finite, or below zero) is an error, never a figure to add up: NaN would pass any budget comparison.
    """
    spent = entry.get("spent_usd")
    spent = spent if spent is not None else entry.get("recorded_cost_usd")
    if spent is None:
        return None
    if isinstance(spent, bool) or not isinstance(spent, int | float) or not math.isfinite(spent) or spent < 0:
        raise ValueError(f"{entry.get('task')!r} reported a spend that is not a dollar amount: {spent!r}")
    return float(spent)


def fill_verdict(
    report: Mapping[str, Any] | None,
    tasks: Sequence[str],
    budget: float,
    exit_code: int,
    shards: Sequence[Sequence[str]] | None = None,
) -> FillVerdict:
    """Judge a `bench fill` run of `tasks`, given to its jobs as `shards` (one job when absent). It is accepted only
    when every task is complete, converged and graded passed, no exchange is unpriced, and each shard stayed within
    its share of the budget. A task that passed is committable even when others did not, unless the fill is wrong as
    a whole (over budget, an unknown spend, an unrequested task).

    Each shard's `bench fill` stops spending once it has reached its share, but the last request it sent can carry
    it past by that one request's price (`Spend`). So a shard is over budget only when what it spent before its last
    reported task is itself over its share: that task holds the overshoot. Judging the sum against the whole budget
    would void every shard whenever each overshot a little, since the overshoots add up."""
    entries = {entry["task"]: entry for entry in (report or {}).get("tasks", [])}
    results: list[TaskResult] = []
    for task in tasks:
        entry = entries.get(task)
        if entry is None:
            results.append(
                TaskResult(task, None, ("the fill never reached it (budget reached or an earlier error)",), False)
            )
            continue
        reasons: list[str] = []
        grade = entry["result"]["grade"]
        if not grade["passed"]:
            reasons.append(f"grade failed: {grade.get('failure') or 'no reason given'}")
        if entry["misses"]:
            reasons.append(f"{len(entry['misses'])} replay misses remained")
        if entry.get("upstream_errors"):
            # `upstream_messages` joined the entry after `upstream_errors`, and publish judges a fill that an older
            # branch made, so it may be absent.
            said = "; ".join(entry.get("upstream_messages", []))
            reasons.append(
                f"upstream refused {len(entry['upstream_errors'])} requests {entry['upstream_errors']}"
                + (f": {said}" if said else "")
            )
        if entry.get("budget_refusals"):
            reasons.append(f"the budget stopped {entry['budget_refusals']} requests before they were sent")
        if entry.get("unpriced_exchanges"):
            reasons.append(f"{entry['unpriced_exchanges']} exchanges have no price")
        try:
            cost = _spent(entry)
        except ValueError as error:
            cost = None
            reasons.append(str(error))
        results.append(TaskResult(task, cost, tuple(reasons)))
    reasons = []
    spent = 0.0
    for entry in entries.values():
        try:
            spent += _spent(entry) or 0
        except ValueError as error:
            reasons.append(f"the spend is unknown: {error}")
    shards = shards or [tasks]
    for shard, share in zip(shards, shard_budgets(shards, budget), strict=True):
        paid: list[float] = []
        # In the report's order, which is the order the tasks ran in: `bench fill` runs a shard in the corpus's order.
        for entry in (entry for task, entry in entries.items() if task in shard):
            with contextlib.suppress(ValueError):  # an unknown spend is already named above
                paid.append(_spent(entry) or 0)
        before_last = sum(paid[:-1])
        if before_last > share * (1 + 1e-9):
            reasons.append(
                f"over budget: ${before_last:.4f} spent before a shard's last task, of its ${share:.2f} share"
            )
    complete = set(entries) == set(tasks)
    if report is None:
        reasons.append("the fill wrote no report")
    elif exit_code != 0 and complete:
        # A fill cut short exits nonzero by its nature; its unreached tasks are named, and the ones it finished stand.
        reasons.append(f"the fill exited {exit_code}")
    if report is not None and not complete and set(entries) - set(tasks):
        reasons.append(f"the fill ran tasks nobody asked for: {', '.join(sorted(set(entries) - set(tasks)))}")
    return FillVerdict(
        tasks=tuple(results),
        spent=spent,
        budget=budget,
        reasons=tuple(reasons),
        complete=complete,
        converged=all(
            not entries[t]["misses"] and entries[t]["result"]["grade"]["passed"] for t in tasks if t in entries
        ),
        unpriced=any(entry.get("unpriced_exchanges") for entry in entries.values()),
    )


def validate_cassettes(directory: Path, tasks: Sequence[str]) -> list[Path]:
    """The cassette directories to commit, or an error. Only the directory of a requested task is taken, and each must
    be a whole cassette of this version for its task (`validate_cassette`). The files come from a job that ran the
    pull request's code, so the committing job checks them itself."""
    found = sorted(directory.iterdir()) if directory.is_dir() else []
    if any(path.is_symlink() or not path.is_dir() for path in found):
        raise ValueError("a cassette to commit is not a directory")
    if {path.name for path in found} != set(tasks):
        raise ValueError(f"expected exactly {sorted(tasks)}, found {sorted(path.name for path in found)}")
    for path in found:
        validate_cassette(path, path.name)
    return found


def validate_cassette(directory: Path, task: str) -> None:
    """A cassette directory holds only regular files, each a head, exchange or image file whose name matches its bytes,
    and nothing dangles: the head lists every exchange and each listed one is there, and the exchanges name every
    image and each named one is there."""
    files: dict[str, bytes] = {}
    for path in sorted(directory.rglob("*")):
        name = path.relative_to(directory).as_posix()
        if path.is_symlink() or not (path.is_file() or path.is_dir()):
            raise ValueError(f"{task}/{name}: not a regular file")
        if path.is_dir():
            if name not in {"exchanges", "images"}:
                raise ValueError(f"{task}/{name}: not a cassette directory")
            continue
        files[name] = path.read_bytes()
    if CASSETTE_HEAD not in files:
        raise ValueError(f"{task}: no {CASSETTE_HEAD}")
    named: set[str] = set()
    for name, data in files.items():
        named |= check_cassette_file(task, name, data)
    for kind in ("exchanges", "images"):
        present = {name for name in files if name.startswith(f"{kind}/")}
        wanted = {name for name in named if name.startswith(f"{kind}/")}
        if wanted - present:
            raise ValueError(f"{task}: names {kind} it lacks: {', '.join(sorted(wanted - present))}")
        if present - wanted:
            raise ValueError(f"{task}: holds {kind} nothing names: {', '.join(sorted(present - wanted))}")


def check_cassette_file(task: str, name: str, data: bytes) -> set[str]:
    """Check one file of a task's cassette on its own, and return the files it names: the head names its exchanges, an
    exchange the images its request carried. A commit's changed files are checked with this alone, so verifying a
    refill reads only what it changed."""
    shown = f"{task}/{name}"
    match = CASSETTE_PATH.fullmatch(name)
    if match is None:
        raise ValueError(f"{shown}: not a cassette file")
    digest = match["exchange"] or match["image"]
    if digest and hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"{shown}: not named by the sha256 of its bytes")
    if match["image"]:
        return set()
    if not digest:
        head = json.loads(data)
        ids = head.get("exchanges") if isinstance(head, dict) else None
        if (
            not isinstance(head, dict)
            or head.get("cassette") != CASSETTE_VERSION
            or head.get("task") != task
            or not isinstance(ids, list)
            or not all(isinstance(id_, str) and re.fullmatch(r"[0-9a-f]{64}", id_) for id_ in ids)
        ):
            raise ValueError(f"{shown}: no version {CASSETTE_VERSION} cassette head for its task")
        return {f"exchanges/{id_}.json" for id_ in ids}
    exchange = json.loads(data)
    if not isinstance(exchange, dict) or "request" not in exchange:
        raise ValueError(f"{shown}: not an exchange")
    wrong = sorted(
        field
        for field, kind in EXCHANGE_FIELDS.items()
        if not isinstance(exchange.get(field), kind) or isinstance(exchange.get(field), bool)
    )
    if wrong:
        raise ValueError(f"{shown}: an exchange without a valid {', '.join(wrong)}")
    status = exchange["status"]
    if not 200 <= status < 300:
        raise ValueError(f"{shown}: a recorded status of {status!r} is not an answer")
    images = set()
    for ref in image_refs(exchange["request"]):
        image = f"images/{ref}" if isinstance(ref, str) else ""
        found = CASSETTE_PATH.fullmatch(image)
        if found is None or not found["image"]:
            raise ValueError(f"{shown}: an image reference that is not an image file name")
        images.add(image)
    return images


def image_refs(value: Any) -> Iterator[Any]:
    """The image file names a recorded request refers to."""
    if isinstance(value, list):
        for item in value:
            yield from image_refs(item)
    elif isinstance(value, dict):
        if IMAGE_REF in value:
            yield value[IMAGE_REF]
        else:
            for item in value.values():
                yield from image_refs(item)


# What the pull request is told


def commit_message(tasks: Sequence[str], head_sha: str, verdict: FillVerdict, *, last: bool = True) -> str:
    """The refill commit's message. Only the last commit of a refill carries the trailer that stops the next refill:
    if a later commit of a split refill fails, the head is an earlier one, and the next CI run refills what is still
    missing instead of refusing a refill commit."""
    listed = ", ".join(tasks)
    trailer = f"\n\n{TRAILER}: {head_sha}\n" if last else "\n"
    return (
        f"{REFILL_SUBJECT}{listed}\n\n"
        f"The replay check missed {len(tasks)} task(s) after the last change to what the agent asks. They were filled "
        f"with `bench fill` for ${verdict.spent:.4f} of a ${verdict.budget:.2f} cap, and each replays with no miss and "
        f"passes its grade.{trailer}"
    )


def render_comment(
    *,
    head_sha: str,
    tasks: Sequence[str],
    verdict: FillVerdict | None,
    outcome: str,
    attempted: Iterable[str],
    run_url: str,
) -> str:
    """The pull request comment, also the job summary: what was asked, what each task did, and what came of it."""
    lines = [MARKER, f"<!-- cassette-refill-attempted: {','.join(dict.fromkeys(attempted))} -->", ""]
    lines += [f"### Cassette refill for `{head_sha[:12]}`", "", outcome, ""]
    if verdict is None:
        lines += [f"Tasks: {', '.join(f'`{task}`' for task in tasks)}", ""]
    else:
        lines += ["| task | result | cost | why |", "| --- | --- | --- | --- |"]
        for result in verdict.tasks:
            cost = "unknown" if result.cost is None else f"${result.cost:.4f}"
            state, why = ("passed" if result.passed else "failed"), "; ".join(result.reasons) or "-"
            lines.append(f"| `{result.task}` | {state} | {cost} | {why} |")
        lines += ["", f"Spent ${verdict.spent:.4f} of a ${verdict.budget:.2f} cap."]
        lines += [f"- {reason}" for reason in verdict.reasons]
        lines.append("")
    lines.append(f"[Workflow run]({run_url})")
    return "\n".join(lines) + "\n"


# The workflow's steps

BOT = "github-actions[bot]"
OUT = Path("artifacts/refill")
WORK = Path("artifacts/refill-work")
"""OUT is what the publishing job downloads; WORK holds bench's own report and logs, which are not uploaded."""
# GitHub's GraphQL API refuses a request payload over 45MB ("The request payload cannot be larger than 45MB"): a refill
# of every task, after a change to what every page states, was 90MB of cassettes and was never committed. The margin
# leaves room for the rest of the request around the encoded files.
COMMIT_PAYLOAD_LIMIT = 40 * 1024 * 1024
# GitHub's REST Get a commit endpoint paginates its file list only up to 3,000 entries.
# A diff at that limit cannot prove the batch did not change anything else.
COMMIT_DIFF_FILE_LIMIT = 3000


def commit_response(result: Any) -> dict[str, str]:
    try:
        if result.get("errors"):
            raise RuntimeError(f"GitHub refused the commit: {result['errors'][0]['message']}")
        commit = result["data"]["createCommitOnBranch"]["commit"]
        oid, url = commit["oid"], commit["url"]
        if isinstance(oid, str) and oid and isinstance(url, str) and url:
            return {"oid": oid, "url": url}
    except (AttributeError, IndexError, KeyError, TypeError) as error:
        raise RuntimeError("GitHub returned no usable commit response") from error
    raise RuntimeError("GitHub returned no usable commit response")


@dataclass(frozen=True)
class TaskChange:
    """What a refill changes in one task's cassette: each file under `bench/cassettes/<task>/` that is new or changed,
    with the filled file that replaces it, and None for each one the fill no longer has."""

    task: str
    files: Mapping[str, Path | None]

    def encoded_size(self) -> int:
        return sum(4 * math.ceil(path.stat().st_size / 3) for path in self.files.values() if path is not None)

    def blob_oids(self) -> dict[str, str | None]:
        return {name: None if path is None else git_blob_oid(path.read_bytes()) for name, path in self.files.items()}


def task_change(directory: Path, head: Mapping[str, str]) -> TaskChange:
    """The change that turns the cassette at the head, its files by blob id, into the filled `directory`: a refill
    adds a few exchanges, so only those, the head and any new image are sent, not the whole cassette again (#1810)."""
    filled = {path.relative_to(directory).as_posix(): path for path in sorted(directory.rglob("*")) if path.is_file()}
    files: dict[str, Path | None] = {
        name: path for name, path in filled.items() if head.get(name) != git_blob_oid(path.read_bytes())
    }
    files |= {name: None for name in sorted(head) if name not in filled}
    return TaskChange(directory.name, files)


def commit_batches(changes: Sequence[TaskChange], limit: int) -> list[list[TaskChange]]:
    """`changes` split, in order, into commits whose encoded additions fit under `limit` bytes together and whose
    changed files stay under the diff file limit. A task is never split across commits: the lineage checks read each
    refill commit as whole tasks, and one task's change is its new exchanges and images, far under either limit, so a
    task over one alone is refused by name."""
    batches: list[list[TaskChange]] = []
    size = count = 0
    for change in changes:
        encoded = change.encoded_size()
        if encoded > limit:
            raise ValueError(f"{change.task} alone is over GitHub's request limit")
        if len(change.files) >= COMMIT_DIFF_FILE_LIMIT:
            raise ValueError(f"{change.task} alone changes more files than GitHub's commit diff lists")
        if not batches or size + encoded > limit or count + len(change.files) >= COMMIT_DIFF_FILE_LIMIT:
            batches.append([])
            size = count = 0
        batches[-1].append(change)
        size += encoded
        count += len(change.files)
    return batches


COMMIT = """
mutation($input: CreateCommitOnBranchInput!) {
  createCommitOnBranch(input: $input) { commit { oid url } }
}
"""


class GitHubGatewayTimeout(RuntimeError):
    """GitHub's gateway returned HTTP 504, leaving the mutation outcome unknown."""


class GitHubRateLimited(RuntimeError):
    """GitHub refused a request for its rate limit, so the mutation was not applied. `wait` is the seconds until
    the limit says to retry."""

    def __init__(self, message: str, wait: float) -> None:
        super().__init__(message)
        self.wait = wait


RATE_LIMIT_HEADERS = (
    "x-ratelimit-resource",
    "x-ratelimit-limit",
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
    "retry-after",
)
RATE_LIMIT_ATTEMPTS = 3
SECONDARY_LIMIT_WAIT = 60.0


def graphql_rate_limited(response: str) -> bool:
    """Whether a GraphQL body carries the `RATE_LIMITED` error type GitHub documents for an exhausted primary limit."""
    try:
        errors = json.loads(response).get("errors") or []
    except (ValueError, AttributeError):
        return False
    return any(isinstance(error, dict) and error.get("type") == "RATE_LIMITED" for error in errors)


def names_rate_limit(response: str) -> bool:
    """Whether a refusal's JSON body calls itself a rate limit, as GitHub's "API rate limit already exceeded" and
    "secondary rate limit" messages do; a 403 for a permission carries a different message."""
    try:
        message = json.loads(response).get("message")
    except (ValueError, AttributeError):
        return False
    return isinstance(message, str) and "rate limit" in message.lower()


def rate_limit_wait(status: Sequence[str], headers: Mapping[str, str], now: float, response: str = "") -> float | None:
    """Seconds GitHub's headers say to wait after a refused call, or None when they do not describe a rate limit.
    A 403 or 429 is one; GitHub documents HTTP 200 for GraphQL primary exhaustion, so a failed 200 counts only when its
    error payload says `RATE_LIMITED`. A secondary limit sends `retry-after`; an exhausted primary limit sends
    `x-ratelimit-remaining: 0` and the reset."""
    if len(status) < 2:
        return None
    if status[1] == "200":
        if not graphql_rate_limited(response):
            return None
    elif status[1] not in ("403", "429"):
        return None
    if "retry-after" in headers:
        return float(headers["retry-after"])
    if headers.get("x-ratelimit-remaining") == "0":
        return max(0.0, float(headers["x-ratelimit-reset"]) - now)
    # GitHub documents that a secondary limit may send neither signal, and says to wait at least a minute then. A 429
    # and a `RATE_LIMITED` GraphQL error are limits by their status or type; a 403 is one only when its body says so.
    if status[1] != "403" or names_rate_limit(response):
        return SECONDARY_LIMIT_WAIT
    return None


def gh(*args: str, token: str, body: Any = None) -> Any:
    """One GitHub REST or GraphQL call as `token`; the body, if any, goes in on stdin."""
    # A GraphQL mutation can commit even if the gateway loses its response. Read the HTTP status line
    # directly because gh can render the same status with or without a server message on stderr.
    with_status = args[0] == "graphql"
    done = subprocess.run(
        ["gh", "api", *args, *(["--include"] if with_status else []), *(["--input", "-"] if body is not None else [])],
        input=json.dumps(body) if body is not None else None,
        capture_output=True,
        text=True,
        env={**os.environ, "GH_TOKEN": token},
        check=False,
    )
    response = done.stdout
    status = []
    limits: dict[str, str] = {}
    if with_status:
        headers, _, response = response.partition("\n\n")
        status_line, _, header_lines = headers.partition("\n")
        status = status_line.split(maxsplit=2)
        fields = (line.partition(":") for line in header_lines.splitlines())
        limits = {name.strip().lower(): value.strip() for name, _, value in fields}
    if done.returncode != 0:
        stderr = done.stderr.strip()
        error = f"gh api {args[0]} failed: {stderr[:500]}"
        shown = {name: limits[name] for name in RATE_LIMIT_HEADERS if name in limits}
        if shown:
            error += f" ({', '.join(f'{name}: {value}' for name, value in shown.items())})"
        wait = rate_limit_wait(status, limits, time.time(), response)
        if wait is not None:
            raise GitHubRateLimited(error, wait)
        if len(status) >= 2 and status[0].startswith("HTTP/") and status[1] == "504":
            raise GitHubGatewayTimeout(error)
        raise RuntimeError(error)
    return json.loads(response) if response.strip() else None


def output(**values: str) -> None:
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        stream.writelines(f"{key}={value}\n" for key, value in values.items())


def summary(text: str) -> None:
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as stream:
        stream.write(text + "\n")


def pull_facts(repo: str, number: str, token: str) -> tuple[PullFacts, str]:
    """The pull request's facts, with its head read from the branch ref: the pull request API's `head.sha` can stay
    on an older commit for many minutes after the branch moves, and a commit that landed there is not seen."""
    try:
        pull = gh(f"repos/{repo}/pulls/{number}", token=token)
        branch = pull["head"]["ref"]
        head_repo = (pull["head"]["repo"] or {}).get("full_name", "(deleted fork)")
        sha = pull["head"]["sha"]
        if pull["head"]["repo"]:
            sha = gh(f"repos/{head_repo}/git/ref/heads/{branch}", token=token)["object"]["sha"]
        base_repo = pull["base"]["repo"]["full_name"]
        state = pull["state"]
        if not all(isinstance(value, str) and value for value in (sha, branch, head_repo, base_repo, state)):
            raise ValueError("GitHub returned incomplete pull request facts")
        message = gh(f"repos/{repo}/commits/{sha}", token=token)["commit"]["message"]
        if not isinstance(message, str):
            raise ValueError("GitHub returned no message for the branch head")
    except (AttributeError, KeyError, TypeError) as error:
        raise ValueError("GitHub returned incomplete pull request facts") from error
    return PullFacts(int(number), state == "open", sha, head_repo, base_repo, message), branch


def find_comment(repo: str, number: str, token: str) -> dict[str, Any] | None:
    pages = gh(f"repos/{repo}/issues/{number}/comments?per_page=100", "--paginate", "--slurp", token=token)
    comments = [comment for page in pages for comment in page]
    return next((c for c in comments if MARKER in c["body"] and c["user"]["login"] == BOT), None)


def upsert_comment(repo: str, number: str, token: str, body: str) -> None:
    existing = find_comment(repo, number, token)
    if existing:
        gh(f"repos/{repo}/issues/comments/{existing['id']}", "-X", "PATCH", token=token, body={"body": body})
    else:
        gh(f"repos/{repo}/issues/{number}/comments", "-X", "POST", token=token, body={"body": body})


def completed_ci(repo: str, sha: str, token: str) -> list[dict[str, Any]]:
    pages = gh(
        f"repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=pull_request&status=completed&per_page=100",
        "--paginate",
        "--slurp",
        token=token,
    )
    return [run for page in pages for run in page["workflow_runs"]]


def replay_ci(repo: str, sha: str, token: str) -> str | None:
    """Return the latest run with replay misses, an empty ID for a pass, or None without replay evidence."""
    for run in completed_ci(repo, sha, token):
        endpoint = f"repos/{repo}/actions/runs/{run['id']}"
        jobs = gh(f"{endpoint}/jobs?filter=latest&per_page=100", "--paginate", "--slurp", token=token)
        replay = next((job["conclusion"] for page in jobs for job in page["jobs"] if job["name"] == "replay"), None)
        if replay == "success":
            return ""
        if replay == "failure":
            artifacts = gh(f"{endpoint}/artifacts?name=replay-misses", token=token)["artifacts"]
            if any(artifact["name"] == "replay-misses" and not artifact["expired"] for artifact in artifacts):
                return str(run["id"])
    return None


def read_commit(repo: str, sha: str, token: str) -> dict[str, Any]:
    pages = gh(f"repos/{repo}/commits/{sha}?per_page=100", "--paginate", "--slurp", token=token)
    files = [file for page in pages for file in page["files"]]
    if len(files) >= COMMIT_DIFF_FILE_LIMIT:
        raise ValueError("GitHub's commit diff file limit prevents verifying all the changed files")
    return {**pages[0], "files": files}


def tree_entries(repo: str, sha: str, token: str, *, recursive: bool = False) -> dict[str, dict[str, str]]:
    tree = gh(f"repos/{repo}/git/trees/{sha}" + ("?recursive=1" if recursive else ""), token=token)
    if tree["truncated"]:
        raise ValueError("GitHub returned an incomplete cassette tree")
    return {entry["path"]: entry for entry in tree["tree"]}


def head_cassettes(repo: str, sha: str, tasks: Sequence[str], token: str) -> dict[str, dict[str, str]]:
    """Each task's cassette files at commit `sha`, by blob id, relative to its directory; none for a new task.

    Read through the trees API rather than a blobless fetch: the publishing job already reads GitHub through `gh` with
    its token, while a fetch would add a network step to a checkout made with no credentials, and the walk reads only
    the path down to each task, so it costs a few requests and no cassette bytes."""
    tree = gh(f"repos/{repo}/git/commits/{sha}", token=token)["tree"]["sha"]
    for directory in ("bench", "cassettes"):
        entry = tree_entries(repo, tree, token).get(directory)
        if entry is None or entry["type"] != "tree":
            raise ValueError(f"the head has no bench/cassettes directory at {directory}")
        tree = entry["sha"]
    cassettes = tree_entries(repo, tree, token)
    heads: dict[str, dict[str, str]] = {}
    for task in tasks:
        entry = cassettes.get(task)
        if entry is not None and entry["type"] != "tree":
            raise ValueError(f"bench/cassettes/{task} at the head is not a cassette directory")
        files = tree_entries(repo, entry["sha"], token, recursive=True) if entry else {}
        heads[task] = {path: found["sha"] for path, found in files.items() if found["type"] != "tree"}
    return heads


def refill_commit_tasks(commit: Mapping[str, Any]) -> dict[str, dict[str, str | None]]:
    """Identify a GitHub-signed refill by its single parent, subject and changed files, and return each task's changed
    files, relative to its cassette directory, by blob id, or None for a removed one. Every changed file must be a
    cassette file under `bench/cassettes/<task>/` of a task the subject names, and every named task must change."""
    subject = commit["commit"]["message"].split("\n", 1)[0]
    if (
        len(commit["parents"]) != 1
        or not commit["commit"]["verification"]["verified"]
        or (commit["committer"] or {}).get("login") != "web-flow"
        or not subject.startswith(REFILL_SUBJECT)
    ):
        return {}
    tasks = subject.removeprefix(REFILL_SUBJECT).split(", ")
    if not all(TASK_ID.fullmatch(task) for task in tasks) or len(set(tasks)) != len(tasks):
        return {}
    changes: dict[str, dict[str, str | None]] = {task: {} for task in tasks}

    def place(path: str, file: Mapping[str, Any], *, removed: bool) -> bool:
        task, _, name = path.removeprefix("bench/cassettes/").partition("/")
        if not path.startswith("bench/cassettes/") or task not in changes or name in changes[task]:
            return False
        if CASSETTE_PATH.fullmatch(name) is None:
            return False
        changes[task][name] = None if removed else file["sha"]
        return True

    for file in commit["files"]:
        status, path = file["status"], file["filename"]
        if status in {"added", "modified", "removed"}:
            placed = place(path, file, removed=status == "removed")
        elif status == "renamed":
            # GitHub's diff pairs a removed exchange with a similar new one as a rename.
            placed = place(path, file, removed=False) and place(file["previous_filename"], file, removed=True)
        else:
            placed = False
        if not placed:
            return {}
    return changes if all(changes.values()) else {}


def published_refill(repo: str, facts: PullFacts, comment: str, token: str) -> bool:
    """Only the exact published tip is a refill of its own parent history."""
    # A completed publication's last link names the terminal commit. A partial publication says "then stopped".
    link = f"](https://github.com/{repo}/commit/{facts.head_sha}); CI runs again on it."
    if any(
        line.startswith("Committed the refilled cassettes as ") and line.endswith(link) for line in comment.splitlines()
    ):
        return True
    original = refill_source(facts.head_message)
    if original is None:
        return False
    # The status comment can be overwritten or the workflow can stop after pushing. In a split publication, each
    # earlier batch is a signed cassette-only commit without a terminal trailer. The first non-batch ends the check.
    sha = facts.head_sha
    covered: set[str] = set()
    while sha != original:
        commit = read_commit(repo, sha, token)
        if sha != facts.head_sha and refill_source(commit["commit"]["message"]) is not None:
            return False
        tasks = refill_commit_tasks(commit)
        if not tasks or tasks.keys() & covered:
            return False
        covered.update(tasks)
        sha = commit["parents"][0]["sha"]
    return True


def git_blob_oid(data: bytes) -> str:
    blob = f"blob {len(data)}\0".encode() + data
    return hashlib.sha1(blob, usedforsecurity=False).hexdigest()


def verify_refill_blobs(repo: str, tasks: Mapping[str, Mapping[str, str | None]], token: str) -> None:
    """Download only the files the refill commits changed, check each is the blob the commit names, and check it as the
    cassette file its name says it is."""
    for task, files in tasks.items():
        for name, sha in files.items():
            if sha is None:
                continue
            blob = gh(f"repos/{repo}/git/blobs/{sha}", token=token)
            if blob["encoding"] != "base64":
                raise ValueError(f"{task}/{name}: GitHub returned a blob without base64 content")
            data = base64.b64decode("".join(blob["content"].splitlines()), validate=True)
            if git_blob_oid(data) != sha:
                raise ValueError(f"{task}/{name}: the downloaded blob does not match the commit")
            check_cassette_file(task, name, data)


def retry_from_partial(repo: str, number: str, head: str, token: str) -> tuple[str | None, set[str]]:
    """Reuse CI on a bot-claimed ancestor when the current head contains only partial refill commits."""
    facts, _ = pull_facts(repo, number, token)
    if not facts.open or facts.head_repo != repo or facts.base_repo != repo or facts.head_sha != head:
        return None, set()
    if refill_source(facts.head_message) is not None:
        return None, set()
    comment = find_comment(repo, number, token)
    attempted = set(attempted_shas(comment["body"])) if comment else set()
    sha = head
    covered: dict[str, dict[str, str | None]] = {}
    while attempted:
        commit = read_commit(repo, sha, token)
        tasks = refill_commit_tasks(commit)
        if not tasks or tasks.keys() & covered.keys():
            break
        covered.update(tasks)
        sha = commit["parents"][0]["sha"]
        run_id = replay_ci(repo, sha, token)
        if run_id == "":
            return run_id, set()
        if run_id is not None and sha in attempted:
            verify_refill_blobs(repo, covered, token)
            return run_id, set(covered)
        if run_id is not None:
            break
    return None, set()


def resolve() -> int:
    env, repo, token = os.environ, os.environ["REPO"], os.environ["GH_TOKEN"]
    number = env["INPUT_PR"]
    if number:
        # A rerun by hand names the pull request; a check run names itself.
        sha = pull_facts(repo, number, token)[0].head_sha
        covered: set[str] = set()
        if env.get("RETRY") == "true":
            run_id = replay_ci(repo, sha, token)
            if run_id is None:
                run_id, covered = retry_from_partial(repo, number, sha, token)
            if run_id is None:
                raise SystemExit(f"no finished CI with replay evidence on {sha} of #{number} or a verified ancestor")
        else:
            runs = completed_ci(repo, sha, token)
            if not runs:
                raise SystemExit(f"no finished CI run on {sha} of #{number}")
            run_id = str(runs[0]["id"])
        output(pr=number, sha=sha, run_id=run_id, covered=json.dumps(sorted(covered)))
        return 0
    output(pr=env["PR_NUMBER"], sha=env["RUN_SHA"], run_id=env["RUN_ID"], covered="[]")
    return 0


def plan() -> int:
    env, repo, token = os.environ, os.environ["REPO"], os.environ["GH_TOKEN"]
    number, sha = env["PR"], env["SHA"]
    if not number:
        output(run="false", tasks="[]", shards="[]", shard_ids="[]", budgets="[]")
        summary("No pull request is attached to this check run, so there is nothing to refill.")
        return 0
    tasks = missed_tasks(Path(env["MISSES_DIR"]))
    covered = set(json.loads(env.get("COVERED_TASKS", "[]")))
    if not covered.issubset(tasks):
        raise ValueError("the selected CI run does not have a replay miss for every task in the partial refill")
    tasks = [task for task in tasks if task not in covered]
    facts, _ = pull_facts(repo, number, token)
    existing = find_comment(repo, number, token)
    comment = existing["body"] if existing else ""
    attempted = attempted_shas(comment)
    decision = refill_decision(facts, run_sha=sha, tasks=tasks, attempted=attempted, retry=env["RETRY"] == "true")
    if decision.run and published_refill(repo, facts, comment, token):
        decision = Decision(False, "the branch head is itself a published refill commit")
    summary(f"Refill {'runs' if decision.run else 'does not run'}: {decision.reason}.")
    shards = split_shards(tasks)
    cap = positive(env["REFILL_BUDGET"])
    output(
        run=str(decision.run).lower(),
        tasks=json.dumps(tasks),
        shards=json.dumps(shards),
        shard_ids=json.dumps(list(range(len(shards)))),
        budgets=json.dumps(shard_budgets(shards, cap)),
    )
    if decision.run:
        # The head commit is claimed before any spend, so a crash or a rerun cannot buy the same refill twice.
        upsert_comment(
            repo,
            number,
            token,
            render_comment(
                head_sha=sha,
                tasks=tasks,
                verdict=None,
                outcome="Filling the missed tasks now.",
                attempted=[*attempted, sha],
                run_url=env["RUN_URL"],
            ),
        )
    return 0


FILL_POLL_SECONDS = 5.0


def save_result(exit_code: int | None, report: Mapping[str, Any] | None) -> None:
    """The shard's result, `exit_code` null while `bench fill` still runs, so a job cancelled mid-way still uploads
    the report of the tasks it finished."""
    # Replaced whole, so a job cancelled mid-write uploads the last complete result, never half a JSON.
    partial = WORK / "result.json.tmp"
    partial.write_text(json.dumps({"exit_code": exit_code, "report": report}, indent=1) + "\n", "utf-8")
    partial.replace(OUT / "result.json")


def read_report(path: Path) -> dict[str, Any] | None:
    return json.loads(path.read_text(encoding="utf-8")) if path.exists() else None


def fill() -> int:
    """Fill this job's shard of the missed tasks. `bench fill` saves a task's cassette before it adds the task to its
    report, and rewrites the report after every task, so each task in the report is copied out as it appears: a job
    that the timeout cancels keeps everything it finished (#1786)."""
    tasks: list[str] = json.loads(os.environ["REFILL_TASKS"])
    budget = positive(os.environ["REFILL_BUDGET"])
    shutil.rmtree(OUT, ignore_errors=True)
    OUT.mkdir(parents=True)
    shutil.rmtree(WORK, ignore_errors=True)
    WORK.mkdir(parents=True)
    report_path = WORK / "fill.json"
    command = [
        sys.executable,
        "-m",
        "fastbrowse.evals.bench",
        "fill",
        # The agent the replay check runs, so a filled cassette answers exactly what that check asks.
        "--agent",
        "in-process",
        "--budget",
        str(budget),
        "--cassettes",
        str(Path("bench/cassettes").resolve()),
        "--out",
        str(report_path),
        "--only",
        *tasks,
    ]
    kept: set[str] = set()

    def keep_finished() -> dict[str, Any] | None:
        report = read_report(report_path)
        for entry in (report or {}).get("tasks", []):
            if entry["task"] in tasks and entry["task"] not in kept:
                cassette = Path("bench/cassettes") / entry["task"]
                if cassette.is_dir():
                    # Links are copied as links, so the publishing job refuses them instead of committing their target.
                    shutil.copytree(cassette, OUT / cassette.name, symlinks=True)
                kept.add(entry["task"])
        return report

    process = subprocess.Popen(command)
    while True:
        try:
            code = process.wait(timeout=FILL_POLL_SECONDS)
            break
        except subprocess.TimeoutExpired:
            save_result(None, keep_finished())
    save_result(code, keep_finished())
    return 0


def recover_commit(
    repo: str,
    number: str,
    branch: str,
    parent: str,
    message: str,
    expected: Mapping[str, Mapping[str, str | None]],
    token: str,
    *,
    wait_for_head: bool,
) -> dict[str, str] | None:
    """Recover a commit response only when the open branch tip is exactly the batch we sent."""
    # A gateway timeout can leave the commit in flight. Give the same branch two more reads one minute apart.
    delays = (0, 60, 60) if wait_for_head else (0,)
    for delay in delays:
        if delay:
            time.sleep(delay)
        facts, actual_branch = pull_facts(repo, number, token)
        if not facts.open or facts.head_repo != repo or facts.base_repo != repo or actual_branch != branch:
            return None
        if facts.head_sha != parent:
            break
    else:
        return None
    commit = read_commit(repo, facts.head_sha, token)
    if [entry["sha"] for entry in commit["parents"]] != [parent] or commit["commit"]["message"].rstrip(
        "\n"
    ) != message.rstrip("\n"):
        return None
    if refill_commit_tasks(commit) != expected:
        return None
    return {"oid": facts.head_sha, "url": commit["html_url"]}


def commit_batch(
    repo: str,
    number: str,
    branch: str,
    parent: str,
    message: str,
    batch: Sequence[TaskChange],
    token: str,
    commit_token: str,
) -> dict[str, str]:
    headline, _, body = message.partition("\n\n")
    additions = [
        {"path": f"bench/cassettes/{change.task}/{name}", "contents": base64.b64encode(path.read_bytes()).decode()}
        for change in batch
        for name, path in change.files.items()
        if path is not None
    ]
    deletions = [
        {"path": f"bench/cassettes/{change.task}/{name}"}
        for change in batch
        for name, path in change.files.items()
        if path is None
    ]
    request = {
        "query": COMMIT,
        "variables": {
            "input": {
                "branch": {"repositoryNameWithOwner": repo, "branchName": branch},
                "message": {"headline": headline, "body": body},
                "expectedHeadOid": parent,
                "fileChanges": {"additions": additions, "deletions": deletions},
            },
        },
    }
    try:
        attempt = 0
        while True:
            attempt += 1
            try:
                return commit_response(gh("graphql", token=commit_token, body=request))
            except GitHubRateLimited as limited:
                # A rate-limited request was refused before it ran, so waiting for the limit and sending it again
                # cannot commit twice.
                if attempt == RATE_LIMIT_ATTEMPTS:
                    raise
                time.sleep(limited.wait + 1)
    except (RuntimeError, json.JSONDecodeError) as error:
        try:
            recovered = recover_commit(
                repo,
                number,
                branch,
                parent,
                message,
                {change.task: change.blob_oids() for change in batch},
                token,
                wait_for_head=isinstance(error, GitHubGatewayTimeout),
            )
        except (AttributeError, IndexError, KeyError, TypeError, ValueError, RuntimeError) as verification_error:
            raise ValueError(f"GitHub's commit result could not be verified: {error}; {verification_error}") from error
        if recovered is None:
            reason = f"GitHub's commit result could not be verified: {error}"
            if isinstance(error, GitHubGatewayTimeout) and tip_is(repo, number, branch, parent, token):
                raise BatchTimedOut(reason) from error
            raise ValueError(reason) from error
        return recovered


class BatchTimedOut(ValueError):
    """A commit that timed out at GitHub's gateway and never landed: the branch tip is still its parent."""


def tip_is(repo: str, number: str, branch: str, parent: str, token: str) -> bool:
    try:
        facts, actual_branch = pull_facts(repo, number, token)
    except (AttributeError, IndexError, KeyError, TypeError, ValueError, RuntimeError):
        return False
    return facts.open and actual_branch == branch and facts.head_sha == parent


def commit_split(
    repo: str,
    number: str,
    branch: str,
    parent: str,
    batch: Sequence[TaskChange],
    sha: str,
    verdict: FillVerdict,
    token: str,
    commit_token: str,
    *,
    last: bool,
) -> Iterator[dict[str, str]]:
    """Yield the commits that publish a batch, each built on the one before it. Only the final one carries the
    terminal trailer when `last`, so a split batch still ends in exactly one."""
    tasks = [change.task for change in batch]
    try:
        yield commit_batch(
            repo, number, branch, parent, commit_message(tasks, sha, verdict, last=last), batch, token, commit_token
        )
        return
    except BatchTimedOut:
        # 40 MiB mutations fit GitHub's size cap but 504 at its gateway, so a batch that never landed is halved.
        if len(batch) == 1:
            raise  # a task is never split, so its change goes in one commit or not at all
    middle = len(batch) // 2
    for half, is_last in ((batch[:middle], False), (batch[middle:], last)):
        for commit in commit_split(repo, number, branch, parent, half, sha, verdict, token, commit_token, last=is_last):
            parent = commit["oid"]
            yield commit


def merge_shards(
    root: Path, shards: Sequence[Sequence[str]], tasks: Sequence[str]
) -> tuple[dict[str, Any] | None, int]:
    """The shards' reports as one, and the exit code `fill_verdict` judges: 0 only when every shard finished clean.
    A shard that uploaded no result adds nothing. Its files come from a job that ran the pull request's code, so an
    entry for a task another shard was given is dropped, and any other task nobody asked for is kept for the verdict
    to reject."""
    entries: list[dict[str, Any]] = []
    code, found = 0, False
    for index, shard in enumerate(shards):
        path = root / f"refill-result-{index}" / "result.json"
        if not path.is_file() or path.is_symlink():
            code = 1
            continue
        try:
            result = json.loads(path.read_text(encoding="utf-8"))
        except ValueError:
            code = 1  # a job cancelled mid-write: its result is missing, the healthy shards still count
            continue
        found = True
        code = code or (result["exit_code"] if result["exit_code"] is not None else 1)
        entries += [
            entry
            for entry in (result["report"] or {}).get("tasks", [])
            if entry["task"] in shard or entry["task"] not in tasks
        ]
    return ({"tasks": entries} if found else None), code


def gather_cassettes(root: Path, shards: Sequence[Sequence[str]], committable: Sequence[str]) -> Path:
    """One directory holding exactly the cassettes to commit, each taken from the shard that was given its task."""
    merged = root / "merged"
    shutil.rmtree(merged, ignore_errors=True)
    merged.mkdir()
    for index, shard in enumerate(shards):
        for task in shard:
            source = root / f"refill-result-{index}" / task
            if task in committable:
                if source.is_symlink() or not source.is_dir():
                    raise ValueError("a cassette to commit is not a directory")
                # Links stay links, for `validate_cassette` to refuse rather than to read what they point at.
                shutil.copytree(source, merged / task, symlinks=True)
    return merged


def left_over(verdict: FillVerdict, committed: Sequence[str]) -> str:
    """What the comment says about the tasks that were not committed, and which route refills them."""
    left = [result.task for result in verdict.tasks if result.task not in committed]
    if not left:
        return ""
    note = f" Left unfilled: {', '.join(left)}."
    if verdict.unreached:
        note += (
            f" The fill never reached {', '.join(verdict.unreached)}: the next CI run refills them"
            + (" on the new head" if committed else " (or dispatch this workflow with `retry`)")
            + ", and this head is not marked as tried."
        )
    return note


def publish() -> int:
    env, repo = os.environ, os.environ["REPO"]
    number, sha, token = env["PR"], env["SHA"], env["GH_TOKEN"]
    tasks: list[str] = json.loads(env["REFILL_TASKS"])
    shards: list[list[str]] = json.loads(env["REFILL_SHARDS"])
    budget = positive(env["REFILL_BUDGET"])
    artifact = Path(env["ARTIFACT_DIR"])
    report, code = merge_shards(artifact, shards, tasks)
    verdict = fill_verdict(report, tasks, budget, code, shards)
    committed: tuple[str, ...] = ()
    links: list[str] = []
    if report is None:
        outcome = "Nothing was committed: the fill jobs produced no result (see the workflow run)."
    elif not verdict.committable:
        outcome = "Nothing was committed: the fill was rejected."
    else:
        try:
            directories = validate_cassettes(
                gather_cassettes(artifact, shards, verdict.committable), verdict.committable
            )
            facts, branch = pull_facts(repo, number, token)
            if not facts.open or facts.head_sha != sha or facts.head_repo != facts.base_repo:
                raise ValueError(f"the branch moved to {facts.head_sha[:12]} while the fill ran")
            if not env.get("COMMIT_TOKEN"):
                raise ValueError("the `AUR_SYNC_TOKEN` repository secret is not set, so no push could start CI again")
            # Each commit builds on the one before it. A commit that is not the branch head by the time its CI ends
            # starts no refill, since the refill only runs for the current head. The trailer that stops the next
            # refill goes on the last commit only when no task was left for it: tasks the fill never reached are
            # refilled by the CI run of the new head.
            heads = head_cassettes(repo, sha, verdict.committable, token)
            changes = [change for path in directories if (change := task_change(path, heads[path.name])).files]
            if not changes:
                raise ValueError("the filled cassettes are the ones the branch has already")
            head = sha
            batches = commit_batches(changes, COMMIT_PAYLOAD_LIMIT)
            for position, batch in enumerate(batches, 1):
                for commit in commit_split(
                    repo,
                    number,
                    branch,
                    head,
                    batch,
                    sha,
                    verdict,
                    token,
                    env["COMMIT_TOKEN"],
                    last=position == len(batches) and not verdict.unreached,
                ):
                    head = commit["oid"]
                    links.append(f"[{head[:12]}]({commit['url']})")
            outcome = f"Committed the refilled cassettes as {', '.join(links)}; CI runs again on it."
            committed = verdict.committable
        except (ValueError, RuntimeError) as error:
            outcome = (
                f"Committed {', '.join(links)}, then stopped: {error}. The next CI run refills what is still missing."
                if links
                else f"No batch was confirmed: {error}"
            )
    outcome += left_over(verdict, committed)
    existing = find_comment(repo, number, token)
    attempted = attempted_shas(existing["body"]) if existing else [sha]
    if verdict.unreached and not links and not verdict.spent:
        # A fill that stopped short having paid for nothing leaves the head unspent: a rerun of its CI refills it.
        # Once money was spent the head stays marked, so a head is refilled at most once.
        attempted = [tried for tried in attempted if tried != sha]
    body = render_comment(
        head_sha=sha, tasks=tasks, verdict=verdict, outcome=outcome, attempted=attempted, run_url=env["RUN_URL"]
    )
    upsert_comment(repo, number, token, body)
    summary(body)
    return 0 if committed else 1


def main() -> int:
    modes = {"resolve": resolve, "plan": plan, "fill": fill, "publish": publish}
    if len(sys.argv) != 2 or sys.argv[1] not in modes:
        raise SystemExit(f"usage: cassette_refill.py {{{','.join(modes)}}}")
    return modes[sys.argv[1]]()


if __name__ == "__main__":
    raise SystemExit(main())
