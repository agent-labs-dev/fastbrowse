import hashlib
import json
from pathlib import Path

import pytest

from fastbrowse.evals.site_groups import GroupFacts, RunFacts, group_files, main

STAGED = Path("docs/results/benchmark-candidate.json")
PUBLISHED = Path("docs/results/benchmarks.json")
FACTS = RunFacts(run_on="2026-10-30", judge="anthropic/claude-opus-5.5")
PUBLISHED_ONLY = {"measured": None, "published": [{"system": "browser-use"}]}
CURRENT = {"live-suite": {"measured": {}}, "online-mind2web": PUBLISHED_ONLY, "bu-bench": PUBLISHED_ONLY}


def test_the_live_suite_names_the_head_to_head_group_and_its_exact_rows() -> None:
    content = STAGED.read_bytes()
    files = group_files(content, FACTS, CURRENT)
    candidate = json.loads(content)
    rows = f"data/benchmark-{candidate['campaign_id']}.json"
    assert set(files) == {rows, "data/benchmarks/live-suite.json", "data/benchmarks/live-suite-fastbrowse.json"}
    assert files[rows] == content
    live = json.loads(files["data/benchmarks/live-suite.json"])
    assert (live["tasks"], live["repeats"], live["published"]) == (None, None, [])
    assert live["measured"] == {
        "group": "internal-hosted",
        "campaign_id": candidate["campaign_id"],
        "agent_sha": candidate["agent_sha"],
        "candidate_sha256": hashlib.sha256(content).hexdigest(),
        "rows": rows,
        "run_on": "2026-10-30",
        "harness": f"fastbrowse-evals at {candidate['runner_sha'][:7]}",
        "judge": "anthropic/claude-opus-5.5",
        "systems": {"fastbrowse": "fastbrowse", "browser-use": "browser-use"},
        "cost_not_reported": [],
        "not_measured": [
            "browser-use-ultrafast",
            "browser-harness",
            "browser-use-oss",
            "agent-browser",
            "browser-use-1-luna",
        ],
    }


def test_each_card_names_the_harness_its_own_runs_were_measured_by() -> None:
    """A card shows the harness its group's runs were measured by, not the campaign's newest."""
    candidate = json.loads(STAGED.read_bytes())
    solo = next(g for g in candidate["groups"] if g["id"] == "internal-fastbrowse")
    older = {"run_id": "r1", "agent_sha": solo["agent_sha"], "runner_sha": "c" * 40, "measured_on": "2026-11-01"}
    solo["runner_sha"] = older["runner_sha"]
    solo["sources"] = [{**older, "arm": "fastbrowse", "tasks": sorted({r["task"] for r in solo["rows"]})}]
    files = group_files(json.dumps(candidate).encode(), FACTS, CURRENT)
    assert (
        json.loads(files["data/benchmarks/live-suite-fastbrowse.json"])["measured"]["harness"]
        == "fastbrowse-evals at ccccccc"
    )
    hosted = json.loads(files["data/benchmarks/live-suite.json"])["measured"]["harness"]
    assert hosted == f"fastbrowse-evals at {candidate['runner_sha'][:7]}"


def test_run_facts_from_before_the_group_recorded_its_harness_still_load() -> None:
    """Republishing an earlier campaign reads its run-facts, which carry the campaign-wide `harness` key."""
    old = '{"run_on":"2026-10-30","harness":"fastbrowse-evals at abc1234","judge":"j","groups":{}}'
    facts = RunFacts.model_validate_json(old)
    assert facts == RunFacts(run_on="2026-10-30", judge="j")
    with pytest.raises(ValueError):
        RunFacts.model_validate_json('{"run_on":"2026-10-30","judge":"j","groups":{},"unknown":"x"}')
    candidate = json.loads(STAGED.read_bytes())
    measured = json.loads(group_files(STAGED.read_bytes(), facts, CURRENT)["data/benchmarks/live-suite.json"])[
        "measured"
    ]
    assert measured["harness"] == f"fastbrowse-evals at {candidate['runner_sha'][:7]}"


def test_a_vendor_without_a_cost_or_without_rows_has_its_own_state() -> None:
    candidate = json.loads(STAGED.read_bytes())
    group = next(g for g in candidate["groups"] if g["id"] == "internal-hosted")
    group["rows"] = [{**row, "dollars": None} if row["arm"] == "browser-use" else row for row in group["rows"]]
    candidate["groups"] = [group]
    content = json.dumps(candidate).encode()
    live = json.loads(group_files(content, FACTS, CURRENT)["data/benchmarks/live-suite.json"])["measured"]
    assert live["systems"] == {"fastbrowse": "fastbrowse", "browser-use": "browser-use"}
    assert live["cost_not_reported"] == ["browser-use"]
    assert live["not_measured"] == [
        "browser-use-ultrafast",
        "browser-harness",
        "browser-use-oss",
        "agent-browser",
        "browser-use-1-luna",
    ]


def test_a_fastbrowse_only_campaign_has_its_own_card_and_writes_it_the_first_time() -> None:
    files = group_files(PUBLISHED.read_bytes(), FACTS, {**CURRENT, "live-suite": {"measured": None}})
    assert "data/benchmarks/live-suite.json" not in files
    alone = json.loads(files["data/benchmarks/live-suite-fastbrowse.json"])
    assert alone["measured"]["group"] == "internal-fastbrowse"
    assert alone["measured"]["systems"] == {"fastbrowse": "fastbrowse"}


def test_a_group_bound_to_an_earlier_campaign_is_refused() -> None:
    current = {**CURRENT, "bu-bench": {"measured": {"campaign_id": "earlier"}, "published": []}}
    with pytest.raises(ValueError, match="no figures yet for bu-bench"):
        group_files(STAGED.read_bytes(), FACTS, current)


def test_a_campaign_still_missing_a_group_the_site_shows_writes_nothing_and_says_so(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """A campaign's first run may measure one group and a later run the other; the first is not a failure."""
    held = tmp_path / "data" / "benchmarks" / "bu-bench.json"
    held.parent.mkdir(parents=True)
    held.write_text('{"measured": {"campaign_id": "earlier"}, "published": []}')
    facts = tmp_path / "facts.json"
    facts.write_text(FACTS.model_dump_json())
    main([str(STAGED), str(facts), str(tmp_path)])
    assert [p for p in (tmp_path / "data").rglob("*") if p.is_file()] == [held]
    assert "::warning title=Campaign not published yet::no figures yet for bu-bench" in capsys.readouterr().out


def test_a_missing_group_does_not_hide_a_fault_in_one_the_campaign_measured() -> None:
    candidate = json.loads(STAGED.read_bytes())
    solo = next(g for g in candidate["groups"] if g["id"] == "internal-fastbrowse")
    tasks = sorted({r["task"] for r in solo["rows"]})
    source = {"agent_sha": solo["agent_sha"], "runner_sha": "c" * 40, "measured_on": "2026-11-01", "arm": "fastbrowse"}
    solo["runner_sha"] = source["runner_sha"]
    solo["sources"] = [
        {**source, "run_id": f"r{i}", "version": f"fastbrowse==0.{i}.0", "tasks": part}
        for i, part in enumerate((tasks[:1], tasks[1:]))
    ]
    candidate["groups"] = [solo]
    with pytest.raises(ValueError, match="pinned to different versions"):
        group_files(json.dumps(candidate).encode(), FACTS, CURRENT)


def test_a_campaign_id_that_cannot_name_a_site_file_is_refused() -> None:
    candidate = json.loads(STAGED.read_bytes())
    candidate["campaign_id"] = "release:0.8.0"
    with pytest.raises(ValueError, match="cannot name a site data file"):
        group_files(json.dumps(candidate).encode(), FACTS, CURRENT)


def test_a_measured_official_group_keeps_only_vendor_rows_on_its_task_set() -> None:
    candidate = json.loads(STAGED.read_bytes())
    hosted = next(g for g in candidate["groups"] if g["id"] == "internal-hosted")
    tasks = [f"m2w-{i}" for i in range(300)]
    row = {"status": "complete", "completed": True, "seconds": 2.0, "dollars": 0.1, "physical_runs": 1}
    candidate["groups"] = [
        {
            **{k: hosted[k] for k in ("agent_sha", "runner_sha", "source_sha256", "limits")},
            "id": "online-mind2web",
            "metric": "full-task-success",
            "task_ids": tasks,
            "repeats": 1,
            "rows": [{**row, "task": t, "repeat": 0, "arm": "fastbrowse", "score": i % 2} for i, t in enumerate(tasks)],
        }
    ]
    same = {"system": "browser-use", "rows": [{"task": t, "score": 1} for t in reversed(tasks)]}
    other = {"system": "browser-use", "rows": [{"task": f"x-{t}", "score": 1} for t in tasks]}
    summary = {"system": "browser-use", "rows": None, "summary": {"attempts": 100, "passed": 78}}

    def published(*entries: dict) -> list:
        current = {
            **CURRENT,
            "live-suite": PUBLISHED_ONLY,
            "online-mind2web": {"measured": None, "published": list(entries)},
        }
        files = group_files(json.dumps(candidate).encode(), FACTS, current)
        return json.loads(files["data/benchmarks/online-mind2web.json"])["published"]

    assert published(same) == [same]
    assert published(other, summary) == []

    reference = {"system": "browser-use", "suite": "BU Bench V1", "summary": {"attempts": 100, "passed": 78}}
    facts = FACTS.model_copy(
        update={"groups": {"online-mind2web": GroupFacts(run_on="2026-10-29", judge="upstream judge")}}
    )
    current = {
        **CURRENT,
        "live-suite": PUBLISHED_ONLY,
        "online-mind2web": {"measured": None, "published": [], "reference": reference},
    }
    written = json.loads(
        group_files(json.dumps(candidate).encode(), facts, current)["data/benchmarks/online-mind2web.json"]
    )
    assert written["reference"] == reference
    assert (written["measured"]["run_on"], written["measured"]["judge"]) == ("2026-10-29", "upstream judge")


def test_the_live_suite_names_what_each_measured_system_ran() -> None:
    """The version and models each arm's source recorded reach the group file, so the site shows them from the data."""
    candidate = json.loads(STAGED.read_bytes())
    group = next(g for g in candidate["groups"] if g["id"] == "internal-hosted")
    run = {"run_id": "r1", "agent_sha": group["agent_sha"], "runner_sha": group["runner_sha"]}
    run["measured_on"] = "2026-11-01"

    def tasks(arm: str) -> list[str]:
        return sorted({r["task"] for r in group["rows"] if r["arm"] == arm})

    setup = {"version": "browser-use-sdk==3.12.1 API v4", "models": ["anthropic:claude-opus-4.7"]}
    group["sources"] = [
        {**run, "arm": "browser-use", "tasks": tasks("browser-use"), **setup},
        {**run, "arm": "fastbrowse", "tasks": tasks("fastbrowse")},
    ]
    live = json.loads(group_files(json.dumps(candidate).encode(), FACTS, CURRENT)["data/benchmarks/live-suite.json"])
    assert live["measured"]["setups"] == {"browser-use": setup}


def test_an_arm_pooled_from_several_runs_shows_every_model_and_refuses_split_versions() -> None:
    """A late rerun supplies some of an arm's tasks, so its setup is every source's, never only the newest one's."""
    candidate = json.loads(STAGED.read_bytes())
    group = next(g for g in candidate["groups"] if g["id"] == "internal-hosted")
    run = {"agent_sha": group["agent_sha"], "runner_sha": group["runner_sha"], "measured_on": "2026-11-01"}
    bu = sorted({r["task"] for r in group["rows"] if r["arm"] == "browser-use"})
    fb = sorted({r["task"] for r in group["rows"] if r["arm"] == "fastbrowse"})
    version = "browser-use-sdk==3.12.1 API v4"

    def write(late_version: str) -> dict:
        group["sources"] = [
            {**run, "run_id": "r2", "arm": "browser-use", "tasks": bu[:1], "version": late_version, "models": ["b"]},
            {**run, "run_id": "r1", "arm": "browser-use", "tasks": bu[1:], "version": version, "models": ["a"]},
            {**run, "run_id": "r1", "arm": "fastbrowse", "tasks": fb},
        ]
        files = group_files(json.dumps(candidate).encode(), FACTS, CURRENT)
        return json.loads(files["data/benchmarks/live-suite.json"])["measured"]["setups"]

    assert write(version) == {"browser-use": {"version": version, "models": ["b", "a"]}}
    with pytest.raises(ValueError, match="different versions"):
        write("browser-use-sdk==3.13.0 API v4")


def test_the_solo_group_an_earlier_release_published_becomes_the_previous_release() -> None:
    earlier = {"id": "live-suite-fastbrowse", "measured": {"campaign_id": "release-0.11.1"}, "published": []}
    files = group_files(STAGED.read_bytes(), FACTS, {**CURRENT, "live-suite-fastbrowse": earlier})
    assert json.loads(files["data/previous-release.json"]) == earlier
    assert files["data/previous-release.json"].endswith(b"\n")


def test_republishing_a_campaign_keeps_the_previous_release_the_site_already_holds() -> None:
    campaign = json.loads(STAGED.read_bytes())["campaign_id"]
    same = {"measured": {"campaign_id": campaign}, "published": []}
    unmeasured = {"measured": None, "published": []}
    for held in (same, unmeasured):
        files = group_files(STAGED.read_bytes(), FACTS, {**CURRENT, "live-suite-fastbrowse": held})
        assert "data/previous-release.json" not in files


def test_the_previous_release_rolls_only_when_the_solo_group_measures_another_release() -> None:
    """A competitor refresh is a new campaign of the same release, and rolling then compared the release with itself."""
    candidate = json.loads(STAGED.read_bytes())
    candidate["campaign_id"] = "comparison-0.12.0"
    group = next(g for g in candidate["groups"] if g["id"] == "internal-fastbrowse")
    group["sources"] = [
        {
            "run_id": "r1",
            "arm": "fastbrowse",
            "agent_sha": group["agent_sha"],
            "runner_sha": group["runner_sha"],
            "measured_on": "2026-11-28",
            "tasks": sorted({r["task"] for r in group["rows"] if r["arm"] == "fastbrowse"}),
            "version": "fastbrowse==0.12.0",
            "models": [],
        }
    ]
    content = json.dumps(candidate).encode()

    def rolled(campaign: str) -> bool:
        held = {"measured": {"campaign_id": campaign}, "published": []}
        return "data/previous-release.json" in group_files(content, FACTS, {**CURRENT, "live-suite-fastbrowse": held})

    assert not rolled("release-0.12.0")
    assert rolled("release-0.11.1")


def test_each_measured_group_shows_the_day_its_own_runs_measured_it() -> None:
    """A rerun of one group dates the campaign later; the other group's card keeps the day its runs were measured."""
    candidate = json.loads(STAGED.read_bytes())
    for group, day in (("internal-fastbrowse", "2026-11-26"), ("internal-hosted", "2026-11-27")):
        held = next(g for g in candidate["groups"] if g["id"] == group)
        run = {"agent_sha": held["agent_sha"], "runner_sha": held["runner_sha"]}
        held["sources"] = []
        for arm in sorted({r["arm"] for r in held["rows"]}):
            tasks = sorted({r["task"] for r in held["rows"] if r["arm"] == arm})
            held["sources"] += [
                {**run, "arm": arm, "run_id": "r1", "measured_on": "2026-11-25", "tasks": tasks[:1]},
                {**run, "arm": arm, "run_id": "r2", "measured_on": day, "tasks": tasks[1:]},
            ]
    files = group_files(json.dumps(candidate).encode(), FACTS.model_copy(update={"run_on": "2026-11-27"}), CURRENT)
    names = ("live-suite", "live-suite-fastbrowse")
    shown = {name: json.loads(files[f"data/benchmarks/{name}.json"])["measured"]["run_on"] for name in names}
    assert shown == {"live-suite": "2026-11-27", "live-suite-fastbrowse": "2026-11-26"}
