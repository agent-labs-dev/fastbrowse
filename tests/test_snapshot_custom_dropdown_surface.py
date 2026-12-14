"""A custom dropdown's click surface is offered, and a layer the form covers is not (#1648)."""

import os
import shutil
from pathlib import Path

import pytest

ROOT = Path(__file__).parents[1]

# Discord's registration form: the focus target keeps the combobox role on a 0x0 box that ignores the pointer, the
# click surface is the pointer-styled box around it, and empty full-viewport layer containers that listen for clicks
# sit under the form.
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


def test_zero_box_combobox_leaves_its_click_surface_and_covered_layers_are_not_buttons() -> None:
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
    assert [role for role, _ in offered] == ["textbox", "button", "button", "button"], offered
    assert all(name in label for (_, label), name in zip(offered[1:], NAMES, strict=True)), offered
