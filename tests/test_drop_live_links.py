"""A run's files leave CI without the live view links of its cloud browsers."""

import json
import subprocess
import sys
from pathlib import Path

import pytest
import yaml
from parallax.track.upload import _inventory, seal

REPO = Path(__file__).resolve().parent.parent
LINK = "https://live.example/#wss=browser-1"


def clean(directory: Path) -> str:
    done = subprocess.run(
        [sys.executable, str(REPO / "scripts/drop_live_links.py"), str(directory)],
        capture_output=True,
        text=True,
        check=True,
    )
    return done.stdout


def test_every_row_and_trial_result_keeps_the_browser_id_and_loses_the_link(tmp_path: Path) -> None:
    row = {"task": "t", "details": {"browsers": [{"browser_id": "browser-1", "live_url": LINK}]}}
    plain = {"task": "u", "answer": "a\u2028b"}
    results = tmp_path / "results.jsonl"
    results.write_text("".join(json.dumps(item, ensure_ascii=False) + "\n" for item in (row, plain)))
    trial = tmp_path / "trials/t/0/result.json"
    trial.parent.mkdir(parents=True)
    trial.write_text(json.dumps(row, indent=2))
    clean(tmp_path)
    cleaned = {"task": "t", "details": {"browsers": [{"browser_id": "browser-1"}]}}
    assert [json.loads(line) for line in results.read_text().split("\n") if line] == [cleaned, plain]
    assert json.loads(trial.read_text()) == cleaned


def test_a_sealed_run_still_matches_its_seal(tmp_path: Path) -> None:
    """`parallax upload --resume` refuses a run whose files differ from the hashes its seal recorded."""
    run = tmp_path / "mirror-run"
    run.mkdir()
    (run / "manifest.json").write_text(json.dumps({"run_id": "r"}))
    (run / "results.jsonl").write_text(json.dumps({"live_url": LINK}) + "\n")
    (run / "untouched.json").write_text("{}")
    (run / "edited.json").write_text(json.dumps({"score": 0, "live_url": LINK}))
    # A workspace's own files of these names are no seal.
    workspace = run / "trials/t/0/workspace"
    workspace.mkdir(parents=True)
    (workspace / "manifest.json").write_text("{}")
    (workspace / "upload.json").write_text("{}")
    sealed = seal(run, dataset="d", note="n", meta={})
    (run / "untouched.json").write_text('{"edited": true}')
    (run / "edited.json").write_text(json.dumps({"score": 1, "live_url": LINK}))
    clean(tmp_path)
    now = _inventory(run)
    held = json.loads((run / "upload.json").read_text())["files"]
    assert held["results.jsonl"] == now["results.jsonl"] != sealed.files["results.jsonl"]
    # A file the sweep did not write keeps its sealed hash, so a change to it is still refused.
    assert held["untouched.json"] == sealed.files["untouched.json"] != now["untouched.json"]
    # So does one that was changed before the sweep rewrote it.
    assert held["edited.json"] == sealed.files["edited.json"] != now["edited.json"]


def test_a_record_cut_short_is_dropped_without_printing_it(tmp_path: Path) -> None:
    results = tmp_path / "results.jsonl"
    results.write_text('{"task": "t"}\n{"details": {"browsers": [{"live_url": "' + LINK)
    printed = clean(tmp_path)
    assert results.read_text() == '{"task": "t"}\n'
    assert LINK not in printed


@pytest.mark.parametrize("unreadable", ["9" * 5000, "[" * 100_000 + "]" * 100_000])
def test_a_record_python_cannot_load_does_not_stop_the_sweep(tmp_path: Path, unreadable: str) -> None:
    (tmp_path / "a.jsonl").write_text('{"live_url": ' + unreadable + "}\n")
    later = tmp_path / "b.json"
    later.write_text(json.dumps({"live_url": LINK}))
    clean(tmp_path)
    assert json.loads(later.read_text()) == {}


@pytest.mark.parametrize(
    ("workflow", "job", "uploads"),
    [
        ("benchmark-campaign", "campaign", 1),
        ("ci", "realsite", 1),
        ("official-benchmarks", "official", 2),
        ("paper-campaign", "run", 2),
    ],
)
def test_no_run_is_uploaded_unless_its_links_were_dropped(workflow: str, job: str, uploads: int) -> None:
    steps = yaml.safe_load((REPO / f".github/workflows/{workflow}.yml").read_text())["jobs"][job]["steps"]
    dropped = next(index for index, step in enumerate(steps) if step.get("id") == "links")
    assert "drop_live_links.py" in steps[dropped]["run"] and steps[dropped]["if"] == "always()"
    found = [(index, step) for index, step in enumerate(steps) if "upload-artifact" in step.get("uses", "")]
    assert len(found) == uploads
    for index, step in found:
        assert index > dropped
        assert "steps.links.outcome == 'success'" in step["if"] or "success()" in step["if"]
