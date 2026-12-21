"""`open_cloud_browser` and `stop_cloud_browser` on the Rust core, against a stand-in for Browser Use Cloud."""

import asyncio
import json
import threading
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

import fastbrowse
from fastbrowse import (
    CloudBrowser,
    CloudBrowserError,
    CloudBrowserUnavailable,
    CloudDownloadFile,
    CloudDownloadList,
    CloudProxyMode,
    CloudProxyView,
    CloudRegion,
    live_viewer_url,
    native,
)

EXTENSION = "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f"

type Reply = tuple[int, dict[str, Any] | None]


@dataclass
class Cloud:
    """Answers each request with `answer(method, path)` and records what it was sent."""

    origin: str
    answer: Callable[[str, str], Reply]
    requests: list[tuple[str, str, dict[str, Any] | None, str | None]] = field(default_factory=list)

    def calls(self) -> list[str]:
        return [f"{method} {path}" for method, path, _, _ in self.requests]

    def wait_for(self, call: str) -> None:
        for _ in range(100):
            if call in self.calls():
                return
            time.sleep(0.02)
        raise AssertionError(f"{call} never arrived: {self.calls()}")


def created(cloud: Cloud, cdp_url: str | None = None) -> dict[str, Any]:
    return {
        "id": "kept",
        "cdpUrl": cdp_url or cloud.origin,
        "liveUrl": "https://live.test/kept",
        "webSocketDebuggerUrl": "ws://cdp.test/devtools/browser/kept",
    }


@pytest.fixture
def cloud() -> Iterator[Cloud]:
    holder: list[Cloud] = []

    class Handler(BaseHTTPRequestHandler):
        def _serve(self) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            body = json.loads(self.rfile.read(length)) if length else None
            server = holder[0]
            server.requests.append((self.command, self.path, body, self.headers.get("X-Browser-Use-API-Key")))
            status, reply = server.answer(self.command, self.path)
            payload = b"" if reply is None else json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST = do_PATCH = _serve

        def log_message(self, format: str, *args: Any) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    fake = Cloud(f"http://127.0.0.1:{server.server_port}", lambda method, path: (500, None))
    fake.answer = lambda method, path: (200, created(fake))
    holder.append(fake)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield fake
    server.shutdown()


def arguments(**changes: Any) -> dict[str, Any]:
    defaults = {
        "browser_api_key": "key",
        "profile": None,
        "extensions": (),
        "timeout_minutes": 15,
        "proxy_country": "us",
        "viewport": None,
        "region": None,
        "allow_resizing": False,
        "network_policy_id": None,
        "solve_captchas": True,
        "pdf_renderer_enabled": True,
        "metadata": None,
    }
    return defaults | changes


def test_the_kept_browser_api_is_public() -> None:
    for name in (
        "open_cloud_browser",
        "stop_cloud_browser",
        "cloud_browser_proxy",
        "update_cloud_browser_proxy",
        "cloud_browser_downloads",
        "live_viewer_url",
        "CloudBrowser",
        "CloudDownloadFile",
        "CloudDownloadList",
        "CloudProxyMode",
        "CloudProxyView",
        "CloudRegion",
        "CloudBrowserError",
    ):
        assert name in fastbrowse.__all__


async def test_a_kept_browser_is_started_as_a_run_starts_one_and_left_running(cloud: Cloud) -> None:
    options = arguments(profile="profile-1", timeout_minutes=120, viewport=(1280, 800))
    browser = await native.open_cloud_browser(options, origin=cloud.origin)
    assert browser == CloudBrowser(
        id="kept", cdp_url="ws://cdp.test/devtools/browser/kept", live_url="https://live.test/kept"
    )
    await asyncio.sleep(0.2)
    assert cloud.calls() == ["POST /api/v4/browsers", "GET /json/version"]
    _, _, body, key = cloud.requests[0]
    assert key == "key"
    assert body == {
        "timeout": 120,
        "proxyCountryCode": "us",
        "solveCaptchas": True,
        "pdfRendererEnabled": True,
        "allowResizing": False,
        "profileId": "profile-1",
        "browserScreenWidth": 1280,
        "browserScreenHeight": 800,
    }
    await native.stop_cloud_browser(browser, "key", origin=cloud.origin)
    assert cloud.calls()[-1] == "PATCH /api/v4/browsers/kept"
    assert cloud.requests[-1][2] == {"action": "stop"}


async def test_a_browser_with_extensions_is_created_and_stopped_by_its_stored_fields(cloud: Cloud) -> None:
    cloud.answer = lambda method, path: (200, created(cloud, "wss://cdp.test/browser/kept"))
    browser = await native.open_cloud_browser(arguments(extensions=[EXTENSION]), origin=cloud.origin)
    assert browser.cdp_url == "wss://cdp.test/browser/kept"
    assert cloud.requests[0][2] == {
        "timeout": 15,
        "extensionIds": [EXTENSION],
        "proxyCountryCode": "us",
        "solveCaptchas": True,
        "pdfRendererEnabled": True,
        "allowResizing": False,
        "browserScreenWidth": 1120,
        "browserScreenHeight": 780,
    }
    stored = CloudBrowser.model_validate(json.loads(browser.model_dump_json()))
    await native.stop_cloud_browser(stored, "key", origin=cloud.origin)
    assert cloud.calls() == ["POST /api/v4/browsers", "PATCH /api/v4/browsers/kept"]


async def test_a_failed_start_stops_the_browser_it_created(cloud: Cloud) -> None:
    cloud.answer = lambda method, path: (404, None) if method == "GET" else (200, created(cloud))
    with pytest.raises(CloudBrowserError, match="answered HTTP 404") as raised:
        await native.open_cloud_browser(arguments(), origin=cloud.origin)
    assert not isinstance(raised.value, CloudBrowserUnavailable)
    assert cloud.calls() == ["POST /api/v4/browsers", "GET /json/version", "PATCH /api/v4/browsers/kept"]


async def test_a_cancelled_start_stops_the_browser_it_created(cloud: Cloud) -> None:
    def slow(method: str, path: str) -> Reply:
        if method == "POST":
            time.sleep(0.3)
        return 200, created(cloud)

    cloud.answer = slow
    opening = asyncio.create_task(native.open_cloud_browser(arguments(), origin=cloud.origin))
    await asyncio.sleep(0.05)
    opening.cancel()
    with pytest.raises(asyncio.CancelledError):
        await opening
    await asyncio.to_thread(cloud.wait_for, "PATCH /api/v4/browsers/kept")


async def test_an_unreachable_service_is_unavailable(cloud: Cloud) -> None:
    cloud.answer = lambda method, path: (503, None)
    with pytest.raises(CloudBrowserUnavailable):
        await native.open_cloud_browser(arguments(), origin=cloud.origin)


async def test_bad_options_are_refused_before_any_request(cloud: Cloud) -> None:
    with pytest.raises(CloudBrowserError, match="UUIDs"):
        await native.open_cloud_browser(arguments(extensions=["not-a-uuid"]), origin=cloud.origin)
    with pytest.raises(ValueError, match="timeout_minutes"):
        await native.open_cloud_browser(arguments(timeout_minutes=-1), origin=cloud.origin)
    with pytest.raises(CloudBrowserError, match="credential"):
        await native.open_cloud_browser(
            arguments(metadata={"url": "https://ops:m3ta-pw@h.test/"}),
            origin=cloud.origin,
        )
    with pytest.raises(CloudBrowserError, match="credential"):
        await native.open_cloud_browser(
            arguments(metadata={"https://ops:k3y-pw@h.test/": "v"}),
            origin=cloud.origin,
        )
    assert cloud.requests == []


async def test_a_stop_the_service_refuses_raises(cloud: Cloud) -> None:
    cloud.answer = lambda method, path: (404, None)
    browser = CloudBrowser(id="gone", cdp_url="ws://x")
    with pytest.raises(CloudBrowserError, match="HTTP 404"):
        await native.stop_cloud_browser(browser, "key", origin=cloud.origin)


async def test_v4_cloud_options_and_explicit_null_proxy(cloud: Cloud) -> None:
    policy = "11111111-2222-4333-8444-555555555555"
    cloud.answer = lambda method, path: (200, created(cloud, "wss://cdp.test/browser/v4"))
    browser = await native.open_cloud_browser(
        arguments(
            proxy_country=None,
            region=CloudRegion.EU,
            allow_resizing=True,
            network_policy_id=policy,
            solve_captchas=False,
            pdf_renderer_enabled=False,
            metadata={"env": "staging"},
        ),
        origin=cloud.origin,
    )
    assert browser.region is CloudRegion.EU
    assert cloud.requests[0][2] == {
        "timeout": 15,
        "proxyCountryCode": None,
        "solveCaptchas": False,
        "pdfRendererEnabled": False,
        "allowResizing": True,
        "networkPolicyId": policy,
        "browserScreenWidth": 1120,
        "browserScreenHeight": 780,
        "metadata": {"env": "staging"},
    }


async def test_omitted_region_uses_fastbrowse_cloud_region_env(cloud: Cloud, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("FASTBROWSE_CLOUD_REGION", "eu")
    cloud.answer = lambda method, path: (200, created(cloud, "wss://cdp.test/browser/eu"))
    browser = await native.open_cloud_browser(arguments(), origin=cloud.origin)
    assert browser.region is CloudRegion.EU


async def test_kept_browser_proxy_and_downloads_leave_browser_running(cloud: Cloud) -> None:
    def serve(method: str, path: str) -> Reply:
        if method == "GET" and path == "/api/v4/browsers/kept/proxy":
            return 200, {"mode": "managed", "country": "us", "exitIp": "198.51.100.7"}
        if method == "PATCH" and path == "/api/v4/browsers/kept/proxy":
            return 200, {"mode": "direct", "country": None, "exitIp": "203.0.113.9"}
        if method == "GET" and path.startswith("/api/v4/browsers/kept/downloads"):
            return 200, {
                "files": [
                    {
                        "path": "report.pdf",
                        "size": 1024,
                        "lastModified": "2026-12-21T10:00:00Z",
                        "url": "https://downloads.test/report.pdf?sig=1",
                    }
                ],
                "nextCursor": "next-1",
                "hasMore": True,
            }
        return 404, None

    cloud.answer = serve
    browser = CloudBrowser(id="kept", cdp_url="wss://cdp.test/kept", region=CloudRegion.EU)
    proxy = await native.cloud_browser_proxy(browser, "key", origin=cloud.origin)
    assert proxy == CloudProxyView(mode=CloudProxyMode.MANAGED, country="us", exit_ip="198.51.100.7")
    updated = await native.update_cloud_browser_proxy(browser, "key", {"mode": "direct"}, origin=cloud.origin)
    assert updated == CloudProxyView(mode=CloudProxyMode.DIRECT, country=None, exit_ip="203.0.113.9")
    downloads = await native.cloud_browser_downloads(
        browser, "key", limit=10, cursor="cur/1", include_urls=True, origin=cloud.origin
    )
    assert downloads == CloudDownloadList(
        files=(
            CloudDownloadFile(
                path="report.pdf",
                size=1024,
                last_modified="2026-12-21T10:00:00Z",
                url="https://downloads.test/report.pdf?sig=1",
            ),
        ),
        next_cursor="next-1",
        has_more=True,
    )
    await asyncio.sleep(0.1)
    assert cloud.calls() == [
        "GET /api/v4/browsers/kept/proxy",
        "PATCH /api/v4/browsers/kept/proxy",
        "GET /api/v4/browsers/kept/downloads?limit=10&cursor=cur%2F1&includeUrls=true",
    ]


def test_live_viewer_url_preserves_fragment_and_replaces_duplicates() -> None:
    raw = "https://live.browser-use.com/view?keep=1&readOnly=false&ui=true#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3Da%2Bb"
    preview = live_viewer_url(raw, read_only=True, ui=False)
    assert preview == (
        "https://live.browser-use.com/view?keep=1&readOnly=true&ui=false#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3Da%2Bb"
    )
    fitted = live_viewer_url(preview, fit=True, stats=True)
    assert fitted == (
        "https://live.browser-use.com/view?keep=1&ui=false&fit=1&stats=true"
        "#wss=wss%3A%2F%2Flive.test%2F%3Ftoken%3Da%2Bb"
    )
    encoded = "https://live.browser-use.com/view?keep=a%20b&read%4Fnly=false&u%69=true#wss=wss%3A%2F%2Flive.test"
    assert live_viewer_url(encoded, read_only=True, ui=False) == (
        "https://live.browser-use.com/view?keep=a%20b&readOnly=true&ui=false#wss=wss%3A%2F%2Flive.test"
    )
