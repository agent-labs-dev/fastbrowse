"""Form-associated custom fields retain the labels supplied by their ElementInternals."""

import os
import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]


@pytest.mark.parametrize("wrapped", [False, True])
def test_form_associated_custom_field_keeps_its_label(wrapped: bool) -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    source = (ROOT / "crates/fastbrowse-browser/js/page_world.js").read_text()
    snapshot = (ROOT / "crates/fastbrowse-browser/js/snapshot.js").read_text()
    field = '<x-field id="account" role="textbox" tabindex="0" style="display:block;width:200px;height:40px"></x-field>'
    label = '<label for="account">Account number</label>'
    markup = f"<label>Account number{field}</label>" if wrapped else label + field
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(executable_path=chrome, args=["--no-sandbox"])
        try:
            page = browser.new_page()
            cdp = page.context.new_cdp_session(page)
            cdp.send(
                "Runtime.evaluate",
                {
                    "expression": "const fastbrowse_test = ((page) => { 'use strict'; "
                    "const own = {__proto__: null}; "
                    "return mode => page(mode, 'review-ask', 'review-reply', own); })("
                    + source
                    + "); fastbrowse_test('install')",
                },
            )
            page.set_content(
                markup
                + """<script>
                customElements.define('x-field', class extends HTMLElement {
                  static formAssociated = true;
                  #internals = this.attachInternals();
                  get labels() { return this.#internals.labels; }
                  get value() { return ''; }
                });
                </script>"""
            )
            marked = cdp.send(
                "Runtime.evaluate",
                {"expression": "fastbrowse_test('listeners')", "includeCommandLineAPI": True},
            )
            assert "exceptionDetails" not in marked, marked
            frame = cdp.send("Page.getFrameTree")["frameTree"]["frame"]["id"]
            world = cdp.send("Page.createIsolatedWorld", {"frameId": frame, "worldName": "fastbrowse-read"})
            result = cdp.send(
                "Runtime.evaluate",
                {
                    "expression": snapshot
                    + "('snapshot', null, {ask:'review-ask', reply:'review-reply', unread:'listeners unread'})",
                    "contextId": world["executionContextId"],
                    "returnByValue": True,
                },
            )
            assert "exceptionDetails" not in result, result
            controls = result["result"]["value"]["controls"]
            assert [(control["role"], control["label"]) for control in controls] == [("textbox", "Account number")]
        finally:
            browser.close()
