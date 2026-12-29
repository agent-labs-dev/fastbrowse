//! `CdpPage`: the `Page` seam on a `BrowserSession`.
//!
//! Freshness (page_key plus a per-element guard), hit-test-before-input (covered detection), scroll-into-view for
//! offscreen targets and password masking are ported from jev-ultrafast (MIT):
//! jev_ultrafast/browser.py and jev_ultrafast/snapshot.js. `act` dispatches at most once per call.

pub(crate) mod act;
mod delta;
mod pointer;
pub mod scripts;

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;

use data_encoding::{BASE64, HEXLOWER};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::addresses::search_address;
use fastbrowse_core::config::Config;
use fastbrowse_core::decision::{Edges, JEV_IMAGE_SIDE};
use fastbrowse_core::models::{Artifact, ArtifactKind, Held, Link, Operation, SourceControl};
use fastbrowse_core::origins::origin_of;
use fastbrowse_core::page::json as json_document;
use fastbrowse_core::page::{
    ActResult, Action, Between, Block, BlockKind, CaptchaSolve, Capture, Control, DOWNLOAD_SOURCE, Dialog,
    FillReceiver, ItemPlace, Media, Observation, Page, PageResult, PathItem,
};
use fastbrowse_core::py::datetime::DateTime;
use fastbrowse_core::py::text;
use indexmap::IndexMap;
use ring::digest::{SHA256, digest};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::PdfUnread;
use crate::cdp::{secs, split_frame};
use crate::error::{BrowserError, Failure};
use crate::pdf::PARSE_SECONDS;
use crate::session::{BrowserSession, CAPTURE_JS, LISTENERS_UNREAD, Refusal, SNAPSHOT_UNINSTALLED, py_json};
use crate::urlsplit::urlsplit;
use scripts::py_float;

pub(crate) const SETTLE_SECONDS: f64 = 5.0;
/// How long the document must have gone without a mutation or input before a settle reports it quiet. This is the
/// page's own event stream answering, not a poll: snapshot.js stamps `registry.lastMutation` from its mutation
/// observer and input listeners, so a settle waits on one promise instead of being sent again until two reads agree.
/// A click that mutates settles `SETTLE_QUIET_SECONDS` after its last write; a page that never mutates after the
/// action has no such wait at all.
pub(crate) const SETTLE_QUIET_SECONDS: f64 = 0.2;
/// How long a visible progress indicator outranks a quiet DOM, inside `SETTLE_SECONDS`. A spinner settles the
/// fingerprint while the page it waits for does not exist yet, but a page that spins forever must not pay the whole
/// settle budget on every action, so past this quiet decides alone. Only `aria-busy`, a progressbar role and a
/// `progress` element are read: #501 removed the guessed class and id names, which matched content.
pub(crate) const SETTLE_LOADING_SECONDS: f64 = 1.5;
/// A document can replace itself while its snapshot is being read. Restart that read after the replacement settles,
/// and report failure if replacement continues. Run steps, time and spend are counted separately.
pub(crate) const REREADS: u32 = 10;
/// How long one child frame's page script may take before the read goes on without it. A child frame that stops
/// answering (an advertisement's renderer stuck in a loop) left every observation waiting out the whole CDP command
/// deadline, two minutes, and one login run spent 26 minutes that way while the page it was signing into answered at
/// once. A frame past this is reported unread, as a cross-origin frame that cannot be read is.
pub(crate) const FRAME_READ_SECONDS: f64 = 5.0;
/// What a frame that missed `FRAME_READ_SECONDS` gets on later reads, until it answers again or
/// `FRAME_RECHECK_SECONDS` have passed.
pub(crate) const FRAME_RETRY_SECONDS: f64 = 0.5;
/// How long a frame that missed its deadline keeps the short budget. A frame that recovers but still answers slowly,
/// as over a distant cloud connection, would otherwise never be read again for the rest of the run.
pub(crate) const FRAME_RECHECK_SECONDS: f64 = 30.0;
pub(crate) const SCREENSHOT_WAIT_SECONDS: f64 = 1.0;

/// What one settle did, for its `settle` trace event: how the wait ended, what the page said of its own last read,
/// and what kept the wait going after a read found the page quiet. Nothing acts on it; it names, per action, which
/// condition a slow settle was held by instead of leaving that to a guess from the seconds it took.
struct SettleEnded {
    /// `settled`, `deadline` or `dialog`; `error` when the wait failed.
    by: &'static str,
    /// The last read's own record of why it answered: `idle`, `quiet`, `loading`, `deadline` or `unwatched`.
    page: Option<String>,
    /// The last condition that kept the wait going: `navigating`, `requests`, `frames_loading`, `lifecycle`,
    /// `unsettled` or `context_lost`.
    held_by: Option<&'static str>,
    /// What that was: each open request's type and origin, each loading frame's origin, or each change a frame
    /// reported. Empty for the others.
    holders: Vec<String>,
    reads: u32,
    /// Seconds spent waiting for a navigation's own events.
    navigating: f64,
}

impl Default for SettleEnded {
    fn default() -> Self {
        Self { by: "error", page: None, held_by: None, holders: vec![], reads: 0, navigating: 0.0 }
    }
}

impl SettleEnded {
    fn fields(&self, seconds: f64) -> serde_json::Map<String, Value> {
        let mut fields = serde_json::Map::new();
        fields.insert("seconds".into(), seconds.into());
        fields.insert("ended".into(), self.by.into());
        fields.insert("page_end".into(), self.page.clone().into());
        fields.insert("held_by".into(), self.held_by.into());
        fields.insert("holders".into(), self.holders.clone().into());
        fields.insert("reads".into(), self.reads.into());
        fields.insert("navigating_seconds".into(), self.navigating.into());
        fields
    }
}
/// How long a background tab gets to paint a frame once its cast is restarted. Nothing else can make it paint without
/// bringing its window forward, so past this the run goes on without the image.
pub(crate) const SCREENSHOT_STALL_SECONDS: f64 = 5.0;
/// Times an observation is read again when its history entry and its snapshot name different addresses.
pub(crate) const HISTORY_REREADS: u32 = 2;
/// A proxy connection can fail transiently, and a slow page needs longer to become ready after a retry. Each try
/// doubles its readiness wait so restarting the load does not repeatedly interrupt the same slow scripts.
pub(crate) const NAVIGATE_ATTEMPTS: u32 = 4;
/// Doubled after each failed try.
pub(crate) const NAVIGATE_RETRY_SECONDS: f64 = 1.0;
/// The readiness wait of a navigation's first try.
pub(crate) const LOAD_TIMEOUT_SECONDS: f64 = 15.0;
/// How long a load is waited on before it is no longer on its way: every try `navigate` gives one, added up. A
/// server that never answers leaves Chrome loading with no further event, so nothing else ends it; a page that keeps
/// navigating, such as a challenge, starts a new load each time and with it a new wait.
pub(crate) const LOAD_AWAITED_SECONDS: f64 = LOAD_TIMEOUT_SECONDS * ((1u32 << NAVIGATE_ATTEMPTS) - 1) as f64;
/// Whether Chrome's error names the site or the connection to it giving nothing, rather than the address being wrong.
///
/// A certificate or TLS failure belongs here because the agent cannot repair the site's connection. A mistyped
/// address gives `ERR_NAME_NOT_RESOLVED`, which stays a plain failure because the address is the caller's own.
fn site_unreachable(name: &str) -> bool {
    UNREACHABLE.contains(&name) || name.starts_with("CERT_") || name.starts_with("SSL_")
}

/// The error a document navigation ends with when its response turned out to be a download, not a page.
const ABORTED: &str = "net::ERR_ABORTED";
/// The error a document navigation ends with when the server answered an error status with no body.
const RESPONSE_CODE_FAILURE: &str = "net::ERR_HTTP_RESPONSE_CODE_FAILURE";
/// The site or the connection to it gave nothing: the-internet.herokuapp.com answered ERR_EMPTY_RESPONSE for a
/// quarter hour of one eval. Not ERR_NAME_NOT_RESOLVED, which a mistyped address also gives.
const UNREACHABLE: [&str; 9] = [
    "EMPTY_RESPONSE",
    "CONNECTION_RESET",
    "CONNECTION_CLOSED",
    "CONNECTION_REFUSED",
    "CONNECTION_TIMED_OUT",
    "TIMED_OUT",
    "TUNNEL_CONNECTION_FAILED",
    "PROXY_CONNECTION_FAILED",
    "NETWORK_CHANGED",
];
/// Frame key used for the top frame; OOPIF frames key on their CDP target id, per the browser session.
pub(crate) const MAIN: &str = "main";

/// What `act` needs to re-find and freshness-check a control: (session id, frame key, local node id, guard digest).
pub(crate) type Target = (String, String, i64, Option<String>);

/// What `act` needs to re-find and freshness-check the exact control an `Observation` named.
#[derive(Debug, Clone, Default)]
pub(crate) struct ObservedState {
    pub page_key: String,
    pub controls: HashMap<String, Target>,
    /// frame_key -> the labels of the controls observed in that frame, for naming what a covering frame offers.
    pub labels: HashMap<String, Vec<String>>,
}

/// One control as snapshot.js reports it; `id` is the frame-local node id.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotControl {
    id: i64,
    frame_path: Option<String>,
    frame_origin: Option<String>,
    frame_document_key: Option<String>,
    form_id: Option<String>,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
    role: String,
    label: String,
    context: Option<String>,
    operations: Vec<Operation>,
    value: Option<String>,
    focused: Option<bool>,
    href: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    chosen: Vec<String>,
    input_type: Option<String>,
    input_name: Option<String>,
    #[serde(default)]
    max_length: Option<usize>,
    autocomplete: Option<String>,
    submit_semantics: Option<String>,
    checked: Option<bool>,
    selected: Option<bool>,
    expanded: Option<bool>,
    #[serde(default)]
    sensitive: bool,
    #[serde(default)]
    offscreen: bool,
    #[serde(default)]
    screen: i32,
    #[serde(default)]
    read_only: bool,
    layer: Option<u32>,
    disabled: Option<bool>,
    required: Option<bool>,
    invalid: Option<bool>,
    validation_message: Option<String>,
    role_description: Option<String>,
    description: Option<String>,
    item_position: Option<u32>,
    item_count: Option<u32>,
    next_page: Option<bool>,
    download: Option<bool>,
    #[serde(default)]
    drawn: Option<bool>,
    #[serde(default)]
    pictured: Option<bool>,
}

pub(crate) trait FrameText: DeserializeOwned + Clone {
    const SHAPE: &'static str;
    fn url(&self) -> &str;
    fn set_url(&mut self, url: String);
    fn title(&self) -> &str;
    /// A shape that keeps reads serves the validated parse of its named baseline.
    fn from_kept(_kept: &KeptRead) -> Option<Arc<Self>> {
        None
    }
    /// None removes the slot: this shape or this read has no numbered baseline to serve.
    fn keep(_raw: Value, _parsed: &Arc<Self>) -> Option<KeptRead> {
        None
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentResponse {
    url: String,
    response_status: Option<i64>,
    document_key: String,
}

/// The status read as the page answers it: its address, and the address and status its navigation entry names.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusRead {
    url: String,
    entry: Option<String>,
    status: Option<i64>,
    document_key: String,
}

/// A document's response read, kept with the tab and the document mark it was read at.
///
/// The status of a document is fixed once it is served, and the read costs an isolated-world evaluate on every
/// observation. An observation whose document is the one already read keeps that read; a document the read does not
/// name is read again rather than assumed.
#[derive(Debug, Clone)]
pub(crate) struct KeptDocument {
    pub(crate) session_id: String,
    pub(crate) mark: u64,
    pub(crate) document: DocumentResponse,
}

/// snapshot.js output for one frame.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    url: String,
    title: String,
    /// The origin of each child frame this document could not read, '' for one with no address of its own.
    #[serde(default)]
    unread_frames: Vec<String>,
    viewport_text: String,
    /// Stable identity of the frame's scroll positions, independent of page text.
    #[serde(default)]
    viewport_key: String,
    /// Characters of visible text outside the viewport.
    #[serde(default)]
    offscreen_text: String,
    document_key: String,
    /// 1 when the viewport shows a picture, chart, drawing or video that no control carries; snapshot.js sends 0/1.
    #[serde(default)]
    visual_content: i64,
    /// The open modal's name, empty when it has none; null when no modal is open.
    #[serde(default)]
    modal: Option<String>,
    /// The text selected in the frame's document or its focused text field; absent when none is.
    #[serde(default)]
    selection: Option<String>,
    /// Where `selection` sits in the frame's document; absent with it.
    #[serde(default)]
    selection_place: Option<String>,
    /// Whether the frame's document held focus when its selection was read.
    #[serde(default)]
    selection_focused: bool,
    #[serde(default)]
    media: Vec<Media>,
    controls: Vec<SnapshotControl>,
    page_key: String,
    /// Digest of each control's freshness guard, keyed by its local id as a string (a JSON object key).
    guards: HashMap<String, Option<String>>,
    /// Digest of the guard without the node ids at its ends, which a redraw changes.
    retarget_keys: HashMap<String, Option<String>>,
    /// The page's number for this read when it kept it; null for a read it did not keep.
    #[serde(default)]
    read: Option<u64>,
    /// The frame document's MIME type, sent only with `json_text`.
    #[serde(default)]
    content_type: String,
    /// The served text of a JSON document, as Chrome renders it into the body's first `pre`.
    #[serde(default)]
    json_text: Option<String>,
}

impl Snapshot {
    /// The frame's text in the viewport, or a JSON document's whole text as a capture of it reads: the text shown is
    /// the text a quote of it is checked against.
    fn viewport(&self) -> Cow<'_, str> {
        match json_read(&self.content_type, self.json_text.as_deref()) {
            Some(found) => found.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join("\n\n").into(),
            None => Cow::Borrowed(&self.viewport_text),
        }
    }

    /// The frame's text outside the viewport; a JSON document's is all in `viewport`.
    fn offscreen(&self) -> Cow<'_, str> {
        match json_read(&self.content_type, self.json_text.as_deref()) {
            Some(_) => Cow::Borrowed(""),
            None => Cow::Borrowed(&self.offscreen_text),
        }
    }
}

/// A JSON document's blocks by its structure, as a browserless fetch reads it, when the document's type is JSON and all
/// of its served text parses. Any other document is read by its rendered blocks.
fn json_read(content_type: &str, json_text: Option<&str>) -> Option<Vec<json_document::Found>> {
    if !json_document::is_json(content_type) {
        return None;
    }
    json_document::blocks(json_text?).filter(|found| !found.is_empty())
}

impl FrameText for Snapshot {
    fn title(&self) -> &str {
        &self.title
    }
    fn from_kept(kept: &KeptRead) -> Option<Arc<Self>> {
        Some(Arc::clone(&kept.parsed))
    }
    fn keep(raw: Value, parsed: &Arc<Self>) -> Option<KeptRead> {
        parsed.read.map(|_| KeptRead { raw, parsed: Arc::clone(parsed) })
    }
    const SHAPE: &'static str = "_Snapshot";
    fn url(&self) -> &str {
        &self.url
    }
    fn set_url(&mut self, url: String) {
        self.url = url;
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotBlock {
    kind: BlockKind,
    text: String,
    #[serde(default)]
    heading_path: Vec<String>,
    control_context: Option<SourceControl>,
    /// The editable fields this block is the value of or holds, as indexes into the frame's `held`.
    #[serde(default)]
    held: Vec<usize>,
    frame_path: Option<String>,
    #[serde(default)]
    source_path: String,
    href: Option<String>,
    /// Each link's text and address, in the order the block shows them.
    #[serde(default)]
    links: Vec<SnapshotLink>,
    /// The block is a record's whole text, its textless parts named.
    #[serde(default)]
    whole_record: bool,
    /// Every word of the block is set heavier than the text around it.
    #[serde(default)]
    bold: bool,
    /// The place of the list item the block is or sits inside.
    #[serde(default)]
    item_place: Option<ItemPlace>,
    /// Every list item the block sits inside, outermost first, each named within its frame's capture.
    #[serde(default)]
    item_path: Vec<PathItem>,
    /// Some of the block is drawn inside the viewport.
    #[serde(default)]
    in_viewport: bool,
    /// For a block read apart from the page text, the blocks read just before and after its element, as indexes into
    /// the frame's blocks.
    #[serde(default)]
    between: Option<[Option<usize>; 2]>,
    #[serde(default)]
    from_control: bool,
    /// Where the capture script wrote its own advice into the block's text, such as a link's title, as code point
    /// ranges with the space before each.
    #[serde(default)]
    advice: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotHeld {
    element: String,
    value: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotLink {
    text: String,
    href: String,
}

/// capture.js output for one frame.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureSnapshot {
    url: String,
    title: String,
    /// The origin of each child frame this document could not read, '' for one with no address of its own.
    #[serde(default)]
    unread_frames: Vec<String>,
    blocks: Vec<SnapshotBlock>,
    /// The frame document's MIME type, as `document.contentType` gives it.
    #[serde(default)]
    content_type: String,
    /// The frame document's key, as an observation of it names it.
    document_key: String,
    /// Each editable field the blocks name, by the id the observation gives it and its value as the page holds it.
    #[serde(default)]
    held: Vec<SnapshotHeld>,
    /// The served text of a JSON document, as Chrome renders it into the body's first `pre`.
    #[serde(default)]
    json_text: Option<String>,
}

impl CaptureSnapshot {
    fn json_blocks(&self) -> Option<Vec<json_document::Found>> {
        json_read(&self.content_type, self.json_text.as_deref())
    }
}

impl FrameText for CaptureSnapshot {
    fn title(&self) -> &str {
        &self.title
    }
    const SHAPE: &'static str = "_CaptureSnapshot";
    fn url(&self) -> &str {
        &self.url
    }
    fn set_url(&mut self, url: String) {
        self.url = url;
    }
}

/// Raw delta rows and their validated snapshot stay together so an unchanged read needs no second parse.
pub(crate) struct KeptRead {
    raw: Value,
    parsed: Arc<Snapshot>,
}

/// Each frame session read, with its document's address and the origins of the child frames it could not read.
type Coverage = (String, String, Vec<String>);

/// One frame's page-script output, tagged with how to reach that frame again.
struct FrameObservation<T> {
    frame_id: Option<String>,
    session_id: String,
    raw: Arc<T>,
}

/// The selection the next key acts on: the page's own, else that of the cross-origin frame holding focus, whose editor
/// reads its own. Where no frame reports focus, as in a tab run in the background, the first frame's is told.
fn told_selection(frames: &[(String, FrameObservation<Snapshot>)]) -> Option<(String, String)> {
    let selected = || frames.iter().filter(|(_, f)| f.raw.selection.is_some());
    let (key, frame) = selected()
        .find(|(key, _)| key == MAIN)
        .or_else(|| selected().find(|(_, f)| f.raw.selection_focused))
        .or_else(|| selected().next())?;
    // A place is an address in its own document, so a frame's carries the frame's key: the same words selected in
    // another frame are another target.
    let place = frame.raw.selection_place.as_deref().unwrap_or_default();
    let place = if key == MAIN { place.to_owned() } else { format!("{key}:{place}") };
    Some((frame.raw.selection.clone()?, place))
}

/// The page's own text, then each cross-origin frame's in `frames` order under a `[Frame: origin]` line. Only the
/// origin is named: a frame's address often carries tokens. A frame with no text adds no line.
fn frame_text(frames: &[(String, FrameObservation<Snapshot>)], part: fn(&Snapshot) -> Cow<'_, str>) -> String {
    let mut text =
        frames.iter().find(|(key, _)| key == MAIN).map(|(_, f)| part(&f.raw).into_owned()).unwrap_or_default();
    for (_, frame) in frames.iter().filter(|(key, _)| key != MAIN) {
        let own = part(&frame.raw);
        if own.trim().is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        let origin = origin_of(&frame.raw.url).unwrap_or_else(|| "embedded page".into());
        text.push_str(&format!("[Frame: {origin}]\n{own}"));
    }
    text
}

/// The tab's history read: whether BACK is offered, which entry of which tab the page is, and its address.
pub type HistoryRead = (bool, Option<String>, Option<String>);

#[derive(Debug, Clone, PartialEq)]
enum BackTarget {
    Entry(i64),
    Skipped(String),
}

#[derive(Default)]
pub(crate) struct PageState {
    pub(crate) last: Option<ObservedState>,
    /// The count of navigations the run's input had begun, and the page's address, when the last action began. A
    /// dialog blocks the page, so accepting one is judged against this mark, and only when the dialog came from that
    /// same address: a dialog a page opened as it loaded after a navigation is not the action's, and accepting it
    /// moved nothing.
    pub(crate) marked: Option<(u32, String)>,
    pub(crate) back_to: HashMap<String, String>,
    /// Child frame session -> when its last read missed the full deadline.
    pub(crate) unanswered: HashMap<String, Instant>,
    /// The last document response read, so an observation of the same document sends no status read.
    pub(crate) document: Option<KeptDocument>,
    /// Frame session, when it was read, and the viewport size that pre-action measurement already returned. The wheel
    /// and the pointer marks both need it, and asking again was a command of its own on every action.
    pub(crate) viewport: Option<(String, Instant, (f64, f64))>,
    /// `<shape>|<slot>|<frame>` -> the read last kept for that frame. A frame answers "unchanged" only about the
    /// read it kept, so this is what such an answer is served from.
    pub(crate) kept: HashMap<String, Arc<KeptRead>>,
    /// The frame session whose new-tab link a background run's click held when a dialog the click opened blocked
    /// reading it back. The dialog step reads it once the dialog is answered.
    pub(crate) held_link: Option<String>,
    /// For the fill just made: the editable that held focus as its text was inserted, named as the observation names
    /// a control. Taken by `act` once the fill is done.
    pub(crate) fill_receiver: Option<FillReceiver>,
    /// The click just made was pressed and released with no click sent. Taken by `act` once the click is done.
    pub(crate) no_click: bool,
    /// What the action under way has sent, which decides what can be said of it when its document goes away.
    pub(crate) sent: act::Sent,
    /// The target frame's session and fingerprint as the action found it, for a frame that is not the tab's own
    /// document: the tab's fingerprint holds nothing of it.
    pub(crate) frame_before: Option<(String, String)>,
}

pub struct CdpPage {
    session: BrowserSession,
    config: Config,
    pub(crate) page_js: String,
    capture_js: String,
    pub(crate) fingerprint_js: String,
    pub(crate) state: Mutex<PageState>,
    /// The agent cursor drawn in the page, when someone can see the page's pixels.
    pub(crate) cursor: Option<crate::cursor::PageCursor>,
}

/// Python's truthiness of a JSON value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Whether `previous_url` is http(s) and shares scheme, host and effective port with `current_url`.
///
/// A wizard that never leaves its one URL has no earlier entry but `about:blank`, and a link out to another site sits
/// before an entry on this one: neither is a page BACK can return the task to.
fn same_http_origin(previous_url: &str, current_url: &str) -> bool {
    fn origin(url: &str) -> Option<(String, Option<String>, Option<u32>)> {
        let (scheme, netloc, ..) = urlsplit(url);
        // `hostname` and `port` as urlsplit reads them from the netloc: after userinfo, brackets kept off, lowered.
        let host_port = netloc.rsplit_once('@').map_or(netloc.as_str(), |(_, h)| h);
        let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
            let (host, after) = rest.split_once(']').unwrap_or((rest, ""));
            (host.to_owned(), after.strip_prefix(':').map(str::to_owned))
        } else {
            match host_port.rsplit_once(':') {
                Some((h, p)) => (h.to_owned(), Some(p.to_owned())),
                None => (host_port.to_owned(), None),
            }
        };
        let port = match port.as_deref() {
            None | Some("") => None,
            Some(p) => Some(p.parse::<u32>().ok().filter(|p| *p <= 65_535)?),
        };
        let default = match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        };
        let host = (!host.is_empty()).then(|| host.to_lowercase());
        Some((scheme, host, port.or(default)))
    }
    let previous_scheme = urlsplit(previous_url).0;
    if previous_scheme != "http" && previous_scheme != "https" {
        return false;
    }
    match (origin(previous_url), origin(current_url)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The control a snapshot row names in `frame`, recorded in `control_state` for `act` to find again.
fn add_control(
    control_state: &mut HashMap<String, Target>,
    frame_key: &str,
    frame: &FrameObservation<Snapshot>,
    c: &SnapshotControl,
    guard: Option<String>,
    retarget: Option<String>,
) -> Control {
    let control_id = format!("{frame_key}:{}", c.id);
    let fid = match c.frame_path.as_deref().filter(|p| !p.is_empty()) {
        Some(path) => Some(format!("{frame_key}/{path}")),
        None => frame.frame_id.clone(),
    };
    control_state.insert(control_id.clone(), (frame.session_id.clone(), frame_key.to_owned(), c.id, guard));
    control_from_raw(control_id, fid, &frame.raw.document_key, c, retarget)
}

fn control_from_raw(
    control_id: String,
    frame_id: Option<String>,
    document_key: &str,
    c: &SnapshotControl,
    retarget: Option<String>,
) -> Control {
    let document_key = c.frame_document_key.as_deref().unwrap_or(document_key);
    Control {
        id: control_id,
        frame_document_key: c.form_id.as_ref().and(frame_id.as_ref()).map(|_| document_key.to_owned()),
        frame_id,
        frame_origin: c.frame_origin.clone(),
        // An iframe can navigate and reuse its local form ids while the top-level document stays put.
        form_id: c.form_id.as_ref().map(|id| format!("{document_key}:{id}")),
        group_id: c.group_id.as_ref().map(|id| format!("{document_key}:{id}")),
        groups: c.groups.iter().map(|id| format!("{document_key}:{id}")).collect(),
        retarget_key: retarget,
        role: c.role.clone(),
        label: c.label.clone(),
        context: c.context.clone(),
        operations: c.operations.iter().copied().collect(),
        value: c.value.clone(),
        href: c.href.clone(),
        options: c.options.clone(),
        chosen: c.chosen.clone(),
        input_type: c.input_type.clone(),
        input_name: c.input_name.clone(),
        max_length: c.max_length,
        autocomplete: c.autocomplete.clone(),
        submit_semantics: c.submit_semantics.clone(),
        checked: c.checked,
        selected: c.selected,
        expanded: c.expanded,
        sensitive: c.sensitive,
        offscreen: c.offscreen,
        screen: c.screen,
        read_only: c.read_only,
        layer: c.layer,
        disabled: c.disabled,
        required: c.required,
        invalid: c.invalid,
        validation_message: c.validation_message.clone(),
        role_description: c.role_description.clone(),
        description: c.description.clone(),
        item_position: c.item_position,
        item_count: c.item_count,
        focused: c.focused,
        next_page: c.next_page,
        download: c.download,
        drawn: c.drawn,
        pictured: c.pictured,
        already_read: None,
        other_site: None,
    }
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

fn combine_page_keys(mut keys: Vec<String>) -> String {
    keys.sort();
    sha256_hex(&keys.join("|"))
}

pub(crate) fn sha256_hex(text: &str) -> String {
    sha256_bytes(text.as_bytes())
}

pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    HEXLOWER.encode(digest(&SHA256, bytes).as_ref())
}

fn parse<T: DeserializeOwned>(raw: Value, shape: &str) -> Result<T, BrowserError> {
    // Our own page script produced this, so a mismatch is a bug in one side of the contract.
    serde_json::from_value(raw)
        .map_err(|e| BrowserError::failed("script/shape", format!("page script returned an unexpected {shape}: {e}")))
}

/// A length or offset as core's models hold it, the `int` Python writes.
fn int(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

impl CdpPage {
    pub fn new(session: BrowserSession, config: Config) -> Self {
        let origins = match session.grant_origins() {
            None => "null".to_owned(),
            Some(origins) => py_json(&json!(origins)),
        };
        let page_js = session.snapshot().function.clone();
        let capture_js = format!("({CAPTURE_JS})({origins})");
        let fingerprint_js = format!("{page_js}('fingerprint').fingerprint");
        Self { session, config, page_js, capture_js, fingerprint_js, state: Mutex::default(), cursor: None }
    }

    /// Draw the agent cursor in the page: for a browser someone watches or a run that records it.
    pub fn with_cursor(mut self) -> Self {
        self.cursor = Some(crate::cursor::PageCursor::new(self.session.clone()));
        self
    }

    pub fn session(&self) -> &BrowserSession {
        &self.session
    }

    pub fn artifacts(&self) -> Vec<Artifact> {
        self.session.artifacts()
    }

    /// Hold back live and recorded frames while the page may show a secret, which pixels cannot mask.
    pub fn withhold_frames(&self, withheld: bool) {
        self.session.set_frames_withheld(withheld);
    }

    fn last(&self) -> Option<ObservedState> {
        self.state.lock().unwrap().last.clone()
    }

    fn set_last(&self, last: ObservedState) {
        self.state.lock().unwrap().last = Some(last);
    }

    // -- observe / capture ----------------------------------------------------------------------------------

    pub async fn observe(&self) -> Result<Observation, BrowserError> {
        self.session.choosers_pinned().await;
        self.reread(|| self.observe_once(0, true)).await
    }

    /// The current page for a screenshot's secret check, without changing the observation an action refers to.
    pub async fn glance(&self) -> Result<Observation, BrowserError> {
        self.reread(|| self.observe_once(0, false)).await
    }

    /// Run `read`, and again on the next settled document each time a navigation destroys the one it read.
    async fn reread<T, F, Fut>(&self, read: F) -> Result<T, BrowserError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, BrowserError>>,
    {
        let mut rereads = 0;
        loop {
            let began = Instant::now();
            match read().await {
                Err(BrowserError::ContextLost(lost)) => {
                    if rereads == REREADS {
                        return Err(BrowserError::ContextLost(format!(
                            "{lost} on {} reads in a row, each after waiting for the page to settle",
                            rereads + 1
                        )));
                    }
                }
                other => return other,
            }
            rereads += 1;
            let settled = self.await_document().await;
            self.report_reread("context_lost", rereads, began);
            settled?;
        }
    }

    /// Traced so a slow observe names what it waited on: a read thrown away for another, with the seconds it and the
    /// wait before the next one took (#1889).
    fn report_reread(&self, reason: &'static str, attempt: u32, began: Instant) {
        self.session.0.trace.event("observe_reread", || {
            serde_json::Map::from_iter([
                ("reason".into(), reason.into()),
                ("attempt".into(), attempt.into()),
                ("seconds".into(), began.elapsed().as_secs_f64().into()),
            ])
        });
    }

    /// Wait for the document that replaced the one a read lost to be interactive and quiet, as `navigate` does.
    async fn await_document(&self) -> Result<(), BrowserError> {
        let session_id = self.session.active_session_id()?;
        let settle = async {
            if self.ready(&session_id, SETTLE_SECONDS).await? {
                // Unsettled by the deadline is still a readable page, as after `navigate`.
                self.changed_since("", None).await?;
            }
            Ok::<(), BrowserError>(())
        };
        // A dialog the new document opens blocks its renderer; the next read reports the dialog instead.
        match self.until_dialog(settle).await {
            Some(Err(BrowserError::ContextLost(_))) => {
                // The new document can be replaced in turn while this waits; the next read is what counts.
                Ok(())
            }
            Some(Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    fn observe_once(&self, attempt: u32, bind: bool) -> BoxFuture<'_, Result<Observation, BrowserError>> {
        Box::pin(async move {
            let began = Instant::now();
            self.session.assert_clear().await?;
            if let Some(dialog) = self.session.pending_dialog() {
                // A JavaScript dialog blocks the renderer, so any page evaluate would hang until it is handled.
                return Ok(self.dialog_observation(dialog, bind));
            }
            // The status read is a command of its own, and it answers the same for as long as the document is: an
            // observation of a document already read keeps that read instead of asking the browser again. The
            // document mark is taken before the read, so a navigation during it leaves the kept copy naming an older
            // mark and the next observation reads the new document.
            let session_id = self.session.active_session_id()?;
            let mark = self.session.document_mark(&session_id);
            let kept = self
                .state
                .lock()
                .unwrap()
                .document
                .clone()
                .filter(|kept| kept.session_id == session_id && kept.mark == mark);
            // A timer can open a dialog while the snapshot evaluates, and the dialog blocks that
            // evaluate until the 120s command deadline.
            let read = async {
                let history = async { Ok::<_, BrowserError>(self.history().await) };
                if kept.is_some() {
                    let (history, snapshot) = tokio::try_join!(history, self.snapshot_all_frames(bind))?;
                    Ok((history, snapshot, None))
                } else {
                    let (history, snapshot, document) =
                        tokio::try_join!(history, self.snapshot_all_frames(bind), self.document_response())?;
                    Ok((history, snapshot, Some(document)))
                }
            };
            let Some(read) = self.until_dialog(read).await else {
                return match self.session.pending_dialog() {
                    Some(dialog) => Ok(self.dialog_observation(dialog, bind)),
                    None => self.observe_once(attempt, bind).await,
                };
            };
            let ((can_go_back, mut history_entry, entry_url), (frames, unread), read_document) = read?;
            let main = frames.iter().find(|(key, _)| key == MAIN).map(|(_, f)| f);
            // History and the snapshot are read at once, so a pushState between them paired the new page with the
            // old entry, whose lineage the new page then overwrote. Both are read again until they name one address;
            // a pair that never agrees names no entry, which lineage judges as a new entry.
            if let (Some(main), Some(entry_url)) = (main, &entry_url)
                && search_address(entry_url) != search_address(&main.raw.url)
            {
                if attempt < HISTORY_REREADS {
                    self.report_reread("history", attempt + 1, began);
                    return self.observe_once(attempt + 1, bind).await;
                }
                history_entry = None;
            }
            let document = match read_document {
                Some(document) => document,
                // A kept read names the document it was made in. One that names another document was replaced
                // without the mark moving, so its status is read now rather than carried over.
                None => match kept
                    .filter(|kept| main.is_some_and(|main| main.raw.document_key == kept.document.document_key))
                {
                    Some(kept) => kept.document,
                    None => self.document_response().await?,
                },
            };
            if main.is_some_and(|main| main.raw.document_key == document.document_key) {
                self.state.lock().unwrap().document =
                    Some(KeptDocument { session_id, mark, document: document.clone() });
            }
            let mut kept: Vec<Control> = vec![];
            let mut control_state: HashMap<String, Target> = HashMap::new();
            for (frame_key, frame) in &frames {
                for c in &frame.raw.controls {
                    let key = c.id.to_string();
                    let guard = frame.raw.guards.get(&key).cloned().flatten();
                    let retarget = frame.raw.retarget_keys.get(&key).cloned().flatten();
                    kept.push(add_control(&mut control_state, frame_key, frame, c, guard, retarget));
                }
            }
            let mut labels: HashMap<String, Vec<String>> = HashMap::new();
            for c in &kept {
                labels.entry(control_state[&c.id].1.clone()).or_default().push(c.label.clone());
            }

            let page_key = combine_page_keys(frames.iter().map(|(_, f)| f.raw.page_key.clone()).collect());
            let viewport_key = combine_page_keys(frames.iter().map(|(_, f)| f.raw.viewport_key.clone()).collect());
            if bind {
                self.set_last(ObservedState { page_key: page_key.clone(), controls: control_state, labels });
            }

            let title = main.map(|m| m.raw.title.clone()).unwrap_or_default();
            let url = match main {
                Some(main) => main.raw.url.clone(),
                None => self.origin_once().await?,
            };
            // Each frame splits its text in its own viewport's terms, like its controls' `offscreen` flag;
            // same-process frames are already inlined by snapshot.js.
            let mut viewport_text = frame_text(&frames, Snapshot::viewport);
            let mut notices = String::new();
            if bind {
                for download in self.session.pending_download_texts() {
                    notices.push_str(&format!(
                        "\n\n[Downloaded file: {} from {}]\n{}",
                        download.name, download.url, download.text
                    ));
                }
                for refused in self.session.pending_download_refusals() {
                    let why = match refused.reason {
                        Refusal::TooLarge { size_bytes, limit_bytes } => format!(
                            "The file is {} and this run keeps downloads up to {}",
                            bytes_of(size_bytes),
                            bytes_of(limit_bytes)
                        ),
                        Refusal::Failed => "The browser could not hand over or store the file".to_owned(),
                    };
                    notices.push_str(&format!(
                        "\n\n[Download not kept: {} from {}] {why}; nothing was saved.",
                        refused.name, refused.url,
                    ));
                }
                for unread in self.session.pending_download_unread() {
                    let why = match unread.reason {
                        PdfUnread::NoReader => "this program has no document reader set up".to_owned(),
                        PdfUnread::TooLarge => "its decompressed contents or complete text exceed max_download_bytes".to_owned(),
                        PdfUnread::TimedOut => format!("reading it took longer than {PARSE_SECONDS} seconds"),
                        PdfUnread::Unparsable => "it could not be parsed as its declared document format".to_owned(),
                        // Not the file's fault, so not said to be: the run should not judge the document by it.
                        PdfUnread::ReaderFailed => {
                            "the document reader did not start or ended without an answer, which says nothing about the file"
                                .to_owned()
                        }
                    };
                    notices.push_str(&format!(
                        "\n\n[Downloaded file: {} from {}] The file was kept, but its text was not read: {why}.",
                        unread.name, unread.url,
                    ));
                }
            }
            viewport_text.push_str(&notices);
            let response_status = match main {
                Some(main) if main.raw.url == document.url && main.raw.document_key == document.document_key => {
                    // pydantic's bound on the field: a status outside it would make an observation core cannot read.
                    document.response_status.filter(|s| (100..=999).contains(s))
                }
                _ => None,
            };
            let (selection, selection_place) = told_selection(&frames).unzip();
            Ok(Observation {
                url,
                title,
                page_key,
                captured_at: DateTime::now_utc(),
                response_status,
                document_key: main.map(|m| m.raw.document_key.clone()).unwrap_or_default(),
                controls: kept,
                viewport_text,
                viewport_key,
                offscreen_text: frame_text(&frames, Snapshot::offscreen),
                // Any frame's picture counts: a screenshot spans every frame the observation read.
                visual_content: frames.iter().any(|(_, f)| f.raw.visual_content != 0),
                modal: main.and_then(|m| m.raw.modal.clone()),
                selection,
                selection_place,
                media: frames.iter().flat_map(|(_, f)| f.raw.media.iter().cloned()).collect(),
                tabs: self.session.tabs(),
                dialog: self.session.pending_dialog(),
                inaccessible_frames: int(unread.len()),
                inaccessible_frame_origins: unread,
                can_go_back,
                history_entry,
            })
        })
    }

    /// Whether BACK is offered, which history entry of which tab the page is, and that entry's address.
    ///
    /// Only these hang on it, and BACK reads history again before it goes. A history read that failed (CDP -32000)
    /// as a run's first page opened ended the run at step 0.
    #[doc(hidden)]
    pub async fn history(&self) -> HistoryRead {
        let Ok(session_id) = self.session.active_session_id() else { return (false, None, None) };
        let Ok(history) = self.session.send("Page.getNavigationHistory", json!({}), Some(&session_id)).await else {
            return (false, None, None);
        };
        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        let index = history["currentIndex"].as_i64().unwrap_or(-1);
        let back = self.back_target(&history).is_some();
        let Some(entry) = usize::try_from(index).ok().and_then(|i| entries.get(i)) else {
            return (back, None, None);
        };
        (back, Some(format!("{session_id}:{}", entry["id"])), entry["url"].as_str().map(str::to_owned))
    }

    /// The earlier same-origin history entry's id, else the start page this tab skipped, else None.
    fn back_target(&self, history: &Value) -> Option<BackTarget> {
        let index = history["currentIndex"].as_i64().unwrap_or(0);
        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        let url_at = |i: i64| usize::try_from(i).ok().and_then(|i| entries.get(i)).and_then(|e| e["url"].as_str());
        if index > 0
            && let (Some(previous), Some(current)) = (url_at(index - 1), url_at(index))
            && same_http_origin(previous, current)
        {
            return Some(BackTarget::Entry(entries[usize::try_from(index - 1).ok()?]["id"].as_i64()?));
        }
        let session_id = self.session.active_session_id().ok()?;
        let skipped = self.state.lock().unwrap().back_to.get(&session_id).cloned()?;
        let current = if entries.is_empty() { "" } else { url_at(index).unwrap_or_default() };
        (skipped != current && same_http_origin(&skipped, current)).then_some(BackTarget::Skipped(skipped))
    }

    /// The active tab's address and title, as the browser reports them while a dialog blocks the page.
    fn active_tab_page(&self) -> (String, String) {
        let tabs = self.session.tabs();
        tabs.into_iter().find(|tab| tab.active).map(|tab| (tab.url, tab.title)).unwrap_or_default()
    }

    fn dialog_observation(&self, dialog: Dialog, bind: bool) -> Observation {
        let (url, title) = self.active_tab_page();
        let page_key = format!("dialog:{}", dialog.kind);
        if bind {
            self.set_last(ObservedState { page_key: page_key.clone(), ..ObservedState::default() });
        }
        Observation {
            selection: None,
            selection_place: None,
            url,
            title,
            page_key,
            captured_at: DateTime::now_utc(),
            response_status: None,
            document_key: String::new(),
            controls: vec![],
            viewport_text: String::new(),
            viewport_key: String::new(),
            offscreen_text: String::new(),
            visual_content: false,
            modal: None,
            media: Vec::new(),
            tabs: self.session.tabs(),
            dialog: Some(dialog),
            inaccessible_frames: 0,
            inaccessible_frame_origins: Vec::new(),
            can_go_back: false,
            history_entry: None,
        }
    }

    async fn snapshot_all_frames(
        &self,
        bind: bool,
    ) -> Result<(Vec<(String, FrameObservation<Snapshot>)>, Vec<String>), BrowserError> {
        let mode = if bind { "snapshot" } else { "glance" };
        // Each frame supplies its own baseline. A producer with a different baseline sends a full result directly.
        let script = format!("(base => {}('{mode}-delta', base))", self.page_js);
        let full = format!("{}('{mode}')", self.page_js);
        let result = self.read_frames::<Snapshot>(&script, Some((mode, full.as_str()))).await?;
        let coverage: Vec<Coverage> = result
            .iter()
            .map(|(_, f)| (f.session_id.clone(), f.raw.url.clone(), f.raw.unread_frames.clone()))
            .collect();
        let unread = self.unread_frames(&coverage)?;
        Ok((result, unread))
    }

    /// Read every frame of the active tab with `expression`.
    ///
    /// `retry`, when a read is one this side keeps, names the slot it is kept under and the expression that reads the
    /// frame again in full, for the frame that answers "unchanged" when no read is kept for it.
    async fn read_frames<T: FrameText>(
        &self,
        expression: &str,
        retry: Option<(&str, &str)>,
    ) -> Result<Vec<(String, FrameObservation<T>)>, BrowserError> {
        let main_session = self.session.active_session_id()?;
        let target_id = self.session.active_target_id();
        let mut sources: Vec<(String, String)> = vec![(MAIN.to_owned(), main_session)];
        // An ad is not the page's content: read as it, an ad's text was given as a page's answer.
        self.session.find_unshown_frames().await;
        sources.extend(self.session.read_frame_sessions());
        let mut result: Vec<(String, FrameObservation<T>)> = vec![];
        // Preserve source order regardless of completion order so capture offsets and hashes stay stable.
        let reads = sources.iter().map(|(key, sid)| self.read_frame::<T>(key, sid, expression, retry));
        let frames = futures_util::future::try_join_all(reads).await;
        let (live_frames, live_sessions) = self.session.frame_read_liveness();
        {
            let mut state = self.state.lock().unwrap();
            state.unanswered.retain(|session_id, _| live_sessions.contains(session_id));
            // A detached frame is never read again, so its last full snapshot cannot expire through read_frame.
            state.kept.retain(|key, _| {
                key.rsplit_once('|').is_some_and(|(_, frame)| frame == MAIN || live_frames.contains(frame))
            });
        }
        let frames = frames?;
        for ((key, _), frame) in sources.into_iter().zip(frames) {
            if let Some(frame) = frame {
                // A dict in Python: a key read twice keeps its first place.
                match result.iter_mut().find(|(k, _)| *k == key) {
                    Some(entry) => entry.1 = frame,
                    None => result.push((key, frame)),
                }
            }
        }
        if let Some((_, main)) = result.iter().find(|(k, _)| k == MAIN) {
            self.session.set_tab_info(&target_id, main.raw.url(), main.raw.title());
        }
        Ok(result)
    }

    async fn read_frame<T: FrameText>(
        &self,
        frame_key: &str,
        session_id: &str,
        expression: &str,
        retry: Option<(&str, &str)>,
    ) -> Result<Option<FrameObservation<T>>, BrowserError> {
        let is_main = frame_key == MAIN;
        let expression = if let Some((slot, _)) = retry {
            let key = format!("{}|{slot}|{frame_key}", T::SHAPE);
            let state = self.state.lock().unwrap();
            let base = state.kept.get(&key).map_or(
                Value::Null,
                |kept| json!({"document_key": kept.raw.get("document_key"), "read": kept.raw.get("read")}),
            );
            format!("{expression}({base})")
        } else {
            expression.to_string()
        };
        let mut raw = match self.read_frame_value(is_main, session_id, &expression).await {
            Ok(raw) => raw,
            Err(_) if !is_main => return Ok(None),
            Err(error) => return Err(error),
        };
        if raw.is_null() {
            if is_main && self.evaluate(session_id, "document.readyState").await? == "loading" {
                // A read taken after a navigation commits but before the parser reaches <body> finds nothing, and was
                // shown to the driver as an empty page at the site's origin, which it then left (#1567). The document
                // is still arriving, so this read is lost to it as to a navigation, and is taken again once it settles.
                return Err(BrowserError::ContextLost("the page's document had no body yet".into()));
            }
            return Ok(None);
        }
        // The page answers "unchanged" only about the read it kept, so that answer is the kept read, sent back as the
        // reference it is rather than derived and transferred again. A frame whose kept read this side does not have
        // is read again in full: the page's copy and this side's are kept together, but a reused page must never be
        // assumed to agree with a read it does not name.
        let mut served = None;
        if let Some((slot, full)) = retry
            && truthy(&raw)
            && raw.get("unchanged").is_some_and(truthy)
        {
            let key = format!("{}|{slot}|{frame_key}", T::SHAPE);
            // Another page on the same session can have replaced the page's kept read since this side took its own,
            // so the answer is served only when it names the very read held here, by its document and its number.
            fn names(value: &Value) -> (Option<&str>, Option<u64>) {
                (value.get("document_key").and_then(Value::as_str), value.get("read").and_then(Value::as_u64))
            }
            let kept = self.state.lock().unwrap().kept.get(&key).cloned();
            let parsed = kept
                .filter(|kept| matches!(names(&raw), (Some(_), Some(_))) && names(&kept.raw) == names(&raw))
                .and_then(|kept| T::from_kept(&kept));
            match parsed {
                Some(parsed) => served = Some(parsed),
                // The page has a read this side did not keep: read the frame again rather than answer from nothing.
                _ => {
                    raw = match self.read_frame_value(is_main, session_id, full).await {
                        Ok(raw) => raw,
                        Err(_) if !is_main => return Ok(None),
                        Err(error) => return Err(error),
                    };
                    if raw.is_null() {
                        return Ok(None);
                    }
                }
            }
        }
        if let Some((slot, full)) = retry
            && served.is_none()
            && raw.get("control_delta").is_some()
        {
            let key = format!("{}|{slot}|{frame_key}", T::SHAPE);
            let kept = self.state.lock().unwrap().kept.get(&key).cloned();
            raw = match kept.as_ref().and_then(|kept| delta::apply(&kept.raw, &raw)) {
                Some(reconstructed) => reconstructed,
                None => match self.read_frame_value(is_main, session_id, full).await {
                    Ok(raw) => raw,
                    Err(_) if !is_main => return Ok(None),
                    Err(error) => return Err(error),
                },
            };
            if raw.is_null() {
                return Ok(None);
            }
        }
        let was_served = served.is_some();
        let mut parsed: Arc<T> = match served {
            Some(parsed) => parsed,
            None => Arc::new(parse(raw.clone(), T::SHAPE)?),
        };
        // Numbered reads are transport baselines. A read whose page has not moved answers unchanged, and a changed
        // one sends a delta against it; both name this exact baseline.
        if let Some((slot, _)) = retry
            && !was_served
        {
            let key = format!("{}|{slot}|{frame_key}", T::SHAPE);
            let mut state = self.state.lock().unwrap();
            match T::keep(raw, &parsed) {
                Some(kept) => {
                    state.kept.insert(key, Arc::new(kept));
                }
                None => {
                    state.kept.remove(&key);
                }
            }
        }
        if is_main {
            let address = self.session.page_address(session_id, parsed.url().to_owned());
            if address != parsed.url() {
                Arc::make_mut(&mut parsed).set_url(address);
            }
        }
        // The text and the address it came from were read in one evaluation, so this cannot be raced.
        if let Some(grant) = self.session.grant()
            && !grant.allows(parsed.url())
        {
            if is_main {
                return Err(BrowserError::OriginNotAllowed);
            }
            return Ok(None);
        }
        Ok(Some(FrameObservation {
            frame_id: (!is_main).then(|| frame_key.to_owned()),
            session_id: session_id.to_owned(),
            raw: parsed,
        }))
    }

    /// Read one frame, in the main frame or a child's own session.
    async fn read_frame_value(&self, is_main: bool, session_id: &str, expression: &str) -> Result<Value, BrowserError> {
        if is_main {
            self.evaluate(session_id, expression).await
        } else {
            self.frame_evaluate(session_id, expression).await
        }
    }

    /// Evaluate in a child frame within its deadline; past it, the frame reads as unreadable (`Null`).
    async fn frame_evaluate(&self, session_id: &str, script: &str) -> Result<Value, BrowserError> {
        let missed = self.state.lock().unwrap().unanswered.get(session_id).copied();
        let short = missed.is_some_and(|at| at.elapsed() < secs(FRAME_RECHECK_SECONDS));
        let budget = if short { FRAME_RETRY_SECONDS } else { FRAME_READ_SECONDS };
        match timeout(secs(budget), self.evaluate(session_id, script)).await {
            Err(_) => {
                self.report_unread_frame(session_id, budget).await;
                if !short {
                    self.state.lock().unwrap().unanswered.insert(session_id.to_owned(), Instant::now());
                }
                Ok(Value::Null)
            }
            Ok(raw) => {
                let raw = raw?;
                self.state.lock().unwrap().unanswered.remove(session_id);
                Ok(raw)
            }
        }
    }

    /// Traced so a slow observe names the frame that used the time (#1870). The browser is asked for the frame's
    /// address, as the frame's own renderer is what did not answer.
    async fn report_unread_frame(&self, session_id: &str, seconds: f64) {
        let frame = self.session.frame_sessions().into_iter().find(|(_, session)| session == session_id);
        let origin = match &frame {
            // A frame with no session of its own is no target to ask about.
            Some((frame, _)) if split_frame(session_id).1.is_some() => self.session.frame_origin(frame),
            Some((frame, _)) => timeout(
                secs(FRAME_RETRY_SECONDS),
                self.session.send("Target.getTargetInfo", json!({"targetId": frame}), None),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|info| info["targetInfo"]["url"].as_str().and_then(origin_of)),
            None => None,
        };
        self.session.0.trace.event("frame_unread", || {
            serde_json::Map::from_iter([("origin".into(), origin.into()), ("seconds".into(), seconds.into())])
        });
    }

    /// The origin of each frame of the active tab no document read, '' for one with no address of its own.
    fn unread_frames(&self, coverage: &[Coverage]) -> Result<Vec<String>, BrowserError> {
        // Each unread child is listed by its parent. Only a successful capture of that parent's OOPIF resolves it; an
        // unrelated frame cannot hide a failed document. A captured child takes the entry its own origin matches,
        // else one entry, since the page can move a frame to another address than the one it gave it.
        let active = self.session.active_session_id()?;
        let mut unread = Vec::new();
        if !coverage.iter().any(|(s, _, _)| *s == active) {
            unread.push(fastbrowse_core::origins::origin_of(&self.active_tab_page().0).unwrap_or_default());
        }
        for (session_id, _, listed) in coverage {
            let mut listed = listed.clone();
            for (_, url, _) in coverage
                .iter()
                .filter(|(child, _, _)| self.session.frame_parent_session(child).as_deref() == Some(session_id))
            {
                let origin = fastbrowse_core::origins::origin_of(url).unwrap_or_default();
                match listed.iter().position(|listed| *listed == origin) {
                    Some(at) => {
                        listed.remove(at);
                    }
                    None => {
                        listed.pop();
                    }
                }
            }
            unread.extend(listed);
        }
        Ok(unread)
    }

    pub async fn capture(&self) -> Result<Capture, BrowserError> {
        self.reread(|| self.capture_once()).await
    }

    async fn capture_once(&self) -> Result<Capture, BrowserError> {
        self.session.assert_clear().await?;
        // A JavaScript dialog blocks the renderer, so the page reads as nothing until it is answered, as it observes.
        let Some(frames) = self.until_dialog(self.read_frames::<CaptureSnapshot>(&self.capture_js, None)).await else {
            let (url, title) = self.active_tab_page();
            return Ok(Capture {
                url,
                title,
                captured_at: DateTime::now_utc(),
                sha256: sha256_hex(""),
                text: String::new(),
                blocks: vec![],
                inaccessible_frames: 0,
                masked: Vec::new(),
                advice: Vec::new(),
                controls: Vec::new(),
                viewport: None,
            });
        };
        let frames = frames?;
        let mut text = String::new();
        let mut blocks: Vec<Block> = vec![];
        let mut offset = 0usize;
        let mut advice = Vec::new();
        let mut coverage: Vec<Coverage> = vec![];
        let main = frames.iter().find(|(k, _)| k == MAIN).map(|(_, f)| f);
        let title = main.map(|m| m.raw.title.clone()).unwrap_or_default();
        let url = match main {
            Some(main) => main.raw.url.clone(),
            None => self.origin_once().await?,
        };
        for (_, frame) in &frames {
            let frame_key = frame.frame_id.clone().unwrap_or_else(|| MAIN.to_owned());
            match coverage.iter_mut().find(|(s, _, _)| *s == frame.session_id) {
                Some(entry) => entry.2 = frame.raw.unread_frames.clone(),
                None => {
                    coverage.push((frame.session_id.clone(), frame.raw.url.clone(), frame.raw.unread_frames.clone()))
                }
            }
            if let Some(found) = frame.raw.json_blocks() {
                for block in found {
                    let start = offset;
                    text.push_str(&block.text);
                    offset += text::len(&block.text);
                    let end = offset;
                    text.push_str("\n\n");
                    offset += 2;
                    blocks.push(Block {
                        source_id: format!("{frame_key}/json:{}", blocks.len()),
                        source_url: None,
                        complete_source: false,
                        kind: block.kind,
                        frame_id: frame.frame_id.clone(),
                        start: int(start),
                        end: int(end),
                        heading_path: block.heading_path,
                        control_context: None,
                        href: None,
                        links: Vec::new(),
                        whole_record: block.whole_record,
                        bold: false,
                        item_place: None,
                        item_path: Vec::new(),
                        in_viewport: false,
                        fields: block.fields.into_iter().map(|field| field.shifted(int(start))).collect(),
                        between: None,
                        from_control: false,
                    });
                }
                continue;
            }
            // A field's identity is the one the observation gives it: its frame's key and its node's id.
            let held: Vec<Held> = frame
                .raw
                .held
                .iter()
                .map(|field| Held {
                    element: format!("{frame_key}:{}", field.element),
                    value: field.value.as_str().into(),
                })
                .collect();
            // The script names a block's neighbours by their place among this frame's blocks, which start here.
            let first = blocks.len();
            let source_of = |index: usize| {
                frame
                    .raw
                    .blocks
                    .get(index)
                    .map(|neighbour| format!("{frame_key}/{}:{}", neighbour.source_path, first + index))
            };
            for block in &frame.raw.blocks {
                let start = offset;
                let found: Vec<(String, String)> =
                    block.links.iter().map(|link| (link.text.clone(), link.href.clone())).collect();
                let links = Link::locate(&block.text, int(start), &found);
                advice.extend(block.advice.iter().map(|(from, to)| (int(start) + from, int(start) + to)));
                text.push_str(&block.text);
                offset += text::len(&block.text);
                let end = offset;
                text.push_str("\n\n");
                offset += 2;
                blocks.push(Block {
                    source_id: format!("{frame_key}/{}:{}", block.source_path, blocks.len()),
                    source_url: None,
                    complete_source: false,
                    kind: block.kind,
                    frame_id: match block.frame_path.as_deref().filter(|p| !p.is_empty()) {
                        Some(path) => Some(format!("{frame_key}/{path}")),
                        None => frame.frame_id.clone(),
                    },
                    start: int(start),
                    end: int(end),
                    heading_path: block.heading_path.clone(),
                    // A block that only holds an editable field is no control of its own, but its quotes may be typed text.
                    control_context: if block.held.is_empty() {
                        block.control_context.clone()
                    } else {
                        let mut control = block.control_context.clone().unwrap_or_else(|| SourceControl {
                            role: "editable".into(),
                            label: String::new(),
                            context: None,
                            document: None,
                            held: Vec::new(),
                        });
                        control.document = Some(frame.raw.document_key.clone());
                        control.held = block.held.iter().filter_map(|index| held.get(*index).cloned()).collect();
                        Some(control)
                    },
                    href: block.href.clone(),
                    links,
                    whole_record: block.whole_record,
                    bold: block.bold,
                    item_place: block.item_place,
                    // A frame's capture numbers its own items, so the frame names them within the page's.
                    item_path: block
                        .item_path
                        .iter()
                        .map(|step| PathItem { item: format!("{frame_key}/{}", step.item), ..step.clone() })
                        .collect(),
                    in_viewport: block.in_viewport,
                    fields: Vec::new(),
                    between: block.between.map(|[before, after]| Between {
                        before: before.and_then(source_of),
                        after: after.and_then(source_of),
                    }),
                    from_control: block.from_control,
                });
            }
        }
        for (index, download) in self.session.download_texts().into_iter().enumerate() {
            // A CSV file is shown as a page table is: one block per row under its header row, so a reader cites,
            // counts and totals its records one by one, as it does a table's.
            let table = download.mime == "text/csv"
                || download.mime == "application/csv"
                || download.name.to_lowercase().ends_with(".csv");
            let rows = if table { csv_rows(&download.text) } else { Vec::new() };
            let pieces: Vec<(String, String, bool)> = match rows.split_first() {
                Some((header, data)) if !data.is_empty() => data
                    .iter()
                    .enumerate()
                    .map(|(row, line)| (format!("{DOWNLOAD_SOURCE}{index}:{row}"), format!("{header}\n{line}"), false))
                    .collect(),
                _ => vec![(format!("{DOWNLOAD_SOURCE}{index}"), download.text.clone(), download.complete)],
            };
            let heading = if download.complete {
                format!("Downloaded file: {}", download.name)
            } else {
                format!("Downloaded file: {}, of which the server sent only part", download.name)
            };
            for (source_id, piece, complete_source) in pieces {
                let start = offset;
                text.push_str(&piece);
                offset += text::len(&piece);
                blocks.push(Block {
                    source_id,
                    source_url: Some(download.url.clone()),
                    complete_source,
                    kind: if table { BlockKind::Table } else { BlockKind::Paragraph },
                    frame_id: None,
                    start: int(start),
                    end: int(offset),
                    heading_path: vec![heading.clone()],
                    control_context: None,
                    href: None,
                    links: Vec::new(),
                    whole_record: false,
                    bold: false,
                    item_place: None,
                    item_path: Vec::new(),
                    in_viewport: false,
                    fields: Vec::new(),
                    between: None,
                    from_control: false,
                });
                text.push_str("\n\n");
                offset += 2;
            }
        }
        Ok(Capture {
            url,
            title,
            captured_at: DateTime::now_utc(),
            sha256: sha256_hex(&text),
            text,
            blocks,
            inaccessible_frames: int(self.unread_frames(&coverage)?.len()),
            masked: Vec::new(),
            advice,
            controls: Vec::new(),
            viewport: None,
        }
        .with_document_title())
    }

    // -- reads of the live page -------------------------------------------------------------------------------

    pub async fn redrawn(
        &self,
        observation: &Observation,
        timeout_seconds: f64,
        target_id: Option<&str>,
    ) -> Result<bool, BrowserError> {
        self.session.check_access().await?;
        let Some(last) = self.last() else { return Ok(false) };
        if last.page_key != observation.page_key || self.session.pending_dialog().is_some() {
            return Ok(false);
        }
        let (session_id, ids): (String, Vec<i64>) = match target_id {
            Some(target_id) => {
                let Some(target) = last.controls.get(target_id) else { return Ok(false) };
                (target.0.clone(), vec![target.2])
            }
            None => {
                let session_id = self.session.active_session_id()?;
                let mut ids: Vec<i64> =
                    last.controls.values().filter(|(sid, ..)| *sid == session_id).map(|(_, _, id, _)| *id).collect();
                ids.sort_unstable();
                (session_id, ids)
            }
        };
        if ids.is_empty() {
            return Ok(false);
        }
        // The comparison `act` makes, `registry.guard` against the guard observed, in the frame that observed it. A
        // changed or vanished control, or a new document, is a redraw.
        let check = format!(
            "(ids => {{ const r = window.__fastbrowse; if (!r?.observed) return true; \
             return ids.some(id => r.observed.has(id) && r.guardKey(r.nodes.get(id), id) !== r.observed.get(id)); }})({})",
            py_json(&json!(ids))
        );
        // One renderer call hears every change: the page's own mutations say when to look again, and the time given
        // only ends the watch.
        let watch = format!(
            "new Promise(resolve => {{ const r = window.__fastbrowse; if (!r?.observed) {{ resolve(true); return; }} \
             const changed = () => {check}; \
             const stop = moved => {{ observer.disconnect(); r.nativeClearTimeout(timer); resolve(moved); }}; \
             const look = () => {{ let moved = true; try {{ moved = changed(); }} catch {{}} \
             if (moved) stop(true); }}; \
             const observer = new MutationObserver(look); \
             observer.observe(document, {{childList: true, subtree: true, attributes: true, characterData: true}}); \
             const timer = r.nativeSetTimeout(() => stop(false), {}); look(); }})",
            py_float(timeout_seconds * 1000.0),
        );
        let Ok(changed) = self.evaluate(&session_id, &watch).await else {
            // A navigation destroys the context mid-check; `act` refuses the old controls on its own.
            return Ok(false);
        };
        if truthy(&changed) {
            let _ = self.changed_since("", None).await;
            return Ok(true);
        }
        Ok(false)
    }

    /// Capture the active tab, bringing it to the front only if a tab behind another produces no frame.
    ///
    /// An idle tab behind another composites nothing new, so a capture can wait many seconds, while activating always
    /// yields a frame at once. Screenshots are rare (recovery and uncertain completion), so a foreground run moves
    /// focus only when it has to. A background run never does: its tab is kept painting by a cast, which is restarted
    /// if a capture stalls, and a tab that still paints nothing has no screenshot.
    pub async fn screenshot(&self) -> Result<Vec<u8>, BrowserError> {
        self.shot(None).await
    }

    /// The box control `id` of the last observation sits in, captured as `screenshot` captures the viewport and under
    /// the same refusals, or None when the control is gone, in another frame or out of view.
    pub async fn drawing(&self, id: &str) -> Result<Option<Vec<u8>>, BrowserError> {
        let Some(edges) = self.edges(&[id.to_string()]).await?.shift_remove(id) else { return Ok(None) };
        self.shot(Some(edges)).await.map(Some)
    }

    async fn shot(&self, clip: Option<Edges>) -> Result<Vec<u8>, BrowserError> {
        self.session.assert_clear().await?;
        if self.session.grant().is_some() {
            return Err(BrowserError::ScreenshotsUnavailable(
                "screenshots are unavailable for scoped documents".into(),
            ));
        }
        if self.session.images_held() {
            return Err(BrowserError::ScreenshotsUnavailable(
                "screenshots are withheld: the run holds an address credential, which a page can paint".into(),
            ));
        }
        // The model reads the page, not the agent's own cursor drawn over it.
        match &self.cursor {
            Some(cursor) => cursor.hidden(self.capture_screenshot(clip)).await.unwrap_or_else(|| {
                Err(BrowserError::ScreenshotsUnavailable(
                    "the agent's cursor could not be taken out of the page".into(),
                ))
            }),
            None => self.capture_screenshot(clip).await,
        }
    }

    async fn capture_screenshot(&self, clip: Option<Edges>) -> Result<Vec<u8>, BrowserError> {
        let client = self.session.client()?;
        let session_id = self.session.active_session_id()?;
        let metrics = client.send("Page.getLayoutMetrics", json!({}), Some(&session_id)).await?;
        let params = match clip {
            Some(edges) => clip_params(&metrics, &edges),
            None => screenshot_params(&metrics),
        };
        let capture = client.send("Page.captureScreenshot", params, Some(&session_id));
        tokio::pin!(capture);
        let shot = match timeout(secs(SCREENSHOT_WAIT_SECONDS), &mut capture).await {
            Ok(shot) => shot?,
            Err(_) => {
                if self.session.wake().await? {
                    capture.await?
                } else {
                    match timeout(secs(SCREENSHOT_STALL_SECONDS), &mut capture).await {
                        Ok(shot) => shot?,
                        Err(_) => {
                            return Err(BrowserError::ScreenshotsUnavailable(
                                "the tab painted no frame to capture".into(),
                            ));
                        }
                    }
                }
            }
        };
        BASE64
            .decode(shot["data"].as_str().unwrap_or_default().as_bytes())
            .map_err(|_| BrowserError::failed("Page.captureScreenshot/Error", "Page.captureScreenshot failed (Error)"))
    }

    pub async fn origin(&self) -> Result<String, BrowserError> {
        self.reread(|| self.origin_once()).await
    }

    async fn origin_once(&self) -> Result<String, BrowserError> {
        // An observation already reading again calls this, so it reads once rather than nesting a second allowance.
        let (href, address) = self.located_once().await?; // refuses a document outside the grant before its origin is read
        // Chrome's error page for an empty-body error status has its own opaque origin, so the page's origin is the
        // one of the address it stands in for, or `address()` and `origin()` would disagree.
        if href != address {
            return Ok(origin_of(&address).unwrap_or_else(|| "null".to_owned()));
        }
        let raw = self.evaluate(&self.session.active_session_id()?, "location.origin").await?;
        Ok(value_str(&raw))
    }

    pub async fn address(&self) -> Result<String, BrowserError> {
        self.reread(|| self.address_once()).await
    }

    async fn address_once(&self) -> Result<String, BrowserError> {
        Ok(self.located_once().await?.1)
    }

    /// The document's own `location.href` and the address the page stands for, refused outside the grant.
    async fn located_once(&self) -> Result<(String, String), BrowserError> {
        self.session.check_access().await?;
        let session_id = self.session.active_session_id()?;
        let href = value_str(&self.evaluate(&session_id, "location.href").await?);
        let address = self.session.page_address(&session_id, href.clone());
        if let Some(grant) = self.session.grant()
            && !address.is_empty()
            && !grant.allows(&address)
        {
            return Err(BrowserError::OriginNotAllowed);
        }
        Ok((href, address))
    }

    /// Whether the current URL or document differs, without indexing the page's controls again.
    pub async fn document_changed(&self, observation: &Observation) -> Result<bool, BrowserError> {
        self.session.check_access().await?;
        let dialog = self.session.pending_dialog();
        if dialog.is_some() || observation.dialog.is_some() {
            return Ok(dialog != observation.dialog);
        }
        let session_id = self.session.active_session_id()?;
        match self.evaluate(&session_id, "[location.href, String(performance.timeOrigin)]").await {
            // The document this asks about was replaced while it asked, which is the answer.
            Err(BrowserError::ContextLost(_)) => Ok(true),
            Err(error) => Err(error),
            Ok(Value::Array(read)) if read.len() == 2 => {
                Ok(self.session.page_address(&session_id, value_str(&read[0])) != observation.url
                    || value_str(&read[1]) != observation.document_key)
            }
            Ok(_) => Err(act::bad("tuple[str, str]")),
        }
    }

    async fn document_response(&self) -> Result<DocumentResponse, BrowserError> {
        // Page scripts can replace timing APIs; the read world has the browser's own, which the page cannot reach.
        let session_id = self.session.active_session_id()?;
        let read = "(() => { const navigation = performance.getEntriesByType('navigation')[0]; \
                    return {url: location.href, document_key: String(performance.timeOrigin), \
                    entry: navigation?.name ?? null, status: navigation?.responseStatus || null}; })()";
        let raw = self.evaluate(&session_id, read).await?;
        Ok(self.answered(&session_id, parse(raw, "_DocumentResponse")?))
    }

    /// A status read as the document it names: the status counts only when the navigation entry is that document's
    /// own address, as a same-document move to another address leaves the entry naming the first.
    fn answered(&self, session_id: &str, read: StatusRead) -> DocumentResponse {
        let url = self.session.page_address(session_id, read.url);
        let page = |address: &str| address.split('#').next().unwrap_or_default().to_owned();
        let own = read.entry.as_deref().is_some_and(|entry| page(entry) == page(&url));
        DocumentResponse { url, response_status: read.status.filter(|_| own), document_key: read.document_key }
    }

    /// The HTTP status the current document was served with, or None when the browser does not say.
    pub async fn response_status(&self) -> Result<Option<i64>, BrowserError> {
        self.session.assert_clear().await?;
        Ok(self.reread(|| self.document_response()).await?.response_status)
    }

    /// Navigate the active tab and wait until its document is usable.
    ///
    /// Waiting for `complete` also waits on every image and tracker, which behind a proxy can outlast the page
    /// becoming interactive, so the wait is for an interactive document whose DOM has gone quiet instead. An
    /// interactive document can still be hydrating: Google Flights rewrote the text around its first control after
    /// the first observation, so the run's first click was refused as stale, and a read of a results page still
    /// "Loading results" had to be taken twice.
    ///
    /// `back_to` is the page BACK opens when this tab has no earlier entry on its site: a run that went straight to a
    /// deep address keeps the start page it skipped one BACK away without spending a load on it.
    pub async fn navigate(&self, url: &str, back_to: Option<&str>) -> Result<(), BrowserError> {
        self.navigate_within(url, LOAD_TIMEOUT_SECONDS, back_to).await
    }

    pub async fn navigate_within(
        &self,
        url: &str,
        load_timeout_seconds: f64,
        back_to: Option<&str>,
    ) -> Result<(), BrowserError> {
        self.session.check_access().await?;
        if let Some(grant) = self.session.grant()
            && !grant.allows(url)
        {
            return Err(BrowserError::OriginNotAllowed);
        }
        let mut session_id = self.session.active_session_id()?;
        if self.session.client()?.wedged(&session_id).await {
            // Page.navigate to a hung renderer waits behind its script, so the page is opened in a fresh tab whose
            // session starts with no deadlines. The hung tab is closed only when the run opened it: an attached
            // user's tab is left alone.
            let hung = self.session.active_target_id();
            let owned = self.session.owns(&hung);
            self.session.open_owned_tab("about:blank").await?;
            if owned {
                self.session.send("Target.closeTarget", json!({"targetId": hung}), None).await?;
            }
            session_id = self.session.active_session_id()?;
        }
        {
            let mut state = self.state.lock().unwrap();
            // A dialog the new document opens is not the last action's.
            state.marked = None;
            match back_to {
                None => state.back_to.remove(&session_id),
                Some(back_to) => state.back_to.insert(session_id.clone(), back_to.to_owned()),
            };
        }
        // A cloud browser's proxy drops a first connection now and then, or leaves a document loading, and a run that
        // never started was scored as a failed task. Chrome's error names (net::ERR_...) carry no page content, so
        // they are shown.
        let mut failure = "NavigationError".to_owned();
        let mut timed_out = false;
        for attempt in 0..NAVIGATE_ATTEMPTS {
            if attempt > 0 {
                sleep(secs(NAVIGATE_RETRY_SECONDS * f64::from(1u32 << (attempt - 1)))).await;
            }
            let downloads_before = self.session.downloads_settled();
            let denials_before = self.session.denials();
            let result = self
                .session
                .send("Page.navigate", json!({"url": url}), Some(&session_id))
                .await
                .map_err(|error| held_in_background(error, self.session.connection().foreground))?;
            if self.session.denials() != denials_before {
                // A redirect left the grant; retrying would only repeat it.
                return Err(BrowserError::OriginNotAllowed);
            }
            if let Some(error) = result["errorText"].as_str().filter(|e| !e.is_empty()) {
                // A link whose target is a file downloads it instead of navigating: Chrome aborts the document
                // navigation with ERR_ABORTED, but the intercept has already taken the bytes into the artifact sink
                // and the tab keeps its page. That is the navigation's whole purpose, not a failure.
                if error == ABORTED && self.session.download_settled(downloads_before, 3.0).await {
                    return Ok(());
                }
                // An error status with no body: the site answered, and Chrome committed its own page for the answer,
                // which `page_address` reads as the address asked for, with its status. It is a page like any error
                // page with a body, never retried here: the agent sees the status and decides what it means.
                if error != RESPONSE_CODE_FAILURE {
                    failure = if net_error(error) { error.to_owned() } else { "NavigationError".to_owned() };
                    timed_out = false;
                    continue;
                }
            }
            if self.ready(&session_id, load_timeout_seconds * f64::from(1u32 << attempt)).await? {
                // Unsettled by the deadline is still a usable page, and a redirect destroys the promise mid-wait.
                let _ = self.changed_since("", None).await;
                return Ok(());
            }
            failure = "TimeoutError".to_owned();
            timed_out = true;
        }
        // A timeout says nothing about the page's content; a caller with no step of its own yet needs the distinct
        // type, not this message, to tell a slow site or session from its own broken navigation. The address is the
        // caller's own, and a run that failed before its first step has no other record of where it was going.
        // Its credentials stay out: the error reaches the result and an embedder's logs before any redactor sees it.
        let message = format!("Page.navigate failed ({failure}) for {}", fastbrowse_core::safety::mask_address(url));
        if timed_out {
            return Err(BrowserError::NavigationTimeout(Failure::new(format!("Page.navigate/{failure}"), message)));
        }
        if failure.strip_prefix("net::ERR_").is_some_and(site_unreachable) {
            return Err(BrowserError::SiteUnreachable(Failure::new(format!("Page.navigate/{failure}"), message)));
        }
        Err(BrowserError::failed(format!("Page.navigate/{failure}"), message))
    }

    #[doc(hidden)]
    pub async fn ready(&self, session_id: &str, timeout_seconds: f64) -> Result<bool, BrowserError> {
        let deadline = Instant::now() + secs(timeout_seconds);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            // Page.navigate can answer before the new document has its own context, so this can run in the document
            // being replaced, and Chrome drops the promise with it ("Promise was collected"). Ask the new one.
            //
            // The page resolves the promise from its own `readystatechange`, and a document served with a CSP
            // `sandbox` that lacks `allow-scripts` (raw.githubusercontent.com does) runs no script, so it never would.
            // The browser reports the same moment as a lifecycle event, so that is raced against it: a page that can
            // run script answers in the one evaluation, one that cannot is ready when its document has loaded.
            let script = format!(
                "new Promise(resolve => {{ \
                     if (document.readyState !== 'loading') {{ resolve(document.readyState); return; }} \
                     const done = () => {{ if (document.readyState !== 'loading') finish(); }}; \
                     const finish = () => {{ clearTimeout(timer); \
                     document.removeEventListener('readystatechange', done); resolve(document.readyState); }}; \
                     const timer = setTimeout(finish, {}); \
                     document.addEventListener('readystatechange', done); }})",
                py_float(remaining.as_secs_f64() * 1000.0)
            );
            let state = tokio::select! {
                state = self.evaluate(session_id, &script) => state,
                loaded = self.document_loaded(remaining.as_secs_f64()) => {
                    return Ok(loaded);
                }
            };
            let state = match state {
                Err(BrowserError::ContextLost(_)) => {
                    sleep(secs(0.05)).await;
                    continue;
                }
                other => other?,
            };
            if state == "interactive" || state == "complete" {
                return Ok(true);
            }
        }
    }

    // -- settling ---------------------------------------------------------------------------------------------

    #[doc(hidden)]
    pub async fn fingerprint(&self) -> Result<String, BrowserError> {
        let result = self.evaluate(&self.session.active_session_id()?, &self.fingerprint_js).await?;
        Ok(value_str(&result))
    }

    /// Wait for the page to settle after an action, then report whether it changed.
    ///
    /// Settled is what the browser says: no navigation of the page is on its way, no frame in it is still loading its
    /// document, no fetch, XHR or script request started after `requests` (a `requests_mark`) is open, and the tasks
    /// the action queued have run. A frame a look does not read, an ad or one that shows nothing, holds none of this,
    /// and neither does an ad's request. A click that navigates has requested it by the time the input is answered, and a
    /// request a handler starts is reported before the reply to the read that follows. A quick-add cart redrew 0.5s
    /// after its DOM went quiet, and the run took the add for a click that did nothing and added the item again: its
    /// open request is what holds the settle now. A blocking JavaScript dialog freezes the renderer, and a read that fails
    /// mid-navigation is itself evidence of change. `SETTLE_SECONDS` bounds a page that never does any of this.
    ///
    /// `requests` is `None` after a load, whose own end is `ready`, so a request that never answers holds nothing. An
    /// action passes its mark even when it read no `before`: accepting a confirm is one, and the fetch it starts
    /// holds the settle, or the next observation reads the page before the handler that answers it has run.
    #[doc(hidden)]
    pub async fn changed_since(&self, before: &str, requests: Option<u64>) -> Result<bool, BrowserError> {
        let began = Instant::now();
        let mut ended = SettleEnded::default();
        let changed = self.settle_until(before, requests, &mut ended).await;
        self.session.0.trace.event("settle", || ended.fields(began.elapsed().as_secs_f64()));
        changed
    }

    async fn settle_until(
        &self,
        before: &str,
        requests: Option<u64>,
        ended: &mut SettleEnded,
    ) -> Result<bool, BrowserError> {
        let deadline = Instant::now() + secs(SETTLE_SECONDS);
        let dialog = self.session.wait_for_dialog();
        tokio::pin!(dialog);
        // A deadline reached while the page sat quiet and unchanged, waiting only on a request that never answered,
        // is a page the action left as it was; one reached while the page kept moving is a change.
        let mut unchanged = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                ended.by = "deadline";
                return Ok(!unchanged);
            }
            if self.session.pending_dialog().is_some() {
                ended.by = "dialog";
                return Ok(true);
            }
            // Taken before the read: a request that finishes while the page is read bumps it, and its handler's redraw
            // emits no lifecycle event of its own, so the page is read again rather than judged unchanged.
            let mark = self.lifecycle_mark();
            if self.session.navigating() {
                unchanged = false;
                ended.held_by = Some("navigating");
                ended.holders = vec![];
                let waiting = Instant::now();
                tokio::select! {
                    () = &mut dialog => {
                        ended.by = "dialog";
                        return Ok(true);
                    }
                    _ = self.wait_for_lifecycle(mark, remaining.as_secs_f64()) => {}
                }
                ended.navigating += waiting.elapsed().as_secs_f64();
                continue;
            }
            // Decorative mutations may never become quiet. Bound this wait like a progress indicator,
            // then compare the fingerprint while the outer deadline still bounds a stuck renderer.
            // The frames' areas are asked beside the read, under the same dialog and deadline, and after every read: a
            // frame attached since the last look may show nothing, and one hidden then may be shown now.
            let settled = async {
                let read = self.settle_read(remaining.as_secs_f64().min(SETTLE_LOADING_SECONDS)).await;
                self.session.find_unshown_frames().await;
                read
            };
            tokio::select! {
                () = &mut dialog => {
                    ended.by = "dialog";
                    return Ok(true);
                }
                () = sleep(remaining) => {
                    ended.by = "deadline";
                    return Ok(!unchanged);
                }
                out = settled => match out {
                    Ok((true, current, end)) => {
                        ended.reads += 1;
                        ended.page = Some(end);
                        let differs = current.as_deref() != Some(before);
                        // A load has its own end in `ready`; a request only holds an action. One that never
                        // answers, as on a page's first load, would otherwise hold every run to the deadline.
                        let mut held = self.session.settle_hold(requests, mark);
                        if self.session.navigating() {
                            held = Some(("navigating", vec![]));
                        }
                        let Some((held_by, holders)) = held else {
                            ended.by = "settled";
                            return Ok(differs);
                        };
                        ended.held_by = Some(held_by);
                        ended.holders = holders;
                        unchanged = !differs;
                    }
                    Ok((false, _, end)) => {
                        ended.reads += 1;
                        ended.page = Some(end);
                        ended.held_by = Some("unsettled");
                        ended.holders = vec![];
                        unchanged = false;
                    }
                    // Navigation destroys the promise with its execution context, which is itself a change, so a
                    // deadline reached here is not read as a page left as it was. Only this read is retried.
                    Err(_) => {
                        ended.held_by = Some("context_lost");
                        ended.holders = vec![];
                        unchanged = false;
                    }
                },
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.wait_for_lifecycle(mark, remaining.as_secs_f64()).await;
        }
    }

    /// The page's current lifecycle generation, to pass to `wait_for_lifecycle`.
    pub fn lifecycle_mark(&self) -> u64 {
        self.session.lifecycle_mark()
    }

    /// Wait for a lifecycle event newer than `mark`, returning whether one arrived before `seconds`.
    pub async fn wait_for_lifecycle(&self, mark: u64, seconds: f64) -> bool {
        self.session.wait_for_lifecycle(mark, seconds).await
    }

    /// Whether the document the active tab is navigating to has loaded within `seconds`, from the browser's own
    /// lifecycle events. Pends for good when no navigation is under way, so a read of an already loaded document is
    /// never preempted by it.
    async fn document_loaded(&self, seconds: f64) -> bool {
        if !self.session.navigating() {
            return std::future::pending().await;
        }
        let deadline = Instant::now() + secs(seconds);
        loop {
            // The mark is taken before the check, so the event that lands the document between them wakes the wait.
            let mark = self.session.lifecycle_mark();
            if !self.session.navigating() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.session.wait_for_lifecycle(mark, remaining.as_secs_f64()).await;
        }
    }

    #[doc(hidden)]
    pub async fn settled_fingerprint(&self) -> Result<(bool, Option<String>), BrowserError> {
        self.settled_within(SETTLE_SECONDS).await
    }

    /// One settle: a promise the page resolves once its own event stream says it has gone quiet, sampled for the
    /// fingerprint in the same evaluation.
    ///
    /// Waiting in the page is the whole change (#946). The document's mutation observer and input listeners stamp
    /// `registry.lastMutation`, so a page still writing resolves the promise later, on its own schedule, instead of
    /// this sending another read to find out whether the previous one is stale. A page that settles 30 ms after a
    /// click therefore costs one evaluation rather than one per sample, and the fingerprint walk that follows runs on
    /// a page that has stopped moving, so it is not repeated.
    ///
    /// `seconds` is the caller's remaining settle budget, and the promise answers at it with whatever state the page
    /// is in: an unsettled page is still a readable page. A hidden tab draws no frames, so it answers from one sample,
    /// as the poll it replaces did.
    pub async fn settled_within(&self, seconds: f64) -> Result<(bool, Option<String>), BrowserError> {
        let (stable, fingerprint, _) = self.settle_read(seconds).await?;
        Ok((stable, fingerprint))
    }

    /// One settle read: whether the page went quiet, its fingerprint, and the page's own record of why it answered
    /// (`settle_script`'s `end`).
    async fn settle_read(&self, seconds: f64) -> Result<(bool, Option<String>, String), BrowserError> {
        let script = self.settle_script(seconds);
        let session_id = self.session.active_session_id()?;
        // The page's own deadline timer ends the promise at `seconds`, but a document that runs no scripts (a CSP
        // `sandbox` without `allow-scripts`) fires no timer and no animation frame, and the evaluate then waited
        // out the command deadline. The same bound is held here, and the page is sampled once without waiting: a
        // page that cannot run a timer cannot be changing either.
        let result = match timeout(secs(seconds.max(0.0)), self.evaluate(&session_id, &script)).await {
            Ok(result) => result?,
            Err(_) => {
                let sample = format!(
                    "(() => {{ const s = ({})('fingerprint'); \
                     return [Boolean(s && s.ready), s && s.ready ? s.fingerprint : null, 'deadline']; }})()",
                    self.page_js
                );
                self.evaluate(&session_id, &sample).await?
            }
        };
        match result.as_array().map(Vec::as_slice) {
            Some([Value::Bool(stable), fingerprint, Value::String(end)])
                if fingerprint.is_string() || fingerprint.is_null() =>
            {
                Ok((*stable, fingerprint.as_str().map(str::to_owned), end.clone()))
            }
            _ => Err(BrowserError::failed(
                "script/shape",
                "page script returned an unexpected tuple[bool, str | None, str]",
            )),
        }
    }

    /// The page script for one settle: a promise the page resolves on its own frame and mutation events once the
    /// document is interactive, has not mutated for `SETTLE_QUIET_SECONDS`, shows no progress indicator (or has
    /// shown one for `SETTLE_LOADING_SECONDS`) and has run the timers and frame callbacks the action's input scheduled
    /// that are due before the deadline, then samples the fingerprint in the same call. `seconds` bounds it.
    ///
    /// The promise answers `[stable, fingerprint, end]`. `end` is the page's record of why it answered: `idle` when
    /// nothing moved after the input, so no quiet window was due, `quiet` once a mutation after the input had a quiet
    /// window behind it, `loading` for a progress indicator held past its bound, `deadline`, or `unwatched` for a page
    /// with no registry or a hidden tab. Nothing here acts on it: the `settle` trace event records it, and the integration
    /// tests read it from the CDP reply so they assert what the settle decided rather than how long the machine took.
    ///
    /// The `fastbrowse:settle` marker is what the integration test matches to count settle reads.
    fn settle_script(&self, seconds: f64) -> String {
        format!(
            "/* fastbrowse:settle */ new Promise(resolve => {{ const r = window.__fastbrowse; \
             const sample = {page_js}; \
             const finish = end => {{ const s = sample('fingerprint'); \
             resolve([Boolean(s && s.ready), s && s.ready ? s.fingerprint : null, end]); }}; \
             if (!r || document.hidden) {{ finish('unwatched'); return; }} \
             const started = performance.now(); const deadline = started + {deadline}; \
             const quiet = {quiet}; const loading = {loading}; \
             let settled = false, frameAt = 0; \
             const done = end => {{ if (settled) return; settled = true; r.nativeClearTimeout(timer); finish(end); }}; \
             const busy = () => {{ \
               for (const e of document.querySelectorAll('[aria-busy=\"true\"],[role=\"progressbar\"],progress')) {{ \
                 try {{ if (e.checkVisibility({{checkOpacity: true, checkVisibilityCSS: true}})) return true; }} catch {{}} \
               }} return false; }}; \
             const check = () => {{ \
               if (settled) return; const now = performance.now(); \
               const ready = document.readyState !== 'loading'; const held = busy(); \
               const last = r.lastMutation || 0; const input = r.inputAt ? r.inputAt() : 0; \
               const moved = last >= input; \
               const drawing = now - Math.max(last, input) < quiet; \
               const pending = Boolean(r.pendingBefore && r.pendingBefore(deadline, drawing)); \
               if (ready && !held && !pending && (!moved || now - last >= quiet) && frameAt >= last) \
                 return done(moved ? 'quiet' : 'idle'); \
               if (now >= deadline) return done('deadline'); \
               if (held && now - started >= loading) return done('loading'); \
               r.nativeRequestAnimationFrame(t => {{ frameAt = t; check(); }}); }}; \
             const timer = r.nativeSetTimeout(() => done('deadline'), {deadline}); \
             r.nativeRequestAnimationFrame(t => {{ frameAt = t; check(); }}); }})",
            page_js = self.page_js,
            deadline = py_float(seconds.max(0.0) * 1000.0),
            quiet = py_float(SETTLE_QUIET_SECONDS * 1000.0),
            loading = py_float(SETTLE_LOADING_SECONDS * 1000.0),
        )
    }

    // -- evaluation -------------------------------------------------------------------------------------------

    #[doc(hidden)]
    pub async fn evaluate(&self, session_id: &str, expression: &str) -> Result<Value, BrowserError> {
        let params = json!({"expression": expression, "returnByValue": true, "awaitPromise": true});
        // Every read the run makes is in the read world, on the browser's own built-ins.
        let run = |params: Value| self.session.evaluate_read(session_id, params);
        let mut out = run(params.clone()).await?;
        if out.get("exceptionDetails").is_some_and(|details| details.to_string().contains(SNAPSHOT_UNINSTALLED)) {
            // A document older than the session never ran the script that installs snapshot.js. The call threw as it
            // looked the function up, before doing anything, so it is made again once installed.
            let mut install = params.clone();
            install["expression"] = format!("void {}", self.session.snapshot().install).into();
            run(install).await?;
            out = run(params.clone()).await?;
        }
        if out.get("exceptionDetails").is_some_and(|details| details.to_string().contains(LISTENERS_UNREAD)) {
            // A look weighs pointer listeners through `getEventListeners`, which only an evaluate with the command
            // line API has, in the page's world only. That API also lends the page `$` and the rest while it runs, so
            // it gets an evaluate of its own, once per document, which keeps the function for every later look
            // (page_world.js `listeners`) and installs that script in a document that started before the run. The
            // function answers only for its own realm, so each same-process frame's page world reads its own too:
            // read from the parent alone, a frame's listened span was no control (#1312).
            let mark = |unique: Option<String>| async move {
                let script = self.session.snapshot();
                let function = &script.page_function;
                let mut mark = json!({
                    "expression": format!("typeof {function} === 'function' ? {function}('listeners') : null"),
                    "includeCommandLineAPI": true,
                    "returnByValue": true,
                });
                if let Some(unique) = unique {
                    mark["uniqueContextId"] = unique.into();
                }
                let marked = self.session.send("Runtime.evaluate", mark.clone(), Some(session_id)).await?;
                if marked["result"]["value"].is_null() && marked.get("exceptionDetails").is_none() {
                    // No expression can declare the script only where it is missing, so that takes a second evaluate.
                    mark["expression"] = format!("{} {function}('listeners')", script.page_declare).into();
                    self.session.send("Runtime.evaluate", mark, Some(session_id)).await?;
                }
                Ok::<_, BrowserError>(())
            };
            // A look that first touches a frame's document makes Chrome create that frame's page world, and reports it
            // before the look's own answer, so a look still unread after its marks has met a world it can mark now.
            // Chrome can also report a change only after that answer: an iframe that moved to its own process had its
            // world destroyed after a look that touched it, and a round that saw no new world gave up on a page whose
            // next look would have read. So a look still unread waits for the next world change, as long as a frame's
            // read may take, and looks again. Worlds are marked once each.
            let mut marked = std::collections::HashSet::new();
            let mut changed = self.session.worlds_changed();
            let deadline = Instant::now() + secs(FRAME_READ_SECONDS);
            loop {
                changed.borrow_and_update();
                let worlds: Vec<String> =
                    self.session.main_worlds(session_id).into_iter().filter(|world| !marked.contains(world)).collect();
                if worlds.is_empty() && marked.is_empty() {
                    mark(None).await?;
                    marked.insert(String::new());
                }
                // Sent together, so a page of many frames waits one round trip, not one per frame. A frame can go away
                // between the event and its call, which leaves it nothing to read.
                futures_util::future::join_all(worlds.iter().map(|world| mark(Some(world.clone())))).await;
                marked.extend(worlds);
                out = run(params.clone()).await?;
                if !out.get("exceptionDetails").is_some_and(|details| details.to_string().contains(LISTENERS_UNREAD))
                    || !matches!(timeout_at(deadline, changed.changed()).await, Ok(Ok(())))
                {
                    break;
                }
            }
        }
        if let Some(details) = out.get("exceptionDetails") {
            return Err(BrowserError::Script(exception_text(details)));
        }
        Ok(out["result"]["value"].take())
    }

    /// `_until_dialog`: `work`'s result, or `None` once a dialog blocks the page. Input and focus handlers can open a
    /// dialog before CDP answers, blocking every following renderer check. `work` is dropped then, which cancels its
    /// pending calls.
    #[doc(hidden)]
    pub async fn until_dialog<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::pin!(work);
        tokio::select! {
            out = &mut work => {
                if self.session.pending_dialog().is_some() {
                    return None;
                }
                Some(out)
            }
            () = self.session.wait_for_dialog() => None,
        }
    }
}

/// Where the evaluated script threw, as the line and column in the script, and what threw: the exception's CDP type and
/// subtype, and which of this layer's own sentinels it is (`snapshot not installed`, `listeners not read`, or
/// neither), so a `Script` failure names the branch that threw. Only CDP's closed enums are carried. Neither the
/// exception's description nor CDP's `text` is, and neither is its `className`: a page can throw from a getter it
/// replaced, and all three then hold the page's own text (`Uncaught (in promise) Error: ...` for a rejected promise).
fn exception_text(details: &Value) -> String {
    let position = match (details["lineNumber"].as_u64(), details["columnNumber"].as_u64()) {
        (Some(line), Some(column)) => format!("thrown at line {line}, column {column}"),
        _ => "thrown at an unknown position".to_string(),
    };
    let exception = &details["exception"];
    let kind = ["type", "subtype"]
        .iter()
        .filter_map(|key| exception[key].as_str().map(|value| format!("{key} {value}")))
        .collect::<Vec<_>>()
        .join(", ");
    let sentinel = [(SNAPSHOT_UNINSTALLED, "snapshot not installed"), (LISTENERS_UNREAD, "listeners not read")]
        .into_iter()
        .find_map(|(text, name)| details.to_string().contains(text).then_some(name))
        .unwrap_or("neither sentinel");
    let kind = if kind.is_empty() { "no exception object".to_string() } else { kind };
    format!("{position} ({kind}; {sentinel})")
}

/// Lift a browser failure to the variant the decision loop reads; the loop holds the page as `Arc<dyn Page>`.
/// The capture of the viewport `metrics` describe, shrunk only when its device pixels pass Jev's side, which a capture
/// does on a high density screen: Browser Use has started browsers at densities of 1.25 and 2, so 1120 wide can be 2240.
fn screenshot_params(metrics: &Value) -> Value {
    let size = |key: &str| {
        let viewport = &metrics[key];
        Some((viewport["clientWidth"].as_f64()?, viewport["clientHeight"].as_f64()?))
    };
    let side = f64::from(JEV_IMAGE_SIDE);
    match (size("visualViewport"), size("cssVisualViewport")) {
        (Some((pixels_wide, pixels_high)), Some((width, height))) if pixels_wide.max(pixels_high) > side => {
            // One short of the side, because the capture rounds its size up.
            let scale = (side - 1.0) / pixels_wide.max(pixels_high);
            let (x, y) = (&metrics["cssVisualViewport"]["pageX"], &metrics["cssVisualViewport"]["pageY"]);
            json!({"format": "png", "clip": {"x": x, "y": y, "width": width, "height": height, "scale": scale}})
        }
        _ => json!({"format": "png"}),
    }
}

/// The capture of the part of the viewport `metrics` describe that `edges` marks, as fractions of it, at the screen's
/// own density: only compared with another taken the same way, never shown to a model.
fn clip_params(metrics: &Value, edges: &Edges) -> Value {
    let viewport = &metrics["cssVisualViewport"];
    let number = |key: &str| viewport[key].as_f64().unwrap_or_default();
    let (width, height) = (number("clientWidth"), number("clientHeight"));
    json!({"format": "png", "clip": {
        "x": number("pageX") + edges.left * width,
        "y": number("pageY") + edges.top * height,
        "width": (edges.right - edges.left) * width,
        "height": (edges.bottom - edges.top) * height,
        "scale": 1,
    }})
}

fn seam<T>(result: Result<T, BrowserError>) -> PageResult<T> {
    result.map_err(Into::into)
}

impl Page for CdpPage {
    fn artifacts(&self) -> Vec<Artifact> {
        CdpPage::artifacts(self)
    }

    fn keep_capture<'a>(&'a self, name: &'a str, text: &'a str) -> BoxFuture<'a, PageResult<Option<Artifact>>> {
        Box::pin(async move {
            let sink = &self.session.0.artifact_sink;
            match sink.put(ArtifactKind::Capture, name, "text/plain; charset=utf-8", text.as_bytes()).await {
                Ok(artifact) => Ok(Some(artifact)),
                Err(error) => Err(fastbrowse_core::page::BrowserError::failed(
                    "artifact/keep",
                    format!("keeping {name}: {error}"),
                )),
            }
        })
    }

    fn keep_screenshot<'a>(&'a self, name: &'a str, png: &'a [u8]) -> BoxFuture<'a, PageResult<Option<Artifact>>> {
        Box::pin(async move {
            let sink = &self.session.0.artifact_sink;
            match sink.put(ArtifactKind::Screenshot, name, "image/png", png).await {
                Ok(artifact) => Ok(Some(artifact)),
                Err(error) => Err(fastbrowse_core::page::BrowserError::failed(
                    "artifact/keep",
                    format!("keeping {name}: {error}"),
                )),
            }
        })
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async move { seam(CdpPage::observe(self).await) })
    }

    fn glance(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async move { seam(CdpPage::glance(self).await) })
    }

    fn document_changed<'a>(&'a self, observation: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async move { seam(CdpPage::document_changed(self, observation).await) })
    }

    fn navigate<'a>(&'a self, url: &'a str, back_to: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        Box::pin(async move { seam(CdpPage::navigate(self, url, back_to).await) })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        Box::pin(async move { seam(CdpPage::capture(self).await) })
    }

    fn act<'a>(&'a self, action: &'a Action, observation: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        Box::pin(async move { seam(CdpPage::act(self, action, observation).await) })
    }

    fn wait<'a>(
        &'a self,
        action: &'a Action,
        observation: &'a Observation,
        seconds: f64,
    ) -> BoxFuture<'a, PageResult<ActResult>> {
        Box::pin(async move { seam(CdpPage::wait(self, action, observation, seconds).await) })
    }

    fn redrawn<'a>(
        &'a self,
        observation: &'a Observation,
        timeout_seconds: f64,
        target_id: Option<&'a str>,
    ) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async move { seam(CdpPage::redrawn(self, observation, timeout_seconds, target_id).await) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async move { seam(CdpPage::screenshot(self).await) })
    }

    fn pictures<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, PageResult<IndexMap<String, Edges>>> {
        Box::pin(async move { seam(CdpPage::pictures(self, ids).await) })
    }

    fn edges<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, PageResult<IndexMap<String, Edges>>> {
        Box::pin(async move { seam(CdpPage::edges(self, ids).await) })
    }

    fn drawing<'a>(&'a self, id: &'a str) -> BoxFuture<'a, PageResult<Option<Vec<u8>>>> {
        Box::pin(async move { seam(CdpPage::drawing(self, id).await) })
    }

    fn reveal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, PageResult<()>> {
        Box::pin(async move { seam(CdpPage::reveal(self, id).await) })
    }

    fn withhold_frames(&self, withheld: bool) {
        CdpPage::withhold_frames(self, withheld);
    }

    fn hold_images(&self) {
        self.session.hold_images();
    }

    fn hand_over_tab(&self) {
        self.session.hand_over_active_tab();
    }

    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        Box::pin(async move { seam(CdpPage::address(self).await) })
    }

    fn active_url(&self) -> BoxFuture<'_, PageResult<Option<String>>> {
        Box::pin(
            async move { seam(self.session.active_url().await.map(|url| Some(url).filter(|url| !url.is_empty()))) },
        )
    }

    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async move { seam(CdpPage::response_status(self).await) })
    }

    fn lifecycle_mark(&self) -> u64 {
        CdpPage::lifecycle_mark(self)
    }

    fn wait_for_lifecycle(&self, mark: u64, seconds: f64) -> BoxFuture<'_, bool> {
        Box::pin(CdpPage::wait_for_lifecycle(self, mark, seconds))
    }

    fn captcha_solve(&self) -> Option<CaptchaSolve> {
        self.session.captcha_solve()
    }

    fn loading(&self) -> Option<f64> {
        self.session.loading_left()
    }
}

/// `str(raw) if raw is not None else ""`, for the strings the page reports.
fn value_str(raw: &Value) -> String {
    match raw {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// `_NET_ERROR.fullmatch`: `net::ERR_[A-Z_]+`.
fn net_error(error: &str) -> bool {
    error
        .strip_prefix("net::ERR_")
        .is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
}

/// A CSV text's records in order, blank lines left out. A newline inside a quoted field belongs to its record.
fn csv_rows(text: &str) -> Vec<&str> {
    let (mut rows, mut start, mut quoted) = (Vec::new(), 0, false);
    for (at, character) in text.char_indices() {
        match character {
            '"' => quoted = !quoted,
            '\n' if !quoted => {
                rows.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    rows.push(&text[start..]);
    rows.into_iter().map(|row| row.strip_suffix('\r').unwrap_or(row)).filter(|row| !row.trim().is_empty()).collect()
}

/// A run that is not `--foreground` opens its tab behind the window's current one, and a browser profile can hold such
/// a tab's navigation until the command deadline: a signed-in Chrome held aliexpress.com for 63 s in the background and
/// 0.6 s in front (#771). The failure says so, since nothing else points at the option.
fn held_in_background(error: BrowserError, foreground: bool) -> BrowserError {
    match error {
        BrowserError::PageUnresponsive(Failure { reason, message }) if !foreground => {
            BrowserError::PageUnresponsive(Failure::new(
                reason,
                format!(
                    "{message}. The tab was opened behind the window's current tab, where a browser profile can hold a \
                 navigation; --foreground opens it in front"
                ),
            ))
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A signed-in profile held a background tab's Page.navigate to aliexpress.com for 63 s while the same tab in front
    // loaded in 0.6 s (#771), and the run ended unavailable with nothing pointing at --foreground.
    #[test]
    fn a_navigation_held_in_a_background_tab_names_the_foreground_option() {
        let held = BrowserError::PageUnresponsive(Failure::new(
            "Page.navigate/deadline",
            "Page.navigate exceeded its command deadline",
        ));
        let told = held_in_background(held.clone(), false).to_string();
        assert!(matches!(held_in_background(held.clone(), false), BrowserError::PageUnresponsive(_)));
        assert!(told.contains("--foreground"), "{told}");
        assert_eq!(held_in_background(held.clone(), true).to_string(), held.to_string());
        let other = BrowserError::ContextLost("c".into());
        assert_eq!(held_in_background(other.clone(), false).to_string(), other.to_string());
    }

    #[test]
    fn same_origin_needs_http_and_matching_ports() {
        assert!(same_http_origin("https://a.test/x", "https://a.test:443/y"));
        assert!(!same_http_origin("about:blank", "https://a.test/"));
        assert!(!same_http_origin("http://a.test/", "https://a.test/"));
        assert!(!same_http_origin("http://a.test:8080/", "http://a.test/"));
        assert!(same_http_origin("http://A.test/", "http://a.TEST/z"));
    }

    #[test]
    fn a_capture_past_jevs_side_is_shrunk_to_fit_and_any_other_is_left_alone() {
        let metrics = |pixels: (u32, u32)| {
            json!({
                "visualViewport": {"clientWidth": pixels.0, "clientHeight": pixels.1},
                "cssVisualViewport": {"pageX": 0, "pageY": 40, "clientWidth": 1120, "clientHeight": 534},
            })
        };
        assert_eq!(screenshot_params(&metrics((1400, 668))), json!({"format": "png"}));
        assert_eq!(screenshot_params(&json!({})), json!({"format": "png"}));
        let shrunk = screenshot_params(&metrics((2240, 1068)));
        let scale = shrunk["clip"]["scale"].as_f64().unwrap();
        assert!(2240.0 * scale <= f64::from(JEV_IMAGE_SIDE));
        assert_eq!(shrunk["clip"]["width"], 1120.0);
        assert_eq!(shrunk["clip"]["y"], 40);
    }

    #[test]
    fn a_certificate_or_tls_failure_is_the_site_giving_nothing() {
        assert!(site_unreachable("CERT_AUTHORITY_INVALID"));
        assert!(site_unreachable("CERT_DATE_INVALID"));
        assert!(site_unreachable("SSL_PROTOCOL_ERROR"));
        assert!(site_unreachable("CONNECTION_REFUSED"));
        // A mistyped address, and every error that says nothing about the site, stay a plain failure.
        assert!(!site_unreachable("NAME_NOT_RESOLVED"));
        assert!(!site_unreachable("ABORTED"));
    }

    fn frame(key: &str, url: &str, viewport: &str, offscreen: &str) -> (String, FrameObservation<Snapshot>) {
        let raw: Snapshot = serde_json::from_value(json!({
            "url": url, "title": "", "viewport_text": viewport, "offscreen_text": offscreen,
            "document_key": "", "controls": [], "page_key": "", "guards": {}, "retarget_keys": {},
        }))
        .expect("snapshot");
        (key.to_owned(), FrameObservation { frame_id: None, session_id: String::new(), raw: Arc::new(raw) })
    }

    /// Two frames keep a selection; the one holding focus is the one a key acts on, whatever their order (#1574).
    #[test]
    fn the_selection_told_is_the_pages_then_the_focused_frames() {
        let selecting = |key: &str, selection: &str, focused: bool| {
            let (key, mut observed) = frame(key, "https://pay.test/", "", "");
            let raw = Arc::get_mut(&mut observed.raw).expect("unshared");
            (raw.selection, raw.selection_focused) = (Some(selection.into()), focused);
            (key, observed)
        };
        let frames = vec![selecting("f1", "Old", false), selecting("f2", "New", true)];
        let text = |frames: &[_]| told_selection(frames).map(|(text, _)| text);
        assert_eq!(text(&frames).as_deref(), Some("New"));
        let unfocused = vec![selecting("f1", "Old", false), selecting("f2", "New", false)];
        assert_eq!(text(&unfocused).as_deref(), Some("Old"));
        let with_page = vec![selecting("f2", "New", true), selecting(MAIN, "Page", false)];
        assert_eq!(text(&with_page).as_deref(), Some("Page"));
        assert_eq!(told_selection(&[frame(MAIN, "https://shop.test/", "", "")]), None);
        // A frame's place carries the frame's key, the page's does not.
        let placed = |key: &str| {
            let (key, mut observed) = selecting(key, "same", true);
            Arc::get_mut(&mut observed.raw).expect("unshared").selection_place = Some("[1,2]".into());
            (key, observed)
        };
        assert_eq!(told_selection(&[placed("f1")]).map(|(_, place)| place).as_deref(), Some("f1:[1,2]"));
        assert_eq!(told_selection(&[placed(MAIN)]).map(|(_, place)| place).as_deref(), Some("[1,2]"));
    }

    #[test]
    fn frame_text_puts_the_page_first_and_labels_each_frame_by_origin() {
        let frames = vec![
            frame("f1", "https://pay.test:8443/card?token=SECRET#x", "Card declined", "Help"),
            frame(MAIN, "https://shop.test/", "Checkout", ""),
            frame("f2", "https://ads.test/", "  \n ", ""),
            frame("f3", "about:srcdoc", "Embedded words", ""),
        ];
        let viewport = frame_text(&frames, Snapshot::viewport);
        assert_eq!(
            viewport,
            "Checkout\n\n[Frame: https://pay.test:8443]\nCard declined\n\n[Frame: embedded page]\nEmbedded words"
        );
        assert!(!viewport.contains("token") && !viewport.contains("/card"));
        // A page with no text of its own starts with the first frame's label.
        assert_eq!(frame_text(&frames, Snapshot::offscreen), "[Frame: https://pay.test:8443]\nHelp");
    }

    #[test]
    fn a_script_failure_names_where_it_threw_and_never_the_exception_message() {
        let thrown = json!({"text": "Uncaught (in promise) Error: page text", "lineNumber": 3, "columnNumber": 7,
            "exception": {"type": "object", "subtype": "error", "className": "page text",
                "description": "TypeError: page text"}});
        assert_eq!(
            exception_text(&thrown),
            "thrown at line 3, column 7 (type object, subtype error; neither sentinel)"
        );
        assert_eq!(
            exception_text(&json!({"text": "Uncaught (in promise) Error: page text"})),
            "thrown at an unknown position (no exception object; neither sentinel)"
        );
    }

    #[test]
    fn a_script_failure_names_the_sentinel_that_threw() {
        let thrown = |message: &str| {
            json!({"lineNumber": 1, "columnNumber": 2,
                "exception": {"type": "object", "subtype": "error", "description": message}})
        };
        assert!(exception_text(&thrown(LISTENERS_UNREAD)).ends_with("listeners not read)"));
        assert!(exception_text(&thrown(SNAPSHOT_UNINSTALLED)).ends_with("snapshot not installed)"));
        assert!(!exception_text(&thrown(LISTENERS_UNREAD)).contains(LISTENERS_UNREAD));
    }

    #[test]
    fn net_errors_are_matched_whole() {
        assert!(net_error("net::ERR_EMPTY_RESPONSE"));
        assert!(!net_error("net::ERR_"));
        assert!(!net_error("Cannot navigate to invalid URL"));
    }
}
