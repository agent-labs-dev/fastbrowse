"""Drop the live view link of each cloud browser from the files a Parallax run wrote, before CI uploads them.

    python3 scripts/drop_live_links.py RUN_DIR...

A Browser Use live view link lets whoever holds it control the browser, so it is a credential, and a public
repository's artifacts are public. The fastbrowse arm records only the browser's id; Parallax's own arms record the
link beside it. The id stays: with the account's key it is enough to find the session.
"""

import hashlib
import json
import sys
from pathlib import Path


def without_links(value: object) -> object:
    """`value` with no `live_url` key at any depth."""
    if isinstance(value, dict):
        return {key: without_links(item) for key, item in value.items() if key != "live_url"}
    if isinstance(value, list):
        return [without_links(item) for item in value]
    return value


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def clean(path: Path) -> str | None:
    """Rewrite `path` without its links, and return the hash it had before, or None if it was left alone. A record that
    does not parse, as a killed run leaves, is dropped: nothing can say whether it holds a link."""
    text = path.read_text(encoding="utf-8", errors="replace")
    if "live_url" not in text:
        return None
    before = digest(path)
    lines = ".jsonl" in path.name
    kept = []
    # Not `splitlines`, which also splits at separators JSON allows inside a string.
    for record in text.split("\n") if lines else [text]:
        if "live_url" not in record:
            kept.append(record)
            continue
        try:
            # Non-ASCII stays escaped: a literal U+2028 would split the row for a reader that uses `splitlines`.
            kept.append(json.dumps(without_links(json.loads(record))))
        except (ValueError, RecursionError):
            # A raise here would stop the sweep and so withhold every file of the run.
            print(f"::warning::dropped an unreadable record of {path.name}")
    cleaned = "\n".join(kept)
    # A dropped last record takes the final newline with it, and a resumed run appends to this file.
    if lines and cleaned and not cleaned.endswith("\n"):
        cleaned += "\n"
    # A new file, not a write in place: a mirror's files are hard links to the run's own.
    path.unlink()
    path.write_text(cleaned, encoding="utf-8")
    return before


def reseal(path: Path, rewritten: dict[Path, str]) -> None:
    """Record in a Parallax run's seal the new hash of each file rewritten above. `parallax upload --resume` refuses a
    run whose files differ from its seal, and still does for a file that differed before it was rewritten."""
    sealed = json.loads(path.read_text(encoding="utf-8"))
    changed = [name for name, held in sealed["files"].items() if rewritten.get(path.parent / name) == held]
    if not changed:
        return
    for name in changed:
        sealed["files"][name] = digest(path.parent / name)
    # Replaced whole, as Parallax writes it: a run with no seal is never resumed, and a mirror's is a hard link.
    temporary = path.with_name(f".{path.name}.tmp")
    temporary.write_text(json.dumps(sealed, indent=2), encoding="utf-8")
    temporary.replace(path)


def main() -> None:
    for directory in sys.argv[1:]:
        root = Path(directory)
        rewritten = {
            path: before for path in sorted(root.rglob("*.json*")) if path.is_file() and (before := clean(path))
        }
        for seal in sorted(root.rglob("upload.json")):
            # A trial's workspace may hold files of the same names: only a run directory's own seal.
            if "trials" not in seal.relative_to(root).parts and (seal.parent / "manifest.json").is_file():
                reseal(seal, rewritten)


if __name__ == "__main__":
    main()
