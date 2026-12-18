"""The decisions of the automatic cassette refill: which tasks missed, whether to spend, whether it worked."""

import base64
import hashlib
import json
import subprocess
from dataclasses import replace
from pathlib import Path
from typing import Any

import pytest
import yaml

from fastbrowse.evals.replay import CASSETTE_VERSION, Cassette, Exchange, request_key
from scripts import cassette_refill as refill

SHA = "a" * 40
REPO = "agent-labs-dev/fastbrowse"


def pull(**changes: Any) -> refill.PullFacts:
    return replace(
        refill.PullFacts(
            number=7,
            open=True,
            head_sha=SHA,
            head_repo=REPO,
            base_repo=REPO,
            head_message="feat(core): ask something else",
        ),
        **changes,
    )


def decide(
    facts: refill.PullFacts, tasks: list[str] | None = None, attempted: list[str] | None = None, retry: bool = False
) -> refill.Decision:
    wanted = ["mock-basket"] if tasks is None else tasks
    return refill.refill_decision(facts, run_sha=SHA, tasks=wanted, attempted=attempted or [], retry=retry)


# Which tasks missed


def test_missed_tasks_come_from_the_files_the_replay_check_wrote(tmp_path: Path) -> None:
    refill.record_misses(tmp_path, "mock-basket", [{"purpose": "jev:a", "model": "m", "diff": "x"}])
    refill.record_misses(tmp_path, "contact-form", [{"purpose": "llm:b", "model": None, "diff": "y"}])
    refill.record_misses(tmp_path, "login-wall", [])
    assert refill.missed_tasks(tmp_path) == ["contact-form", "mock-basket"]
    assert json.loads((tmp_path / "mock-basket.json").read_text())["misses"] == [{"purpose": "jev:a", "model": "m"}]


def test_a_replay_with_no_misses_and_a_missing_directory_name_no_task(tmp_path: Path) -> None:
    assert refill.missed_tasks(tmp_path / "absent") == []
    assert refill.missed_tasks(tmp_path) == []


@pytest.mark.parametrize("name", ["../x", "Bad_Id", "-lead", "has space", "a;b"])
def test_a_missed_task_name_that_is_not_a_task_id_is_refused(tmp_path: Path, name: str) -> None:
    (tmp_path / "x.json").write_text(json.dumps({"task": name, "misses": [{"purpose": "p"}]}))
    with pytest.raises(ValueError, match="not a record of a missed task"):
        refill.missed_tasks(tmp_path)


def test_a_file_named_for_another_task_than_it_records_is_refused(tmp_path: Path) -> None:
    (tmp_path / "mock-basket.json").write_text(json.dumps({"task": "contact-form", "misses": [{"purpose": "p"}]}))
    with pytest.raises(ValueError):
        refill.missed_tasks(tmp_path)


# Whether to spend


def test_a_same_repo_pull_request_with_misses_is_refilled() -> None:
    assert decide(pull()) == refill.Decision(True, "refill mock-basket")


def test_a_fork_is_never_run_with_the_model_key() -> None:
    decision = decide(pull(head_repo="someone/fastbrowse"))
    assert not decision.run and "fork" in decision.reason


def test_a_closed_pull_request_is_not_refilled() -> None:
    assert not decide(pull(open=False)).run


def test_a_check_run_on_an_older_head_is_not_refilled() -> None:
    decision = decide(pull(head_sha="b" * 40))
    assert not decision.run and "now at" in decision.reason


def test_a_head_commit_is_tried_once() -> None:
    assert not decide(pull(), attempted=[SHA]).run
    assert decide(pull(), attempted=["c" * 40]).run


def test_a_maintainer_retry_lifts_only_the_attempted_guard() -> None:
    assert decide(pull(), attempted=[SHA], retry=True).run
    assert not decide(pull(head_repo="someone/fastbrowse"), attempted=[SHA], retry=True).run


def test_no_missed_task_means_no_spend() -> None:
    assert not decide(pull(), tasks=[]).run


def test_the_attempted_record_survives_a_round_trip_through_the_comment() -> None:
    body = refill.render_comment(
        head_sha=SHA, tasks=["mock-basket"], verdict=None, outcome="Filling.", attempted=["b" * 40, SHA], run_url="u"
    )
    assert refill.MARKER in body
    assert refill.attempted_shas(body) == ["b" * 40, SHA]
    assert refill.attempted_shas("a human wrote this") == []


# Whether the fill worked


def entry(task: str = "mock-basket", **changes: Any) -> dict[str, Any]:
    return {
        "task": task,
        "recorded_cost_usd": 0.25,
        "unpriced_exchanges": 0,
        "misses": [],
        "upstream_errors": [],
        "result": {"grade": {"passed": True, "failure": None}},
        **changes,
    }


def verdict(*entries: dict[str, Any], tasks: tuple[str, ...] = ("mock-basket",), budget: float = 1.0, code: int = 0):
    return refill.fill_verdict({"tasks": list(entries)}, list(tasks), budget, code)


def test_a_clean_fill_within_budget_is_accepted() -> None:
    result = verdict(entry())
    assert result.accepted and result.spent == 0.25 and result.complete and result.converged


@pytest.mark.parametrize(
    ("changes", "reason"),
    [
        ({"result": {"grade": {"passed": False, "failure": "wrong total"}}}, "grade failed: wrong total"),
        ({"misses": [{"purpose": "p"}]}, "1 replay misses remained"),
        (
            {"upstream_errors": [403], "upstream_messages": ["Key limit exceeded"]},
            "upstream refused 1 requests [403]: Key limit exceeded",
        ),
        ({"upstream_errors": [429]}, "upstream refused 1 requests [429]"),
        ({"budget_refusals": 3}, "the budget stopped 3 requests before they were sent"),
        ({"unpriced_exchanges": 2}, "2 exchanges have no price"),
    ],
)
def test_a_task_that_fails_for_any_reason_rejects_the_fill_and_names_it(changes: dict[str, Any], reason: str) -> None:
    result = verdict(entry(**changes))
    assert not result.accepted
    assert result.tasks[0].reasons == (reason,)


def test_a_fill_over_budget_is_rejected_even_when_every_task_passed() -> None:
    result = verdict(entry(recorded_cost_usd=1.5), entry("contact-form"), tasks=("mock-basket", "contact-form"))
    assert not result.accepted and result.tasks[0].passed and "over budget" in result.reasons[0]


def test_each_shard_may_overshoot_its_share_by_its_last_task_and_still_commit() -> None:
    # Two shards of a $1 refill: $0.5 each. Each paid $0.4 and then one request took it to $0.7.
    shards = [["mock-basket", "mock-swatch"], ["contact-form", "mock-sign-in"]]
    entries = [
        entry(task, recorded_cost_usd=0.4 if index % 2 == 0 else 0.3)
        for index, task in enumerate([t for shard in shards for t in shard])
    ]
    result = refill.fill_verdict({"tasks": entries}, [t for shard in shards for t in shard], 1.0, 0, shards)
    assert result.spent > 1.0 and result.accepted and len(result.committable) == 4


def test_the_last_task_of_a_shard_is_the_last_one_that_ran_not_the_last_one_planned() -> None:
    # `bench fill` runs the corpus's order, so the planned last task can run first and the overshoot fall on another.
    shard = ["mock-basket", "mock-swatch"]
    ran = [entry("mock-swatch", recorded_cost_usd=0.4), entry("mock-basket", recorded_cost_usd=1.5)]
    assert refill.fill_verdict({"tasks": ran}, shard, 1.0, 0, [shard]).accepted
    assert "over budget" in refill.fill_verdict({"tasks": ran[::-1]}, shard, 1.0, 0, [shard]).reasons[0]


def test_a_shard_over_its_share_before_its_last_task_is_over_budget() -> None:
    shards = [["mock-basket", "mock-swatch"], ["contact-form"]]
    entries = [entry("mock-basket", recorded_cost_usd=0.9), entry("mock-swatch"), entry("contact-form")]
    result = refill.fill_verdict({"tasks": entries}, [t for shard in shards for t in shard], 1.0, 0, shards)
    assert "over budget" in result.reasons[0] and result.committable == ()


def test_a_fill_pass_that_was_paid_for_but_not_kept_counts_against_the_budget() -> None:
    result = verdict(
        entry(recorded_cost_usd=0.25, spent_usd=1.5), entry("contact-form"), tasks=("mock-basket", "contact-form")
    )
    assert not result.accepted and result.spent == 1.75 and "over budget" in result.reasons[0]


@pytest.mark.parametrize("spent", [float("nan"), float("inf"), -1.0, "0", True])
def test_a_spend_that_is_not_a_dollar_amount_rejects_the_fill(spent: Any) -> None:
    result = verdict(entry(spent_usd=spent))
    assert not result.accepted and not result.tasks[0].passed and result.tasks[0].cost is None
    assert any("not a dollar amount" in reason for reason in result.reasons)


def test_a_task_the_fill_never_reached_is_rejected() -> None:
    result = verdict(entry(), tasks=("mock-basket", "contact-form"))
    assert not result.accepted and not result.complete
    assert [task.passed for task in result.tasks] == [True, False]


def test_a_nonzero_exit_or_a_missing_report_is_rejected() -> None:
    assert not verdict(entry(), code=1).accepted
    assert not refill.fill_verdict(None, ["mock-basket"], 1.0, 0).accepted


def test_a_fill_that_ran_an_unrequested_task_is_rejected() -> None:
    assert not verdict(entry(), entry("login-wall")).accepted


@pytest.mark.parametrize("value", ["", "0", "-1", "nan", "inf"])
def test_a_budget_is_finite_and_positive(value: str) -> None:
    with pytest.raises(ValueError):
        refill.positive(value)


# What is committed


def write_cassette(directory: Path, task: str, *statuses: int, image: bytes | None = None) -> Path:
    """A cassette as `bench` saves it, so the check is held to what replay itself writes and reads. With `image`, each
    request carries it as a screenshot, which the cassette stores once under `images/`."""
    content: Any = "hi"
    if image is not None:
        url = f"data:image/png;base64,{base64.b64encode(image).decode()}"
        content = [{"type": "image_url", "image_url": {"url": url}}]
    request = {"model": "m", "messages": [{"role": "user", "content": content}]}
    exchanges = [
        Exchange(
            key=request_key("/chat/completions", request),
            path="/chat/completions",
            purpose="plan",
            model="m",
            request=request,
            status=status,
            content_type="application/json",
            body=f'{{"turn": {turn}}}',
            latency=0.1,
        )
        for turn, status in enumerate(statuses)
    ]
    Cassette(task=task, exchanges=exchanges).save(directory / task)
    return directory / task


def rewrite_exchange(cassette: Path, change: Any) -> None:
    """Replace the cassette's first exchange with `change` of it, renamed by its new bytes and listed in the head, so
    only what `change` did is wrong."""
    head = json.loads((cassette / "cassette.json").read_text())
    old = cassette / "exchanges" / f"{head['exchanges'][0]}.json"
    raw = (json.dumps(change(json.loads(old.read_text()))) + "\n").encode()
    old.unlink()
    name = hashlib.sha256(raw).hexdigest()
    (cassette / "exchanges" / f"{name}.json").write_bytes(raw)
    head["exchanges"][0] = name
    (cassette / "cassette.json").write_text(json.dumps(head))


def test_the_committing_job_reads_the_cassette_version_replay_reads() -> None:
    assert refill.CASSETTE_VERSION == CASSETTE_VERSION


def test_a_whole_cassette_with_images_is_committed(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200, 200, image=b"png")
    assert len(list((cassette / "images").iterdir())) == 1
    assert refill.validate_cassettes(tmp_path, ["mock-basket"]) == [cassette]


def test_a_cassette_of_another_version_is_never_committed(tmp_path: Path) -> None:
    head = write_cassette(tmp_path, "mock-basket", 200) / "cassette.json"
    head.write_text(json.dumps({**json.loads(head.read_text()), "cassette": CASSETTE_VERSION + 1}))
    with pytest.raises(ValueError, match="cassette head"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


@pytest.mark.parametrize("field", ["path", "purpose", "status", "content_type", "body", "latency", "request"])
def test_a_cassette_with_an_exchange_replay_cannot_read_is_never_committed(tmp_path: Path, field: str) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200)
    rewrite_exchange(cassette, lambda exchange: {k: v for k, v in exchange.items() if k != field})
    with pytest.raises(ValueError, match="exchange"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_a_cassette_holding_an_upstream_error_is_never_committed(tmp_path: Path) -> None:
    write_cassette(tmp_path, "mock-basket", 200, 429)
    with pytest.raises(ValueError, match="429"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


@pytest.mark.parametrize("extra", ["workflow.yml", "other"])
def test_a_cassette_that_was_not_asked_for_is_never_committed(tmp_path: Path, extra: str) -> None:
    write_cassette(tmp_path, "mock-basket", 200)
    write_cassette(tmp_path, extra, 200)
    with pytest.raises(ValueError, match="expected exactly"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_a_cassette_for_another_task_than_its_name_is_refused(tmp_path: Path) -> None:
    head = write_cassette(tmp_path, "mock-basket", 200) / "cassette.json"
    head.write_text(json.dumps({**json.loads(head.read_text()), "task": "contact-form"}))
    with pytest.raises(ValueError, match="cassette head"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_an_exchange_not_named_by_its_bytes_is_refused(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200)
    exchange = next((cassette / "exchanges").iterdir())
    exchange.write_bytes(exchange.read_bytes() + b" ")
    with pytest.raises(ValueError, match="sha256"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_an_image_not_named_by_its_bytes_is_refused(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200, image=b"png")
    next((cassette / "images").iterdir()).write_bytes(b"other")
    with pytest.raises(ValueError, match="sha256"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


@pytest.mark.parametrize(
    ("name", "data", "error"),
    [
        ("notes.txt", b"x", "not a cassette file"),
        ("images/" + "0" * 64 + ".png", b"", "sha256"),
        ("images/" + hashlib.sha256(b"x").hexdigest() + ".png", b"x", "images nothing names"),
        ("exchanges/" + hashlib.sha256(b"{}").hexdigest() + ".json", b"{}", "not an exchange"),
    ],
)
def test_a_file_the_cassette_does_not_list_is_refused(tmp_path: Path, name: str, data: bytes, error: str) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200)
    (cassette / name).write_bytes(data)
    with pytest.raises(ValueError, match=error):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_an_exchange_the_head_does_not_list_is_refused(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200, 200)
    head = json.loads((cassette / "cassette.json").read_text())
    (cassette / "cassette.json").write_text(json.dumps({**head, "exchanges": head["exchanges"][:1]}))
    with pytest.raises(ValueError, match="exchanges nothing names"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_a_head_that_lists_a_missing_exchange_is_refused(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200)
    next((cassette / "exchanges").iterdir()).unlink()
    with pytest.raises(ValueError, match="names exchanges it lacks"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_an_image_reference_with_no_image_is_refused(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200, image=b"png")
    next((cassette / "images").iterdir()).unlink()
    with pytest.raises(ValueError, match="names images it lacks"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_an_image_reference_that_is_not_an_image_name_is_refused(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path, "mock-basket", 200)
    rewrite_exchange(cassette, lambda exchange: {**exchange, "request": {"cassette_image": "../../secret"}})
    with pytest.raises(ValueError, match="image reference"):
        refill.validate_cassettes(tmp_path, ["mock-basket"])


def test_the_comment_names_each_task_its_cost_and_why_it_failed() -> None:
    result = verdict(
        entry(),
        entry("login-wall", misses=[{"purpose": "p"}], recorded_cost_usd=None),
        tasks=("mock-basket", "login-wall"),
    )
    body = refill.render_comment(
        head_sha=SHA,
        tasks=["mock-basket", "login-wall"],
        verdict=result,
        outcome="Nothing was committed.",
        attempted=[SHA],
        run_url="u",
    )
    assert "| `mock-basket` | passed | $0.2500 | - |" in body
    assert "| `login-wall` | failed | unknown | 1 replay misses remained |" in body


def test_a_cassette_that_is_a_link_is_never_committed(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path / "real", "mock-basket", 200)
    (tmp_path / "fill").mkdir()
    (tmp_path / "fill" / "mock-basket").symlink_to(cassette)
    with pytest.raises(ValueError, match="not a directory"):
        refill.validate_cassettes(tmp_path / "fill", ["mock-basket"])


def test_a_cassette_file_that_is_a_link_is_never_committed(tmp_path: Path) -> None:
    cassette = write_cassette(tmp_path / "fill", "mock-basket", 200)
    exchange = next((cassette / "exchanges").iterdir())
    (tmp_path / "secret").write_bytes(exchange.read_bytes())
    exchange.unlink()
    exchange.symlink_to(tmp_path / "secret")
    with pytest.raises(ValueError, match="regular file"):
        refill.validate_cassettes(tmp_path / "fill", ["mock-basket"])


# The workflow keeps its trust model


def workflow() -> dict[str, Any]:
    return yaml.safe_load((Path(__file__).parents[1] / ".github/workflows/cassette-refill.yml").read_text())


def test_only_the_job_that_reads_the_fill_as_data_holds_the_commit_token() -> None:
    jobs = workflow()["jobs"]
    holders = {name for name, job in jobs.items() if "AUR_SYNC_TOKEN" in json.dumps(job)}
    assert holders == {"publish"}
    assert {name for name, job in jobs.items() if "OPENROUTER_API_KEY" in json.dumps(job)} == {"fill"}


def test_the_job_that_runs_the_pull_requests_code_can_only_read_and_keeps_no_credential() -> None:
    fill = workflow()["jobs"]["fill"]
    assert fill["permissions"] == {"contents": "read"}
    checkout = next(step for step in fill["steps"] if str(step.get("uses", "")).startswith("actions/checkout"))
    assert checkout["with"]["persist-credentials"] is False


@pytest.mark.parametrize("job", ["plan", "publish"])
def test_the_jobs_that_hold_a_write_token_run_the_default_branchs_code(job: str) -> None:
    """A dispatch from a branch checked out that branch, so its script ran with the commit token."""
    steps = workflow()["jobs"][job]["steps"]
    checkout = next(step for step in steps if str(step.get("uses", "")).startswith("actions/checkout"))
    assert checkout["with"]["ref"] == "${{ github.event.repository.default_branch }}"
    assert checkout["with"]["persist-credentials"] is False


def test_a_pull_request_from_a_fork_never_starts_the_refill() -> None:
    condition = workflow()["jobs"]["plan"]["if"]
    assert "workflow_run.head_repository.full_name == github.repository" in condition
    assert "workflow_run.event == 'pull_request'" in condition and "conclusion == 'failure'" in condition


def test_the_replay_job_hands_the_missed_tasks_to_the_refill_as_files() -> None:
    steps = yaml.safe_load((Path(__file__).parents[1] / ".github/workflows/ci.yml").read_text())["jobs"]["replay"][
        "steps"
    ]
    test = next(step for step in steps if "test_native_replay" in str(step.get("run", "")))
    assert "FASTBROWSE_REPLAY_MISSES" in test["env"]
    upload = next(step for step in steps if str(step.get("uses", "")).startswith("actions/upload-artifact"))
    assert upload["with"]["name"] == "replay-misses" and upload["if"] == "always()"


# Review findings


def test_the_refill_comment_is_found_past_the_first_page_of_comments(monkeypatch: pytest.MonkeyPatch) -> None:
    ours = {"id": 9, "body": f"{refill.MARKER}\n", "user": {"login": refill.BOT}}
    forged = {"id": 8, "body": refill.MARKER, "user": {"login": "someone"}}
    pages = [[{"id": n, "body": "talk", "user": {"login": "u"}} for n in range(100)], [forged, ours]]
    seen: list[tuple[str, ...]] = []

    def gh(*args: str, token: str, body: Any = None) -> Any:
        seen.append(args)
        return pages

    monkeypatch.setattr(refill, "gh", gh)
    assert refill.find_comment(REPO, "7", "token") == ours
    assert "--paginate" in seen[0] and "--slurp" in seen[0]


class FakeBench:
    """A `bench fill` that reports `steps` one task at a time, then exits with `code`."""

    def __init__(self, command: list[str], steps: list[list[dict[str, Any]]], code: int, seen: list[Any]) -> None:
        self.report = Path(command[command.index("--out") + 1])
        self.steps, self.code, self.seen = steps, code, seen
        self.command = command

    def wait(self, timeout: float) -> int:
        if not self.steps:
            (self.report.with_suffix("") / "logs").mkdir(parents=True, exist_ok=True)  # as `bench` does beside --out
            return self.code
        self.report.write_text(json.dumps({"tasks": self.steps.pop(0)}))
        self.seen.append(
            json.loads((refill.OUT / "result.json").read_text()) if (refill.OUT / "result.json").exists() else None
        )
        raise subprocess.TimeoutExpired("bench", timeout)


def run_fill(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, tasks: list[str], steps: list, code: int = 0
) -> tuple[list[str], list[Any]]:
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("REFILL_TASKS", json.dumps(tasks))
    monkeypatch.setenv("REFILL_BUDGET", "0.25")
    cassettes = tmp_path / "bench/cassettes"
    cassettes.mkdir(parents=True)
    for task in tasks:
        write_cassette(cassettes, task, 200)  # as the checkout has them: stale until the fill rewrites them
    commands: list[list[str]] = []
    seen: list[Any] = []

    def popen(command: list[str]) -> FakeBench:
        commands.append(command)
        return FakeBench(command, steps, code, seen)

    monkeypatch.setattr(refill.subprocess, "Popen", popen)
    assert refill.fill() == 0
    return commands[0], seen


def test_what_bench_writes_beside_its_report_is_not_in_the_artifact_that_is_committed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    command, _ = run_fill(tmp_path, monkeypatch, ["mock-basket"], [[entry()]])
    assert command[command.index("--only") + 1 :] == ["mock-basket"]
    assert float(command[command.index("--budget") + 1]) == 0.25
    assert sorted(path.name for path in refill.OUT.iterdir()) == ["mock-basket", "result.json"]
    refill.validate_cassette(refill.OUT / "mock-basket", "mock-basket")
    assert json.loads((refill.OUT / "result.json").read_text())["report"]["tasks"][0]["task"] == "mock-basket"


def test_the_cap_is_shared_between_the_shards_by_their_task_counts() -> None:
    shards = [["mock-basket", "mock-swatch", "mock-sign-in"], ["login-wall"]]
    assert refill.shard_budgets(shards, 1.0) == pytest.approx([0.75, 0.25])
    assert refill.shard_budgets([], 1.0) == []


def test_a_cassette_is_kept_as_its_task_finishes_and_one_never_reached_is_not(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The job a timeout cancels has already uploaded-able files: result.json is rewritten with the report so far."""
    _, seen = run_fill(tmp_path, monkeypatch, ["mock-basket", "mock-swatch"], [[entry()]], code=1)
    assert seen == [None]  # nothing is written before a task finishes
    result = json.loads((refill.OUT / "result.json").read_text())
    assert result["exit_code"] == 1 and [e["task"] for e in result["report"]["tasks"]] == ["mock-basket"]
    assert sorted(path.name for path in refill.OUT.iterdir()) == ["mock-basket", "result.json"]


def test_the_result_of_a_job_still_running_has_no_exit_code(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    _, seen = run_fill(
        tmp_path, monkeypatch, ["mock-basket", "mock-swatch"], [[entry()], [entry(), entry("mock-swatch")]]
    )
    assert seen[1]["exit_code"] is None and [e["task"] for e in seen[1]["report"]["tasks"]] == ["mock-basket"]


def blob_oid(data: bytes) -> str:
    return hashlib.sha1(f"blob {len(data)}\0".encode() + data, usedforsecurity=False).hexdigest()


def cassette_files(directory: Path) -> dict[str, bytes]:
    return {
        path.relative_to(directory).as_posix(): path.read_bytes() for path in directory.rglob("*") if path.is_file()
    }


def head_tree(route: str, heads: dict[str, dict[str, bytes]]) -> dict[str, Any]:
    """GitHub's trees API over a head whose `bench/cassettes` holds `heads`, each task's files by relative path."""
    name = route.rsplit("/", 1)[1]
    if name == "root":
        entries = [{"path": "bench", "type": "tree", "sha": "bench"}]
    elif name == "bench":
        entries = [{"path": "cassettes", "type": "tree", "sha": "cassettes"}]
    elif name == "cassettes":
        entries = [{"path": task, "type": "tree", "sha": f"task-{task}"} for task in heads]
    else:
        assert route.endswith("?recursive=1"), route
        files = heads[name.removeprefix("task-").removesuffix("?recursive=1")]
        entries = [{"path": "exchanges", "type": "tree", "sha": "t"}]
        entries += [{"path": path, "type": "blob", "sha": blob_oid(data)} for path, data in files.items()]
    return {"truncated": False, "tree": entries}


@pytest.mark.parametrize("empty_directory", [False, True])
def test_partial_retry_requires_the_replay_miss_records(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, empty_directory: bool
) -> None:
    misses = tmp_path / "replay-misses"
    if empty_directory:
        misses.mkdir()
    env = {"REPO": REPO, "PR": "7", "SHA": SHA, "GH_TOKEN": "t", "MISSES_DIR": str(misses)}
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    monkeypatch.setenv("COVERED_TASKS", '["mock-basket"]')
    with pytest.raises(ValueError, match="does not have a replay miss for every task"):
        refill.plan()


@pytest.mark.parametrize(
    ("rebased", "split", "comment_records_head", "retry", "run_head_matches", "runs"),
    [
        (False, False, False, False, True, False),
        (False, True, False, False, True, False),
        (True, False, False, False, True, True),
        (True, True, False, False, True, True),
        (True, False, True, True, True, False),
        (True, True, False, True, False, False),
    ],
)
def test_plan_uses_the_exact_refill_commit_and_ci_head(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    rebased: bool,
    split: bool,
    comment_records_head: bool,
    retry: bool,
    run_head_matches: bool,
    runs: bool,
) -> None:
    source, head, middle, new_base = ("a" * 40, "b" * 40, "c" * 40, "d" * 40)
    base = new_base if rebased else source
    terminal = f"{refill.REFILL_SUBJECT}mock-basket\n\n{refill.TRAILER}: {source}"
    history = {
        head: (middle if split else base, "mock-basket", terminal),
        middle: (base, "mock-archive", f"{refill.REFILL_SUBJECT}mock-archive"),
        new_base: ("e" * 40, "", "fix: update the base"),
    }
    comment_head = head if comment_records_head else "f" * 40
    comment = (
        f"{refill.MARKER}\n<!-- cassette-refill-attempted: {source} -->\n"
        f"Committed the refilled cassettes as [{comment_head[:12]}]"
        f"(https://github.com/{REPO}/commit/{comment_head}); CI runs again on it."
    )
    env = {
        "REPO": REPO,
        "PR": "7",
        "SHA": head if run_head_matches else new_base,
        "GH_TOKEN": "t",
        "RETRY": str(retry).lower(),
        "MISSES_DIR": str(tmp_path),
        "COVERED_TASKS": "[]",
        "RUN_URL": "test-run",
        "REFILL_BUDGET": "0.5",
    }
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    refill.record_misses(tmp_path, "mock-basket", [{"purpose": "done", "model": "jev"}])
    facts = pull(head_sha=head, head_message=terminal)
    monkeypatch.setattr(refill, "pull_facts", lambda *args: (facts, "branch"))
    monkeypatch.setattr(refill, "find_comment", lambda *args: {"body": comment})
    monkeypatch.setattr(refill, "summary", lambda *args: None)
    outputs: dict[str, str] = {}
    claims: list[str] = []
    monkeypatch.setattr(refill, "output", lambda **values: outputs.update(values))
    monkeypatch.setattr(refill, "upsert_comment", lambda repo, number, token, body: claims.append(body))

    def read_commit(repo: str, sha: str, token: str) -> dict[str, Any]:
        parent, task, message = history[sha]
        return {
            "commit": {"message": message, "verification": {"verified": True}},
            "committer": {"login": "web-flow"},
            "parents": [{"sha": parent}],
            "files": [{"filename": f"bench/cassettes/{task}/cassette.json", "status": "modified", "sha": "e" * 40}],
        }

    monkeypatch.setattr(refill, "read_commit", read_commit)
    assert refill.plan() == 0
    assert outputs["run"] == str(runs).lower() and json.loads(outputs["budgets"]) == [0.5]
    assert bool(claims) == runs
    if runs:
        assert refill.attempted_shas(claims[0]) == [source, head]


@pytest.mark.parametrize(
    ("status", "stderr", "expected"),
    [
        ("HTTP/2.0 504 Gateway Timeout", "gh: HTTP 504", refill.GitHubGatewayTimeout),
        ("HTTP/2.0 504 Gateway Timeout", "gh: Gateway Timeout (HTTP 504)", refill.GitHubGatewayTimeout),
        ("HTTP/2.0 422 Unprocessable Entity", "gh: HTTP 422", RuntimeError),
        ("HTTP/2.0 200 OK", "gh: An error message mentioned HTTP 504", RuntimeError),
        ("", "gh: could not connect", RuntimeError),
    ],
)
def test_gh_distinguishes_a_gateway_timeout_from_an_http_rejection(
    monkeypatch: pytest.MonkeyPatch, status: str, stderr: str, expected: type[RuntimeError]
) -> None:
    stdout = f'{status}\nContent-Type: application/json\n\n{{"message":"failure"}}' if status else ""

    def run(command: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
        assert command == ["gh", "api", "graphql", "--include"]
        return subprocess.CompletedProcess(command, 1, stdout=stdout, stderr=stderr + "\n")

    monkeypatch.setattr(refill.subprocess, "run", run)
    with pytest.raises(expected) as raised:
        refill.gh("graphql", token="test")
    assert type(raised.value) is expected


def test_gh_reports_rate_limit_headers_and_the_wait_they_name(monkeypatch: pytest.MonkeyPatch) -> None:
    stdout = (
        "HTTP/2.0 403 Forbidden\nX-Ratelimit-Resource: graphql\nX-Ratelimit-Remaining: 0\nX-Ratelimit-Reset: 1060\n\n{}"
    )
    result = subprocess.CompletedProcess(["gh"], 1, stdout=stdout, stderr="gh: API rate limit already exceeded\n")
    monkeypatch.setattr(refill.subprocess, "run", lambda *args, **kwargs: result)
    monkeypatch.setattr(refill.time, "time", lambda: 1000.0)
    with pytest.raises(
        refill.GitHubRateLimited, match=r"x-ratelimit-resource: graphql, x-ratelimit-remaining: 0"
    ) as raised:
        refill.gh("graphql", token="test")
    assert raised.value.wait == 60


def test_gh_waits_a_minute_for_a_secondary_limit_that_names_no_wait(monkeypatch: pytest.MonkeyPatch) -> None:
    bodies = {
        "HTTP/2.0 403 Forbidden\nX-Ratelimit-Remaining: 3909\n\n": '{"message":"secondary rate limit"}',
        "HTTP/2.0 429 Too Many Requests\n\n": "{}",
        "HTTP/2.0 200 OK\nX-Ratelimit-Remaining: 3909\n\n": '{"errors":[{"type":"RATE_LIMITED"}]}',
    }
    for head, body in bodies.items():
        result = subprocess.CompletedProcess(["gh"], 1, stdout=head + body, stderr="gh: refused\n")
        monkeypatch.setattr(refill.subprocess, "run", lambda *args, result=result, **kwargs: result)
        with pytest.raises(refill.GitHubRateLimited) as raised:
            refill.gh("graphql", token="test")
        assert raised.value.wait == 60


def test_gh_waits_out_a_graphql_rate_limit_sent_as_http_200(monkeypatch: pytest.MonkeyPatch) -> None:
    body = '{"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded"}]}'
    stdout = f"HTTP/2.0 200 OK\nX-Ratelimit-Remaining: 0\nX-Ratelimit-Reset: 1060\n\n{body}"
    result = subprocess.CompletedProcess(["gh"], 1, stdout=stdout, stderr="")
    monkeypatch.setattr(refill.subprocess, "run", lambda *args, **kwargs: result)
    monkeypatch.setattr(refill.time, "time", lambda: 1000.0)
    with pytest.raises(refill.GitHubRateLimited) as raised:
        refill.gh("graphql", token="test")
    assert raised.value.wait == 60


def test_gh_keeps_a_successful_200_that_spent_the_last_request(monkeypatch: pytest.MonkeyPatch) -> None:
    stdout = 'HTTP/2.0 200 OK\nX-Ratelimit-Remaining: 0\nX-Ratelimit-Reset: 1060\n\n{"data":{"commit":1}}'
    result = subprocess.CompletedProcess(["gh"], 0, stdout=stdout, stderr="")
    monkeypatch.setattr(refill.subprocess, "run", lambda *args, **kwargs: result)
    assert refill.gh("graphql", token="test") == {"data": {"commit": 1}}


def test_gh_names_the_headers_of_a_200_error_that_is_not_a_rate_limit(monkeypatch: pytest.MonkeyPatch) -> None:
    stdout = 'HTTP/2.0 200 OK\nX-Ratelimit-Remaining: 0\nX-Ratelimit-Reset: 1060\n\n{"errors":[{"type":"NOT_FOUND"}]}'
    result = subprocess.CompletedProcess(["gh"], 1, stdout=stdout, stderr="gh: not found\n")
    monkeypatch.setattr(refill.subprocess, "run", lambda *args, **kwargs: result)
    with pytest.raises(RuntimeError) as raised:
        refill.gh("graphql", token="test")
    assert not isinstance(raised.value, refill.GitHubRateLimited)


def test_gh_names_the_headers_of_a_403_that_is_not_a_rate_limit(monkeypatch: pytest.MonkeyPatch) -> None:
    stdout = "HTTP/2.0 403 Forbidden\nX-Ratelimit-Remaining: 3909\n\n{}"
    result = subprocess.CompletedProcess(["gh"], 1, stdout=stdout, stderr="gh: refused\n")
    monkeypatch.setattr(refill.subprocess, "run", lambda *args, **kwargs: result)
    with pytest.raises(RuntimeError, match=r"x-ratelimit-remaining: 3909") as raised:
        refill.gh("graphql", token="test")
    assert not isinstance(raised.value, refill.GitHubRateLimited)


def test_commit_batch_waits_out_a_rate_limit_and_sends_the_same_commit_again(monkeypatch: pytest.MonkeyPatch) -> None:
    sent: list[Any] = []
    sleeps: list[float] = []

    def gh(*args: str, token: str, body: Any = None) -> Any:
        sent.append(body)
        if len(sent) == 1:
            raise refill.GitHubRateLimited("gh api graphql failed: rate limited", 30)
        return {"data": {"createCommitOnBranch": {"commit": {"oid": "c" * 40, "url": "u"}}}}

    monkeypatch.setattr(refill, "gh", gh)
    monkeypatch.setattr("time.sleep", sleeps.append)
    change = refill.TaskChange("mock-basket", {"cassette.json": Path(__file__)})
    made = refill.commit_batch(REPO, "7", "b", "a" * 40, "feat: x\n\nbody", [change], "t", "c")
    assert made == {"oid": "c" * 40, "url": "u"}
    assert sleeps == [31] and sent[0] == sent[1]


def test_gh_decodes_the_graphql_body_after_response_headers(monkeypatch: pytest.MonkeyPatch) -> None:
    result = subprocess.CompletedProcess(
        ["gh"], 0, stdout='HTTP/2.0 200 OK\nContent-Type: application/json\n\n{"data":{"commit":1}}', stderr=""
    )
    monkeypatch.setattr(refill.subprocess, "run", lambda *args, **kwargs: result)
    assert refill.gh("graphql", token="test") == {"data": {"commit": 1}}


def publish_split(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    refuse_commit: int | None = None,
    lose_response: int | None = None,
    wrong_blob: bool = False,
    lose_body: bool = False,
    pairs: bool = False,
    drop_file: bool = False,
    delayed_reads: int = 0,
    sleeps: list[float] | None = None,
    timeout_commit: int | None = None,
    mismatch: bool = False,
    cut_short: bool = False,
) -> tuple[int, list, str]:
    """`publish` of three cassettes, one task per commit (two with `pairs`), with GitHub refusing commit number
    `refuse_commit` and the gateway timing out on request number `timeout_commit` without applying it. The head has
    each cassette's first exchange, which the fill keeps, and a second the fill replaced."""
    tasks = ["mock-basket", "mock-swatch", "mock-sign-in"]
    artifact, sha = tmp_path / "refill-result", "a" * 40
    shard = artifact / "refill-result-0"
    shard.mkdir(parents=True)
    heads = {}
    for task in tasks:
        write_cassette(shard, task, 200, 200, 200)
        heads[task] = cassette_files(write_cassette(tmp_path / "head", task, 200, 201))
    report = {"tasks": [entry(task, recorded_cost_usd=0.1) for task in tasks]}
    (shard / "result.json").write_text(json.dumps({"report": report, "exit_code": 0}))
    env = {"REPO": REPO, "PR": "7", "SHA": sha, "GH_TOKEN": "t", "COMMIT_TOKEN": "c", "REFILL_TASKS": json.dumps(tasks)}
    if cut_short:
        # The shard was cancelled after its three tasks: a fourth was asked for and never reached.
        tasks = [*tasks, "mock-never"]
        (shard / "result.json").write_text(json.dumps({"report": report, "exit_code": None}))
    env["REFILL_TASKS"] = json.dumps(tasks)
    env["REFILL_SHARDS"] = json.dumps([tasks])
    env |= {"REFILL_BUDGET": "1", "ARTIFACT_DIR": str(artifact), "RUN_URL": "u"}
    for name, value in (env | {"GITHUB_STEP_SUMMARY": str(tmp_path / "summary")}).items():
        monkeypatch.setenv(name, value)
    # Room for the largest task's change alone, so each commit takes one task.
    largest = max(
        refill.task_change(shard / task, {k: blob_oid(v) for k, v in heads[task].items()}).encoded_size()
        for task in tasks[:3]
    )
    monkeypatch.setattr(refill, "COMMIT_PAYLOAD_LIMIT", largest * (2 if pairs else 1))
    commits: list[dict[str, Any]] = []
    posted: list[str] = []
    head = sha
    if sleeps is not None:
        monkeypatch.setattr("time.sleep", sleeps.append)

    def gh(*args: str, token: str, body: Any = None) -> Any:
        nonlocal head, delayed_reads
        if args[0] == "graphql":
            commits.append(body["variables"]["input"])
            if len(commits) == refuse_commit:
                return {"errors": [{"message": "refused"}]}
            if len(commits) == timeout_commit:
                raise refill.GitHubGatewayTimeout("gh api graphql failed: gh: HTTP 504")
            head = str(len(commits)) * 40
            if len(commits) == lose_response:
                if mismatch:
                    raise RuntimeError(f'gh api graphql failed: Expected branch to point to "{head}" but it did not.')
                if lose_body:
                    return {"data": {"createCommitOnBranch": None}}
                raise refill.GitHubGatewayTimeout("gh api graphql failed: gh: HTTP 504")
            return {"data": {"createCommitOnBranch": {"commit": {"oid": head, "url": f"c/{head}"}}}}
        if args[0].endswith("/git/ref/heads/b"):
            visible = head
            if commits and len(commits) == lose_response and delayed_reads:
                delayed_reads -= 1
                visible = commits[-1]["expectedHeadOid"]
            return {"object": {"sha": visible}}
        if args[0].endswith("/pulls/7"):
            repo = {"full_name": REPO}
            # The pull request API lags the branch ref, so it keeps naming the commit the last batch was built on.
            visible = commits[-1]["expectedHeadOid"] if commits else head
            return {"state": "open", "head": {"sha": visible, "repo": repo, "ref": "b"}, "base": {"repo": repo}}
        if args[0] == f"repos/{REPO}/git/commits/{sha}":
            return {"tree": {"sha": "root"}}
        if "/git/trees/" in args[0]:
            return head_tree(args[0], heads)
        if args[0].endswith(f"/commits/{head}?per_page=100"):
            sent = commits[-1]
            files = [
                {
                    "filename": item["path"],
                    "sha": "0" * 40 if wrong_blob else blob_oid(base64.b64decode(item["contents"])),
                    "status": "modified",
                }
                for item in sent["fileChanges"]["additions"]
            ]
            files += [
                {"filename": item["path"], "sha": "0" * 40, "status": "removed"}
                for item in sent["fileChanges"]["deletions"]
            ]
            return [
                {
                    "commit": {
                        "message": sent["message"]["headline"] + "\n\n" + sent["message"]["body"],
                        "verification": {"verified": True},
                    },
                    "committer": {"login": "web-flow"},
                    "parents": [{"sha": sent["expectedHeadOid"]}],
                    "files": files[:-1] if drop_file else files,
                    "html_url": f"c/{head}",
                }
            ]
        if "/commits/" in args[0]:
            return {"commit": {"message": "fix: x"}}
        if body is not None:
            posted.append(body["body"])
            return {}
        return [[]]

    monkeypatch.setattr(refill, "gh", gh)
    return refill.publish(), commits, posted[-1]


def committed_tasks(commit: dict[str, Any]) -> list[str]:
    changes = commit["fileChanges"]
    return sorted(
        {
            Path(f["path"]).relative_to("bench/cassettes").parts[0]
            for f in [*changes["additions"], *changes["deletions"]]
        }
    )


def test_a_refill_commits_only_the_files_that_differ_from_the_head(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    code, commits, _ = publish_split(tmp_path, monkeypatch, pairs=True)
    assert code == 0
    filled = cassette_files(tmp_path / "refill-result" / "refill-result-0" / "mock-basket")
    head = cassette_files(tmp_path / "head" / "mock-basket")
    prefix = "bench/cassettes/mock-basket/"
    changes = commits[0]["fileChanges"]
    added = {f["path"].removeprefix(prefix): base64.b64decode(f["contents"]) for f in changes["additions"]}
    deleted = {f["path"].removeprefix(prefix) for f in changes["deletions"]}
    # The fill kept the head's first exchange, so it is not sent again; its new head and two new exchanges are, and
    # the exchange it replaced is deleted.
    assert {name: data for name, data in added.items() if not name.startswith("bench/")} == {
        name: data for name, data in filled.items() if head.get(name) != data
    }
    assert len([name for name in added if not name.startswith("bench/")]) == 3
    assert {name for name in deleted if not name.startswith("bench/")} == head.keys() - filled.keys()
    assert len(head.keys() - filled.keys()) == 1


def test_a_task_change_reuses_an_image_the_head_already_has(tmp_path: Path) -> None:
    head = cassette_files(write_cassette(tmp_path / "head", "mock-basket", 200, image=b"png"))
    filled = write_cassette(tmp_path / "fill", "mock-basket", 200, 200, image=b"png")
    change = refill.task_change(filled, {name: blob_oid(data) for name, data in head.items()})
    assert not any(name.startswith("images/") for name in change.files)
    assert sorted(name.partition("/")[0] for name in change.files) == ["cassette.json", "exchanges"]
    assert all(path is not None for path in change.files.values())


def test_a_refill_over_one_request_is_committed_as_a_chain_with_the_trailer_on_its_last_commit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    code, commits, comment = publish_split(tmp_path, monkeypatch, refuse_commit=None)
    assert code == 0
    assert [c["expectedHeadOid"] for c in commits] == ["a" * 40, "1" * 40, "2" * 40]
    assert [committed_tasks(c) for c in commits] == [["mock-basket"], ["mock-sign-in"], ["mock-swatch"]]
    trailers = [refill.refill_source(c["message"]["body"]) is not None for c in commits]
    assert trailers == [False, False, True]
    assert f"{refill.TRAILER}: {'a' * 40}" in commits[-1]["message"]["body"]
    assert all(oid[:12] in comment for oid in ("1" * 40, "2" * 40, "3" * 40))


def test_a_split_refill_stopped_partway_says_what_it_committed_and_leaves_the_rest_to_the_next_refill(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sleeps: list[float] = []
    code, commits, comment = publish_split(tmp_path, monkeypatch, refuse_commit=2, sleeps=sleeps)
    assert sleeps == []
    assert code == 1
    assert refill.refill_source(commits[0]["message"]["body"]) is None
    assert "Committed [111111111111]" in comment and "refused" in comment
    assert "Nothing was committed" not in comment


def test_a_batch_that_times_out_unapplied_is_split_with_the_trailer_on_the_final_commit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sleeps: list[float] = []
    code, commits, comment = publish_split(tmp_path, monkeypatch, pairs=True, timeout_commit=1, sleeps=sleeps)
    assert code == 0
    assert [c["expectedHeadOid"] for c in commits] == ["a" * 40, "a" * 40, "2" * 40, "3" * 40]
    assert [len(committed_tasks(c)) for c in commits] == [2, 1, 1, 1]
    assert [refill.refill_source(c["message"]["body"]) is not None for c in commits] == [False, False, False, True]
    assert all(oid[:12] in comment for oid in ("2" * 40, "3" * 40, "4" * 40))


def test_a_single_task_that_times_out_unapplied_still_fails(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    code, commits, comment = publish_split(tmp_path, monkeypatch, timeout_commit=1, sleeps=[])
    assert code == 1
    assert len(commits) == 1
    assert "No batch was confirmed" in comment


@pytest.mark.parametrize("lose_body", [False, True])
def test_a_committed_batch_whose_response_was_lost_is_reported_and_followed_by_the_remaining_batches(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, lose_body: bool
) -> None:
    code, commits, comment = publish_split(tmp_path, monkeypatch, lose_response=1, lose_body=lose_body)
    assert code == 0
    assert [c["expectedHeadOid"] for c in commits] == ["a" * 40, "1" * 40, "2" * 40]
    assert all(oid[:12] in comment for oid in ("1" * 40, "2" * 40, "3" * 40))


def test_a_commit_that_landed_but_answered_with_a_head_mismatch_is_recovered_from_the_branch_ref(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    code, commits, comment = publish_split(tmp_path, monkeypatch, lose_response=1, mismatch=True)
    assert code == 0
    assert [batch["expectedHeadOid"] for batch in commits] == ["a" * 40, "1" * 40, "2" * 40]
    assert "[111111111111]" in comment


@pytest.mark.parametrize(("delayed_reads", "success"), [(1, True), (2, True), (3, False)])
def test_a_gateway_timeout_waits_for_the_commit_to_become_visible(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, delayed_reads: int, success: bool
) -> None:
    sleeps: list[float] = []
    code, commits, comment = publish_split(
        tmp_path, monkeypatch, lose_response=1, delayed_reads=delayed_reads, sleeps=sleeps
    )
    assert sleeps == [60] * min(delayed_reads, 2)
    if success:
        assert code == 0
        assert [batch["expectedHeadOid"] for batch in commits] == ["a" * 40, "1" * 40, "2" * 40]
        assert "[111111111111]" in comment
    else:
        assert code == 1
        assert len(commits) == 1
        assert "No batch was confirmed" in comment


def test_a_lost_response_is_not_recovered_from_a_commit_missing_a_file_of_the_batch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    code, commits, comment = publish_split(tmp_path, monkeypatch, lose_response=1, drop_file=True)
    assert code == 1
    assert len(commits) == 1
    assert "GitHub's commit result could not be verified" in comment


def test_a_moved_branch_with_another_blob_is_not_treated_as_the_expected_batch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sleeps: list[float] = []
    code, commits, comment = publish_split(tmp_path, monkeypatch, lose_response=1, wrong_blob=True, sleeps=sleeps)
    assert sleeps == []
    assert code == 1
    assert len(commits) == 1
    assert "GitHub's commit result could not be verified" in comment
    assert "[111111111111]" not in comment


@pytest.mark.parametrize(
    ("retry", "unrelated", "head_replay", "unchanged"),
    [
        (True, False, None, False),
        (False, False, None, False),
        (True, True, None, False),
        (True, False, "cancelled", False),
        (True, False, "success", False),
        (True, False, None, True),
    ],
)
def test_manual_retry_only_reuses_ci_after_verified_cassette_commits(
    monkeypatch: pytest.MonkeyPatch, retry: bool, unrelated: bool, head_replay: str | None, unchanged: bool
) -> None:
    head = "b" * 40
    monkeypatch.setenv("REPO", REPO)
    monkeypatch.setenv("GH_TOKEN", "t")
    monkeypatch.setenv("INPUT_PR", "7")
    monkeypatch.setenv("RETRY", str(retry).lower())
    outputs = {}
    data = json.dumps({"cassette": CASSETTE_VERSION, "task": "mock-basket", "exchanges": []}).encode()
    blob = blob_oid(data)

    def gh(*args: str, token: str, body: Any = None) -> Any:
        route = args[0]
        if route.endswith("/git/ref/heads/b"):
            return {"object": {"sha": head}}
        if route.endswith("/pulls/7"):
            repo = {"full_name": REPO}
            return {"state": "open", "head": {"sha": head, "repo": repo, "ref": "b"}, "base": {"repo": repo}}
        if "/actions/workflows/" in route:
            if f"head_sha={SHA}" in route:
                return [{"workflow_runs": [{"id": 7}]}]
            return [{"workflow_runs": [{"id": 8}] if head_replay else []}]
        if "/actions/runs/8/jobs" in route:
            return [{"jobs": [{"name": "replay", "conclusion": head_replay}]}]
        if "/actions/runs/7/jobs" in route:
            return [{"jobs": [{"name": "replay", "conclusion": "failure"}]}]
        if "/actions/runs/7/artifacts" in route:
            return {"artifacts": [{"name": "replay-misses", "expired": False}]}
        if route.endswith(f"/git/blobs/{blob}"):
            return {"encoding": "base64", "content": base64.encodebytes(data).decode()}
        commit = {"message": f"{refill.REFILL_SUBJECT}mock-basket", "verification": {"verified": True}}
        if route.endswith(f"/commits/{head}"):
            return {"commit": commit}
        if route.endswith(f"/commits/{head}?per_page=100"):
            files = (
                []
                if unchanged
                else [{"filename": "bench/cassettes/mock-basket/cassette.json", "status": "modified", "sha": blob}]
            )
            if unrelated:
                files.append({"filename": "unrelated.py", "status": "modified"})
            return [{"commit": commit, "committer": {"login": "web-flow"}, "parents": [{"sha": SHA}], "files": files}]
        assert route.endswith("/issues/7/comments?per_page=100"), route
        return [
            [
                {
                    "user": {"login": refill.BOT},
                    "body": f"{refill.MARKER}\n<!-- cassette-refill-attempted: {SHA} -->",
                }
            ]
        ]

    def output(**values: str) -> None:
        outputs.update(values)

    monkeypatch.setattr(refill, "gh", gh)
    monkeypatch.setattr(refill, "output", output)
    if not retry or unrelated or unchanged:
        # A refill commit changes every task it names, so one that changed nothing is no refill.
        with pytest.raises(SystemExit, match="no finished CI"):
            refill.resolve()
    else:
        assert refill.resolve() == 0
        expected = (
            {"run_id": "", "covered": "[]"}
            if head_replay == "success"
            else {"run_id": "7", "covered": '["mock-basket"]'}
        )
        assert outputs == {"pr": "7", "sha": head, **expected}


@pytest.mark.parametrize("middle_run", [None, ""])
def test_a_partial_retry_stops_at_an_ancestor_with_a_passing_replay(
    monkeypatch: pytest.MonkeyPatch, middle_run: str | None
) -> None:
    head, middle = "b" * 40, "c" * 40
    history = {head: (middle, "mock-basket"), middle: (SHA, "mock-swatch")}
    checked = []

    def read_commit(repo: str, sha: str, token: str) -> dict[str, Any]:
        parent, task = history[sha]
        return {
            "commit": {"message": f"{refill.REFILL_SUBJECT}{task}", "verification": {"verified": True}},
            "committer": {"login": "web-flow"},
            "parents": [{"sha": parent}],
            "files": [{"filename": f"bench/cassettes/{task}/cassette.json", "status": "modified", "sha": "d" * 40}],
        }

    def replay_ci(repo: str, sha: str, token: str) -> str | None:
        checked.append(sha)
        return middle_run if sha == middle else "7"

    monkeypatch.setattr(refill, "pull_facts", lambda *args: (pull(head_sha=head), "b"))
    monkeypatch.setattr(refill, "find_comment", lambda *args: {"body": f"<!-- cassette-refill-attempted: {SHA} -->"})
    monkeypatch.setattr(refill, "read_commit", read_commit)
    monkeypatch.setattr(refill, "replay_ci", replay_ci)
    monkeypatch.setattr(refill, "verify_refill_blobs", lambda *args: None)
    resolved = refill.retry_from_partial(REPO, "7", head, "t")
    if middle_run is None:
        assert resolved == ("7", {"mock-basket", "mock-swatch"})
        assert checked == [middle, SHA]
    else:
        assert resolved == ("", set())
        assert checked == [middle]


@pytest.mark.parametrize(
    ("name", "data", "error"),
    [
        ("cassette.json", json.dumps({"cassette": CASSETTE_VERSION, "task": "another-task", "exchanges": []}), "head"),
        (f"exchanges/{'0' * 64}.json", "{}", "sha256"),
        (f"images/{'0' * 64}.png", "png", "sha256"),
        ("notes.txt", "x", "not a cassette file"),
    ],
)
def test_each_changed_file_of_a_covered_task_is_checked_as_its_kind(
    monkeypatch: pytest.MonkeyPatch, name: str, data: str, error: str
) -> None:
    sha = blob_oid(data.encode())
    seen = []

    def gh(*args: str, token: str, body: Any = None) -> Any:
        seen.append(args)
        return {"encoding": "base64", "content": base64.encodebytes(data.encode()).decode()}

    monkeypatch.setattr(refill, "gh", gh)
    with pytest.raises(ValueError, match=error):
        refill.verify_refill_blobs(REPO, {"mock-basket": {name: sha, "exchanges/gone.json": None}}, "t")
    assert seen == [(f"repos/{REPO}/git/blobs/{sha}",)]  # only the changed file, and nothing for a removed one


def test_a_covered_task_file_that_is_not_the_blob_the_commit_names_is_refused(monkeypatch: pytest.MonkeyPatch) -> None:
    content = base64.encodebytes(b"png").decode()
    monkeypatch.setattr(refill, "gh", lambda *args, **kwargs: {"encoding": "base64", "content": content})
    with pytest.raises(ValueError, match="does not match the commit"):
        refill.verify_refill_blobs(REPO, {"mock-basket": {"images/x.png": "0" * 40}}, "t")


def test_a_refill_commit_names_each_task_by_its_changed_files() -> None:
    commit = {
        "commit": {"message": f"{refill.REFILL_SUBJECT}mock-basket", "verification": {"verified": True}},
        "committer": {"login": "web-flow"},
        "parents": [{"sha": SHA}],
        "files": [
            {"filename": "bench/cassettes/mock-basket/cassette.json", "status": "modified", "sha": "1" * 40},
            {"filename": f"bench/cassettes/mock-basket/images/{'b' * 64}.png", "status": "removed", "sha": "2" * 40},
            {
                "filename": f"bench/cassettes/mock-basket/exchanges/{'c' * 64}.json",
                "previous_filename": f"bench/cassettes/mock-basket/exchanges/{'d' * 64}.json",
                "status": "renamed",
                "sha": "3" * 40,
            },
        ],
    }
    assert refill.refill_commit_tasks(commit) == {
        "mock-basket": {
            "cassette.json": "1" * 40,
            f"images/{'b' * 64}.png": None,
            f"exchanges/{'c' * 64}.json": "3" * 40,
            f"exchanges/{'d' * 64}.json": None,
        }
    }
    for outside in ("bench/cassettes/mock-swatch/cassette.json", "bench/cassettes/mock-basket/notes.txt"):
        stray = {"filename": outside, "status": "added", "sha": "4" * 40}
        assert refill.refill_commit_tasks({**commit, "files": [*commit["files"], stray]}) == {}


def test_missing_branch_facts_report_a_read_error(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(refill, "gh", lambda *args, **kwargs: {"head": None})
    with pytest.raises(ValueError, match="incomplete pull request facts"):
        refill.pull_facts(REPO, "7", "t")


def test_a_commit_file_list_at_the_rest_limit_cannot_verify_lineage(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(refill, "COMMIT_DIFF_FILE_LIMIT", 3)
    monkeypatch.setattr(refill, "gh", lambda *args, **kwargs: [{"files": [{}, {}]}, {"files": [{}]}])
    with pytest.raises(ValueError, match="prevents verifying all the changed files"):
        refill.read_commit(REPO, SHA, "t")


def test_batches_keep_each_task_whole_and_below_the_commit_diff_file_limit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(refill, "COMMIT_DIFF_FILE_LIMIT", 4)
    (tmp_path / "x").write_bytes(b"x")
    changes = [
        refill.TaskChange("mock-basket", {"cassette.json": tmp_path / "x", "images/a.png": None}),
        refill.TaskChange("mock-swatch", {"cassette.json": tmp_path / "x"}),
        refill.TaskChange("mock-sign-in", {"cassette.json": tmp_path / "x"}),
    ]
    assert refill.commit_batches(changes, 100) == [changes[:2], changes[2:]]


def test_a_task_over_a_limit_on_its_own_is_refused_by_name(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    (tmp_path / "x").write_bytes(b"x" * 300)
    with pytest.raises(ValueError, match="mock-basket alone is over GitHub's request limit"):
        refill.commit_batches([refill.TaskChange("mock-basket", {"cassette.json": tmp_path / "x"})], limit=1000 // 10)
    monkeypatch.setattr(refill, "COMMIT_DIFF_FILE_LIMIT", 2)
    deletions = refill.TaskChange("mock-basket", {"images/a.png": None, "images/b.png": None})
    with pytest.raises(ValueError, match="mock-basket alone changes more files"):
        refill.commit_batches([deletions], limit=100)


# A refill that cannot finish in one job keeps what it filled (#1786)


@pytest.mark.parametrize(
    ("count", "sizes"),
    [(0, []), (1, [1]), (8, [8]), (9, [4, 5]), (47, [7, 8, 8, 8, 8, 8]), (64, [8] * 8)],
)
def test_the_missed_tasks_are_split_into_the_fewest_even_shards(count: int, sizes: list[int]) -> None:
    tasks = [f"task-{n:02}" for n in range(count)]
    shards = refill.split_shards(tasks)
    assert [len(shard) for shard in shards] == sizes
    assert [task for shard in shards for task in shard] == tasks


def test_a_shard_fits_the_fill_job_at_three_times_the_slowest_pace_seen() -> None:
    """70 seconds a task is the pace of #1786's run; the shard size is what keeps a growing suite inside the job."""
    timeout = workflow()["jobs"]["fill"]["timeout-minutes"] * 60
    assert timeout > refill.SHARD_TASKS * 70 * 3


def test_the_fill_job_is_a_matrix_over_the_plans_shards_that_keeps_the_others_when_one_fails() -> None:
    jobs = workflow()["jobs"]
    strategy = jobs["fill"]["strategy"]
    assert strategy["fail-fast"] is False and "fromJSON(needs.plan.outputs.shard_ids)" in strategy["matrix"]["shard"]
    # A head branched before the shards runs its own script, which reads its tasks and budget from these two alone.
    run = next(step for step in jobs["fill"]["steps"] if "cassette_refill.py fill" in str(step.get("run", "")))
    assert run["env"]["REFILL_TASKS"] == "${{ toJSON(fromJSON(needs.plan.outputs.shards)[matrix.shard]) }}"
    assert run["env"]["REFILL_BUDGET"] == "${{ fromJSON(needs.plan.outputs.budgets)[matrix.shard] }}"
    upload = next(step for step in jobs["fill"]["steps"] if str(step.get("uses", "")).startswith("actions/upload"))
    assert upload["with"]["name"] == "refill-result-${{ matrix.shard }}" and upload["if"] == "always()"
    download = next(
        step for step in jobs["publish"]["steps"] if str(step.get("uses", "")).startswith("actions/download")
    )
    assert download["with"]["pattern"] == "refill-result-*" and "merge-multiple" not in download["with"]


def test_a_task_that_passed_is_committable_when_another_was_rejected_or_never_reached() -> None:
    result = verdict(
        entry(),
        entry("login-wall", misses=[{"purpose": "p"}]),
        tasks=("mock-basket", "login-wall", "contact-form"),
        code=1,
    )
    assert not result.accepted and result.committable == ("mock-basket",)
    assert result.unreached == ("contact-form",)


def test_nothing_is_committable_when_the_fill_is_wrong_as_a_whole() -> None:
    over = verdict(entry(recorded_cost_usd=1.5), entry("contact-form"), tasks=("mock-basket", "contact-form"))
    assert over.committable == ()


def test_shards_merge_into_one_report_and_a_shard_with_no_result_makes_the_exit_nonzero(tmp_path: Path) -> None:
    for index, task in enumerate(["mock-basket", "mock-swatch"]):
        (tmp_path / f"refill-result-{index}").mkdir()
        done = {"exit_code": 0, "report": {"tasks": [entry(task)]}}
        (tmp_path / f"refill-result-{index}" / "result.json").write_text(json.dumps(done))
    shards, tasks = [["mock-basket"], ["mock-swatch"], ["contact-form"]], ["mock-basket", "mock-swatch", "contact-form"]
    report, code = refill.merge_shards(tmp_path, shards, tasks)
    assert report is not None and [e["task"] for e in report["tasks"]] == ["mock-basket", "mock-swatch"]
    assert code == 1
    assert refill.merge_shards(tmp_path / "none", shards, tasks) == (None, 1)


def test_a_shard_cannot_report_a_task_another_shard_was_given(tmp_path: Path) -> None:
    (tmp_path / "refill-result-0").mkdir()
    lie = {"exit_code": 0, "report": {"tasks": [entry("mock-basket"), entry("mock-swatch")]}}
    (tmp_path / "refill-result-0" / "result.json").write_text(json.dumps(lie))
    report, _ = refill.merge_shards(tmp_path, [["mock-basket"], ["mock-swatch"]], ["mock-basket", "mock-swatch"])
    assert report is not None and [e["task"] for e in report["tasks"]] == ["mock-basket"]


def test_a_fill_cut_short_commits_what_it_finished_and_leaves_the_head_for_the_next_refill(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    code, commits, comment = publish_split(tmp_path, monkeypatch, cut_short=True)
    assert code == 0
    assert sorted(task for c in commits for task in committed_tasks(c)) == [
        "mock-basket",
        "mock-sign-in",
        "mock-swatch",
    ]
    # No commit ends the refill, so the new head's CI refills `mock-never`.
    assert not any(refill.refill_source(c["message"]["body"]) for c in commits)
    assert "Left unfilled: mock-never" in comment and "never reached mock-never" in comment


def test_a_fill_that_kept_nothing_does_not_mark_the_head_as_tried(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sha = "a" * 40
    old = "b" * 40
    shards = [["mock-basket"]]
    env = {"REPO": REPO, "PR": "7", "SHA": sha, "GH_TOKEN": "t", "COMMIT_TOKEN": "c", "REFILL_BUDGET": "1"}
    env |= {"REFILL_TASKS": json.dumps(shards[0]), "REFILL_SHARDS": json.dumps(shards), "RUN_URL": "u"}
    env |= {"ARTIFACT_DIR": str(tmp_path), "GITHUB_STEP_SUMMARY": str(tmp_path / "summary")}
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    shard = tmp_path / "refill-result-0"
    shard.mkdir()
    (shard / "result.json").write_text(json.dumps({"exit_code": None, "report": {"tasks": []}}))
    posted: list[str] = []
    existing = {
        "id": 1,
        "body": f"{refill.MARKER}\n<!-- cassette-refill-attempted: {old},{sha} -->",
        "user": {"login": refill.BOT},
    }

    def gh(*args: str, token: str, body: Any = None) -> Any:
        if body is not None:
            posted.append(body["body"])
            return {}
        return [[existing]]

    monkeypatch.setattr(refill, "gh", gh)
    assert refill.publish() == 1
    assert refill.attempted_shas(posted[-1]) == [old]
    assert "this head is not marked as tried" in posted[-1]


def test_a_task_the_judge_rejected_still_marks_the_head_as_tried(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sha = "a" * 40
    env = {"REPO": REPO, "PR": "7", "SHA": sha, "GH_TOKEN": "t", "COMMIT_TOKEN": "c", "REFILL_BUDGET": "1"}
    env |= {"REFILL_TASKS": '["mock-basket"]', "REFILL_SHARDS": '[["mock-basket"]]', "RUN_URL": "u"}
    env |= {"ARTIFACT_DIR": str(tmp_path), "GITHUB_STEP_SUMMARY": str(tmp_path / "summary")}
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    (tmp_path / "refill-result-0").mkdir()
    failed = {"exit_code": 0, "report": {"tasks": [entry(misses=[{"purpose": "p"}])]}}
    (tmp_path / "refill-result-0" / "result.json").write_text(json.dumps(failed))
    posted: list[str] = []

    def gh(*args: str, token: str, body: Any = None) -> Any:
        if body is not None:
            posted.append(body["body"])
            return {}
        return [[]]

    monkeypatch.setattr(refill, "gh", gh)
    assert refill.publish() == 1
    assert refill.attempted_shas(posted[-1]) == [sha]


def test_a_result_cancelled_mid_write_is_missing_and_the_healthy_shards_still_count(tmp_path: Path) -> None:
    for index, text in enumerate(
        [json.dumps({"exit_code": 0, "report": {"tasks": [entry("mock-basket")]}}), '{"exit_c']
    ):
        (tmp_path / f"refill-result-{index}").mkdir()
        (tmp_path / f"refill-result-{index}" / "result.json").write_text(text)
    report, code = refill.merge_shards(tmp_path, [["mock-basket"], ["mock-swatch"]], ["mock-basket", "mock-swatch"])
    assert report is not None and [e["task"] for e in report["tasks"]] == ["mock-basket"] and code == 1


def test_save_result_replaces_the_file_whole(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(refill, "OUT", tmp_path / "out")
    monkeypatch.setattr(refill, "WORK", tmp_path / "work")
    (tmp_path / "out").mkdir()
    (tmp_path / "work").mkdir()
    refill.save_result(None, {"tasks": []})
    writes: list[str] = []
    real = Path.write_text

    def spy(self: Path, data: str, *args: Any, **kwargs: Any) -> int:
        writes.append(self.name)
        return real(self, data, *args, **kwargs)

    monkeypatch.setattr(Path, "write_text", spy)
    refill.save_result(0, {"tasks": []})
    assert "result.json" not in writes
    assert json.loads((tmp_path / "out" / "result.json").read_text())["exit_code"] == 0


def test_a_fill_that_paid_but_reached_nothing_in_one_shard_still_marks_the_head_as_tried(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sha = "a" * 40
    shards = [["mock-basket"], ["mock-swatch"]]
    env = {"REPO": REPO, "PR": "7", "SHA": sha, "GH_TOKEN": "t", "REFILL_BUDGET": "1", "RUN_URL": "u"}
    env |= {"REFILL_TASKS": json.dumps(["mock-basket", "mock-swatch"]), "REFILL_SHARDS": json.dumps(shards)}
    env |= {"ARTIFACT_DIR": str(tmp_path), "GITHUB_STEP_SUMMARY": str(tmp_path / "summary")}
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    for index, result in enumerate(
        [{"exit_code": 0, "report": {"tasks": [entry()]}}, {"exit_code": None, "report": None}]
    ):
        (tmp_path / f"refill-result-{index}").mkdir()
        (tmp_path / f"refill-result-{index}" / "result.json").write_text(json.dumps(result))
        if index == 0:
            write_cassette(tmp_path / "refill-result-0", "mock-basket", 200)
    posted: list[str] = []

    def gh(*args: str, token: str, body: Any = None) -> Any:
        if body is not None:
            posted.append(body["body"])
            return {}
        return [[]]

    monkeypatch.setattr(refill, "gh", gh)
    refill.publish()  # no COMMIT_TOKEN: the commit stops, after money was spent
    assert refill.attempted_shas(posted[-1]) == [sha]
