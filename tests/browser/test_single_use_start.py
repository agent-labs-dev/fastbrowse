"""A start that signs the run in once is opened once: the browser carries on with the session the HTTP read was given
(#1599)."""

import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

import pytest

from fastbrowse import run_task
from fastbrowse.evals.harness import find_chrome
from fastbrowse.models import LocalChrome, Status
from tests.scripted import ScriptedJev, ScriptedLLM, quoting

WELCOME = "Welcome back, member"
# Built by a script, so the HTTP read cannot read it and the run takes it to a browser.
APP = f"<!doctype html><title>App</title><body><script>document.body.textContent = {WELCOME!r};</script></body>"
DENIED = "<!doctype html><title>Denied</title><body><p>Access denied, this link was already used.</p></body>"


class Gate(BaseHTTPRequestHandler):
    """A gate that trades a token for a session cookie once, as a single-use sign-in link does: the token's first
    request answers a cookie and a redirect, a used token is denied whatever cookie comes with it, and a request
    without the cookie is denied."""

    used: set[str]

    def log_message(self, format: str, *args: object) -> None:
        pass

    def do_GET(self) -> None:
        url = urlsplit(self.path)
        token = parse_qs(url.query).get("gate", [None])[0]
        if token is not None and token not in self.used:
            self.used.add(token)
            self.send_response(302)
            self.send_header("Location", url.path)
            self.send_header("Set-Cookie", "session=granted; HttpOnly; Path=/")
            self.end_headers()
            return
        signed_in = token is None and "session=granted" in self.headers.get("Cookie", "")
        body = APP if signed_in else DENIED
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(body.encode())


@pytest.fixture
def gate() -> Iterator[str]:
    handler = type("OnceGate", (Gate,), {"used": set()})
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}/app?gate=once"
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


async def test_a_browser_carries_on_with_the_session_a_single_use_start_granted(gate: str) -> None:
    if find_chrome() is None:
        pytest.skip("Chrome is not installed")
    done = quoting(WELCOME)
    result = await run_task(
        "Open the app and report its greeting.",
        start=gate,
        chrome=LocalChrome(),
        jev=ScriptedJev((done,)),
        llm=ScriptedLLM(script=(done,)),
    )
    assert result.status == Status.COMPLETE, result.error
    assert result.answer is not None and WELCOME in result.answer
