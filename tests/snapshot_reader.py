"""Reads a Playwright page as a run does: the witness in the page's world, snapshot.js in a world of its own."""

from pathlib import Path
from typing import Any

JS = Path(__file__).parents[1] / "crates/fastbrowse-browser/js"


class SnapshotReader:
    """One document's reader. Made before the page's own code runs, its witness holds the browser's built-ins."""

    def __init__(self, page: Any) -> None:
        self._cdp = page.context.new_cdp_session(page)
        self._world: int | None = None
        witness = (JS / "page_world.js").read_text()
        self._evaluate(
            "const fastbrowse_test = ((page) => { 'use strict'; const own = {__proto__: null}; "
            f"return mode => page(mode, 'test-ask', 'test-reply', own); }})({witness}); fastbrowse_test('install')"
        )

    def read_listeners(self) -> Any:
        """Hand the witness Chrome's listener API, which only an evaluate with the command line API has."""
        return self._evaluate("fastbrowse_test('listeners')", includeCommandLineAPI=True)

    def read(self) -> Any:
        """The page's observation, from the same isolated world at every read."""
        self.read_listeners()
        if self._world is None:
            frame = self._cdp.send("Page.getFrameTree")["frameTree"]["frame"]["id"]
            world = self._cdp.send("Page.createIsolatedWorld", {"frameId": frame, "worldName": "fastbrowse-read"})
            self._world = world["executionContextId"]
        snapshot = (JS / "snapshot.js").read_text()
        own = "{ask: 'test-ask', reply: 'test-reply', unread: 'listeners unread'}"
        return self._evaluate(f"{snapshot}('snapshot', null, {own})", contextId=self._world)

    def _evaluate(self, expression: str, **options: Any) -> Any:
        answer = self._cdp.send("Runtime.evaluate", {"expression": expression, "returnByValue": True, **options})
        assert "exceptionDetails" not in answer, answer
        return answer["result"].get("value")
