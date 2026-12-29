"""`run_task`, `connect_cdp` and the commands on the Rust core (crates/fastbrowse-py), in this process.

Every argument crosses. Data goes as JSON. The caller's own objects (its Jev and LLM clients, its HTTP client, its
access check and its secrets) stay here and the core calls them back: each is wrapped below into a function that
takes and answers JSON, so the core sees its own types and the caller's objects see theirs. The result comes back
as the `RunResult` `serve` writes.
"""

import asyncio
import base64
import contextlib
import copy
import importlib
import json
import signal
import sys
import time
import warnings
import weakref
from collections.abc import AsyncGenerator, AsyncIterator, Awaitable, Callable, Iterable, Mapping
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any, ClassVar, NoReturn, Protocol

import httpcore
import httpx
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter, ValidationError
from pydantic_core import InitErrorDetails, PydanticCustomError

from fastbrowse import build
from fastbrowse.config import Config
from fastbrowse.jev import (
    JevClient,
    JevError,
    JevInputTooLarge,
    JevRetriesExhausted,
    JevTransportFailed,
    Question,
)
from fastbrowse.llm import LLMClient, LLMError, LLMRetriesExhausted, Message
from fastbrowse.models import (
    ApproveCheck,
    Artifact,
    ArtifactKind,
    ArtifactSink,
    AuthorizeRequest,
    BrowserEvent,
    BrowserWarningEvent,
    BudgetStop,
    CloudBrowser,
    CloudBrowserError,
    CloudBrowserUnavailable,
    CloudDownloadList,
    CloudProxyView,
    ConfigurationError,
    CostBreakdown,
    CostComponent,
    CostLine,
    EventHandler,
    FrameHandler,
    ImagesHeldEvent,
    Limits,
    LLMPurpose,
    RecordingError,
    RunCancelled,
    RunResult,
    SecretResolver,
    StepEvent,
    UntilCheck,
)
from fastbrowse.page import (
    Action,
    ActResult,
    BrowserError,
    BrowserUnavailable,
    BrowserUnresponsive,
    Capture,
    ContextLost,
    Download,
    NavigationTimeout,
    Observation,
    OriginNotAllowed,
    PageUnresponsive,
    ScreenshotsUnavailable,
    SiteUnreachable,
    _ScriptError,
)
from fastbrowse.protocol import CancellationReceipt
from fastbrowse.telemetry import BudgetExceeded, collecting

Event = StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent
_EVENT: TypeAdapter[Event] = TypeAdapter(StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent)
_QUESTIONS: TypeAdapter[dict[str, Question]] = TypeAdapter(dict[str, Question])
_JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)

_PLAIN = (
    "start",
    "context",
    "cloud_profile",
    "cdp_url",
    "cdp_port",
    "attach",
    "target_match",
    "foreground",
    "proxy_country",
    "cloud_timeout_minutes",
    "cloud_region",
    "cloud_allow_resizing",
    "cloud_network_policy_id",
    "cloud_solve_captchas",
    "cloud_pdf_renderer_enabled",
    "cloud_no_proxy",
    "cursor",
    "fetch",
    "browser",
    "extension",
    "extension_browser",
)
"""`run_task` arguments that are JSON already and belong to the run itself."""


def _dumped(value: BaseModel | None) -> Any:
    return None if value is None else value.model_dump(mode="json")


def run_task_json(task: str, arguments: dict[str, Any]) -> str:
    """The run as the `RunTask` JSON every entry point shares, which `fastbrowse._native.run_task` reads."""
    output_schema: type[BaseModel] | None = arguments["output_schema"]
    origins, viewport, inputs = arguments["allowed_origins"], arguments["viewport"], arguments["inputs"]
    cloud_metadata = arguments["cloud_metadata"]
    return json.dumps(
        {
            "task": task,
            **{name: arguments[name] for name in _PLAIN},
            "allowed_origins": None if origins is None else list(origins),
            "viewport": None if viewport is None else list(viewport),
            "inputs": None if inputs is None else dict(inputs),
            "chrome": _dumped(arguments["chrome"]),
            "cloud_extensions": list(arguments["cloud_extensions"]),
            "cloud_metadata": None if cloud_metadata is None else dict(cloud_metadata),
            "output_schema": None if output_schema is None else output_schema.model_json_schema(),
            "attachments": [
                {"name": a.name, "mime_type": a.mime_type, "content": base64.b64encode(a.content).decode("ascii")}
                for a in arguments["attachments"]
            ],
            "limits": _dumped(arguments["limits"]),
            "authorization": _dumped(arguments["authorization"]),
            "downloads": None if arguments["downloads"] is None else str(arguments["downloads"]),
            "record": None if arguments["record"] is None else str(arguments["record"]),
        }
    )


class _Raised:
    """The first exception a callback raised. When it stopped the run, `run_task` raises it to the caller."""

    def __init__(self) -> None:
        self.first: BaseException | None = None

    def wrap[**P, R](self, call: Callable[P, Awaitable[R]]) -> Callable[P, Awaitable[R]]:
        async def called(*args: P.args, **kwargs: P.kwargs) -> R:
            try:
                return await call(*args, **kwargs)
            except Exception as exc:
                if self.first is None:
                    self.first = exc
                raise

        return called


def _event(payload: str) -> StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent:
    event = json.loads(payload)
    # JSON carries the step's PNG as base64, which the model's bytes field would read as text.
    if isinstance(event.get("frame"), str):
        event["frame"] = base64.b64decode(event["frame"])
    return _EVENT.validate_python(event)


def _fault(kind: str, exc: BaseException, **details: Any) -> str:
    return json.dumps({"error": {"kind": kind, "message": str(exc), **details}})


def _budget(exc: BudgetExceeded) -> str:
    return _fault("budget", exc, budget=exc.budget.model_dump(mode="json"))


def _jev(client: JevClient) -> Callable[[str, str], Awaitable[str]]:
    async def evaluate(state: str, questions: str) -> str:
        try:
            evaluation = await client.evaluate(json.loads(state), _QUESTIONS.validate_json(questions))
        except BudgetExceeded as exc:
            return _budget(exc)
        except JevInputTooLarge as exc:
            return _fault("input_too_large", exc)
        except JevTransportFailed as exc:
            return _fault("transport_failed", exc)
        except JevRetriesExhausted as exc:
            return _fault(
                "retries_exhausted",
                exc,
                seconds=exc.seconds,
                unaccounted_requests=exc.unaccounted_requests,
                requests=exc.requests,
                answered=[answered.model_dump(mode="json") for answered in exc.answered],
                last=exc.last,
            )
        except JevError as exc:
            return _fault("failed", exc)
        return json.dumps({"ok": evaluation.model_dump(mode="json")})

    return evaluate


class _Ledger:
    """The run's ledger, which the Rust core keeps, for the length of one LLM call."""

    def __init__(self, context: Any) -> None:
        self._context = context

    def _op(self, op: str, **request: Any) -> Any:
        answer = json.loads(self._context.op(json.dumps({"op": op, **request})))
        if isinstance(answer, dict) and "error" in answer:
            raise RuntimeError(answer["error"])
        if isinstance(answer, dict) and "budget" in answer:
            refused = answer["budget"]
            raise BudgetExceeded(refused["reason"], budget=BudgetStop.model_validate(refused["budget"]))
        return answer

    @property
    def limits(self) -> Limits:
        return Limits.model_validate(self._op("limits"))

    @property
    def lines(self) -> list[CostLine]:
        return _Lines(self, (CostLine.model_validate(line) for line in self._op("lines")))

    @property
    def capped(self) -> bool:
        return bool(self._op("capped"))

    def reserve(self, component: CostComponent, estimate_dollars: float = 0.0, calls: int = 1) -> None:
        self._op("reserve", component=CostComponent(component).value, estimate_dollars=estimate_dollars, calls=calls)

    def check(self, extra_dollars: float = 0.0) -> None:
        self._op("check", extra_dollars=extra_dollars)

    def check_spend(self, extra_dollars: float = 0.0) -> None:
        self._op("check_spend", extra_dollars=extra_dollars)

    def record(self, *lines: CostLine) -> None:
        self._op("record", lines=[line.model_dump(mode="json") for line in lines])

    def breakdown(self) -> CostBreakdown:
        return CostBreakdown.model_validate(self._op("breakdown"))


class _Lines(list[CostLine]):
    """`ledger.lines` read from the Rust ledger. Extending it keeps the receipts there, without the check `record`
    makes, as a client that was cancelled keeps its unknown charge without raising a budget failure instead."""

    def __init__(self, ledger: _Ledger, lines: Iterable[CostLine]) -> None:
        super().__init__(lines)
        self._ledger = ledger

    def append(self, line: CostLine) -> None:
        self.extend((line,))

    def extend(self, lines: Iterable[CostLine]) -> None:
        added = list(lines)
        self._ledger._op("append", lines=[line.model_dump(mode="json") for line in added])
        super().extend(added)


def _response_model(name: str, schema: dict[str, Any], context: Any) -> type[BaseModel]:
    """The response model a call asks for, as the class a client expects: its name, its JSON Schema, and validation
    by the Rust core, which raises pydantic's `ValidationError` so a client's repair loop works as before."""

    def validated(text: str) -> dict[str, Any]:
        # Text that is not JSON fails as pydantic fails it, `json_invalid` with where it ended, which is how a client
        # tells a response cut off at its token cap from one that is wrong.
        _JSON.validate_json(text)
        answer = json.loads(context.op(json.dumps({"op": "validate", "text": text})))
        if "error" in answer:
            error = PydanticCustomError("response_invalid", "{reason}", {"reason": answer["error"]})
            raise ValidationError.from_exception_data(name, [InitErrorDetails(type=error, loc=(), input=text)])
        return answer["ok"]

    class Response(BaseModel):
        model_config: ClassVar[ConfigDict] = ConfigDict(extra="allow")

        @classmethod
        def model_json_schema(cls, *args: Any, **kwargs: Any) -> dict[str, Any]:
            return copy.deepcopy(schema)

        @classmethod
        def model_validate_json(cls, json_data: str | bytes | bytearray, *args: Any, **kwargs: Any) -> "Response":
            text = json_data if isinstance(json_data, str) else bytes(json_data).decode()
            return cls.model_construct(**validated(text))

        @classmethod
        def model_validate(cls, obj: Any, *args: Any, **kwargs: Any) -> "Response":
            if isinstance(obj, BaseModel):
                obj = obj.model_dump(mode="json")
            return cls.model_construct(**validated(json.dumps(obj)))

    Response.__name__ = Response.__qualname__ = name
    return Response


def _messages(payload: str) -> list[Message]:
    return [
        Message(
            role=message["role"],
            content=message["content"],
            images=tuple(base64.b64decode(image) for image in message["images"]),
            cache_through=message["cache_through"],
        )
        for message in json.loads(payload)
    ]


def _llm(client: LLMClient) -> Callable[..., Awaitable[str]]:
    async def generate(purpose: str, messages: str, name: str, schema: str, context: Any) -> str:
        ledger: Any = _Ledger(context) if context.ledger else None
        model = _response_model(name, json.loads(schema), context)
        try:
            generation = await client.generate(LLMPurpose(purpose), _messages(messages), model, ledger=ledger)
        except BudgetExceeded as exc:
            return _budget(exc)
        except LLMRetriesExhausted as exc:
            return _fault("retries_exhausted", exc)
        except LLMError as exc:
            return _fault("failed", exc)
        finally:
            # A cancelled call waits for this before it lets the ledger go, so a cancelled request's receipt lands.
            with contextlib.suppress(RuntimeError):
                context.op('{"op": "done"}')
        data = generation.data
        return json.dumps(
            {
                "ok": {
                    "data": data.model_dump(mode="json") if isinstance(data, BaseModel) else data,
                    "cost": generation.cost.model_dump(mode="json"),
                }
            }
        )

    return generate


type _Sent = tuple[str, int, list[tuple[str, str]], bytes] | tuple[str, str]


# One per connection pool, shared by every run on its client: two runs each held to the limit would queue twice it.
_CONNECTIONS: weakref.WeakKeyDictionary[httpcore.AsyncConnectionPool, asyncio.Semaphore] = weakref.WeakKeyDictionary()
# Requests left to finish after their run stopped waiting; the loop holds a task only weakly.
_FINISHING: set[asyncio.Task[_Sent]] = set()


class _Handoff(Protocol):
    """The core's record of whether a request this client queued went out; `fastbrowse._native.Handoff`."""

    def queue(self) -> None: ...

    def take(self) -> bool: ...

    def refused(self) -> None: ...


def _connections(client: httpx.AsyncClient, url: str) -> asyncio.Semaphore | None:
    """The connections the pool `url` goes through may open, or None when its transport sets no limit.

    The core sends a pass's batches together, hundreds on a long page. In an httpx pool that queues past its
    `max_connections`, and httpcore's queue bookkeeping redoes every queued request on each change, so dropping a
    thousand of them held the event loop for seconds. A request beyond the limit waits here instead, where dropping it
    holds nothing. The limit counts requests, not connections, so an HTTP/2 pool, whose connection carries many
    streams, is held to it too: the pool learns how many streams a connection takes only once it has connected, and
    queues until then. A transport other than httpx's own pool, such as a mock, has no limit to read.
    """
    try:
        # httpx and httpcore expose neither the transport for a URL nor a pool's limit; tests/test_native_pool.py
        # fails on a release that renames them.
        transport = client._transport_for_url(httpx.URL(url))
        if not isinstance(transport, httpx.AsyncHTTPTransport):
            return None
        pool = transport._pool
        if not isinstance(pool, httpcore.AsyncConnectionPool):
            return None
        limit = pool._max_connections
    except AttributeError as exc:
        # Refusing the request would stop every run on this httpx; sending it unbounded is how httpx alone behaves.
        warnings.warn(
            f"fastbrowse cannot read this httpx client's connection limit ({exc}), so requests past it queue in "
            "httpcore, where a cancelled run can leave the client raising PoolTimeout",
            RuntimeWarning,
            stacklevel=2,
        )
        return None
    # httpcore stores an unlimited pool as sys.maxsize.
    if limit == sys.maxsize:
        return None
    free = _CONNECTIONS.get(pool)
    if free is None:
        free = _CONNECTIONS[pool] = asyncio.Semaphore(limit)
    return free


def _settled(sent: asyncio.Task[_Sent]) -> None:
    """Retrieve what a request raised once nobody waits for it, so asyncio has no unread exception to report: a run
    cancelled just before the caller closed its client leaves a request to start on a closed client."""
    if not sent.cancelled():
        sent.exception()


class _Abandoned(Exception):
    """Nobody waits for the answer being read any longer."""


class _Waited(httpx.AsyncByteStream):
    """An answer's body as it comes off the network, which stops once nobody waits for it.

    httpx yields decoded bytes, and a compressed chunk can decode to none while it resets the read timeout, so a check
    between decoded chunks never runs while such chunks keep coming, and the connection stays held. Each network chunk
    is checked here instead, before httpx decodes it.
    """

    def __init__(self, stream: httpx.AsyncByteStream, waited: asyncio.Event) -> None:
        self.stream = stream
        self.waited = waited

    async def __aiter__(self) -> AsyncIterator[bytes]:
        async for chunk in self.stream:
            if not self.waited.is_set():
                raise _Abandoned
            yield chunk

    async def aclose(self) -> None:
        await self.stream.aclose()


def _http(client: httpx.AsyncClient) -> Callable[..., Awaitable[_Sent]]:
    async def exchange(
        method: str,
        url: str,
        headers: list[tuple[str, str]],
        body: bytes,
        max_bytes: int | None,
        silence: float,
        waited: asyncio.Event,
        handoff: _Handoff,
    ) -> _Sent:
        try:
            # The core's timeout bounds each silence, not the whole answer, as an httpx timeout does.
            request = client.build_request(method, url, headers=headers, content=body or None, timeout=silence)
            # The core follows redirects itself, checking each against the run's allowed origins.
            response = await client.send(request, stream=True, follow_redirects=False)
            # An answer nobody waits for any longer is not worth its connection. An AsyncClient's answer always
            # streams asynchronously; a sync stream would fail in aiter_bytes below as it does without this.
            if isinstance(response.stream, httpx.AsyncByteStream):
                response.stream = _Waited(response.stream, waited)
            try:
                read = bytearray()
                async for chunk in response.aiter_bytes():
                    read.extend(chunk)
                    # One byte past the bound shows the core it was passed, without the rest landing in memory.
                    if max_bytes is not None and len(read) > max_bytes:
                        break
                content = bytes(read if max_bytes is None else read[: max_bytes + 1])
            finally:
                await response.aclose()
        except _Abandoned:
            return ("transient", "Abandoned")
        except (httpx.PoolTimeout, httpx.ConnectTimeout, httpx.ConnectError) as exc:
            # httpx raises these before the request has a connection: waiting for one from the pool, or opening one,
            # which httpcore maps from its TCP connect and TLS handshake alone. No byte of the request was written, so
            # it is not billed, as one the bridge gave up waiting for is not. A read or write failure, a protocol
            # error or a timeout once connected may follow a sent request, and stays possibly billed.
            handoff.refused()
            return ("timeout" if isinstance(exc, httpx.TimeoutException) else "transient", type(exc).__name__)
        except httpx.TimeoutException as exc:
            return ("timeout", type(exc).__name__)
        except (httpx.NetworkError, httpx.RemoteProtocolError, httpx.ProxyError, httpx.DecodingError) as exc:
            return ("transient", type(exc).__name__)
        except httpx.HTTPError as exc:
            return ("fatal", type(exc).__name__)
        # httpx has decoded the body already, so the coding it was sent with no longer describes these bytes, and a
        # core that decodes what is named would inflate them a second time.
        headers = [
            (name, value) for name, value in response.headers.multi_items() if name.lower() != "content-encoding"
        ]
        return ("ok", response.status_code, headers, content)

    async def send(
        method: str,
        url: str,
        headers: list[tuple[str, str]],
        body: bytes,
        max_bytes: int | None,
        silence: float,
        handoff: _Handoff,
    ) -> _Sent:
        """Send a request for the core, which drops it when the run stops or a batch beside it fails.

        A request dropped while it waits for a connection is cancelled, and `handoff` tells the core it never went out,
        so it costs nothing. One httpx has been handed is left to finish, and its answer goes unread. httpcore 1.0.9,
        the latest release, strands a connection when a task is cancelled inside it: just after the pool assigns it a
        new connection, which stays CONNECTING with no request (encode/httpcore#1093), between connecting and sending,
        which leaves it NEW, or while it closes a response, whose shield holds against anyio's cancellation but not
        asyncio's, which leaves it ACTIVE. Each holds a slot of the pool for good, until every later request on the
        client raises PoolTimeout. A request httpx has been handed is sent as soon as it connects, and billed whether or
        not its answer is read; once nobody waits for it, it stops at its next body chunk off the network, whether or
        not it decodes to any bytes, so it holds its connection for at most one more silence.
        """
        connections = _connections(client, url)
        if connections is not None:
            handoff.queue()
            try:
                # The request carries `silence` as every httpx timeout, its pool timeout included, so httpx would
                # wait that long for a connection; waiting for one here instead, it fails as httpx then does.
                async with asyncio.timeout(silence):
                    await connections.acquire()
            except TimeoutError:
                return ("timeout", "PoolTimeout")
            if not handoff.take():
                # The run withdrew the request as the permit came, and has counted it as never sent.
                connections.release()
                raise asyncio.CancelledError
        waited = asyncio.Event()
        waited.set()
        sent = asyncio.ensure_future(exchange(method, url, headers, body, max_bytes, silence, waited, handoff))
        _FINISHING.add(sent)
        sent.add_done_callback(_FINISHING.discard)
        sent.add_done_callback(_settled)
        if connections is not None:
            sent.add_done_callback(lambda _: connections.release())
        try:
            return await asyncio.shield(sent)
        finally:
            waited.clear()

    return send


def _approver(approve: ApproveCheck) -> Callable[[str], Awaitable[bool]]:
    """`approve` as the core calls it, with the held step as JSON. A raise is no answer, not a failed run."""

    async def ask(request: str) -> bool:
        return await approve(AuthorizeRequest.model_validate_json(request))

    return ask


def _check(check_access: Callable[[], Awaitable[None]]) -> Callable[[], Awaitable[str | None]]:
    async def checked() -> str | None:
        try:
            await check_access()
        except Exception as exc:
            # The run names only the exception's type, never its text.
            return type(exc).__name__
        return None

    return checked


async def run(task: str, arguments: dict[str, Any]) -> RunResult:
    """Run `task` with `run_task`'s `arguments` on the Rust core, and return its result."""
    # The Rust core, built from crates/fastbrowse-py into this package; compiled, so the checker has no types for it.
    core: Any = importlib.import_module("fastbrowse._native")

    raised = _Raised()
    on_event: EventHandler | None = arguments["on_event"]
    on_frame: FrameHandler | None = arguments["on_frame"]
    until: UntilCheck | None = arguments["until"]
    approve: ApproveCheck | None = arguments["approve"]
    secrets: SecretResolver | None = arguments["secrets"]
    check_access: Callable[[], Awaitable[None]] | None = arguments["check_access"]
    open_browser: Callable[[], Awaitable[str]] | None = arguments["open_browser"]
    page_ready: Callable[[], Awaitable[None]] | None = arguments["page_ready"]
    jev: JevClient | None = arguments["jev"]
    llm: LLMClient | None = arguments["llm"]
    http: httpx.AsyncClient | None = arguments["http"]

    async def event(payload: str) -> None:
        if on_event is not None:
            await on_event(_event(payload))

    # A `traced()` block collecting this run's events gets the core's too.
    events = collecting()
    config: Config | None = arguments["config"]
    settings: Mapping[str, str] | None = arguments["settings"]
    refs = None if secrets is None else json.dumps([ref.model_dump(mode="json") for ref in secrets.available()])
    try:
        # Settings passed in are read as the run is made, so a refusal can come before the run starts.
        native = core.run_task(
            run_task_json(task, arguments),
            browser_api_key=arguments["browser_api_key"],
            secrets=refs,
            config=None if config is None else config.model_dump_json(),
            settings=None if settings is None else json.dumps(dict(settings)),
            on_event=None if on_event is None else raised.wrap(event),
            on_frame=None if on_frame is None else raised.wrap(on_frame),
            until=None if until is None else raised.wrap(until),
            approve=None if approve is None else _approver(approve),
            steer=arguments["steer"],
            resolve_secret=None if secrets is None else raised.wrap(secrets.resolve),
            check_access=None if check_access is None else _check(check_access),
            open_browser=None if open_browser is None else raised.wrap(open_browser),
            page_ready=None if page_ready is None else raised.wrap(page_ready),
            jev=None if jev is None else _jev(jev),
            llm=None if llm is None else _llm(llm),
            http=None if http is None else _http(http),
            trace=events is not None,
        )
    except core.RunRefused as exc:
        raise _refusal(exc, raised) from None
    try:
        payload, frame = await native
    except core.RunRefused as exc:
        refusal = _refusal(exc, raised)
        if isinstance(refusal, asyncio.CancelledError):
            # Settled in the same moment as the refusal, so this does not wait.
            refusal = _cancelled(refusal, await native.finished)
        # A callback can fail as the run completes, so the finished receipt covers either outcome.
        elif exc.args[0] == "callback" and (receipt := await native.finished):
            refusal.__dict__["receipt"] = CancellationReceipt.model_validate_json(receipt)
        raise refusal from None
    except asyncio.CancelledError as exc:
        # The browser is closed before the cancellation reaches the caller, and what the run spent comes with it.
        finished = asyncio.ensure_future(native.finished)
        while True:
            try:
                receipt = await asyncio.shield(finished)
                break
            except asyncio.CancelledError:
                # A second cancellation must not interrupt the core's cleanup: its receipt is the only record of spend.
                if finished.cancelled():
                    raise
                continue
        if receipt is None:
            raise
        raise _cancelled(exc, receipt) from None
    finally:
        if events is not None:
            events.extend(_on_this_clock(json.loads(native.trace_events()), time.monotonic() - core.monotonic()))
    # The final frame is excluded from the JSON, so the core hands its bytes over separately.
    return RunResult.model_validate_json(payload).model_copy(update={"final_frame": frame})


def _refusal(exc: Exception, raised: _Raised) -> BaseException:
    """What `run_task` raises for a run the core refused, by the kind the core names."""
    kind, message = exc.args
    if kind in {"configuration", "recording"}:
        error = ConfigurationError(message) if kind == "configuration" else RecordingError(message)
        if receipt := getattr(exc, "receipt", None):
            error.receipt = CancellationReceipt.model_validate_json(receipt)
        return error
    if kind == "cancelled":
        return asyncio.CancelledError(message)
    if kind == "callback" and raised.first is not None:
        return raised.first
    return ValueError(message)


def _cancelled(exc: asyncio.CancelledError, receipt: str | None) -> asyncio.CancelledError:
    """`exc` as a `RunCancelled` carrying the core's receipt, or as it is when the core sent none."""
    if receipt is None:
        return exc
    return RunCancelled(*exc.args, receipt=CancellationReceipt.model_validate_json(receipt))


def _on_this_clock(events: list[dict[str, Any]], offset: float) -> list[dict[str, Any]]:
    """The core's trace events with their times moved onto this process's `time.monotonic()`."""
    return [
        event | {name: event[name] + offset for name in ("began", "ended") if isinstance(event.get(name), int | float)}
        for event in events
    ]


_PAGE_ERRORS: dict[str, type[BrowserError]] = {
    error.__name__: error
    for error in (
        BrowserError,
        ContextLost,
        BrowserUnavailable,
        ScreenshotsUnavailable,
        NavigationTimeout,
        SiteUnreachable,
        BrowserUnresponsive,
        PageUnresponsive,
        _ScriptError,
    )
}


def _page_error(failed: Exception) -> BrowserError:
    kind, message = failed.args
    if kind == OriginNotAllowed.__name__:
        return OriginNotAllowed()
    return _PAGE_ERRORS.get(kind, BrowserError)(message)


class NativePage:
    """A page the Rust core drives: what `connect_cdp` yields."""

    def __init__(self, page: Any, failed: type[Exception]) -> None:
        self._page = page
        self._failed = failed

    async def _call[T](self, awaiting: Awaitable[T]) -> T:
        try:
            return await awaiting
        except self._failed as exc:
            raise _page_error(exc) from None

    async def observe(self) -> Observation:
        return Observation.model_validate_json(await self._call(self._page.observe()))

    async def capture(self) -> Capture:
        return Capture.model_validate_json(await self._call(self._page.capture()))

    async def act(self, action: Action, observation: Observation) -> ActResult:
        acted = self._page.act(action.model_dump_json(), observation.model_dump_json())
        return ActResult.model_validate_json(await self._call(acted))

    async def navigate(self, url: str, load_timeout_seconds: float = 15.0, *, back_to: str | None = None) -> None:
        await self._call(self._page.navigate(url, load_timeout_seconds, back_to))

    async def screenshot(self) -> bytes:
        return await self._call(self._page.screenshot())

    async def origin(self) -> str:
        return await self._call(self._page.origin())

    async def address(self) -> str:
        return await self._call(self._page.address())

    async def document_changed(self, observation: Observation) -> bool:
        return await self._call(self._page.document_changed(observation.model_dump_json()))

    async def response_status(self) -> int | None:
        return await self._call(self._page.response_status())

    @property
    def artifacts(self) -> tuple[Artifact, ...]:
        return tuple(Artifact.model_validate(artifact) for artifact in json.loads(self._page.artifacts()))

    @property
    def downloads(self) -> tuple[Download, ...]:
        """Every file the page offered to save, kept or not, oldest first."""
        return tuple(Download.model_validate(download) for download in json.loads(self._page.downloads()))

    def withhold_frames(self, withheld: bool) -> None:
        self._page.withhold_frames(withheld)


def _sink(sink: ArtifactSink) -> Callable[[str, str, str, bytes], Awaitable[str]]:
    async def put(kind: str, name: str, mime_type: str, content: bytes) -> str:
        return (await sink.put(ArtifactKind(kind), name, mime_type, content)).model_dump_json()

    return put


@asynccontextmanager
async def connect_cdp(arguments: dict[str, Any]) -> AsyncGenerator[NativePage]:
    """`connect_cdp` with its `arguments` on the Rust core."""
    core: Any = importlib.import_module("fastbrowse._native")
    origins, downloads = arguments["allowed_origins"], arguments["downloads"]
    options = {
        **{name: arguments[name] for name in ("port", "cdp_url", "host", "target_match", "attach", "foreground")},
        "allowed_origins": None if origins is None else list(origins),
        "config": _dumped(arguments["config"]),
        "downloads": None if downloads is None else str(downloads),
    }
    check_access, sink = arguments["check_access"], arguments["artifact_sink"]
    opening = core.connect_cdp(
        json.dumps(options),
        check_access=None if check_access is None else _check(check_access),
        artifact_sink=None if sink is None else _sink(sink),
    )
    try:
        page = await opening
    except core.PageFailed as exc:
        raise _page_error(exc) from None
    except asyncio.CancelledError:
        # Cancelled after the page arrived but before this resumed: nobody else will close it.
        if opening.done() and not opening.cancelled() and opening.exception() is None:
            await opening.result().close()
        raise
    try:
        yield NativePage(page, core.PageFailed)
    finally:
        await page.close()


def _cloud_error(failed: Exception) -> CloudBrowserError:
    unavailable, message = failed.args
    return (CloudBrowserUnavailable if unavailable else CloudBrowserError)(message)


async def open_cloud_browser(arguments: dict[str, Any], *, origin: str | None = None) -> CloudBrowser:
    """`open_cloud_browser` with its `arguments` on the Rust core; `origin` stands in for Browser Use Cloud's."""
    core: Any = importlib.import_module("fastbrowse._native")
    viewport = arguments["viewport"]
    metadata = arguments.get("metadata")
    region = arguments.get("region")
    options = {
        **{name: arguments[name] for name in ("browser_api_key", "profile", "timeout_minutes", "proxy_country")},
        "extensions": list(arguments["extensions"]),
        "viewport": None if viewport is None else list(viewport),
        "region": None if region is None else str(region),
        "allow_resizing": bool(arguments.get("allow_resizing", False)),
        "network_policy_id": arguments.get("network_policy_id"),
        "solve_captchas": bool(arguments.get("solve_captchas", True)),
        "pdf_renderer_enabled": bool(arguments.get("pdf_renderer_enabled", True)),
        "metadata": None if metadata is None else dict(metadata),
        "origin": origin,
    }
    try:
        opening = core.open_cloud_browser(json.dumps(options))
    except core.CloudFailed as exc:
        raise _cloud_error(exc) from None
    try:
        return CloudBrowser.model_validate_json(await opening)
    except core.CloudFailed as exc:
        raise _cloud_error(exc) from None
    except asyncio.CancelledError:
        # Cancelled after the browser arrived but before this resumed: nobody else holds its id to stop it.
        if opening.done() and not opening.cancelled() and opening.exception() is None:
            started = CloudBrowser.model_validate_json(opening.result())
            with contextlib.suppress(core.CloudFailed):
                await core.stop_cloud_browser(
                    arguments["browser_api_key"], started.id, region=str(started.region), origin=origin
                )
        raise


async def stop_cloud_browser(browser: CloudBrowser, browser_api_key: str, *, origin: str | None = None) -> None:
    """`stop_cloud_browser` on the Rust core; `origin` stands in for Browser Use Cloud's."""
    core: Any = importlib.import_module("fastbrowse._native")
    try:
        await core.stop_cloud_browser(browser_api_key, browser.id, region=str(browser.region), origin=origin)
    except core.CloudFailed as exc:
        raise _cloud_error(exc) from None


def live_viewer_url(
    live_url: str,
    *,
    read_only: bool = False,
    ui: bool | None = None,
    fit: bool = False,
    stats: bool = False,
) -> str:
    """Format a Browser Use Cloud live viewer URL on the Rust core."""
    core: Any = importlib.import_module("fastbrowse._native")
    return str(core.live_viewer_url(live_url, read_only=read_only, ui=ui, fit=fit, stats=stats))


async def cloud_browser_proxy(
    browser: CloudBrowser,
    browser_api_key: str,
    *,
    origin: str | None = None,
) -> CloudProxyView:
    """Read the current proxy configuration of a kept cloud browser without stopping it."""
    core: Any = importlib.import_module("fastbrowse._native")
    try:
        raw = await core.cloud_browser_proxy(browser_api_key, browser.id, region=str(browser.region), origin=origin)
    except core.CloudFailed as exc:
        raise _cloud_error(exc) from None
    return CloudProxyView.model_validate_json(raw)


async def update_cloud_browser_proxy(
    browser: CloudBrowser,
    browser_api_key: str,
    update: dict[str, Any],
    *,
    origin: str | None = None,
) -> CloudProxyView:
    """Update the proxy configuration of a kept cloud browser without stopping it."""
    core: Any = importlib.import_module("fastbrowse._native")
    payload = {key: value for key, value in update.items() if value is not None}
    try:
        raw = await core.update_cloud_browser_proxy(
            browser_api_key,
            browser.id,
            json.dumps(payload),
            region=str(browser.region),
            origin=origin,
        )
    except core.CloudFailed as exc:
        raise _cloud_error(exc) from None
    return CloudProxyView.model_validate_json(raw)


async def cloud_browser_downloads(
    browser: CloudBrowser,
    browser_api_key: str,
    *,
    limit: int | None = None,
    cursor: str | None = None,
    include_urls: bool = False,
    origin: str | None = None,
) -> CloudDownloadList:
    """List files downloaded by a kept cloud browser without stopping it."""
    core: Any = importlib.import_module("fastbrowse._native")
    try:
        raw = await core.cloud_browser_downloads(
            browser_api_key,
            browser.id,
            limit=limit,
            cursor=cursor,
            include_urls=include_urls,
            region=str(browser.region),
            origin=origin,
        )
    except core.CloudFailed as exc:
        raise _cloud_error(exc) from None
    return CloudDownloadList.model_validate_json(raw)


def program_path() -> str | None:
    """The real path of the script this process runs, as the identity of this install; None when no script is known.

    The core identifies the running fastbrowse by this path (the extension registry keys on it), so a bare name would
    stand for whichever copy comes first on `PATH` instead of the one that is running. The script's name is never
    consulted: a symlink or a renamed entry is the file it points to. Run as a module (`python -m`), there is no
    script. The command to run is chosen by the program name, not by this path.
    """
    if getattr(sys.modules["__main__"], "__spec__", None) is not None:
        return None
    started = Path(sys.argv[0])
    return str(started.resolve()) if started.is_file() else None


def command(program: str) -> NoReturn:
    """Run the Rust core's `program` command in this process with this process's arguments, then exit with its code."""
    core: Any = importlib.import_module("fastbrowse._native")
    # Ctrl-C ends the command as it ends the binary; Python's own handler would wait for the core to return first.
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    sys.stdout.flush()
    commit = build.identity()
    sys.exit(
        core.cli_main(
            program,
            sys.argv[1:],
            commit["git_sha"],
            commit["git_dirty"],
            identity=program_path(),
            **build.install_facts(),
        )
    )
