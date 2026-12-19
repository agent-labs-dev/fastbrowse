"""The document-start witness keeps its built-ins when its listener API is read later."""

import os
import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]


@pytest.mark.parametrize("method", ["getOwnPropertyDescriptor", "setPrototypeOf"])
def test_listener_setup_uses_the_builtins_saved_at_document_start(method: str) -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    source = (ROOT / "crates/fastbrowse-browser/js/page_world.js").read_text()
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(executable_path=chrome, args=["--no-sandbox"])
        try:
            page = browser.new_page()
            cdp = page.context.new_cdp_session(page)
            installed = cdp.send(
                "Runtime.evaluate",
                {
                    "expression": "const fastbrowse_test = ((page) => { 'use strict'; "
                    "const own = {__proto__: null}; "
                    "return mode => page(mode, 'review-ask', 'review-reply', own); })("
                    + source
                    + "); fastbrowse_test('install')",
                },
            )
            assert "exceptionDetails" not in installed, installed
            # Page code runs between document-start installation and the lazy command-line API read.
            cdp.send(
                "Runtime.evaluate",
                {
                    "expression": f"Object.{method} = () => {{ throw new Error('page replacement was used'); }}; "
                    "void 0",
                },
            )
            marked = cdp.send(
                "Runtime.evaluate",
                {
                    "expression": "fastbrowse_test('listeners')",
                    "includeCommandLineAPI": True,
                    "returnByValue": True,
                },
            )
            assert "exceptionDetails" not in marked, marked
            assert marked["result"]["value"] == 0
        finally:
            browser.close()
