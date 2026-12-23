"""Product results and action descriptions for Parallax's browser evidence."""

import json

from pydantic import JsonValue


def result_answer(answer: str | None, data: JsonValue | None) -> str | None:
    """The structured result is the submitted answer when the caller requested a schema."""
    return answer if data is None else json.dumps(data, ensure_ascii=False)


def step_action(operation: str, outcome: str | None, note: str | None) -> str:
    """Preserve whether an action ran and the product's reason when it did not."""
    action = operation if outcome is None else f"{operation} ({outcome})"
    return action if not note else f"{action}: {note}"


def turn_status(status: str, *, retryable: bool, failure_kind: str | None = None) -> str:
    """Parallax's turn status for a run's ending, given as its wire value.

    A campaign installs the build it measures over the harness's own fastbrowse, so an earlier build's statuses
    (`unavailable`, `unverified`, `stuck` and the rest) arrive here too, and so does a result with no `retryable`
    field. A retryable ending is an outage the run did not cause, whatever status carries it, which Parallax judges as
    no agent failure; every other ending except `error` is graded on its answer.

    A driver's give-up is the agent's own result, whatever it claims about the site: the product names a failure the
    site reported in `failure_kind` instead, so `Chat/give-up` means none was. Read as a fault, a give-up after wrong
    pagination was retried and its pass replaced the miss (#1878). A done sent again after its refusal
    (`Chat/repeated-done`) is the agent's own ending in the same way.
    """
    if failure_kind in ("Chat/give-up", "Chat/repeated-done"):
        return "done"
    if retryable or status == "unavailable":
        return "unavailable"
    return "error" if status == "error" else "done"
