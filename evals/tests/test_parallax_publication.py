import itertools
import json
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from fastbrowse.evals.benchmarks import SCHEMA, Candidate, check_catalog
from fastbrowse.evals.catalog import CATALOG, eligible
from fastbrowse.evals.catalog import PATH as CATALOG_PATH
from parallax.models import (
    Area,
    CostSource,
    HarnessKind,
    Isolation,
    Maturity,
    RunManifest,
    Split,
    TrajectoryStatus,
    TrialResult,
    Usage,
    Verdict,
    WebIsolation,
)
from parallax.provenance import Provenance, write
from parallax.task import source_tasks

from fastbrowse_evals.arms import binding, invocations
from fastbrowse_evals.publication import (
    VERIFICATION_MARKER,
    _measured_identity,
    _required_task_ids,
    _sources,
    candidate_from_runs,
    main,
    physical_attempts,
    public_arm,
    trial_result_to_row,
)
from fastbrowse_evals.versions import task_version

AGENT_SHA = "a" * 40
RUNNER_SHA = "b" * 40


CATALOG_SHA = "c" * 40
"""The commit a test candidate names for its catalog: any commit, since only the site reads the catalog there."""


def result(
    task_id: str,
    repeat: int,
    *,
    attempt: int = 0,
    task_hash: str = "c" * 64,
    task_version: int = 1,
    details: dict[str, object] | None = None,
    harness_version: str = "test",
) -> TrialResult:
    return TrialResult(
        key=f"{task_id}-{repeat}",
        task_id=task_id,
        task_version=task_version,
        task_hash=task_hash,
        harness="fastbrowse",
        harness_version=harness_version,
        harness_kind=HarnessKind.OPEN,
        config_hash="d" * 64,
        model="test/model",
        actual_models=("test/model",),
        repeat=repeat,
        verdict=Verdict.PASS,
        xfail=False,
        score=1.0,
        invalid_reason=None,
        na_reason=None,
        status=TrajectoryStatus.COMPLETED,
        checks=(),
        usage=(
            Usage(
                model="test/model",
                component="llm",
                input=10,
                output=20,
                requests=2,
                cost_usd=0.01,
                source=CostSource.HARNESS,
            ),
        ),
        cost_usd=0.01,
        cost_source=CostSource.HARNESS,
        boot_ms=100,
        ttft_ms=200,
        wall_ms=1_500,
        agent_ms=1_000,
        latency_split=None,
        judge=("test/judge",),
        judge_same_family=True,
        web_isolation=WebIsolation.NONE,
        maturity=Maturity.CANDIDATE,
        split=Split.TUNE,
        area=Area.BROWSER,
        lite=False,
        dir=None,
        attempt=attempt,
        timing_basis="session-ready-to-answer",
        timing_breakdown={"open": 250.0, "agent": 1_000.0, "close": 250.0},
        cost_by_component={"agent": 0.01},
        details=details or {"status": "complete"},
        judge_identity="browser-evidence-v2",
    )


def test_measured_identity_is_the_newest_fastbrowse_run_and_keeps_earlier_builds() -> None:
    """A competitor measured by another runner, and a task kept from an earlier fastbrowse build, stay valid; the
    candidate names the build of the newest fastbrowse run."""
    newer = SimpleNamespace(path=Path("newer"), manifest=SimpleNamespace(created_at=datetime(2026, 11, 15, tzinfo=UTC)))
    older = SimpleNamespace(path=Path("older"), manifest=SimpleNamespace(created_at=datetime(2026, 11, 14, tzinfo=UTC)))
    competitor = SimpleNamespace(
        path=Path("competitor"), manifest=SimpleNamespace(created_at=datetime(2026, 11, 16, tzinfo=UTC))
    )
    fastbrowse_result = result("pypi-version", 0)
    selected = {
        ("internal-hosted", "fastbrowse", "pypi-version", 0): (newer, fastbrowse_result),
        ("internal-hosted", "fastbrowse", "pypi-open", 0): (older, result("pypi-open", 0)),
        ("internal-hosted", "browser-use-oss", "pypi-version", 0): (
            competitor,
            fastbrowse_result.model_copy(update={"harness": "browser-use-oss"}),
        ),
    }
    metadata = {
        Path("newer"): (AGENT_SHA, RUNNER_SHA, {}),
        Path("older"): ("e" * 40, RUNNER_SHA, {}),
        Path("competitor"): ("c" * 40, "d" * 40, {}),
    }
    assert _measured_identity(metadata, selected) == (AGENT_SHA, RUNNER_SHA)


def test_same_day_sources_are_ordered_by_when_the_runs_began_not_by_run_id() -> None:
    """A group names its first source's build, so two runs of one day must order by their full timestamps: an opaque run
    id that sorts the earlier run first would name the older harness."""
    morning = SimpleNamespace(
        path=Path("morning"),
        manifest=SimpleNamespace(run_id="z-morning", created_at=datetime(2026, 11, 14, 8, tzinfo=UTC)),
    )
    evening = SimpleNamespace(
        path=Path("evening"),
        manifest=SimpleNamespace(run_id="a-evening", created_at=datetime(2026, 11, 14, 20, tzinfo=UTC)),
    )
    selected = {
        ("internal-fastbrowse", "fastbrowse", "pypi-version", 0): (morning, result("pypi-version", 0)),
        ("internal-fastbrowse", "fastbrowse", "pypi-open", 0): (evening, result("pypi-open", 0)),
    }
    metadata = {Path("morning"): ("e" * 40, "1" * 40, {}), Path("evening"): ("f" * 40, "2" * 40, {})}
    sources = _sources("internal-fastbrowse", selected, metadata)
    assert [(s.run_id, s.runner_sha) for s in sources] == [("a-evening", "2" * 40), ("z-morning", "1" * 40)]


def test_measured_identity_ignores_older_unselected_fastbrowse_run() -> None:
    current = SimpleNamespace(
        path=Path("current"), manifest=SimpleNamespace(created_at=datetime(2026, 11, 14, tzinfo=UTC))
    )
    selected = {("internal-fastbrowse", "fastbrowse", "pypi-version", 0): (current, result("pypi-version", 0))}
    metadata = {
        Path("current"): (AGENT_SHA, RUNNER_SHA, {}),
        Path("old"): ("c" * 40, "d" * 40, {}),
    }
    assert _measured_identity(metadata, selected) == (AGENT_SHA, RUNNER_SHA)


def test_trial_result_to_row_keeps_typed_measurements_and_retries() -> None:
    first = result("pypi-version", 0)
    retry = result("pypi-version", 0, attempt=1)

    row = trial_result_to_row(first, attempts=(first, retry))

    assert row.task == "pypi-version"
    assert row.arm == "fastbrowse"
    assert row.completed is True
    assert row.seconds == 2.0
    assert row.dollars == 0.02
    assert row.physical_runs == 2
    assert row.input_tokens == 20
    assert row.output_tokens == 40
    assert row.timing_basis == "session-ready-to-answer"
    assert row.session_open_seconds == 0.5
    assert row.session_close_seconds == 0.5


def test_trial_result_to_row_maps_jev_and_llm_usage_separately() -> None:
    trial = result("pypi-version", 0).model_copy(
        update={
            "usage": (
                Usage(
                    model="compose",
                    component="llm",
                    input=10,
                    output=20,
                    requests=3,
                    cost_usd=0.01,
                    source=CostSource.HARNESS,
                ),
                Usage(
                    model="action",
                    component="jev",
                    input=4,
                    output=8,
                    requests=2,
                    cost_usd=0.002,
                    source=CostSource.HARNESS,
                ),
            )
        }
    )

    row = trial_result_to_row(trial)

    assert row.llm_calls == 3
    assert row.jev_calls == 2


def test_unreported_request_count_publishes_as_none_not_zero() -> None:
    usage = Usage(model="m", component="llm", input=1, output=1, requests=None, cost_usd=0.0, source=CostSource.HARNESS)
    row = trial_result_to_row(result("pypi-version", 0).model_copy(update={"usage": (usage,)}))

    assert row.llm_calls is None
    assert row.llm_calls_basis is None


def test_browser_harness_is_public_only_on_its_pinned_model_or_none() -> None:
    from fastbrowse_evals.arms import public_arm as arm_for

    assert arm_for("browser-harness", "openai/gpt-6-luna") == "browser-harness"
    assert arm_for("browser-harness", None) == "browser-harness"
    assert arm_for("browser-harness", "anthropic/claude-haiku-5.5") is None
    assert arm_for("fastbrowse", "test/model") == "fastbrowse"


def test_agent_browser_is_a_one_model_arm_beside_browser_harness() -> None:
    from fastbrowse_evals.arms import public_arm as arm_for
    from fastbrowse_evals.catalog import ARMS

    assert arm_for("agent-browser", "openai/gpt-6-luna") == "agent-browser"
    assert arm_for("agent-browser", "anthropic/claude-haiku-5.5") is None
    assert not ARMS["agent-browser"].default
    assert [(b.harness, b.model) for b in invocations(["agent-browser"])] == [("agent-browser", "openai/gpt-6-luna")]


def test_browser_use_1_luna_arm_runs_the_parallax_harness() -> None:
    from fastbrowse_evals.arms import public_arm as arm_for
    from fastbrowse_evals.catalog import ARMS

    for name in ("browser-use-1-luna",):
        assert arm_for(name, "openai/gpt-6-luna") == name
        assert arm_for(name, "anthropic/claude-haiku-5.5") is None
        assert not ARMS[name].default
        assert [(b.harness, b.model) for b in invocations([name])] == [(name, "openai/gpt-6-luna")]


def test_cua_codex_runs_its_pinned_model() -> None:
    from fastbrowse_evals.arms import public_arm as arm_for
    from fastbrowse_evals.catalog import ARMS

    assert [(b.harness, b.model) for b in invocations(["cua-codex"])] == [("cua-codex", "openai/gpt-6-luna")]
    assert arm_for("cua-codex", "openai/gpt-6-luna") == "cua-codex"
    assert arm_for("cua-codex", None) == "cua-codex"
    assert arm_for("cua-codex", "anthropic/claude-haiku-5.5") is None
    assert "openai/gpt-6-luna" in ARMS["cua-codex"].pin


def test_public_arm_maps_parallax_competitor_identity() -> None:
    cloud = result("pypi-version", 0).model_copy(update={"harness": "browser-use-cloud"})
    ultrafast = cloud.model_copy(update={"model": "bu-ultrafast"})
    diagnostic = cloud.model_copy(update={"harness": "cua-codex"})

    assert public_arm(cloud) == "browser-use"
    assert public_arm(ultrafast) == "browser-use-ultrafast"
    assert public_arm(diagnostic) is None


def test_arm_table_binds_public_ultrafast_to_its_harness_and_model() -> None:
    ultrafast = binding("browser-use-ultrafast")

    assert (ultrafast.harness, ultrafast.model) == ("browser-use-cloud", "bu-ultrafast")
    assert invocations(["browser-use-ultrafast"]) == (ultrafast,)


def test_status_mapping_keeps_hosted_terminal_outcomes_out_of_failure_statuses() -> None:
    for status in ("stuck", "needs_login"):
        terminal = result("pypi-version", 0, details={"status": status})
        row = trial_result_to_row(terminal)
        assert row.status == status
        assert row.completed is False
    stuck = result("pypi-version", 0, details={"status": "stuck"})
    invalid = stuck.model_copy(update={"verdict": Verdict.INVALID, "invalid_reason": "environment interruption: site"})
    with pytest.raises(ValueError, match="invalid has no public row"):
        trial_result_to_row(invalid)
    ungraded = stuck.model_copy(update={"verdict": Verdict.UNGRADED})
    with pytest.raises(ValueError, match="ungraded has no public row"):
        trial_result_to_row(ungraded, official=True)
    with pytest.raises(ValueError, match="not a valid Status"):
        trial_result_to_row(result("pypi-version", 0, details={"status": "unknown"}))


def test_missing_task_version_is_not_defaulted() -> None:
    with pytest.raises(KeyError, match="no pinned version"):
        task_version("missing-task", {})


def _support(
    run: Path,
    manifest: RunManifest,
    *,
    agent_sha: str = AGENT_SHA,
    runner_sha: str = RUNNER_SHA,
    group: str = "internal-fastbrowse",
) -> None:
    write(
        run,
        Provenance(
            parallax_head="p" * 40,
            task_hashes=dict(manifest.tasks),
            judge_policy=manifest.grading_policy,
            extra={
                "fastbrowse.agent_sha": agent_sha,
                "fastbrowse.runner_sha": runner_sha,
                "fastbrowse.group": group,
            },
        ),
    )
    (run / VERIFICATION_MARKER).write_text(json.dumps({"verified": True, "run_id": manifest.run_id}) + "\n")


def test_synthetic_parallax_run_projects_to_a_candidate(tmp_path: Path) -> None:
    tasks = [task for suite in CATALOG.suites.values() for task in suite if task.arms]
    source_task_map = {task.id: task for task in source_tasks(source_names=("fastbrowse",))}
    run = tmp_path / "run"
    run.mkdir()
    manifest = RunManifest(
        run_id="synthetic-run",
        created_at=datetime(2026, 11, 13, tzinfo=UTC),
        parallax_version="2.0.0.dev23",
        harnesses=(),
        models=("test/model",),
        tasks=tuple((task.id, source_task_map[task.id].hash) for task in tasks),
        repeats=3,
        judge=("test/judge",),
        isolation=Isolation.HOST,
        selection="fastbrowse",
        grading_policy="browser-evidence-v2",
    )
    (run / "manifest.json").write_text(manifest.model_dump_json() + "\n")

    def measured(version: str) -> Candidate:
        (run / "results.jsonl").write_text(
            "".join(
                result(
                    task.id,
                    repeat,
                    task_hash=source_task_map[task.id].hash,
                    task_version=source_task_map[task.id].meta.version,
                    harness_version=version,
                ).model_dump_json()
                + "\n"
                for task in tasks
                for repeat in range(3)
            )
        )
        return candidate_from_runs([run], campaign_id="synthetic-campaign", catalog_sha=CATALOG_SHA)

    _support(run, manifest)
    # A run from before the harness reported its release recorded only the harness's name.
    assert measured("fastbrowse").groups[0].sources[0].version is None
    candidate = measured("fastbrowse==0.12.0")
    assert candidate.groups[0].sources[0].version == "fastbrowse==0.12.0"

    assert len(candidate.groups) == 1
    assert len(candidate.groups[0].rows) == len(tasks) * 3
    assert len(candidate.groups[0].sources) == 1
    assert candidate.groups[0].sources[0].run_id == "synthetic-run"
    assert candidate.groups[0].sources[0].tasks == sorted(task.id for task in tasks)
    check_catalog(candidate, CATALOG_PATH)

    duplicate = candidate_from_runs([run, run], campaign_id="synthetic-campaign", catalog_sha=CATALOG_SHA)
    assert len(duplicate.groups[0].rows) == len(tasks) * 3

    out = tmp_path / "candidate.json"
    assert (
        main(
            [
                str(run),
                "--campaign-id",
                "synthetic-campaign",
                "--catalog-sha",
                CATALOG_SHA,
                "--out",
                str(out),
            ]
        )
        == 0
    )
    written = json.loads(out.read_text())
    assert (written["schema_version"], written["catalog_sha"]) == (SCHEMA, CATALOG_SHA)


def test_official_run_uses_upstream_score_and_execution_completion(tmp_path: Path) -> None:
    task_ids = [f"bu-bench-task-{index:03d}" for index in range(200)]
    run = tmp_path / "official"
    run.mkdir()
    manifest = RunManifest(
        run_id="official-run",
        created_at=datetime(2026, 11, 13, tzinfo=UTC),
        parallax_version="2.0.0.dev23",
        harnesses=(),
        models=("test/model",),
        tasks=tuple((task_id, "c" * 64) for task_id in task_ids),
        repeats=1,
        judge=("test/judge",),
        isolation=Isolation.HOST,
        selection="bu-bench",
        grading_policy="bu-bench-upstream-v1",
    )
    (run / "manifest.json").write_text(manifest.model_dump_json() + "\n")
    (run / "results.jsonl").write_text(
        "".join(
            result(task_id, 0)
            .model_copy(
                update={
                    "task_id": task_id,
                    "score": 0.75,
                    "verdict": Verdict.FAIL,
                    "judge": ("test/judge",),
                    "judge_identity": "bu-bench-upstream-v1:bu-bench:judge-pinned:model-test/model",
                }
            )
            .model_dump_json()
            + "\n"
            for task_id in task_ids
        )
    )
    _support(run, manifest)

    candidate = candidate_from_runs([run], campaign_id="official-campaign", catalog_sha=CATALOG_SHA)

    assert len(candidate.groups) == 1
    group = candidate.groups[0]
    assert group.id == "bu-bench"
    assert group.metric == "weighted-rubric"
    assert len(group.rows) == 200
    assert group.rows[0].score == 0.75
    assert group.rows[0].completed is True
    assert group.rows[0].status == "complete"
    check_catalog(candidate, CATALOG_PATH)


def test_official_groups_use_their_own_tasks_and_ignore_a_thin_rerun(tmp_path: Path) -> None:
    def write_official_run(
        source: str, policy: str, count: int, *, repeats: int = 1, name: str = "run", day: int = 13
    ) -> Path:
        task_ids = [f"{source}-task-{index:03d}" for index in range(count)]
        run = tmp_path / f"{source}-{name}"
        run.mkdir()
        manifest = RunManifest(
            run_id=f"{source}-{name}",
            created_at=datetime(2026, 11, day, tzinfo=UTC),
            parallax_version="2.0.0.dev23",
            harnesses=(),
            models=("test/model",),
            tasks=tuple((task_id, "c" * 64) for task_id in task_ids),
            repeats=repeats,
            judge=("test/judge",),
            isolation=Isolation.HOST,
            selection=source,
            grading_policy=policy,
        )
        (run / "manifest.json").write_text(manifest.model_dump_json() + "\n")
        rows = []
        for task_id, repeat in itertools.product(task_ids, range(repeats)):
            rows.append(
                result(task_id, repeat)
                .model_copy(
                    update={
                        "task_id": task_id,
                        "score": 0.75 if policy == "bu-bench-upstream-v1" else 1.0,
                        "judge_identity": f"{policy}:judge-pinned:model-test/judge",
                    }
                )
                .model_dump_json()
            )
        (run / "results.jsonl").write_text("\n".join(rows) + "\n")
        _support(run, manifest)
        return run

    bu_run = write_official_run("bu-bench", "bu-bench-upstream-v1", 200, repeats=3)
    thin = write_official_run("bu-bench", "bu-bench-upstream-v1", 1, name="thin", day=14)
    mind2web_run = write_official_run("online-mind2web", "online-mind2web-upstream-v1", 300)

    candidate = candidate_from_runs(
        [bu_run, thin, mind2web_run], campaign_id="official-campaign", catalog_sha=CATALOG_SHA
    )

    groups = {group.id: group for group in candidate.groups}
    assert len(groups["bu-bench"].task_ids) == 200
    assert [source.run_id for source in groups["bu-bench"].sources] == ["bu-bench-run"]
    assert len(groups["online-mind2web"].task_ids) == 300
    assert set(groups["bu-bench"].task_ids).isdisjoint(groups["online-mind2web"].task_ids)


@pytest.mark.parametrize("skipped", [False, True], ids=["not-applicable-rows", "skipped"])
def test_a_competitor_measured_later_by_another_runner_joins_the_candidate(tmp_path: Path, skipped: bool) -> None:
    """The group names its newest source's build, the candidate its newest fastbrowse run's, and the competitor's own
    status words ("done") never reach fastbrowse's status vocabulary. A task the catalog excludes the arm from is
    excluded with the catalog's reason whether the run recorded it as not applicable or, as a campaign does, skipped
    it and left no row."""
    source_task_map = {task.id: task for task in source_tasks(source_names=("fastbrowse",))}
    task_ids = sorted(_required_task_ids("internal-hosted"))

    catalog = {task.id: task for suite in CATALOG.suites.values() for task in suite}

    def parallax_run(name: str, day: int, harness: str, model: str, status: str, **support: str) -> Path:
        own = {task_id for task_id in task_ids if eligible(harness, catalog[task_id])}
        ran = sorted(own) if skipped else task_ids
        run = tmp_path / name
        run.mkdir()
        manifest = RunManifest(
            run_id=name,
            created_at=datetime(2026, 11, day, tzinfo=UTC),
            parallax_version="2.0.0.dev29",
            harnesses=(),
            models=(model,),
            tasks=tuple((task_id, source_task_map[task_id].hash) for task_id in ran),
            repeats=3,
            judge=("test/judge",),
            isolation=Isolation.HOST,
            selection="fastbrowse",
            grading_policy="browser-evidence-v2",
        )
        (run / "manifest.json").write_text(manifest.model_dump_json() + "\n")
        (run / "results.jsonl").write_text(
            "".join(
                result(
                    task_id,
                    repeat,
                    task_hash=source_task_map[task_id].hash,
                    task_version=source_task_map[task_id].meta.version,
                    details={"status": status},
                )
                .model_copy(
                    update={"harness": harness, "model": model}
                    if task_id in own
                    else {
                        "harness": harness,
                        "model": model,
                        "verdict": Verdict.NA,
                        # Parallax names only the capability the harness lacks; the catalog's reason is published.
                        "na_reason": "requires credentials",
                    }
                )
                .model_dump_json()
                + "\n"
                for task_id in ran
                for repeat in range(3)
            )
        )
        _support(run, manifest, group="internal-hosted", **support)
        return run

    fastbrowse = parallax_run("fastbrowse-run", 15, "fastbrowse", "test/model", "complete")
    competitor = parallax_run(
        "oss-run", 16, "browser-use-oss", "bu-fast", "done", agent_sha="c" * 40, runner_sha="d" * 40
    )

    candidate = candidate_from_runs([fastbrowse, competitor], campaign_id="mixed-builds", catalog_sha=CATALOG_SHA)

    (group,) = candidate.groups
    assert (candidate.agent_sha, candidate.runner_sha) == (AGENT_SHA, RUNNER_SHA)
    assert (group.agent_sha, group.runner_sha) == ("c" * 40, "d" * 40)
    assert {source.arm for source in group.sources} == {"fastbrowse", "browser-use-oss"}
    assert {row.status for row in group.rows if row.arm == "browser-use-oss"} == {"complete"}
    assert {(e.arm, e.task): (e.kind, e.reason) for e in group.excluded} == {
        ("browser-use-oss", task_id): (
            catalog[task_id].excluded["browser-use-oss"].kind,
            catalog[task_id].excluded["browser-use-oss"].reason,
        )
        for task_id in task_ids
        if not eligible("browser-use-oss", catalog[task_id])
    }
    check_catalog(candidate, CATALOG_PATH)


def test_an_arm_on_a_model_pinning_harness_names_its_model() -> None:
    """Parallax refuses to plan a harness that pins a model without one, so an arm run alone must carry it."""
    from parallax.harnesses.base import load_harness

    cloud, oss = invocations(["browser-use", "browser-use-oss"])
    assert load_harness(cloud.harness).info.pins_model and load_harness(oss.harness).info.pins_model
    assert (cloud.model, oss.model) == ("bu-4.0", "bu-4.0")


def _fastbrowse_run(
    tmp_path: Path, name: str, day: int, task_ids: list[str], *, stale: str | None = None, repeats: int = 3
) -> Path:
    source_task_map = {task.id: task for task in source_tasks(source_names=("fastbrowse",))}
    hashes = {t: ("0" * 64 if t == stale else source_task_map[t].hash) for t in task_ids}
    run = tmp_path / name
    run.mkdir()
    manifest = RunManifest(
        run_id=name,
        created_at=datetime(2026, 11, day, tzinfo=UTC),
        parallax_version="2.0.0.dev32",
        harnesses=(),
        models=("test/model",),
        tasks=tuple(hashes.items()),
        repeats=repeats,
        judge=("test/judge",),
        isolation=Isolation.HOST,
        selection="fastbrowse",
        grading_policy="browser-evidence-v2",
    )
    (run / "manifest.json").write_text(manifest.model_dump_json() + "\n")
    (run / "results.jsonl").write_text(
        "".join(
            result(t, repeat, task_hash=hashes[t], task_version=source_task_map[t].meta.version).model_dump_json()
            + "\n"
            for t in task_ids
            for repeat in range(repeats)
        )
    )
    _support(run, manifest)
    return run


def test_a_changed_task_drops_only_its_own_earlier_rows(tmp_path: Path) -> None:
    tasks = [task for suite in CATALOG.suites.values() for task in suite if task.arms]
    changed = tasks[0].id

    earlier = _fastbrowse_run(tmp_path, "earlier", 14, [task.id for task in tasks], stale=changed)
    # The changed task's earlier rows no longer count, so the run alone leaves its slots unmeasured.
    with pytest.raises(ValueError, match=r"slots with no row \(first: "):
        candidate_from_runs([earlier], campaign_id="changed-task", catalog_sha=CATALOG_SHA)

    rerun = _fastbrowse_run(tmp_path, "rerun", 16, [changed])
    candidate = candidate_from_runs([earlier, rerun], campaign_id="changed-task", catalog_sha=CATALOG_SHA)
    assert len(candidate.groups[0].rows) == len(tasks) * 3
    check_catalog(candidate, CATALOG_PATH)


def test_a_task_comes_whole_from_the_newest_run_that_measured_it_in_full(tmp_path: Path) -> None:
    task_ids = [task.id for suite in CATALOG.suites.values() for task in suite if task.arms]
    task = task_ids[0]
    longer = _fastbrowse_run(tmp_path, "longer", 14, [task], repeats=10)
    whole = _fastbrowse_run(tmp_path, "whole", 15, task_ids)
    thin = _fastbrowse_run(tmp_path, "thin", 16, [task], repeats=1)

    (group,) = candidate_from_runs([longer, whole, thin], campaign_id="mixed", catalog_sha=CATALOG_SHA).groups

    assert [source.run_id for source in group.sources] == ["whole"]
    assert len(group.rows) == len(task_ids) * 3


def _retried_run(tmp_path: Path) -> tuple[Path, str]:
    tasks = [task for suite in CATALOG.suites.values() for task in suite if task.arms]
    source_task_map = {task.id: task for task in source_tasks(source_names=("fastbrowse",))}
    run = tmp_path / "run"
    run.mkdir()
    manifest = RunManifest(
        run_id="retried-run",
        created_at=datetime(2026, 11, 13, tzinfo=UTC),
        parallax_version="2.0.0.dev70",
        harnesses=(),
        models=("test/model",),
        tasks=tuple((task.id, source_task_map[task.id].hash) for task in tasks),
        repeats=3,
        judge=("test/judge",),
        isolation=Isolation.HOST,
        selection="fastbrowse",
        grading_policy="browser-evidence-v2",
    )
    (run / "manifest.json").write_text(manifest.model_dump_json() + "\n")
    first = tasks[0].id
    attempts = [
        result(
            task.id,
            repeat,
            task_hash=source_task_map[task.id].hash,
            task_version=source_task_map[task.id].meta.version,
        )
        for task in tasks
        for repeat in range(3)
    ]
    retry = attempts[0].model_copy(update={"attempt": 1, "agent_ms": 3_000, "wall_ms": 4_000})
    attempts.insert(1, retry)
    (run / "results.jsonl").write_text("".join(a.model_dump_json() + "\n" for a in attempts))
    _support(run, manifest)
    return run, first


def test_a_candidate_row_sums_every_attempt_of_a_retried_trial(tmp_path: Path) -> None:
    run, first = _retried_run(tmp_path)
    rows = candidate_from_runs([run], campaign_id="retried", catalog_sha=CATALOG_SHA).groups[0].rows
    row = next(r for r in rows if r.task == first and r.repeat == 0)
    assert row.physical_runs == 2
    assert row.seconds == 4.0


def test_physical_attempts_keep_ledger_order(tmp_path: Path) -> None:
    first = result("pypi-version", 0)
    retry = result("pypi-version", 0, attempt=1)
    run = tmp_path / "run"
    run.mkdir()
    (run / "results.jsonl").write_text("".join(a.model_dump_json() + "\n" for a in (retry, first)))
    attempts = physical_attempts(SimpleNamespace(path=run))["pypi-version-0"]
    assert [a.attempt for a in attempts] == [1, 0]
