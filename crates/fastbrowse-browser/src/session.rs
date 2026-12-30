//! One owned tab on a `BrowserConnection`: attach, OOPIF sessions, popup ownership, dialogs, downloads, live
//! frames and origin scoping.
//!
//! State is kept by a handler on the connection's reader, so it is current whenever a call returns. The handler
//! never blocks: work an event starts (preparing a frame's session, adopting a popup, releasing a paused request)
//! runs as a background task the session tracks and stops when it closes.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use data_encoding::BASE64;
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{
    Artifact, ArtifactKind, ArtifactSink, BrowserConnection, BrowserWarningEvent, BrowserWarningFailure,
    BrowserWarningOperation, BrowserWarningReason, BrowserWarningTag, FrameHandler,
};
use fastbrowse_core::origins::{OriginGrant, origin_of};
use fastbrowse_core::page::{CaptchaSolve, Dialog, Download, Saved, Tab};
use fastbrowse_core::telemetry::Trace;
use futures_util::future::{BoxFuture as FBoxFuture, join_all, try_join_all};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

use crate::cdp::{
    CDP_PAGE_SECONDS, Capabilities, Cdp, CdpError, Event, LOCAL_FRAME, ProtocolFailure, browser_error, process_of,
    secs, split_frame,
};
use crate::error::BrowserError;
use crate::page::{FRAME_READ_SECONDS, LOAD_AWAITED_SECONDS};
use crate::pdf::PARSE_SECONDS;
use crate::urlsplit::urlsplit;
use crate::warn;

const SCREENCAST_COMMAND_SECONDS: f64 = 0.5;
/// How long closing waits for a cancelled frame callback. The callback is the caller's code, and one that swallows
/// its cancellation held the run open with no result while its cloud browser went on billing.
const FRAME_RELEASE_SECONDS: f64 = 2.0;
/// Pages a browser lists that the run may not drive on its own: an extension's options or background page, a
/// settings or new tab page, and a DevTools window. A caller that names one with `target_match` still gets it.
const BROWSER_INTERNAL_SCHEMES: [&str; 5] = ["chrome-extension", "chrome", "chrome-untrusted", "devtools", "edge"];

pub const SNAPSHOT_JS: &str = include_str!("../js/snapshot.js");
pub const CAPTURE_JS: &str = include_str!("../js/capture.js");
pub const PAGE_WORLD_JS: &str = include_str!("../js/page_world.js");
/// What a call to the installed snapshot function throws in a document that never installed it.
pub const SNAPSHOT_UNINSTALLED: &str = "fastbrowse: snapshot.js is not installed in this document";
/// Thrown by snapshot.js's `snapshot` and `glance` while a document's page world has not kept `getEventListeners`.
pub const LISTENERS_UNREAD: &str = "fastbrowse: listeners are not read in this document";
/// The isolated world every page read runs in. A page's scripts can replace any built-in in their own world, and
/// Salesforce's LWC replaces `getRootNode`, `contains` and `frameElement`: read through them, every read of such a page
/// ended (#1780). This world has the browser's own, and Chrome creates it in each frame's document as it starts.
pub const READ_WORLD: &str = "fastbrowse-read";

/// snapshot.js, compiled once in each document's read world and called by name after that, and page_world.js, its
/// counterpart in the page's own world.
///
/// Sent whole with every evaluate, its source cost about 3ms of transfer and compiling per call, and each call started
/// again from unoptimized code. A document installs both as it starts, from the scripts every new document runs; a
/// document older than the session installs them when a call first finds them missing. The key names the sources, the
/// grant and the names the two worlds talk by, so another build, grant or run never calls this one's function.
#[derive(Debug, Clone)]
pub struct SnapshotScript {
    /// An expression that installs snapshot.js in the read world, if this document has none, and evaluates to it.
    pub install: String,
    /// An expression for the installed function, which throws `SNAPSHOT_UNINSTALLED` where there is none.
    pub function: String,
    /// A statement that declares page_world.js in the page's world as `page_function`, which a document declares once.
    pub page_declare: String,
    /// The name page_world.js is declared by.
    pub page_function: String,
}

impl SnapshotScript {
    /// `origins` is the grant as the page script reads it: `null`, or the sorted origins as a JSON list.
    pub fn new(origins: &str) -> Self {
        // The event names the read world asks the page's by. Drawn for each run, so a page cannot listen for a question
        // or forge an answer by name; its answers are hints about page data either way, never a gate's input.
        let [ask, reply, page_function] = [(); 3].map(|()| {
            let mut bytes = [0u8; 16];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
                .expect("the system random source is available");
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
        });
        let digest = crate::page::sha256_hex(&format!("{origins}\n{ask}\n{reply}\n{SNAPSHOT_JS}\n{PAGE_WORLD_JS}"));
        let key = py_json(&json!(&digest[..16]));
        let unread = py_json(&json!(LISTENERS_UNREAD));
        let (ask, reply) = (py_json(&json!(ask)), py_json(&json!(reply)));
        let page_function = format!("fastbrowse_{page_function}");
        Self {
            install: format!(
                "((globalThis.__fastbrowseScripts ||= {{}})[{key}] ||= \
                 (snapshot => {{ const own = {{ unread: {unread}, ask: {ask}, reply: {reply} }}; return (mode, base) => snapshot(mode, {origins}, own, base); }})({SNAPSHOT_JS}))"
            ),
            function: format!(
                "(globalThis.__fastbrowseScripts?.[{key}] ?? (() => {{ throw new Error({}); }})())",
                py_json(&json!(SNAPSHOT_UNINSTALLED))
            ),
            // A `const` of the document's own scripts, by a name drawn for the run: no property of the window, so a page
            // can neither list it nor replace it. Kept on the window, it was one of the globals Salesforce's sandbox
            // points at the page's own in the frame it makes: marking that frame called the page's script, which left the
            // frame unread and the page without its listener reader (#1780). The event names are held in a closure, as a
            // page can read a function's source.
            page_declare: format!(
                "const {page_function} = ((page, ask, reply) => {{ 'use strict'; \
                 const own = {{ __proto__: null }}; return mode => page(mode, ask, reply, own); }})({PAGE_WORLD_JS}, {ask}, {reply});"
            ),
            page_function,
        }
    }
}

/// The document a frame of a process shows, as Chrome last reported it.
pub(crate) struct FrameDocument {
    process: String,
    frame: String,
    parent: Option<String>,
    /// The origin Chrome gives its document, when that is an http(s) one of its own: a blank or `srcdoc` document
    /// keeps its parent's, and a blob one has that of the page that made it.
    origin: Option<String>,
    /// The address its document was committed from.
    url: String,
}

/// Where the viewport of a frame with no CDP session lies in that of its process's top document, as the frame's
/// content box is drawn: one CSS pixel across it and one down it, transforms included.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placement {
    origin: (f64, f64),
    across: (f64, f64),
    down: (f64, f64),
}

/// How far Chrome's rounding can put a corner of a parallelogram from where the other three place it, in CSS pixels.
const CORNER_ERROR: f64 = 0.5;

impl Placement {
    /// From the content quad of a frame element, its corners from the top left clockwise, and the size of the frame's
    /// viewport. `None` where no affine map draws one on the other, as under perspective: three corners would place a
    /// point somewhere it is not drawn.
    fn of(quad: &Value, (width, height): (f64, f64)) -> Option<Self> {
        let [x0, y0, x1, y1, x2, y2, x3, y3] = serde_json::from_value::<[f64; 8]>(quad.clone()).ok()?;
        let affine = (x1 + x3 - x0 - x2).abs() <= CORNER_ERROR && (y1 + y3 - y0 - y2).abs() <= CORNER_ERROR;
        let area = (x1 - x0) * (y3 - y0) - (x3 - x0) * (y1 - y0);
        (affine && area != 0.0).then(|| Self {
            origin: (x0, y0),
            across: ((x1 - x0) / width, (y1 - y0) / width),
            down: ((x3 - x0) / height, (y3 - y0) / height),
        })
    }

    pub(crate) fn to_process(self, (x, y): (f64, f64)) -> (f64, f64) {
        (self.origin.0 + x * self.across.0 + y * self.down.0, self.origin.1 + x * self.across.1 + y * self.down.1)
    }
}

fn document_origin(url: &str, security_origin: Option<&str>) -> Option<String> {
    if url.starts_with("about:") { None } else { security_origin.and_then(origin_of) }
}

fn frame_document(process: &str, frame: &Value) -> FrameDocument {
    FrameDocument {
        process: process.to_owned(),
        frame: str_of(&frame["id"]),
        parent: frame["parentId"].as_str().map(str::to_owned),
        origin: document_origin(str_of(&frame["url"]).as_str(), frame["securityOrigin"].as_str()),
        url: str_of(&frame["url"]),
    }
}

/// A document's `READ_WORLD`, as Chrome reported it.
#[derive(Debug, Clone)]
pub struct ReadWorld {
    pub id: i64,
    /// Empty when Chrome made the world without reporting it first. Context ids are reused across a tab's renderer
    /// processes, so the unique id is the one that cannot reach another document's world.
    pub unique: String,
}

impl ReadWorld {
    /// Address a `Runtime.evaluate` to this world.
    pub fn address(&self, params: &mut Value) {
        if self.unique.is_empty() {
            params["contextId"] = self.id.into();
        } else {
            params["uniqueContextId"] = self.unique.clone().into();
        }
    }
}

/// DuckDuckGo's autoconsent (MPL-2.0, vendored unmodified): refuses consent banners on known platforms and hides
/// them before they paint, so neither the agent's steps nor a recording are spent on one. Its bundle detects other
/// banners at "tier2", which clicks a banner's only button when that button accepts; refusing never consents, so
/// the detection here acts only on a banner it can refuse (#769).
static REFUSE_COOKIES_JS: LazyLock<String> = LazyLock::new(|| {
    const BUNDLE: &str = include_str!("../js/autoconsent/autoconsent.standalone.js");
    const TIER2: &str = "heuristicMode: \"tier2\"";
    assert_eq!(BUNDLE.matches(TIER2).count(), 1, "the autoconsent bundle sets its heuristic mode once");
    // Its mutation observers schedule background waits during a click's task. They are the browser helper's work,
    // not the page's response to input, so they must not hold the page's settle open. It runs in the page's world,
    // where its rules read the page's globals, so the bundle's own timer calls are bound to the native timers in its
    // scope: bare names resolve to the bindings below, and the calls it makes through `window` are rewritten to them.
    // The counts are asserted so that a vendored update that adds another way to reach a timer is read before it ships.
    const WINDOW_TIMERS: [(&str, &str); 2] =
        [("window.setTimeout(", "setTimeout("), ("window.clearTimeout(", "clearTimeout(")];
    let mut bundle = BUNDLE.replacen(TIER2, "heuristicMode: \"reject\"", 1);
    for (through_window, bare) in WINDOW_TIMERS {
        assert_eq!(bundle.matches(through_window).count(), 1, "the autoconsent bundle calls {through_window} once");
        bundle = bundle.replace(through_window, bare);
    }
    for reach in [".setTimeout", ".clearTimeout", "setInterval", "clearInterval", "requestAnimationFrame"] {
        assert!(!bundle.contains(reach), "the autoconsent bundle reaches a timer through {reach}");
    }
    format!(
        "(() => {{ const setTimeout = window.__fastbrowse.nativeSetTimeout; \
         const clearTimeout = window.__fastbrowse.nativeClearTimeout; {bundle} }})()"
    )
});

/// The isolated world the input watch runs in: the page's own scripts cannot see a global, a listener or a binding
/// there, and a binding or listener in the page's world is a fingerprint any site can read.
pub const INPUT_WORLD: &str = "fastbrowse-input";
/// The binding the input watch calls, from its isolated world only, when the run's own input moved the page. Its
/// argument is `D` for a move the page saves as a file, else `N`, then the address without its fragment.
pub const INPUT_NAVIGATION_BINDING: &str = "__fastbrowseInputNavigation";
/// The binding the input watch calls, from its isolated world only, for each trusted mouse release a page's
/// document receives, and with `click` for each trusted click.
pub const INPUT_PRESS_BINDING: &str = "__fastbrowseInputPress";
/// Whether the run's own input moved the page. A trusted input event's task, its promise reactions included, and
/// the task after it are the run's: a form's submit() is planned as a task of its own, queued after the first
/// timer. A navigation the Navigation API reports in that window, or one the user agent began for a link or form
/// itself, to another document or on the same one, is reported through the binding, which outlives the document. A
/// page that moves later, on a timer or after a fetch, is not: a script that set its location after a delay was once
/// read as the move of whatever click came before it. The report names the address, which is how a saved file
/// is known to be the input's doing. A move the page saves as a file (`downloadRequest`) says so, since Chrome
/// starts that request only after the click returns and nothing else tells the session a download is on its way
/// until its response pauses. DOM events and the navigate event reach an isolated world's
/// listeners too. Code's own events are not trusted, so code opens the window around them, from this world only: a
/// page that could open it could pass its own move off as the run's. A window left open closes itself.
/// A click first dispatches a cancelable ping on the control's own window, and the watch cancels it only when it was
/// registered with the document (`INPUT_WATCH_FROM_START_JS`) and its listeners are still there, which a press report
/// is worth nothing without: a watch started in a loaded document sits behind that document's own handlers, and
/// `document.open()` removes a watch's listeners without a navigation.
/// The same watch reports each trusted mouse release to the press binding: it comes after the press and ahead of the
/// click, in the task that runs the click handlers, so a report means the page has run the whole click. It is registered before any page
/// script runs, so a page's capture handler that stops the event cannot hide it, and what the page does with a press
/// (or what an earlier press left set) cannot change the report: it is what a click's receipt is read from. Each
/// trusted click is reported too: a release alone does not press the control, since a page that redraws it while it
/// is held down (a text box's blur handler remounting the Post beside it) gets the press and the release, and Chrome
/// then sends no click at all (#1723).
pub const INPUT_HISTORY_JS: &str = concat!(
    "(() => { if (globalThis.__watching) return; globalThis.__watching = true; let input = 0; ",
    "addEventListener('fastbrowse-input-ping', ev => { if (globalThis.__listensSinceStart) ev.preventDefault(); }, ",
    "{capture: true}); ",
    "const later = () => setTimeout(() => setTimeout(() => { input--; }, 0), 0); ",
    "globalThis.__openInput = () => { input++; return setTimeout(() => { input--; }, 2000); }; ",
    "globalThis.__closeInput = timer => { clearTimeout(timer); later(); }; ",
    "for (const type of ['click', 'submit', 'keydown', 'keyup', 'input', 'change', 'pointerup', 'mouseup']) ",
    "addEventListener(type, ev => { if (!ev.isTrusted) return; input++; later(); }, ",
    "{capture: true, passive: true}); ",
    "addEventListener('mouseup', ev => { ",
    "const press = globalThis['__fastbrowseInputPress']; ",
    "if (ev.isTrusted && typeof press === 'function') press('1'); }, {capture: true, passive: true}); ",
    "addEventListener('click', ev => { ",
    "const press = globalThis['__fastbrowseInputPress']; ",
    "if (ev.isTrusted && typeof press === 'function') press('click'); }, {capture: true, passive: true}); ",
    "if (globalThis.navigation) navigation.addEventListener('navigate', ev => { ",
    "if (!(ev.userInitiated || input > 0)) return; ",
    "const report = globalThis['__fastbrowseInputNavigation']; if (typeof report !== 'function') return; ",
    "const address = new URL(ev.destination.url); address.hash = ''; ",
    "report((ev.downloadRequest !== null ? 'D' : 'N') + address.href); }); ",
    "})()"
);

/// Registered with a new document, ahead of the watch itself: it marks the watch as one that listened from the start.
pub const INPUT_WATCH_FROM_START_JS: &str = "if (!globalThis.__watching) globalThis.__listensSinceStart = true; ";

/// How long a click that is opening a window waits for Chrome to announce its tab. In ten runs of a link opening a
/// new window, the tab was announced from 0.08 to 2.5 seconds after the click, and the one a loaded machine
/// announced later than the settle after the click was never followed: the run read the page that opened it.
pub const POPUP_ANNOUNCE_SECONDS: f64 = 5.0;
/// The isolated world a blob or data download is read back in, out of reach of the page's scripts.
const DOWNLOAD_WORLD: &str = "fastbrowse-download";

// `Network` reports the requests a page makes itself, which is how a settle tells a page still answering an action
// from one the action left as it was.
const ENABLE_DOMAINS: [&str; 4] = ["Page", "Runtime", "DOM", "Network"];
/// Largest download a session keeps by default. Bodies arrive whole over the DevTools socket, so this bounds a
/// run's memory as much as a file's size; `Config.max_download_bytes` is how a caller that knows the size of the
/// file it asked for raises it.
pub const MAX_DOWNLOAD_BYTES: usize = 512 * 1024 * 1024;

/// Response-stage interception is enough: fastbrowse only needs the bytes of a save-as download, never to rewrite a
/// request. Chrome also classifies download-attribute anchors as Document; intercepting Other needlessly pauses
/// favicons. Browser download events only expose paths on the browser's filesystem, so they cannot deliver remote
/// file bytes and changing context-wide behavior would affect unowned tabs.
fn download_pattern() -> Value {
    json!({"urlPattern": "*", "resourceType": "Document", "requestStage": "Response"})
}

/// A scoped run also pauses each document request before it is sent, to refuse one outside the grant. Redirect
/// hops, iframes and popups all pause as Documents, so one check covers them.
fn scope_pattern() -> Value {
    json!({"urlPattern": "*", "resourceType": "Document", "requestStage": "Request"})
}

fn keep_painting() -> Value {
    json!({"format": "jpeg", "quality": 1, "maxWidth": 16, "maxHeight": 16, "everyNthFrame": 1000})
}

/// The error a caller's `check_access` returns; the session reports only that it refused, never its message.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A `check_access` refusal that names the exception type a host language raised, which the report may repeat.
#[derive(Debug)]
pub struct AccessRefused(pub String);

impl std::fmt::Display for AccessRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AccessRefused {}
/// `check_access`: the caller's live permission, awaited before browser startup and every read and action.
pub type CheckAccess = Arc<dyn Fn() -> BoxFuture<'static, Result<(), BoxError>> + Send + Sync>;
/// Sees every `Page.screencastFrame` after the session has handled it, as a recording does.
pub type FrameTap = Arc<dyn Fn(&Event) + Send + Sync>;

/// `check_browser_access`: check a caller's live permission without exposing its error's details.
pub async fn check_browser_access(check: Option<&CheckAccess>) -> Result<(), BrowserError> {
    let Some(check) = check else { return Ok(()) };
    check().await.map_err(|error| {
        let kind = error.downcast_ref::<AccessRefused>().map_or("Exception", |refused| refused.0.as_str());
        BrowserError::failed(
            "check_access/refused",
            format!("check_access refused the browser ({kind}, caller supplied)"),
        )
    })
}

/// Told why the user stopped the run in their browser.
pub type OnStop = Arc<dyn Fn(&str) + Send + Sync>;

pub struct SessionOptions {
    pub max_download_bytes: usize,
    pub refuse_cookie_banners: bool,
    pub has_attachments: bool,
    pub on_frame: Option<FrameHandler>,
    pub check_access: Option<CheckAccess>,
    pub viewport: Option<(u32, u32)>,
    /// Called when the user stops the run in their browser, over the extension backend, with what stopped it.
    pub on_stop: Option<OnStop>,
    /// Receives browser warnings without page or transport text.
    pub on_warning: Option<Arc<dyn Fn(BrowserWarningEvent) + Send + Sync>>,
    /// The run's trace. Over the extension backend it records every message to and from the extension.
    pub trace: Trace,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            max_download_bytes: MAX_DOWNLOAD_BYTES,
            refuse_cookie_banners: true,
            has_attachments: false,
            on_frame: None,
            check_access: None,
            viewport: None,
            on_stop: None,
            on_warning: None,
            trace: Trace::disabled(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TabState {
    pub(crate) target_id: String,
    pub(crate) session_id: String,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) opener_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadText {
    pub mime: String,
    pub name: String,
    pub url: String,
    pub text: String,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The body is over the ceiling. `size_bytes` is what the response stated, or what arrived when it stated
    /// nothing usable.
    TooLarge { size_bytes: u64, limit_bytes: u64 },
    /// The browser did not hand the body over, or it could not be stored.
    Failed,
}

/// Why the file was not kept, as a sentence's start: the observation and the driver's notice say the same.
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Refusal::TooLarge { size_bytes, limit_bytes } => write!(
                f,
                "The file is {} and this run keeps downloads up to {}",
                bytes_of(size_bytes),
                bytes_of(limit_bytes)
            ),
            Refusal::Failed => f.write_str("The browser could not hand over or store the file"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Frame {
    pub(crate) data: String,
    pub(crate) ack_id: Value,
    pub(crate) session_id: Option<String>,
}

pub(crate) struct Popup {
    pub(crate) target_id: String,
    pub(crate) opener_id: String,
    pub(crate) adopted: watch::Sender<Option<bool>>,
}

/// A request under way: its place in `requests_started`, and its type and origin for the settle trace.
pub(crate) struct OpenRequest {
    started: u64,
    frame: String,
    what: String,
}

/// The lifecycle generation a page change was reported at, and what reported it.
pub(crate) struct Change {
    mark: u64,
    what: String,
}

#[derive(Default)]
pub(crate) struct State {
    /// Insertion ordered: `tabs()` lists them in this order, and a closed active tab with neither
    /// an opener nor an earlier active tab still open hands over to the first.
    pub(crate) tabs: Vec<TabState>,
    /// Setup can fail after enabling interception but before the tab is registered, so teardown tracks it first.
    pub(crate) prepared_sessions: HashSet<String>,
    /// Tab target ids, least recently active first: where a closed active tab with no opener hands over to.
    pub(crate) activated: Vec<String>,
    pub(crate) owned: HashSet<String>,
    /// Tab target id -> the session whose cast keeps that tab painting, in a background run.
    pub(crate) keepers: HashMap<String, String>,
    /// Targets already open when an attached session began, which never join the run.
    pub(crate) open_before: HashSet<String>,
    /// Owned tabs an irreversible action was sent on: the user's from then on, so `close` leaves them open.
    pub(crate) handed_over: HashSet<String>,
    /// Popup target id -> (opener target id, whether it was adopted), in the order they opened.
    pub(crate) popups: Vec<Popup>,
    /// `Page.windowOpen` events from the run's pages: each one is a window on its way, announced or not.
    pub(crate) window_opens: u32,
    /// Fetch and XHR requests the run's pages have started, counted, for `requests_mark`.
    pub(crate) requests_started: u64,
    /// (session, request id) -> each such request not yet finished or failed, ad requests apart.
    pub(crate) requests_open: HashMap<(String, String), OpenRequest>,
    /// (session, request id) -> bytes of a declared body still to arrive, for each open request whose response has come.
    pub(crate) request_bytes_due: HashMap<(String, String), i64>,
    /// Session -> context id -> unique id, for each page world of a document that session shows: its own and every
    /// same-process frame's, each of which reads its own listeners (page_world.js `listens`).
    pub(crate) main_worlds: HashMap<String, HashMap<i64, (String, String)>>,
    /// Session -> frame id -> the `READ_WORLD` Chrome last reported creating in that frame's document.
    pub(crate) read_worlds: HashMap<String, HashMap<String, ReadWorld>>,
    /// Session -> the id of the frame whose document it shows, its own top frame.
    pub(crate) root_frames: HashMap<String, String>,
    pub(crate) active_target_id: String,
    /// Set while the page may show a secret: frames are still acked, so the cast keeps pace, but not delivered.
    pub(crate) frames_withheld: bool,
    /// Set once a secret has been typed, and never cleared: a page can echo it as pixels no reading of its text
    /// shows, and between one reading and the next frames arrive that nothing has checked.
    pub(crate) frames_sealed: bool,
    /// Set while the agent cursor is out of the page for a model screenshot: the video and live view hold their last
    /// frame rather than show the page without it.
    pub(crate) cursor_hidden: bool,
    /// The cursor world in each tab the run drew in, for tabs that outlive the session.
    pub(crate) cursor_contexts: HashMap<String, i64>,
    /// Set once the run holds an address credential, and never cleared: no image of the page leaves the run, a
    /// screenshot included (`Session::hold_images`).
    pub(crate) images_held: bool,
    pub(crate) screencast_session_id: Option<String>,
    pub(crate) pending_frame: Option<Frame>,
    pub(crate) frame_scheduled: bool,
    pub(crate) delivery: Option<JoinHandle<()>>,
    /// OOPIF frame_id -> session_id, in attach order, keyed by target id.
    pub(crate) frame_sessions: Vec<(String, String)>,
    pub(crate) frame_parents: HashMap<String, String>,
    /// Every frame of every attached process, in the order Chrome reported them.
    pub(crate) frame_documents: Vec<FrameDocument>,
    /// The frame element's process and frame id, for each frame session Chrome attached.
    pub(crate) frame_owners: HashMap<String, (String, String)>,
    /// The origins a run is limited to: a frame outside them gets no session, so nothing reads it.
    pub(crate) grant: Option<OriginGrant>,
    /// The frames outside them that are in a process with a frame inside, as (process session, frame id).
    pub(crate) sealed_frames: HashSet<(String, String)>,
    pub(crate) artifacts: Vec<Artifact>,
    /// Captured downloads by count: a navigation that aborts on one is not a navigation that failed.
    /// A captured download's readable text, oldest first: kept as evidence for a capture, not consumed.
    pub(crate) download_texts: Vec<DownloadText>,
    /// How many of them an observation has already shown, so each is shown to the run once.
    pub(crate) download_texts_shown: usize,
    /// Every kept download's identity (address, body digest). A link that only downloads never changes the page, so
    /// the same click taken again looks productive every time; identity is what tells the second save from the first.
    pub(crate) download_keys: HashSet<(String, String)>,
    /// Every settled download, kept or refused, oldest first, with the input navigation it came from. A navigation that
    /// aborts on one is not a navigation that failed.
    pub(crate) download_log: Vec<(Download, Option<u32>)>,
    /// (session, address without fragment) of each move the run's input made that has not settled as a download or been
    /// left by its tab's next document: a download from one is the input's doing, one from anywhere else is not known to be.
    pub(crate) input_addresses: HashMap<(String, String), u32>,
    /// Pending JS dialog per tab session id; cleared once handled.
    pub(crate) dialogs: HashMap<String, Dialog>,
    /// The address of the document each pending dialog came from, which `Dialog` does not carry.
    pub(crate) dialog_urls: HashMap<String, String>,
    /// The control each session was last clicked on, by its snapshot id. A page opens a file chooser only on user
    /// activation, and the run's own clicks are the only activation a page gets, so this is the chooser's opener.
    pub(crate) clicked: HashMap<String, i64>,
    pub(crate) input_navigations: u32,
    /// Top frames of each session with a navigation requested or a document loading that has not reached
    /// DOMContentLoaded.
    pub(crate) navigating: HashMap<(String, String), Instant>,
    /// The same for frames with a parent. A frame in a process of its own counts from its attach, under its own
    /// session.
    pub(crate) frames_loading: HashMap<(String, String), Instant>,
    /// Frame id -> the origin it last asked to load, to name a frame that holds a settle.
    pub(crate) frame_origins: HashMap<String, String>,
    /// (session, frame id) -> the latest thing that frame reported that can change what a read finds, for
    /// `settle_hold`.
    pub(crate) changes: HashMap<(String, String), Change>,
    /// Frames whose element had no area when last looked at, which show nothing and a look does not read.
    pub(crate) unshown_frames: HashSet<String>,
    /// Frames with a parent.
    pub(crate) subframes: HashSet<String>,
    /// The CAPTCHA each target's solver has taken on in its current document and not solved, by target id.
    pub(crate) captcha_solves: HashMap<String, CaptchaSolve>,
    /// Frames Chrome's own ad tagging marks as ads or inside one, which a look does not read: once cross-origin frames
    /// were read, a page's ad slots reached every step as its content, and a run answered with an ad's text.
    pub(crate) ad_frames: HashSet<String>,
    /// session -> how many documents its top frame has committed, for `document_mark`.
    pub(crate) documents: HashMap<String, u64>,
    /// session -> the address Chrome's own error page in its top frame stands for, beside the error page's own address.
    pub(crate) error_pages: HashMap<String, (String, String)>,
    /// Document requests the grant refused, so a navigation that was cut short is told from one that failed.
    pub(crate) denials: u32,
    /// Requests paused and not yet released, and local downloads still being read, so closing can release what a
    /// stopped task left paused and `download_settled` knows a capture is coming.
    pub(crate) paused: HashSet<(String, String)>,
    /// (session, frame, address) of each response `handle_paused` read as a file. Chrome still announces a download of
    /// one that a `download` attribute made, and `on_download_begin` must not read it a second time.
    pub(crate) fetched_files: HashSet<(String, String, String)>,
    /// (session, address) of each download the run's own input began and that has not settled, been announced or been
    /// left by its tab's next document. Until Chrome pauses its response, `paused` is empty, and `download_settled`
    /// read that as no capture coming and missed the file.
    pub(crate) downloads_begun: HashSet<(String, String)>,
    pub(crate) background: Vec<JoinHandle<()>>,
    pub(crate) closing: bool,
    pub(crate) frame_tap: Option<FrameTap>,
    /// What the browser's host does differently, read from the client when `open` connects. Kept here because
    /// teardown still needs it after `close` has let go of the client.
    pub(crate) capabilities: Capabilities,
}

pub(crate) struct Shared {
    pub(crate) connection: BrowserConnection,
    pub(crate) check_access: Option<CheckAccess>,
    pub(crate) grant: Option<OriginGrant>,
    pub(crate) origins: Vec<String>,
    pub(crate) artifact_sink: Arc<dyn ArtifactSink>,
    pub(crate) max_download_bytes: usize,
    pub(crate) new_document_scripts: Vec<String>,
    pub(crate) has_attachments: bool,
    pub(crate) on_frame: Option<FrameHandler>,
    pub(crate) on_stop: Option<OnStop>,
    pub(crate) on_warning: Option<Arc<dyn Fn(BrowserWarningEvent) + Send + Sync>>,
    pub(crate) trace: Trace,
    pub(crate) viewport: Option<(u32, u32)>,
    pub(crate) client: Mutex<Option<Cdp>>,
    pub(crate) state: Mutex<State>,
    pub(crate) dialog_opened: watch::Sender<u64>,
    /// Bumped for each trusted mouse release the input watch reports, on any page.
    pub(crate) input_presses: watch::Sender<u64>,
    /// Bumped for each trusted click the input watch reports, on any page.
    pub(crate) input_clicks: watch::Sender<u64>,
    /// File choosers opened whose input is not yet held by the page's registry.
    pub(crate) chooser_pins: watch::Sender<u32>,
    /// Bumped on every `Page.lifecycleEvent`: the page's own signal that it is still loading or has settled, so a
    /// settle waits on the page rather than a fixed interval.
    pub(crate) lifecycle: watch::Sender<u64>,
    pub(crate) snapshot: SnapshotScript,
    /// Bumped each time a popup is begun or a target is destroyed, so a wait for one to be announced, or to be gone,
    /// wakes as Chrome reports it.
    pub(crate) popup_signal: watch::Sender<u64>,
    /// Bumped each time a page world is reported or goes away, so a look that met a frame mid-change can wait for
    /// Chrome to finish reporting it rather than fail on the state it saw.
    pub(crate) worlds_changed: watch::Sender<u64>,
    pub(crate) screencast_lock: tokio::sync::Mutex<()>,
}

/// Async handle over one owned tab (plus any popups it opens). Closes only the targets it owns; the caller's browser
/// and any of its other tabs are never touched. Holds no global state, so many sessions can run in one process.
#[derive(Clone)]
pub struct BrowserSession(pub(crate) Arc<Shared>);

/// Closes a session whose `open` was dropped before it finished.
struct OpenGuard(Option<BrowserSession>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        if let Some(session) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = session.close().await;
            });
        }
    }
}

impl BrowserSession {
    pub fn new(connection: BrowserConnection, artifact_sink: Arc<dyn ArtifactSink>, options: SessionOptions) -> Self {
        let grant = connection.allowed_origins.clone().map(OriginGrant::new);
        let mut origins = connection.allowed_origins.clone().unwrap_or_default();
        origins.sort();
        let snapshot = SnapshotScript::new(&match &grant {
            None => "null".to_owned(),
            Some(_) => py_json(&json!(origins)),
        });
        let mut new_document_scripts = vec![format!("{} {}('install')", snapshot.page_declare, snapshot.page_function)];
        if options.refuse_cookie_banners {
            new_document_scripts.push(REFUSE_COOKIES_JS.clone());
        }
        // A scoped run casts nothing: a frame is pixels of whatever the tab shows, and the browser's reports of where
        // it is can trail the screen, so no ordering of events makes a delivered frame provably in the grant.
        let on_frame = if grant.is_some() { None } else { options.on_frame };
        Self(Arc::new(Shared {
            has_attachments: options.has_attachments,
            connection,
            check_access: options.check_access,
            grant: grant.clone(),
            origins,
            artifact_sink,
            max_download_bytes: options.max_download_bytes,
            new_document_scripts,
            on_frame,
            on_stop: options.on_stop,
            on_warning: options.on_warning,
            trace: options.trace,
            viewport: options.viewport,
            client: Mutex::new(None),
            state: Mutex::new(State { grant, ..State::default() }),
            dialog_opened: watch::channel(0).0,
            input_presses: watch::channel(0).0,
            input_clicks: watch::channel(0).0,
            chooser_pins: watch::channel(0).0,
            lifecycle: watch::channel(0).0,
            snapshot,
            popup_signal: watch::channel(0).0,
            worlds_changed: watch::channel(0).0,
            screencast_lock: tokio::sync::Mutex::new(()),
        }))
    }

    /// snapshot.js as this session's documents install it.
    pub fn snapshot(&self) -> &SnapshotScript {
        &self.0.snapshot
    }

    /// The current lifecycle generation: pass one back to `wait_for_lifecycle` to wait for the next event.
    pub fn lifecycle_mark(&self) -> u64 {
        *self.0.lifecycle.borrow()
    }

    /// Wait for a lifecycle event newer than `mark`, returning whether one arrived before `seconds`.
    ///
    /// A timeout is not a failure: the caller re-reads the page and decides. The wait costs nothing while the page
    /// reports nothing new. The generation counts every
    /// tab's events: a wake for another tab only makes a waiter re-check the page, which is what it would do anyway.
    pub async fn wait_for_lifecycle(&self, mark: u64, seconds: f64) -> bool {
        let mut generation = self.0.lifecycle.subscribe();
        if *generation.borrow_and_update() != mark {
            return true;
        }
        if seconds <= 0.0 {
            return false;
        }
        if seconds.is_infinite() {
            return generation.changed().await.is_ok();
        }
        matches!(timeout(secs(seconds), generation.changed()).await, Ok(Ok(())))
    }

    /// Connect, then open the run's tab or attach to the window asked for.
    pub async fn open(&self) -> Result<(), BrowserError> {
        self.check_access().await?;
        self.0.state.lock().unwrap().closing = false;
        let client = Cdp::connect(&self.0.connection.cdp_url, &self.0.trace).await?;
        self.0.state.lock().unwrap().capabilities = client.capabilities();
        let weak = Arc::downgrade(&self.0);
        let on_stop = self.0.on_stop.clone();
        client.on_event(Box::new(move |event| {
            if event.method == crate::extension::STOPPED_EVENT {
                if let Some(on_stop) = &on_stop {
                    on_stop(crate::extension::stop_reason(&event.params["by"]));
                }
                return;
            }
            if let Some(shared) = weak.upgrade() {
                Shared::on_event(&shared, event);
            }
        }));
        *self.0.client.lock().unwrap() = Some(client);
        // A caller that gives up while the tab is being set up (a run's time budget) drops this future; the tab it may
        // already own and the socket are then closed in the background.
        let mut guard = OpenGuard(Some(self.clone()));
        let opened = async {
            self.check_access().await?;
            if self.0.connection.attach {
                // Turning discovery on replays targetCreated for every window already open, so it waits until those
                // are known and can be told apart from windows opened during the run.
                self.attach_existing_tab(self.0.connection.target_match.as_deref()).await?;
                self.send("Target.setDiscoverTargets", json!({"discover": true}), None).await?;
            } else {
                // Discovery has to be on only before the tab can open a popup, which it cannot do while it is still
                // being created, so the two are sent at once rather than paying a cloud round trip for each.
                // Both run to the end: a failed discovery that dropped the tab's creation mid-flight left Chrome
                // opening a tab the session never recorded as owned, so the rollback could not close it.
                let discover = self.send("Target.setDiscoverTargets", json!({"discover": true}), None);
                let (discovered, opened) =
                    futures_util::future::join(discover, self.open_owned_tab("about:blank")).await;
                discovered?;
                opened?;
            }
            // A popup's first response can arrive before targetCreated adoption enables Fetch, losing inline PDFs
            // and downloads. New pages pause until their session can capture; unrelated pages resume and detach.
            self.send(
                "Target.setAutoAttach",
                json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
                    "filter": [{"type": "page", "exclude": false}, {"exclude": true}]}),
                None,
            )
            .await?;
            Ok::<(), BrowserError>(())
        }
        .await;
        guard.0 = None;
        if let Err(error) = opened {
            let _ = self.close().await;
            return Err(error);
        }
        Ok(())
    }

    /// Stop background work, release paused requests, stop casts, close owned tabs, close the socket.
    pub async fn close(&self) -> Result<(), BrowserError> {
        let (background, delivery) = {
            let mut state = self.0.state.lock().unwrap();
            state.closing = true;
            let delivery = state.delivery.take();
            (std::mem::take(&mut state.background), delivery)
        };
        for task in &background {
            task.abort();
        }
        for task in background {
            let _ = task.await;
        }
        if let Some(delivery) = delivery {
            delivery.abort();
            if timeout(secs(FRAME_RELEASE_SECONDS), delivery).await.is_err() {
                browser_warning(
                    &self.0,
                    BrowserWarningOperation::FrameCallbackShutdown,
                    BrowserWarningFailure::Cancelled,
                    None,
                    || warn("The frame callback ignored cancellation; closing without it"),
                );
            }
        }
        {
            // What the stopped delivery's `finally` would have reset, so a session opened again delivers frames.
            let mut state = self.0.state.lock().unwrap();
            state.frame_scheduled = false;
            state.pending_frame = None;
        }
        let cast = self.0.state.lock().unwrap().screencast_session_id.take();
        if let Some(cast) = cast {
            self.screencast_command("Page.stopScreencast", json!({}), Some(&cast)).await;
        }
        let keeps_run_tabs = self.capabilities().keeps_run_tabs;
        if self.0.grant.is_some() {
            let kept: Vec<String> = {
                let state = self.0.state.lock().unwrap();
                state
                    .prepared_sessions
                    .iter()
                    .filter(|session_id| {
                        let root = state.root_session(session_id);
                        !state.tabs.iter().any(|tab| {
                            tab.session_id == root
                                && state.owned.contains(&tab.target_id)
                                && !state.handed_over.contains(&tab.target_id)
                                && !keeps_run_tabs
                        })
                    })
                    .cloned()
                    .collect()
            };
            // Failed setup has no tab yet; it also must restore the user's service workers before detaching frames.
            futures_util::future::join_all(kept.iter().map(|session_id| async move {
                let _ = self.bypass_service_workers(session_id, false).await;
            }))
            .await;
        }
        let (owned, handed_over): (Vec<String>, Vec<String>) = {
            let state = self.0.state.lock().unwrap();
            (
                state.owned.difference(&state.handed_over).cloned().collect(),
                state.owned.intersection(&state.handed_over).cloned().collect(),
            )
        };
        let cursor_contexts = std::mem::take(&mut self.0.state.lock().unwrap().cursor_contexts);
        futures_util::future::join_all(cursor_contexts.iter().map(|(session_id, context)| async move {
            let params = json!({
                "contextId": context,
                "expression": "globalThis.__fastbrowseCursor?.dispose()",
            });
            let _ = timeout(secs(FRAME_RELEASE_SECONDS), self.send("Runtime.evaluate", params, Some(session_id))).await;
        }))
        .await;
        // Removing a scope gate before closing an owned tab could let its pending navigation escape the grant. A host
        // that keeps run tabs closes none, so its tabs are restored above like a handed-over one and released below.
        if keeps_run_tabs {
            for target_id in owned.iter().chain(&handed_over) {
                let _ = self.send("Fastbrowse.keepTarget", json!({"targetId": target_id}), None).await;
            }
        } else {
            for target_id in owned {
                // Best-effort teardown; the browser may already be gone.
                let _ = self.send("Target.closeTarget", json!({"targetId": target_id}), None).await;
            }
            if self.capabilities().closes_run_tabs_on_release {
                // The host closes a run's tabs itself when the run lets go of it, so a tab handed over is named to it.
                for target_id in handed_over {
                    let _ = self.send("Fastbrowse.keepTarget", json!({"targetId": target_id}), None).await;
                }
            }
        }
        // Socket close is queued: Fetch can pause the owner's next navigation after our handlers stop. Disable
        // interception itself, including requests not yet reported, before returning the window to its owner.
        let sessions = std::mem::take(&mut self.0.state.lock().unwrap().prepared_sessions);
        futures_util::future::join_all(sessions.iter().map(|session_id| async move {
            let _ = self.send("Fetch.disable", json!({}), Some(session_id)).await;
            // Detaching auto-attached frames and workers also releases ones whose setup was cancelled while paused.
            let _ = self
                .send(
                    "Target.setAutoAttach",
                    json!({"autoAttach": false, "waitForDebuggerOnStart": false, "flatten": true}),
                    Some(session_id),
                )
                .await;
        }))
        .await;
        let _ = self
            .send(
                "Target.setAutoAttach",
                json!({"autoAttach": false, "waitForDebuggerOnStart": false, "flatten": true}),
                None,
            )
            .await;
        self.0.state.lock().unwrap().paused.clear();
        let client = self.0.client.lock().unwrap().take();
        if let Some(client) = client {
            client.close();
            let mut state = self.0.state.lock().unwrap();
            state.owned.clear();
            state.tabs.clear();
            state.keepers.clear();
        }
        Ok(())
    }

    // -- accessors -------------------------------------------------------------------------------------------

    /// Always true in a scoped run, which delivers and records no frames at all.
    pub fn frames_withheld(&self) -> bool {
        let state = self.0.state.lock().unwrap();
        state.frames_withheld || state.frames_sealed || state.cursor_hidden || self.0.grant.is_some()
    }

    pub(crate) fn track_cursor(&self, session_id: &str, context: i64) {
        self.0.state.lock().unwrap().cursor_contexts.insert(session_id.to_owned(), context);
    }

    pub(crate) fn set_cursor_hidden(&self, hidden: bool) {
        self.0.state.lock().unwrap().cursor_hidden = hidden;
    }

    /// Hold every image of the page to the end of the session: live frames and the recording, sealed as a typed
    /// secret seals them, and screenshots. The run holds an address credential, and a page can paint its own address
    /// where no reading of its text finds it.
    pub fn hold_images(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.images_held = true;
        state.frames_sealed = true;
    }

    /// Whether `hold_images` was called: `CdpPage::screenshot` refuses from then on.
    pub fn images_held(&self) -> bool {
        self.0.state.lock().unwrap().images_held
    }

    pub fn set_frames_withheld(&self, withheld: bool) {
        self.0.state.lock().unwrap().frames_withheld = withheld;
    }

    /// Withhold every later frame of this session: a secret is being typed.
    pub fn seal_frames(&self) {
        self.0.state.lock().unwrap().frames_sealed = true;
    }

    pub fn grant(&self) -> Option<&OriginGrant> {
        self.0.grant.as_ref()
    }

    /// The grant's origins, sorted, as the page scripts are told them.
    pub fn grant_origins(&self) -> Option<&[String]> {
        self.0.grant.as_ref().map(|_| self.0.origins.as_slice())
    }

    pub fn connection(&self) -> &BrowserConnection {
        &self.0.connection
    }

    pub fn has_frame_handler(&self) -> bool {
        self.0.on_frame.is_some()
    }

    pub fn set_frame_tap(&self, tap: Option<FrameTap>) {
        self.0.state.lock().unwrap().frame_tap = tap;
    }

    /// Ask the caller whether the run may still touch the browser, failing closed on any error it raises.
    pub async fn check_access(&self) -> Result<(), BrowserError> {
        check_browser_access(self.0.check_access.as_ref()).await
    }

    /// Refuse revoked callers and active documents outside the exact-origin grant.
    pub async fn assert_clear(&self) -> Result<(), BrowserError> {
        self.check_access().await?;
        let Some(grant) = &self.0.grant else { return Ok(()) };
        let target = self.active_target_id();
        let info = self.send("Target.getTargetInfo", json!({"targetId": target}), None).await?;
        if !grant.allows(info["targetInfo"]["url"].as_str().unwrap_or_default()) {
            return Err(BrowserError::OriginNotAllowed);
        }
        Ok(())
    }

    /// The active tab's URL from browser-level target metadata, which answers while its renderer is hung.
    pub async fn active_url(&self) -> Result<String, BrowserError> {
        let info = self.send("Target.getTargetInfo", json!({"targetId": self.active_target_id()}), None).await?;
        Ok(info["targetInfo"]["url"].as_str().unwrap_or_default().to_owned())
    }

    fn client_opt(&self) -> Option<Cdp> {
        self.0.client.lock().unwrap().clone()
    }

    pub fn client(&self) -> Result<Cdp, BrowserError> {
        self.client_opt()
            .ok_or_else(|| BrowserError::failed("CDP.client/SessionClosed", "CDP.client failed (SessionClosed)"))
    }

    /// A command through the client's deadlines.
    pub async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, BrowserError> {
        self.client()?.send(method, params, session).await
    }

    pub(crate) fn frame_origin(&self, frame_id: &str) -> Option<String> {
        self.0.state.lock().unwrap().frame_origins.get(frame_id).cloned()
    }

    /// Where `frame`, one with no session of its own, is drawn in `process`, given the size of its viewport; `None`
    /// where it cannot be mapped. With `reveal`, a point of the frame, the documents around it are scrolled first where
    /// that point is out of view: no script of the frame's can scroll them.
    pub(crate) async fn placement(
        &self,
        process: &str,
        frame: &str,
        size: (f64, f64),
        reveal: Option<(f64, f64)>,
    ) -> Result<Option<Placement>, BrowserError> {
        let owner = self.send("DOM.getFrameOwner", json!({"frameId": frame}), Some(process)).await?;
        let mut node = json!({"backendNodeId": owner["backendNodeId"]});
        let model = self.send("DOM.getBoxModel", node.clone(), Some(process)).await?;
        let Some(placement) = Placement::of(&model["model"]["content"], size) else { return Ok(None) };
        let Some(point) = reveal else { return Ok(Some(placement)) };
        // Chrome adds the rectangle's offset to the box around the element as it is drawn, so the point is mapped
        // first and measured from that box's corner.
        let (x, y) = placement.to_process(point);
        let border = &model["model"]["border"];
        let least =
            |first: usize| (first..8).step_by(2).filter_map(|at| border[at].as_f64()).fold(f64::INFINITY, f64::min);
        node["rect"] = json!({"x": x - least(0), "y": y - least(1), "width": 1, "height": 1});
        self.send("DOM.scrollIntoViewIfNeeded", node.clone(), Some(process)).await?;
        node.as_object_mut().and_then(|node| node.remove("rect"));
        let model = self.send("DOM.getBoxModel", node, Some(process)).await?;
        Ok(Placement::of(&model["model"]["content"], size))
    }

    /// Whether a press at `point` of the process's top viewport reaches the frame `session_id` names. Asked of Chrome's
    /// own hit test, since no script in the frame sees what an ancestor of another origin draws over it.
    pub(crate) async fn point_reaches(&self, session_id: &str, (x, y): (f64, f64)) -> Result<bool, BrowserError> {
        let process = process_of(session_id);
        // Input is sent in viewport coordinates and Chrome's hit test is asked in the document's.
        let metrics = self.send("Page.getLayoutMetrics", json!({}), Some(process)).await?;
        let scrolled = |axis: &str| metrics["cssLayoutViewport"][axis].as_f64().unwrap_or_default();
        let at = json!({
            "x": (x + scrolled("pageX")).floor() as i64,
            "y": (y + scrolled("pageY")).floor() as i64,
            "includeUserAgentShadowDOM": true,
        });
        // Chrome finds no node outside the viewport, where a press reaches nothing.
        let Ok(hit) = self.send("DOM.getNodeForLocation", at, Some(process)).await else { return Ok(false) };
        // Chrome's hit test goes into every frame of the process, so one that stops at a frame element is on its border
        // or on a frame of another process, which takes the press.
        let node = json!({"backendNodeId": hit["backendNodeId"]});
        if self.send("DOM.describeNode", node, Some(process)).await?["node"]["frameId"].is_string() {
            return Ok(false);
        }
        let unit = self.0.state.lock().unwrap().unit_of(process, &str_of(&hit["frameId"]));
        Ok(unit.as_deref() == Some(session_id))
    }

    /// Leave the active tab open when the run ends. A payment or other commit sent from it can still be redirecting
    /// or waiting on a 3-D Secure check when the run stops, and closing the tab would abort it.
    pub fn hand_over_active_tab(&self) {
        let mut state = self.0.state.lock().unwrap();
        let active = state.active_target_id.clone();
        state.handed_over.insert(active);
    }

    pub fn active_target_id(&self) -> String {
        self.0.state.lock().unwrap().active_target_id.clone()
    }

    /// Whether the run opened this target, so closing it takes nothing from the user.
    pub(crate) fn owns(&self, target_id: &str) -> bool {
        self.0.state.lock().unwrap().owned.contains(target_id)
    }

    pub fn active_session_id(&self) -> Result<String, BrowserError> {
        self.0.state.lock().unwrap().active_session_id()
    }

    /// Only frame sessions descended from the active tab may contribute observations.
    /// Whether Chrome's ad tagging marks the frame `frame_id` as an ad or inside one.
    pub fn ad_frame(&self, frame_id: &str) -> bool {
        self.0.state.lock().unwrap().ad_frames.contains(frame_id)
    }

    pub fn frame_sessions(&self) -> Vec<(String, String)> {
        self.0.state.lock().unwrap().frame_sessions_of_active()
    }

    /// The child frames a look reads: `frame_sessions` without ads and frames that show nothing, as of the last
    /// `find_unshown_frames`.
    pub(crate) fn read_frame_sessions(&self) -> Vec<(String, String)> {
        self.0.state.lock().unwrap().read_frame_sessions()
    }

    /// Record which child frames of the active tab show nothing: their element has no area.
    ///
    /// Asked of each frame's parent, never of the frame: a tracking frame of no size whose renderer was busy answered
    /// nothing for seconds, and every observation waited on it for text no one could see (#1870). Level by level, so
    /// a frame inside one that shows nothing is not asked about either.
    pub(crate) async fn find_unshown_frames(&self) {
        let (mut pending, mut shown) = {
            let state = self.0.state.lock().unwrap();
            let Ok(active) = state.active_session_id() else { return };
            let mut pending: Vec<(String, String, Option<String>)> = state
                .frame_sessions_of_active()
                .into_iter()
                .filter_map(|(frame, sid)| Some((frame, state.frame_parents.get(&sid)?.clone(), Some(sid))))
                .collect();
            // A frame in its parent's process has no session of its own, nor has one whose document has not arrived, and
            // what either does can hold a settle.
            let mut known: HashSet<String> = pending.iter().map(|(frame, _, _)| frame.clone()).collect();
            for (session, frame) in state.frames_loading.keys().chain(state.changes.keys()) {
                if known.insert(frame.clone()) {
                    pending.push((frame.clone(), session.clone(), None));
                }
            }
            for ((session, _), request) in &state.requests_open {
                if known.insert(request.frame.clone()) {
                    pending.push((request.frame.clone(), session.clone(), None));
                }
            }
            pending.retain(|(frame, _, _)| !state.ad_frames.contains(frame));
            (pending, HashSet::from([active]))
        };
        loop {
            let (level, rest): (Vec<_>, Vec<_>) =
                pending.into_iter().partition(|(_, parent, _)| shown.contains(parent));
            if level.is_empty() {
                // What is left lies inside a frame that is not shown, so it is not either.
                self.0.state.lock().unwrap().unshown_frames.extend(rest.into_iter().map(|(frame, ..)| frame));
                return;
            }
            pending = rest;
            let areas = join_all(level.iter().map(|(frame, parent, _)| self.frame_has_area(frame, parent))).await;
            let mut state = self.0.state.lock().unwrap();
            for ((frame, _, session), has_area) in level.into_iter().zip(areas) {
                if has_area {
                    state.unshown_frames.remove(&frame);
                    shown.extend(session);
                } else {
                    state.unshown_frames.insert(frame);
                }
            }
        }
    }

    /// Whether the element showing `frame` in `parent`'s page covers anything. Unknown counts as covering.
    async fn frame_has_area(&self, frame: &str, parent: &str) -> bool {
        let ask = |method, params| timeout(secs(FRAME_READ_SECONDS), self.send(method, params, Some(parent)));
        let Ok(Ok(owner)) = ask("DOM.getFrameOwner", json!({"frameId": frame})).await else { return true };
        let Ok(client) = self.client() else { return true };
        let params = json!({"backendNodeId": owner["backendNodeId"]});
        match timeout(secs(FRAME_READ_SECONDS), client.answer("DOM.getBoxModel", params, Some(parent))).await {
            // The padding box is what the page's scripts measure as `clientWidth` by `clientHeight`.
            Ok(Ok(Ok(model))) => quad_has_area(&model["model"]["padding"]),
            // The element has no box to report: it is not drawn at all. Any other refusal says nothing of its size.
            Ok(Ok(Err(CdpError::Protocol { failure: Some(ProtocolFailure::NoBoxModel), .. }))) => false,
            _ => true,
        }
    }

    /// What keeps a settle waiting on the active tab, by name, with what did it: a request started after
    /// `requests` still open, a frame still loading, or a change reported after the lifecycle mark `read`, taken
    /// before the page was read. Only frames a look reads count, as no other can change what it finds.
    pub(crate) fn settle_hold(&self, requests: Option<u64>, read: u64) -> Option<(&'static str, Vec<String>)> {
        let state = self.0.state.lock().unwrap();
        let sessions = state.read_sessions();
        let open: Vec<String> = state
            .requests_open
            .iter()
            .filter(|((session, _), request)| {
                sessions.contains(session)
                    && !state.unread_frame(&request.frame)
                    && requests.is_some_and(|mark| request.started > mark)
            })
            .map(|(_, request)| request.what.clone())
            .collect();
        if !open.is_empty() {
            return Some(("requests", open));
        }
        let loading: Vec<String> = state
            .loading_read_frames()
            .map(|((_, frame), _)| state.frame_origins.get(frame).cloned().unwrap_or_default())
            .collect();
        if !loading.is_empty() {
            return Some(("frames_loading", loading));
        }
        let changed: Vec<String> = state
            .changes
            .iter()
            .filter(|((session, frame), change)| {
                sessions.contains(session) && !state.unread_frame(frame) && change.mark > read
            })
            .map(|(_, change)| change.what.clone())
            .collect();
        (!changed.is_empty()).then_some(("lifecycle", changed))
    }

    /// Retained reads belong to attached frames across tabs; missed-read deadlines belong to the active tab.
    pub(crate) fn frame_read_liveness(&self) -> (HashSet<String>, HashSet<String>) {
        let state = self.0.state.lock().unwrap();
        (
            state.frame_sessions.iter().map(|(frame, _)| frame.clone()).collect(),
            state.frame_sessions_of_active().into_iter().map(|(_, session)| session).collect(),
        )
    }

    /// `frame_id` and every frame drawn inside it, whose sessions descend from that frame's session.
    pub fn frame_family(&self, frame_id: &str) -> HashSet<String> {
        let state = self.0.state.lock().unwrap();
        let Some(root) = state.frame_sessions.iter().find(|(f, _)| f == frame_id).map(|(_, s)| s.clone()) else {
            return HashSet::new();
        };
        let inside = |session_id: &str| {
            let mut session_id = session_id.to_owned();
            let mut seen = HashSet::new();
            while seen.insert(session_id.clone()) {
                if session_id == root {
                    return true;
                }
                match state.frame_parents.get(&session_id) {
                    Some(parent) => session_id.clone_from(parent),
                    None => return false,
                }
            }
            false
        };
        state.frame_sessions_of_active().into_iter().filter(|(_, sid)| inside(sid)).map(|(fid, _)| fid).collect()
    }

    pub fn artifacts(&self) -> Vec<Artifact> {
        self.0.state.lock().unwrap().artifacts.clone()
    }

    /// Downloads resolved since the session opened, kept or refused.
    ///
    /// A navigation that resolves straight to a file aborts with `net::ERR_ABORTED`, and the abort is that
    /// navigation doing its job whether the file was kept or refused. Counting only the kept ones made a refused
    /// direct download retry and fail the navigation, so the run never observed the refusal it had recorded.
    pub fn downloads_settled(&self) -> u32 {
        self.0.state.lock().unwrap().download_log.len() as u32
    }

    /// Every download resolved since the session opened, oldest first.
    pub fn downloads(&self) -> Vec<Download> {
        self.0.state.lock().unwrap().download_log.iter().map(|(download, _)| download.clone()).collect()
    }

    /// Whether a response is still being read, which may be a file, or a download the run's input began has not settled.
    pub fn download_under_way(&self) -> bool {
        self.0.state.lock().unwrap().download_under_way()
    }

    pub fn denials(&self) -> u32 {
        self.0.state.lock().unwrap().denials
    }

    pub fn window_opens(&self) -> u32 {
        self.0.state.lock().unwrap().window_opens
    }

    /// How many fetch and XHR requests the run's pages have started; `changed_since` takes it as the mark.
    pub fn requests_mark(&self) -> u64 {
        self.0.state.lock().unwrap().requests_started
    }

    /// Whether the active tab's page has a navigation on its way.
    pub fn navigating(&self) -> bool {
        let Ok(active) = self.active_session_id() else { return false };
        self.0.state.lock().unwrap().navigating.keys().any(|(session, _)| *session == active)
    }

    /// The seconds the active tab's page is still waited on to load: the most any of its navigations or frame loads
    /// has left of [`LOAD_AWAITED_SECONDS`] from its start. `None` when nothing is loading or every load has had it.
    pub fn loading_left(&self) -> Option<f64> {
        let Ok(active) = self.active_session_id() else { return None };
        let state = self.0.state.lock().unwrap();
        state
            .navigating
            .iter()
            .filter(|((session, _), _)| *session == active)
            .chain(state.loading_read_frames())
            .map(|(_, started)| LOAD_AWAITED_SECONDS - started.elapsed().as_secs_f64())
            .reduce(f64::max)
            .filter(|left| *left > 0.0)
    }

    /// The CAPTCHA the browser's solver has taken on in the active tab's document and not solved.
    pub fn captcha_solve(&self) -> Option<CaptchaSolve> {
        let state = self.0.state.lock().unwrap();
        state.captcha_solves.get(&state.active_target_id).cloned()
    }

    /// Whether a download landed since `since`, waiting briefly for the intercept's own task.
    ///
    /// The capture runs off the request-paused event in its own task, so it can complete a moment after the
    /// navigation it belongs to aborts. A download the run's input began is waited for from the click, before Chrome
    /// pauses its response. With neither, no capture is coming: that is not this kind of abort.
    pub async fn download_settled(&self, since: u32, timeout_seconds: f64) -> bool {
        self.downloads_until(timeout_seconds, |log| log.len() > since as usize).await
    }

    /// Whether an input made after `input_navigations` was `since` saved a file not kept before, waiting for it as
    /// [`Self::download_settled`] does. An earlier input's slow download, a file the page saves by itself, a refused
    /// one and a second copy are not this input's progress.
    pub async fn input_saved(&self, since: u32, timeout_seconds: f64) -> bool {
        self.downloads_until(timeout_seconds, |log| {
            log.iter().any(|(download, by)| by.is_some_and(|by| by > since) && download.outcome == Saved::Kept)
        })
        .await
    }

    async fn downloads_until(&self, timeout_seconds: f64, landed: impl Fn(&[(Download, Option<u32>)]) -> bool) -> bool {
        let deadline = Instant::now() + secs(timeout_seconds);
        loop {
            // Marked before looking, or a download settling between the look and the wait sleeps the whole timeout.
            let mark = self.lifecycle_mark();
            let remaining = deadline.saturating_duration_since(Instant::now());
            {
                let state = self.0.state.lock().unwrap();
                if landed(&state.download_log) {
                    return true;
                }
                if remaining.is_zero() || !state.download_under_way() {
                    return false;
                }
            }
            self.wait_for_lifecycle(mark, remaining.as_secs_f64()).await;
        }
    }

    /// Every readable download captured so far, oldest first. Kept rather than consumed: an observation shows each
    /// download once, but a capture has to be able to record it as evidence long after.
    pub fn download_texts(&self) -> Vec<DownloadText> {
        self.0.state.lock().unwrap().download_texts.clone()
    }

    /// Readable downloads the run has not been shown yet, and now marked as shown.
    pub fn pending_download_texts(&self) -> Vec<DownloadText> {
        let mut state = self.0.state.lock().unwrap();
        let pending = state.download_texts[state.download_texts_shown.min(state.download_texts.len())..].to_vec();
        state.download_texts_shown = state.download_texts.len();
        pending
    }

    pub fn frame_parent_session(&self, session_id: &str) -> Option<String> {
        self.0.state.lock().unwrap().frame_parents.get(session_id).cloned()
    }

    pub fn tabs(&self) -> Vec<Tab> {
        let state = self.0.state.lock().unwrap();
        let granted = |t: &TabState| self.0.grant.as_ref().is_none_or(|g| g.allows(&t.url));
        state
            .tabs
            .iter()
            .map(|t| Tab {
                id: t.target_id.clone(),
                url: if granted(t) { t.url.clone() } else { "about:blank".into() },
                title: if granted(t) { t.title.clone() } else { String::new() },
                active: t.target_id == state.active_target_id,
                opener_id: t.opener_id.clone(),
            })
            .collect()
    }

    pub fn set_tab_info(&self, target_id: &str, url: &str, title: &str) {
        self.0.state.lock().unwrap().set_tab_info(target_id, url, title);
    }

    /// Note the control a click is about to press in `session_id`, by its snapshot id.
    pub fn note_click(&self, session_id: &str, local_id: i64) {
        self.0.state.lock().unwrap().clicked.insert(session_id.to_owned(), local_id);
    }

    /// Wait until each file chooser opened so far has its input held by the page, or a dialog blocks the page from
    /// answering until it is handled.
    pub async fn choosers_pinned(&self) {
        let mut pins = self.0.chooser_pins.subscribe();
        let mut dialogs = self.0.dialog_opened.subscribe();
        while *pins.borrow_and_update() != 0 && self.pending_dialog().is_none() {
            tokio::select! {
                _ = pins.changed() => {}
                _ = dialogs.changed() => {}
            }
        }
    }

    pub fn pending_dialog(&self) -> Option<Dialog> {
        self.0.state.lock().unwrap().pending_dialog().map(|(_, d)| d)
    }

    /// The address of the document the pending dialog came from, if one is pending.
    pub fn pending_dialog_url(&self) -> Option<String> {
        let state = self.0.state.lock().unwrap();
        let (session_id, _) = state.pending_dialog()?;
        state.dialog_urls.get(&session_id).cloned()
    }

    /// Resolves once a dialog is pending on the active tab or one of its frames. Never misses one: the signal is
    /// marked seen before the state is read.
    pub async fn wait_for_dialog(&self) {
        let mut opened = self.0.dialog_opened.subscribe();
        loop {
            opened.borrow_and_update();
            if self.pending_dialog().is_some() {
                return;
            }
            if opened.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// Counts the trusted mouse releases the pages receive from now on; it changes when the next one arrives.
    pub fn watch_presses(&self) -> watch::Receiver<u64> {
        self.0.input_presses.subscribe()
    }

    /// Counts the trusted clicks the pages receive from now on; it changes when the next one arrives.
    pub fn watch_clicks(&self) -> watch::Receiver<u64> {
        self.0.input_clicks.subscribe()
    }

    /// How many navigations to another document the run's own input has begun, on any page, so far.
    pub fn input_navigations(&self) -> u32 {
        self.0.state.lock().unwrap().input_navigations
    }

    /// Which document `session_id`'s top frame holds, as a count of the documents it has committed.
    ///
    /// The mark moves when, and only when, a navigation commits a new document there (a back-forward cache restore
    /// included), so a read kept with it holds for as long as its document does. The lifecycle generation is no
    /// such mark: every request that finishes and every frame's lifecycle event moves it, on an unchanged document.
    pub fn document_mark(&self, session_id: &str) -> u64 {
        self.0.state.lock().unwrap().documents.get(session_id).copied().unwrap_or_default()
    }

    /// The address `href` stands for in `session_id`'s top frame: the one that answered when `href` is Chrome's own
    /// error page for it, else `href` itself.
    ///
    /// An error status with no body commits Chrome's error page at an address of its own, which held no grant and
    /// named no site, so the run lost the page it had asked for and the status it got (#1371).
    pub fn page_address(&self, session_id: &str, href: String) -> String {
        match self.0.state.lock().unwrap().error_pages.get(session_id) {
            Some((shown, unreachable)) if *shown == href => unreachable.clone(),
            _ => href,
        }
    }

    /// Wakes each time a page world is reported or goes away.
    pub fn worlds_changed(&self) -> watch::Receiver<u64> {
        self.0.worlds_changed.subscribe()
    }

    /// The unique ids of the page worlds Chrome reported on `session_id` and has not destroyed since.
    pub fn main_worlds(&self, session_id: &str) -> Vec<String> {
        let process = process_of(session_id);
        let state = self.0.state.lock().unwrap();
        // A frame read as a session of its own has its page worlds marked through it, and the process's other sessions
        // leave them to it: marked by every one, N frames cost N squared evaluations.
        state
            .main_worlds
            .get(process)
            .into_iter()
            .flat_map(HashMap::values)
            .filter(|(_, frame)| state.unit_of(process, frame).as_deref() == Some(session_id))
            .map(|(unique, _)| unique.clone())
            .collect()
    }

    pub fn popups(&self) -> Vec<String> {
        self.0.state.lock().unwrap().popups.iter().map(|p| p.target_id.clone()).collect()
    }

    // -- tabs ------------------------------------------------------------------------------------------------

    pub async fn switch_tab(&self, target_id: &str) -> Result<(), BrowserError> {
        if !self.0.state.lock().unwrap().tabs.iter().any(|t| t.target_id == target_id) {
            return Err(BrowserError::failed("tab/unknown", format!("Unknown tab {target_id}")));
        }
        Shared::set_active_target(&self.0, target_id);
        self.bring_to_front().await
    }

    /// Put the active tab in front where the run may. A background run sends nothing: its tabs already render where
    /// they are, and Chrome raises and focuses the whole window along with an activated tab.
    pub async fn bring_to_front(&self) -> Result<(), BrowserError> {
        self.activate(&self.active_target_id()).await.map(drop)
    }

    /// Activate a tab when the run may bring it forward, and say whether it did.
    async fn activate(&self, target_id: &str) -> Result<bool, BrowserError> {
        if self.0.connection.foreground {
            self.send("Target.activateTarget", json!({"targetId": target_id}), None).await?;
        }
        Ok(self.0.connection.foreground)
    }

    fn capabilities(&self) -> Capabilities {
        self.0.state.lock().unwrap().capabilities
    }

    /// Have a tab that joins the run render: in front of its window, or behind it and kept painting.
    pub(crate) async fn show(&self, target_id: &str, session_id: &str) -> Result<(), BrowserError> {
        if self.activate(target_id).await? {
            return Ok(());
        }
        // Focus emulation alone leaves a tab behind another with a compositor that sleeps between repaints, where a
        // screenshot of an idle page waits seconds for a frame. Chrome keeps a tab painting while it is being cast, so
        // a cast too small and too sparse to cost anything runs on a session of its own, where the casts that deliver
        // live frames and recordings cannot replace it. A start can go unanswered while a tab swaps renderer, and a
        // tab without the cast is only slower to capture, so it is bounded and never fails the run.
        if self.capabilities().one_session_per_tab {
            // The cast runs on the tab's own session. A live-frame cast or a recording there keeps the tab painting
            // already, and a second cast would replace theirs.
            let session = {
                let state = self.0.state.lock().unwrap();
                let casting = self.0.on_frame.is_some() || state.frame_tap.is_some();
                // Setup knows the session before the new tab is registered; looking it up there loses its keeper.
                (!casting).then(|| session_id.to_owned())
            };
            if let Some(session) = session {
                self.0.state.lock().unwrap().keepers.insert(target_id.to_owned(), session.clone());
                self.screencast_command("Page.startScreencast", keep_painting(), Some(&session)).await;
            }
            return Ok(());
        }
        let attach = self.send("Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), None);
        let keeper = match timeout(secs(SCREENCAST_COMMAND_SECONDS), attach).await {
            Ok(Ok(keeper)) => str_of(&keeper["sessionId"]),
            Ok(Err(error)) => {
                browser_warning(
                    &self.0,
                    BrowserWarningOperation::PaintKeeperAttach,
                    browser_warning_failure(error.kind()),
                    None,
                    || warn(&format!("Target.attachToTarget for the paint keeper failed ({})", error.kind())),
                );
                return Ok(());
            }
            Err(_) => {
                browser_warning(
                    &self.0,
                    BrowserWarningOperation::PaintKeeperAttach,
                    BrowserWarningFailure::Timeout,
                    None,
                    || warn("Target.attachToTarget for the paint keeper failed (TimeoutError)"),
                );
                return Ok(());
            }
        };
        self.0.state.lock().unwrap().keepers.insert(target_id.to_owned(), keeper.clone());
        self.screencast_command("Page.startScreencast", keep_painting(), Some(&keeper)).await;
        Ok(())
    }

    /// Get the active tab painting again when a capture of it stalls. True when the tab was brought to the front,
    /// which always yields a frame; a background run restarts the cast that keeps it painting instead, which may have
    /// gone unanswered or ended with the renderer it was started on.
    pub async fn wake(&self) -> Result<bool, BrowserError> {
        let active = self.active_target_id();
        if self.activate(&active).await? {
            return Ok(true);
        }
        let keeper = {
            let state = self.0.state.lock().unwrap();
            // With one session per tab the keeper is the tab's own, where a recording may have started since.
            let replaced = state.capabilities.one_session_per_tab && state.frame_tap.is_some();
            state.keepers.get(&active).cloned().filter(|_| !replaced)
        };
        if let Some(keeper) = keeper {
            self.screencast_command("Page.startScreencast", keep_painting(), Some(&keeper)).await;
        }
        Ok(false)
    }

    async fn attach_existing_tab(&self, target_match: Option<&str>) -> Result<String, BrowserError> {
        let targets = self.send("Target.getTargets", json!({}), None).await?;
        let targets: Vec<Value> = targets["targetInfos"].as_array().cloned().unwrap_or_default();
        self.0.state.lock().unwrap().open_before = targets.iter().map(|t| str_of(&t["targetId"])).collect();
        // An Electron app or a browser with DevTools open lists the DevTools window as a page too.
        let mut listed: Vec<&Value> = targets.iter().filter(|t| t["type"] == "page").collect();
        if let Some(grant) = &self.0.grant {
            // A window outside the grant is never matched, named or touched: it is not the run's to see.
            listed.retain(|t| grant.allows(t["url"].as_str().unwrap_or_default()));
        }
        let scheme = |t: &Value| urlsplit(t["url"].as_str().unwrap_or_default()).0;
        let mut pages: Vec<&Value> = listed.to_vec();
        match target_match {
            // Browser-internal pages, devtools included, are not a window the run may drive unless a caller names one.
            // A web page is what the run is for, so it outranks an Electron or app window; the sort is stable, so the
            // browser's order holds within each kind.
            None => {
                pages.retain(|t| !BROWSER_INTERNAL_SCHEMES.contains(&scheme(t).as_str()));
                pages.sort_by_key(|t| !matches!(scheme(t).as_str(), "http" | "https"));
            }
            Some(needle) => pages.retain(|t| {
                t["url"].as_str().unwrap_or_default().contains(needle)
                    || t["title"].as_str().unwrap_or_default().contains(needle)
            }),
        }
        if pages.is_empty() && target_match.is_none() {
            // Nothing listed is a page the run may take over: either every open window is outside the grant, as a
            // fresh cloud browser showing only about:blank is, or only browser-internal pages are open. An empty
            // window shows nothing to keep from the run, so it is taken over rather than left beside a second one.
            for candidate in targets.iter().filter(|t| empty_window(t)) {
                if self.still_blank(&str_of(&candidate["targetId"])).await? {
                    pages.push(candidate);
                    break;
                }
            }
            if pages.is_empty() {
                // Nothing the run may take over: it opens a window of its own rather than failing, owned until it is
                // ready so a failed setup closes it, then kept like the window it stands in for.
                self.open_owned_tab("about:blank").await?;
                let target_id = self.active_target_id();
                self.0.state.lock().unwrap().owned.remove(&target_id);
                return Ok(target_id);
            }
        }
        let Some(target) = pages.first() else {
            let seen: Vec<String> = listed
                .iter()
                .map(|t| format!("{} ({})", py_repr(t["title"].as_str().unwrap_or_default()), str_of(&t["url"])))
                .collect();
            let wanted = match target_match {
                None => "no page".to_owned(),
                Some(needle) => format!("no page matching {}", py_repr(needle)),
            };
            let seen = seen.iter().map(|s| py_repr(s)).collect::<Vec<_>>().join(", ");
            return Err(BrowserError::failed("attach/no-page", format!("{wanted} to attach to; pages: [{seen}]")));
        };
        let target_id = str_of(&target["targetId"]);
        let attach = self.send("Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), None).await?;
        let session_id = str_of(&attach["sessionId"]);
        together(vec![
            Box::pin(self.show(&target_id, &session_id)),
            Box::pin(self.prepare_session(&session_id, true, false)),
        ])
        .await?;
        self.run_document_scripts(&session_id).await;
        self.0.state.lock().unwrap().insert_tab(TabState {
            target_id: target_id.clone(),
            session_id,
            url: str_of(&target["url"]),
            title: str_of(&target["title"]),
            opener_id: None,
        });
        Shared::set_active_target(&self.0, &target_id);
        Ok(target_id)
    }

    /// Whether a window still holds the document Chrome gives a new about:blank. How a window was created does not
    /// say what is in it: a page can be written into after it opens, and such a window is not the run's.
    async fn still_blank(&self, target_id: &str) -> Result<bool, BrowserError> {
        let attach = self.send("Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), None).await?;
        let session_id = str_of(&attach["sessionId"]);
        let read = self
            .send(
                "Runtime.evaluate",
                json!({"expression": BLANK_DOCUMENT_JS, "returnByValue": true}),
                Some(&session_id),
            )
            .await;
        let _ = self.send("Target.detachFromTarget", json!({"sessionId": session_id}), None).await;
        Ok(read?["result"]["value"] == json!(true))
    }

    /// A window that was already open loaded its document before the new-document scripts were registered, so
    /// without this its freshness tracking and banner refusal would start only at its next navigation.
    async fn run_document_scripts(&self, session_id: &str) {
        let scripts = self.0.new_document_scripts.iter().map(|source| async move {
            let _ = self.send("Runtime.evaluate", json!({"expression": source}), Some(session_id)).await;
        });
        let read = async {
            let expression = format!("void {}('fingerprint')", self.0.snapshot.install);
            let _ = self.evaluate_read(session_id, json!({"expression": expression})).await;
        };
        futures_util::future::join3(futures_util::future::join_all(scripts), read, async {
            let _ = self.watch_input_now(session_id).await;
        })
        .await;
    }

    /// The read world of the document `session_id` shows: the one Chrome last reported in its top frame, else one made
    /// now, which Chrome makes in the frame's current document.
    pub async fn read_world(&self, session_id: &str) -> Result<ReadWorld, BrowserError> {
        let (session_id, local) = {
            let (process, local) = split_frame(session_id);
            let state = self.0.state.lock().unwrap();
            if local.is_some() && !state.frame_sessions.iter().any(|(_, sid)| sid == session_id) {
                return Err(BrowserError::ContextLost("the frame left the page".into()));
            }
            (process, local)
        };
        let known = match local {
            Some(frame) => Some(frame.to_owned()),
            None => self.0.state.lock().unwrap().root_frames.get(session_id).cloned(),
        };
        let frame = match known {
            Some(frame) => frame,
            None => {
                let tree = self.send("Page.getFrameTree", json!({}), Some(session_id)).await?;
                let frame = str_of(&tree["frameTree"]["frame"]["id"]);
                self.0.state.lock().unwrap().root_frames.insert(session_id.to_owned(), frame.clone());
                frame
            }
        };
        let reported = |state: &State| state.read_worlds.get(session_id).and_then(|worlds| worlds.get(&frame)).cloned();
        if let Some(world) = reported(&self.0.state.lock().unwrap()) {
            return Ok(world);
        }
        let made = self
            .send("Page.createIsolatedWorld", json!({"frameId": frame, "worldName": READ_WORLD}), Some(session_id))
            .await?;
        let id = made["executionContextId"].as_i64().unwrap_or_default();
        // Chrome reports the world it made before it answers, with the unique id a context id alone does not give.
        Ok(reported(&self.0.state.lock().unwrap())
            .filter(|world| world.id == id)
            .unwrap_or(ReadWorld { id, unique: String::new() }))
    }

    /// `Runtime.evaluate` with `params` in the read world of the document `session_id` shows. A navigation can replace
    /// the document between Chrome's report of its world and this call, which then finds no world: the call is made
    /// once more in the world the new document has. Only then: a script cut off as it ran has acted, and sent again it
    /// acted twice, so a choice in a list that allows several was undone.
    pub async fn evaluate_read(&self, session_id: &str, params: Value) -> Result<Value, BrowserError> {
        let mut retried = false;
        loop {
            let world = self.read_world(session_id).await?;
            let mut call = params.clone();
            world.address(&mut call);
            let process = process_of(session_id);
            match self.client()?.answer("Runtime.evaluate", call, Some(session_id)).await? {
                Err(CdpError::Protocol { failure: Some(ProtocolFailure::ContextNotFound), .. }) if !retried => {
                    retried = true;
                    if let Some(worlds) = self.0.state.lock().unwrap().read_worlds.get_mut(process) {
                        worlds.retain(|_, known| known.id != world.id);
                    }
                }
                out => return out.map_err(|error| browser_error("Runtime.evaluate", &error, Some(process), true)),
            }
        }
    }

    /// Count a move the page makes while code dispatches its own input events as the run's: a select's or a date
    /// field's change handler that moved the page is the run's doing, though no event it got was trusted.
    pub async fn input_window<T>(&self, session_id: &str, work: impl Future<Output = T>) -> T {
        let mut opened: Option<(i64, Value)> = None;
        if let Ok(context) = self.input_context(session_id).await {
            let timer = self
                .send(
                    "Runtime.evaluate",
                    json!({"expression": "globalThis.__openInput?.()", "contextId": context, "returnByValue": true}),
                    Some(session_id),
                )
                .await
                .map(|out| out["result"]["value"].clone())
                .unwrap_or(Value::Null);
            opened = Some((context, timer));
        }
        let out = work.await;
        if let Some((context, timer)) = opened {
            let expression = format!("globalThis.__closeInput?.({})", py_json(&timer));
            let _ = self
                .send("Runtime.evaluate", json!({"expression": expression, "contextId": context}), Some(session_id))
                .await;
        }
        out
    }

    /// The input watch's isolated world in the session's main frame; asking by name returns the same world.
    async fn input_context(&self, session_id: &str) -> Result<i64, BrowserError> {
        let frame = match split_frame(session_id).1 {
            Some(frame) => frame.into(),
            None => {
                let tree = self.send("Page.getFrameTree", json!({}), Some(session_id)).await?;
                tree["frameTree"]["frame"]["id"].clone()
            }
        };
        let world = self
            .send("Page.createIsolatedWorld", json!({"frameId": frame, "worldName": INPUT_WORLD}), Some(session_id))
            .await?;
        Ok(world["executionContextId"].as_i64().unwrap_or_default())
    }

    /// Start the input watch in a document that was already open, in its own isolated world as on a new one.
    async fn watch_input_now(&self, session_id: &str) -> Result<(), BrowserError> {
        let context = self.input_context(session_id).await?;
        self.send("Runtime.evaluate", json!({"expression": INPUT_HISTORY_JS, "contextId": context}), Some(session_id))
            .await
            .map(drop)
    }

    pub(crate) async fn open_owned_tab(&self, url: &str) -> Result<(), BrowserError> {
        self.open_owned_tab_from(url, None).await
    }

    /// `open_owned_tab` for a tab the run opens in place of one a page would have, named as that page's tab's.
    pub(crate) async fn open_owned_tab_from(&self, url: &str, opener_id: Option<String>) -> Result<(), BrowserError> {
        // A tab that is neither in front nor focus-emulated does not render: animation frames never fire, so menus
        // that animate open never become visible, screenshots hang and clicks read as covered. A foreground run
        // activates its tab. A background run opens it behind the window's current tab, because Chrome focuses the
        // window of a tab it opens in front, and `prepare_session` turns focus emulation on instead.
        let mut params = json!({"url": url});
        if !self.0.connection.foreground {
            params["background"] = true.into();
        }
        let created = self.send("Target.createTarget", params, None).await?;
        let target_id = str_of(&created["targetId"]);
        self.0.state.lock().unwrap().owned.insert(target_id.clone());
        let attach = self.send("Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), None).await?;
        let session_id = str_of(&attach["sessionId"]);
        // Foregrounding the tab and enabling its session are independent, and both finish before the tab is used.
        together(vec![
            Box::pin(self.show(&target_id, &session_id)),
            Box::pin(self.prepare_session(&session_id, true, url == "about:blank")),
        ])
        .await?;
        self.0.state.lock().unwrap().insert_tab(TabState {
            target_id: target_id.clone(),
            session_id,
            url: url.to_owned(),
            title: String::new(),
            opener_id,
        });
        Shared::set_active_target(&self.0, &target_id);
        Ok(())
    }

    /// `blank`: the session's document is a blank one the run just opened, which has run no page script, so the watch
    /// started in it listens from its start.
    pub(crate) async fn prepare_session(
        &self,
        session_id: &str,
        top_level: bool,
        blank: bool,
    ) -> Result<(), BrowserError> {
        self.prepare_and_resume(session_id, top_level, blank, &AtomicBool::new(false)).await
    }

    /// `prepare_session`, setting `resumed` once a page Chrome opened paused has been told to run. A resume whose reply
    /// never came counts as unsent: the page's scope gate is on by then, so letting it go again is safe, and a resume
    /// that never arrived counted as sent would leave it paused.
    async fn prepare_and_resume(
        &self,
        session_id: &str,
        top_level: bool,
        blank: bool,
        resumed: &AtomicBool,
    ) -> Result<(), BrowserError> {
        self.check_access().await?;
        let scoped = self.0.grant.is_some();
        let mut patterns = vec![download_pattern()];
        if scoped {
            patterns.push(scope_pattern());
        }
        let s = Some(session_id);
        // A new popup has no renderer until it resumes, so renderer setup waits forever if it precedes this. Fetch
        // and service-worker bypass are enabled first so the initial request meets the scope gate and its response
        // can be captured.
        self.0.state.lock().unwrap().prepared_sessions.insert(session_id.to_owned());
        self.send("Fetch.enable", json!({"patterns": patterns}), s).await?;
        if scoped {
            self.bypass_service_workers(session_id, true).await?;
        }
        self.send("Runtime.runIfWaitingForDebugger", json!({}), s).await?;
        resumed.store(true, Ordering::SeqCst);
        let mut commands: Vec<FBoxFuture<'_, Result<(), BrowserError>>> = vec![];
        for domain in ENABLE_DOMAINS {
            commands
                .push(Box::pin(async move { self.send(&format!("{domain}.enable"), json!({}), s).await.map(drop) }));
        }
        let sends: Vec<(&str, Value)> = vec![
            // `Page.enable` alone does not emit `Page.lifecycleEvent`: CDP gates those events behind this switch, so
            // without it the settle path's lifecycle waits never wake and each one runs to its own deadline.
            ("Page.setLifecycleEventsEnabled", json!({"enabled": true})),
            ("Runtime.addBinding", json!({"name": INPUT_NAVIGATION_BINDING, "executionContextName": INPUT_WORLD})),
            ("Runtime.addBinding", json!({"name": INPUT_PRESS_BINDING, "executionContextName": INPUT_WORLD})),
            (
                "Page.addScriptToEvaluateOnNewDocument",
                json!({
                    "source": format!("{INPUT_WATCH_FROM_START_JS}{INPUT_HISTORY_JS}"),
                    "worldName": INPUT_WORLD,
                    "runImmediately": blank,
                }),
            ),
            (
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": format!("{}('fingerprint')", self.0.snapshot.install), "worldName": READ_WORLD}),
            ),
            ("Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": scoped, "flatten": true})),
        ];
        for (method, params) in sends {
            commands.push(Box::pin(async move { self.send(method, params, s).await.map(drop) }));
        }
        // An old extension can refuse interception even when the CLI supports it. A run with files must stop
        // before it can open a native picker in the person's browser.
        commands.push(Box::pin(async move {
            if let Err(error) = self.send("Page.setInterceptFileChooserDialog", json!({"enabled": true}), s).await
                && self.0.has_attachments
                && self.capabilities().picker_in_persons_browser
            {
                return Err(BrowserError::Unavailable(format!(
                    "The fastbrowse extension could not intercept the file chooser: {error}. Update the extension, \
                     or run `fastbrowse extension path` and reload the unpacked extension in your browser."
                )));
            }
            Ok(())
        }));
        // A page behind another tab is hidden and unfocused, so it paints nothing, takes no typing and leaves input
        // unanswered for seconds. Focus emulation has it render and hold focus where it is. A foreground run needs it
        // too: anything can take the front from a tab the run is still driving.
        commands.push(Box::pin(async move {
            self.send("Emulation.setFocusEmulationEnabled", json!({"enabled": true}), s).await.map(drop)
        }));
        if top_level && let Some((width, height)) = self.0.viewport {
            commands.push(Box::pin(async move {
                self.send(
                    "Emulation.setDeviceMetricsOverride",
                    json!({"width": width, "height": height, "deviceScaleFactor": 0, "mobile": false}),
                    s,
                )
                .await
                .map(drop)
            }));
        }
        // Track parsing and hydration before the first post-navigation read, so an already quiet document does not
        // pay another full window just to install its observer.
        for source in &self.0.new_document_scripts {
            commands.push(Box::pin(async move {
                self.send("Page.addScriptToEvaluateOnNewDocument", json!({"source": source}), s).await.map(drop)
            }));
        }
        // Frames already in the document have their navigations behind them, so Chrome is asked for them once.
        commands.push(Box::pin(async move {
            // A tree Chrome does not give leaves the frames to the navigations it reports from here on.
            if let Ok(tree) = self.send("Page.getFrameTree", json!({}), s).await {
                let added = self.0.record_frame_tree(session_id, &tree["frameTree"]);
                // Their documents may have loaded before the watch's new-document script was registered.
                futures_util::future::join_all(added.iter().map(|key| self.watch_input_now(key))).await;
            }
            Ok(())
        }));
        together(commands).await?;
        Ok(())
    }

    /// A service worker answers a navigation without the request reaching the Fetch gate, so a scoped run sends every
    /// one to the network, where the scope pattern sees it. The flag is the Network agent's, and Chrome ignores it
    /// until that domain is on.
    async fn bypass_service_workers(&self, session_id: &str, bypass: bool) -> Result<(), BrowserError> {
        self.send("Network.enable", json!({}), Some(session_id)).await?;
        self.send("Network.setBypassServiceWorker", json!({"bypass": bypass}), Some(session_id)).await.map(drop)
    }

    /// Make active the latest tab the active tab opened since `known` once it is adopted, and return its id.
    ///
    /// A link that opens its page in a new window left the run on the opener: the next step was spent choosing the
    /// new tab, and the read before it credited the opener's heading to the new window. Adoption is waited out however
    /// long it takes, since each of its commands has its own deadline: a fixed two seconds for it was outlasted on a
    /// loaded machine, and the run read the opener while the tab it had opened sat unused.
    ///
    /// With `expected`, the click is known to be opening a window (it named a new browsing context, or Chrome reported
    /// a window opening since `known` was taken), so a tab not announced yet is waited for, up to
    /// `POPUP_ANNOUNCE_SECONDS`; any other click returns at once when nothing has been announced.
    pub async fn follow_popup(&self, known: &[String], expected: bool) -> Result<Option<String>, BrowserError> {
        let opener = self.active_target_id();
        let deadline = Instant::now() + secs(if expected { POPUP_ANNOUNCE_SECONDS } else { 0.0 });
        let mut signal = self.0.popup_signal.subscribe();
        let (fresh, mut adopted) = loop {
            signal.borrow_and_update();
            let found = {
                let state = self.0.state.lock().unwrap();
                state
                    .popups
                    .iter()
                    .rev()
                    .find(|p| p.opener_id == opener && !known.contains(&p.target_id))
                    .map(|p| (p.target_id.clone(), p.adopted.subscribe()))
            };
            if let Some(found) = found {
                break found;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let _ = timeout(remaining, signal.changed()).await;
        };
        let adopted = adopted.wait_for(Option::is_some).await.map(|v| *v == Some(true)).unwrap_or(false);
        let joined = self.0.state.lock().unwrap().tabs.iter().any(|t| t.target_id == fresh);
        if adopted && joined {
            self.switch_tab(&fresh).await?;
            return Ok(Some(fresh));
        }
        Ok(None)
    }

    async fn screencast_command(&self, method: &str, params: Value, session_id: Option<&str>) {
        screencast_command(&self.0, method, params, session_id).await;
    }

    /// Answer the pending dialog and return it: the one answered at dispatch, which a page can have replaced since the
    /// run last observed it.
    pub async fn handle_dialog(&self, accept: bool, prompt_text: Option<&str>) -> Result<Dialog, BrowserError> {
        let pending = {
            let state = self.0.state.lock().unwrap();
            state.pending_dialog()
        };
        // Python's `next(...)` raises when nothing is pending; a dispatch for a dialog that is gone fails the same way.
        let Some((session_id, dialog)) = pending else {
            return Err(BrowserError::failed(
                "Page.handleJavaScriptDialog/StopIteration",
                "Page.handleJavaScriptDialog failed (StopIteration)",
            ));
        };
        let mut params = json!({"accept": accept});
        if let Some(text) = prompt_text {
            params["promptText"] = text.into();
        }
        self.send("Page.handleJavaScriptDialog", params, Some(&session_id)).await?;
        self.0.state.lock().unwrap().dialogs.remove(&session_id);
        Ok(dialog)
    }
}

impl State {
    fn download_under_way(&self) -> bool {
        !(self.paused.is_empty() && self.downloads_begun.is_empty())
    }

    fn active_session_id(&self) -> Result<String, BrowserError> {
        self.tabs
            .iter()
            .find(|t| t.target_id == self.active_target_id)
            .map(|t| t.session_id.clone())
            .ok_or_else(|| BrowserError::Unavailable("active browser tab closed; no owned tab remains".into()))
    }

    /// The tab a run is on once its active tab closes: the opener, else the tab it was on last.
    ///
    /// An OAuth popup closes itself once it has signed the run in, and handing over to the first tab put the run back
    /// on a page it had left several tabs ago instead of the one waiting for the sign-in to finish.
    fn successor(&self, closed: Option<&TabState>) -> String {
        if let Some(opener) = closed.and_then(|t| t.opener_id.as_deref())
            && self.has_tab(opener)
        {
            return opener.to_owned();
        }
        let recent = self.activated.iter().rev().find(|t| self.has_tab(t));
        recent.or_else(|| self.tabs.first().map(|t| &t.target_id)).cloned().unwrap_or_default()
    }

    fn record_frame(&mut self, document: FrameDocument) {
        let process = document.process.clone();
        match self.frame_documents.iter_mut().find(|d| d.process == process && d.frame == document.frame) {
            Some(known) => *known = document,
            None => self.frame_documents.push(document),
        }
        self.place_local_frames(&process);
    }

    fn forget_frame(&mut self, process: &str, frame: &str) {
        self.frame_documents.retain(|d| d.process != process || d.frame != frame);
        self.place_local_frames(process);
    }

    /// The session that reads the document of `frame` in `process`: its own, its nearest ancestor's, or the process's.
    /// `None` inside a frame outside the run's sites, which no session reads or presses into.
    pub(crate) fn unit_of(&self, process: &str, frame: &str) -> Option<String> {
        let mut frame = Some(frame);
        let mut seen = HashSet::new();
        while let Some(at) = frame.filter(|at| seen.insert(*at)) {
            if let Some((_, sid)) = self.frame_sessions.iter().find(|(id, sid)| id == at && process_of(sid) == process)
            {
                return Some(sid.clone());
            }
            if self.sealed_frames.contains(&(process.to_owned(), at.to_owned())) {
                return None;
            }
            let document = self.frame_documents.iter().find(|d| d.process == process && d.frame == at);
            frame = document.and_then(|d| d.parent.as_deref());
        }
        Some(process.to_owned())
    }

    /// Forget the frames inside `frame`: its new document has its own, and Chrome reports nothing of the old ones when
    /// the navigation moved it to another process.
    fn drop_descendants(&mut self, process: &str, frame: &str) {
        let mut parents = vec![frame.to_owned()];
        while let Some(parent) = parents.pop() {
            self.frame_documents.retain(|d| {
                let child = d.process == process && d.parent.as_ref() == Some(&parent);
                if child {
                    parents.push(d.frame.clone());
                }
                !child
            });
        }
    }

    /// Give each frame of `process` that its parent document's scripts cannot read a session of its own, and take back
    /// those of frames that are gone. The sessions are returned as added.
    fn place_local_frames(&mut self, process: &str) -> Vec<String> {
        let mut children: HashMap<&str, Vec<&FrameDocument>> = HashMap::new();
        let documents: Vec<&FrameDocument> = self.frame_documents.iter().filter(|d| d.process == process).collect();
        let known: HashSet<&str> = documents.iter().map(|d| d.frame.as_str()).collect();
        let mut walk: Vec<(&FrameDocument, Option<&str>, String)> = Vec::new();
        for document in &documents {
            match document.parent.as_deref().filter(|parent| known.contains(parent)) {
                Some(parent) => children.entry(parent).or_default().push(document),
                None => walk.push((document, document.origin.as_deref(), process.to_owned())),
            }
        }
        // Each frame with its document's origin and the session that reads it.
        let mut local = Vec::new();
        let mut sealed = Vec::new();
        while let Some((parent, origin, session)) = walk.pop() {
            for &child in children.get(parent.frame.as_str()).into_iter().flatten() {
                match child.origin.as_deref().filter(|own| Some(*own) != origin) {
                    Some(own) if !self.capabilities.hides_frame_geometry => {
                        // Both the address and the origin: a blob document keeps the origin of the page that made it.
                        let granted = |grant: &OriginGrant| grant.allows(own) && grant.allows(&child.url);
                        if !self.grant.as_ref().is_none_or(granted) {
                            sealed.push((process.to_owned(), child.frame.clone()));
                            walk.push((child, Some(own), session.clone()));
                            continue;
                        }
                        let key = format!("{process}{LOCAL_FRAME}{}", child.frame);
                        local.push((child.frame.clone(), key.clone(), session.clone(), own.to_owned()));
                        walk.push((child, Some(own), key));
                    }
                    Some(own) => walk.push((child, Some(own), session.clone())),
                    None => walk.push((child, origin, session.clone())),
                }
            }
        }
        // A frame of this process that is no longer placed: gone, or moved to a process of its own.
        let gone = |sid: &str| {
            matches!(split_frame(sid), (of, Some(_)) if of == process) && !local.iter().any(|(_, key, ..)| key == sid)
        };
        self.sealed_frames.retain(|(of, _)| of != process);
        self.sealed_frames.extend(sealed);
        self.frame_parents.retain(|session, _| !gone(session));
        self.frame_sessions.retain(|(_, sid)| !gone(sid));
        let mut added = Vec::new();
        for (frame, key, parent, origin) in local {
            // A frame that has left for a process of its own is read in the session that reports it.
            if self.frame_sessions.iter().any(|(known, sid)| *known == frame && split_frame(sid).1.is_none()) {
                continue;
            }
            self.frame_origins.insert(frame.clone(), origin);
            self.frame_parents.insert(key.clone(), parent);
            if !self.frame_sessions.iter().any(|(_, sid)| *sid == key) {
                self.frame_sessions.push((frame, key.clone()));
                added.push(key);
            }
        }
        // A frame with a process of its own sits in whichever session reads the document holding its element.
        let owned: Vec<(String, String)> = self
            .frame_owners
            .iter()
            .filter(|(_, (of, _))| of == process)
            .map(|(child, (_, frame))| {
                (child.clone(), self.unit_of(process, frame).unwrap_or_else(|| process.to_owned()))
            })
            .collect();
        self.frame_parents.extend(owned);
        added
    }

    fn root_session(&self, session_id: &str) -> String {
        let mut session_id = session_id.to_owned();
        let mut seen = HashSet::new();
        while let Some(parent) = self.frame_parents.get(&session_id) {
            if !seen.insert(session_id.clone()) {
                break;
            }
            session_id.clone_from(parent);
        }
        session_id
    }

    fn frame_sessions_of_active(&self) -> Vec<(String, String)> {
        let Ok(active) = self.active_session_id() else { return vec![] };
        self.frame_sessions.iter().filter(|(_, sid)| self.root_session(sid) == active).cloned().collect()
    }

    /// Whether a look leaves `frame` unread: an ad, or one that shows nothing.
    fn unread_frame(&self, frame: &str) -> bool {
        self.ad_frames.contains(frame) || self.unshown_frames.contains(frame)
    }

    /// The active tab's child frames a look reads: none that is, or is inside, a frame it leaves unread.
    fn read_frame_sessions(&self) -> Vec<(String, String)> {
        let mut frames = self.frame_sessions_of_active();
        let unread: HashSet<&String> = self
            .frame_sessions
            .iter()
            .filter(|(frame, _)| self.unread_frame(frame))
            .map(|(_, session)| session)
            .collect();
        frames.retain(|(_, session)| {
            let mut session = Some(session);
            let mut seen = HashSet::new();
            while let Some(at) = session.filter(|at| seen.insert(*at)) {
                if unread.contains(at) {
                    return false;
                }
                session = self.frame_parents.get(at);
            }
            true
        });
        frames
    }

    /// The sessions of the active tab a look reads, its own included.
    fn read_sessions(&self) -> HashSet<String> {
        let mut sessions: HashSet<String> = self.read_frame_sessions().into_iter().map(|(_, sid)| sid).collect();
        sessions.extend(self.active_session_id().ok());
        sessions
    }

    /// The loads under way in frames a look reads, by (session, frame id).
    fn loading_read_frames(&self) -> impl Iterator<Item = (&(String, String), &Instant)> {
        let sessions = self.read_sessions();
        self.frames_loading
            .iter()
            .filter(move |((session, frame), _)| sessions.contains(session) && !self.unread_frame(frame))
    }

    fn pending_dialog(&self) -> Option<(String, Dialog)> {
        let active = self.active_session_id().ok()?;
        std::iter::once(active)
            .chain(self.frame_sessions_of_active().into_iter().map(|(_, sid)| sid))
            .find_map(|sid| self.dialogs.get(&sid).map(|d| (sid.clone(), d.clone())))
    }

    fn set_tab_info(&mut self, target_id: &str, url: &str, title: &str) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.target_id == target_id) {
            tab.url = url.to_owned();
            tab.title = title.to_owned();
        }
    }

    fn has_tab(&self, target_id: &str) -> bool {
        self.tabs.iter().any(|t| t.target_id == target_id)
    }

    /// Add `tab`: a known tab keeps its place.
    fn insert_tab(&mut self, tab: TabState) {
        match self.tabs.iter_mut().find(|t| t.target_id == tab.target_id) {
            Some(existing) => *existing = tab,
            None => self.tabs.push(tab),
        }
    }
}

impl Shared {
    fn session(self: &Arc<Self>) -> BrowserSession {
        BrowserSession(self.clone())
    }

    pub(crate) fn spawn(
        self: &Arc<Self>,
        state: &mut State,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<()> {
        if state.closing {
            return None;
        }
        state.background.retain(|task| !task.is_finished());
        state.background.push(tokio::spawn(work));
        Some(())
    }

    fn set_active_target(self: &Arc<Self>, target_id: &str) {
        let mut state = self.state.lock().unwrap();
        state.active_target_id = target_id.to_owned();
        if !target_id.is_empty() {
            state.activated.retain(|t| t != target_id);
            state.activated.push(target_id.to_owned());
        }
        if let Some(frame) = state.pending_frame.take() {
            self.ack(&mut state, frame);
        }
        if self.on_frame.is_some() {
            let shared = self.clone();
            self.spawn(&mut state, async move { update_screencast(&shared).await });
        }
    }

    /// A navigation of `params`' frame has arrived, or stopped without a document.
    fn landed(&self, params: &Value, session: Option<&str>) {
        let Some(session) = session else { return };
        let key = (session.to_owned(), str_of(&params["frameId"]));
        let mut state = self.state.lock().unwrap();
        let top = state.navigating.remove(&key).is_some();
        if state.frames_loading.remove(&key).is_some() || top {
            self.changed(&mut state, key, "a frame's document arrived");
        }
    }

    /// Wake lifecycle waits for something that can change what a read of the frame, (session, frame id), finds.
    fn changed(&self, state: &mut State, frame: (String, String), what: &str) {
        let mut mark = 0;
        self.lifecycle.send_modify(|generation| {
            *generation += 1;
            mark = *generation;
        });
        state.changes.insert(frame, Change { mark, what: what.to_owned() });
    }

    pub(crate) fn on_event(self: &Arc<Self>, event: &Event) {
        let params = &event.params;
        let session = event.session.as_deref();
        match event.method.as_str() {
            "Runtime.executionContextCreated" => {
                let context = &params["context"];
                if let Some(session) = session
                    && context["name"] == READ_WORLD
                {
                    let world = ReadWorld {
                        id: context["id"].as_i64().unwrap_or_default(),
                        unique: str_of(&context["uniqueId"]),
                    };
                    let frame = str_of(&context["auxData"]["frameId"]);
                    self.state.lock().unwrap().read_worlds.entry(session.to_owned()).or_default().insert(frame, world);
                }
                if let Some(session) = session
                    && context["auxData"]["isDefault"] == true
                {
                    let id = context["id"].as_i64().unwrap_or_default();
                    let world = (str_of(&context["uniqueId"]), str_of(&context["auxData"]["frameId"]));
                    self.state.lock().unwrap().main_worlds.entry(session.to_owned()).or_default().insert(id, world);
                    self.worlds_changed.send_modify(|n| *n += 1);
                }
            }
            "Runtime.executionContextDestroyed" => {
                let id = params["executionContextId"].as_i64().unwrap_or_default();
                if let Some(session) = session
                    && let Some(worlds) = self.state.lock().unwrap().read_worlds.get_mut(session)
                {
                    worlds.retain(|_, world| world.id != id);
                }
                if let Some(session) = session
                    && let Some(worlds) = self.state.lock().unwrap().main_worlds.get_mut(session)
                {
                    worlds.remove(&id);
                    self.worlds_changed.send_modify(|n| *n += 1);
                }
            }
            "Runtime.executionContextsCleared" => {
                if let Some(session) = session {
                    let mut state = self.state.lock().unwrap();
                    state.read_worlds.remove(session);
                    state.main_worlds.remove(session);
                    drop(state);
                    self.worlds_changed.send_modify(|n| *n += 1);
                }
            }
            "Page.windowOpen" => self.state.lock().unwrap().window_opens += 1,
            "Page.frameAttached" => {
                let frame = str_of(&params["frameId"]);
                let mut state = self.state.lock().unwrap();
                // A frame that never navigates, a blank one holding others, is still the parent of those.
                if let Some(session) = session {
                    state.record_frame(FrameDocument {
                        process: session.to_owned(),
                        frame: frame.clone(),
                        parent: params["parentFrameId"].as_str().map(str::to_owned),
                        origin: None,
                        url: String::new(),
                    });
                }
                state.subframes.insert(frame);
            }
            "Page.frameNavigated" => {
                // A tab's new document is not the one its solver worked on, so a solve given up on there never
                // speaks for it.
                if params["frame"]["parentId"].is_null()
                    && let Some(session) = session
                {
                    let mut state = self.state.lock().unwrap();
                    if let Some(target) =
                        state.tabs.iter().find(|tab| tab.session_id == session).map(|tab| tab.target_id.clone())
                    {
                        state.captcha_solves.remove(&target);
                    }
                }
                self.tag_ad_frame(&params["frame"]);
                if let Some(session) = session {
                    let mut state = self.state.lock().unwrap();
                    let document = frame_document(session, &params["frame"]);
                    state.drop_descendants(session, &document.frame);
                    state.record_frame(document);
                }
                // Only a top frame's commit replaces the document a tab's observation reads; a frame inside it does not.
                if let Some(session) = session
                    && params["frame"]["parentId"].is_null()
                {
                    let mut state = self.state.lock().unwrap();
                    *state.documents.entry(session.to_owned()).or_default() += 1;
                    // A download saves no document, so a commit means one begun here and never started (a sandboxed
                    // frame without `allow-downloads`) is not coming, and later waits must not count on it.
                    state.downloads_begun.retain(|(sid, _)| sid != session);
                    state.input_addresses.retain(|(sid, _), _| sid != session);
                    // Chrome commits its own error page, at an address of its own, for a response it will not show,
                    // such as an error status with no body; the frame names the address that answered.
                    match params["frame"]["unreachableUrl"].as_str().filter(|url| !url.is_empty()) {
                        Some(unreachable) => {
                            let shown = str_of(&params["frame"]["url"]);
                            state.error_pages.insert(session.to_owned(), (shown, unreachable.to_owned()));
                        }
                        None => {
                            state.error_pages.remove(session);
                        }
                    }
                }
            }
            "Page.frameRequestedNavigation" | "Page.frameStartedLoading" => {
                if let Some(session) = session {
                    let frame = str_of(&params["frameId"]);
                    let mut state = self.state.lock().unwrap();
                    if let Some(origin) = params["url"].as_str().and_then(origin_of) {
                        state.frame_origins.insert(frame.clone(), origin);
                    }
                    let key = (session.to_owned(), frame);
                    // A load keeps the start it was first seen at until it lands: a navigation's request and its start,
                    // or a later navigation that replaces it unfinished, are not new time to wait.
                    let loads = if state.subframes.contains(&key.1) {
                        &mut state.frames_loading
                    } else {
                        &mut state.navigating
                    };
                    loads.entry(key).or_insert_with(Instant::now);
                }
            }
            // A frame removed before it loaded, or handed to a process of its own, whose session then reports it.
            "Page.frameStoppedLoading" | "Page.navigatedWithinDocument" => self.landed(params, session),
            "Page.frameDetached" => {
                self.landed(params, session);
                // A frame that is gone has nothing left to read; what its removal did to its parent is the parent's.
                if let Some(session) = session {
                    let key = (session.to_owned(), str_of(&params["frameId"]));
                    let mut state = self.state.lock().unwrap();
                    state.forget_frame(session, &key.1);
                    state.changes.remove(&key);
                }
            }
            // A frame reported a lifecycle transition (init, DOMContentLoaded, load, networkIdle...).
            "Page.lifecycleEvent" => {
                if params["name"] == "DOMContentLoaded" {
                    self.landed(params, session);
                }
                // The rest report a document painted or gone quiet, which changes nothing on it.
                let name = params["name"].as_str().unwrap_or_default();
                match session {
                    Some(session) if matches!(name, "init" | "commit" | "DOMContentLoaded" | "load") => {
                        let frame = (session.to_owned(), str_of(&params["frameId"]));
                        self.changed(&mut self.state.lock().unwrap(), frame, name);
                    }
                    _ => self.lifecycle.send_modify(|generation| *generation += 1),
                }
            }
            // The scripts a page loads as it goes: a menu's bundle arrives after its click. Fetch and XHR are counted in
            // the page, which alone can tell the ones an input caused.
            // An ad's request, as Chrome's ad tagging reports it, brings only the ad, which is not the page's content.
            "Network.requestWillBeSent"
                if matches!(params["type"].as_str(), Some("Fetch" | "XHR" | "Script"))
                    && params["request"]["isAdRelated"] != true =>
            {
                if let Some(session) = session {
                    let mut state = self.state.lock().unwrap();
                    let key = (session.to_owned(), str_of(&params["requestId"]));
                    // A redirect sends this again under the same id: the request keeps the age it started with.
                    if !state.requests_open.contains_key(&key) {
                        state.requests_started += 1;
                        let origin = params["request"]["url"].as_str().and_then(origin_of).unwrap_or_default();
                        let request = OpenRequest {
                            started: state.requests_started,
                            frame: str_of(&params["frameId"]),
                            what: format!("{} {origin}", str_of(&params["type"])),
                        };
                        state.requests_open.insert(key, request);
                    }
                }
            }
            // Chrome reports a body nobody reads as finished only when the page drops it, which may be never: a page
            // that posts and ignores the reply. The bytes arriving are the same news, so a declared length ends it too.
            "Network.responseReceived"
            | "Network.dataReceived"
            | "Network.loadingFinished"
            | "Network.loadingFailed" => {
                if let Some(session) = session {
                    let key = (session.to_owned(), str_of(&params["requestId"]));
                    let mut state = self.state.lock().unwrap();
                    let finished = match event.method.as_str() {
                        "Network.responseReceived" => match declared_length(&params["response"]["headers"]) {
                            Some(length) if state.requests_open.contains_key(&key) => {
                                state.request_bytes_due.insert(key.clone(), length);
                                length <= 0
                            }
                            _ => false,
                        },
                        "Network.dataReceived" => state.request_bytes_due.get_mut(&key).is_some_and(|due| {
                            *due -= params["encodedDataLength"].as_i64().unwrap_or(0);
                            *due <= 0
                        }),
                        _ => true,
                    };
                    if finished {
                        state.request_bytes_due.remove(&key);
                        if let Some(request) = state.requests_open.remove(&key) {
                            // Wakes a settle waiting on lifecycle events to look at the page again.
                            let what = format!("{} finished", request.what);
                            self.changed(&mut state, (session.to_owned(), request.frame), &what);
                        }
                    }
                }
            }
            // Browser Use Cloud's solver reports each CAPTCHA it takes on, on the browser's own connection: browser-use
            // waits on the same two events (browser_use/repl/captcha.py). A solved one is dropped, and the page it
            // cleared moves on.
            "BrowserUse.captchaSolverStarted" | "BrowserUse.captchaSolverFinished" => {
                let target = str_of(&params["targetId"]);
                let started = event.method == "BrowserUse.captchaSolverStarted";
                {
                    let mut state = self.state.lock().unwrap();
                    if started || params["success"] != true {
                        let solve = CaptchaSolve {
                            url: str_of(&params["url"]),
                            vendor: str_of(&params["vendor"]),
                            working: started,
                        };
                        state.captcha_solves.insert(target, solve);
                    } else {
                        state.captcha_solves.remove(&target);
                    }
                }
                // Wakes a wait on the page to look at the solve again.
                self.lifecycle.send_modify(|generation| *generation += 1);
            }
            "Target.attachedToTarget" => self.on_attached(params, session),
            "Target.detachedFromTarget" => {
                let child = str_of(&params["sessionId"]);
                let mut state = self.state.lock().unwrap();
                state.prepared_sessions.remove(&child);
                // The frames its process held go with it.
                state.frame_documents.retain(|d| d.process != child);
                let parent = state.frame_owners.remove(&child).map(|(process, _)| process);
                state.place_local_frames(&child);
                state.frame_parents.remove(&child);
                state.frame_sessions.retain(|(_, sid)| *sid != child);
                // A frame that came back into its parent's process is read through it again.
                if let Some(parent) = parent {
                    state.place_local_frames(&parent);
                }
                // A target that went away answers nothing more.
                state.requests_open.retain(|(sid, _), _| *sid != child);
                state.request_bytes_due.retain(|(sid, _), _| *sid != child);
                state.documents.remove(&child);
                state.main_worlds.remove(&child);
                state.read_worlds.remove(&child);
                state.root_frames.remove(&child);
                state.error_pages.remove(&child);
                state.navigating.retain(|(sid, _), _| *sid != child);
                state.frames_loading.retain(|(sid, _), _| *sid != child);
                state.changes.retain(|(sid, _), _| *sid != child);
                state.clicked.retain(|sid, _| process_of(sid) != child);
                state.downloads_begun.retain(|(sid, _)| *sid != child);
                state.input_addresses.retain(|(sid, _), _| *sid != child);
            }
            "Target.targetInfoChanged" => {
                let info = &params["targetInfo"];
                let target_id = str_of(&info["targetId"]);
                let mut state = self.state.lock().unwrap();
                if state.has_tab(&target_id) {
                    state.set_tab_info(
                        &target_id,
                        info["url"].as_str().unwrap_or_default(),
                        info["title"].as_str().unwrap_or_default(),
                    );
                }
            }
            "Target.targetDestroyed" => {
                let target_id = str_of(&params["targetId"]);
                let next = {
                    let mut state = self.state.lock().unwrap();
                    let closed =
                        state.tabs.iter().position(|t| t.target_id == target_id).map(|at| state.tabs.remove(at));
                    state.keepers.remove(&target_id);
                    state.owned.remove(&target_id);
                    state.captcha_solves.remove(&target_id);
                    state.activated.retain(|t| *t != target_id);
                    (target_id == state.active_target_id).then(|| state.successor(closed.as_ref()))
                };
                self.popup_signal.send_modify(|n| *n += 1);
                if let Some(next) = next {
                    self.set_active_target(&next);
                }
            }
            "Page.javascriptDialogOpening" => {
                let Some(session) = session else { return };
                let dialog = Dialog {
                    kind: str_of(&params["type"]),
                    message: str_of(&params["message"]),
                    default_prompt: params["defaultPrompt"].as_str().map(Into::into),
                };
                {
                    let mut state = self.state.lock().unwrap();
                    state.dialogs.insert(session.to_owned(), dialog);
                    state.dialog_urls.insert(session.to_owned(), str_of(&params["url"]));
                }
                self.dialog_opened.send_modify(|n| *n += 1);
            }
            // With the chooser intercepted, Chrome no longer holds its input: one a button made in script and never put
            // on the page is held only by its own handlers and is collected at the page's next collection. The page's
            // registry takes it now, tied to the control whose click opened it, so an observation can offer that control
            // as the upload, as a label is offered for its input.
            "Page.fileChooserOpened" => {
                let (Some(session), Some(input)) = (session, params["backendNodeId"].as_i64()) else { return };
                let mut state = self.state.lock().unwrap();
                // The click was noted under the session that reads the input's frame.
                let Some(session) = state.unit_of(session, &str_of(&params["frameId"])) else { return };
                let Some(&opener) = state.clicked.get(&session) else { return };
                let shared = self.clone();
                let pin = ChooserPin::new(self);
                self.spawn(&mut state, async move {
                    let _pin = pin;
                    pin_chooser(&shared, &session, input, opener).await;
                });
            }
            "Runtime.bindingCalled" if params["name"] == INPUT_NAVIGATION_BINDING => {
                let mut state = self.state.lock().unwrap();
                state.input_navigations += 1;
                let payload = str_of(&params["payload"]);
                let saves = payload.strip_prefix('D');
                if let Some(session) = session
                    && let Some(address) = saves.or_else(|| payload.strip_prefix('N'))
                {
                    let by = state.input_navigations;
                    state.input_addresses.insert((session.to_owned(), address.to_owned()), by);
                    if saves.is_some() {
                        state.downloads_begun.insert((session.to_owned(), address.to_owned()));
                    }
                }
            }
            "Runtime.bindingCalled" if params["name"] == INPUT_PRESS_BINDING && params["payload"] == "click" => {
                self.input_clicks.send_modify(|n| *n += 1);
            }
            "Runtime.bindingCalled" if params["name"] == INPUT_PRESS_BINDING => {
                self.input_presses.send_modify(|n| *n += 1);
            }
            "Page.javascriptDialogClosed" => {
                // Navigation can dismiss a dialog without going through handle_dialog.
                if let Some(session) = session {
                    let mut state = self.state.lock().unwrap();
                    state.dialogs.remove(session);
                    state.dialog_urls.remove(session);
                }
            }
            "Page.screencastFrame" => self.on_screencast_frame(event),
            "Fetch.requestPaused" => self.on_request_paused(params, session),
            "Page.downloadWillBegin" => self.on_download_begin(params, session),
            _ => {}
        }
    }

    /// Record the frames of a `Page.getFrameTree`, keeping what an event has said of one since it was asked, and return
    /// the sessions given to frames by this.
    fn record_frame_tree(&self, process: &str, tree: &Value) -> Vec<String> {
        let mut nodes = vec![tree];
        let mut frames = Vec::new();
        while let Some(node) = nodes.pop() {
            frames.push(&node["frame"]);
            nodes.extend(node["childFrames"].as_array().into_iter().flatten().rev());
        }
        // A frame an event already reported is newer than this answer.
        let unknown: Vec<&Value> = {
            let mut state = self.state.lock().unwrap();
            state.root_frames.insert(process.to_owned(), str_of(&tree["frame"]["id"]));
            frames
                .into_iter()
                .filter(|frame| {
                    let id = str_of(&frame["id"]);
                    !state.frame_documents.iter().any(|d| d.process == process && d.frame == id)
                })
                .collect()
        };
        // Chrome tagged a frame an ad when it was created: its navigation can come before this session reports events.
        for frame in &unknown {
            self.tag_ad_frame(frame);
        }
        let mut state = self.state.lock().unwrap();
        for frame in unknown {
            if frame["parentId"].is_string() {
                state.subframes.insert(str_of(&frame["id"]));
            }
            state.frame_documents.push(frame_document(process, frame));
        }
        state.place_local_frames(process)
    }

    /// Record whether Chrome's ad tagging marks `frame` (a CDP `Page.Frame`) as an ad or as a frame inside one.
    fn tag_ad_frame(&self, frame: &Value) {
        let id = str_of(&frame["id"]);
        let ad = matches!(frame["adFrameStatus"]["adFrameType"].as_str(), Some("root" | "child"));
        let mut state = self.state.lock().unwrap();
        if ad {
            state.ad_frames.insert(id);
        } else {
            state.ad_frames.remove(&id);
        }
    }

    fn on_attached(self: &Arc<Self>, params: &Value, session: Option<&str>) {
        let info = &params["targetInfo"];
        let child = str_of(&params["sessionId"]);
        let paused = params["waitingForDebugger"] == true;
        let mut state = self.state.lock().unwrap();
        match session {
            None => {
                if paused {
                    self.on_new_page(&mut state, info, &child);
                }
            }
            Some(parent) if info["type"] == "iframe" => {
                let target = str_of(&info["targetId"]);
                match state.frame_sessions.iter_mut().find(|(t, _)| *t == target) {
                    Some(entry) => entry.1 = child.clone(),
                    None => state.frame_sessions.push((target.clone(), child.clone())),
                }
                let unit = match info["parentFrameId"].as_str() {
                    Some(frame) => {
                        state.frame_owners.insert(child.clone(), (parent.to_owned(), frame.to_owned()));
                        state.unit_of(parent, frame).unwrap_or_else(|| parent.to_owned())
                    }
                    None => parent.to_owned(),
                };
                state.frame_parents.insert(child.clone(), unit);
                if let Some(origin) = info["url"].as_str().and_then(origin_of) {
                    state.frame_origins.insert(target.clone(), origin);
                }
                // The frame's document may load before its session reports lifecycle events, so once it does, the
                // document's own state says whether one is still to come.
                state.frames_loading.entry((child.clone(), target.clone())).or_insert_with(Instant::now);
                let session = self.session();
                self.spawn(&mut state, async move {
                    let prepared = session.prepare_session(&child, false, false).await.is_ok();
                    // The frame's document may have loaded before the watch's new-document script was registered in
                    // its session, and a press in it is reported only by that watch.
                    if prepared {
                        let _ = session.watch_input_now(&child).await;
                    }
                    let loading = prepared
                        && session
                            .send(
                                "Runtime.evaluate",
                                json!({"expression": "document.readyState", "returnByValue": true}),
                                Some(&child),
                            )
                            .await
                            .is_ok_and(|out| out["result"]["value"] == "loading");
                    if !loading {
                        session.0.landed(&json!({"frameId": target}), Some(&child));
                    }
                });
            }
            Some(_) if info["type"] == "page" && paused => self.on_new_page(&mut state, info, &child),
            Some(_) if paused => {
                // A worker has no document to capture or scope.
                let session = self.session();
                self.spawn(&mut state, async move {
                    let _ = session.send("Runtime.runIfWaitingForDebugger", json!({}), Some(&child)).await;
                });
            }
            Some(_) => {}
        }
    }

    /// A page that opened since the run asked for them paused. Sessions this run attached itself, and windows
    /// open before it asked, arrive with nothing to wait on and are left as they are.
    fn on_new_page(self: &Arc<Self>, state: &mut State, info: &Value, child: &str) {
        match self.popup_opener(state, info) {
            Some(opener) => self.begin_popup(state, &str_of(&info["targetId"]), &opener, Some(child.to_owned())),
            None => {
                // Not the run's page, as a tab a person opened beside an attached window: let it start, and let go.
                let session = self.session();
                let child = child.to_owned();
                self.spawn(state, async move {
                    if session.send("Runtime.runIfWaitingForDebugger", json!({}), Some(&child)).await.is_ok() {
                        let _ = session.send("Target.detachFromTarget", json!({"sessionId": child}), None).await;
                    }
                });
            }
        }
    }

    /// The tab a new page belongs to, when the run adopts it.
    fn popup_opener(&self, state: &State, info: &Value) -> Option<String> {
        let opener_id = info["openerId"].as_str().filter(|o| !o.is_empty());
        if state.closing || info["type"] != "page" {
            return None;
        }
        if let Some(opener) = opener_id
            && state.owned.contains(opener)
        {
            return Some(opener.to_owned());
        }
        // An attached window is not owned, so neither are its popups: they stay open with it. An Electron app's main
        // process opens windows with no opener, which count as the active window's. A browser opens one too for every
        // tab its user opens, so they are adopted only when a target was matched.
        let target_id = str_of(&info["targetId"]);
        if self.connection.attach
            && !state.has_tab(&target_id)
            && !state.open_before.contains(&target_id)
            && (opener_id.is_some_and(|o| state.has_tab(o))
                || (opener_id.is_none() && self.connection.target_match.is_some()))
        {
            return Some(opener_id.map_or_else(|| state.active_target_id.clone(), str::to_owned));
        }
        None
    }

    pub(crate) fn begin_popup(
        self: &Arc<Self>,
        state: &mut State,
        target_id: &str,
        opener_id: &str,
        session: Option<String>,
    ) {
        if state.popups.iter().any(|p| p.target_id == target_id) {
            return;
        }
        if state.owned.contains(opener_id) {
            state.owned.insert(target_id.to_owned());
        }
        let adopted = watch::channel(None).0;
        state.popups.push(Popup { target_id: target_id.to_owned(), opener_id: opener_id.to_owned(), adopted });
        self.popup_signal.send_modify(|n| *n += 1);
        let shared = self.clone();
        let (target_id, opener_id) = (target_id.to_owned(), opener_id.to_owned());
        let spawned = self.spawn(state, async move { adopt_popup(&shared, &target_id, &opener_id, session).await });
        if spawned.is_none()
            && let Some(popup) = state.popups.last()
        {
            popup.adopted.send_replace(Some(false));
        }
    }

    fn on_screencast_frame(self: &Arc<Self>, event: &Event) {
        let mut state = self.state.lock().unwrap();
        let tap = state.frame_tap.clone();
        // A background run casts without a frame handler too, and a frame nobody acks stalls the cast that sent it.
        if self.on_frame.is_some() || !self.connection.foreground || tap.is_some() {
            let frame = Frame {
                data: str_of(&event.params["data"]),
                ack_id: event.params["sessionId"].clone(),
                session_id: event.session.clone(),
            };
            let active = state.active_session_id().ok();
            if self.on_frame.is_none() || state.closing || active.is_none() || frame.session_id != active {
                self.ack(&mut state, frame);
            } else {
                // Chrome sends the next frame only once this one is acked, so acking after delivery paces the cast to
                // what the consumer can take, with no fixed rate. Latest wins: a frame superseded while one is being
                // delivered is acked unseen rather than dropped unacked, because an unacked frame stalls the cast.
                if let Some(previous) = state.pending_frame.replace(frame) {
                    self.ack(&mut state, previous);
                }
                if !state.frame_scheduled {
                    state.frame_scheduled = true;
                    let shared = self.clone();
                    state.delivery = Some(tokio::spawn(async move { deliver_frames(&shared).await }));
                }
            }
        }
        drop(state);
        if let Some(tap) = tap {
            tap(event);
        }
    }

    fn ack(self: &Arc<Self>, state: &mut State, frame: Frame) {
        let shared = self.clone();
        self.spawn(state, async move {
            let params = json!({"sessionId": frame.ack_id});
            screencast_command(&shared, "Page.screencastFrameAck", params, frame.session_id.as_deref()).await;
        });
    }

    /// A download Chrome saves itself, which `handle_paused` did not read: a `blob:` or `data:` address has no
    /// network response for `Fetch` to pause (measured on Chrome for Testing 1255, through plain DevTools and through
    /// the extension's `chrome.debugger`: only this event announces it), and a `download` attribute makes a download
    /// of a response whose headers mark no file, which `Fetch` lets through as a page. Either is read back from the
    /// frame that made it. A response `handle_paused` already read is announced too and is skipped.
    fn on_download_begin(self: &Arc<Self>, params: &Value, session: Option<&str>) {
        let Some(session) = session else { return };
        let url = str_of(&params["url"]);
        let frame = str_of(&params["frameId"]);
        let mut state = self.state.lock().unwrap();
        let address = (session.to_owned(), without_fragment(&url));
        state.downloads_begun.remove(&address);
        if state.fetched_files.remove(&(session.to_owned(), frame.clone(), url.clone())) {
            return;
        }
        let key = (str_of(&params["guid"]), session.to_owned());
        let suggested = str_of(&params["suggestedFilename"]);
        let name = if suggested.is_empty() { "download".to_owned() } else { safe_filename(&suggested) };
        let by = state.input_addresses.remove(&address);
        let shared = self.clone();
        state.paused.insert(key.clone());
        let marker = key.clone();
        let spawned = self.spawn(&mut state, async move {
            if capture_local_download(&shared, &key.1, &frame, &url, &name, by).await.is_err() {
                browser_warning(
                    &shared,
                    BrowserWarningOperation::DownloadCapture,
                    BrowserWarningFailure::CaptureFailed,
                    None,
                    || warn("Download capture failed"),
                );
                refuse_download(&shared, name, Refusal::Failed, by);
            }
            shared.state.lock().unwrap().paused.remove(&key);
            // Wakes `download_settled`.
            shared.lifecycle.send_modify(|generation| *generation += 1);
        });
        // A closing session drops the task, so nothing would clear the marker and `download_settled` would wait its
        // whole timeout for a capture that is not coming.
        if spawned.is_none() {
            state.paused.remove(&marker);
        }
    }

    fn on_request_paused(self: &Arc<Self>, params: &Value, session: Option<&str>) {
        let Some(session) = session else { return };
        let request_id = str_of(&params["requestId"]);
        let mut state = self.state.lock().unwrap();
        let shared = self.clone();
        // A response-stage pause carries a status or an error; a request-stage one is before anything is sent.
        if let Some(grant) = &self.grant
            && params.get("responseStatusCode").is_none()
            && params.get("responseErrorReason").is_none()
        {
            let session = session.to_owned();
            let url = str_of(&params["request"]["url"]);
            if !grant.allows(&url) {
                // Counted here, not in the task, so a navigation that returns next sees it. ERR_ABORTED rather than a
                // block page, which would commit a document that names the address it refused. A download it refuses
                // never starts.
                state.denials += 1;
                state.downloads_begun.remove(&(session.clone(), without_fragment(&url)));
                self.spawn(&mut state, async move {
                    let params = json!({"requestId": request_id, "errorReason": "Aborted"});
                    let _ = shared.session().send("Fetch.failRequest", params, Some(&session)).await;
                });
                return;
            }
            self.spawn(&mut state, async move {
                let _ = shared
                    .session()
                    .send("Fetch.continueRequest", json!({"requestId": request_id}), Some(&session))
                    .await;
            });
            return;
        }
        state.paused.insert((request_id, session.to_owned()));
        let params = params.clone();
        let session = session.to_owned();
        self.spawn(&mut state, async move { handle_paused(&shared, params, session).await });
    }
}

/// A chooser whose input the page's registry does not yet hold, counted while it lives.
struct ChooserPin(Arc<Shared>);

impl ChooserPin {
    fn new(shared: &Arc<Shared>) -> Self {
        shared.chooser_pins.send_modify(|n| *n += 1);
        Self(shared.clone())
    }
}

impl Drop for ChooserPin {
    fn drop(&mut self) {
        self.0.chooser_pins.send_modify(|n| *n -= 1);
    }
}

/// Hold the chooser's file input in the page's registry as the upload target of `opener`, the control clicked. An
/// input or page gone already is skipped: nothing to offer.
async fn pin_chooser(shared: &Arc<Shared>, session: &str, input: i64, opener: i64) {
    let session_id = Some(session);
    let browser = shared.session();
    let Ok(world) = browser.read_world(session).await else { return };
    let resolve = json!({"backendNodeId": input, "executionContextId": world.id});
    let Ok(resolved) = browser.send("DOM.resolveNode", resolve, session_id).await else {
        return;
    };
    let Some(object) = resolved["object"]["objectId"].as_str() else { return };
    let _ = browser
        .send(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object,
                "functionDeclaration": "function (opener) { const registry = window.__fastbrowse; \
                    const node = registry?.nodes.get(opener); \
                    if (node) registry.chooser = {input: this, opener: node, connected: this.isConnected}; }",
                "arguments": [{"value": opener}],
            }),
            session_id,
        )
        .await;
    let _ = browser.send("Runtime.releaseObject", json!({"objectId": object}), session_id).await;
}

pub(crate) async fn adopt_popup(shared: &Arc<Shared>, target_id: &str, opener_id: &str, session: Option<String>) {
    let mut session_id = session;
    let resumed = AtomicBool::new(false);
    // Settled however this ends: a session closing mid-adoption drops this future, and a
    // `follow_popup` waiting on the popup must still learn it never joined.
    let settle = AdoptionSettled { shared, target_id };
    let adopted = adopt(shared, target_id, opener_id, &mut session_id, &resumed).await;
    drop(settle);
    if let Err(error) = adopted
        && !resumed.load(Ordering::SeqCst)
    {
        release_popup(shared, target_id, opener_id, session_id.as_deref(), &error).await;
    }
}

async fn adopt(
    shared: &Arc<Shared>,
    target_id: &str,
    opener_id: &str,
    session: &mut Option<String>,
    resumed: &AtomicBool,
) -> Result<(), BrowserError> {
    let session_handle = shared.session();
    let session_id = match session {
        Some(session_id) => session_id.clone(),
        None => {
            let attach = session_handle
                .send("Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), None)
                .await?;
            session.insert(str_of(&attach["sessionId"])).clone()
        }
    };
    // Both run to the end, even when one fails: a paint keeper attached while setup failed would otherwise be left
    // attached without ever reaching `state.keepers`, where a failed adoption finds it.
    let (shown, prepared) = tokio::join!(
        session_handle.show(target_id, &session_id),
        session_handle.prepare_and_resume(&session_id, true, false, resumed)
    );
    shown?;
    prepared?;
    if shared.connection.attach {
        session_handle.run_document_scripts(&session_id).await;
    }
    shared.state.lock().unwrap().insert_tab(TabState {
        target_id: target_id.to_owned(),
        session_id,
        url: "about:blank".into(),
        title: String::new(),
        opener_id: Some(opener_id.to_owned()),
    });
    // The popup may already have navigated to its final URL before this task got scheduled (targetCreated ->
    // targetInfoChanged can both fire while attachToTarget above is awaited), so a targetInfoChanged event carrying
    // it can arrive and be dropped because the tab was not in the tabs yet. Fetch current info now rather than
    // relying on a future event.
    let info = session_handle.send("Target.getTargetInfo", json!({"targetId": target_id}), None).await?;
    let info = &info["targetInfo"];
    session_handle.set_tab_info(
        target_id,
        info["url"].as_str().unwrap_or_default(),
        info["title"].as_str().unwrap_or_default(),
    );
    Ok(())
}

/// Let go of a popup whose setup failed before it was resumed. Chrome holds a new window paused until the run resumes
/// it, and the opener's script waits in `window.open` until then, so a popup left paused froze the page that opened
/// it. One the run owns is closed, since its scope gate and capture may not be on; any other is resumed and detached,
/// as a page that is not the run's is. Its paint keeper goes too, so no cast outlives it.
async fn release_popup(
    shared: &Arc<Shared>,
    target_id: &str,
    opener_id: &str,
    session_id: Option<&str>,
    error: &BrowserError,
) {
    let session = shared.session();
    let (owned, keeper) = {
        let mut state = shared.state.lock().unwrap();
        // With one session per tab the keeper is the tab's own session, which is not the run's to detach.
        let own_session = state.capabilities.one_session_per_tab;
        (state.owned.contains(target_id), state.keepers.remove(target_id).filter(|_| !own_session))
    };
    if let Some(keeper) = keeper {
        let _ = session.send("Target.detachFromTarget", json!({"sessionId": keeper}), None).await;
    }
    // The error's message may carry page text, so only its kind is named.
    if owned {
        browser_warning(
            shared,
            BrowserWarningOperation::PopupSetupClose,
            browser_warning_failure(error.kind()),
            None,
            || warn(&format!("A new tab could not be set up and was closed ({})", error.kind())),
        );
        // A popup that shares its opener's renderer is paused on that renderer's thread, and closing the popup does
        // not end the pause: only a resume does, and Chrome takes one from any page on that thread. The popup's own
        // sessions end with it, so the opener's carries the resume, and only once the popup is gone: resumed any
        // earlier, `window.open` goes on to load its address outside the scope gate. One still open stays paused.
        let mut destroyed = shared.popup_signal.subscribe();
        let closed = session.send("Target.closeTarget", json!({"targetId": target_id}), None).await;
        if closed.is_err() {
            return;
        }
        // Not `wait_for`: its check runs under the signal's lock, and `begin_popup` bumps the signal under the state's.
        // Bounded, so a destruction Chrome never reports leaves the opener held, never the popup loading.
        let gone = timeout(secs(CDP_PAGE_SECONDS), async {
            while shared.state.lock().unwrap().owned.contains(target_id) {
                if destroyed.changed().await.is_err() {
                    return false;
                }
            }
            true
        });
        if !matches!(gone.await, Ok(true)) {
            return;
        }
        let opener = {
            let state = shared.state.lock().unwrap();
            state.tabs.iter().find(|t| t.target_id == opener_id).map(|t| t.session_id.clone())
        };
        if let Some(opener) = opener {
            let _ = session.send("Runtime.runIfWaitingForDebugger", json!({}), Some(&opener)).await;
        }
    } else if let Some(session_id) = session_id {
        browser_warning(
            shared,
            BrowserWarningOperation::PopupSetupRelease,
            browser_warning_failure(error.kind()),
            None,
            || warn(&format!("A new tab could not be set up and was let go ({})", error.kind())),
        );
        let _ = session.send("Runtime.runIfWaitingForDebugger", json!({}), Some(session_id)).await;
        let _ = session.send("Target.detachFromTarget", json!({"sessionId": session_id}), None).await;
    }
}

struct AdoptionSettled<'a> {
    shared: &'a Arc<Shared>,
    target_id: &'a str,
}

impl Drop for AdoptionSettled<'_> {
    fn drop(&mut self) {
        let state = self.shared.state.lock().unwrap();
        let joined = state.has_tab(self.target_id);
        if let Some(popup) = state.popups.iter().find(|p| p.target_id == self.target_id)
            && popup.adopted.borrow().is_none()
        {
            popup.adopted.send_replace(Some(joined));
        }
    }
}

/// How a screencast command ended. A timeout is not a refusal: Chrome may still have run it.
#[derive(PartialEq)]
enum CastReply {
    Accepted,
    /// Chrome (or a closed transport) definitely did not start the cast.
    Refused,
    /// No answer in time; the command may have taken effect.
    Unanswered,
}

async fn screencast_command(shared: &Arc<Shared>, method: &str, params: Value, session_id: Option<&str>) -> CastReply {
    let Some(client) = shared.client.lock().unwrap().clone() else { return CastReply::Refused };
    let mut refusal = None;
    let sent = async {
        client.answer(method, params, session_id).await?.map_err(|error| {
            // The run's error does not carry the named reason, which the warning states.
            if let CdpError::Protocol { failure, .. } = error {
                refusal = failure;
            }
            browser_error(method, &error, session_id, true)
        })
    };
    match timeout(secs(SCREENCAST_COMMAND_SECONDS), sent).await {
        Ok(Ok(_)) => CastReply::Accepted,
        Ok(Err(error)) => {
            if let Some(operation) = screencast_operation(method) {
                // The error text is built from the method and a typed reason, never Chrome's own message.
                let reason = match refusal {
                    Some(ProtocolFailure::NotAttached) => Some(BrowserWarningReason::NotAttached),
                    Some(
                        ProtocolFailure::NavigationDenied
                        | ProtocolFailure::ContextNotFound
                        | ProtocolFailure::NoBoxModel
                        | ProtocolFailure::NoFrame,
                    )
                    | None => None,
                };
                browser_warning(shared, operation, browser_warning_failure(error.kind()), reason, || {
                    warn(&format!("{method} failed ({error})"))
                });
            }
            CastReply::Refused
        }
        Err(_) => {
            if let Some(operation) = screencast_operation(method) {
                browser_warning(shared, operation, BrowserWarningFailure::Timeout, None, || {
                    warn(&format!("{method} failed (TimeoutError)"))
                });
            }
            CastReply::Unanswered
        }
    }
}

fn screencast_operation(method: &str) -> Option<BrowserWarningOperation> {
    match method {
        "Page.startScreencast" => Some(BrowserWarningOperation::ScreencastStart),
        "Page.stopScreencast" => Some(BrowserWarningOperation::ScreencastStop),
        "Page.screencastFrameAck" => Some(BrowserWarningOperation::ScreencastFrameAck),
        _ => None,
    }
}

fn browser_warning_failure(kind: &'static str) -> BrowserWarningFailure {
    match kind {
        "ContextLost" => BrowserWarningFailure::ContextLost,
        "BrowserUnavailable" => BrowserWarningFailure::BrowserUnavailable,
        "ScreenshotsUnavailable" => BrowserWarningFailure::ScreenshotsUnavailable,
        "NavigationTimeout" => BrowserWarningFailure::NavigationTimeout,
        "SiteUnreachable" => BrowserWarningFailure::SiteUnreachable,
        "BrowserUnresponsive" => BrowserWarningFailure::BrowserUnresponsive,
        "PageUnresponsive" => BrowserWarningFailure::PageUnresponsive,
        "OriginNotAllowed" => BrowserWarningFailure::OriginNotAllowed,
        "_ScriptError" => BrowserWarningFailure::ScriptError,
        _ => BrowserWarningFailure::BrowserError,
    }
}

fn browser_warning(
    shared: &Arc<Shared>,
    operation: BrowserWarningOperation,
    failure: BrowserWarningFailure,
    reason: Option<BrowserWarningReason>,
    fallback: impl FnOnce(),
) {
    if let Some(on_warning) = &shared.on_warning {
        on_warning(BrowserWarningEvent { kind: BrowserWarningTag, operation, failure, reason });
    } else {
        fallback();
    }
}

async fn update_screencast(shared: &Arc<Shared>) {
    // A tab can switch again while Chrome is answering the previous start or stop.
    let _lock = shared.screencast_lock.lock().await;
    let (session_id, cast, closing) = {
        let state = shared.state.lock().unwrap();
        (state.active_session_id().ok(), state.screencast_session_id.clone(), state.closing)
    };
    if closing || session_id == cast {
        return;
    }
    if let Some(cast) = cast {
        screencast_command(shared, "Page.stopScreencast", json!({}), Some(&cast)).await;
        shared.state.lock().unwrap().screencast_session_id = None;
    }
    let active = {
        let state = shared.state.lock().unwrap();
        state.active_session_id().ok().filter(|_| !state.closing)
    };
    if let Some(active) = active {
        let params = json!({"format": "jpeg", "quality": 60, "maxWidth": 1280, "maxHeight": 800});
        // Recorded before the send, so a start Chrome runs but answers late, or that is cancelled mid-await, is still
        // stopped by the next switch or close. Cleared only when Chrome definitely refused it: a refused start left
        // marked as running would make every later switch to this tab think the cast was going, and no frame would
        // ever arrive.
        shared.state.lock().unwrap().screencast_session_id = Some(active.clone());
        if screencast_command(shared, "Page.startScreencast", params, Some(&active)).await == CastReply::Refused {
            let mut state = shared.state.lock().unwrap();
            if state.screencast_session_id.as_deref() == Some(active.as_str()) {
                state.screencast_session_id = None;
            }
        }
    }
}

pub(crate) async fn deliver_frames(shared: &Arc<Shared>) {
    loop {
        let (frame, deliver) = {
            let mut state = shared.state.lock().unwrap();
            if state.closing {
                break;
            }
            let Some(frame) = state.pending_frame.take() else { break };
            let active = state.active_session_id().ok();
            let withheld =
                state.frames_withheld || state.frames_sealed || state.cursor_hidden || shared.grant.is_some();
            let deliver = shared.on_frame.is_some() && !withheld && active.is_some() && frame.session_id == active;
            (frame, deliver)
        };
        let mut failed = false;
        if deliver && let Some(on_frame) = &shared.on_frame {
            match BASE64.decode(frame.data.as_bytes()) {
                Ok(bytes) => on_frame(bytes).await,
                Err(_) => failed = true,
            }
        }
        {
            let mut state = shared.state.lock().unwrap();
            shared.ack(&mut state, frame);
        }
        if failed {
            browser_warning(
                shared,
                BrowserWarningOperation::LiveFrameDelivery,
                BrowserWarningFailure::CallbackException,
                None,
                || warn("Live frame delivery failed (Exception)"),
            );
            break;
        }
    }
    let mut state = shared.state.lock().unwrap();
    state.frame_scheduled = false;
    if let Some(frame) = state.pending_frame.take() {
        shared.ack(&mut state, frame);
    }
}

async fn handle_paused(shared: &Arc<Shared>, event: Value, session_id: String) {
    let request_id = str_of(&event["requestId"]);
    let headers = response_headers(&event["responseHeaders"]);
    let disposition = headers.get("content-disposition").cloned().unwrap_or_default();
    let mime = headers.get("content-type").cloned().unwrap_or_default();
    // Chrome shows a PDF in its viewer, whose text never reaches the page's DOM: it is kept as a file is, so its text
    // reaches the run the way a downloaded file's does.
    let mut handled = false;
    let url = str_of(&event["request"]["url"]);
    let address = (session_id.clone(), without_fragment(&url));
    let moved_to = redirect_target(&event, &headers, &url);
    // A redirect has no body to read, whatever type it states: the file is the answer to the request that follows it.
    let read_as_file =
        moved_to.is_none() && (is_download(&mime, &disposition) || response_mime(&mime) == "application/pdf");
    let (by, viewer_ends_session) = {
        let state = shared.state.lock().unwrap();
        (state.input_addresses.get(&address).copied(), state.capabilities.pdf_viewer_ends_session)
    };
    if read_as_file {
        // The browser would show this PDF in its viewer, and the run would lose the tab with it.
        let kept_from_viewer = viewer_ends_session && !is_download(&mime, &disposition);
        // Any other status that brings a file brings all of it: a PDF answered with 300 was read as sent only in part.
        let complete = event["responseStatusCode"] != 206 && !headers.contains_key("content-range");
        // Recorded before Chrome is answered, so the download it may announce after the answer finds it.
        let file = (session_id.clone(), str_of(&event["frameId"]), url.clone());
        shared.state.lock().unwrap().fetched_files.insert(file);
        let content_length = headers.get("content-length").and_then(|value| content_length(value));
        match capture_download(
            shared,
            &request_id,
            &session_id,
            &url,
            &disposition,
            &mime,
            complete,
            content_length,
            by,
        )
        .await
        {
            // A download the run kept or refused is the run's: the browser saves no copy of it. A PDF the viewer shows
            // is no download and stays in the viewer, unless the viewer would end the session.
            Ok(()) => handled = is_download(&mime, &disposition) || kept_from_viewer,
            Err(_) => {
                handled = kept_from_viewer;
                browser_warning(
                    shared,
                    BrowserWarningOperation::DownloadCapture,
                    BrowserWarningFailure::CaptureFailed,
                    None,
                    || warn("Download capture failed"),
                );
                refuse_download(shared, download_filename(&disposition, &url), Refusal::Failed, by);
            }
        }
    }
    // A redirected link is saved from where it was sent, so what the input began follows it there. Left at the first
    // address, a download the input began was never settled and later waits counted on it.
    if let Some(moved_to) = moved_to {
        let mut state = shared.state.lock().unwrap();
        let moved = (session_id.clone(), moved_to);
        if let Some(by) = state.input_addresses.remove(&address) {
            state.input_addresses.insert(moved.clone(), by);
        }
        if state.downloads_begun.remove(&address) {
            state.downloads_begun.insert(moved);
        }
    }
    // Never leave a request paused, even if capture above failed. The request or session may already be gone
    // (navigation, tab close), which is fine to swallow here. A download the run handled itself, kept in its downloads
    // directory or refused, is aborted: the browser cannot be told where to save (an extension run is refused
    // `Browser.setDownloadBehavior`), so continuing it would save a copy in the user's profile that the run holds or
    // refused. What the run did not capture, a failed capture or a PDF in the viewer, continues, except a PDF whose
    // viewer would end the session.
    let (method, params) = if handled {
        ("Fetch.failRequest", json!({"requestId": request_id, "errorReason": "Aborted"}))
    } else {
        ("Fetch.continueRequest", json!({"requestId": request_id}))
    };
    let _ = shared.session().send(method, params, Some(&session_id)).await;
    {
        let mut state = shared.state.lock().unwrap();
        // A download the input began is settled by the read above, and one whose request failed never starts. One
        // whose response is a page stays begun until Chrome announces it and `on_download_begin` reads it back.
        if read_as_file || event.get("responseErrorReason").is_some() {
            state.downloads_begun.remove(&address);
            state.input_addresses.remove(&address);
        }
        state.paused.remove(&(request_id, session_id));
    }
    // Wakes `download_settled`.
    shared.lifecycle.send_modify(|generation| *generation += 1);
}

#[allow(clippy::too_many_arguments)]
async fn capture_download(
    shared: &Arc<Shared>,
    request_id: &str,
    session_id: &str,
    url: &str,
    disposition: &str,
    mime: &str,
    complete: bool,
    content_length: Option<u64>,
    by: Option<u32>,
) -> Result<(), BoxError> {
    let name = download_filename(disposition, url);
    // A response that states its size over the ceiling is refused without being read: pulling gigabytes through the
    // DevTools socket only to discard them costs the run memory and time for nothing.
    if let Some(stated) = content_length
        && stated > shared.max_download_bytes as u64
    {
        refuse_download(shared, name, too_large(shared, stated), by);
        return Ok(());
    }
    let body =
        shared.session().send("Fetch.getResponseBody", json!({"requestId": request_id}), Some(session_id)).await?;
    let text = body["body"].as_str().unwrap_or_default();
    let raw = if body["base64Encoded"] == true { BASE64.decode(text.as_bytes())? } else { text.as_bytes().to_vec() };
    if raw.len() > shared.max_download_bytes {
        // Bounded size: refuse to hold an oversized body in memory as an artifact, and say that it was refused.
        refuse_download(shared, name, too_large(shared, raw.len() as u64), by);
        return Ok(());
    }
    keep_download(shared, name, url, url, mime, &raw, complete, by).await
}

/// Raw bytes read from the page per command. Each comes back as one base64 string inside one frame of the extension
/// relay, which Chrome caps at 64 MiB (`MAX_FROM_EXTENSION`): 16 MiB is about 21 MiB encoded, so a file of any size
/// the run keeps crosses in as many commands as it needs and never as one frame the relay would end the run over.
const LOCAL_READ_CHUNK: u64 = 16 * 1024 * 1024;

/// Reads a download Chrome saves itself back from the frame that made it, as the page itself can: a `blob:` or
/// `data:` address is the page's own and a revoked blob is gone, and an address a `download` attribute saved is
/// the frame's own origin (Chrome follows the attribute for no other), requested again with the frame's cookies. A
/// page whose policy forbids the read (a strict `connect-src` refuses the fetch), a revoked blob, a failed request
/// or bytes that do not add up to the blob's size is refused and recorded by the caller, never counted as kept.
async fn capture_local_download(
    shared: &Arc<Shared>,
    session_id: &str,
    frame_id: &str,
    url: &str,
    name: &str,
    by: Option<u32>,
) -> Result<(), BoxError> {
    let session = shared.session();
    // The page's own scripts can replace `fetch` and the blob readers in its main world, so the read runs in a world
    // they cannot reach, over the same document and the same address.
    let world = session
        .send("Page.createIsolatedWorld", json!({"frameId": frame_id, "worldName": DOWNLOAD_WORLD}), Some(session_id))
        .await?;
    let context = world["executionContextId"].as_i64().ok_or("the frame that made the file has no live context")?;
    let expression = format!(
        "fetch({address}).then((response) => response.ok ? response.blob().then((blob) => ({{blob, \
         complete: response.status === 200 && !response.headers.has('content-range')}})) : Promise.reject(response.status))",
        address = Value::String(url.to_owned())
    );
    let params = json!({"expression": expression, "contextId": context, "awaitPromise": true});
    let out = session.send("Runtime.evaluate", params, Some(session_id)).await?;
    let Some(reply) = out["result"]["objectId"].as_str().filter(|_| out.get("exceptionDetails").is_none()) else {
        return Err("the page would not hand the file over".into());
    };
    // A 206 or a Content-Range answer is a slice of the file, so the reply carries whether the body is all of it.
    let unpack = |field: &str, by_value: bool| json!({"objectId": reply, "functionDeclaration": format!("function() {{ return this.{field}; }}"), "returnByValue": by_value});
    let unpacked = async {
        let complete = session.send("Runtime.callFunctionOn", unpack("complete", true), Some(session_id)).await?;
        let blob = session.send("Runtime.callFunctionOn", unpack("blob", false), Some(session_id)).await?;
        Ok::<_, BoxError>((complete["result"]["value"] == true, blob["result"]["objectId"].as_str().map(str::to_owned)))
    }
    .await;
    let _ = session.send("Runtime.releaseObject", json!({"objectId": reply}), Some(session_id)).await;
    let (complete, blob) = unpacked?;
    let blob = blob.ok_or("the page would not hand the file over")?;
    let read = read_blob(shared, session_id, &blob, name, by).await;
    let _ = session.send("Runtime.releaseObject", json!({"objectId": blob}), Some(session_id)).await;
    let Some((raw, mime)) = read? else { return Ok(()) };
    // A page mints a new object address on every export, so what repeats is the name and the bytes; a network
    // address repeats as itself, as one `handle_paused` kept does.
    let identity = if url.starts_with("blob:") || url.starts_with("data:") { name } else { url };
    keep_download(shared, name.to_owned(), url, identity, &mime, &raw, complete, by).await
}

/// The blob's bytes and type, or `None` after recording the refusal for a blob over the ceiling. The length that
/// arrives is checked against the size the blob reports: a short or missing chunk is an error, not a smaller file.
async fn read_blob(
    shared: &Arc<Shared>,
    session_id: &str,
    blob: &str,
    name: &str,
    by: Option<u32>,
) -> Result<Option<(Vec<u8>, String)>, BoxError> {
    let session = shared.session();
    let call = |function: &str, arguments: Value| json!({"objectId": blob, "functionDeclaration": function, "arguments": arguments, "awaitPromise": true, "returnByValue": true});
    let head = session
        .send(
            "Runtime.callFunctionOn",
            call("function() { return {size: this.size, type: this.type}; }", json!([])),
            Some(session_id),
        )
        .await?;
    let (Some(size), mime) = (head["result"]["value"]["size"].as_u64(), head["result"]["value"]["type"].as_str())
    else {
        return Err("the page did not report the file's size".into());
    };
    if size > shared.max_download_bytes as u64 {
        refuse_download(shared, name.to_owned(), too_large(shared, size), by);
        return Ok(None);
    }
    let mut raw = Vec::with_capacity(size as usize);
    let mut start = 0;
    while start < size {
        let end = (start + LOCAL_READ_CHUNK).min(size);
        let function = "function(start, end) { return new Promise((done, fail) => { const reader = new FileReader(); \
             reader.onload = () => done(reader.result.slice(reader.result.indexOf(',') + 1)); \
             reader.onerror = () => fail(reader.error); reader.readAsDataURL(this.slice(start, end)); }); }";
        let arguments = json!([{"value": start}, {"value": end}]);
        let out = session.send("Runtime.callFunctionOn", call(function, arguments), Some(session_id)).await?;
        let encoded = out["result"]["value"].as_str().filter(|_| out.get("exceptionDetails").is_none());
        let chunk = BASE64.decode(encoded.ok_or("the page did not return a chunk of the file")?.as_bytes())?;
        if chunk.len() as u64 != end - start {
            return Err("a chunk of the file is not the length asked for".into());
        }
        raw.extend_from_slice(&chunk);
        start = end;
    }
    Ok(Some((raw, mime.unwrap_or_default().to_owned())))
}

/// Stores a downloaded body as an artifact and records it for the run to read. `identity` and the bytes say whether a
/// later download saves what an earlier one did; `url` is kept as the file's origin.
#[allow(clippy::too_many_arguments)]
async fn keep_download(
    shared: &Arc<Shared>,
    name: String,
    url: &str,
    identity: &str,
    mime: &str,
    raw: &[u8],
    complete: bool,
    by: Option<u32>,
) -> Result<(), BoxError> {
    let kind = response_mime(mime);
    let stored_mime = if kind.is_empty() { "application/octet-stream".to_owned() } else { kind.clone() };
    let readable = readable_texts(mime, &name, raw, shared.max_download_bytes).await;
    let artifact = shared.artifact_sink.put(ArtifactKind::Download, &name, &stored_mime, raw).await?;
    let mut state = shared.state.lock().unwrap();
    state.artifacts.push(artifact);
    let new = state.download_keys.insert((identity.to_owned(), crate::page::sha256_bytes(raw)));
    let outcome = if new { Saved::Kept } else { Saved::Again };
    let unread = match readable {
        Ok(texts) => {
            state.download_texts.extend(texts.into_iter().map(|(name, text)| DownloadText {
                mime: kind.clone(),
                name,
                url: url.to_owned(),
                text,
                complete,
            }));
            None
        }
        Err(reason) => Some(unread_because(reason)),
    };
    state.download_log.push((Download { name, outcome, unread }, by));
    Ok(())
}

/// Send independent commands at once and wait for all of them, failing with the first error as
/// sequential sends would, and dropping the rest when one fails so none outlives the session it was sent on.
pub async fn together(commands: Vec<FBoxFuture<'_, Result<(), BrowserError>>>) -> Result<(), BrowserError> {
    try_join_all(commands).await.map(drop)
}

/// A response's headers, keyed lowercase, from either shape CDP delivers them in.
///
/// `Fetch.requestPaused` carries `responseHeaders` as name/value pairs; a client that normalises them hands over an
/// object instead. Reading only the array shape dropped the download without a word, so both are read. A header
/// repeated keeps every value, because `content-range` is read as a presence test and `content-length` takes its first.
fn response_headers(raw: &Value) -> HashMap<String, String> {
    let mut headers: HashMap<String, String> = HashMap::new();
    let pairs: Vec<(String, String)> = match raw {
        Value::Array(items) => items.iter().map(|h| (str_of(&h["name"]), str_of(&h["value"]))).collect(),
        Value::Object(map) => map.iter().map(|(name, value)| (name.clone(), str_of(value))).collect(),
        _ => Vec::new(),
    };
    for (name, value) in pairs {
        let key = name.trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        headers.entry(key).and_modify(|seen| seen.push_str(", ")).or_default().push_str(&value);
    }
    headers
}

/// A response's stated size, when it states one this run can compare to its ceiling.
fn content_length(value: &str) -> Option<u64> {
    value.split(',').next()?.trim().parse::<u64>().ok()
}

/// A byte count in the unit a person reads it in.
fn bytes_of(count: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB"];
    let mut size = count as f64;
    for (index, unit) in units.iter().enumerate() {
        if size < 1024.0 || index == units.len() - 1 {
            return if index == 0 { format!("{size:.0} {unit}") } else { format!("{size:.1} {unit}") };
        }
        size /= 1024.0;
    }
    format!("{size:.1} GiB")
}

/// The address as the input watch reports it, which is without its fragment.
fn without_fragment(url: &str) -> String {
    url.split_once('#').map_or(url, |(address, _)| address).to_owned()
}

/// Where a redirect response sends the request, as an absolute address without its fragment. Only these statuses are
/// redirects to Chrome (`HttpResponseHeaders::IsRedirectResponseCode`): any other 3xx answers with its own body.
fn redirect_target(event: &Value, headers: &HashMap<String, String>, url: &str) -> Option<String> {
    let status = event["responseStatusCode"].as_u64()?;
    let location = headers.get("location").filter(|_| matches!(status, 301 | 302 | 303 | 307 | 308))?;
    Some(without_fragment(url::Url::parse(url).ok()?.join(location).ok()?.as_str()))
}

/// The name a kept file carries: the response's own, else its address's last path segment.
fn download_filename(disposition: &str, url: &str) -> String {
    let name =
        filename_from_disposition(disposition).or_else(|| path_filename(url)).unwrap_or_else(|| "download".to_owned());
    safe_filename(&name)
}

fn too_large(shared: &Shared, size_bytes: u64) -> Refusal {
    Refusal::TooLarge { size_bytes, limit_bytes: shared.max_download_bytes as u64 }
}

fn refuse_download(shared: &Arc<Shared>, name: String, reason: Refusal, by: Option<u32>) {
    let outcome = Saved::Refused(reason.to_string());
    shared.state.lock().unwrap().download_log.push((Download { name, outcome, unread: None }, by));
}

/// Why a kept file's text was not read: said rather than left out, as a file that shows no text looks like one that
/// holds none.
fn unread_because(reason: crate::PdfUnread) -> String {
    use crate::PdfUnread;
    match reason {
        PdfUnread::NoReader => "this program has no document reader set up".to_owned(),
        PdfUnread::TooLarge => "its decompressed contents or complete text exceed max_download_bytes".to_owned(),
        PdfUnread::TimedOut => format!("reading it took longer than {PARSE_SECONDS} seconds"),
        PdfUnread::Unparsable => "it could not be parsed as its declared document format".to_owned(),
        // Not the file's fault, so not said to be: the run should not judge the document by it.
        PdfUnread::ReaderFailed => {
            "the document reader did not start or ended without an answer, which says nothing about the file".to_owned()
        }
    }
}

/// The name the response states, preferring the one it states exactly.
///
/// `filename*` (RFC 5987) carries a percent-encoded name in a stated charset and wins over the bare `filename`,
/// which is the approximation every non-ASCII name falls back to. Parameters are split outside quotes so a name
/// holding a semicolon survives.
fn filename_from_disposition(disposition: &str) -> Option<String> {
    let mut star: Option<String> = None;
    let mut plain: Option<String> = None;
    for part in disposition_parameters(disposition) {
        let (parameter, value) = part.split_once('=').unwrap_or((part.as_str(), ""));
        let key = parameter.trim().to_lowercase();
        let value = value.trim().trim_matches('"');
        match key.as_str() {
            "filename*" => {
                // RFC 5987 states charset, an optional language, then the value: `UTF-8'en'caf%C3%A9.zip`.
                let (charset, encoded) = match value.split_once('\'') {
                    Some((charset, rest)) => (charset, rest.split_once('\'').map_or(rest, |(_, encoded)| encoded)),
                    None => ("utf-8", value),
                };
                star = Some(percent_decode(encoded, charset));
            }
            "filename" if !value.is_empty() => plain = Some(value.to_owned()),
            _ => {}
        }
    }
    star.or(plain)
}

/// The `;`-separated parameters of a header value, which a quoted parameter may not split.
fn disposition_parameters(disposition: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for char in disposition.chars() {
        if char == '"' {
            quoted = !quoted;
        }
        if char == ';' && !quoted {
            parts.push(std::mem::take(&mut current));
            continue;
        }
        current.push(char);
    }
    parts.push(current);
    parts.into_iter().map(|part| part.trim().to_owned()).filter(|part| !part.is_empty()).collect()
}

fn percent_decode(encoded: &str, charset: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let [high, low, ..] = bytes[index + 1..]
            && let (Some(high), Some(low)) = (char::from(high).to_digit(16), char::from(low).to_digit(16))
        {
            out.push((high * 16 + low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    if charset.eq_ignore_ascii_case("iso-8859-1") || charset.eq_ignore_ascii_case("latin1") {
        out.iter().map(|byte| char::from(*byte)).collect()
    } else {
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// The last path segment of an address: its query is a signed credential and is part of no filename.
fn path_filename(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let segment = path.rsplit('/').next().unwrap_or_default();
    let name = percent_decode(segment, "utf-8");
    (!name.is_empty()).then_some(name)
}

/// A name safe to keep on disk: one path segment, of printable characters only.
fn safe_filename(name: &str) -> String {
    let segment = name.replace('\\', "/");
    let segment = segment.rsplit('/').next().unwrap_or_default();
    let cleaned: String = segment.chars().filter(|char| !char.is_control() && !"\"<>|:*?".contains(*char)).collect();
    let cleaned = cleaned.trim().trim_matches('.').to_owned();
    let cleaned: String = cleaned.chars().take(120).collect();
    if cleaned.is_empty() { "download".to_owned() } else { cleaned }
}

/// Chrome hands these to the download manager rather than rendering them as a document, so a document navigation to
/// one is a download and aborts. A `content-disposition` whose type is not `inline` is the site saying so
/// explicitly; a bare `text/csv` says it by type. This is a property of the response, not of any one site, so a link
/// whose target is a file is captured the same way everywhere.
const DOWNLOAD_MIME_TYPES: [&str; 11] = [
    "text/csv",
    "application/csv",
    "application/octet-stream",
    "application/zip",
    "application/gzip",
    "application/x-gzip",
    "application/x-tar",
    "application/x-7z-compressed",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
];

fn response_mime(mime: &str) -> String {
    mime.split(';').next().unwrap_or_default().trim().to_lowercase()
}

/// Whether this response is a file Chrome downloads rather than a document it renders. Chrome reads the disposition's
/// type, not its parameters: `inline; filename="report.pdf"` is shown, and a type other than `inline` is a download.
fn is_download(mime: &str, disposition: &str) -> bool {
    if let Some(kind) = disposition_parameters(disposition).first()
        && !kind.eq_ignore_ascii_case("inline")
    {
        return true;
    }
    DOWNLOAD_MIME_TYPES.contains(&response_mime(mime).as_str())
}

/// The texts a run can read in the response, each with the name it is shown under, and why a document went unread.
/// A text file, PDF or office document is one text under the file's name. A ZIP is one text per member, named
/// `archive.zip/member`, so a CSV member is read row by row as a downloaded CSV is. Any other file has none.
async fn readable_texts(
    mime: &str,
    name: &str,
    raw: &[u8],
    max_bytes: usize,
) -> Result<Vec<(String, String)>, crate::PdfUnread> {
    let whole = |text: Option<String>| -> Vec<(String, String)> {
        text.map(|text| (name.to_owned(), text)).into_iter().collect()
    };
    let kind = response_mime(mime);
    let declared = match kind.as_str() {
        "" | "application/octet-stream" | "binary/octet-stream" => {
            match name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase().as_str() {
                "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "zip" => "application/zip",
                "pdf" => "application/pdf",
                _ => &kind,
            }
        }
        _ => &kind,
    };
    let request = match declared {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => crate::helper::XLSX_TEXT,
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => crate::helper::DOCX_TEXT,
        "application/zip" => {
            let members = crate::pdf::archive_members(raw.to_vec(), max_bytes).await?;
            return Ok(members
                .into_iter()
                .filter(|(_, text)| !text.trim().is_empty())
                .map(|(member, text)| (format!("{name}/{member}"), text))
                .collect());
        }
        "application/pdf" => return crate::pdf::text(raw.to_vec()).await.map(whole),
        _ if kind.starts_with("text/") || kind == "application/csv" || kind == "application/json" => {
            return Ok(whole(Some(String::from_utf8_lossy(raw).into_owned())));
        }
        _ => return Ok(Vec::new()),
    };
    crate::pdf::document_text(&format!("{request}:{max_bytes}"), raw.to_vec()).await.map(whole)
}

pub fn str_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// JSON as `json.dumps` writes it by default: `", "` and `": "` separators and `ensure_ascii`.
pub fn py_json(value: &Value) -> String {
    let mut out = String::new();
    write_py_json(value, &mut out);
    out
}

fn write_py_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_py_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_str(key, out);
                out.push_str(": ");
                write_py_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_py_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr` of a str, the quoting these messages use.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// The document a new about:blank window holds, before anything is written into it.
const BLANK_DOCUMENT_JS: &str = r#"document.documentElement.outerHTML === "<html><head></head><body></body></html>""#;

/// A window with nothing in it: about:blank that no page opened. A new tab page can list the person's most visited
/// sites, and a blank window a page opened may hold whatever that page wrote into it.
fn empty_window(target: &Value) -> bool {
    target["type"] == "page" && target["url"] == "about:blank" && target["openerId"].as_str().is_none_or(str::is_empty)
}

/// Whether a CDP quad, four x and y pairs, encloses any area.
fn quad_has_area(quad: &Value) -> bool {
    let Some(at) = quad.as_array().map(|quad| quad.iter().filter_map(Value::as_f64).collect::<Vec<_>>()) else {
        return true;
    };
    let points = at.as_chunks::<2>().0;
    let next = points.iter().cycle().skip(1);
    points.iter().zip(next).map(|(a, b)| a[0] * b[1] - b[0] * a[1]).sum::<f64>() != 0.0
}

/// The body length a response's headers declare, whatever case they arrive in.
fn declared_length(headers: &Value) -> Option<i64> {
    let headers = headers.as_object()?;
    let (_, length) = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("content-length"))?;
    length.as_str()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cookie_refusal_bundle_reaches_only_native_timers() {
        // A call through `window` skips the lexical binding to the native timers and reaches the wrapped one that
        // attributes work to the run's action.
        for through_window in ["window.setTimeout(", "window.clearTimeout("] {
            assert!(!REFUSE_COOKIES_JS.contains(through_window), "{through_window}");
        }
    }

    #[test]
    fn test_a_percent_before_a_multibyte_character_is_kept() {
        assert_eq!(percent_decode("100%\u{e9}t\u{e9}.pdf", "utf-8"), "100%\u{e9}t\u{e9}.pdf");
        assert_eq!(percent_decode("a%20b%", "utf-8"), "a b%");
    }

    #[test]
    fn downloads_are_told_by_disposition_or_type() {
        assert!(is_download("text/plain", "attachment; filename=\"a.txt\""));
        assert!(is_download("text/csv; charset=utf-8", ""));
        assert!(!is_download("text/html", ""));
        assert!(!is_download("application/pdf", "inline; filename=\"report.pdf\""));
        assert!(!is_download("text/html", "INLINE"));
        assert_eq!(filename_from_disposition("attachment; filename=\"report.CSV\"").as_deref(), Some("report.CSV"));
        assert_eq!(filename_from_disposition("inline"), None);
    }

    #[test]
    fn a_disposition_naming_the_file_only_in_filename_star_is_still_a_download() {
        assert!(is_download("text/plain", "attachment; filename*=UTF-8''report.txt"));
    }

    #[test]
    fn the_name_the_response_states_exactly_wins() {
        let disposition = "attachment; filename=\"fallback.zip\"; filename*=UTF-8''caf%C3%A9%20export.zip";
        assert_eq!(filename_from_disposition(disposition).as_deref(), Some("caf\u{e9} export.zip"));
        assert_eq!(
            filename_from_disposition("attachment; filename=\"has;semicolon.zip\"").as_deref(),
            Some("has;semicolon.zip")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename*=iso-8859-1''caf%E9.zip").as_deref(),
            Some("caf\u{e9}.zip")
        );
        assert_eq!(filename_from_disposition("attachment"), None);
    }

    #[test]
    fn the_url_fallback_is_the_path_segment_and_never_the_signed_query() {
        let url = "https://files.slack.com/files-pri/T1-F1/acme_slack_export.zip?X-Amz-Signature=deadbeef";
        assert_eq!(download_filename("", url), "acme_slack_export.zip");
        assert_eq!(download_filename("", "https://files.slack.com/files-pri/T1-F1/caf%C3%A9.zip#f"), "caf\u{e9}.zip");
        assert_eq!(download_filename("", "https://files.slack.com/files-pri/T1-F1/"), "download");
    }

    #[test]
    fn a_kept_name_is_one_safe_path_segment() {
        assert_eq!(safe_filename("../../etc/passwd"), "passwd");
        assert_eq!(safe_filename("..\\..\\windows\\system32\\config"), "config");
        assert_eq!(safe_filename("  .hidden.  "), "hidden");
        assert_eq!(safe_filename(""), "download");
        assert_eq!(safe_filename(&"a".repeat(500)).chars().count(), 120);
    }

    #[test]
    fn headers_are_read_in_either_shape_and_keyed_lowercase() {
        let listed = json!([{"name": "Content-Length", "value": "12"}, {"name": "content-length", "value": "12"}]);
        assert_eq!(response_headers(&listed).get("content-length").map(String::as_str), Some("12, 12"));
        let mapped = json!({"Content-Type": "application/zip"});
        assert_eq!(response_headers(&mapped).get("content-type").map(String::as_str), Some("application/zip"));
        assert!(response_headers(&json!(null)).is_empty());
    }

    #[test]
    fn a_stated_size_is_read_only_when_it_is_one() {
        assert_eq!(content_length("8192"), Some(8192));
        assert_eq!(content_length("8192, 8192"), Some(8192));
        assert_eq!(content_length("chunked"), None);
        assert_eq!(content_length("-1"), None);
    }

    #[tokio::test]
    async fn generic_mime_downloads_use_their_declared_filename() {
        for mime in ["", "application/octet-stream"] {
            for name in ["report.xlsx", "report.DOCX", "report.zip"] {
                assert!(readable_texts(mime, name, b"invalid document", 1024).await.is_err(), "{mime}: {name}");
            }
        }
        assert!(readable_texts("application/octet-stream", "data.bin", b"binary", 1024).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn text_and_pdf_downloads_are_read_whole() {
        crate::helper::register(crate::testing::test_binary_helper("pdf::tests::helper_child"));
        let raw = vec![b'a'; 100_000];
        assert_eq!(readable_texts("text/csv", "data.csv", &raw, usize::MAX).await.unwrap()[0].1.len(), raw.len());
        assert!(readable_texts("application/zip", "data.zip", b"PK", usize::MAX).await.is_err());
        let pdf =
            readable_texts("application/pdf", "wind.pdf", include_bytes!("../tests/fixtures/wind.pdf"), usize::MAX)
                .await;
        assert_eq!(pdf, Ok(vec![("wind.pdf".to_owned(), "Fairbanks Wind".to_owned())]));
    }

    /// A CSV inside a ZIP was joined to the archive's other members as one text, so its rows were read as one block
    /// and the whole file reached composition (#1311). Each member is its own text, named for the CSV it is.
    #[tokio::test]
    async fn each_zip_member_is_its_own_text_under_its_name() {
        use std::io::Write;
        crate::helper::register(crate::testing::test_binary_helper("pdf::tests::helper_child"));
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, body) in [("report.csv", "Item,Amount\nKettle,34.50\nToaster,20\nLamp,12"), ("empty.txt", "")] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        let raw = zip.finish().unwrap().into_inner();
        assert_eq!(
            readable_texts("application/zip", "data.zip", &raw, usize::MAX).await,
            Ok(vec![("data.zip/report.csv".to_owned(), "Item,Amount\nKettle,34.50\nToaster,20\nLamp,12".to_owned())])
        );
    }

    #[test]
    fn py_json_matches_python_dumps() {
        assert_eq!(py_json(&json!(["a", "b"])), r#"["a", "b"]"#);
        assert_eq!(py_json(&json!({"id": 3, "text": "caf\u{e9} \"x\""})), r#"{"id": 3, "text": "caf\u00e9 \"x\""}"#);
        assert_eq!(py_json(&json!("\u{1f600}")), r#""\ud83d\ude00""#);
    }

    #[test]
    fn py_repr_matches_python() {
        assert_eq!(py_repr("abc"), "'abc'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\nb"), "'a\\nb'");
    }
}
