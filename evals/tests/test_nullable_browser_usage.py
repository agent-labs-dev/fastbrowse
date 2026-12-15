"""An unknown request count must survive Parallax's browser usage adapter."""

import pytest
from parallax.harnesses.browser.harnesses import _usage

BACKEND = {
    "model": None,
    "component": "llm",
    "input": 17,
    "output": 5,
    "requests": None,
    "images": 0,
    "cache_read": 0,
    "cache_write": 0,
    "cost_usd": 0.01,
    "source": "harness",
}
HOSTED = {
    "model": "llm",
    "component": "llm",
    "input": 17,
    "output": 5,
    "requests": None,
    "cost_usd": 0.01,
    "source": "harness",
}


@pytest.mark.parametrize("line", [BACKEND, HOSTED], ids=["backend", "hosted-api"])
def test_browser_adapter_keeps_a_usage_line_with_an_unreported_request_count(line: dict[str, object]) -> None:
    parsed = _usage([line], "test/model")

    assert len(parsed) == 1
    assert parsed[0].requests is None
    assert (parsed[0].input, parsed[0].output, parsed[0].cost_usd) == (17, 5, 0.01)
