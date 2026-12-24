"""Run one task end to end, or drive a page without the agent, on the Rust core in this process.

This is the entry point for embedding fastbrowse in something else. Every argument crosses to the core
(`fastbrowse.native`), which assembles the browser, the model clients and the agent, folds the cloud
browser's own cost into the result, keeps downloads when a directory is given, and closes owned tabs on
every path out.
"""

from collections.abc import AsyncGenerator, Awaitable, Callable, Mapping, Sequence
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any, Literal

import httpx
from pydantic import BaseModel

from fastbrowse import native
from fastbrowse.config import Config
from fastbrowse.jev import JevClient
from fastbrowse.llm import LLMClient
from fastbrowse.models import (
    ApproveCheck,
    ArtifactSink,
    Attachment,
    Authorization,
    CloudBrowser,
    CloudDownloadList,
    CloudProxyMode,
    CloudProxyView,
    CloudRegion,
    EventHandler,
    FrameHandler,
    Limits,
    LocalChrome,
    RunResult,
    SecretResolver,
    UntilCheck,
)


@asynccontextmanager
async def connect_cdp(
    port: int | None = None,
    *,
    cdp_url: str | None = None,
    host: str = "127.0.0.1",
    target_match: str | None = None,
    attach: bool = True,
    foreground: bool = False,
    allowed_origins: Sequence[str] | None = None,
    check_access: Callable[[], Awaitable[None]] | None = None,
    config: Config | None = None,
    artifact_sink: ArtifactSink | None = None,
    downloads: Path | None = None,
) -> AsyncGenerator[native.NativePage]:
    """A page on a browser or Electron app that is already running, for driving it without the agent.

    Pass `port` to look the websocket URL up from `http://<host>:<port>/json/version`, or `cdp_url` directly. By default
    the page is an existing window (the first whose title or URL contains `target_match`, if given), and it is left open
    on exit; with `allowed_origins`, no `target_match` and no page inside the grant, it is an empty `about:blank` window
    no page opened, else a new blank tab, also left open. The window is neither raised nor focused unless `foreground`
    is set, though Chrome itself activates a visible window whose front tab receives a pointer press. `allowed_origins`
    limits the page to those exact origins and `check_access` is awaited before every browser read and action (both
    described on `run_task`). Downloads go to `artifact_sink`, else to `downloads`, else to a scratch directory removed
    on exit. The page is the Rust core's (`fastbrowse.native.NativePage`).
    """
    async with native.connect_cdp(locals()) as page:
        yield page


def live_viewer_url(
    live_url: str,
    *,
    read_only: bool = False,
    ui: bool | None = None,
    fit: bool = False,
    stats: bool = False,
) -> str:
    """Build a Browser Use Cloud 60fps live viewer URL with viewer options placed before `#wss=...`.

    Preserves the `#wss=...` fragment byte-for-byte and replaces any existing duplicate viewer query parameters.
    `read_only=True` blocks input in the viewer UI only; treat the URL as a full-control credential. `fit=True`
    resizes the remote browser to its container and requires `allow_resizing=True` at creation.
    """
    return native.live_viewer_url(live_url, read_only=read_only, ui=ui, fit=fit, stats=stats)


async def open_cloud_browser(
    *,
    browser_api_key: str,
    profile: str | None = None,
    extensions: Sequence[str] = (),
    timeout_minutes: int = 15,
    proxy_country: str | None = "us",
    viewport: tuple[int, int] | None = None,
    region: CloudRegion | Literal["us", "eu"] | None = None,
    allow_resizing: bool = False,
    network_policy_id: str | None = None,
    solve_captchas: bool = True,
    pdf_renderer_enabled: bool = True,
    metadata: Mapping[str, str] | None = None,
) -> CloudBrowser:
    """Start a Browser Use Cloud browser that outlives any run, for a caller that keeps one across runs or hands
    its live view to a person.

    The options are `run_task`'s cloud ones without the `cloud_` prefix, and the browser is created with the
    request `run_task` sends for its own. Pass `proxy_country=None` to disable the proxy (direct connection). When
    `region` is omitted, `FASTBROWSE_CLOUD_REGION` is read from the environment or `.env` (defaulting to `"us"`).
    Pass the result's `cdp_url` to `run_task` with `attach=True` to run in
    it; the run then leaves the browser running. A start that fails or is cancelled stops the browser it created,
    and raises `CloudBrowserError`, or `CloudBrowserUnavailable` when the service could not be reached. Once this
    returns, the browser bills until `stop_cloud_browser` stops it or `timeout_minutes` ends it.
    """
    return await native.open_cloud_browser(locals())


async def stop_cloud_browser(browser: CloudBrowser, *, browser_api_key: str) -> None:
    """Stop a browser `open_cloud_browser` started, retrying a stop the service could not take yet.

    A caller that stored only the browser's fields rebuilds it with `CloudBrowser.model_validate`. A stop that
    still fails raises `CloudBrowserError`, or `CloudBrowserUnavailable`, and the browser runs on to its timeout.
    """
    await native.stop_cloud_browser(browser, browser_api_key)


async def cloud_browser_proxy(browser: CloudBrowser, *, browser_api_key: str) -> CloudProxyView:
    """Read the current proxy configuration (`GET /browsers/{id}/proxy`) of a kept cloud browser."""
    return await native.cloud_browser_proxy(browser, browser_api_key)


async def update_cloud_browser_proxy(
    browser: CloudBrowser,
    *,
    browser_api_key: str,
    mode: CloudProxyMode | Literal["managed", "direct"] | None = None,
    country: str | None = None,
    target: str | None = None,
    rotate: bool | None = None,
) -> CloudProxyView:
    """Update the proxy configuration (`PATCH /browsers/{id}/proxy`) of a kept cloud browser without restarting it."""
    update = {
        "mode": None if mode is None else str(mode),
        "country": country,
        "target": target,
        "rotate": rotate,
    }
    return await native.update_cloud_browser_proxy(browser, browser_api_key, update)


async def cloud_browser_downloads(
    browser: CloudBrowser,
    *,
    browser_api_key: str,
    limit: int | None = None,
    cursor: str | None = None,
    include_urls: bool = False,
) -> CloudDownloadList:
    """List files downloaded (`GET /browsers/{id}/downloads`) by a kept cloud browser."""
    return await native.cloud_browser_downloads(
        browser,
        browser_api_key,
        limit=limit,
        cursor=cursor,
        include_urls=include_urls,
    )


async def run_task(
    task: str,
    *,
    start: str | None = None,
    context: str | None = None,
    browser_api_key: str | None = None,
    chrome: LocalChrome | None = None,
    cloud_profile: str | None = None,
    cdp_url: str | None = None,
    cdp_port: int | None = None,
    attach: bool = False,
    target_match: str | None = None,
    foreground: bool = False,
    allowed_origins: Sequence[str] | None = None,
    check_access: Callable[[], Awaitable[None]] | None = None,
    proxy_country: str | None = None,
    viewport: tuple[int, int] | None = None,
    cloud_extensions: Sequence[str] = (),
    cloud_timeout_minutes: int | None = None,
    cloud_region: CloudRegion | Literal["us", "eu"] | None = None,
    cloud_allow_resizing: bool = False,
    cloud_network_policy_id: str | None = None,
    cloud_solve_captchas: bool | None = None,
    cloud_pdf_renderer_enabled: bool | None = None,
    cloud_no_proxy: bool = False,
    cloud_metadata: Mapping[str, str] | None = None,
    jev: JevClient | None = None,
    llm: LLMClient | None = None,
    output_schema: type[BaseModel] | None = None,
    inputs: Mapping[str, str] | None = None,
    attachments: Sequence[Attachment] = (),
    limits: Limits | None = None,
    authorization: Authorization | None = None,
    secrets: SecretResolver | None = None,
    downloads: Path | None = None,
    on_event: EventHandler | None = None,
    on_frame: FrameHandler | None = None,
    until: UntilCheck | None = None,
    approve: ApproveCheck | None = None,
    steer: Any = None,
    config: Config | None = None,
    http: httpx.AsyncClient | None = None,
    record: Path | None = None,
    cursor: bool | None = None,
    fetch: bool = False,
    browser: bool = False,
    extension: bool = False,
    extension_browser: str | None = None,
    open_browser: Callable[[], Awaitable[str]] | None = None,
    page_ready: Callable[[], Awaitable[None]] | None = None,
    settings: Mapping[str, str] | None = None,
) -> RunResult:
    """Open `start`, pursue `task`, and return what the run could prove.

    `start` may be omitted, for a caller whose own interface takes a goal and no URL: the first address is
    then proposed from the task and the run begins there, which is what a person does with the same sentence.

    The browser is one of three. `cdp_url` attaches to a browser that is already running, wherever it is
    (a container, a VM, a machine the caller owns), and the run neither starts nor stops it: it opens a tab
    and closes the tabs it owns. Cookies and task changes can persist. `cdp_url` and `browser_api_key` cannot
    be combined. `cdp_port` is the same as `cdp_url`, for a browser or Electron app started with
    `--remote-debugging-port`, its URL read from `http://127.0.0.1:<port>/json/version`. With `attach` (implied by
    `target_match`) the run drives a window already open instead of opening a tab: the first page whose title or URL
    contains `target_match`, or else the first page; a scoped run with neither a `target_match` nor a page inside
    `allowed_origins`, such as a fresh browser on `about:blank`, takes over that empty window, or opens a blank tab when
    there is none. It leaves that window open, and with no `start` it begins on whatever the window shows. New windows
    that no page opened, as an Electron app's main process opens them, join the run only with `target_match`; without it
    they could be tabs a person opened in the same browser.
    A run in a visible window (a handed-over browser, or local Chrome with `LocalChrome.headed`) works in the
    background: its tab opens behind the window's current one and the window is neither raised nor focused.
    `foreground` brings the tab and its window to the front instead, to watch the run.
    Otherwise the run starts a Browser Use Cloud browser with `browser_api_key`, or `BROWSER_USE_API_KEY` from the
    environment or `.env`. A `chrome` argument runs local Chrome as it describes instead, as do `FASTBROWSE_HEADED` and
    `FASTBROWSE_PROFILE`; `LocalChrome()` is headless with a throwaway profile.
    `cloud_profile` names a profile on that cloud account, so a site someone signed into once in that
    profile is still signed in here; it is the remote counterpart of `LocalChrome.profile`. `proxy_country`
    selects the cloud browser's egress country. `viewport` sets the CSS viewport on an owned local
    browser before its first observation, or shapes a cloud browser this run starts; it does not emulate mobile,
    touch, device scale or user agent. `cloud_extensions`
    lists up to three distinct extension IDs (UUIDs of ready extensions on that account) to load into the cloud
    browser; it is an error with a local or attached browser rather than ignored. `cloud_timeout_minutes` is how
    long that browser may live (60 by default for runs, 15 for `open_cloud_browser`; the service allows 1 to 240), so
    a run that needs longer asks for it rather than losing its browser. `cloud_region` picks `"us"` or `"eu"`
    (defaulting to `FASTBROWSE_CLOUD_REGION` or `"us"`). `cloud_allow_resizing` lets the 60fps live viewer resize the
    remote viewport (`fit=True`; off by default to preserve stealth dimensions). `cloud_network_policy_id` attaches a
    Browser Use Cloud network policy UUID. `cloud_solve_captchas` and `cloud_pdf_renderer_enabled` default to True.
    `cloud_no_proxy` disables the cloud proxy for a direct connection and cannot be combined with `proxy_country`.
    `cloud_metadata` attaches up to 10 key-value labels (credentials are refused). The other cloud options mean
    nothing for the other two browsers. `jev` and
    `llm` default to clients the Rust core builds from the environment, then `.env`, so an embedder that
    resolves its own credentials, or serves Jev from somewhere else, passes them instead.
    `http` is an `httpx.AsyncClient` the run's requests go through instead of the core's own; give the runs one of
    their own. Runs on it keep no more of their requests in flight than its `max_connections`, HTTP/2 included, and a
    request dropped while it waits for one was never sent and costs nothing. One dropped once the client has it, when
    the run is cancelled or a batch beside it fails, stops unread at the next chunk of its answer: cancelling it inside
    httpx's pool can leave a connection stuck, and then every later request on the client raises `PoolTimeout`.
    Requests other code sends on the same client are not counted, and can still queue the run's inside httpx.

    `allowed_origins` limits the documents the run may inspect and control to those exact `http(s)://host[:port]`
    origins (no wildcards, paths or userinfo; an empty list is an error, and `None` is unscoped). A navigation,
    redirect, frame or popup outside them is refused before it is sent, and a page or frame already open outside
    them is never read, captured or screenshotted. It is a document grant, not network egress: images, scripts and
    requests a granted page makes to other hosts still load, and a sign-in that redirects through another origin
    needs that origin listed too. Service workers are bypassed so every navigation meets the gate. A scoped run
    delivers no live frames or screenshots and cannot `record`, since pixels cannot be attributed to a document.

    Cancelling the task that awaits `run_task` stops the run, and it raises once the run's browser has closed:
    with `fastbrowse.models.RunCancelled`, a `CancelledError` whose `receipt` holds the steps the run reported,
    every known charge (an unpriced one as an `unknown` line) and its finished videos, when the core had
    started the run.

    `check_access` is awaited before browser startup and every observation, capture, screenshot, address, navigation
    and action, scoped or not. If it raises, `run_task` returns a `RunResult` with status `error` and `connect_cdp`
    raises a `BrowserError`; either error names only the exception's type, and its text is not kept.

    `approve` is awaited with an `AuthorizeRequest` for an irreversible step the task did not ask for: True
    sends it, and False declines it as the person's refusal, remembered so the run does not ask again about that
    step. A raise or a reply that is not a bool is no answer: the step is refused once by the run's own gate, with the
    reason that the person did not answer, and may be asked about again. Without it that step ends the run as
    `needs_input`. `steer` is a `fastbrowse._native.Steer`: its `send(steer_id, text)` hands the run the person's own
    text, which the driver reads at its next turn, and the first step it records after that lists the `steer_id` in
    its `steer_ids`. A steer whose id appears on no step was not read before the run ended: the run's end is the
    signal.

    Files the run downloads or captures are discarded, and the result lists none, unless `downloads` names a directory
    to keep them in. `record` saves an MP4 of the tab, ending on the answer; it needs ffmpeg, and shows whatever the
    pages showed.
    `on_frame` receives JPEG bytes from the active tab. Frames are acknowledged after delivery, with no fixed
    frame rate; only the latest pending frame is kept. Handler failures are logged without interrupting the run.
    A handler still running when the run ends is cancelled, and the run waits at most two seconds for it to stop.
    A handler must honour cancellation: it runs on the caller's event loop, so one that catches `CancelledError`
    without re-raising keeps that loop alive, and `asyncio.run` then waits for it at shutdown. Do not block the
    loop either, since delivery and the run share it.
    Live frames and recordings are held back while a resolved secret shows on the page, as PNG step frames are.
    No handler means no live capture.

    The agent's cursor is drawn inside the page wherever someone can see it: the user's own Chrome, a headed or
    attached local browser, a cloud browser's live view, live frames or a recording. It glides to each action point
    and pulses on each press, never moves the real pointer or changes focus, and is never in the snapshot or a
    screenshot the model reads. `cursor=True` draws it in every run; `cursor=False` turns it off.

    `fetch` reads every page over HTTP and starts no browser at all, for a task that only has to read: the
    document becomes the same `Capture` blocks a browser capture produces, so reads, quotes and citations
    are unchanged. A step that would click, fill, download or look at pixels has nothing to act on, so the
    run ends `blocked` with the reason instead of failing a step or answering from a page it never saw. What
    a page builds with scripts is not there either: a document with no readable text in its markup is refused
    as needing a browser. Browser, recording, download and `cursor=True` options mean nothing here and are an error
    rather than ignored.

    Without `fetch`, a run reads the same way until the page refuses something only a browser can do, then runs the
    task again on the browser the other options describe, spending what the attempt left of `limits`, with the
    attempt's calls listed first in its cost. `browser` starts the browser from the first step, as do `record`,
    `attach`, `target_match`, `cdp_url`, `cdp_port`, `proxy_country`, `cloud_no_proxy`, `cloud_network_policy_id`,
    `cloud_extensions`, a signed-in profile,
    a headed window and `foreground`. A profile or headed window from settings also starts the browser first.

    `open_browser` is the caller's own browser, opened only if the run needs one: it returns the address of a tab in
    front to drive, and the caller closes it after the run. `page_ready` is awaited once the browser's first page
    is open, before the first decision, so a caller timing the agent can keep browser setup off its clock.

    `extension` runs in the user's own Chrome, signed in as they are, through the fastbrowse extension
    (`fastbrowse extension install`), in a tab group of the run's own that closes when the run ends. With the
    extension connected in more than one browser, `extension_browser` picks one by the label its popup shows. With none
    connected the run ends `error`, with `retryable` true, before any spend, and it never falls back to another
    browser. The user stops it from the extension's popup, the browser's debugging bar, or by closing the run's tabs,
    and the run then ends `cancelled`. It cannot be combined with `allowed_origins`: a popup's first request can leave
    before the extension reaches it, so it could not be refused first.

    `context` is background the run may use but never reads as the task: where the request came from, what the
    caller already knows. The driver sees it as background from the user.

    `settings` configures the run by the environment variables' own names (`OPENROUTER_API_KEY`,
    `AI_GATEWAY_API_KEY`, `TYPESAFE_API_KEY`, `FASTBROWSE_DECISION_SOURCE`, `FASTBROWSE_LLM_PROVIDER`,
    `FASTBROWSE_LLM_MODEL` and the rest), read instead of the environment and `.env`: neither is consulted, so a
    key the process happens to hold reaches no provider it was not given for. It is for an embedder that keeps its
    credentials elsewhere and decides the model backend itself; settings that do not configure a backend raise
    `ConfigurationError`, as an unconfigured environment does. `jev` and `llm`, when given, still win.

    The run goes to the Rust core in this process, every argument with it (`fastbrowse.native`).
    """
    return await native.run(task, locals())
