"""Run-level contracts: what a caller passes in and what a run returns."""

from __future__ import annotations

import asyncio
import base64
from collections.abc import Awaitable, Callable
from datetime import datetime
from enum import StrEnum
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, Literal, Protocol

from pydantic import BaseModel, BeforeValidator, ConfigDict, Field, JsonValue, PlainSerializer, ValidationInfo

if TYPE_CHECKING:
    from fastbrowse.protocol import CancellationReceipt


class Frozen(BaseModel):
    # A field's docstring is its description in `model_json_schema`, which embedders read.
    model_config = ConfigDict(frozen=True, extra="forbid", use_attribute_docstrings=True)


class Status(StrEnum):
    COMPLETE = "complete"
    """The driver called done and the finish checks accepted it, and the caller's `until` check (if any) passed."""
    NEEDS_LOGIN = "needs_login"
    """Authentication is required and no authorized credential covers this origin."""
    BLOCKED = "blocked"
    """The site stands in the way: a bot check, a step the site refuses, or a 403. No credential passes it."""
    NEEDS_INPUT = "needs_input"
    """A person has to act: give a missing value or file, or confirm an irreversible step the caller has not
    authorized, which the run stopped before having committed nothing. An upload over the configured size limit
    ends here too."""
    BUDGET_EXCEEDED = "budget_exceeded"
    """A resource limit was reached: steps, seconds, dollars, Jev or LLM calls, or a decision request's documented
    input. A missing cost that prevents enforcing the dollar cap ends here too."""
    CANCELLED = "cancelled"
    """Stopped before it finished, by its caller or by the user in the browser it drove."""
    ERROR = "error"
    """A model, browser or site failure. `retryable` says whether the same run later may pass."""


class Unavailable(RuntimeError):
    """A provider answered only with retryable statuses, or not at all, until its retries ran out."""


class ConfigurationError(RuntimeError):
    """A missing key or an invalid setting in the environment, reported without a traceback."""

    receipt: CancellationReceipt | None = None
    """Work already done before configuration prevented the run from continuing."""


class RecordingError(RuntimeError):
    """ffmpeg is missing. Later failures are logged instead: a video is never worth a run's result."""

    receipt: CancellationReceipt | None = None
    """Work and browser charges incurred before recording could start."""


class RunCancelled(asyncio.CancelledError):
    """A run that was cancelled, raised once its browser has closed. It is a `CancelledError`, so `asyncio`
    treats it as one, and `receipt` holds what the run did and spent before it stopped: the steps it reported,
    every known charge, an unpriced one as an `unknown` line, and its finished videos. A cancelled run proved
    nothing, so the receipt has no status and no answer."""

    def __init__(self, *args: object, receipt: CancellationReceipt) -> None:
        super().__init__(*args)
        self.receipt = receipt


class Operation(StrEnum):
    CLICK = "click"
    HOVER = "hover"
    DRAG = "drag"
    FILL = "fill"
    PRESS = "press"
    BLUR = "blur"
    SELECT = "select"
    ENTER = "enter"
    ESCAPE = "escape"
    SCROLL = "scroll"
    SCROLL_UP = "scroll_up"
    BACK = "back"
    SWITCH_TAB = "switch_tab"
    UPLOAD = "upload"
    DIALOG = "dialog"
    WAIT = "wait"
    READ = "read"
    DONE = "done"
    NAVIGATE = "navigate"


class Decider(StrEnum):
    """Who chose a step: the model (llm) or a rule in code. A run never writes jev."""

    LLM = "llm"
    JEV = "jev"
    CODE = "code"


class Refuser(StrEnum):
    """Who refused a step the run did not take: a rule in code, or the person the client asked."""

    CODE = "code"
    PERSON = "person"


class StepFailure(StrEnum):
    """A closed reason for a failed browser step; ``note`` remains diagnostic text."""

    MISSING_TARGET = "missing_target"
    TARGET_GONE = "target_gone"
    UNAUTHORIZED_ORIGIN = "unauthorized_origin"
    NAVIGATION_FAILED = "navigation_failed"
    DIALOG_INTERRUPTED = "dialog_interrupted"
    BROWSER_ERROR = "browser_error"


class StepOutcome(StrEnum):
    EXECUTED = "executed"
    COVERED = "covered"
    """The target was not the topmost element at its point; nothing was dispatched."""
    STALE = "stale"
    """The page changed between observation and dispatch; nothing was dispatched."""
    FAILED = "failed"
    REFUSED = "refused"
    """The run did not take the action: its authorization gate refused it or holds it for confirmation, as the step's
    note says; nothing was dispatched."""


class SourceControl(Frozen):
    role: str
    label: str
    context: str | None = None


# A link inside quoted page text: its text, where that text sits in `Capture.text` (code points, as `start` and `end`
# of the quote around it), and the address it leads to.
class Link(Frozen):
    text: str
    start: int = Field(ge=0)
    end: int = Field(ge=0)
    href: str


class Evidence(Frozen):
    source_id: str
    url: str
    frame_id: str | None
    captured_at: datetime
    capture_sha256: str
    start: int = Field(ge=0)
    end: int = Field(ge=0)
    quote: str
    complete_source: bool = False
    """The quote covers an entire downloaded text file, apart from surrounding whitespace."""
    control_context: SourceControl | None = None
    rendered_text: bool = True
    """False for typed DOM observations whose quote is not literal rendered page text."""
    heading_path: tuple[str, ...] = ()
    """The headings the quote sits under on the page: which record a bare "£10.69" is the price of."""
    capture_artifact: str | None = Field(default=None, exclude_if=lambda uri: uri is None)
    """The `uri` of the `capture` artifact holding the page text `start` and `end` index into, if one was kept."""
    links: tuple[Link, ...] = Field(default=(), exclude_if=lambda links: not links)
    """The links inside the quote and where each leads, which its text alone does not say."""


class Citation(Frozen):
    id: int = Field(ge=1)
    """The number used by this fact's links in the answer, stable within a run."""
    text: str
    url: str
    quote: str
    deep_link: str


class FactReader(StrEnum):
    CODE = "code"
    LLM_IMAGE = "llm_image"
    LLM_QUOTE = "llm_quote"


class StepFact(Frozen):
    text: str
    quote: str | None = None
    """None for a count, total or winner derived from other facts rather than read from the page."""
    url: str | None = None
    reader: FactReader
    deep_link: str | None = None


class StepChoice(Frozen):
    id: str
    role: str
    label: str
    """The label as the driver read it, with resolved secrets masked."""
    context: str | None = None
    """The card or row that tells this control from its twins, as the driver read it, with resolved secrets masked."""
    operations: tuple[Operation, ...]
    chosen: bool = False
    """Whether the driver acted on this control: the target, and for a drag the destination too."""


class ArtifactKind(StrEnum):
    DOWNLOAD = "download"
    SCREENSHOT = "screenshot"
    CAPTURE = "capture"


class Artifact(Frozen):
    kind: ArtifactKind
    name: str
    mime_type: str
    size_bytes: int = Field(ge=0)
    sha256: str
    uri: str
    """Reference returned by the caller's `ArtifactSink`; fastbrowse never keeps bytes past the run."""


class CostComponent(StrEnum):
    JEV = "jev"
    LLM = "llm"
    BROWSER = "browser"
    PROXY = "proxy"


class CostBasis(StrEnum):
    METERED = "metered"
    """Reported by the provider for this exact call."""
    ESTIMATED = "estimated"
    """Computed from token counts and a price table."""
    BOUNDED = "bounded"
    """No charge was reported, and `dollars` is the most the call could have cost: its model's whole context
    window at the highest token price any of its routes lists. Never less than the charge."""
    UNSETTLED = "unsettled"
    """The provider's figure so far, read before it finished metering: the final charge can be higher."""
    UNKNOWN = "unknown"
    """No charge information; never counted as zero."""


class LLMPurpose(StrEnum):
    COMPOSE = "compose"
    IMAGE_READ = "image_read"
    FILL = "fill"
    DATES = "dates"
    UNOBTAINABLE = "unobtainable"
    GROUPS = "groups"
    ACTION = "action"
    DECISION = "decision"


class JevPurpose(StrEnum):
    ACTION = "action"
    AUTHORIZATION = "authorization"
    VERIFY = "verify"
    TALLY_NEED = "tally_need"


class CostLine(Frozen):
    component: CostComponent
    basis: CostBasis
    dollars: float | None = Field(default=None, ge=0)
    purpose: LLMPurpose | None = None
    decision_purpose: JevPurpose | None = Field(default=None, exclude_if=lambda purpose: purpose is None)
    input_tokens: int = Field(default=0, ge=0)
    output_tokens: int = Field(default=0, ge=0)
    seconds: float | None = Field(default=None, ge=0)
    """Wall time of the call, retries included, or the time a metered browser was held. None when unknown."""
    physical_requests: int | None = Field(default=None, ge=0, exclude_if=lambda requests: requests is None)
    """Physical provider requests represented by this line; absent on historical receipts."""
    images: int | None = Field(default=None, ge=0, exclude_if=lambda images: images is None)
    """Images the call sent as Jev assets; absent for a call that sent none, and on historical receipts."""
    cache_read_tokens: int | None = Field(default=None, ge=0, exclude_if=lambda tokens: tokens is None)
    """Input tokens read from the provider's prompt cache; absent when it reports none, and on old receipts."""
    cache_write_tokens: int | None = Field(default=None, ge=0, exclude_if=lambda tokens: tokens is None)
    """Input tokens written to the provider's prompt cache; absent when it reports none, and on old receipts."""
    model: str | None = Field(default=None, exclude_if=lambda model: model is None)
    """The model that served the call, as the provider reported it; absent on historical receipts."""

    @property
    def label(self) -> str:
        if self.component == CostComponent.JEV and self.decision_purpose is not None:
            return f"{self.component.value}:{self.decision_purpose.value}"
        return self.component.value if self.purpose is None else f"{self.component.value}:{self.purpose.value}"


class CostBreakdown(Frozen):
    lines: tuple[CostLine, ...] = ()

    def seconds_by_call(self) -> dict[str, float]:
        """Wall time per kind of call. Calls can overlap (the plan runs beside the first steps), and the browser's
        line covers the whole time it was held, so the sum can exceed the run's wall time."""
        totals: dict[str, float] = {}
        for line in self.lines:
            if line.seconds is not None:
                totals[line.label] = round(totals.get(line.label, 0.0) + line.seconds, 2)
        return totals

    def jev_calls_by_purpose(self) -> dict[str, int]:
        """Jev requests per decision purpose, the requests a line represents or one where it records none. A line that
        names no purpose counts under "unnamed", so the counts always add up to the run's Jev calls."""
        counts: dict[str, int] = {}
        for line in self.lines:
            if line.component is CostComponent.JEV:
                purpose = "unnamed" if line.decision_purpose is None else line.decision_purpose.value
                counts[purpose] = counts.get(purpose, 0) + (
                    1 if line.physical_requests is None else line.physical_requests
                )
        return counts

    @property
    def known_dollars(self) -> float:
        return sum(line.dollars for line in self.lines if line.dollars is not None)

    @property
    def has_unknown(self) -> bool:
        return any(line.basis in (CostBasis.UNKNOWN, CostBasis.UNSETTLED) for line in self.lines)


class StepResult(Frozen):
    index: int = Field(ge=0)
    operation: Operation
    decided_by: Decider
    outcome: StepOutcome
    failure: StepFailure | None = None
    url: str
    target: str | None = None
    """Human-readable label of the chosen element; never contains a secret value."""
    confidence: float | None = Field(default=None, ge=0, le=1)
    note: str | None = None
    facts: tuple[StepFact, ...] = ()
    """Facts added to the notes by this step, with resolved secrets redacted."""
    page_changed: bool | None = None
    """Whether the page's fingerprint changed; None for steps that do not act (read)."""
    duration_ms: int = Field(ge=0)
    choices: tuple[StepChoice, ...] = Field(default=(), exclude_if=lambda choices: not choices)
    """The controls the driver was shown for this step's action, when `Config.step_choices` asked for them."""
    refused_by: Refuser | None = Field(default=None, exclude_if=lambda refuser: refuser is None)
    """Who refused the step, on a `refused` outcome: code's gate, or the person a client with `authorize` was
    asked."""
    steer_ids: tuple[str, ...] = Field(default=(), exclude_if=lambda steer_ids: not steer_ids)
    """The `steer_id` of every steer the driver read at the turn before this step, on the first step recorded after
    that turn. A steer whose id appears on no step was not read before the run ended, or was read by the turn that
    ended it, before any step: the run's end is the signal."""


class BudgetStop(Frozen):
    resource: Literal["steps", "dollars", "seconds", "jev_calls", "llm_calls", "context"]
    limit: float


class WallKind(StrEnum):
    """What a sign-in or bot wall asks of the person who has to get the run past it."""

    PASSWORD = "password"
    """A password field: the account's credentials."""
    ONE_TIME_CODE = "one_time_code"
    """Only one-time-code fields: a code the site sent by email, text or an authenticator app."""
    SIGN_IN = "sign_in"
    """A sign-in to act on (a button, a provider, an account name) and no password or code field yet."""
    BOT_CHECK = "bot_check"
    """A bot check, which no credential passes."""


class Wall(Frozen):
    """The wall a `needs_login` or `blocked` run stopped at, typed so a caller can route it without parsing `error`."""

    kind: WallKind
    origin: str
    """The origin of the page that showed the wall."""
    fields: tuple[str, ...] = ()
    """The visible labels of the fields it asked for, redacted as the error is."""
    seen_at_ms: int
    """When the run stopped at it, in UTC epoch milliseconds."""


class BrowserVia(StrEnum):
    """How a run reached the browser it drove."""

    CLOUD = "cloud"
    """A Browser Use Cloud browser started for the run."""
    LAUNCHED = "launched"
    """A local Chrome the run launched."""
    ATTACHED = "attached"
    """A browser the caller was already running, reached over its DevTools address."""
    EXTENSION = "extension"
    """The user's own browser, reached through the fastbrowse extension."""


class BrowserUsed(Frozen):
    """The browser a run drove."""

    via: BrowserVia
    profile: str | None = None
    """The profile it ran in, when one was named: a local profile directory, a cloud profile, or the label of a
    browser connected through the extension."""
    browser: str | None = None
    """The browser's product and version, when known, such as `Chrome 150.0.7400.2`."""


class RunResult(Frozen):
    status: Status
    budget: BudgetStop | None = None
    answer: str | None
    data: JsonValue | None
    evidence: tuple[Evidence, ...]
    steps: tuple[StepResult, ...]
    cost: CostBreakdown
    artifacts: tuple[Artifact, ...]
    citations: tuple[Citation, ...] = ()
    error: str | None = None
    failure_kind: str | None = None
    """What ended the run short of `complete`: an error's type and cause, or a stop's rule, never content."""
    final_url: str | None = None
    """Where the browser was last observed; what a caller checks when the task was to arrive somewhere."""
    final_frame: bytes | None = Field(default=None, exclude=True, repr=False)
    """A safe final PNG requested by the task or enabled with step frames; kept out of text results."""
    recordings: tuple[Path, ...] = ()
    """The videos this run finished writing, captioned then plain; empty when it recorded nothing or encoding failed."""
    wall: Wall | None = None
    """The sign-in or bot wall a `needs_login` or `blocked` run stopped at, when the page showed one."""
    browser: BrowserUsed | None = None
    """The browser the run drove, and how it reached it; none when it read every page over HTTP."""
    retryable: bool = False
    """An `error` run ended on an outage of a site, a model or a browser provider and changed nothing on any site, so
    the same run later may pass. Running again after a post that went through posts twice, so a run that changed
    something is never retryable."""

    @property
    def succeeded(self) -> bool:
        return self.status is Status.COMPLETE


class Build(Frozen):
    """The build that produced a result."""

    fastbrowse_version: str | None
    git_sha: str | None
    """The full commit, or None when no commit is known (the standalone binary or a released wheel)."""
    git_dirty: bool | None
    """Whether the tree had uncommitted changes; None outside a checkout."""


class CliResult(RunResult):
    """What `fastbrowse --json` prints: the run's result, its total cost and the build that produced it."""

    dollars: float
    """The run's known cost in dollars, the sum of `cost`'s priced lines."""
    cost_complete: bool
    """False when a call reported no cost, so `dollars` is a lower bound."""
    trace: Path | None = None
    """The file holding the run's trace, kept when it ended short of `complete` and no destination was chosen."""
    build: Build


class LocalChrome(Frozen):
    binary: str | None = None
    """A name or path that replaces discovery of the Chrome binary."""
    headed: bool = False
    """Show the window, to watch a run."""
    profile: Path | None = None
    """A profile directory kept between runs, so a site signed into there stays signed in. Without one,
    every run starts from a fresh profile that is deleted afterwards."""


class CloudRegion(StrEnum):
    """The Browser Use Cloud region a cloud browser runs in."""

    US = "us"
    EU = "eu"


class CloudProxyMode(StrEnum):
    """Proxy routing mode on a Browser Use Cloud browser."""

    MANAGED = "managed"
    DIRECT = "direct"
    CUSTOM = "custom"


class CloudProxyView(Frozen):
    """Current proxy configuration of a running Browser Use Cloud browser."""

    mode: CloudProxyMode
    country: str | None = None
    exit_ip: str | None = None


class CloudDownloadFile(Frozen):
    """A file downloaded by a Browser Use Cloud browser."""

    path: str
    size: int
    last_modified: str
    url: str | None = None


class CloudDownloadList(Frozen):
    """Paginated downloads returned for a Browser Use Cloud browser."""

    files: tuple[CloudDownloadFile, ...]
    next_cursor: str | None = None
    has_more: bool = False


class CloudBrowserError(RuntimeError):
    """Browser Use Cloud refused to start or stop a browser."""


class CloudBrowserUnavailable(CloudBrowserError, Unavailable):
    """Browser Use Cloud could not be reached, or answered only with retryable statuses."""


class CloudBrowser(Frozen):
    """A Browser Use Cloud browser that `open_cloud_browser` started and no run owns. It bills until
    `stop_cloud_browser` stops it or its own timeout ends it."""

    id: str
    cdp_url: str
    """Browser-level DevTools WebSocket URL (`ws://` or `wss://`), for `run_task(cdp_url=..., attach=True)`."""
    live_url: str | None = None
    """The service's live view of the browser, when it gave one."""
    region: CloudRegion = CloudRegion.US
    """The Browser Use Cloud region the browser runs in."""


def _as_base64(image: bytes) -> str:
    return base64.b64encode(image).decode("ascii")


def _from_base64(content: object, info: ValidationInfo) -> object:
    # JSON has no bytes, so a document read from JSON holds base64; Python callers hand over the bytes themselves.
    if info.mode == "json" and isinstance(content, str):
        return base64.b64decode(content)
    return content


FileContent = Annotated[
    bytes,
    BeforeValidator(_from_base64),
    PlainSerializer(_as_base64, return_type=str, when_used="json"),
]
"""A file's bytes. In JSON they are base64: pydantic would write plain `bytes` as UTF-8, which a PNG is not."""


class Attachment(Frozen):
    name: str
    mime_type: str
    content: FileContent


class Limits(Frozen):
    max_steps: int | None = Field(default=100, gt=0)
    """Actions the run takes: each the driver chooses, a read or a refused done included, and each step code
    takes for it. None sets no step limit, which removes the only default bound."""
    max_jev_calls: int | None = Field(default=None, gt=0)
    """Logical Jev evaluations. A retried request adds cost but not a call."""
    max_llm_calls: int | None = Field(default=None, gt=0)
    max_dollars: float | None = Field(default=None, gt=0)
    """Bounds Jev and LLM spend and, on a cloud browser the run starts, the browser and proxy cost its service has
    metered so far. Metering trails the traffic, so a page heavy with media can pass the limit before the run stops."""
    max_seconds: float | None = Field(default=None, gt=0)
    """Stops active work at the time budget. Returning also waits for owned request and browser cleanup."""


class Authorization(Frozen):
    irreversible_actions: bool = False
    """Allow submit/pay/delete/send style actions without pausing for confirmation."""


class SecretRef(Frozen):
    name: str
    origins: tuple[str, ...]
    """Origins (scheme://host[:port]) the value may be typed into; models only ever see `name`."""


class SecretResolver(Protocol):
    def available(self) -> tuple[SecretRef, ...]: ...

    async def resolve(self, name: str, origin: str) -> str | None: ...


class ArtifactSink(Protocol):
    async def put(self, kind: ArtifactKind, name: str, mime_type: str, content: bytes) -> Artifact: ...


# Pydantic writes bytes into JSON as UTF-8, which an image is not, so a model holding one could not be dumped
# at all. The standard alphabet, not pydantic's URL-safe one: it is what a browser's `atob` reads.
Image = Annotated[bytes, PlainSerializer(_as_base64, return_type=str, when_used="json")]
"""The bytes of a PNG or JPEG. In JSON they are base64."""


class StepEvent(Frozen):
    type: Literal["step"] = "step"
    step: StepResult
    frame: Image | None = None
    """A PNG of the page this step acted on, when `Config.step_frames` asked for one. None when it did not,
    and also when a resolved secret was showing as page text or the run knew an address credential: pixels
    cannot be masked the way text is, and a page can paint its address where no text check sees it."""


class BrowserEvent(Frozen):
    """Sent once, when the browser is open and before the first step."""

    type: Literal["browser"] = "browser"
    live_url: str | None
    """Where a cloud browser can be watched live; None for local Chrome."""
    browser_id: str | None = None
    """The cloud browser's id, for a caller that may have to stop it out of band. None when the run did not
    start a browser of its own (local Chrome, or one handed over through `cdp_url`)."""


class BrowserWarningOperation(StrEnum):
    SCREENCAST_START = "screencast_start"
    SCREENCAST_STOP = "screencast_stop"
    SCREENCAST_FRAME_ACK = "screencast_frame_ack"
    PAINT_KEEPER_ATTACH = "paint_keeper_attach"
    POPUP_SETUP_CLOSE = "popup_setup_close"
    POPUP_SETUP_RELEASE = "popup_setup_release"
    FRAME_CALLBACK_SHUTDOWN = "frame_callback_shutdown"
    LIVE_FRAME_DELIVERY = "live_frame_delivery"
    DOWNLOAD_CAPTURE = "download_capture"


class BrowserWarningFailure(StrEnum):
    BROWSER_ERROR = "browser_error"
    CONTEXT_LOST = "context_lost"
    BROWSER_UNAVAILABLE = "browser_unavailable"
    SCREENSHOTS_UNAVAILABLE = "screenshots_unavailable"
    NAVIGATION_TIMEOUT = "navigation_timeout"
    SITE_UNREACHABLE = "site_unreachable"
    BROWSER_UNRESPONSIVE = "browser_unresponsive"
    PAGE_UNRESPONSIVE = "page_unresponsive"
    ORIGIN_NOT_ALLOWED = "origin_not_allowed"
    SCRIPT_ERROR = "script_error"
    TIMEOUT = "timeout"
    CALLBACK_EXCEPTION = "callback_exception"
    PAYLOAD_DECODE = "payload_decode"
    CAPTURE_FAILED = "capture_failed"
    CANCELLED = "cancelled"


class BrowserWarningReason(StrEnum):
    """A refusal the browser words the same way every time, so it can be named without repeating its text."""

    NOT_ATTACHED = "not_attached"


class BrowserWarningEvent(Frozen):
    """A browser warning with only a closed operation, failure and reason; it contains no page or transport text."""

    type: Literal["browser_warning"] = "browser_warning"
    operation: BrowserWarningOperation
    failure: BrowserWarningFailure
    reason: BrowserWarningReason | None = None
    """None when the browser gave no refusal fastbrowse can name."""


class ImagesHeldReason(StrEnum):
    """Why no image of the page leaves the run from now on."""

    ADDRESS_CREDENTIAL = "address_credential"
    """The run learnt an address with a credential: a page can paint it where no text check sees it."""
    SECRET_TYPED = "secret_typed"
    """A declared secret was typed: a page may echo it as pixels after the reading that last found it clean."""
    START_SECRET = "start_secret"
    """The start shows a declared secret: frames are held from the first one until a reading of the page shows it
    gone, and nothing announces that release."""


class ImagesHeldEvent(Frozen):
    """Sent when the run starts holding its images back, at most once for each reason: the holds that last to the end
    of the run (an address credential, a secret typed) and the start's secret, which lasts only until a reading of
    the page shows it gone. The transient hold while an observation shows a resolved secret sends nothing. While a
    hold lasts a model is shown no screenshot, and a client is sent no frame, step frame or recording."""

    type: Literal["images_held"] = "images_held"
    reason: ImagesHeldReason


class AuthorizeRequest(Frozen):
    """A step the run holds because it cannot be undone and the task did not ask for it."""

    operation: Operation
    target: str
    """The label of the control the step acts on."""
    reason: str
    """Why the step is held, in the words the driver is told."""
    irreversible: float | None = None
    """The decision model's probability that the step cannot be undone."""
    requested: float | None = None
    """The decision model's probability that the task asks for the step."""


class SessionStopReason(StrEnum):
    """Why an externally driven action batch stopped."""

    COMPLETED = "completed"
    PAGE_CHANGED = "page_changed"
    REFUSED = "refused"
    SCREENSHOT = "screenshot"
    TERMINAL = "terminal"


class SessionActionOutcome(StrEnum):
    """What happened to one action in a `session/act` batch."""

    EXECUTED = "executed"
    REFUSED = "refused"
    FAILED = "failed"
    REDRAWN = "redrawn"
    READ = "read"
    SCREENSHOT = "screenshot"


class SessionGiveUpStatus(StrEnum):
    """Why an external driver gives up on a session short of `done`."""

    NEEDS_LOGIN = "needs_login"
    NEEDS_INPUT = "needs_input"
    BOT_CHECK = "bot_check"
    REFUSED = "refused"
    SITE_FAILED = "site_failed"


type ApproveCheck = Callable[[AuthorizeRequest], Awaitable[bool]]
"""Asked about a held step: True sends it, and False or a raise declines it once, so the driver picks another step."""
type EventHandler = Callable[[StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent], Awaitable[None]]
type FrameHandler = Callable[[bytes], Awaitable[None]]
"""Receives the active tab's JPEG bytes on the caller's event loop. A handler must honour cancellation: one that
swallows `CancelledError` keeps that loop alive, so `asyncio.run` waits for it at shutdown."""
type UntilCheck = Callable[[str], Awaitable[bool]]
"""Caller assertion over the final page URL; COMPLETE requires it to return True when supplied."""
