"""The release's package synchronization preserves rendered files when reusing its PR branch."""

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

REPO = Path(__file__).resolve().parent.parent

# GitHub's side of `createCommitOnBranch`: commits the additions on the branch, and refuses a head it is not at.
GH = """#!{python}
import base64, json, subprocess, sys

def git(*args, stdin=None):
    command = ["{git}", "--git-dir", "{remote}", "-c", "user.name=GitHub", "-c", "user.email=github@example.invalid"]
    return subprocess.run([*command, *args], input=stdin, capture_output=True, check=True).stdout.decode().strip()

if sys.argv[1:3] == ["pr", "list"]:
    print(123)
elif sys.argv[1:3] == ["api", "graphql"]:
    commit = json.load(sys.stdin)["variables"]["input"]
    ref, head = "refs/heads/" + commit["branch"]["branchName"], commit["expectedHeadOid"]
    git("read-tree", head)
    for file in commit["fileChanges"]["additions"]:
        blob = git("hash-object", "-w", "--stdin", stdin=base64.b64decode(file["contents"]))
        git("update-index", "--add", "--cacheinfo", "100644," + blob + "," + file["path"])
    made = git("commit-tree", git("write-tree"), "-p", head, "-m", commit["message"]["headline"])
    git("update-ref", ref, made, head)
else:
    sys.exit("unexpected gh call: " + " ".join(sys.argv[1:]))
"""


@pytest.mark.parametrize("existing_branch", [False, True], ids=["first-run", "rerun"])
def test_aur_sync_keeps_the_rendered_package(tmp_path: Path, existing_branch: bool) -> None:
    git = shutil.which("git")
    bash = shutil.which("bash")
    if git is None or bash is None or shutil.which("jq") is None:
        pytest.skip("the release shell regression needs Git, Bash and jq")

    def run_git(*args: str) -> str:
        return subprocess.run(
            [git, "-C", str(tmp_path), *args], capture_output=True, text=True, check=True
        ).stdout.strip()

    def run_remote(*args: str, preserve_newline: bool = False) -> str:
        output = subprocess.run(
            [git, "--git-dir", str(remote), *args], capture_output=True, text=True, check=True
        ).stdout
        return output if preserve_newline else output.strip()

    run_git("init", "-q", "-b", "main")
    run_git("config", "user.name", "Package fixture")
    run_git("config", "user.email", "fixture@example.invalid")
    run_git("config", "commit.gpgsign", "false")
    run_git("config", "core.hooksPath", str(tmp_path / "no-hooks"))
    package = tmp_path / "packaging" / "aur"
    package.mkdir(parents=True)
    for name in ("PKGBUILD", ".SRCINFO"):
        (package / name).write_text("old package\n")
    run_git("add", "packaging/aur")
    run_git("commit", "-qm", "fixture: old package")
    old = run_git("rev-parse", "HEAD")
    remote = tmp_path / "remote.git"
    run_git("init", "-q", "--bare", str(remote))
    run_git("remote", "add", "origin", str(remote))
    branch = "chore/aur-9.9.9"
    rendered = {"PKGBUILD": "new package\n", ".SRCINFO": "new metadata\n"}
    if existing_branch:
        run_git("checkout", "-qb", branch)
        for name, content in rendered.items():
            (package / name).write_text(content)
        run_git("add", "packaging/aur")
        run_git("commit", "-qm", "fixture: release package")
        run_git("push", "-q", "origin", branch)
    expected = run_git("rev-parse", "HEAD")
    run_git("checkout", "-q", "--detach", old)
    for name, content in rendered.items():
        (package / name).write_text(content)

    tools = tmp_path / "tools"
    tools.mkdir()
    # The step's own fetches and pushes run, all against the local bare repository.
    run_git("config", f"url.{remote}.insteadOf", "https://x-access-token:fixture@github.com/fixture/repository.git")
    (tools / "gh").write_text(GH.format(python=sys.executable, git=git, remote=remote))
    (tools / "gh").chmod(0o755)
    workflow = yaml.safe_load((REPO / ".github/workflows/release.yml").read_text())
    step = next(
        step for step in workflow["jobs"]["aur-sync"]["steps"] if step.get("name", "").startswith("Open the PR")
    )
    completed = subprocess.run(
        [bash, "-c", step["run"]],
        cwd=tmp_path,
        env=os.environ
        | {
            "PATH": str(tools) + os.pathsep + os.environ["PATH"],
            "TOKEN": "fixture",
            "VERSION": "9.9.9",
            "GITHUB_REPOSITORY": "fixture/repository",
        },
        capture_output=True,
        text=True,
    )
    assert completed.returncode == 0, completed.stdout + completed.stderr
    remote_head = run_remote("rev-parse", f"refs/heads/{branch}")
    if existing_branch:
        assert remote_head == expected, "a rerun must not replace the existing package commit"
    else:
        assert run_remote("rev-parse", f"{remote_head}^") == old, "the package commit must sit on the released commit"
    assert {
        name: run_remote("show", f"{remote_head}:packaging/aur/{name}", preserve_newline=True) for name in rendered
    } == rendered
