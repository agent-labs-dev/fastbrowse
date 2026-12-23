//! A page read straight off the network, with no browser behind it.
//!
//! A run that only needs to read a page pays for a browser it never uses: a Chrome that takes seconds to start, a
//! navigation that waits for scripts, and an index of controls nobody clicks. So a browserless run fetches the
//! document, turns its markup into the same `Capture` blocks a browser capture produces, and lets the rest of the run
//! read and cite it unchanged.
//!
//! A link is followed the same way, so a run that only walks from one document to another stays off a browser. What
//! it cannot do is act: a fetched document's form controls are offered as what the page has, and pixels are not
//! rendered, so a step that would fill or press one ends the run as blocked with the reason rather than pretending.
//! Anything a page builds with scripts is likewise invisible here, and a document with no readable text is read as
//! exactly that: [`NotFetched`], with the browser left as the only reader.

pub mod cookies;
pub mod html;

use std::borrow::Cow;
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use encoding_rs::{Encoding, UTF_8};
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};

use fastbrowse_browser::session::{CheckAccess, check_browser_access};
use fastbrowse_browser::urlsplit::urlsplit;
use fastbrowse_clients::http::Http;
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{Artifact, Link, Operation, StepOutcome};
use fastbrowse_core::origins::origin_of;
use fastbrowse_core::page::{
    ActResult, Action, Block, BlockKind, BrowserError, Capture, Control, Observation, Page, PageResult, PathItem, Tab,
    Unread,
};
use fastbrowse_core::py::datetime::DateTime;
use fastbrowse_core::py::{sha256_hex, text};

use cookies::{Cookie, Jar};
use html::{Found, Frame, FrameDocument, Markup, clean, join, read};

/// A page that never finishes arriving would hold a run for its whole deadline, so the read is bounded.
const TIMEOUT_SECONDS: f64 = 15.0;
/// A body past this is left to the browser rather than held in memory, before or after its content coding is removed.
/// It is the one point where a browserless read hands over by size.
const MAX_BYTES: usize = 5 * 1024 * 1024;
/// A redirect chain longer than this is a loop or a tracker maze, and the browser is the reader for both.
const MAX_REDIRECTS: usize = 10;
const HTML_TYPES: [&str; 2] = ["text/html", "application/xhtml+xml"];
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];
/// The frames of one page whose documents are read into it. A browser capture reads every frame it can reach; past
/// this, a page of embeds would cost a request each, and the rest are counted as left out.
const MAX_FRAMES: usize = 4;

/// The document cannot be read without a browser. The message says why, and never quotes page text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFetched(pub String);

impl std::fmt::Display for NotFetched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFetched {}

fn refused(message: impl Into<String>) -> NotFetched {
    NotFetched(message.into())
}

/// How much of a page's reading order a fetched page counts as one screen, in characters. A fetched page has no layout,
/// yet sent whole a Hacker News thread was 222k tokens in every turn of the driver (#1768), so it is cut into screens as
/// a browser lays a page out, and the driver is shown its first screen and the next, the rest named and read on request.
/// This is what the run's 1280x900 browser window shows of running text: about 36 lines of 100 characters.
const SCREEN_CHARS: i64 = 36 * 100;

/// The screen of the reading order a block starting at `start` is on.
fn screen_of(start: i64) -> i32 {
    i32::try_from(start / SCREEN_CHARS).unwrap_or(i32::MAX)
}

/// The code points of the reading order `screen` holds. The last screen can end past the text.
fn viewport_at(screen: i32) -> (i64, i64) {
    let start = i64::from(screen) * SCREEN_CHARS;
    (start, start + SCREEN_CHARS)
}

/// The screens some of `block` is on: placed on its first alone, a paragraph of several screens was no part of the
/// later ones, and as the page's last block it kept the page from scrolling past its start.
fn screens_of(block: &Block) -> std::ops::RangeInclusive<i32> {
    screen_of(block.start)..=screen_of(block.start.max(block.end - 1))
}

/// Each control placed on the screen of the block it was read before (`places`), as a browser capture places a control
/// by where it is drawn: placed nowhere, every control of a fetched page was listed in every turn.
fn place_controls(capture: &Capture, controls: &mut [Control], places: &[usize]) {
    let blocks: Vec<&Block> = capture.blocks.iter().filter(|block| block.kind != BlockKind::DocumentTitle).collect();
    for (control, place) in controls.iter_mut().zip(places) {
        let start = blocks.get(*place).map_or(text::len(&capture.text) as i64, |block| block.start);
        control.screen = screen_of(start);
        control.offscreen = control.screen != 0;
    }
}

/// The fetched blocks as a `Capture`, with the spans and hash a quote is validated against. The blocks on its first
/// screen are the ones in its viewport.
fn capture(url: &str, title: String, found: Vec<Found>, unread_frames: usize) -> Capture {
    let mut text_out = String::new();
    let mut captured = Vec::with_capacity(found.len());
    let mut offset = 0;
    let mut advice = Vec::new();
    for block in found {
        let start = offset;
        advice.extend(block.advice.iter().map(|(from, to)| (start as i64 + from, start as i64 + to)));
        offset += text::len(&block.text);
        text_out.push_str(&block.text);
        text_out.push_str("\n\n");
        captured.push(Block {
            source_id: format!("fetch/:{}", captured.len()),
            source_url: None,
            complete_source: false,
            kind: block.kind,
            frame_id: block.frame_id,
            start: start as i64,
            end: offset as i64,
            heading_path: block.heading_path,
            control_context: None,
            href: block.href,
            links: Link::locate(&block.text, start as i64, &block.links),
            whole_record: block.whole_record,
            // Type weight is the stylesheet's, which a fetched document is not rendered with.
            bold: false,
            item_place: block.item_place,
            item_path: block.item_path,
            in_viewport: screen_of(start as i64) == 0,
            fields: block.fields.into_iter().map(|field| field.shifted(start as i64)).collect(),
            between: None,
            from_control: false,
        });
        offset += 2;
    }
    Capture {
        url: url.to_string(),
        title,
        captured_at: DateTime::now_utc(),
        sha256: sha256_hex(text_out.as_bytes()),
        text: text_out,
        blocks: captured,
        // A frame whose document was not read is missing from this read like a frame a browser could not reach: a
        // reader told nothing is missing would take the page without it as the whole page.
        inaccessible_frames: unread_frames as i64,
        masked: Vec::new(),
        advice,
        controls: Vec::new(),
        viewport: Some(viewport_at(0)),
    }
    .with_document_title()
}

/// Refuse an address that is not a document this may read, naming the reason.
///
/// Credentials in the address are refused rather than dropped: `https://user:pass@host` would otherwise be fetched as
/// an anonymous request and reported as the document that address serves.
pub fn eligible(url: &str, allowed_origins: Option<&[String]>) -> Result<(), NotFetched> {
    let (scheme, netloc, ..) = urlsplit(url);
    if scheme != "http" && scheme != "https" {
        let named = if scheme.is_empty() { "that" } else { &scheme };
        return Err(refused(format!("{named} is not an address a browserless run can fetch")));
    }
    if netloc.contains('@') {
        return Err(refused("an address carrying credentials is not fetched; the run would read it signed out"));
    }
    outside(url, allowed_origins, "")
}

fn outside(url: &str, allowed_origins: Option<&[String]>, lead: &str) -> Result<(), NotFetched> {
    let origin = origin_of(url).unwrap_or_default();
    match allowed_origins {
        Some(allowed) if !allowed.contains(&origin) => {
            Err(refused(format!("{lead}{origin} is outside the origins this run may read")))
        }
        _ => Ok(()),
    }
}

/// The body as text, by the WHATWG Encoding Standard: a byte order mark first, then the charset the response names, then
/// for HTML the one a `<meta>` names, and UTF-8 when nothing names one. A label the standard does not know is ignored,
/// as a browser ignores it, and bytes the encoding cannot map read as U+FFFD.
fn decode(content_type: &str, body: &[u8], html_document: bool) -> String {
    let named = html::charset_parameter(content_type).and_then(|label| Encoding::for_label(label.as_bytes()));
    let encoding = named.or_else(|| html_document.then(|| html::meta_charset(body)).flatten()).unwrap_or(UTF_8);
    encoding.decode(body).0.into_owned()
}

/// The body with its content coding removed, bounded by what it decodes to: a small body can inflate to far more than
/// a text read takes, and that is refused before it fills memory. A coding outside the two asked for is not text.
fn decoded<'a>(coding: Option<&str>, body: &'a [u8]) -> Result<Cow<'a, [u8]>, NotFetched> {
    let coding = coding.map(|coding| coding.trim().to_ascii_lowercase()).unwrap_or_default();
    let inflate = |reader: &mut dyn Read| {
        let mut out = Vec::new();
        reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut out).map(|_| out)
    };
    let out = match coding.as_str() {
        "" | "identity" => return Ok(Cow::Borrowed(body)),
        "gzip" | "x-gzip" => inflate(&mut MultiGzDecoder::new(body)),
        // RFC 9110's deflate is zlib-wrapped, but servers send raw deflate too.
        "deflate" => inflate(&mut ZlibDecoder::new(body)).or_else(|_| inflate(&mut DeflateDecoder::new(body))),
        _ => return Err(refused("the response uses a compression a browserless read does not decode")),
    }
    .map_err(|_| refused("the compressed response is corrupt"))?;
    if out.len() > MAX_BYTES {
        return Err(refused(format!(
            "the document is past {MAX_BYTES} bytes, which a browserless read leaves to the browser"
        )));
    }
    Ok(Cow::Owned(out))
}

/// One document read over HTTP: what it says, the controls its markup offers, and whether it carries scripts a
/// browser would run.
pub struct Fetched {
    pub capture: Capture,
    pub controls: Vec<Control>,
    pub scripts: bool,
}

/// One fetched document before its frames are read into it.
struct Served {
    url: String,
    markup: Markup,
    scripts: bool,
}

/// `url` read over HTTP, or [`NotFetched`] with the reason a browser is needed. `reached` is left at the last address
/// the read asked for, past every redirect it followed, whether or not that address was read.
///
/// A frame of the page's own origin is read into it where it stands, as a browser capture reads a same-origin frame:
/// the email form a page embeds is the page's text to the reader. A frame from another origin, or one that cannot be
/// fetched, is counted as left out.
pub async fn fetch_document(
    http: &Http,
    url: &str,
    allowed_origins: Option<&[String]>,
    seconds: f64,
    jar: &Jar,
    reached: &mut String,
) -> Result<Fetched, NotFetched> {
    let Served { url, markup, mut scripts } = serve(http, url, allowed_origins, seconds, jar, reached).await?;
    let Markup { title, mut found, mut controls, places, frames } = markup;
    let origin = origin_of(&url);
    let mut unread = 0;
    let mut framed: Vec<(usize, Vec<Found>)> = Vec::new();
    // Each frame control's place within its frame's blocks, and the frame it is in, placed once the frames are in.
    let mut frame_places: Vec<(usize, usize)> = Vec::new();
    for (index, Frame { at, document, headings }) in frames.into_iter().enumerate() {
        let read_in = match document {
            _ if index >= MAX_FRAMES => None,
            // A frame read into the page brings its scripts too: one that builds a link leaves the page no more
            // known to lead nowhere than a script of its own would (#1380 review).
            FrameDocument::Markup(markup) => {
                scripts |= html::scripts(&markup) > 0;
                Some(read(&markup, &url))
            }
            FrameDocument::Address(address) if origin.is_some() && origin_of(&address) == origin => {
                match serve(http, &address, allowed_origins, seconds, jar, &mut String::new()).await {
                    Ok(inner) => {
                        unread += inner.markup.frames.len();
                        scripts |= inner.scripts;
                        Some(inner.markup)
                    }
                    Err(_) => None,
                }
            }
            FrameDocument::Address(_) => None,
        };
        match read_in {
            Some(Markup { found: blocks, controls: frame_controls, places: inner, .. })
                if blocks.iter().any(|block| !block.text.is_empty()) =>
            {
                // A frame read into the page brings its controls too, as a browser capture lists a same-origin frame's:
                // a list of families read in from a frame showed each "Learn more" link with no control to follow it,
                // and the run answered from another site's page instead.
                for (mut control, place) in frame_controls.into_iter().zip(inner) {
                    control.id = format!("fetched-{}", controls.len());
                    controls.push(control);
                    frame_places.push((framed.len(), place));
                }
                // A frame's text stands under the page's headings above the frame, as a browser capture reads it:
                // the heading an embedded form shows is that form's, which its own document alone does not say.
                let frame_id = format!("root/{index}");
                let blocks = blocks.into_iter().map(|block| Found {
                    heading_path: headings.iter().chain(&block.heading_path).cloned().collect(),
                    frame_id: Some(frame_id.clone()),
                    // A frame's document numbers its own items, so the frame names them within the page's.
                    item_path: block
                        .item_path
                        .iter()
                        .map(|step| PathItem { item: format!("{frame_id}/{}", step.item), ..step.clone() })
                        .collect(),
                    ..block
                });
                framed.push((at, blocks.collect::<Vec<_>>()));
            }
            _ => unread += 1,
        }
    }
    // Where each frame's blocks land once spliced in: after the page's blocks before it and every earlier frame's.
    let mut starts = Vec::with_capacity(framed.len());
    let mut before = 0;
    for (at, blocks) in &framed {
        starts.push(at + before);
        before += blocks.len();
    }
    let mut placed: Vec<usize> = places
        .iter()
        .map(|place| place + framed.iter().filter(|(at, _)| at <= place).map(|(_, blocks)| blocks.len()).sum::<usize>())
        .collect();
    placed.extend(frame_places.iter().map(|(frame, place)| starts[*frame] + place));
    for (at, blocks) in framed.into_iter().rev() {
        found.splice(at..at, blocks);
    }
    if found.iter().all(|block| block.text.is_empty()) {
        // A page whose markup is scripts and styles has nothing to quote: the browser is the only reader of what they
        // build, and reading the shell as the page would answer from nothing.
        return Err(refused("the page renders its content with scripts, so the markup holds no readable text"));
    }
    let capture = capture(&url, title, found, unread);
    place_controls(&capture, &mut controls, &placed);
    Ok(Fetched { capture, controls, scripts })
}

/// `url`'s own document over HTTP, its frames unread, with `reached` left at the last address asked for.
async fn serve(
    http: &Http,
    url: &str,
    allowed_origins: Option<&[String]>,
    seconds: f64,
    jar: &Jar,
    reached: &mut String,
) -> Result<Served, NotFetched> {
    eligible(url, allowed_origins)?;
    // The codings this decodes. A server may compress whatever it is asked, as python.org's CDN gzips a
    // request for identity, so asking for these costs nothing a refusal would have saved.
    // A server refuses a client that does not name itself: Wikipedia answers 403 to a request with no User-Agent and
    // 200 to one that names it. The version is the crate's own.
    let headers = [
        (
            "accept".to_string(),
            "text/html,application/xhtml+xml;q=0.9,application/json;q=0.8,text/*;q=0.8,*/*;q=0.1".to_string(),
        ),
        ("accept-encoding".to_string(), "gzip, deflate".to_string()),
        ("user-agent".to_string(), format!("fastbrowse/{}", env!("CARGO_PKG_VERSION"))),
    ];
    // Sent as WHATWG serializes it, the address the capture reports: hyper takes no space or non-ASCII path.
    let mut target = url::Url::parse(url).map_or_else(|_| url.to_string(), String::from);
    let mut hops = 0;
    // Followed here rather than by the client: a redirect to an origin outside the grant has to be refused before it
    // is sent, not after the request arrived. The body is read only up to one byte past the bound, so a long document
    // cannot fill memory before the refusal is reached.
    let response = loop {
        if hops == MAX_REDIRECTS {
            return Err(refused("the page redirects further than this follows"));
        }
        hops += 1;
        reached.clone_from(&target);
        let mut sent = headers.to_vec();
        sent.extend(jar.header(&target).map(|cookie| ("cookie".to_string(), cookie)));
        let response = http
            .get_bounded(&target, &sent, seconds, Some(MAX_BYTES))
            .await
            .map_err(|error| refused(format!("the fetch failed: {}", error.name())))?;
        // Kept from every hop, a redirect's included: a grant often arrives as a cookie on the redirect itself.
        jar.store(
            &target,
            response
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
                .map(|(_, value)| value.as_str()),
        );
        let location = response.header("location").map(str::to_string);
        match location {
            Some(location) if REDIRECTS.contains(&response.status) => {
                target = join(&target, &location);
                eligible(&target, allowed_origins)?;
            }
            _ => break response,
        }
    };
    if response.status >= 400 {
        return Err(refused(format!("the fetch got HTTP {}", response.status)));
    }
    if response.body.len() > MAX_BYTES {
        return Err(refused(format!(
            "the document is past {MAX_BYTES} bytes, which a browserless read leaves to the browser"
        )));
    }
    let body = decoded(response.header("content-encoding"), &response.body)?;
    let content_type = response.header("content-type").unwrap_or_default();
    let mime = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let final_url = url::Url::parse(&target).map_or(target.clone(), String::from);
    outside(&final_url, allowed_origins, "a redirect left for ")?;
    let body = decode(content_type, &body, HTML_TYPES.contains(&mime.as_str()));
    let json = fastbrowse_core::page::json::is_json(&mime);
    if (mime.starts_with("text/") && !HTML_TYPES.contains(&mime.as_str())) || json {
        if text::strip(&body).is_empty() {
            return Err(refused("the document is empty"));
        }
        // A JSON document is read by its structure, so each value can be quoted alone; text that is not entirely JSON
        // is read whole.
        let found = json
            .then(|| fastbrowse_core::page::json::blocks(&body))
            .flatten()
            .filter(|found| !found.is_empty())
            .map(|found| found.into_iter().map(Found::from).collect())
            .unwrap_or_else(|| {
                vec![Found {
                    kind: BlockKind::Paragraph,
                    // Delimited fields carry significant whitespace, which HTML's cleanup would change.
                    text: if json || mime != "text/plain" { body } else { clean(&body) },
                    heading_path: Vec::new(),
                    href: None,
                    links: Vec::new(),
                    frame_id: None,
                    whole_record: false,
                    item_place: None,
                    item_path: Vec::new(),
                    fields: Vec::new(),
                    advice: Vec::new(),
                }]
            });
        return Ok(Served {
            url: final_url,
            markup: Markup {
                title: String::new(),
                found,
                controls: Vec::new(),
                places: Vec::new(),
                frames: Vec::new(),
            },
            scripts: false,
        });
    }
    if !HTML_TYPES.contains(&mime.as_str()) {
        let named = if mime.is_empty() { "the response" } else { &mime };
        return Err(refused(format!("{named} is not a document read as text")));
    }
    let markup = read(&body, &final_url);
    Ok(Served { url: final_url, markup, scripts: html::scripts(&body) > 0 })
}

struct Loaded {
    capture: Capture,
    /// The address a browser carries on from: the last one the read asked for, past the redirects it followed. Asking
    /// for the first one again would repeat a request the server has answered, and a single-use sign-in link refuses
    /// a second request whatever session comes with it (#1599).
    requested: Option<String>,
    controls: Vec<Control>,
    scripts: bool,
    generation: u64,
    /// The screen of the reading order the viewport shows, counted from the top of the document.
    screen: i32,
}

impl Loaded {
    /// Move the viewport to `screen`, clamped to the document's screens, placing each block and control from it as a
    /// browser does after a scroll: told that scroll moves the viewport, a fetched page that could not scroll sent the
    /// run to a browser it did not need (#1768). Whether the viewport moved.
    fn show(&mut self, screen: i32) -> bool {
        let read = |block: &Block| block.kind != BlockKind::DocumentTitle;
        let last = self.capture.blocks.iter().filter(|block| read(block)).map(|block| *screens_of(block).end()).max();
        let screen = screen.clamp(0, last.unwrap_or(0));
        let moved = screen - self.screen;
        for block in self.capture.blocks.iter_mut().filter(|block| read(block)) {
            block.in_viewport = screens_of(block).contains(&screen);
        }
        self.capture.viewport = Some(viewport_at(screen));
        for control in &mut self.controls {
            control.screen -= moved;
            control.offscreen = control.screen != 0;
        }
        self.screen = screen;
        moved != 0
    }
}

impl Default for Loaded {
    fn default() -> Self {
        // A run with no start still needs a first observation so the driver can name an address.
        Self {
            capture: capture("about:blank", String::new(), Vec::new(), 0),
            requested: None,
            controls: Vec::new(),
            scripts: false,
            generation: 0,
            screen: 0,
        }
    }
}

/// A `Page` served by HTTP: it reads documents and cannot touch them.
///
/// Everything above the page seam reads `Capture` blocks and cites their spans, so a fetched document is read and
/// cited exactly as a captured one. The methods that would move a page or inspect pixels return
/// [`BrowserError::NeedsBrowser`], which ends the run as blocked instead of failing a step or inventing an answer. A
/// click on a link is the one action it takes, by opening the link's address.
pub struct FetchedPage {
    http: Http,
    origins: Option<Vec<String>>,
    check_access: Option<CheckAccess>,
    loaded: Mutex<Loaded>,
    jar: Jar,
    needed_browser: AtomicBool,
    /// Whether a step this page refuses opens a browser on it, which a run limited to fetching never does.
    browser: bool,
}

impl FetchedPage {
    pub fn new(http: Http, allowed_origins: Option<Vec<String>>, check_access: Option<CheckAccess>) -> FetchedPage {
        FetchedPage {
            http,
            origins: allowed_origins,
            check_access,
            loaded: Mutex::new(Loaded::default()),
            jar: Jar::default(),
            needed_browser: AtomicBool::new(false),
            browser: true,
        }
    }

    /// This page in a run that may not open a browser, so what a refused step needs is never there.
    pub fn without_browser(mut self) -> FetchedPage {
        self.browser = false;
        self
    }

    /// The caller's gate, asked again: permission can be withdrawn while the run is reading.
    async fn gate(&self) -> PageResult<()> {
        check_browser_access(self.check_access.as_ref()).await.map_err(BrowserError::from)
    }

    /// Whether this page refused something only a browser could do, which is what a fetch-first run escalates on.
    pub fn needed_browser(&self) -> bool {
        self.needed_browser.load(Ordering::Relaxed)
    }

    /// The cookies the read was given, which a browser carrying on from it starts with.
    pub fn cookies(&self) -> Vec<Cookie> {
        self.jar.cookies()
    }

    /// The address a click on `id` opens: a link to another document. A link to a place in this one, or one a script
    /// answers, is the browser's to follow.
    fn link_target(&self, id: &str) -> Option<String> {
        let loaded = self.loaded.lock().unwrap();
        let link = loaded.controls.iter().find(|control| control.id == id && control.role == "link")?;
        // A disabled link is listed offering nothing, as a browser capture lists it, and a click follows it nowhere.
        if !link.actionable() {
            return None;
        }
        let target = url::Url::parse(link.href.as_deref()?).ok()?;
        let mut here = url::Url::parse(&loaded.capture.url).ok()?;
        here.set_fragment(target.fragment());
        (matches!(target.scheme(), "http" | "https") && target != here && link.download.is_none())
            .then(|| target.to_string())
    }

    /// The run goes to a browser after a read of `message` failed at `reached`, which the browser opens when the grant
    /// allows it: the browser should attempt the chosen navigation even when the HTTP read failed.
    fn hand_over(&self, message: String, reached: String) -> BrowserError {
        if eligible(&reached, self.origins.as_deref()).is_ok() {
            self.loaded.lock().unwrap().requested = Some(reached);
        }
        self.needs_browser(message)
    }

    /// Reads `url` in place of the loaded page. A read that fails leaves the page as it was and names the last address
    /// it asked for, past the redirects it followed.
    async fn open(&self, url: &str) -> Result<(), (NotFetched, String)> {
        let mut reached = url.to_string();
        let read = fetch_document(&self.http, url, self.origins.as_deref(), TIMEOUT_SECONDS, &self.jar, &mut reached);
        let fetched = read.await.map_err(|error| (error, reached))?;
        let mut loaded = self.loaded.lock().unwrap();
        loaded.requested = Some(fetched.capture.url.clone());
        loaded.capture = fetched.capture;
        loaded.controls = fetched.controls;
        loaded.scripts = fetched.scripts;
        loaded.generation += 1;
        loaded.screen = 0;
        Ok(())
    }
}

impl Page for FetchedPage {
    fn over_http(&self) -> bool {
        true
    }

    fn unread(&self) -> Option<Unread> {
        let loaded = self.loaded.lock().unwrap();
        let frames = loaded.capture.inaccessible_frames;
        (loaded.scripts || frames > 0).then_some(Unread { scripts: loaded.scripts, frames, browser: self.browser })
    }

    fn can_browse(&self) -> bool {
        self.browser
    }

    fn needs_browser(&self, message: String) -> BrowserError {
        self.needed_browser.store(true, Ordering::Relaxed);
        BrowserError::NeedsBrowser(message)
    }

    fn browser_address(&self) -> Option<String> {
        self.loaded.lock().unwrap().requested.clone()
    }

    /// A fetched run downloads nothing, so it has nothing to report.
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async move {
            self.gate().await?;
            let loaded = self.loaded.lock().unwrap();
            let capture = &loaded.capture;
            // A read that failed leaves no document behind, whatever address a browser would carry on from.
            let read = loaded.generation > 0;
            Ok(Observation {
                selection: None,
                selection_place: None,
                url: capture.url.clone(),
                title: capture.title.clone(),
                page_key: capture.sha256.clone(),
                captured_at: capture.captured_at,
                response_status: None,
                document_key: capture.sha256.clone(),
                controls: loaded.controls.clone(),
                viewport_text: capture.text.clone(),
                // The viewport's place is the screen it shows, so a scroll reads as a new place, as on a browser.
                viewport_key: format!("{}#{}", capture.sha256, loaded.screen),
                offscreen_text: String::new(),
                visual_content: false,
                media: Vec::new(),
                tabs: read
                    .then(|| Tab {
                        id: "fetched".into(),
                        url: capture.url.clone(),
                        title: capture.title.clone(),
                        active: true,
                        opener_id: None,
                    })
                    .into_iter()
                    .collect(),
                dialog: None,
                inaccessible_frames: capture.inaccessible_frames,
                inaccessible_frame_origins: Vec::new(),
                can_go_back: false,
                modal: None,
                history_entry: read.then(|| capture.url.clone()),
            })
        })
    }

    fn document_changed<'a>(&'a self, observation: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async move {
            let loaded = self.loaded.lock().unwrap();
            Ok(loaded.capture.sha256 != observation.page_key)
        })
    }

    fn navigate<'a>(&'a self, url: &'a str, back_to: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        Box::pin(async move {
            self.gate().await?;
            match self.open(url).await {
                Ok(()) => Ok(()),
                // A guessed address, not the caller's page: the loop falls back to `start` on a browser failure, and
                // concluding that the task needs a browser here would end the run.
                Err((NotFetched(message), _)) if back_to.is_some() => {
                    Err(BrowserError::failed("fetch/not-fetched", message))
                }
                Err((NotFetched(message), reached)) => Err(self.hand_over(message, reached)),
            }
        })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        Box::pin(async move {
            self.gate().await?;
            Ok(self.loaded.lock().unwrap().capture.clone())
        })
    }

    fn act<'a>(&'a self, action: &'a Action, _observation: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        Box::pin(async move {
            self.gate().await?;
            // The page scrolls by a screen of its reading order, as a browser's page scrolls by its window. A scroll
            // area is drawn by a browser, so a fetched page has none to scroll.
            if matches!(action.operation, Operation::Scroll | Operation::ScrollUp) && action.target_id.is_none() {
                let step = if action.operation == Operation::ScrollUp { -1 } else { 1 };
                let mut loaded = self.loaded.lock().unwrap();
                let screen = loaded.screen + step;
                let moved = loaded.show(screen);
                return Ok(ActResult {
                    outcome: StepOutcome::Executed,
                    failure: None,
                    page_changed: moved,
                    detail: None,
                    moved: false,
                    landed: None,
                    no_click: false,
                });
            }
            // An address the run chose opens as a link does: a whole-list task's next page is read from an earlier
            // page, so it is no link on this one.
            let link = match action.operation {
                Operation::Click => action.target_id.as_deref().and_then(|id| self.link_target(id)),
                Operation::Navigate => action
                    .url
                    .clone()
                    .filter(|url| url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))),
                _ => None,
            };
            let Some(url) = link else {
                return Err(self.needs_browser(
                    "this run reads pages over HTTP and can only follow links and scroll; run it again without fetch mode to \
                     use a browser"
                        .into(),
                ));
            };
            if let Err((NotFetched(message), reached)) = self.open(&url).await {
                return Err(self.hand_over(message, reached));
            }
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: true,
                detail: None,
                moved: true,
                landed: None,
                no_click: false,
            })
        })
    }

    /// Nothing redraws a fetched document, so nothing it offered can have changed.
    fn redrawn<'a>(
        &'a self,
        _observation: &'a Observation,
        _timeout_seconds: f64,
        _target_id: Option<&'a str>,
    ) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async move {
            self.gate().await?;
            Err(BrowserError::ScreenshotsUnavailable(
                "a browserless run renders no pixels, so it has no screenshot to take".into(),
            ))
        })
    }

    /// There are no frames to hold back.
    fn withhold_frames(&self, _withheld: bool) {}

    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        Box::pin(async move {
            self.gate().await?;
            Ok(self.loaded.lock().unwrap().capture.url.clone())
        })
    }

    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async { Ok(None) })
    }

    fn lifecycle_mark(&self) -> u64 {
        self.loaded.lock().unwrap().generation
    }

    /// A fetched document begins and ends with its response, so no later transition can arrive.
    fn wait_for_lifecycle(&self, _mark: u64, _seconds: f64) -> BoxFuture<'_, bool> {
        Box::pin(async {
            tokio::task::yield_now().await;
            false
        })
    }
}
