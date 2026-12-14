"""A custom dropdown's click surface is offered, and a pointer-styled box in a shadow root still is (#1648)."""

import os
import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]

# Discord's registration form: the focus target keeps the combobox role on a 0x0 box that ignores the pointer, and the
# click surface is the pointer-styled box around it.
NAMES = ["Month", "Day", "Year"]
ROW = (
    '<div class="surface" onclick="0"><div class="focus" role="combobox" tabindex="0" aria-label="{name}"></div>'
    '<span class="value">{name}</span><svg aria-hidden="true" width="10" height="10"></svg></div>'
)
HTML = """
<style>
  body{margin:0}
  .layer{position:fixed;inset:0;z-index:0}
  form{position:relative;z-index:1;width:400px;min-height:100vh;margin:0 auto;background:#fff}
  .surface{display:flex;cursor:pointer;border:1px solid #888;height:40px;align-items:center;margin:6px 0}
  .focus{width:0;height:0;overflow:hidden;pointer-events:none;position:absolute}
  .value{flex:1}
</style>
<div class="layer" onclick="0"></div><div class="layer" onclick="0"></div><div class="layer" onclick="0"></div>
<form>
  <label>Email<input name="email"></label>
  {surfaces}
</form>
"""


def test_zero_box_combobox_leaves_its_click_surface_offered() -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    snapshot = (ROOT / "crates/fastbrowse-browser/js/snapshot.js").read_text()
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(executable_path=chrome, args=["--no-sandbox"])
        try:
            page = browser.new_page(viewport={"width": 1000, "height": 700})
            page.set_content(HTML.replace("{surfaces}", "".join(ROW.format(name=name) for name in NAMES)))
            observation = page.evaluate(snapshot + "('snapshot', null, {listeners: null})")
        finally:
            browser.close()
    offered = [(control["role"], control["label"]) for control in observation["controls"]]
    surfaces = [label for role, label in offered if role == "button" and any(name in label for name in NAMES)]
    assert len(surfaces) == len(NAMES), offered
    assert all(name in label for label, name in zip(surfaces, NAMES, strict=True)), offered


SHADOW = """
<div id="host"></div>
<script>
  const root = document.getElementById("host").attachShadow({mode: "open"});
  root.innerHTML = '<div style="cursor:pointer;height:40px;width:200px;border:1px solid #888">Pick a date</div>';
</script>
"""


def test_pointer_styled_box_in_a_shadow_root_is_offered() -> None:
    playwright = pytest.importorskip("playwright.sync_api")
    chrome = os.environ.get("FASTBROWSE_CHROME") or shutil.which("chromium") or shutil.which("google-chrome")
    if chrome is None:
        pytest.skip("Chrome is not installed")
    snapshot = (ROOT / "crates/fastbrowse-browser/js/snapshot.js").read_text()
    with playwright.sync_playwright() as runtime:
        browser = runtime.chromium.launch(executable_path=chrome, args=["--no-sandbox"])
        try:
            page = browser.new_page(viewport={"width": 1000, "height": 700})
            page.set_content(SHADOW)
            observation = page.evaluate(snapshot + "('snapshot', null, {listeners: null})")
        finally:
            browser.close()
    offered = [(c["role"], c["label"]) for c in observation["controls"]]
    assert offered == [("button", "Pick a date")], offered
