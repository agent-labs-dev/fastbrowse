"""Publication refuses incomplete or mismatched evidence before owner approval."""

import copy
import hashlib
import json
from pathlib import Path

import pytest
from pydantic import ValidationError

from fastbrowse.evals import benchmarks
from fastbrowse.evals.benchmarks import SCHEMA, Candidate, Row, check_catalog, regressions
from fastbrowse.evals.status import TIMING_BASIS

CATALOG = Path(__file__).parents[1] / "src/fastbrowse/evals/benchmark-catalog.json"


def excluded(tasks: list[dict], ids: list[str], arms: list[str]) -> list[dict]:
    """The catalog's exclusions of `arms` among `ids`, as a candidate group lists them."""
    return [
        {"arm": arm, "task": t["id"], **t["excluded"][arm]}
        for arm in sorted(arms)
        for t in sorted(tasks, key=lambda t: t["id"])
        if t["id"] in ids and arm not in t["arms"]
    ]


@pytest.fixture
def candidate() -> dict:
    raw = CATALOG.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    catalog = json.loads(raw)
    tasks = [task for suite in catalog["suites"].values() for task in suite]
    hosted = {t["id"] for t in tasks if "browser-use" in t["arms"]}
    groups = []
    for name, metric, arms, ids, repeats in (
        (
            "internal-hosted",
            "task-success",
            ["fastbrowse", "browser-use"],
            sorted(t["id"] for t in tasks if "fastbrowse" in t["arms"]),
            3,
        ),
        (
            "internal-ultrafast",
            "task-success",
            ["fastbrowse-pool", "browser-use-ultrafast"],
            sorted(t["id"] for t in tasks if "browser-use-ultrafast" in t["arms"]),
            3,
        ),
        ("bu-bench", "weighted-rubric", ["fastbrowse"], [f"bu-{i}" for i in range(200)], 1),
        ("online-mind2web", "full-task-success", ["fastbrowse"], [f"mind-{i}" for i in range(300)], 1),
    ):
        groups.append(
            {
                "id": name,
                "agent_sha": "a" * 40,
                "runner_sha": "b" * 40,
                "metric": metric,
                "source_sha256": digest,
                "task_ids": ids,
                "repeats": repeats,
                "limits": ["Matched recorded limits"],
                "rows": [
                    {
                        "task": task,
                        "repeat": repeat,
                        "arm": arm,
                        "status": "complete",
                        "completed": True,
                        "score": 1.0,
                        "seconds": 10.0,
                        "dollars": 0.01,
                        "physical_runs": 1,
                        "llm_calls": 10,
                        "timing_basis": TIMING_BASIS,
                    }
                    for task in ids
                    for repeat in range(repeats)
                    for arm in arms
                    if arm != "browser-use" or task in hosted
                ],
                **({"excluded": excluded(tasks, ids, ["browser-use"])} if name == "internal-hosted" else {}),
            }
        )
    return {
        "schema_version": SCHEMA,
        "campaign_id": "test-campaign",
        "agent_sha": "a" * 40,
        "runner_sha": "b" * 40,
        "catalog_sha256": digest,
        "catalog_sha": "c" * 40,
        "fixture": {"head_sha": "a" * 40, "run_id": 123, "passed": 108, "total": 108},
        "langfuse_verified": True,
        "groups": groups,
    }


def _before_catalog_commit(candidate: dict) -> dict:
    """`candidate` as a schema older than `CATALOG_COMMIT_SCHEMA` holds it: without `catalog_sha`, and so without
    the `kind` of its excluded tasks."""
    return {**{k: v for k, v in candidate.items() if k != "catalog_sha"}, "groups": _before_kinds(candidate["groups"])}


def _before_kinds(groups: list[dict]) -> list[dict]:
    """`groups` as a schema older than `EXCLUSION_KIND_SCHEMA` holds them: excluded tasks without their `kind`."""
    return [
        {**g, "excluded": [{k: v for k, v in e.items() if k != "kind"} for e in g["excluded"]]}
        if "excluded" in g
        else g
        for g in groups
    ]


def test_complete_candidate_matches_the_catalog(candidate):
    check_catalog(Candidate.model_validate(candidate), CATALOG)


def test_official_suite_can_publish_without_new_comparator_runs(candidate):
    candidate.update(groups=[candidate["groups"][2]])
    check_catalog(Candidate.model_validate(candidate), CATALOG)


def test_internal_fastbrowse_group_covers_the_full_catalog_without_comparators(candidate):
    raw = CATALOG.read_bytes()
    catalog = json.loads(raw)
    tasks = [task for suite in catalog["suites"].values() for task in suite]
    ids = sorted(task["id"] for task in tasks if "fastbrowse" in task["arms"])
    group = {
        "id": "internal-fastbrowse",
        "agent_sha": "a" * 40,
        "runner_sha": "b" * 40,
        "metric": "task-success",
        "source_sha256": hashlib.sha256(raw).hexdigest(),
        "task_ids": ids,
        "repeats": 3,
        "limits": ["Matched recorded limits"],
        "rows": [
            {
                "task": task,
                "repeat": repeat,
                "arm": "fastbrowse",
                "status": "complete",
                "completed": True,
                "score": 1.0,
                "seconds": 10.0,
                "dollars": 0.01,
                "physical_runs": 1,
            }
            for task in ids
            for repeat in range(3)
        ],
    }
    candidate.pop("catalog_sha")
    candidate.update(schema_version=3, groups=[group])
    check_catalog(Candidate.model_validate(candidate), CATALOG)


def test_internal_fastbrowse_group_rejects_a_missing_catalog_slot(candidate):
    raw = CATALOG.read_bytes()
    catalog = json.loads(raw)
    ids = sorted(task["id"] for suite in catalog["suites"].values() for task in suite if "fastbrowse" in task["arms"])
    group = {
        "id": "internal-fastbrowse",
        "agent_sha": "a" * 40,
        "runner_sha": "b" * 40,
        "metric": "task-success",
        "source_sha256": hashlib.sha256(raw).hexdigest(),
        "task_ids": ids[:-1],
        "repeats": 3,
        "limits": ["Matched recorded limits"],
        "rows": [],
    }
    candidate.pop("catalog_sha")
    candidate.update(schema_version=3, groups=[group])
    with pytest.raises(ValidationError):
        Candidate.model_validate(candidate)


def test_figures_approved_before_a_task_was_retired_still_read() -> None:
    """The published baseline ran 54 tasks before stretch-wizard-correction was retired; the gate reads it back."""
    published = Candidate.model_validate_json((CATALOG.parents[3] / "docs/results/benchmarks.json").read_bytes())
    assert {len(g.task_ids) for g in published.groups if g.id == "internal-fastbrowse"} == {54}


def test_a_new_candidate_cannot_keep_a_retired_task(candidate):
    group = candidate["groups"][0]
    # In place of a current task, so the group keeps an approved count and only the catalog check can refuse it.
    dropped = group["task_ids"].pop()
    group["task_ids"].append("stretch-wizard-correction")
    group["rows"] = [r for r in group["rows"] if r["task"] != dropped]
    for repeat in range(3):
        for arm in ("fastbrowse", "browser-use"):
            group["rows"].append(
                {**group["rows"][0], "task": "stretch-wizard-correction", "repeat": repeat, "arm": arm}
            )
    with pytest.raises(ValueError, match="exact matched catalog"):
        check_catalog(Candidate.model_validate(candidate), CATALOG)


def test_copied_groups_cannot_be_attributed_to_a_new_build(candidate):
    candidate.update(agent_sha="c" * 40)
    candidate["fixture"]["head_sha"] = "c" * 40
    with pytest.raises(ValidationError, match="measured agent and runner"):
        Candidate.model_validate(candidate)


def test_independent_groups_require_explicit_provenance(candidate):
    del candidate["groups"][0]["agent_sha"]
    with pytest.raises(ValidationError, match="agent_sha"):
        Candidate.model_validate(candidate)


@pytest.mark.parametrize("groups", [[], [2, 2]])
def test_independent_publication_requires_unique_complete_groups(candidate, groups):
    candidate.update(groups=[candidate["groups"][i] for i in groups])
    with pytest.raises(ValidationError):
        Candidate.model_validate(candidate)


def test_published_groups_cannot_be_removed(candidate):
    before = Candidate.model_validate(candidate)
    candidate.update(groups=[candidate["groups"][2]])
    with pytest.raises(ValueError, match="cannot disappear"):
        regressions(Candidate.model_validate(candidate), before)


def test_new_complete_suite_can_be_added_to_an_approved_campaign(candidate):
    before = Candidate.model_validate({**candidate, "groups": [candidate["groups"][2]]})
    regressions(Candidate.model_validate(candidate), before)


def test_a_candidate_cannot_downgrade_the_schema(candidate):
    before = Candidate.model_validate(candidate)
    older = {**_before_catalog_commit(candidate), "schema_version": 4, "groups": [candidate["groups"][2]]}
    with pytest.raises(ValueError, match="cannot downgrade"):
        regressions(Candidate.model_validate(older), before)


@pytest.mark.parametrize(
    "change",
    [
        lambda c: c["groups"][0]["rows"].pop(),
        lambda c: c["groups"][0]["rows"].append(c["groups"][0]["rows"][0]),
        lambda c: c["groups"][0]["rows"][0].update(dollars=None),
        lambda c: c["groups"][0]["rows"][0].update(score=None),
        lambda c: c["groups"][0]["rows"][0].update(answer="private page content"),
        lambda c: c["groups"][0]["rows"][0].update(seconds=float("nan")),
        lambda c: c["groups"][0]["rows"][0].update(score=0.5),
        lambda c: c["fixture"].update(head_sha="c" * 40),
        lambda c: c["fixture"].update(passed=107),
        lambda c: c.update(langfuse_verified=False),
    ],
)
def test_incomplete_or_unsafe_candidate_is_refused(candidate, change):
    change(candidate)
    with pytest.raises(ValidationError):
        Candidate.model_validate(candidate)


def test_same_count_with_an_unmatched_catalog_task_is_refused(candidate):
    group = candidate["groups"][0]
    old = group["task_ids"][0]
    group["task_ids"][0] = "invented-task"
    for row in group["rows"]:
        if row["task"] == old:
            row["task"] = "invented-task"
    with pytest.raises(ValueError, match="exact matched catalog"):
        check_catalog(Candidate.model_validate(candidate), CATALOG)


@pytest.mark.parametrize(("field", "value"), [("score", 0.0), ("llm_calls", 40), ("dollars", 0.02)])
def test_matched_regressions_block_publication(candidate, field, value):
    before = Candidate.model_validate(copy.deepcopy(candidate))
    task = candidate["groups"][0]["task_ids"][0]
    for row in candidate["groups"][0]["rows"]:
        if row["task"] == task and row["arm"] == "fastbrowse":
            row[field] = value
    with pytest.raises(ValueError, match="regression"):
        regressions(Candidate.model_validate(candidate), before)


def test_more_jev_calls_are_not_a_regression(candidate):
    before = Candidate.model_validate(copy.deepcopy(candidate))
    for row in candidate["groups"][0]["rows"]:
        row["jev_calls"] = 400
    regressions(Candidate.model_validate(candidate), before)


@pytest.mark.parametrize(("count", "basis"), [(None, None), (None, "physical_requests"), (40, "physical_requests")])
def test_missing_or_different_call_counts_are_advisory(candidate, count, basis):
    before = Candidate.model_validate(copy.deepcopy(candidate))
    for group in candidate["groups"]:
        for row in group["rows"]:
            row["llm_calls"] = count
            if basis is not None:
                row["llm_calls_basis"] = basis
    regressions(Candidate.model_validate(candidate), before)


def _official(candidate: dict, repeats: int, failed: int = 0) -> Candidate:
    """The BU Bench group alone at this many repeats, with the last `failed` repeats of its first task unfinished."""
    group = copy.deepcopy(candidate["groups"][2])
    template = group["rows"][0]
    group["repeats"] = repeats
    group["rows"] = [{**template, "task": t, "repeat": r} for t in group["task_ids"] for r in range(repeats)]
    for row in group["rows"][repeats - failed : repeats]:
        row.update(status="stuck", completed=False)
    return Candidate.model_validate({**_before_catalog_commit(candidate), "schema_version": 5, "groups": [group]})


def test_official_completion_is_compared_as_a_rate_across_repeat_counts(candidate):
    # Two finishes out of three beat the baseline's one as a count, but are a lower rate than its one out of one.
    with pytest.raises(ValueError, match="completion regression"):
        regressions(_official(candidate, 3, failed=1), _official(candidate, 1))


def test_official_completion_is_not_penalised_for_fewer_repeats(candidate):
    regressions(_official(candidate, 1), _official(candidate, 3))


def test_changed_protocol_cannot_silently_skip_regressions(candidate):
    before = Candidate.model_validate(copy.deepcopy(candidate))
    candidate["groups"][0]["limits"] = ["Different limits"]
    with pytest.raises(ValueError, match="protocol changed"):
        regressions(Candidate.model_validate(candidate), before)


def _block(candidate: dict, index: int) -> dict:
    """Move one official row out of the score: the slot the site blocked on every retry."""
    group = candidate["groups"][2]
    row = group["rows"].pop(index)
    slot = {k: row[k] for k in ("task", "repeat", "arm", "seconds", "dollars")} | {"physical_runs": 6}
    group.setdefault("blocked", []).append(slot)
    return slot


def test_a_blocked_slot_fills_its_place_in_the_grid_and_counts_as_a_failure(candidate):
    baseline = Candidate.model_validate(copy.deepcopy(candidate))
    slot = _block(candidate, 0)
    published = Candidate.model_validate(candidate)
    assert [b.task for b in published.groups[2].blocked] == [slot["task"]]
    assert len(published.groups[2].rows) == 199
    # The site reads a legacy blocked slot as a failed attempt, so it cannot stand in for the pass it replaced.
    with pytest.raises(ValueError, match="source-score regression"):
        regressions(published, baseline)


def test_a_failed_row_matches_the_legacy_blocked_slot_it_replaces(candidate):
    """A baseline's blocked slot was a failed attempt, so the row a new candidate records for the same refusal, with
    its `failure`, is no regression on the repeats that graded."""
    group = candidate["groups"][0]
    index = next(i for i, r in enumerate(group["rows"]) if r["arm"] == "fastbrowse")
    row = group["rows"][index]
    failed = {
        **row,
        "status": "blocked",
        "completed": False,
        "score": 0.0,
        "failure": "blocked by the site's bot check",
    }
    legacy = copy.deepcopy(candidate)
    legacy["groups"][0]["rows"].pop(index)
    keys = ("task", "repeat", "arm", "seconds", "dollars")
    legacy["groups"][0]["blocked"] = [{k: row[k] for k in keys} | {"physical_runs": 1}]
    group["rows"][index] = failed
    regressions(Candidate.model_validate(candidate), Candidate.model_validate(legacy))


def test_a_slot_cannot_be_both_graded_and_blocked(candidate):
    group = candidate["groups"][2]
    _block(candidate, 0)
    group["rows"].append({**group["rows"][0], "task": group["blocked"][0]["task"]})
    group["rows"].pop(0)
    group["blocked"].append(dict(group["blocked"][0]))
    with pytest.raises(ValidationError, match="slot with several rows"):
        Candidate.model_validate(candidate)


def test_a_slot_mismatch_names_the_group_the_arm_and_the_slots(candidate):
    """A targeted rerun that leaves a task with no row said only "every scheduled slot must have exactly one measured
    row", so finding which of 146 slots was missing took a diff by hand (#1251)."""
    group = candidate["groups"][0]
    task = group["rows"][0]["task"]
    group["rows"] = [r for r in group["rows"] if not (r["arm"] == "fastbrowse" and r["task"] == task)]
    pattern = rf"internal-hosted/fastbrowse: 3 slots with no row \(first: {task} r0, {task} r1, {task} r2\)"
    with pytest.raises(ValidationError, match=pattern) as raised:
        Candidate.model_validate(candidate)
    assert f"1 task with no row in any repeat: {task}" in str(raised.value)


def test_a_duplicated_slot_is_named(candidate):
    group = candidate["groups"][0]
    row = next(r for r in group["rows"] if r["arm"] == "fastbrowse")
    group["rows"].append(dict(row))
    pattern = rf"internal-hosted/fastbrowse: 1 slot with several rows \(first: {row['task']} r{row['repeat']}\)"
    with pytest.raises(ValidationError, match=pattern):
        Candidate.model_validate(candidate)


def test_a_group_with_nothing_graded_cannot_publish(candidate):
    for _ in range(len(candidate["groups"][2]["rows"])):
        _block(candidate, 0)
    with pytest.raises(ValidationError, match="measures only"):
        Candidate.model_validate(candidate)


def test_a_group_with_nothing_blocked_keeps_its_bytes(candidate):
    dumped = Candidate.model_validate(candidate).model_dump(mode="json")
    assert not any("blocked" in group for group in dumped["groups"])
    _block(candidate, 0)
    assert "blocked" in Candidate.model_validate(candidate).model_dump(mode="json")["groups"][2]


def test_a_blocked_repeat_cannot_hide_a_regression_on_the_repeats_that_graded(candidate):
    baseline = Candidate.model_validate(copy.deepcopy(candidate))
    for row in candidate["groups"][2]["rows"][:2]:
        row["score"] = 0.0
    _block(candidate, 1)
    with pytest.raises(ValueError, match="source-score regression"):
        regressions(Candidate.model_validate(candidate), baseline)


def test_a_fastbrowse_row_is_completed_only_when_its_run_is_complete(candidate):
    row = candidate["groups"][0]["rows"][0]
    row["completed"] = False
    Candidate.model_validate(copy.deepcopy(candidate))
    row.update(status="needs_input", completed=True)
    with pytest.raises(ValidationError, match="completed only when"):
        Candidate.model_validate(candidate)


def test_source_grade_remains_independent_of_completion(candidate):
    row = candidate["groups"][2]["rows"][0]
    row.update(status="unverified", completed=False, score=1.0)
    Candidate.model_validate(candidate)


def test_fixture_claims_are_checked_against_the_actual_artifact(candidate, monkeypatch):
    from fastbrowse.evals import benchmarks
    from fastbrowse.evals.runner import _tasks

    monkeypatch.setattr(
        benchmarks,
        "github_run",
        lambda _: {
            "head_sha": "a" * 40,
            "conclusion": "success",
            "status": "completed",
            "path": ".github/workflows/evals.yml",
            "repository": {"full_name": "agent-labs-dev/fastbrowse"},
            "head_branch": "main",
            "event": "workflow_dispatch",
        },
    )
    tasks, _ = _tasks([], ["local", "mock"])
    rows = [
        {"task": task.id, "repeat": repeat, "passed": True, "run": {"git_sha": "a" * 40, "git_dirty": False}}
        for _, task in tasks
        for repeat in range(3)
    ]

    def download(args, **_):
        target = Path(args[args.index("--dir") + 1]) / "nightly.jsonl"
        target.write_text("\n".join(json.dumps(r) for r in rows))

    monkeypatch.setattr(benchmarks.subprocess, "run", download)
    candidate["fixture"].update(passed=len(rows), total=len(rows))
    parsed = Candidate.model_validate(candidate)
    benchmarks.check_fixture(parsed)
    rows[0]["passed"] = False
    with pytest.raises(ValueError, match="all fixture rows"):
        benchmarks.check_fixture(parsed)
    rows[0]["passed"] = True
    rows.pop()
    with pytest.raises(ValueError, match="artifact coverage"):
        benchmarks.check_fixture(parsed)


def test_a_fixture_receipt_from_another_branch_counts_only_at_a_main_commit_it_measured(candidate, monkeypatch):
    from fastbrowse.evals import benchmarks
    from fastbrowse.evals.runner import _tasks

    run = {
        "head_sha": "a" * 40,
        "conclusion": "success",
        "status": "completed",
        "path": ".github/workflows/evals.yml",
        "repository": {"full_name": "agent-labs-dev/fastbrowse"},
        "head_branch": "evals-0.5.22",
        "event": "workflow_dispatch",
    }
    monkeypatch.setattr(benchmarks, "github_run", lambda _: run)
    history = {"a" * 40}
    monkeypatch.setattr(benchmarks, "on_main", lambda sha: sha in history)
    tasks, _ = _tasks([], ["local", "mock"])
    rows = [
        {"task": task.id, "repeat": repeat, "passed": True, "run": {"git_sha": "a" * 40, "git_dirty": False}}
        for _, task in tasks
        for repeat in range(3)
    ]

    def download(args, **_):
        target = Path(args[args.index("--dir") + 1]) / "nightly.jsonl"
        target.write_text("\n".join(json.dumps(r) for r in rows))

    monkeypatch.setattr(benchmarks.subprocess, "run", download)
    candidate["fixture"].update(passed=len(rows), total=len(rows))
    parsed = Candidate.model_validate(candidate)
    benchmarks.check_fixture(parsed)
    run["head_sha"] = "b" * 40
    with pytest.raises(ValueError, match="fixture workflow receipt"):
        benchmarks.check_fixture(parsed)
    run["head_sha"] = "a" * 40
    run["event"] = "schedule"
    with pytest.raises(ValueError, match="fixture workflow receipt"):
        benchmarks.check_fixture(parsed)
    run["event"] = "workflow_dispatch"
    history.clear()
    with pytest.raises(ValueError, match="fixture workflow receipt"):
        benchmarks.check_fixture(parsed)


# A deliberate protocol change: the owner approves publishing changed groups as a fresh baseline, never compared
# with the figures they replace, which stay published under their campaign's name.

HEAD = "c" * 40


def _bytes(candidate: dict) -> bytes:
    return (json.dumps(candidate, indent=2) + "\n").encode()


def _changed(candidate: dict) -> dict:
    """The same campaign measured under new limits for internal-hosted, a new protocol for that group alone."""
    changed = copy.deepcopy(candidate)
    changed["campaign_id"] = "release-0.5.22-new"
    changed["groups"][0]["limits"] = ["No arm capped"]
    return changed


def _approval(content: bytes, record=None) -> dict:
    approval = {
        "candidate_sha256": hashlib.sha256(content).hexdigest(),
        "workflow_run": 9,
        "head_sha": HEAD,
        "approved_by": "cjber",
        "approved_at": "2026-10-17T12:00:00Z",
    }
    if record is not None:
        approval["protocol_change"] = record.model_dump(mode="json")
    return approval


def test_a_changed_protocol_is_refused_without_the_owner_flag(candidate):
    from fastbrowse.evals.benchmarks import Approval, check_protocol_change

    base = Candidate.model_validate(candidate)
    changed = Candidate.model_validate(_changed(candidate))
    with pytest.raises(ValueError, match="protocol changed: internal-hosted"):
        regressions(changed, base)
    # An approval without the owner's record exempts nothing, so the comparison still refuses the change.
    unflagged = Approval.model_validate(_approval(b"x"))
    assert check_protocol_change(changed, base, _bytes(candidate), b"{}", unflagged, None) == set()


def test_a_protocol_change_skips_only_the_changed_groups(candidate):
    from fastbrowse.evals.benchmarks import protocol_change

    base = Candidate.model_validate(candidate)
    changed = _changed(candidate)
    record = protocol_change(
        Candidate.model_validate(changed), base, _bytes(candidate), "Uncapped protocol (#356)", None
    )
    assert [g.id for g in record.groups] == ["internal-hosted"]
    digest = hashlib.sha256(_bytes(candidate)).hexdigest()[:16]
    assert record.archived_figures == f"docs/results/benchmarks.test-campaign.{digest}.json"
    assert record.archived_approval == f"docs/results/benchmark-approval.test-campaign.{digest}.json"
    regressions(Candidate.model_validate(changed), base, changed={"internal-hosted"})
    # internal-ultrafast kept its protocol, so it is still compared with its published figures.
    task = changed["groups"][1]["task_ids"][0]
    for row in changed["groups"][1]["rows"]:
        if row["task"] == task and row["arm"] == "fastbrowse-pool":
            row["score"] = 0.0
    with pytest.raises(ValueError, match="source-score regression: internal-ultrafast"):
        regressions(Candidate.model_validate(changed), base, changed={"internal-hosted"})


def test_a_protocol_change_cannot_drop_a_published_group(candidate):
    base = Candidate.model_validate(candidate)
    changed = _changed(candidate)
    changed.update(groups=changed["groups"][:3])
    with pytest.raises(ValueError, match="cannot disappear"):
        regressions(Candidate.model_validate(changed), base, changed={"internal-hosted", "online-mind2web"})


def test_a_protocol_change_needs_a_changed_group(candidate):
    from fastbrowse.evals.benchmarks import protocol_change

    with pytest.raises(ValueError, match="no published group changed"):
        protocol_change(Candidate.model_validate(candidate), Candidate.model_validate(candidate), b"{}", "Note", None)


def test_the_receipt_must_name_exactly_the_changed_groups(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals.benchmarks import Approval, check_protocol_change, protocol_change

    monkeypatch.chdir(tmp_path)
    (tmp_path / "docs/results").mkdir(parents=True)
    old, old_approval = _bytes(candidate), b'{"approval": "old"}\n'
    base = Candidate.model_validate(candidate)
    changed = Candidate.model_validate(_changed(candidate))
    record = protocol_change(changed, base, old, "Uncapped protocol (#356)", None)
    Path(record.archived_figures).write_bytes(old)
    Path(record.archived_approval).write_bytes(old_approval)
    assert check_protocol_change(
        changed, base, old, old_approval, Approval.model_validate(_approval(b"", record)), None
    ) == {"internal-hosted"}
    wider = record.model_copy(
        update={"groups": [*record.groups, record.groups[0].model_copy(update={"id": "bu-bench"})]}
    )
    narrower = record.model_copy(update={"groups": []})
    stale = record.model_copy(update={"previous_candidate_sha256": "0" * 64})
    for wrong in (wider, narrower, stale):
        approval = Approval.model_validate(_approval(b"", wrong)) if wrong.groups else None
        if approval is None:
            with pytest.raises(ValidationError):
                Approval.model_validate(_approval(b"", wrong))
            continue
        with pytest.raises(ValueError, match="exactly the changed groups"):
            check_protocol_change(changed, base, old, old_approval, approval, None)
    Path(record.archived_approval).unlink()
    with pytest.raises(ValueError, match="stay published"):
        check_protocol_change(changed, base, old, old_approval, Approval.model_validate(_approval(b"", record)), None)


def test_install_archives_the_superseded_figures(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals.benchmarks import install, protocol_change

    monkeypatch.chdir(tmp_path)
    results = tmp_path / "docs/results"
    results.mkdir(parents=True)
    old, old_approval = _bytes(candidate), b'{"approval": "old"}\n'
    (results / "benchmarks.json").write_bytes(old)
    (results / "benchmark-approval.json").write_bytes(old_approval)
    new = _bytes(_changed(candidate))
    staged = results / "benchmark-candidate.json"
    staged.write_bytes(new)
    record = protocol_change(Candidate.model_validate_json(new), Candidate.model_validate(candidate), old, "Note", None)
    approval = tmp_path / "benchmark-approval.json"
    approval.write_text(json.dumps(_approval(new, record)))
    install(staged, approval)
    assert Path(record.archived_figures).read_bytes() == old
    assert Path(record.archived_approval).read_bytes() == old_approval
    assert (results / "benchmarks.json").read_bytes() == new
    assert (results / "benchmark-approval.json").read_bytes() == approval.read_bytes()
    with pytest.raises(ValueError, match="not the ones this protocol change supersedes"):
        install(staged, approval)


def _repository(tmp_path, monkeypatch, base: dict[str, bytes]) -> None:
    """A checkout at `tmp_path` whose base ref holds `base`, with the network-bound checks stubbed."""
    from fastbrowse.evals import benchmarks

    monkeypatch.chdir(tmp_path)
    (tmp_path / "docs/results").mkdir(parents=True)
    (tmp_path / "catalog.json").write_bytes(CATALOG.read_bytes())
    for path, content in base.items():
        (tmp_path / path).write_bytes(content)

    def git_file(ref, path):
        if ref == HEAD and path == "docs/results/benchmark-candidate.json":
            return (tmp_path / path).read_bytes()
        return base.get(path) if ref == "base" else None

    monkeypatch.setattr(benchmarks, "git_file", git_file)
    monkeypatch.setattr(benchmarks, "git_names", lambda ref, d: [Path(p).name for p in base if p.startswith(str(d))])
    monkeypatch.setattr(benchmarks, "check_catalog", lambda *_: None)
    monkeypatch.setattr(benchmarks, "check_fixture", lambda *_: None)
    run = {
        "head_sha": HEAD,
        "head_branch": "main",
        "actor": {"login": "cjber"},
        "triggering_actor": {"login": "cjber"},
        "event": "workflow_dispatch",
        "path": ".github/workflows/publish-evals.yml",
        "status": "completed",
        "conclusion": "success",
    }
    monkeypatch.setattr(benchmarks, "github_run", lambda _: run)
    # The owner's run produced the receipt as committed unless a test edits it after this download.
    artifact = {}
    monkeypatch.setattr(
        benchmarks,
        "approval_artifact",
        lambda _: artifact.setdefault("bytes", (tmp_path / "docs/results/benchmark-approval.json").read_bytes()),
    )


def _publish(tmp_path, candidate: dict, record) -> None:
    new = _bytes(_changed(candidate))
    for name in ("benchmark-candidate.json", "benchmarks.json"):
        (tmp_path / "docs/results" / name).write_bytes(new)
    (tmp_path / "docs/results/benchmark-approval.json").write_text(json.dumps(_approval(new, record)))


def test_check_diff_publishes_an_approved_protocol_change_and_keeps_the_archive(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals.benchmarks import check_diff, protocol_change

    old = _bytes(candidate)
    old_approval = json.dumps(_approval(old)).encode()
    base = {"docs/results/benchmarks.json": old, "docs/results/benchmark-approval.json": old_approval}
    _repository(tmp_path, monkeypatch, base)
    changed = Candidate.model_validate(_changed(candidate))
    record = protocol_change(changed, Candidate.model_validate(candidate), old, "Uncapped protocol (#356)", None)

    _publish(tmp_path, candidate, None)
    with pytest.raises(ValueError, match="protocol changed: internal-hosted"):
        check_diff("base", Path("catalog.json"))

    _publish(tmp_path, candidate, record)
    with pytest.raises(ValueError, match="stay published"):
        check_diff("base", Path("catalog.json"))

    Path(record.archived_figures).write_bytes(old)
    Path(record.archived_approval).write_bytes(old_approval)
    check_diff("base", Path("catalog.json"))

    wider = record.model_copy(
        update={"groups": [*record.groups, record.groups[0].model_copy(update={"id": "bu-bench"})]}
    )
    _publish(tmp_path, candidate, wider)
    with pytest.raises(ValueError, match="exactly the changed groups"):
        check_diff("base", Path("catalog.json"))


def test_check_diff_refuses_a_rewritten_archive(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals.benchmarks import check_diff

    path = f"docs/results/benchmarks.release-0.5.20.{hashlib.sha256(_bytes(candidate)).hexdigest()[:16]}.json"
    _repository(tmp_path, monkeypatch, {path: _bytes(candidate)})
    check_diff("base", Path("catalog.json"))
    (tmp_path / path).write_text("{}")
    with pytest.raises(ValueError, match="archived benchmark figures cannot change"):
        check_diff("base", Path("catalog.json"))
    (tmp_path / path).unlink()
    with pytest.raises(ValueError, match="archived benchmark figures cannot change"):
        check_diff("base", Path("catalog.json"))


@pytest.mark.parametrize("flag", [False, True])
def test_the_approval_command_accepts_a_protocol_change_only_when_flagged(candidate, tmp_path, monkeypatch, flag):
    import sys

    from fastbrowse.evals import benchmarks

    monkeypatch.setattr(benchmarks, "check_catalog", lambda *_: None)
    baseline, staged, record = tmp_path / "benchmarks.json", tmp_path / "candidate.json", tmp_path / "record.json"
    baseline.write_bytes(_bytes(candidate))
    staged.write_bytes(_bytes(_changed(candidate)))
    argv = ["benchmarks", "--candidate", str(staged), "--baseline", str(baseline)]
    if flag:
        argv += ["--protocol-change", "--protocol-note", "Uncapped protocol (#356)", "--protocol-record", str(record)]
    monkeypatch.setattr(sys, "argv", argv)
    if not flag:
        with pytest.raises(ValueError, match="protocol changed: internal-hosted"):
            benchmarks.main()
        return
    benchmarks.main()
    assert [g["id"] for g in json.loads(record.read_text())["groups"]] == ["internal-hosted"]


# A retirement: the catalog before it carried the task in its suite and listed nothing retired; the shipped catalog
# lists it. The published group ran it; a new group cannot, and is compared on the tasks they share.
RETIRED = "stretch-wizard-correction"
RETIRED_ENTRY = {
    "category": "checkout",
    "expect": "complete",
    "source_fingerprint": "2dc76be2b1f49207",
    "task_version": 8,
}
GROUP_ARMS = {
    "internal-fastbrowse": ("fastbrowse",),
    "internal-hosted": ("fastbrowse", "browser-use"),
    "internal-backend": ("fastbrowse", "fastbrowse-pool"),
}
# The groups whose current catalog plus the retired task is a count they were approved at. The hosted group's 52
# tasks came after the retirement, so a 53-task hosted group never existed to retire it from.
RETIRING = sorted(GROUP_ARMS.keys() - {"internal-hosted"})


def _dump(catalog: dict) -> bytes:
    return (json.dumps(catalog, indent=2) + "\n").encode()


def _before(catalog: dict) -> dict:
    before = copy.deepcopy(catalog)
    before.pop("retired")
    arms = ["fastbrowse", "browser-use", "fastbrowse-pool", "cua-codex"]
    before["suites"]["stretch-dev"].insert(4, {"id": RETIRED, **RETIRED_ENTRY, "arms": arms})
    return before


def _group(name: str, catalog: bytes) -> dict:
    arms = GROUP_ARMS[name]
    ids = sorted(
        t["id"] for suite in json.loads(catalog)["suites"].values() for t in suite if set(arms) <= set(t["arms"])
    )
    row = {"status": "complete", "completed": True, "score": 1.0, "seconds": 10.0, "dollars": 0.01, "physical_runs": 1}
    return {
        "id": name,
        "agent_sha": "a" * 40,
        "runner_sha": "b" * 40,
        "metric": "task-success",
        "source_sha256": hashlib.sha256(catalog).hexdigest(),
        "task_ids": ids,
        "repeats": 3,
        "limits": ["Matched recorded limits"],
        "rows": [{"task": t, "repeat": r, "arm": a, **row} for t in ids for r in range(3) for a in arms],
    }


def _published(candidate: dict, name: str, catalog: bytes) -> Candidate:
    return Candidate.model_validate(
        {**_before_catalog_commit(candidate), "schema_version": 4, "groups": [_group(name, catalog)]}
    )


def _transition(candidate: dict, monkeypatch, name: str, before: dict, after: dict, ids: list[str] | None = None):
    from fastbrowse.evals import benchmarks

    old, new = _dump(before), _dump(after)
    monkeypatch.setattr(
        benchmarks, "catalog_at", lambda digest: old if digest == hashlib.sha256(old).hexdigest() else None
    )
    group = _group(name, new)
    if ids is not None:
        arms = GROUP_ARMS[name]
        template = group["rows"][0]
        group["task_ids"] = ids
        group["rows"] = [{**template, "task": t, "repeat": r, "arm": a} for t in ids for r in range(3) for a in arms]
    published = _published(candidate, name, old)
    regressions(
        Candidate.model_validate({**_before_catalog_commit(candidate), "schema_version": 4, "groups": [group]}),
        published,
        new,
    )


@pytest.mark.parametrize("name", RETIRING)
def test_a_group_may_drop_exactly_the_listed_retired_tasks(candidate, monkeypatch, name):
    catalog = json.loads(CATALOG.read_bytes())
    assert [r["id"] for r in catalog["retired"]] == [RETIRED]
    _transition(candidate, monkeypatch, name, _before(catalog), catalog)


@pytest.mark.parametrize("name", RETIRING)
def test_the_published_group_ran_the_retired_task(candidate, name):
    published = _published(candidate, name, _dump(_before(json.loads(CATALOG.read_bytes()))))
    assert RETIRED in published.groups[0].task_ids


@pytest.mark.parametrize("name", RETIRING)
def test_an_unlisted_removal_is_a_protocol_change(candidate, monkeypatch, name):
    catalog = json.loads(CATALOG.read_bytes())
    unlisted = {**catalog, "retired": []}
    with pytest.raises(ValueError, match="protocol changed"):
        _transition(candidate, monkeypatch, name, _before(catalog), unlisted)


@pytest.mark.parametrize("name", RETIRING)
def test_a_retirement_with_a_changed_task_version_is_a_protocol_change(candidate, monkeypatch, name):
    catalog = json.loads(CATALOG.read_bytes())
    bumped = copy.deepcopy(catalog)
    bumped["suites"]["core"][0]["task_version"] += 1
    with pytest.raises(ValueError, match="protocol changed"):
        _transition(candidate, monkeypatch, name, _before(catalog), bumped)


@pytest.mark.parametrize("name", RETIRING)
def test_a_retirement_with_an_added_task_is_a_protocol_change(candidate, monkeypatch, name):
    catalog = json.loads(CATALOG.read_bytes())
    added = copy.deepcopy(catalog)
    new = {**RETIRED_ENTRY, "id": "stretch-new-task", "arms": ["fastbrowse", "browser-use", "fastbrowse-pool"]}
    added["suites"]["stretch-dev"].append(new)
    ids = sorted({*_group(name, _dump(catalog))["task_ids"], "stretch-new-task"})
    with pytest.raises(ValueError, match="protocol changed"):
        _transition(candidate, monkeypatch, name, _before(catalog), added, ids)


@pytest.mark.parametrize("name", RETIRING)
def test_a_retirement_without_the_catalog_or_with_new_limits_is_a_protocol_change(candidate, monkeypatch, name):
    catalog = json.loads(CATALOG.read_bytes())
    with pytest.raises(ValueError, match="protocol changed"):
        _transition(candidate, monkeypatch, name, _before(catalog), {**catalog, "arms": {}})
    before = _published(candidate, name, _dump(_before(catalog)))
    after = Candidate.model_validate(
        {**_before_catalog_commit(candidate), "schema_version": 4, "groups": [_group(name, _dump(catalog))]}
    )
    with pytest.raises(ValueError, match="protocol changed"):
        regressions(after, before)


def test_the_shipped_catalog_retires_exactly_from_the_one_before() -> None:
    from fastbrowse.evals.benchmarks import retired_between

    catalog = json.loads(CATALOG.read_bytes())
    assert retired_between(_dump(_before(catalog)), CATALOG.read_bytes()) == {RETIRED}
    assert retired_between(CATALOG.read_bytes(), CATALOG.read_bytes()) == set()


@pytest.mark.parametrize("name", RETIRING)
def test_a_source_digest_change_that_retires_nothing_is_a_protocol_change(candidate, monkeypatch, name):
    catalog = json.loads(CATALOG.read_bytes())
    moved = copy.deepcopy(catalog)
    moved["task_sources"] = {source: "0" * 64 for source in moved["task_sources"]}
    with pytest.raises(ValueError, match="protocol changed"):
        _transition(candidate, monkeypatch, name, catalog, moved)


def test_internal_fastbrowse_both_retired_and_uncapped_publishes_only_as_a_protocol_change(
    candidate, tmp_path, monkeypatch
):
    """The first uncapped internal-fastbrowse figures: the catalog retired a task since the published figures and the
    limits changed too. The retirement alone would be compared on the shared tasks; with the new protocol it is a
    change only the owner's flag publishes, recorded as changed and never compared with the old figures."""
    import sys

    from fastbrowse.evals import benchmarks

    catalog = json.loads(CATALOG.read_bytes())
    old_catalog = _dump(_before(catalog))
    monkeypatch.setattr(
        benchmarks, "catalog_at", lambda d: old_catalog if d == hashlib.sha256(old_catalog).hexdigest() else None
    )
    published = _published(candidate, "internal-fastbrowse", old_catalog)
    group = _group("internal-fastbrowse", CATALOG.read_bytes())
    retired_only = Candidate.model_validate(
        {**_before_catalog_commit(candidate), "schema_version": 4, "groups": [group]}
    )
    regressions(retired_only, published, CATALOG.read_bytes())
    assert benchmarks.unapproved_changes(retired_only, published, CATALOG.read_bytes()) == set()

    group["limits"] = ["No arm capped"]
    uncapped = {**_before_catalog_commit(candidate), "schema_version": 4, "groups": [group]}
    parsed = Candidate.model_validate(uncapped)
    assert benchmarks.unapproved_changes(parsed, published, CATALOG.read_bytes()) == {"internal-fastbrowse"}
    with pytest.raises(ValueError, match="protocol changed: internal-fastbrowse"):
        regressions(parsed, published, CATALOG.read_bytes())

    baseline, staged, record = tmp_path / "benchmarks.json", tmp_path / "candidate.json", tmp_path / "record.json"
    baseline.write_text(published.model_dump_json())
    staged.write_bytes(_bytes(uncapped))
    argv = ["benchmarks", "--candidate", str(staged), "--baseline", str(baseline), "--catalog", str(CATALOG)]
    monkeypatch.setattr(sys, "argv", argv)
    with pytest.raises(ValueError, match="protocol changed: internal-fastbrowse"):
        benchmarks.main()
    flags = ["--protocol-change", "--protocol-note", "Uncapped protocol (#356); stretch-wizard-correction retired"]
    monkeypatch.setattr(sys, "argv", [*argv, *flags, "--protocol-record", str(record)])
    benchmarks.main()
    [change] = json.loads(record.read_text())["groups"]
    assert change["id"] == "internal-fastbrowse" and change["limits"] == ["No arm capped"]
    assert RETIRED in change["previous_task_ids"] and RETIRED not in change["task_ids"]
    assert len(change["previous_task_ids"]) == 60 and len(change["task_ids"]) == 59


def test_check_diff_refuses_a_receipt_edited_after_the_owner_run(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals import benchmarks
    from fastbrowse.evals.benchmarks import check_diff, protocol_change

    old = _bytes(candidate)
    old_approval = json.dumps(_approval(old)).encode()
    _repository(
        tmp_path,
        monkeypatch,
        {"docs/results/benchmarks.json": old, "docs/results/benchmark-approval.json": old_approval},
    )
    record = protocol_change(
        Candidate.model_validate(_changed(candidate)), Candidate.model_validate(candidate), old, "Approved note", None
    )
    Path(record.archived_figures).write_bytes(old)
    Path(record.archived_approval).write_bytes(old_approval)
    _publish(tmp_path, candidate, record)
    produced = (tmp_path / "docs/results/benchmark-approval.json").read_bytes()
    monkeypatch.setattr(benchmarks, "approval_artifact", lambda _: produced)
    check_diff("base", Path("catalog.json"))
    _publish(tmp_path, candidate, record.model_copy(update={"note": "A different rationale"}))
    with pytest.raises(ValueError, match="differs from the one the owner's publish-evals run produced"):
        check_diff("base", Path("catalog.json"))


def test_every_valid_campaign_id_names_one_bounded_archive(candidate, tmp_path, monkeypatch):
    """A readable prefix of at most 64 characters and a digest of the figures: under the 255-byte name limit for
    any valid id, and distinct for ids that share a prefix. The record keeps the exact paths it archived to."""
    from fastbrowse.evals.benchmarks import ProtocolChange, archive_paths, check_diff, install, protocol_change

    def paths(name: str) -> tuple[Path, Path]:
        figures = {**candidate, "campaign_id": name}
        return archive_paths(Candidate.model_validate(figures), _bytes(figures))

    colons = ":" * 160
    for path in paths(colons):
        assert len(path.name.encode()) < 255 and "-" * 64 + "." in path.name and "-" * 65 not in path.name
    assert paths("release-0.5.20-3c40e6e")[0].name.startswith("benchmarks.release-0.5.20-3c40e6e.")
    same_prefix = ("a" * 64 + "-one", "a" * 64 + "-two")
    assert paths(same_prefix[0]) != paths(same_prefix[1])
    assert paths("a:b") != paths("a-b")

    # Superseding the long-id figures round-trips through --install and check_diff.
    old_candidate = {**candidate, "campaign_id": colons}
    old = _bytes(old_candidate)
    old_approval = json.dumps(_approval(old)).encode()
    _repository(
        tmp_path,
        monkeypatch,
        {"docs/results/benchmarks.json": old, "docs/results/benchmark-approval.json": old_approval},
    )
    record = protocol_change(
        Candidate.model_validate(_changed(candidate)), Candidate.model_validate(old_candidate), old, "Note", None
    )
    assert ProtocolChange.model_validate(record.model_dump()).archived_figures == str(paths(colons)[0])
    new = _bytes(_changed(candidate))
    staged = tmp_path / "docs/results/benchmark-candidate.json"
    staged.write_bytes(new)
    receipt = tmp_path / "receipt.json"
    receipt.write_text(json.dumps(_approval(new, record)))
    install(staged, receipt)
    assert Path(record.archived_figures).read_bytes() == old
    assert Path(record.archived_approval).read_bytes() == old_approval
    check_diff("base", Path("catalog.json"))


def test_a_protocol_change_keeps_comparing_a_retirement_only_group(candidate, tmp_path, monkeypatch):
    """internal-backend changed its limits; internal-fastbrowse only lost a retired task. The flag exempts the first
    alone: the second is still compared on the tasks it shares, so its regression blocks the publication."""
    import sys

    from fastbrowse.evals import benchmarks

    catalog = json.loads(CATALOG.read_bytes())
    old_catalog = _dump(_before(catalog))
    monkeypatch.setattr(
        benchmarks, "catalog_at", lambda d: old_catalog if d == hashlib.sha256(old_catalog).hexdigest() else None
    )
    groups = [_group(name, old_catalog) for name in ("internal-backend", "internal-fastbrowse")]
    published = Candidate.model_validate({**_before_catalog_commit(candidate), "schema_version": 4, "groups": groups})
    hosted, fastbrowse = (_group(name, CATALOG.read_bytes()) for name in ("internal-backend", "internal-fastbrowse"))
    hosted["limits"] = ["No arm capped"]
    baseline, staged, record = tmp_path / "benchmarks.json", tmp_path / "candidate.json", tmp_path / "record.json"
    baseline.write_text(published.model_dump_json())
    argv = ["benchmarks", "--candidate", str(staged), "--baseline", str(baseline), "--catalog", str(CATALOG)]
    flags = ["--protocol-change", "--protocol-note", "Uncapped hosted", "--protocol-record", str(record)]
    monkeypatch.setattr(sys, "argv", [*argv, *flags])

    staged.write_bytes(
        _bytes({**_before_catalog_commit(candidate), "schema_version": 4, "groups": [hosted, fastbrowse]})
    )
    benchmarks.main()
    assert [g["id"] for g in json.loads(record.read_text())["groups"]] == ["internal-backend"]

    task = fastbrowse["task_ids"][0]
    for row in fastbrowse["rows"]:
        if row["task"] == task:
            row["score"] = 0.0
    staged.write_bytes(
        _bytes({**_before_catalog_commit(candidate), "schema_version": 4, "groups": [hosted, fastbrowse]})
    )
    with pytest.raises(ValueError, match=f"source-score regression: internal-fastbrowse/{task}"):
        benchmarks.main()


def test_check_diff_holds_a_changed_record_to_the_current_schema(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals.benchmarks import check_diff

    _repository(tmp_path, monkeypatch, {})
    older = {**_before_catalog_commit(candidate), "schema_version": 4, "groups": [candidate["groups"][2]]}
    (tmp_path / "docs/results/benchmark-candidate.json").write_bytes(_bytes(older))
    with pytest.raises(ValueError, match=f"must use schema {SCHEMA}"):
        check_diff("base", Path("catalog.json"))


def test_check_diff_admits_only_the_archive_pair_an_approved_change_names(candidate, tmp_path, monkeypatch):
    from fastbrowse.evals.benchmarks import check_diff, protocol_change

    old = _bytes(candidate)
    old_approval = json.dumps(_approval(old)).encode()
    _repository(
        tmp_path,
        monkeypatch,
        {"docs/results/benchmarks.json": old, "docs/results/benchmark-approval.json": old_approval},
    )
    (tmp_path / "docs/results/benchmark-candidate.json").write_bytes(old)  # the reviewed bytes of the base figures
    stray = tmp_path / f"docs/results/benchmarks.unreferenced.{hashlib.sha256(old).hexdigest()[:16]}.json"
    stray.write_bytes(old)
    with pytest.raises(ValueError, match="not the archive of an approved protocol change"):
        check_diff("base", Path("catalog.json"))

    record = protocol_change(
        Candidate.model_validate(_changed(candidate)), Candidate.model_validate(candidate), old, "Note", None
    )
    _publish(tmp_path, candidate, record)
    Path(record.archived_figures).write_bytes(old)
    Path(record.archived_approval).write_bytes(old_approval)
    with pytest.raises(ValueError, match="not the archive of an approved protocol change"):
        check_diff("base", Path("catalog.json"))
    stray.unlink()
    check_diff("base", Path("catalog.json"))

    Path(record.archived_approval).write_bytes(b"{}")
    with pytest.raises(ValueError, match="stay published unchanged"):
        check_diff("base", Path("catalog.json"))


def test_a_reused_campaign_id_with_other_figures_archives_beside_the_first(candidate, tmp_path, monkeypatch):
    """Names follow the figures, not the campaign id: a second publication under the same id archives to its own
    path, and an archive whose name does not match its content is refused."""
    from fastbrowse.evals.benchmarks import archive_paths, check_diff, install, protocol_change

    first = _bytes(candidate)
    rerun = copy.deepcopy(candidate)
    rerun["groups"][0]["rows"][0]["seconds"] = 11.0
    second = _bytes(rerun)
    assert archive_paths(Candidate.model_validate(candidate), first) != archive_paths(
        Candidate.model_validate(rerun), second
    )

    # The first figures were already archived under this campaign id; superseding the rerun leaves them untouched.
    earlier = archive_paths(Candidate.model_validate(candidate), first)
    approval = json.dumps(_approval(second)).encode()
    base = {
        "docs/results/benchmarks.json": second,
        "docs/results/benchmark-approval.json": approval,
        str(earlier[0]): first,
        str(earlier[1]): b'{"approval": "first"}\n',
    }
    _repository(tmp_path, monkeypatch, base)
    record = protocol_change(
        Candidate.model_validate(_changed(candidate)), Candidate.model_validate(rerun), second, "Note", None
    )
    assert record.archived_figures != str(earlier[0])
    new = _bytes(_changed(candidate))
    staged = tmp_path / "docs/results/benchmark-candidate.json"
    staged.write_bytes(new)
    receipt = tmp_path / "receipt.json"
    receipt.write_text(json.dumps(_approval(new, record)))
    install(staged, receipt)
    assert Path(earlier[0]).read_bytes() == first and Path(record.archived_figures).read_bytes() == second
    check_diff("base", Path("catalog.json"))

    misnamed = tmp_path / f"docs/results/benchmarks.test-campaign.{'0' * 16}.json"
    misnamed.write_bytes(first)
    with pytest.raises(ValueError, match="not named by the digest"):
        check_diff("base", Path("catalog.json"))


def _export_candidate(candidate: dict) -> dict:
    """The same candidate with a verified-export receipt in place of the live fixture run."""
    out = copy.deepcopy(candidate)
    out.pop("fixture")
    out["export"] = {
        "bundle_sha256": "c" * 64,
        "campaign_id": out["campaign_id"],
        "agent_sha": out["agent_sha"],
        "groups": [group["id"] for group in out["groups"]],
        "rows": sum(len(group["rows"]) for group in out["groups"]),
        "trace_id": "trace-1",
    }
    return out


def test_a_verified_export_replaces_the_live_fixture_run(candidate):
    parsed = Candidate.model_validate(_export_candidate(candidate))
    # There is no live run to fetch: the reviewed candidate carries the export the owner approves.
    benchmarks.check_fixture(parsed)


def test_a_candidate_needs_exactly_one_measurement_receipt(candidate):
    both = copy.deepcopy(candidate)
    both["export"] = _export_candidate(candidate)["export"]
    with pytest.raises(ValidationError):
        Candidate.model_validate(both)
    neither = copy.deepcopy(candidate)
    neither.pop("fixture")
    with pytest.raises(ValidationError):
        Candidate.model_validate(neither)


def test_a_verified_export_must_name_the_measured_build_campaign_and_groups(candidate):
    wrong_build = _export_candidate(candidate)
    wrong_build["export"]["agent_sha"] = "d" * 40
    with pytest.raises(ValidationError):
        Candidate.model_validate(wrong_build)
    wrong_group = _export_candidate(candidate)
    wrong_group["export"]["groups"] = wrong_group["export"]["groups"][:-1]
    with pytest.raises(ValidationError):
        Candidate.model_validate(wrong_group)


def test_an_export_must_account_for_every_published_row(candidate):
    """A receipt that covers only a subset cannot vouch for rows it never measured."""
    short = _export_candidate(candidate)
    short["export"]["rows"] = 1
    with pytest.raises(ValidationError, match="every published row"):
        Candidate.model_validate(short)


def test_an_export_row_count_matching_the_groups_is_accepted(candidate):
    exact = _export_candidate(candidate)
    total = sum(len(group["rows"]) for group in exact["groups"])
    exact["export"]["rows"] = total
    parsed = Candidate.model_validate(exact)
    assert parsed.export is not None
    assert parsed.export.rows == total


def test_status_names_the_receipt_and_the_single_next_action(candidate, tmp_path):
    path = tmp_path / "benchmark-candidate.json"
    path.write_text(json.dumps(_export_candidate(candidate)))
    report = benchmarks.status(path, CATALOG, tmp_path / "absent.json")
    assert "PASS export" in report
    assert "no published baseline" in report
    # No baseline, so the first publication needs the owner's bootstrap, not a commit-and-deploy.
    assert "next: the first publication requires the owner's --bootstrap approval" in report


def test_status_does_not_advise_publishing_when_a_check_fails(candidate, tmp_path):
    """The action follows the first failure: a blocked candidate is never told to commit and deploy."""
    broken = _export_candidate(candidate)
    broken["catalog_sha256"] = "0" * 64
    path = tmp_path / "benchmark-candidate.json"
    path.write_text(json.dumps(broken))
    baseline = tmp_path / "benchmarks.json"
    baseline.write_text(json.dumps(_export_candidate(candidate)))
    report = benchmarks.status(path, CATALOG, baseline)
    assert "FAIL catalog" in report
    assert "commit the reviewed candidate" not in report
    assert "next: correct the catalog coverage" in report


def test_a_passing_candidate_is_told_to_publish_not_to_redispatch(candidate):
    """A live-fixture candidate whose receipt already passed is ready to publish, not to re-dispatch Evals."""
    parsed = Candidate.model_validate(candidate)
    action = benchmarks._next_action(parsed, catalog_ok=True, receipt_ok=True, regression_ok=True, has_baseline=True)
    assert "dispatch Evals" not in action
    assert action == "commit the reviewed candidate and the owner approval, then deploy the site"


def test_a_failing_receipt_is_told_to_dispatch_evals(candidate):
    parsed = Candidate.model_validate(candidate)
    action = benchmarks._next_action(parsed, catalog_ok=True, receipt_ok=False, regression_ok=True, has_baseline=True)
    assert "dispatch Evals at the measured build" in action


def test_a_regression_is_told_to_remeasure_or_approve(candidate):
    parsed = Candidate.model_validate(candidate)
    action = benchmarks._next_action(parsed, catalog_ok=True, receipt_ok=True, regression_ok=False, has_baseline=True)
    assert "protocol_change approval" in action
    assert "commit the reviewed candidate" not in action


def test_bare_status_reads_the_staged_candidate(tmp_path, monkeypatch):
    """A bare `--status` inspects what is about to be published, not what already is."""
    monkeypatch.chdir(tmp_path)
    (tmp_path / "docs/results").mkdir(parents=True)
    (tmp_path / "docs/results/benchmark-candidate.json").write_text("{}")
    seen: list[Path] = []
    monkeypatch.setattr(benchmarks, "status", lambda path, _catalog, _baseline: seen.append(path) or "")
    monkeypatch.setattr("sys.argv", ["benchmarks", "--status"])
    benchmarks.main()
    assert seen == [Path("docs/results/benchmark-candidate.json")]


NAVIGATION = ["arxiv-open", "flights-search", "github-open", "hn-comments", "pypi-open", "wiki-open"]
"""The six tasks the Ultrafast comparison ran before schema 7, when it measured jev-ultrafast."""


def _ultrafast(candidate: dict, schema: int, arms: tuple[str, ...], task_ids: list[str] | None = None) -> dict:
    group = copy.deepcopy(candidate["groups"][1])
    if task_ids is not None:
        group["task_ids"] = task_ids
    template = group["rows"][0]
    group["rows"] = [
        {**template, "task": t, "repeat": r, "arm": a} for t in group["task_ids"] for r in range(3) for a in arms
    ]
    return {
        **(candidate if schema >= benchmarks.CATALOG_COMMIT_SCHEMA else _before_catalog_commit(candidate)),
        "schema_version": schema,
        "groups": [group],
    }


@pytest.mark.parametrize(
    ("schema", "arms", "task_ids", "valid"),
    [
        # Schema 7 compares fastbrowse on its own pool with the hosted agent on bu-ultrafast, on every task both run.
        (7, ("fastbrowse-pool", "browser-use-ultrafast"), None, True),
        (7, ("fastbrowse-pool", "jev-ultrafast"), None, False),
        # Figures approved before keep the pairing they were measured under: from 5 the pool against jev-ultrafast,
        # before it fastbrowse on a cloud browser.
        (5, ("fastbrowse-pool", "jev-ultrafast"), NAVIGATION, True),
        (5, ("fastbrowse", "jev-ultrafast"), NAVIGATION, False),
        (5, ("fastbrowse-pool", "browser-use-ultrafast"), NAVIGATION, False),
        (4, ("fastbrowse", "jev-ultrafast"), NAVIGATION, True),
        (4, ("fastbrowse-pool", "jev-ultrafast"), NAVIGATION, False),
    ],
)
def test_the_ultrafast_pairing_follows_the_schema(candidate, schema, arms, task_ids, valid):
    data = _ultrafast(candidate, schema, arms, task_ids)
    if not valid:
        with pytest.raises(ValidationError, match="internal-ultrafast measures only"):
            Candidate.model_validate(data)
        return
    parsed = Candidate.model_validate(data)
    if schema < 7:
        # The old pairing still reads, but a new measurement on the current catalog must use the current one.
        with pytest.raises(ValueError, match="pair browser-use-ultrafast"):
            check_catalog(parsed, CATALOG)
    else:
        assert len(parsed.groups[0].task_ids) == 58
        check_catalog(parsed, CATALOG)


def test_the_pool_arm_is_the_one_guarded_in_the_ultrafast_comparison(candidate):
    before = Candidate.model_validate(_ultrafast(candidate, SCHEMA, ("fastbrowse-pool", "browser-use-ultrafast")))
    data = _ultrafast(candidate, SCHEMA, ("fastbrowse-pool", "browser-use-ultrafast"))
    task = data["groups"][0]["task_ids"][0]
    for row in data["groups"][0]["rows"]:
        if row["task"] == task and row["arm"] == "fastbrowse-pool":
            row["llm_calls"] = 40
    with pytest.raises(ValueError, match="efficiency regression: internal-ultrafast"):
        regressions(Candidate.model_validate(data), before)


@pytest.mark.parametrize(
    ("old", "new"),
    [
        ((4, ("fastbrowse", "jev-ultrafast")), (5, ("fastbrowse-pool", "jev-ultrafast"))),
        ((5, ("fastbrowse-pool", "jev-ultrafast")), (7, ("fastbrowse-pool", "browser-use-ultrafast"))),
    ],
)
def test_repointing_the_ultrafast_comparison_is_a_protocol_change(candidate, old, new):
    from fastbrowse.evals.benchmarks import unapproved_changes

    before = Candidate.model_validate(_ultrafast(candidate, *old, NAVIGATION))
    after = Candidate.model_validate(_ultrafast(candidate, *new, NAVIGATION))
    assert unapproved_changes(after, before, CATALOG.read_bytes()) == {"internal-ultrafast"}
    with pytest.raises(ValueError, match="protocol changed: internal-ultrafast"):
        regressions(after, before, CATALOG.read_bytes())
    regressions(after, before, CATALOG.read_bytes(), {"internal-ultrafast"})


def test_any_collaborator_who_dispatches_publish_evals_publishes_the_approved_figures(monkeypatch):
    content = b'{"figures": true}\n'
    approval = benchmarks.Approval.model_validate({**_approval(content), "approved_by": "teammate"})
    monkeypatch.setattr(benchmarks, "git_file", lambda ref, path: content if ref == HEAD else None)
    run = {
        "head_sha": HEAD,
        "head_branch": "main",
        "actor": {"login": "teammate"},
        "triggering_actor": {"login": "teammate"},
        "event": "workflow_dispatch",
        "path": ".github/workflows/publish-evals.yml",
        "status": "completed",
        "conclusion": "success",
    }
    monkeypatch.setattr(benchmarks, "github_run", lambda _: run)
    benchmarks.check_approval(content, approval)
    run["actor"] = {"login": "someone-else"}
    with pytest.raises(ValueError, match="dispatch on main is required"):
        benchmarks.check_approval(content, approval)


def _head_to_head(candidate: dict, arms: tuple[str, ...]) -> dict:
    """The fixture with the head-to-head measured by `arms`, each on the tasks of the set the catalog lists it for."""
    out = copy.deepcopy(candidate)
    group = out["groups"][0]
    template = group["rows"][0]
    tasks = [t for suite in json.loads(CATALOG.read_bytes())["suites"].values() for t in suite]
    group["rows"] = [
        {**template, "task": t["id"], "repeat": repeat, "arm": arm, "dollars": 0.01}
        for arm in arms
        for t in tasks
        if t["id"] in group["task_ids"] and arm in t["arms"]
        for repeat in range(3)
    ]
    group["excluded"] = excluded(tasks, group["task_ids"], [a for a in arms if a != "fastbrowse"])
    return out


@pytest.mark.parametrize(
    "arms",
    [
        ("fastbrowse", "browser-use", "browser-use-ultrafast", "browser-harness"),
        ("fastbrowse", "browser-use"),
        ("browser-use", "browser-harness"),
    ],
)
def test_the_head_to_head_publishes_whichever_of_its_arms_ran(candidate, arms):
    parsed = Candidate.model_validate(_head_to_head(candidate, arms))
    check_catalog(parsed, CATALOG)
    group = parsed.groups[0]
    assert group.measured_arms(benchmarks.HEAD_TO_HEAD) == arms
    assert len(group.task_ids) == 59


def test_the_luna_arms_join_the_head_to_head_from_their_schema(candidate):
    arms = ("fastbrowse", "agent-browser", "browser-use-1-luna")
    parsed = Candidate.model_validate(_head_to_head(candidate, arms))
    check_catalog(parsed, CATALOG)
    assert parsed.groups[0].measured_arms(benchmarks.group_arms("internal-hosted", SCHEMA)) == arms
    # Figures approved before keep the five arms they were measured with.
    assert benchmarks.group_arms("internal-hosted", benchmarks.LUNA_ARMS_SCHEMA - 1) == benchmarks.HEAD_TO_HEAD
    with pytest.raises(ValidationError, match="internal-hosted measures only"):
        Candidate.model_validate(
            {
                **_before_catalog_commit(_head_to_head(candidate, arms)),
                "schema_version": benchmarks.LUNA_ARMS_SCHEMA - 1,
            }
        )


def test_an_arm_without_a_cost_has_none_on_every_row(candidate):
    data = _head_to_head(candidate, ("fastbrowse", "browser-use"))
    for row in data["groups"][0]["rows"]:
        if row["arm"] == "browser-use":
            row["dollars"] = None
    next(r for r in data["groups"][0]["rows"] if r["arm"] == "browser-use")["dollars"] = 0.5
    with pytest.raises(ValidationError, match="internal-hosted/browser-use reports its cost on every row or on none"):
        Candidate.model_validate(data)


def test_fastbrowse_always_reports_its_cost(candidate):
    data = _head_to_head(candidate, ("fastbrowse", "browser-use"))
    data["groups"][0]["rows"][0]["dollars"] = None
    with pytest.raises(ValidationError, match="Fastbrowse rows report their cost"):
        Candidate.model_validate(data)


def test_a_partial_arm_runs_exactly_its_part_of_the_head_to_head(candidate):
    data = _head_to_head(candidate, ("fastbrowse", "browser-harness"))
    group = data["groups"][0]
    dropped = next(r["task"] for r in group["rows"] if r["arm"] == "browser-harness")
    group["rows"] = [r for r in group["rows"] if not (r["arm"] == "browser-harness" and r["task"] == dropped)]
    with pytest.raises(ValidationError, match="slots with no row"):
        Candidate.model_validate(data)
    # Listing the dropped task as excluded fills the grid, but the catalog says browser-harness can run it.
    group["excluded"] = sorted(
        [*group["excluded"], {"arm": "browser-harness", "task": dropped, "kind": "login", "reason": "no reason"}],
        key=lambda e: (e["arm"], e["task"]),
    )
    with pytest.raises(ValueError, match="browser-harness must run exactly the tasks of its set"):
        check_catalog(Candidate.model_validate(data), CATALOG)


def test_an_excluded_task_records_its_catalog_kind_from_the_schema_that_adds_it(candidate):
    data = _head_to_head(candidate, ("fastbrowse", "browser-harness"))
    group = data["groups"][0]
    assert {e["kind"] for e in group["excluded"]} == {"login", "irreversible"}
    check_catalog(Candidate.model_validate(data), CATALOG)
    missing = copy.deepcopy(data)
    del missing["groups"][0]["excluded"][0]["kind"]
    with pytest.raises(ValidationError, match="records its kind from schema"):
        Candidate.model_validate(missing)
    kindless = _before_kinds(data["groups"])
    assert all("kind" not in e for e in kindless[0]["excluded"])
    earlier = {**_before_catalog_commit(data), "schema_version": 8}
    assert Candidate.model_validate(earlier).groups[0].model_dump(mode="json")["excluded"] == kindless[0]["excluded"]
    with pytest.raises(ValidationError, match="records its kind from schema"):
        Candidate.model_validate({**earlier, "groups": data["groups"]})
    wrong = copy.deepcopy(data)
    other = {"login": "irreversible", "irreversible": "login"}
    wrong["groups"][0]["excluded"][0]["kind"] = other[wrong["groups"][0]["excluded"][0]["kind"]]
    with pytest.raises(ValueError, match="with its kinds and reasons"):
        check_catalog(Candidate.model_validate(wrong), CATALOG)


def test_a_full_arm_cannot_skip_a_task_of_the_set(candidate):
    data = _head_to_head(candidate, ("fastbrowse", "browser-use"))
    group = data["groups"][0]
    task = group["task_ids"][0]
    group["rows"] = [r for r in group["rows"] if not (r["arm"] == "fastbrowse" and r["task"] == task)]
    with pytest.raises(ValidationError, match="slots with no row"):
        Candidate.model_validate(data)


def test_a_head_to_head_without_fastbrowse_is_not_compared_with_one_that_had_it(candidate):
    published = Candidate.model_validate(_head_to_head(candidate, ("fastbrowse", "browser-use")))
    vendors = Candidate.model_validate(_head_to_head(candidate, ("browser-use", "browser-harness")))
    with pytest.raises(ValueError, match="no longer measures fastbrowse"):
        regressions(vendors, published)


@pytest.mark.parametrize("repeats", [1, 3])
def test_an_official_suite_records_its_repeats_and_requires_fastbrowse(candidate, repeats):
    group = candidate["groups"][2]
    group["repeats"] = repeats
    group["rows"] = [{**group["rows"][0], "task": t, "repeat": r} for t in group["task_ids"] for r in range(repeats)]
    candidate.pop("catalog_sha")
    candidate.update(schema_version=5, groups=[group])
    assert Candidate.model_validate(candidate).groups[0].repeats == repeats
    for row in group["rows"]:
        row["arm"] = "browser-use"
    with pytest.raises(ValidationError, match="bu-bench must measure fastbrowse"):
        Candidate.model_validate(candidate)


def test_a_competitor_reference_holds_every_row_it_names(candidate):
    rows = [r for r in candidate["groups"][0]["rows"] if r["arm"] == "browser-use"]
    arm = {
        "arm": "browser-use",
        "vendor": "Browser Use",
        "measured_on": "2026-11-01",
        "version": "browser-use-sdk==3.12.1",
        "browser": "browser-use-hosted",
        "campaign_id": "refresh-1",
    }
    versions = {r["task"]: 1 for r in rows}
    body = {
        "catalog_sha256": candidate["catalog_sha256"],
        "judge_policy": "browser-internal-opus-v4",
        "task_versions": versions,
        "arms": [arm],
        "rows": rows,
    }
    benchmarks.CompetitorReference.model_validate(body)
    with pytest.raises(ValidationError):
        benchmarks.CompetitorReference.model_validate({**body, "arms": []})


def test_a_group_never_mixes_timing_bases(candidate):
    """One rule for every arm: rows on two clocks are refused, whichever arm or reference they came from."""
    data = copy.deepcopy(candidate)
    del data["groups"][0]["rows"][-1]["timing_basis"]
    data.pop("catalog_sha")
    data["schema_version"] = 5
    with pytest.raises(ValidationError, match="different bases"):
        Candidate.model_validate(data)


def test_a_new_schema_row_must_record_its_timing_basis(candidate):
    data = copy.deepcopy(candidate)
    for group in data["groups"]:
        for row in group["rows"]:
            del row["timing_basis"]
    with pytest.raises(ValidationError, match="must record its timing basis"):
        Candidate.model_validate(data)
    # The Ultrafast group's current pairing is schema 7's, so the older schema reads the other groups.
    older = [g for g in data["groups"] if g["id"] != "internal-ultrafast"]
    Candidate.model_validate({**_before_catalog_commit(data), "schema_version": 5, "groups": _before_kinds(older)})


def test_only_the_session_ready_clock_can_be_published(candidate):
    data = copy.deepcopy(candidate)
    data["groups"][0]["rows"][0]["timing_basis"] = "session-included"
    with pytest.raises(ValidationError):
        Candidate.model_validate(data)


def test_rows_without_a_timing_basis_keep_their_approved_bytes(candidate):
    data = copy.deepcopy(candidate)
    row = data["groups"][0]["rows"][0]
    del row["timing_basis"]
    dumped = Row.model_validate(row).model_dump()
    assert not {"timing_basis", "session_open_seconds", "session_close_seconds"} & dumped.keys()
    timed = Row.model_validate({**row, "timing_basis": TIMING_BASIS, "session_open_seconds": 1.5}).model_dump()
    assert timed["session_open_seconds"] == 1.5 and "session_close_seconds" not in timed


@pytest.mark.parametrize("count", [None, 0, 3])
def test_physical_call_count_basis_survives_candidate_reader(candidate: dict, count: int | None) -> None:
    row = candidate["groups"][0]["rows"][0]
    row.update(llm_calls=count, llm_calls_basis="physical_requests")
    parsed = Candidate.model_validate(candidate).groups[0].rows[0]
    assert parsed.llm_calls == count
    assert parsed.model_dump()["llm_calls_basis"] == "physical_requests"


def test_historical_call_basis_is_not_added_to_saved_rows(candidate: dict) -> None:
    parsed = Candidate.model_validate(candidate).groups[0].rows[0]
    assert parsed.llm_calls_basis is None
    assert "llm_calls_basis" not in parsed.model_dump()


@pytest.mark.parametrize("basis", ["physical_requests", "cost_lines"])
def test_explicit_call_basis_without_count_remains_unknown(candidate: dict, basis: str) -> None:
    row = candidate["groups"][0]["rows"][0]
    row.pop("llm_calls", None)
    row["llm_calls_basis"] = basis
    assert Candidate.model_validate(candidate).groups[0].rows[0].llm_calls is None


def _unjudge(candidate: dict, index: int, reason: str = "evidence-unavailable") -> dict:
    """Move one head-to-head row out of the score: a slot the judge could not judge."""
    group = candidate["groups"][0]
    row = group["rows"].pop(index)
    slot = {k: row[k] for k in ("task", "repeat", "arm")} | {"reason": reason}
    group.setdefault("unjudged", []).append(slot)
    return slot


def test_an_unjudged_slot_fills_its_place_in_the_grid_and_stays_out_of_the_rows(candidate):
    baseline = Candidate.model_validate(copy.deepcopy(candidate))
    slot = _unjudge(candidate, 0)
    published = Candidate.model_validate(candidate)
    assert [s.model_dump() for s in published.groups[0].unjudged] == [slot]
    regressions(published, baseline)
    group = candidate["groups"][0]
    group["unjudged"].append(dict(group["unjudged"][0]))
    with pytest.raises(ValidationError, match="slot with several rows"):
        Candidate.model_validate(candidate)


def test_a_group_names_the_runs_its_tasks_came_from(candidate):
    group = candidate["groups"][0]
    tasks = group["task_ids"]
    hosted = sorted({r["task"] for r in group["rows"] if r["arm"] == "browser-use"})
    older = {"run_id": "r1", "agent_sha": "c" * 40, "runner_sha": "c" * 40, "measured_on": "2026-11-08"}
    newest = {"run_id": "r2", "agent_sha": "a" * 40, "runner_sha": "b" * 40, "measured_on": "2026-11-09"}
    # fastbrowse takes one task from the newer run; Browser Use keeps the older run it was measured in.
    rival = older | {"arm": "browser-use", "tasks": hosted}
    group["sources"] = [
        newest | {"arm": "fastbrowse", "tasks": tasks[:1]},
        older | {"arm": "fastbrowse", "tasks": tasks[1:]},
        rival,
    ]
    published = Candidate.model_validate(candidate)
    assert [(s.run_id, s.arm) for s in published.groups[0].sources] == [
        ("r2", "fastbrowse"),
        ("r1", "fastbrowse"),
        ("r1", "browser-use"),
    ]
    # A group whose newest run is older than the candidate's build names that run's build.
    group["sources"] = [older | {"arm": "fastbrowse", "tasks": tasks}, rival]
    group["agent_sha"] = group["runner_sha"] = "c" * 40
    Candidate.model_validate(candidate)
    group["sources"] = [older | {"arm": "fastbrowse", "tasks": tasks[1:]}, rival]
    with pytest.raises(ValidationError, match="every task of fastbrowse exactly once"):
        Candidate.model_validate(candidate)
    group["sources"] = [older | {"arm": "fastbrowse", "tasks": tasks}, rival]
    group["agent_sha"] = "a" * 40
    with pytest.raises(ValidationError, match="newest source"):
        Candidate.model_validate(candidate)


def test_a_task_an_arm_cannot_run_is_listed_as_excluded_never_with_rows(candidate):
    """Each excluded entry stands for `repeats` failed attempts, so the grid holds rows, ungraded slots or an excluded
    entry for every arm and task, never two of them, and the entries are the catalog's with its reasons."""
    group = candidate["groups"][0]
    entry = group["excluded"][0]
    parsed = Candidate.model_validate(candidate)
    assert parsed.groups[0].model_dump(mode="json")["excluded"] == group["excluded"]
    check_catalog(parsed, CATALOG)
    assert "excluded" not in parsed.groups[1].model_dump(mode="json")
    for broken in (
        dict(group, excluded=[]),
        dict(group, rows=[*group["rows"], {**group["rows"][0], "arm": entry["arm"], "task": entry["task"]}]),
        dict(group, excluded=[{**entry, "arm": "fastbrowse"}]),
    ):
        with pytest.raises(ValidationError):
            Candidate.model_validate(candidate | {"groups": [broken, *candidate["groups"][1:]]})
    group["excluded"] = [{**entry, "reason": "another reason"}]
    with pytest.raises(ValueError, match="excluded tasks must be the catalog's"):
        check_catalog(Candidate.model_validate(candidate), CATALOG)


@pytest.mark.parametrize(
    "reason", ["needs a login/2FA", 'asks for an "answer"', "needs a login, none given \u00b2", "see example.com", ""]
)
def test_an_exclusion_reason_is_refused_where_the_site_would_refuse_it(reason):
    """The site parses a reason as plain words and punctuation with no slash or link, so the candidate fails here."""
    with pytest.raises(ValidationError):
        benchmarks.ExcludedTask(arm="browser-use", task="pypi-version", reason=reason)
    benchmarks.ExcludedTask(arm="browser-use", task="pypi-version", reason="needs login credentials: none (100%)")


def test_explicit_interruption_clock_retains_outcome_group(candidate):
    data = copy.deepcopy(candidate)
    row = data["groups"][0]["rows"][0]
    row.update(
        timing_basis="physical-attempt-wall-time",
        timing_note="Includes dispatch and admission interruptions",
        physical_runs=2,
        seconds=340.3,
    )
    parsed = Candidate.model_validate(data)
    assert parsed.groups[0].rows[0].seconds == 340.3
    assert {r.timing_basis for r in parsed.groups[0].rows} == {TIMING_BASIS, "physical-attempt-wall-time"}


@pytest.mark.parametrize("missing", ["timing_note", "physical_runs"])
def test_interruption_clock_requires_note_and_retry_count(candidate, missing):
    row = copy.deepcopy(candidate["groups"][0]["rows"][0])
    row.update(
        timing_basis="physical-attempt-wall-time",
        timing_note="Includes dispatch and admission interruptions",
        physical_runs=2,
    )
    if missing == "timing_note":
        row[missing] = None
    else:
        row[missing] = 1
    with pytest.raises(ValidationError, match="interruption note and retry count"):
        Row.model_validate(row)


@pytest.mark.parametrize("field", ["session_open_seconds", "session_close_seconds"])
def test_physical_clock_rejects_partial_phase_totals(candidate, field):
    row = copy.deepcopy(candidate["groups"][0]["rows"][0])
    row.update(timing_basis="physical-attempt-wall-time", timing_note="Dispatch interruption", physical_runs=2)
    row[field] = 0.1
    with pytest.raises(ValidationError, match="without phase totals"):
        Row.model_validate(row)


def test_a_candidate_names_its_catalog_commit_from_the_catalog_commit_schema(candidate):
    """The site reads the catalog at `catalog_sha`, so a current candidate must name it and an older one cannot."""
    without = _before_catalog_commit(candidate)
    with pytest.raises(ValidationError, match="names its catalog commit"):
        Candidate.model_validate(without)
    older = {**candidate, "schema_version": benchmarks.CATALOG_COMMIT_SCHEMA - 1}
    with pytest.raises(ValidationError, match="names its catalog commit"):
        Candidate.model_validate(older)
    with pytest.raises(ValidationError, match="names its catalog commit"):
        Candidate.model_validate({**older, "catalog_sha": None})
    with pytest.raises(ValidationError, match="names its catalog commit"):
        Candidate.model_validate({**candidate, "catalog_sha": None})
    # A candidate before schema 9 is written without the key, so it reads back.
    data = [g for g in without["groups"] if g["id"] != "internal-ultrafast"]
    parsed = Candidate.model_validate({**without, "schema_version": 5, "groups": data})
    assert Candidate.model_validate_json(parsed.model_dump_json()) == parsed
