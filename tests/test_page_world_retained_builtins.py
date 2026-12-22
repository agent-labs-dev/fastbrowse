"""The document-start witness keeps its built-ins when its listener API is read later."""

import os
import shutil

import pytest

from tests.snapshot_reader import SnapshotReader


@pytest.mark.parametrize("method", ["getOwnPropertyDescriptor", "setPrototypeOf"])
def test_listener_setup_uses_the_builtins_saved_at_document_start(method: str) -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(executable_path=chrome, args=["--no-sandbox"])
        try:
            page = browser.new_page()
            reader = SnapshotReader(page)
            # Page code runs between document-start installation and the lazy command-line API read.
            page.evaluate(f"Object.{method} = () => {{ throw new Error('page replacement was used'); }}; void 0")
            assert reader.read_listeners() == 0
        finally:
            browser.close()
