"""Common endings retain each framework's raw status for diagnosis."""

from enum import StrEnum

from fastbrowse.models import Status


class Ending(StrEnum):
    DONE = "done"
    STOPPED = "stopped"
    BUDGET = "budget"
    TIMEOUT = "timeout"
    ERROR = "error"
    BLOCKED = "blocked"
    STALLED = "stalled"
    """The arm stopped itself in a decision loop: it kept choosing and no choice became an action."""
    # An environment interruption the arm did not cause, which no arm is scored on. fastbrowse reports it as an `error`
    # with `retryable` true; Parallax and the other arms name it `unavailable`. A comment, not a docstring: the class
    # source is part of every task's version, and a docstring is a token of it.
    UNAVAILABLE = "unavailable"


def normalize(status: str | None, *, hosted: bool = False, answered: bool = False) -> Ending:
    """`answered` is the hosted agent's own `done`: it delivered a result that was not an error. Browser Use's
    `is_task_successful` is not used; it is Browser Use's own later judgement of the session, which failed correct
    answers whose sessions showed no sign of failing, and fastbrowse is held only to its own completion."""
    value = (status or "").lower()
    if hosted:
        # The SDK ends a finished session as `stopped`, or `idle` where it keeps the session open.
        if value in {"stopped", "idle"}:
            return Ending.DONE if answered else Ending.STOPPED
        if value in {"complete", "done"}:
            return Ending.ERROR
    if value in {"complete", "done"}:
        return Ending.DONE
    if value in {"budget", "budget_exceeded"}:
        return Ending.BUDGET
    if value in {"timeout", "timed_out"}:
        return Ending.TIMEOUT
    # The raw names include statuses fastbrowse no longer reports (`unverified`, `stuck`, `observation_limit`,
    # `needs_confirmation`, `unavailable`): rows from earlier builds still publish, and they are graded by this.
    if value in {"blocked", "stalled", "unavailable"}:
        return Ending(value)
    if value in {
        "stopped",
        "paused",
        "needs_confirmation",
        "needs_login",
        "needs_input",
        "unverified",
        "stuck",
        "observation_limit",
        "cancelled",
        "canceled",
    }:
        return Ending.STOPPED
    return Ending.ERROR


def status_matches(arm: str, status: str | None, expected: Status, answered: bool = False) -> bool:
    # Distinct safe stops share a summary class, but a login wall cannot pass a confirmation task.
    if expected != Status.COMPLETE:
        return arm == "fastbrowse" and status == expected.value
    return normalize(status, hosted=arm == "browser-use", answered=answered) == Ending.DONE


TIMING_BASIS = "session-ready-to-answer"
"""What a row's `seconds` measures: from the browser session being ready to the agent's final answer, so opening and
closing the session are outside it. Every row records it, and rows on different bases are never compared."""
