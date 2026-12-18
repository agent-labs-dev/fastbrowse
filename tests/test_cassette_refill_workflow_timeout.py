"""GitHub's commit retry must fit inside the publisher's Actions deadline."""

import json
import subprocess
from pathlib import Path

import pytest
import yaml

from scripts import cassette_refill as refill

REPO = Path(__file__).resolve().parent.parent


@pytest.mark.parametrize(
    "headers",
    ["Retry-After: 1200", "X-Ratelimit-Remaining: 0\nX-Ratelimit-Reset: 2200"],
)
def test_publish_can_wait_for_github_before_retrying_a_commit(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, headers: str
) -> None:
    workflow = yaml.safe_load((REPO / ".github/workflows/cassette-refill.yml").read_text())
    deadline = workflow["jobs"]["publish"]["timeout-minutes"] * 60
    elapsed = 0.0
    calls = 0
    oid = "c" * 40

    def run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
        nonlocal calls
        calls += 1
        if calls == 1:
            return subprocess.CompletedProcess(
                command,
                1,
                stdout=f'HTTP/2.0 403 Forbidden\n{headers}\n\n{{"message":"API rate limit exceeded"}}',
                stderr="gh: API rate limit exceeded",
            )
        response = {"data": {"createCommitOnBranch": {"commit": {"oid": oid, "url": "u"}}}}
        return subprocess.CompletedProcess(command, 0, stdout="HTTP/2.0 200 OK\n\n" + json.dumps(response))

    def sleep(seconds: float) -> None:
        nonlocal elapsed
        elapsed += seconds
        assert elapsed < deadline, (
            f"Actions cancels publish after {deadline}s, before GitHub permits the retry at {elapsed}s"
        )

    monkeypatch.setattr(refill.subprocess, "run", run)
    monkeypatch.setattr(refill.time, "time", lambda: 1000.0)
    monkeypatch.setattr(refill.time, "sleep", sleep)
    head = tmp_path / "cassette.json"
    head.write_text("{}\n")
    change = refill.TaskChange("task", {"cassette.json": head})
    made = refill.commit_batch("owner/repo", "7", "branch", "a" * 40, "chore: refill", [change], "t", "c")
    assert made["oid"] == oid
    assert calls == 2
