"""The doc check has to catch the drift it exists for, not just pass on a clean tree."""

import json
from pathlib import Path

from scripts.docs_sync import (
    check_changelog,
    check_env,
    check_flags,
    check_links,
    check_media,
    check_statuses,
)


def test_a_documented_flag_the_parser_lacks_is_reported() -> None:
    copy = {"README.md": "| `--ghost NAME` | nothing does this |\n"}
    assert check_flags(copy, 'Opt::value("--real")') == ["README.md: `--ghost` is documented but no parser defines it"]


def test_a_documented_flag_the_parser_has_passes() -> None:
    copy = {"README.md": "| `--real NAME` | the same thing |\n"}
    assert check_flags(copy, 'Opt::value("--real")') == []


def test_a_flag_named_only_in_prose_is_not_a_declared_flag() -> None:
    copy = {"README.md": "| `--gone` | removed |\n"}
    code = 'parser.add_argument("--kept")\nraise ValueError("--gone was removed")'
    assert check_flags(copy, code) == ["README.md: `--gone` is documented but no parser defines it"]


def test_an_argparse_declaration_defines_a_flag() -> None:
    copy = {"README.md": "| `--kept` | kept |\n"}
    assert check_flags(copy, 'parser.add_argument(\n        "--kept", action="store_true")') == []


def test_a_prose_mention_of_a_flag_is_not_a_table_claim() -> None:
    copy = {"README.md": "Pass the debugging flag to Chrome.\n"}
    assert check_flags(copy, "") == []


def test_a_setting_nothing_reads_is_reported() -> None:
    copy = {"README.md": "Set FASTBROWSE_GHOST to turn this on.\n"}
    assert check_env(copy, "FASTBROWSE_REAL") == ["README.md: FASTBROWSE_GHOST is documented but nothing reads it"]


def _status_repo(tmp_path: Path) -> Path:
    models = tmp_path / "src" / "fastbrowse" / "models.py"
    models.parent.mkdir(parents=True)
    models.write_text(
        "class Status(StrEnum):\n"
        '    COMPLETE = "complete"\n'
        '    STUCK = "stuck"\n'
        "\n"
        "\n"
        "class Other(StrEnum):\n"
        '    X = "x"\n',
        encoding="utf-8",
    )
    cli = tmp_path / "crates" / "fastbrowse-cli" / "src" / "cli.rs"
    cli.parent.mkdir(parents=True)
    cli.write_text(
        "pub fn exit_code(status: Status) -> i32 {\n    match status {\n        Status::Complete => 0,\n"
        "        Status::Stuck => 9,\n    }\n}\n",
        encoding="utf-8",
    )
    return tmp_path


def test_the_status_table_and_the_exit_codes_agree(tmp_path: Path) -> None:
    root = _status_repo(tmp_path)
    copy = {
        "docs/cli.md": "| Status | Exit |\n| `complete` | 0 |\n| `stuck` | 9 |\n",
        "docs/troubleshooting.md": "## stuck (exit 9)\n",
    }
    assert check_statuses(root, copy) == []


def test_a_status_missing_from_the_reference_table_is_reported(tmp_path: Path) -> None:
    root = _status_repo(tmp_path)
    copy = {"docs/cli.md": "| `complete` | 0 |\n", "docs/troubleshooting.md": "## stuck (exit 9)\n"}
    assert check_statuses(root, copy) == ["docs/cli.md: the status table has no row for `stuck`"]


def test_an_exit_code_that_drifted_from_the_cli_is_reported(tmp_path: Path) -> None:
    root = _status_repo(tmp_path)
    copy = {
        "docs/cli.md": "| `complete` | 0 |\n| `stuck` | 8 |\n",
        "docs/troubleshooting.md": "## stuck (exit 9)\n",
    }
    assert check_statuses(root, copy) == ["docs/cli.md: `stuck` exits 8, but the CLI exits 9"]


def test_a_status_with_no_exit_code_is_reported(tmp_path: Path) -> None:
    root = _status_repo(tmp_path)
    cli = root / "crates" / "fastbrowse-cli" / "src" / "cli.rs"
    cli.write_text(
        "pub fn exit_code(status: Status) -> i32 {\n    match status {\n        Status::Complete => 0,\n    }\n}\n",
        encoding="utf-8",
    )
    copy = {
        "docs/cli.md": "| `complete` | 0 |\n| `stuck` | 9 |\n",
        "docs/troubleshooting.md": "## stuck (exit 9)\n",
    }
    assert check_statuses(root, copy) == ["crates/fastbrowse-cli/src/cli.rs: `stuck` has no exit code in `exit_code`"]


def test_a_troubleshooting_section_that_drifted_is_reported(tmp_path: Path) -> None:
    root = _status_repo(tmp_path)
    copy = {
        "docs/cli.md": "| `complete` | 0 |\n| `stuck` | 9 |\n",
        "docs/troubleshooting.md": "## stuck (exit 7)\n",
    }
    assert check_statuses(root, copy) == ["docs/troubleshooting.md: `stuck` says exit 7, but the CLI exits 9"]


def test_a_relative_link_to_nothing_is_reported(tmp_path: Path) -> None:
    (tmp_path / "docs").mkdir()
    copy = {"README.md": "Read [the guide](docs/missing.md).\n", "docs/kept.md": "Nothing here.\n"}
    assert check_links(tmp_path, copy) == ["README.md: `docs/missing.md` does not exist"]


def test_a_relative_link_that_resolves_from_its_own_directory_passes(tmp_path: Path) -> None:
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs" / "kept.md").write_text("Kept.", encoding="utf-8")
    copy = {"docs/kept.md": "Read [the README](../README.md).\n"}
    (tmp_path / "README.md").write_text("Read me.", encoding="utf-8")
    assert check_links(tmp_path, copy) == []


def test_a_version_with_no_changelog_entry_is_reported(tmp_path: Path) -> None:
    (tmp_path / "pyproject.toml").write_text('[project]\nversion = "1.2.3"\n', encoding="utf-8")
    copy = {"CHANGELOG.md": "## [1.2.2]\n\n- Older.\n"}
    assert check_changelog(tmp_path, copy) == [
        "CHANGELOG.md: no `## [1.2.3]` entry for the version pyproject.toml declares"
    ]


def test_a_shown_asset_missing_from_the_repository_is_reported(tmp_path: Path) -> None:
    copy = {"README.md": "![a demo](docs/assets/demo.gif)\n"}
    problems = check_media(tmp_path, copy)
    assert any("docs/assets/demo.gif" in problem and "not in the repository" in problem for problem in problems)


def test_media_without_a_record_is_reported(tmp_path: Path) -> None:
    (tmp_path / "docs/assets").mkdir(parents=True)
    (tmp_path / "docs/assets/demo.gif").write_bytes(b"GIF89a")
    copy = {"README.md": "![a demo](docs/assets/demo.gif)\n"}
    problems = check_media(tmp_path, copy)
    assert any("no record" in problem for problem in problems)


def _checkout(root: Path, flags: list[str]) -> None:
    (root / "src/fastbrowse").mkdir(parents=True, exist_ok=True)
    (root / "src/fastbrowse/models.py").write_text('class Status(StrEnum):\n    COMPLETE = "complete"\n')
    (root / "crates/fastbrowse-cli/src").mkdir(parents=True, exist_ok=True)
    declared = "".join(f'Opt::flag("{flag}"),\n' for flag in flags)
    (root / "crates/fastbrowse-cli/src/cli.rs").write_text(
        declared + "pub fn exit_code(status: Status) -> i32 {\n    Status::Complete => 0,\n}\n"
    )


def _record(root: Path, shown: dict[str, list[str]]) -> dict[str, str]:
    (root / "docs/assets").mkdir(parents=True, exist_ok=True)
    assets = {}
    for name, items in shown.items():
        (root / "docs/assets" / name).write_bytes(b"GIF89a")
        assets[f"docs/assets/{name}"] = {"surface": items}
    (root / "docs/assets/media.json").write_text(json.dumps({"assets": assets}))
    return {"README.md": "".join(f"![x](docs/assets/{name})\n" for name in shown)}


def test_an_added_flag_leaves_every_recording_valid(tmp_path: Path) -> None:
    _checkout(tmp_path, ["--start", "--hosted"])
    copy = _record(tmp_path, {"demo.gif": ["flag:--start"], "logo.svg": []})
    assert check_media(tmp_path, copy) == []


def test_a_removed_flag_an_asset_shows_is_reported(tmp_path: Path) -> None:
    _checkout(tmp_path, ["--start"])
    copy = _record(tmp_path, {"demo.gif": ["flag:--start", "flag:--authorize"]})
    problems = check_media(tmp_path, copy)
    assert any("flag:--authorize" in problem and "demo.gif" in problem for problem in problems)


def test_a_renamed_flag_an_asset_shows_is_reported(tmp_path: Path) -> None:
    _checkout(tmp_path, ["--begin"])
    copy = _record(tmp_path, {"demo.gif": ["flag:--start"]})
    assert any("flag:--start" in problem for problem in check_media(tmp_path, copy))


def test_a_changed_exit_code_an_asset_shows_is_reported(tmp_path: Path) -> None:
    _checkout(tmp_path, ["--start"])
    copy = _record(tmp_path, {"demo.gif": ["exit:COMPLETE:1"]})
    assert any("exit:COMPLETE:1" in problem for problem in check_media(tmp_path, copy))


def test_a_logo_showing_nothing_never_fails(tmp_path: Path) -> None:
    _checkout(tmp_path, [])
    copy = _record(tmp_path, {"logo.svg": []})
    assert check_media(tmp_path, copy) == []


def test_a_relative_media_link_resolves_from_its_doc_directory(tmp_path: Path) -> None:
    (tmp_path / "docs/assets").mkdir(parents=True)
    (tmp_path / "docs/assets/loop.svg").write_text("<svg/>", encoding="utf-8")
    (tmp_path / "src/fastbrowse").mkdir(parents=True)
    (tmp_path / "src/fastbrowse/models.py").write_text('class Status(StrEnum):\n    COMPLETE = "complete"\n')
    (tmp_path / "crates/fastbrowse-cli/src").mkdir(parents=True)
    (tmp_path / "crates/fastbrowse-cli/src/cli.rs").write_text("pub fn exit_code(status: Status) -> i32 {\n}\n")
    (tmp_path / "docs/assets/media.json").write_text(
        '{"assets": {"docs/assets/loop.svg": {"surface": []}}}\n',
        encoding="utf-8",
    )
    copy = {"docs/how-it-works.md": "![loop](assets/loop.svg)\n"}
    assert check_media(tmp_path, copy) == []
