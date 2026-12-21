"""The messages `fastbrowse serve` exchanges with its client, and the version of that exchange.

JSON-RPC 2.0, one message per line. Every shape that crosses the pipe is a model here, so the server and the
types generated for the JavaScript SDK are read from one definition.
"""

from __future__ import annotations

from enum import IntEnum, StrEnum
from pathlib import Path
from typing import Annotated, Any, Literal

from pydantic import Base64Bytes, BaseModel, ConfigDict, Field, JsonValue, StrictInt, StrictStr

from fastbrowse.models import (
    Authorization,
    BrowserEvent,
    BrowserUsed,
    BrowserWarningEvent,
    CloudRegion,
    CostBreakdown,
    Image,
    ImagesHeldEvent,
    Limits,
    LocalChrome,
    Operation,
    RunResult,
    SecretRef,
    SessionActionOutcome,
    SessionGiveUpStatus,
    SessionStopReason,
    StepEvent,
    StepResult,
)

# Changes only when the wire format does, so it is not the package version: a release that leaves the
# messages alone leaves this alone, and an SDK can tell a binary it cannot talk to from one that is merely newer.
PROTOCOL_VERSION = 11

# Strict, because JSON-RPC echoes the id back and a `true` read as 1 would answer a request nobody sent.
type RequestId = StrictInt | StrictStr


class Method(StrEnum):
    """What a client can ask of the server."""

    INITIALIZE = "initialize"
    RUN = "run"
    RUN_CANCEL = "run/cancel"
    RUN_STEER = "run/steer"
    SESSION_OPEN = "session/open"
    SESSION_ACT = "session/act"
    SESSION_DONE = "session/done"
    SESSION_GIVE_UP = "session/give_up"
    SESSION_CLOSE = "session/close"
    SHUTDOWN = "shutdown"


class ServerMethod(StrEnum):
    """What the server sends without being asked."""

    RUN_AUTHORIZE = "run/authorize"
    RUN_EVENT = "run/event"
    RUN_FRAME = "run/frame"
    RUN_UNTIL = "run/until"
    SECRETS_RESOLVE = "secrets/resolve"


class ErrorCode(IntEnum):
    """Every code an error reply can carry: the JSON-RPC standard ones, then this protocol's own."""

    PARSE_ERROR = -32700
    INVALID_REQUEST = -32600
    METHOD_NOT_FOUND = -32601
    INVALID_PARAMS = -32602
    INTERNAL_ERROR = -32603
    # JSON-RPC reserves -32000 to -32099 for the server's own errors.
    BUSY = -32001
    CANCELLED = -32002
    CONFIGURATION = -32003
    UNSUPPORTED_SCHEMA = -32004


class Request(BaseModel):
    """A call in either direction. One without an id is a notification and gets no reply."""

    jsonrpc: Literal["2.0"] = "2.0"
    id: RequestId | None = None
    method: str
    # JSON-RPC also allows params by position. No method here takes them, and accepting the shape lets the
    # refusal be "invalid params" for that method instead of "invalid request".
    params: dict[str, Any] | list[Any] | None = None


class Response(BaseModel):
    jsonrpc: Literal["2.0"] = "2.0"
    id: RequestId
    result: Any


class CancellationReceipt(BaseModel):
    """What a cancelled run did before it stopped: the `data` of its `cancelled` error.

    A cancelled run proved nothing, so this has no status and no answer. It holds what the caller is owed
    whatever the run became: the steps it reported, every charge known when it stopped, an unpriced one as an
    `unknown` line, and the videos finished before its browser closed. A step cut off before its event was sent
    was never reported, so it is not among the steps.
    """

    # Redacted as the step events were.
    steps: tuple[StepResult, ...]
    cost: CostBreakdown
    recordings: tuple[Path, ...]
    # The browser the run drove when it stopped, and how it reached it; none when it had not reached one.
    browser: BrowserUsed | None = None


class Error(BaseModel):
    code: ErrorCode
    message: str
    # What a cancelled run had done, on the `cancelled` error only; absent from every other.
    data: CancellationReceipt | None = Field(default=None, exclude_if=lambda data: data is None)


class ErrorResponse(BaseModel):
    jsonrpc: Literal["2.0"] = "2.0"
    # Null when the request could not be read far enough to learn its id.
    id: RequestId | None
    error: Error


class Params(BaseModel):
    """A method's params. An unknown field is refused, so a misspelled option is never dropped in silence."""

    model_config = ConfigDict(extra="forbid")


class NoParams(Params):
    pass


class InitializeParams(BaseModel):
    """The client's side of the handshake.

    Unknown fields are allowed here and nowhere else: a client on a later protocol may send some, and it has to
    get the server's version back to report the mismatch, which a refusal of its params would hide.
    """

    protocol_version: StrictInt


class InitializeResult(BaseModel):
    protocol_version: int
    fastbrowse_version: str


class RunAttachment(Params):
    """An `Attachment` as it travels: JSON has no bytes, so the content is base64."""

    name: str
    mime_type: str
    content: Base64Bytes


U32 = Annotated[int, Field(ge=0, le=2**32 - 1)]
"""A Rust `u32`."""


class RunParams(Params):
    """One run: the run's arguments, and what the server needs to talk to the client about it.

    The reply is the `RunResult`. No API key is among the fields: model and browser keys come from the
    environment the server inherited.
    """

    run_id: str = Field(min_length=1)
    """Chosen by the client, and carried by every message the server sends about this run."""
    secrets: tuple[SecretRef, ...] = ()
    """The secrets the client holds, by name and origin. A value is asked for with `secrets/resolve`."""
    frames: bool = False
    """Send the active tab as `run/frame` notifications while the run goes on. Off, the page is never filmed."""
    until: bool = False
    """Whether the client holds a check of its own. The check stays there: the server asks it with `run/until`."""
    authorize: bool = False
    """Whether the client can answer for a step the run holds: the server asks it with `run/authorize`, and a yes sends
    the step. Off, a held step ends the run as `needs_input`."""
    task: str
    start: str | None = None
    context: str | None = None
    """Background the run may use and never reads as the task, such as where the request came from."""
    inputs: dict[str, str] | None = None
    attachments: tuple[RunAttachment, ...] = ()
    limits: Limits | None = None
    authorization: Authorization | None = None
    output_schema: dict[str, Any] | None = None
    """The shape of `RunResult.data`, as JSON Schema draft 2020-12 with an object at its root."""
    downloads: Path | None = None
    record: Path | None = None
    cursor: bool | None = None
    """Draw the agent's cursor inside the page, so whoever watches the browser, its live view or a recording sees
    where each action lands. Unset draws it wherever the page can be seen, true in every run, false never. The model
    never sees it."""
    local: bool = False
    """A browser on this machine instead of a Browser Use Cloud browser: the user's own Chrome through the fastbrowse
    extension, or a Chrome the run starts when `launch`, a headed window or a kept profile asks for one."""
    launch: bool = False
    """Start a separate local Chrome instead of driving the user's own through the extension. Implies `local`."""
    chrome: LocalChrome | None = None
    """Which local Chrome, and how. A headed window or a kept profile implies `launch`."""
    cloud_profile: str | None = None
    cdp_url: str | None = None
    cdp_port: int | None = Field(default=None, ge=0, le=65535)
    attach: bool = False
    target_match: str | None = None
    foreground: bool = False
    """Bring the run's tab and its browser window to the front, to watch it. Otherwise a visible window stays in
    the background."""
    proxy_country: str | None = None
    viewport: tuple[U32, U32] | None = None
    cloud_extensions: tuple[str, ...] = ()
    cloud_timeout_minutes: U32 | None = None
    """How long a cloud browser may live; 60 minutes when none is given."""
    cloud_region: CloudRegion | None = None
    cloud_allow_resizing: bool = False
    cloud_network_policy_id: str | None = None
    cloud_solve_captchas: bool | None = None
    cloud_pdf_renderer_enabled: bool | None = None
    cloud_no_proxy: bool = False
    cloud_metadata: dict[str, str] | None = None
    allowed_origins: tuple[str, ...] | None = None
    """The only origins the run may open, each exact."""
    fetch: bool = False
    """Read every page over HTTP and start no browser."""
    browser: bool = False
    """Start a browser from the first step, rather than reading over HTTP until the task needs one."""
    extension: bool = False
    """Drive the user's own browser through the fastbrowse extension, in a tab group of the run's own."""
    extension_browser: str | None = None
    """Which browser the extension is connected in, by the label its popup shows, when there is more than one.
    Implies `extension`."""


class RunCancelParams(Params):
    """Which run to stop. One that is not active, because it finished or never was, is left as it is.

    The reply says only that the request was read. The run's own reply is what says it was cancelled: the
    `cancelled` error, written after its browser has closed.
    """

    run_id: str


class RunEvent(BaseModel):
    """The params of `run/event`: one thing a run did, written before that run's reply."""

    run_id: str
    event: StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent


class RunFrame(BaseModel):
    """The params of `run/frame`: the active tab as it looked a moment ago. Sent only to a run that set `frames`."""

    run_id: str
    frame: Image
    """One JPEG."""


class Notification(BaseModel):
    """A message from the server that takes no reply. It has no `id` member at all, which is what marks it."""

    jsonrpc: Literal["2.0"] = "2.0"
    method: ServerMethod
    params: Any


class ServerRequest(BaseModel):
    """A call from the server that the client answers, with a `Response` or an `ErrorResponse` carrying its id.

    The ids are the server's own and count up from one. A client's ids may be the same numbers: a reply is
    told from a request by having no `method`, so the two never meet.
    """

    jsonrpc: Literal["2.0"] = "2.0"
    id: int
    method: ServerMethod
    params: Any


class SecretsResolveParams(BaseModel):
    """The params of `secrets/resolve`: one value the run is about to type. The reply is the value, or null."""

    run_id: str
    name: str
    origin: str
    """Where it will be typed. The server has already checked it against the origins the ref declared."""


class RunUntilParams(BaseModel):
    """The params of `run/until`: the address a run ended on. The reply is a boolean, and false keeps the run
    from `complete`."""

    run_id: str
    url: str


class RunSteerParams(Params):
    """The person's words for a running run. The driver reads them at its next turn, as the person's instruction,
    and the first step recorded after that turn lists `steer_id` in its `steer_ids`. A steer whose id appears on no
    step was not read before the run ended, or was read by the turn that ended it: the run's end is the signal.

    The reply says only that the request was read. A run that is not active is refused."""

    run_id: str
    steer_id: str = Field(
        description=(
            "Chosen by the client; the first step recorded after the turn that read `text` lists it in `steer_ids`."
        )
    )
    text: str


class RunAuthorizeParams(BaseModel):
    """The params of `run/authorize`: an irreversible step the run holds for the person. The reply is a boolean:
    true lets the step go ahead and false declines it for good. An error or any other reply is no answer: the step is
    refused once, and the driver picks another step. Sent only to a run that set `authorize`."""

    run_id: str
    operation: Operation
    target: str
    """The label of the control the step acts on."""
    reason: str
    """Why the step is held, in the words the driver is told."""
    irreversible: float | None
    """The decision model's probability that the step cannot be undone."""
    requested: float | None
    """The decision model's probability that the task asks for the step."""


class ClickAction(Params):
    tool: Literal["click"]
    id: str


class TypeAction(Params):
    tool: Literal["type"]
    id: str
    text: str


class EditAction(Params):
    tool: Literal["edit"]
    id: str
    old: str
    new: str


class TypeSecretAction(Params):
    tool: Literal["type_secret"]
    id: str
    name: str


class SelectAction(Params):
    tool: Literal["select"]
    id: str
    option: str


class KeyAction(Params):
    tool: Literal["key"]
    id: str
    key: str


class ScrollAction(Params):
    tool: Literal["scroll"]
    id: str | None = Field(default=None, exclude_if=lambda value: value is None)
    down: bool


class GotoAction(Params):
    tool: Literal["goto"]
    url: str


class DragAction(Params):
    tool: Literal["drag"]
    id: str
    to: str | None = Field(default=None, exclude_if=lambda value: value is None)


class UploadAction(Params):
    tool: Literal["upload"]
    id: str
    file: str


class HoverAction(Params):
    tool: Literal["hover"]
    id: str


class SwitchTabAction(Params):
    tool: Literal["switch_tab"]
    tab: str


class BackAction(Params):
    tool: Literal["back"]


class ReadTextAction(Params):
    tool: Literal["read_text"]
    page: str | None = Field(default=None, exclude_if=lambda value: value is None)
    from_: int = Field(alias="from", ge=0, title="From")
    lines: int = Field(ge=0)
    find: str | None = Field(default=None, exclude_if=lambda value: value is None)


class ReadControlsAction(Params):
    tool: Literal["read_controls"]
    from_: int = Field(alias="from", ge=0, title="From")
    count: int = Field(ge=0)


class CloseAction(Params):
    tool: Literal["close"]


class ScreenshotAction(Params):
    tool: Literal["screenshot"]


class WaitAction(Params):
    tool: Literal["wait"]
    seconds: float


class DialogAction(Params):
    tool: Literal["dialog"]


type SessionAction = (
    ClickAction
    | TypeAction
    | EditAction
    | TypeSecretAction
    | SelectAction
    | KeyAction
    | ScrollAction
    | GotoAction
    | DragAction
    | UploadAction
    | HoverAction
    | SwitchTabAction
    | BackAction
    | ReadTextAction
    | ReadControlsAction
    | CloseAction
    | ScreenshotAction
    | WaitAction
    | DialogAction
)


class SessionRanAction(BaseModel):
    """One action from a `session/act` request that ran, paired with its input index and outcome."""

    index: int = Field(ge=0)
    action: SessionAction
    outcome: SessionActionOutcome


class SessionPage(BaseModel):
    """The masked page state returned to an external driver after opening, acting, or a refused `done`."""

    url: str
    title: str
    rendered: str
    notices: tuple[str, ...]
    screenshot: Image | None
    step: int = Field(ge=0)


class SessionDataCite(Params):
    """The passages one top-level field of `data` came from, quoted verbatim from shown pages."""

    field: str
    quotes: tuple[str, ...]


class SessionClaim(Params):
    """One claim supplied by an external driver at `session/done`, citing verbatim page quotes."""

    text: str
    quotes: tuple[str, ...]
    pages: tuple[str, ...] = ()
    tally: JsonValue | None = None
    within: JsonValue | None = None


class SessionOpenParams(Params):
    """Open an externally driven browser session and return the initial masked page."""

    session_id: str = Field(min_length=1)
    secrets: tuple[SecretRef, ...] = ()
    frames: bool = False
    until: bool = False
    authorize: bool = False
    task: str
    start: str | None = None
    context: str | None = None
    """Background the run may use and never reads as the task, such as where the request came from."""
    inputs: dict[str, str] | None = None
    attachments: tuple[RunAttachment, ...] = ()
    limits: Limits | None = None
    authorization: Authorization | None = None
    output_schema: dict[str, Any] | None = None
    """The shape of `RunResult.data`, as JSON Schema draft 2020-12 with an object at its root."""
    downloads: Path | None = None
    record: Path | None = None
    cursor: bool | None = None
    """Draw the agent's cursor inside the page, so whoever watches the browser, its live view or a recording sees
    where each action lands. Unset draws it wherever the page can be seen, true in every run, false never. The model
    never sees it."""
    local: bool = False
    """A browser on this machine instead of a Browser Use Cloud browser: the user's own Chrome through the fastbrowse
    extension, or a Chrome the run starts when `launch`, a headed window or a kept profile asks for one."""
    launch: bool = False
    """Start a separate local Chrome instead of driving the user's own through the extension. Implies `local`."""
    chrome: LocalChrome | None = None
    """Which local Chrome, and how. A headed window or a kept profile implies `launch`."""
    cloud_profile: str | None = None
    cdp_url: str | None = None
    cdp_port: int | None = Field(default=None, ge=0, le=65535)
    attach: bool = False
    target_match: str | None = None
    foreground: bool = False
    """Bring the run's tab and its browser window to the front, to watch it. Otherwise a visible window stays in
    the background."""
    proxy_country: str | None = None
    viewport: tuple[U32, U32] | None = None
    cloud_extensions: tuple[str, ...] = ()
    cloud_timeout_minutes: U32 | None = None
    """How long a cloud browser may live; 60 minutes when none is given."""
    cloud_region: CloudRegion | None = None
    cloud_allow_resizing: bool = False
    cloud_network_policy_id: str | None = None
    cloud_solve_captchas: bool | None = None
    cloud_pdf_renderer_enabled: bool | None = None
    cloud_no_proxy: bool = False
    cloud_metadata: dict[str, str] | None = None
    allowed_origins: tuple[str, ...] | None = None
    """The only origins the run may open, each exact."""
    fetch: bool = False
    """Read every page over HTTP and start no browser."""
    browser: bool = False
    """Start a browser from the first step, rather than reading over HTTP until the task needs one."""
    extension: bool = False
    """Drive the user's own browser through the fastbrowse extension, in a tab group of the run's own."""
    extension_browser: str | None = None
    """Which browser the extension is connected in, by the label its popup shows, when there is more than one.
    Implies `extension`."""


class SessionOpenResult(BaseModel):
    """The reply of `session/open`: the initial masked page and any immediate terminal result."""

    session_id: str
    page: SessionPage
    terminal_result: RunResult | None


class SessionActParams(Params):
    """Execute one or more browser actions in an open session."""

    session_id: str = Field(min_length=1)
    actions: tuple[SessionAction, ...] = Field(min_length=1)


class SessionActResult(BaseModel):
    """The reply of `session/act`: which actions ran, why the batch stopped, and the resulting page."""

    session_id: str
    stop_reason: SessionStopReason
    stopped_at: int | None = Field(ge=0)
    ran: tuple[SessionRanAction, ...]
    page: SessionPage
    terminal_result: RunResult | None


class SessionDoneParams(Params):
    """Propose completion of an open session with cited claims and optional structured data."""

    session_id: str = Field(min_length=1)
    answer: tuple[SessionClaim, ...] = ()
    numbered: bool = False
    data: JsonValue | None = None
    cites: tuple[SessionDataCite, ...] = ()


class SessionDoneResult(BaseModel):
    """The reply of `session/done`: either an accepted terminal `RunResult`, or a refusal with notices."""

    session_id: str
    accepted: bool
    page: SessionPage | None
    result: RunResult | None


class SessionGiveUpParams(Params):
    """End an open session with a non-complete status and reason."""

    session_id: str = Field(min_length=1)
    status: SessionGiveUpStatus
    reason: str


class SessionGiveUpResult(BaseModel):
    """The reply of `session/give_up`: the terminal `RunResult`."""

    session_id: str
    result: RunResult


class SessionCloseParams(Params):
    """Close an open session and release its browser and recording."""

    session_id: str = Field(min_length=1)


class SessionCloseResult(BaseModel):
    """The reply of `session/close`: the final `RunResult` or a `CancellationReceipt`."""

    session_id: str
    result: RunResult | None
    receipt: CancellationReceipt | None
