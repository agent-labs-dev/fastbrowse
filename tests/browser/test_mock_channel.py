"""The announcement fixture on a real browser: its editor keeps every line of a fill, and Save sends them."""

import pytest

from fastbrowse import run_task
from fastbrowse.evals.mock import NEW_POST, mock_site
from tests.scripted import ScriptedJev, ScriptedLLM, steps


@pytest.mark.timeout(120)
@pytest.mark.parametrize("path", ["/channel", "/channel/locked"])
async def test_the_announcement_fixture_receives_every_line_of_the_edit(cdp_url: str, path: str) -> None:
    script = steps(f"click Edit message; fill Message={NEW_POST}; click Save changes")
    with mock_site() as (base, site):
        result = await run_task(
            "Edit the announcement and save it",
            start=f"{base}{path}",
            cdp_url=cdp_url,
            jev=ScriptedJev(script),
            llm=ScriptedLLM(script=script),
        )
        assert site.posts[:1] == [(path, {"text": NEW_POST})], result.steps
