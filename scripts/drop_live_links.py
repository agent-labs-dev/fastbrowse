"""Drop the live view link of each cloud browser from the files a Parallax run wrote, before CI uploads them.

    python3 scripts/drop_live_links.py RUN_DIR...

A Browser Use live view link lets whoever holds it control the browser, so it is a credential, and a public
repository's artifacts are public. The fastbrowse arm records only the browser's id; Parallax's own arms record the
link beside it. The id stays: with the account's key it is enough to find the session.
"""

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


def clean(path: Path) -> None:
    """Rewrite `path` without its links. A record that does not parse, as a killed run leaves, is dropped: nothing
    can say whether it holds a link."""
    text = path.read_text(encoding="utf-8", errors="replace")
    if "live_url" not in text:
        return
    lines = ".jsonl" in path.name
    kept = []
    # Not `splitlines`, which also splits at separators JSON allows inside a string.
    for record in text.split("\n") if lines else [text]:
        if "live_url" not in record:
            kept.append(record)
            continue
        try:
            kept.append(json.dumps(without_links(json.loads(record)), ensure_ascii=False))
        except json.JSONDecodeError:
            print(f"::warning::dropped an unreadable record of {path.name}")
    # A new file, not a write in place: a mirror's files are hard links to the run's own.
    path.unlink()
    path.write_text("\n".join(kept), encoding="utf-8")


def main() -> None:
    for directory in sys.argv[1:]:
        for path in sorted(Path(directory).rglob("*.json*")):
            if path.is_file():
                clean(path)


if __name__ == "__main__":
    main()
