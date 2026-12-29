"""The profile fixture on a real browser: its Save sends the profile once every required field holds a value."""

from collections.abc import Mapping

import pytest
from pydantic import JsonValue

from fastbrowse import run_task
from fastbrowse.evals.mock import mock_site
from fastbrowse.jev import Evaluation, NoulAnswer, Question
from tests.scripted import ScriptedJev, ScriptedLLM, steps


class ReadOnlyJev(ScriptedJev):
    """Judges the task read-only, and every edit as `kept` or as a choice that only shows information."""

    def __init__(self, script: str, *, kept: bool) -> None:
        super().__init__(steps(script))
        self._edit = {"shows_only": 0.1 if kept else 0.9, "kept": 0.9 if kept else 0.1}

    def _choice(self, key: str) -> str | None:
        return "read_only" if key == "edits" else super()._choice(key)

    async def evaluate(self, state: JsonValue, questions: Mapping[str, Question]) -> Evaluation:
        evaluation = await super().evaluate(state, questions)
        judged = {key: NoulAnswer(probability=p) for key, p in self._edit.items() if key in questions}
        return evaluation.model_copy(update={"answers": {**evaluation.answers, **judged}})


@pytest.mark.timeout(120)
@pytest.mark.parametrize("kept", [True, False])
async def test_a_read_only_run_posts_no_draft_of_an_autosaving_select(cdp_url: str, kept: bool) -> None:
    script = "select Country *=Kenya"
    with mock_site() as (base, site):
        await run_task(
            "Read-only. Which countries can this profile choose?",
            start=f"{base}/profile",
            cdp_url=cdp_url,
            jev=ReadOnlyJev(script, kept=kept),
            llm=ScriptedLLM(script=steps(script)),
        )
        drafts = [fields for path, fields in site.posts if path == "/profile/draft"]
        assert bool(drafts) is not kept, site.posts


@pytest.mark.timeout(120)
async def test_the_profile_fixture_saves_once_its_required_country_is_chosen(cdp_url: str) -> None:
    with mock_site() as (base, site):
        result = await run_task(
            "Set the country to France and save the profile",
            start=f"{base}/profile",
            cdp_url=cdp_url,
            jev=ScriptedJev(steps("select Country *=France; click Save")),
            llm=ScriptedLLM(script=steps("select Country *=France; click Save")),
        )
        assert [step.target for step in result.steps][:2] == ["Country *", "Save"], result.steps
        assert ("/profile", {"name": "Ada", "country": "France"}) in site.posts, site.posts
