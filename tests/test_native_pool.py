"""A caller's own `httpx.AsyncClient` with a connection limit outlives a run that sent it more requests than that.

The core sends a pass's Jev batches together and drops the rest when the run is cancelled. Cancelling them inside
httpcore 1.0.9's pool stranded connections, so every later request on the client raised PoolTimeout, and the queue
past the limit held the caller's event loop for seconds (#1374). These runs reach a local System One server through
the caller's client, with no mock between the core and the pool.
"""

import asyncio
import gc
import json
import time
import warnings
import zlib
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

import httpcore
import httpx
import pytest
from pydantic import TypeAdapter

from fastbrowse import native, run_task
from fastbrowse.jev import Question
from fastbrowse.models import Operation, RunCancelled
from fastbrowse.telemetry import traced
from tests.scripted import ScriptedJev, ScriptedLLM, Step, steps

QUESTION: TypeAdapter[Question] = TypeAdapter(Question)
# Every passage of the page names an item, so every question the count asks about one carries this.
PASSAGE = "Item number"


def page(items: int) -> str:
    rows = "".join(f"<p>Item number {n} costs {n * 3} dollars and ships in {n} days.</p>" for n in range(items))
    return f"<html><head><title>Items</title></head><body><main><h1>Items</h1>{rows}</main></body></html>"


# The driver's done counts the items, which code works out with a question about each passage of the page.
COUNT = Step(
    operation=Operation.DONE,
    label="",
    pick=json.dumps(
        [
            {
                "text": "The page lists 0 items.",
                "across": True,
                "quotes": [],
                "pages": ["https://shop.example/items"],
                "tally": {"op": "count", "of": "item", "field": None, "written": "0"},
                "within": None,
            }
        ]
    ),
)


class Jev:
    """A System One host that answers as the scripted Jev does, but holds every question about a passage of the page
    until `answer_held` is set, as a provider that has slowed down does."""

    def __init__(self) -> None:
        self.scripted = ScriptedJev(steps(""))
        self.answer_held = asyncio.Event()
        self.received = 0
        self.held = 0
        self.unanswered = 0
        self.all_answered = asyncio.Event()
        # A request of the caller's own that holds its connection until `released` is set.
        self.holding = asyncio.Event()
        self.released = asyncio.Event()

    async def serve(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while head := await reader.readuntil(b"\r\n\r\n"):
                lines = head.decode().split("\r\n")
                length = next(
                    (int(line.split(":")[1]) for line in lines if line.lower().startswith("content-length")), 0
                )
                body = await reader.readexactly(length)
                if lines[0].startswith("GET /ping"):
                    answer = b"{}"
                elif lines[0].startswith("GET /hold"):
                    self.holding.set()
                    await self.released.wait()
                    answer = b"{}"
                else:
                    self.received += 1
                    request = json.loads(body)
                    if PASSAGE in json.dumps(request["questions"]):
                        self.held += 1
                        self.unanswered += 1
                        await self.answer_held.wait()
                        self.unanswered -= 1
                        if not self.unanswered:
                            self.all_answered.set()
                    answer = await self.answer(request)
                writer.write(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s" % (len(answer), answer))
                await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            writer.close()

    async def answer(self, request: dict) -> bytes:
        # The wire nests a yes/no question's two descriptions under `criteria`; the Python model holds them flat.
        asked = {
            key: QUESTION.validate_python(
                question | question.pop("criteria", {}) if question["type"] == "noul" else question
            )
            for key, question in request["questions"].items()
        }
        answers = {}
        for key, answer in (await self.scripted.evaluate(request["state"], asked)).answers.items():
            wire = answer.model_dump(mode="json")
            if wire["type"] == "noul":
                wire["noul"] = wire.pop("probability")
            answers[key] = wire
        return json.dumps({"answers": answers, "usage": {"input_tokens": 1}}).encode()


def state(info: str) -> str:
    """The state in httpcore's description of a connection: "CONNECTING" before it has one, else the HTTP/1.1
    connection's, as in "'http://127.0.0.1:80', HTTP/1.1, IDLE, Request Count: 1"."""
    return info.split(", ")[2] if ", " in info else info


@contextmanager
def watched(loop_lag: list[float]) -> Generator[None]:
    """Record in `loop_lag` the longest the event loop went without running a 10 ms timer, beyond its 10 ms."""

    async def watch() -> None:
        while True:
            before = time.perf_counter()
            await asyncio.sleep(0.01)
            loop_lag[0] = max(loop_lag[0], time.perf_counter() - before - 0.01)

    watcher = asyncio.get_running_loop().create_task(watch())
    try:
        yield
    finally:
        watcher.cancel()


@dataclass
class Cancelled:
    """What a cancelled run left behind."""

    # Requests the run dropped unanswered.
    dropped: int
    # The states the pool's connections are in once the provider has answered.
    states: set[str]
    # A later request's status on the same client.
    status: int
    # The event loop's longest stall, in seconds.
    loop_lag: float
    # Jev requests the provider received, and those the run's receipt bills.
    received: int
    billed: int


# The caller's pool, smaller than the count's batches of questions, so some wait for a connection.
CONNECTIONS = 4
# A long list the count can still ask about: a page of 600 rows needs more context than the decision model takes.
ITEMS = 300


async def cancelled_count(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Cancelled:
    """Cancel a run once its count of a page's items holds every connection of the caller's pool, then let the
    provider answer what it held."""
    # A checkout's `.env` would hand the run a real key.
    monkeypatch.chdir(tmp_path)
    jev = Jev()
    server = await asyncio.start_server(jev.serve, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    html = page(ITEMS)
    transport = httpx.AsyncHTTPTransport(limits=httpx.Limits(max_connections=CONNECTIONS))
    client = httpx.AsyncClient(
        transport=transport,
        timeout=httpx.Timeout(30, pool=10),
        mounts={"https://shop.example": httpx.MockTransport(lambda _: httpx.Response(200, html=html))},
    )
    loop_lag = [0.0]
    async with server, client:
        with traced() as events, watched(loop_lag):
            run = asyncio.create_task(
                run_task(
                    "List every item's price",
                    start="https://shop.example/items",
                    fetch=True,
                    http=client,
                    llm=ScriptedLLM("https://shop.example/items", (COUNT,)),
                    settings={
                        "FASTBROWSE_DECISION_SOURCE": "custom",
                        "FASTBROWSE_DECISION_BASE_URL": f"http://127.0.0.1:{port}",
                        "FASTBROWSE_DECISION_MODEL": "jev-test",
                    },
                )
            )
            async with asyncio.timeout(60):
                while jev.held < CONNECTIONS:
                    assert not run.done(), run.result()
                    await asyncio.sleep(0.05)
            # The rest of the pass is sent meanwhile; the run is then cancelled, as a caller does when it loses a lease.
            await asyncio.sleep(1)
            run.cancel()
            with pytest.raises(RunCancelled) as cancelled:
                await run
            jev.answer_held.set()
            async with asyncio.timeout(10):
                await jev.all_answered.wait()
            # The answers then reach the client, which closes or keeps each connection.
            await asyncio.sleep(0.5)
            dropped = sum(1 for event in events if isinstance(event, dict) and event.get("error") == "cancelled")
            pool = transport._pool
            assert isinstance(pool, httpcore.AsyncConnectionPool)
            states = {state(connection.info()) for connection in pool.connections}
            response = await client.get(f"http://127.0.0.1:{port}/ping", timeout=httpx.Timeout(5, pool=2))
    billed = sum(cancelled.value.receipt.cost.jev_calls_by_purpose().values())
    return Cancelled(dropped, states, response.status_code, loop_lag[0], jev.received, billed)


async def test_a_cancelled_run_leaves_the_callers_pool_serving_and_its_loop_running(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    left = await cancelled_count(tmp_path, monkeypatch)
    # The run had more requests out than the pool has connections, so some waited for one when it was cancelled.
    assert left.dropped > CONNECTIONS
    # A connection CONNECTING or NEW with no request, or ACTIVE with nobody reading it, holds its slot for good.
    assert left.states <= {"IDLE", "CLOSED"}
    assert left.status == 200
    # The bridge does a fixed amount of work on the loop per request, a few milliseconds at most here. A second leaves
    # room for a loaded CI machine.
    assert left.loop_lag < 1.0


async def test_a_cancelled_run_bills_only_the_requests_it_sent(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    left = await cancelled_count(tmp_path, monkeypatch)
    # A request dropped while it waited for a connection never reached the provider, so it costs nothing.
    assert left.billed == left.received


async def test_a_request_the_client_found_no_connection_for_is_not_billed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.chdir(tmp_path)
    jev = Jev()
    jev.answer_held.set()
    server = await asyncio.start_server(jev.serve, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    html = page(3)
    transport = httpx.AsyncHTTPTransport(limits=httpx.Limits(max_connections=1))
    client = httpx.AsyncClient(
        transport=transport,
        mounts={"https://shop.example": httpx.MockTransport(lambda _: httpx.Response(200, html=html))},
    )
    async with server, client:
        # The caller's own request holds the client's one connection, which fastbrowse does not count, so the run's
        # first request is let through to httpx and waits there until httpx gives up on it with PoolTimeout.
        held = asyncio.ensure_future(client.get(f"http://127.0.0.1:{port}/hold", timeout=120))
        await jev.holding.wait()
        run = asyncio.ensure_future(
            run_task(
                "List every item's price",
                start="https://shop.example/items",
                fetch=True,
                http=client,
                llm=ScriptedLLM("https://shop.example/items"),
                settings={
                    "FASTBROWSE_DECISION_SOURCE": "custom",
                    "FASTBROWSE_DECISION_BASE_URL": f"http://127.0.0.1:{port}",
                    "FASTBROWSE_DECISION_MODEL": "jev-test",
                },
            )
        )
        pool = transport._pool
        assert isinstance(pool, httpcore.AsyncConnectionPool)
        # The run's request queues in httpcore behind the caller's, then leaves the queue when httpx gives up.
        async with asyncio.timeout(60):
            while len(pool._requests) < 2:
                assert not run.done(), run.result()
                await asyncio.sleep(0.05)
            while len(pool._requests) > 1:
                assert not run.done(), run.result()
                await asyncio.sleep(0.05)
        jev.released.set()
        await held
        async with asyncio.timeout(120):
            result = await run
    # httpx raised PoolTimeout before it had a connection to send on, so that attempt reached no provider.
    assert sum(result.cost.jev_calls_by_purpose().values()) == jev.received


class Handoff:
    """The core's handoff as a request to the client's own pool sees it."""

    def __init__(self) -> None:
        self.queued = False
        self.taken = False

    def queue(self) -> None:
        self.queued = True

    def take(self) -> bool:
        self.taken = True
        return True

    def refused(self) -> None:
        self.taken = False


@contextmanager
def unretrieved(loop: asyncio.AbstractEventLoop) -> Generator[list[dict]]:
    """Collect what the loop reports, such as a task's exception nobody retrieved."""
    reported: list[dict] = []
    loop.set_exception_handler(lambda _, context: reported.append(context))
    try:
        yield reported
    finally:
        loop.set_exception_handler(None)


async def trickling(stop: asyncio.Event, closed: asyncio.Event, *, gzip: bool = False) -> tuple[asyncio.Server, int]:
    """A server that answers every request with a body it sends a chunk at a time until `stop` is set, and sets
    `closed` when a client hangs up. With `gzip`, the body is gzip whose chunks after the first decode to nothing."""

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            await reader.readuntil(b"\r\n\r\n")
            if gzip:
                writer.write(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\n\r\n")
                compressor = zlib.compressobj(wbits=31)
                head = compressor.compress(b"x") + compressor.flush(zlib.Z_SYNC_FLUSH)
                writer.write(b"%x\r\n%s\r\n" % (len(head), head))
                # An empty stored DEFLATE block: valid gzip data that decodes to no bytes.
                chunk = b"5\r\n\x00\x00\x00\xff\xff\r\n"
            else:
                writer.write(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                chunk = b"1\r\nx\r\n"
            while not stop.is_set():
                writer.write(chunk)
                await writer.drain()
                await asyncio.sleep(0.05)
        except ConnectionError:
            pass
        finally:
            closed.set()
            writer.close()

    server = await asyncio.start_server(serve, "127.0.0.1", 0)
    return server, server.sockets[0].getsockname()[1]


def test_the_pools_limit_is_read_from_httpx() -> None:
    client = httpx.AsyncClient(limits=httpx.Limits(max_connections=3))
    # An httpx or httpcore release that renames what the limit is read from warns instead, which fails here.
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        connections = native._connections(client, "https://jev.example")
    assert isinstance(connections, asyncio.Semaphore)
    assert connections._value == 3


def test_an_unreadable_limit_is_said() -> None:
    transport = httpx.AsyncHTTPTransport(limits=httpx.Limits(max_connections=3))
    del transport._pool
    with pytest.warns(RuntimeWarning, match="PoolTimeout"):
        assert native._connections(httpx.AsyncClient(transport=transport), "https://jev.example") is None


async def test_a_request_waits_for_a_connection_no_longer_than_its_timeout() -> None:
    stop, closed = asyncio.Event(), asyncio.Event()
    server, port = await trickling(stop, closed)
    async with server, httpx.AsyncClient(limits=httpx.Limits(max_connections=1)) as client:
        send = native._http(client)
        url = f"http://127.0.0.1:{port}/"
        holding = asyncio.ensure_future(send("GET", url, [], b"", None, 5.0, Handoff()))
        await asyncio.sleep(0.2)
        waiting = Handoff()
        began = time.perf_counter()
        # httpx would raise PoolTimeout once the request's timeout passed with no connection free.
        assert await send("GET", url, [], b"", None, 0.3, waiting) == ("timeout", "PoolTimeout")
        assert time.perf_counter() - began < 2
        assert waiting.queued and not waiting.taken
        stop.set()
        await holding


@pytest.mark.parametrize("gzip", [False, True], ids=["plain", "gzip"])
async def test_a_dropped_request_stops_reading_its_answer(gzip: bool) -> None:
    stop, closed = asyncio.Event(), asyncio.Event()
    server, port = await trickling(stop, closed, gzip=gzip)
    async with server, httpx.AsyncClient(limits=httpx.Limits(max_connections=1)) as client:
        sent = asyncio.ensure_future(
            native._http(client)("GET", f"http://127.0.0.1:{port}/", [], b"", None, 5.0, Handoff())
        )
        await asyncio.sleep(0.3)
        sent.cancel()
        # The body keeps coming, a chunk every 50 ms, well inside the request's timeout; read to its end, it would hold
        # the connection until the server stops. Gzip chunks that decode to nothing still count as chunks.
        async with asyncio.timeout(2):
            await closed.wait()
        stop.set()


async def test_a_request_left_to_finish_on_a_closed_client_reports_nothing() -> None:
    stop, closed = asyncio.Event(), asyncio.Event()
    server, port = await trickling(stop, closed)
    stop.set()
    with unretrieved(asyncio.get_running_loop()) as reported:
        async with server:
            client = httpx.AsyncClient(limits=httpx.Limits(max_connections=1))
            sent = asyncio.ensure_future(
                native._http(client)("GET", f"http://127.0.0.1:{port}/", [], b"", None, 5.0, Handoff())
            )
            # The request is handed to httpx, but has not started, when its run is cancelled and the caller closes the
            # client.
            await asyncio.sleep(0)
            sent.cancel()
            await client.aclose()
            with pytest.raises(asyncio.CancelledError):
                await sent
            await asyncio.sleep(0.1)
            gc.collect()
    assert reported == []
