"""Form-associated custom fields retain the labels supplied by their ElementInternals."""

import os
import shutil

import pytest

from tests.snapshot_reader import SnapshotReader


@pytest.mark.parametrize("wrapped", [False, True])
def test_form_associated_custom_field_keeps_its_label(wrapped: bool) -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    field = '<x-field id="account" role="textbox" tabindex="0" style="display:block;width:200px;height:40px"></x-field>'
    label = '<label for="account">Account number</label>'
    markup = f"<label>Account number{field}</label>" if wrapped else label + field
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(executable_path=chrome, args=["--no-sandbox"])
        try:
            page = browser.new_page()
            reader = SnapshotReader(page)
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
            controls = reader.read()["controls"]
            assert [(control["role"], control["label"]) for control in controls] == [("textbox", "Account number")]
        finally:
            browser.close()
