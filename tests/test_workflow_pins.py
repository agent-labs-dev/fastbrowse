"""The benchmark workflows refuse a campaign id or a pin that is not one whole value."""

import os
import shutil
import subprocess
from pathlib import Path

import pytest
import yaml

REPO = Path(__file__).resolve().parent.parent
SHA = "0123456789abcdef0123456789abcdef01234567"
WORKFLOWS = ("benchmark-campaign.yml", "official-benchmarks.yml")


def run_step(tmp_path: Path, workflow: str, name: str, env: dict[str, str]) -> tuple[int, str, str]:
    bash = shutil.which("bash")
    if bash is None:
        pytest.skip("the workflow steps need Bash")
    jobs = yaml.safe_load((REPO / ".github/workflows" / workflow).read_text())["jobs"]
    script = next(step["run"] for job in jobs.values() for step in job.get("steps", []) if step.get("name") == name)
    output = tmp_path / "github-output"
    output.touch()
    done = subprocess.run(
        [bash, "-e", "-c", script],
        cwd=REPO,
        env={"PATH": os.environ["PATH"], "GITHUB_OUTPUT": str(output), **env},
        capture_output=True,
        text=True,
        check=False,
    )
    return done.returncode, done.stdout, output.read_text()


@pytest.mark.parametrize("workflow", WORKFLOWS)
@pytest.mark.parametrize("pin", [f"{SHA}\n{SHA}", f"{SHA}\nother", SHA[:-1], SHA.upper()])
def test_a_harness_pin_that_is_not_one_sha_is_refused_before_any_output(
    tmp_path: Path, workflow: str, pin: str
) -> None:
    env = {"FASTBROWSE_REF": "HEAD", "HARNESS_SHA": pin}
    code, said, output = run_step(tmp_path, workflow, "Resolve the pins", env)
    assert code != 0 and output == ""
    assert "harness_sha must be a full 40 character lowercase commit SHA" in said


@pytest.mark.parametrize("workflow", WORKFLOWS)
def test_a_whole_harness_pin_is_passed_on(tmp_path: Path, workflow: str) -> None:
    env = {"FASTBROWSE_REF": "HEAD", "HARNESS_SHA": SHA}
    code, said, output = run_step(tmp_path, workflow, "Resolve the pins", env)
    assert code == 0, said
    assert f"harness_sha={SHA}\n" in output


@pytest.mark.parametrize(("name", "accepted"), [("release-1.2_a", True), ("release\nother", False), ("a b", False)])
def test_a_campaign_id_is_checked_whole_before_anything_is_paid_for(tmp_path: Path, name: str, accepted: bool) -> None:
    official = {"SUITE_SET": "all", "TASK_IDS": "", "REPEAT": "1", "WORKERS": "1"}
    campaign = {
        **{"GROUPS_CHOSEN": "all", "SUITES": "core", "REPEAT": "3", "SMOKE": "false", "PAYLOAD": "null"},
        **dict.fromkeys(("CANDIDATE_ONLY", "REFRESH"), "false"),
        **dict.fromkeys(("OFFICIAL_RUNS", "EXTRA_ARMS", "HEAD_TO_HEAD_ARMS", "ONLY", "RUN_CONCURRENCY"), ""),
    }
    for workflow, step, env in (
        ("official-benchmarks.yml", "Validate the dispatch", official),
        ("benchmark-campaign.yml", "Require the full comparison protocol", campaign),
    ):
        code, said, _ = run_step(tmp_path, workflow, step, {**env, "CAMPAIGN_ID": name})
        assert (code == 0) is accepted, said
        assert accepted or "campaign_id may hold only" in said
