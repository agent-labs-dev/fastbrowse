"""The page models forbid unknown fields, so a field the Rust core sends and Python lacks fails the whole reply."""

import re
from pathlib import Path

import pytest
from pydantic import BaseModel

from fastbrowse import page

_CORE = (Path(__file__).parents[1] / "crates/fastbrowse-core/src/page.rs").read_text()
_AGENT_ONLY = {"already_read", "other_site"}
"""Marks a run puts on its own copy of a control; the page never sends them."""


@pytest.mark.parametrize("model", [page.Control, page.Observation, page.Tab, page.Dialog, page.Media])
def test_an_observation_model_has_every_field_the_core_sends(model: type[BaseModel]) -> None:
    struct = re.search(rf"^pub struct {model.__name__} \{{\n(.*?)^\}}", _CORE, re.MULTILINE | re.DOTALL)
    assert struct is not None
    sent = set(re.findall(r"^    pub (\w+):", struct[1], re.MULTILINE))
    assert sent - _AGENT_ONLY == set(model.model_fields)
