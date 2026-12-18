"""Fail when the docs describe something the code does not have.

The README, `docs`, the skill and the SDK page are read by people and built into fastbrowse.ai, so a
sentence that names a flag, a setting, a status, an exit code or a file the repository no longer has is a
stale product claim the site publishes too. Prose checks elsewhere catch punctuation and wording; this
one catches a doc that has drifted from the code.
"""

from __future__ import annotations

import json
import posixpath
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Product copy. ADRs and retrieved evidence are records of a decision or a run, so they are not updated
# to match today's code and are not checked.
COPY = (
    "README.md",
    "CHANGELOG.md",
    "AGENTS.md",
    "CONTRIBUTING.md",
    "SECURITY.md",
    "docs/benchmarks.md",
    "docs/cli.md",
    "docs/data-sources.md",
    "docs/design.md",
    "docs/evals.md",
    "docs/how-it-works.md",
    "docs/jev.md",
    "docs/llm-providers.md",
    "docs/native-typesafe.md",
    "docs/skill.md",
    "docs/troubleshooting.md",
    "packages/sdk/README.md",
    "skills/fastbrowse/SKILL.md",
    "skills/fastbrowse/references/browser-access.md",
)

MEDIA_RECORD = "docs/assets/media.json"

CODE = ("src", "crates")
# Installed or built trees: what a dependency reads is not a setting this package has.
NOT_OURS = {".git", ".venv", "node_modules", "target", "dist", "build"}

FLAG = re.compile(r"--[a-z0-9][a-z0-9-]*")
# A flag exists when a parser declares it: argparse's `add_argument("--x", ...)` or the Rust CLI's
# `Opt::flag("--x")`. A flag named only in a docstring or an error message does not count.
FLAG_DECLARATION = re.compile(r'(?:add_argument\(\s*(?:"-[a-z]",\s*)?|Opt::[a-z]+\(\s*)"(--[a-z0-9][a-z0-9-]*)"')
ENV = re.compile(r"FASTBROWSE_[A-Z0-9_]+")
LINK = re.compile(r"\]\(([^)\s]+)")
STATUS_ROW = re.compile(r"^\| `([a-z_]+)` \| (\d+) \|", re.MULTILINE)
MEDIA = re.compile(r'!\[[^\]]*\]\(([^)\s]+)|<(?:img|video|source)[^>]*\bsrc(?:set)?="([^"]+)"')
TROUBLE_HEADING = re.compile(r"^## ([a-z_]+) \(exit (\d+)\)", re.MULTILINE)
STATUS_MEMBER = re.compile(r'^\s+([A-Z_]+) = "([a-z_]+)"', re.MULTILINE)
EXIT_ENTRY = re.compile(r"Status::([A-Za-z]+) => (\d+),")
CLI = "crates/fastbrowse-cli/src/cli.rs"
# The files that declare what the shipped command line takes: the flags, parsed here rather than read as text.
CLI_SURFACE = (
    "crates/fastbrowse-cli/src/cli.rs",
    "crates/fastbrowse-cli/src/argparse.rs",
    "crates/fastbrowse-cli/src/entry.rs",
    "crates/fastbrowse-cli/src/mcp/mod.rs",
)
STATUS_TABLE = "docs/cli.md"


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def code_text(root: Path) -> str:
    parts = []
    for name in CODE:
        for path in (root / name).rglob("*"):
            if path.suffix in {".py", ".rs", ".toml", ".json"} and path.is_file():
                parts.append(read(path))
    return "\n".join(parts)


def implementation_text(root: Path) -> str:
    """Everything that could read a setting: code, scripts, configuration and workflows, but no prose."""
    parts = []
    for path in root.rglob("*"):
        if NOT_OURS.intersection(path.relative_to(root).parts):
            continue
        if path.is_file() and path.suffix in {".py", ".rs", ".toml", ".sh", ".yml", ".ts", ".js"}:
            parts.append(read(path))
    return "\n".join(parts)


def statuses(root: Path) -> dict[str, str]:
    """Each status's wire name, keyed by its enum member."""
    models = read(root / "src/fastbrowse/models.py")
    body = models.split("class Status(StrEnum):", 1)[1].split("\nclass ", 1)[0]
    return dict(STATUS_MEMBER.findall(body))


def exit_codes(root: Path) -> dict[str, str]:
    """Each status's exit code, keyed by its enum member, as the CLI's `exit_code` maps it."""
    body = read(root / CLI).split("pub fn exit_code(", 1)[1].split("\n}", 1)[0]
    return {re.sub(r"(?<!^)(?=[A-Z])", "_", variant).upper(): code for variant, code in EXIT_ENTRY.findall(body)}


def check_flags(copy: dict[str, str], code: str) -> list[str]:
    """A flag in a README table is a flag the command line or the MCP server parses."""
    known = set(FLAG_DECLARATION.findall(code))
    problems = []
    for name, text in copy.items():
        for line in text.splitlines():
            if not line.startswith("| `--"):
                continue
            for flag in FLAG.findall(line):
                if flag not in known:
                    problems.append(f"{name}: `{flag}` is documented but no parser defines it")
    return problems


def check_env(copy: dict[str, str], implementation: str) -> list[str]:
    """A documented setting is one the package reads."""
    known = set(ENV.findall(implementation))
    problems = []
    for name, text in copy.items():
        for setting in sorted(set(ENV.findall(text))):
            if setting not in known:
                problems.append(f"{name}: {setting} is documented but nothing reads it")
    return problems


def check_statuses(root: Path, copy: dict[str, str]) -> list[str]:
    """The status table in docs/cli.md and the troubleshooting headings name every status, with its exit code."""
    names = set(statuses(root).values())
    codes = exit_codes(root)
    problems = [
        f"{CLI}: `{name}` has no exit code in `exit_code`"
        for member, name in statuses(root).items()
        if member not in codes
    ]

    reference = copy.get(STATUS_TABLE, "")
    rows = {name: code for name, code in STATUS_ROW.findall(reference)}
    for member, name in statuses(root).items():
        if name not in rows:
            problems.append(f"{STATUS_TABLE}: the status table has no row for `{name}`")
        elif member in codes and rows[name] != codes[member]:
            problems.append(f"{STATUS_TABLE}: `{name}` exits {rows[name]}, but the CLI exits {codes[member]}")
    for name in rows:
        if name not in names:
            problems.append(f"{STATUS_TABLE}: the status table documents `{name}`, which is not a status")

    headings = dict(TROUBLE_HEADING.findall(copy.get("docs/troubleshooting.md", "")))
    for member, name in statuses(root).items():
        # A run that finished is nothing to troubleshoot.
        if name == "complete":
            continue
        if name not in headings:
            problems.append(f"docs/troubleshooting.md: no section for `{name}`")
        elif member in codes and headings[name] != codes[member]:
            problems.append(
                f"docs/troubleshooting.md: `{name}` says exit {headings[name]}, but the CLI exits {codes[member]}"
            )
    return problems


def check_links(root: Path, copy: dict[str, str]) -> list[str]:
    """A relative link points at a file in this repository."""
    problems = []
    for name, text in copy.items():
        base = (root / name).parent
        for target in LINK.findall(text):
            if target.startswith(("http://", "https://", "#", "mailto:")):
                continue
            path = target.split("#")[0]
            if not path:
                continue
            if not (base / path).exists():
                problems.append(f"{name}: `{target}` does not exist")
    return problems


def check_changelog(root: Path, copy: dict[str, str]) -> list[str]:
    """A release publishes its changelog entry, so the version in the manifest has one."""
    version = re.search(r'^version = "([^"]+)"', read(root / "pyproject.toml"), re.MULTILINE)
    if version is None:
        return ["pyproject.toml: no version"]
    heading = f"## [{version.group(1)}]"
    if heading not in copy.get("CHANGELOG.md", ""):
        return [f"CHANGELOG.md: no `{heading}` entry for the version pyproject.toml declares"]
    return []


def media_references(sources: dict[str, str]) -> dict[str, list[str]]:
    """Each local media file the copy shows, with the files that show it."""
    found: dict[str, list[str]] = {}
    for name, text in sources.items():
        base = posixpath.dirname(name)
        for markdown, html in MEDIA.findall(text):
            target = markdown or html
            if not target or target.startswith(("http://", "https://", "data:")):
                continue
            for part in target.split(","):
                path = part.strip().split(" ")[0].split("#")[0]
                if path:
                    resolved = posixpath.normpath(posixpath.join(base, path)) if base else posixpath.normpath(path)
                    found.setdefault(resolved, []).append(name)
    return found


def surface(root: Path) -> set[str]:
    """The user-visible command line as items: each declared flag, status and exit code."""
    # Only the modules that build the command line `fastbrowse` ships. Every other `--flag` in the tree belongs to
    # an internal tool (the eval harness, an audit runner), and counting one here failed a recording that still
    # showed the same product whenever such a tool gained a switch.
    # A checkout may not carry every one of them, and a missing file declares no flag.
    items = {
        f"flag:{flag}"
        for name in CLI_SURFACE
        if (root / name).is_file()
        for flag in FLAG_DECLARATION.findall(read(root / name))
    }
    items |= {f"status:{member}={name}" for member, name in statuses(root).items()}
    items |= {f"exit:{member}:{code}" for member, code in exit_codes(root).items()}
    return items


def check_media(root: Path, copy: dict[str, str]) -> list[str]:
    """Every asset the copy shows exists, is not empty, and still shows only what we ship."""
    problems = []
    referenced = media_references(copy)
    for path, sources in sorted(referenced.items()):
        asset = root / path
        if not asset.exists():
            problems.append(f"{', '.join(sorted(set(sources)))}: `{path}` is shown but not in the repository")
        elif asset.stat().st_size == 0:
            problems.append(f"{path}: the file is empty")

    record = root / MEDIA_RECORD
    if referenced and not record.exists():
        problems.append(f"{MEDIA_RECORD}: media is shown in the copy, but no record says what it shows")
        return problems

    recorded = json.loads(read(record)).get("assets", {}) if record.exists() else {}
    now = surface(root)
    # An asset records the flags, statuses and exit codes it shows (none for a logo or a diagram that names
    # none). Only losing one of those makes it a picture of a product we no longer ship; a flag added elsewhere
    # does not touch it.
    for path in sorted(referenced):
        entry = recorded.get(path)
        if entry is None:
            problems.append(f"{MEDIA_RECORD}: no record for `{path}`")
            continue
        gone = sorted(set(entry.get("surface", [])) - now)
        if gone:
            problems.append(
                f"{MEDIA_RECORD}: `{path}` shows {', '.join(gone)}, which the command line no longer has, "
                "so it shows a product we no longer ship. Re-record it and update its `surface`"
            )
    for path in sorted(set(recorded) - set(referenced)):
        problems.append(f"{MEDIA_RECORD}: `{path}` is recorded but no copy shows it")
    return problems


def check(root: Path = ROOT) -> list[str]:
    copy = {name: read(root / name) for name in COPY if (root / name).exists()}
    missing = [name for name in COPY if not (root / name).exists()]
    problems = [f"{name}: listed as product copy but not in the repository" for name in missing]
    problems += check_links(root, copy)
    problems += check_flags(copy, code_text(root))
    # The changelog keeps old entries verbatim, so it still names settings a release removed.
    current = {name: text for name, text in copy.items() if name != "CHANGELOG.md"}
    problems += check_env(current, implementation_text(root))
    problems += check_statuses(root, copy)
    problems += check_changelog(root, copy)
    problems += check_media(root, copy)
    return problems


def write_record(root: Path = ROOT) -> None:
    """List each shown asset, keeping what it shows. A new asset starts with no surface: name what it shows."""
    copy = {name: read(root / name) for name in COPY if (root / name).exists()}
    record = root / MEDIA_RECORD
    existing = json.loads(read(record)).get("assets", {}) if record.exists() else {}
    assets = {}
    for path in sorted(media_references(copy)):
        entry = existing.get(path, {})
        entry.setdefault("surface", [])
        assets[path] = entry
    record.parent.mkdir(parents=True, exist_ok=True)
    record.write_text(json.dumps({"assets": assets}, indent=2) + "\n", encoding="utf-8")
    print(f"{MEDIA_RECORD}: {len(assets)} assets recorded")


def main() -> int:
    if "--write" in sys.argv:
        write_record()
        return 0
    problems = check()
    if problems:
        print("The docs disagree with the code:")
        for problem in problems:
            print(f"  {problem}")
        return 1
    print(f"{len(COPY)} product files match the code")
    return 0


if __name__ == "__main__":
    sys.exit(main())
