"""Selections in separate shadow editors need different addresses, even for identical text."""

import os
import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]


@pytest.mark.parametrize(
    "markup", ['<input value="same words">', "<div contenteditable>same words</div>", "<p>same words</p>"]
)
def test_selection_places_distinguish_identical_shadow_editors(markup: str) -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    snapshot = (ROOT / "crates/fastbrowse-browser/js/snapshot.js").read_text()
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(
            executable_path=chrome,
            args=[
                "--no-sandbox",
                "--no-zygote",
                "--single-process",
                "--in-process-gpu",
                "--use-gl=angle",
                "--use-angle=swiftshader",
                "--enable-unsafe-swiftshader",
            ],
        )
        try:
            page = browser.new_page()
            page.set_content('<div id="first"></div><div id="second"></div>')
            page.evaluate(
                """markup => {
                    for (const host of document.querySelectorAll('body > div')) {
                        host.attachShadow({mode: 'open'}).innerHTML = markup;
                    }
                }""",
                markup,
            )
            observations = []
            for host in ["first", "second"]:
                page.evaluate(
                    """id => {
                        const editor = document.getElementById(id).shadowRoot.firstChild;
                        editor.focus();
                        if (editor.tagName === 'INPUT') editor.setSelectionRange(0, 4);
                        else getSelection().setBaseAndExtent(editor.firstChild, 0, editor.firstChild, 4);
                    }""",
                    host,
                )
                observations.append(page.evaluate(snapshot + "('snapshot', null, {listeners: null})"))
        finally:
            browser.close()
    first, second = observations
    assert first["selection"] == second["selection"] == "same"
    assert first["selection_place"] != second["selection_place"], (
        "Moving the selection to another shadow editor must identify its different keyboard target",
        first["selection_place"],
        second["selection_place"],
    )
    assert first["page_key"] != second["page_key"]
