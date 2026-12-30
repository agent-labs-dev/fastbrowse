//! A browser-level CDP endpoint made from the extension's relay.
//!
//! An extension cannot attach to the browser target, and on a tab it is refused most of the Target domain. The shim
//! answers those browser-level calls itself with tab operations the extension can do (`chrome.tabs`,
//! `chrome.debugger.attach`), gives each tab a synthetic flat session, and forwards everything else to the tab with
//! `chrome.debugger.sendCommand`. Child sessions (frames and workers that a tab's own `Target.setAutoAttach` reports)
//! keep their real ids. Replies and events come back as CDP JSON over a [`crate::cdp::Endpoint`], so
//! [`crate::cdp::Cdp`] and the session code see one kind of browser, told apart only by [`CAPABILITIES`].

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use fastbrowse_core::telemetry::Trace;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::protocol::{EXTENSION_IDS, HostRecord, MIN_EXTENSION_VERSION, PROTOCOL, required_methods};
use crate::cdp::{Capabilities, Endpoint, Frame, ProtocolFailure, SESSION_NOT_FOUND};
use crate::error::BrowserError;

/// Domains the session enables with `<Domain>.enable`, which the extension must relay.
pub const ENABLED_DOMAINS: [&str; 4] = ["Page", "Runtime", "DOM", "Network"];

/// Browser-level methods the shim answers itself rather than relaying.
pub const ANSWERED: [&str; 11] = [
    "Browser.getVersion",
    // Not CDP: the extension closes a run's tabs when the run lets go of it, except a tab named to it here.
    "Fastbrowse.keepTarget",
    "SystemInfo.getProcessInfo",
    "Target.activateTarget",
    "Target.attachToTarget",
    "Target.closeTarget",
    "Target.createTarget",
    "Target.getTargetInfo",
    "Target.getTargets",
    "Target.setDiscoverTargets",
    // Browser-level auto-attach; a tab's own is relayed.
    "Target.setAutoAttach",
];

/// Why the connection to the extension ended because the user stopped the run from the browser.
const CANCELLED: &str = "CancelledByUser";

/// What a run over the extension does differently from one over a DevTools socket.
pub const CAPABILITIES: Capabilities = Capabilities {
    // `chrome.debugger` attaches a tab once, and the run's attachment is that one.
    one_session_per_tab: true,
    // The extension closes a run's tab group when the run disconnects.
    closes_run_tabs_on_release: true,
    // Only a host that says so in its hello keeps them: the extension's does not.
    keeps_run_tabs: false,
    // The extension drives the person's own Chrome.
    picker_in_persons_browser: true,
    // The extension relays none of the methods that say where a frame is drawn.
    hides_frame_geometry: true,
    // The viewer is an extension of Chrome's own, and Chrome detaches `chrome.debugger` from a tab the moment another
    // extension's page appears in it, reporting `target_closed` for a tab that is still open (#1945).
    pdf_viewer_ends_session: true,
};

const SERVER_ERROR: i64 = -32000;

fn target_id(tab: i64) -> String {
    format!("fbx-tab-{tab}")
}

fn top_session(tab: i64) -> String {
    format!("fbx-session-{tab}")
}

fn tab_of_target(target: &str) -> Option<i64> {
    target.strip_prefix("fbx-tab-")?.parse().ok()
}

/// The tab a browser-level call's `targetId` names.
fn target_tab(params: &Value) -> Result<i64, String> {
    let target = params["targetId"].as_str().unwrap_or_default();
    tab_of_target(target).ok_or_else(|| format!("No target with given id found: {target}"))
}

fn tab_of_top_session(session: &str) -> Option<i64> {
    session.strip_prefix("fbx-session-")?.parse().ok()
}

/// Where a session's commands go.
#[derive(Debug, Clone, PartialEq)]
enum Route {
    Browser,
    Tab(i64),
    Child { tab: i64, session: String },
}

#[derive(Default)]
struct Tabs {
    /// Tabs this run holds a debugger attachment to.
    attached: HashMap<i64, TabInfo>,
    /// Tabs Chrome detached or closed. A tab in neither can still have a session: the extension attaches a popup, and
    /// its first request can be paused, before it reports the popup.
    gone: HashSet<i64>,
    /// Child sessions a tab's own auto-attach reported, by the tab they belong to.
    children: HashMap<String, i64>,
    discover: bool,
    auto_attach: bool,
    /// The frames from another extension each tab holds, by frame id, as their `chrome-extension://` origin.
    foreign_frames: HashMap<i64, HashMap<String, String>>,
}

#[derive(Debug, Clone, Default)]
struct TabInfo {
    url: String,
    title: String,
    opener: Option<i64>,
}

impl TabInfo {
    fn target_info(&self, tab: i64) -> Value {
        let mut info = json!({
            "targetId": target_id(tab), "type": "page", "title": self.title, "url": self.url,
            "attached": true, "canAccessOpener": false, "browserContextId": "fbx",
        });
        if let Some(opener) = self.opener {
            info["openerId"] = target_id(opener).into();
        }
        info
    }
}

struct Relay {
    out: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next: Mutex<u64>,
    tabs: Mutex<Tabs>,
    /// CDP JSON for the reader: replies and events.
    to_cdp: mpsc::UnboundedSender<Frame>,
    hello: Value,
    trace: Trace,
}

/// The `chrome-extension://<id>` origin of `url` when it belongs to an extension other than fastbrowse.
fn foreign_extension(url: &str) -> Option<String> {
    let id = url.strip_prefix("chrome-extension://")?.split('/').next()?;
    (!id.is_empty() && !EXTENSION_IDS.contains(&id)).then(|| format!("chrome-extension://{id}"))
}

/// The extension id a `chrome-extension://` origin carries. Chrome makes every id 32 letters from a to p. A frame an
/// extension serves with `use_dynamic_url` has a per-session UUID in its origin instead, which names no extension, so
/// a chrome://extensions/?id= link built from it led nowhere (#1313).
fn extension_id(origin: &str) -> Option<&str> {
    let host = origin.strip_prefix("chrome-extension://")?;
    (host.len() == 32 && host.bytes().all(|letter| (b'a'..=b'p').contains(&letter))).then_some(host)
}

/// Why a run lost its tab when Chrome detached it right after `origin`'s frame appeared in it.
fn foreign_frame_detach(origin: &str) -> String {
    let next = match extension_id(origin) {
        Some(id) => format!("set that extension's Site access to On click at chrome://extensions/?id={id}"),
        None => "that address changes each session and does not name the extension, so open chrome://extensions \
                 and set Site access to On click for each extension that adds frames to pages, such as a password \
                 manager"
            .to_owned(),
    };
    format!(
        "Chrome detached fastbrowse from the run's tab when the page loaded a frame from another extension ({origin}). \
         Chrome lets no extension debug a tab that holds another extension's frame: {next}, then run again"
    )
}

/// Record one relay message in the run's trace: `direction` is `to_extension` or `from_extension`.
///
/// Everything is kept but images. A screenshot or screencast frame can show a secret just typed, which redacting
/// values cannot catch, so its `data` is replaced by its length.
fn trace_message(trace: &Trace, direction: &str, message: &Value) {
    trace.event("extension", || {
        let mut message = message.clone();
        for pointer in ["/params/data", "/result/data"] {
            if let Some(data) = message.pointer_mut(pointer)
                && let Some(length) = data.as_str().map(str::len)
            {
                *data = format!("<{length} characters of image data, not traced>").into();
            }
        }
        Map::from_iter([("direction".into(), direction.into()), ("message".into(), message)])
    });
}

/// The code and the named kind of a tab's own refusal. `chrome.debugger` rejects with Chrome's whole error object as
/// text, and Electron's debugger, which the desktop app relays, with that object's message alone.
///
/// Chrome's PageHandler answers exactly "Not allowed" when MayAttachToURL denies a navigation. Only the wrapped form
/// can identify it: the relays' own failures are bare text, and those words are not Chrome's alone.
fn native_refusal(method: &str, error: &str) -> (i64, Option<ProtocolFailure>) {
    #[derive(serde::Deserialize)]
    struct NativeError {
        code: i64,
        message: String,
    }
    match serde_json::from_str::<NativeError>(error) {
        Ok(NativeError { code, message })
            if method == "Page.navigate" && code == SERVER_ERROR && message == "Not allowed" =>
        {
            (code, Some(ProtocolFailure::NavigationDenied))
        }
        Ok(NativeError { code, message }) => (code, ProtocolFailure::of_chrome_message(&message)),
        Err(_) => (SERVER_ERROR, ProtocolFailure::of_chrome_message(error)),
    }
}

impl Relay {
    async fn op(&self, op: &str, mut body: Value) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut next = self.next.lock().unwrap();
            *next += 1;
            *next
        };
        self.pending.lock().unwrap().insert(id, tx);
        body["id"] = id.into();
        body["op"] = op.into();
        trace_message(&self.trace, "to_extension", &body);
        if self.out.send(body.to_string()).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("the extension's host closed the connection".into());
        }
        rx.await.unwrap_or_else(|_| Err("the extension's host closed the connection".into()))
    }

    fn emit(&self, method: &str, params: Value, session: Option<&str>) {
        let mut event = json!({"method": method, "params": params});
        if let Some(session) = session {
            event["sessionId"] = session.into();
        }
        let _ = self.to_cdp.send(Frame::Text(event.to_string()));
    }

    fn route(&self, session: Option<&str>) -> Result<Route, String> {
        let Some(session) = session else { return Ok(Route::Browser) };
        let tabs = self.tabs.lock().unwrap();
        // A tab Chrome detached has no session left. Relayed, a command to it failed as a page mid-navigation does, so a
        // wait for that page to load asked again until its time was up (#1945).
        let known = match tab_of_top_session(session) {
            Some(tab) => (!tabs.gone.contains(&tab)).then_some(Route::Tab(tab)),
            None => tabs.children.get(session).map(|tab| Route::Child { tab: *tab, session: session.to_owned() }),
        };
        known.ok_or_else(|| format!("No session with given id: {session}"))
    }

    /// One CDP command from the session code: its reply, as CDP returns it.
    async fn command(self: Arc<Self>, message: Value) -> Value {
        let id = message["id"].clone();
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let session = message["sessionId"].as_str();
        let route = self.route(session);
        let native = matches!(&route, Ok(Route::Tab(_) | Route::Child { .. }));
        let outcome = match route {
            // As a DevTools socket answers it, so the caller knows the session is gone and not only its document.
            Err(error) => return json!({"id": id, "error": {"code": SESSION_NOT_FOUND, "message": error}}),
            Ok(Route::Browser) => self.browser_command(&method, params).await,
            Ok(Route::Tab(tab)) => self.tab_command(tab, None, &method, params).await,
            Ok(Route::Child { tab, session }) => self.tab_command(tab, Some(session), &method, params).await,
        };
        match outcome {
            Ok(result) => json!({"id": id, "result": result}),
            Err(message) => {
                let (code, failure) = if native { native_refusal(&method, &message) } else { (SERVER_ERROR, None) };
                let mut error = json!({"code": code, "message": message});
                if let Some(failure) = failure {
                    error["fastbrowseFailure"] = json!(failure);
                }
                // The shim or the extension wrote this text, such as Chrome refusing chrome.tabs.create or the
                // debugger attach, and it quotes no page, so the run can say why the call failed (#1314). A tab's
                // own error can quote page text or evaluated source and stays out, as does a child session's detach,
                // which the browser route relays to the tab.
                if !native && method != "Target.detachFromTarget" {
                    error["fastbrowseReason"] = message.into();
                }
                json!({"id": id, "error": error})
            }
        }
    }

    async fn tab_command(&self, tab: i64, child: Option<String>, method: &str, params: Value) -> Result<Value, String> {
        // The tab is not paused: the extension attached it as soon as it opened, and Chrome has no debugger pause
        // for an extension to release. A child session's pause is real and is relayed.
        if child.is_none() && method == "Runtime.runIfWaitingForDebugger" {
            return Ok(json!({}));
        }
        let mut body = json!({"tabId": tab, "method": method, "params": params});
        if let Some(child) = child {
            body["sessionId"] = child.into();
        }
        self.op("cdp", body).await
    }

    async fn browser_command(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            // A real round trip, so a liveness probe finds a lost extension as it would a lost browser.
            "Browser.getVersion" => {
                self.op("ping", json!({})).await?;
                Ok(json!({
                    "protocolVersion": "1.3",
                    "product": format!("{}/{}", self.hello["browser"].as_str().unwrap_or("Chrome"),
                        self.hello["version"].as_str().unwrap_or_default()),
                    "userAgent": self.hello["userAgent"],
                }))
            }
            "SystemInfo.getProcessInfo" => Err("the extension backend has no browser process to report".into()),
            "Target.setDiscoverTargets" => {
                self.tabs.lock().unwrap().discover = params["discover"] == true;
                Ok(json!({}))
            }
            "Target.setAutoAttach" => {
                self.tabs.lock().unwrap().auto_attach = params["autoAttach"] == true;
                Ok(json!({}))
            }
            "Target.createTarget" => {
                let url = params["url"].as_str().unwrap_or("about:blank");
                let background = params["background"] == true;
                let created = self.op("newTab", json!({"url": url, "background": background})).await?;
                let tab = created["tabId"].as_i64().ok_or("the extension opened no tab")?;
                let info = TabInfo { url: url.to_owned(), ..TabInfo::default() };
                self.tabs.lock().unwrap().attached.insert(tab, info);
                Ok(json!({"targetId": target_id(tab)}))
            }
            "Target.attachToTarget" => {
                let tab = target_tab(&params)?;
                let known = self.tabs.lock().unwrap().attached.get(&tab).cloned();
                let info = match known {
                    Some(info) => info,
                    // A tab of the user's that `--attach --target-match` chose: the extension moves it into the
                    // run's group and attaches it.
                    None => {
                        let got = self.op("adopt", json!({"tabId": tab})).await.map_err(|reason| {
                            format!(
                                "Could not attach to {}. Try opening the page in a new tab and selecting it again. {reason}",
                                target_id(tab)
                            )
                        })?;
                        let info = tab_info(&got);
                        let mut tabs = self.tabs.lock().unwrap();
                        tabs.gone.remove(&tab);
                        tabs.attached.insert(tab, info.clone());
                        info
                    }
                };
                let session = top_session(tab);
                self.emit(
                    "Target.attachedToTarget",
                    json!({"sessionId": session, "targetInfo": info.target_info(tab), "waitingForDebugger": false}),
                    None,
                );
                Ok(json!({"sessionId": session}))
            }
            "Target.getTargets" => {
                let listed = self.op("listTabs", json!({"all": params["filter"].is_null()})).await?;
                let infos: Vec<Value> = listed["tabs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|tab| Some(tab_info(tab).target_info(tab["tabId"].as_i64()?)))
                    .collect();
                Ok(json!({"targetInfos": infos}))
            }
            "Target.getTargetInfo" => {
                let tab = target_tab(&params)?;
                let got = self.op("getTab", json!({"tabId": tab})).await?;
                let info = tab_info(&got);
                if let Some(known) = self.tabs.lock().unwrap().attached.get_mut(&tab) {
                    known.url.clone_from(&info.url);
                    known.title.clone_from(&info.title);
                }
                Ok(json!({"targetInfo": info.target_info(tab)}))
            }
            "Target.closeTarget" => {
                let tab = target_tab(&params)?;
                self.op("closeTab", json!({"tabId": tab})).await?;
                Ok(json!({"success": true}))
            }
            "Target.activateTarget" => {
                let tab = target_tab(&params)?;
                self.op("activate", json!({"tabId": tab})).await?;
                Ok(json!({}))
            }
            "Fastbrowse.keepTarget" => {
                let tab = target_tab(&params)?;
                self.op("keepTab", json!({"tabId": tab})).await?;
                Ok(json!({}))
            }
            "Target.detachFromTarget" => {
                let session = params["sessionId"].as_str().unwrap_or_default();
                match self.route(Some(session))? {
                    // The run's own tab stays attached until it closes; a second session on it does not exist.
                    Route::Tab(_) | Route::Browser => Ok(json!({})),
                    Route::Child { tab, session } => {
                        self.op(
                            "cdp",
                            json!({"tabId": tab, "method": "Target.detachFromTarget",
                            "params": {"sessionId": session}}),
                        )
                        .await
                    }
                }
            }
            _ => Err(format!("{method} is not available through the fastbrowse extension")),
        }
    }

    /// Keep `foreign_frames` current from a tab's frame events: a frame that starts loading another extension's page
    /// is added, and one that leaves it or goes is removed.
    fn track_frame(&self, tab: i64, method: &str, params: &Value) {
        let (frame, url) = match method {
            "Page.frameRequestedNavigation" | "Page.frameStartedNavigating" => (&params["frameId"], &params["url"]),
            "Page.frameNavigated" => (&params["frame"]["id"], &params["frame"]["url"]),
            "Page.frameDetached" => (&params["frameId"], &Value::Null),
            _ => return,
        };
        let Some(frame) = frame.as_str() else { return };
        // `frameStartedNavigating` can carry an empty address before the request goes: it changes nothing.
        if method == "Page.frameStartedNavigating" && url.as_str() == Some("") {
            return;
        }
        let mut tabs = self.tabs.lock().unwrap();
        let frames = tabs.foreign_frames.entry(tab).or_default();
        match url.as_str().and_then(foreign_extension) {
            Some(origin) => {
                frames.insert(frame.to_owned(), origin);
            }
            None => {
                frames.remove(frame);
            }
        }
    }

    /// One event from the extension, and why the connection must end when the event ends the run.
    fn event(&self, message: &Value) -> Option<String> {
        let tab = message["tabId"].as_i64().unwrap_or_default();
        match message["event"].as_str().unwrap_or_default() {
            "cdp" => {
                let method = message["method"].as_str().unwrap_or_default();
                let params = &message["params"];
                self.track_frame(tab, method, params);
                let session = match message["sessionId"].as_str() {
                    Some(child) => child.to_owned(),
                    None => top_session(tab),
                };
                match method {
                    "Target.attachedToTarget" => {
                        if let Some(child) = params["sessionId"].as_str() {
                            self.tabs.lock().unwrap().children.insert(child.to_owned(), tab);
                        }
                    }
                    "Target.detachedFromTarget" => {
                        if let Some(child) = params["sessionId"].as_str() {
                            self.tabs.lock().unwrap().children.remove(child);
                        }
                    }
                    _ => {}
                }
                self.emit(method, params.clone(), Some(&session));
            }
            // A tab the run's own tab opened. The extension attached it at once and put it in the run's group.
            "popup" => {
                let info = TabInfo {
                    url: message["url"].as_str().unwrap_or_default().to_owned(),
                    title: String::new(),
                    opener: message["openerTabId"].as_i64(),
                };
                let auto_attach = {
                    let mut tabs = self.tabs.lock().unwrap();
                    tabs.attached.insert(tab, info.clone());
                    tabs.auto_attach
                };
                if auto_attach {
                    // Reported paused, as browser auto-attach reports a new page, so the session adopts it as a popup.
                    self.emit(
                        "Target.attachedToTarget",
                        json!({"sessionId": top_session(tab), "targetInfo": info.target_info(tab),
                            "waitingForDebugger": true}),
                        None,
                    );
                }
            }
            "tabUpdated" => {
                let info = {
                    let mut tabs = self.tabs.lock().unwrap();
                    let known = tabs.attached.get_mut(&tab)?;
                    if let Some(url) = message["url"].as_str() {
                        url.clone_into(&mut known.url);
                    }
                    if let Some(title) = message["title"].as_str() {
                        title.clone_into(&mut known.title);
                    }
                    known.clone()
                };
                self.emit("Target.targetInfoChanged", json!({"targetInfo": info.target_info(tab)}), None);
            }
            "detached" => {
                let closed = message["reason"] == "target_closed";
                let foreign = self
                    .tabs
                    .lock()
                    .unwrap()
                    .foreign_frames
                    .remove(&tab)
                    .and_then(|frames| frames.into_values().next());
                self.trace.event("extension_tab_lost", || {
                    Map::from_iter([
                        ("tab".into(), tab.into()),
                        ("reason".into(), message["reason"].clone()),
                        ("foreign_frame".into(), foreign.clone().into()),
                    ])
                });
                // Chrome reports a tab it took away for another extension's frame as `target_closed`, though the tab
                // is still open: the run is told why rather than that its tab closed.
                if closed && let Some(origin) = foreign {
                    // So the popup can name the extension that took it. No reply comes, and an extension without
                    // the op answers with an error that has no id, which is dropped.
                    let taken = json!({"op": "taken", "tabId": tab, "origin": origin});
                    trace_message(&self.trace, "to_extension", &taken);
                    let _ = self.out.send(taken.to_string());
                    return Some(foreign_frame_detach(&origin));
                }
                let known = {
                    let mut tabs = self.tabs.lock().unwrap();
                    tabs.children.retain(|_, owner| *owner != tab);
                    tabs.gone.insert(tab);
                    tabs.attached.remove(&tab).is_some()
                };
                if known {
                    self.emit(
                        "Target.detachedFromTarget",
                        json!({"sessionId": top_session(tab), "targetId": target_id(tab)}),
                        None,
                    );
                    if closed {
                        self.emit("Target.targetDestroyed", json!({"targetId": target_id(tab)}), None);
                    }
                }
            }
            "tabRemoved" => {
                let known = {
                    let mut tabs = self.tabs.lock().unwrap();
                    tabs.gone.insert(tab);
                    tabs.attached.remove(&tab).is_some()
                };
                if known {
                    self.emit("Target.targetDestroyed", json!({"targetId": target_id(tab)}), None);
                }
            }
            _ => {}
        }
        None
    }
}

fn tab_info(tab: &Value) -> TabInfo {
    TabInfo {
        url: tab["url"].as_str().unwrap_or_default().to_owned(),
        title: tab["title"].as_str().unwrap_or_default().to_owned(),
        opener: tab["openerTabId"].as_i64(),
    }
}

/// A connected extension: its CDP endpoint, and the hello it agreed on the protocol with.
pub struct Connection {
    pub endpoint: Endpoint,
    pub hello: Value,
}

/// Dial the host listening at `record.socket` and agree on the protocol.
pub async fn connect(record: &HostRecord, task: &str, trace: Trace) -> Result<Connection, BrowserError> {
    let stream = dial(&record.socket).await?;
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(line) = outgoing.recv().await {
            if write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                return;
            }
        }
        let _ = write.shutdown().await;
    });
    let hello_message = json!({"id": 0, "op": "hello", "protocol": PROTOCOL, "task": task});
    trace_message(&trace, "to_extension", &hello_message);
    out.send(hello_message.to_string()).map_err(|_| unavailable("the extension's host closed the connection"))?;
    let hello = loop {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
            .await
            .map_err(|_| unavailable("the fastbrowse extension did not answer"))?
            .map_err(|_| unavailable("the extension's host closed the connection"))?
            .ok_or_else(|| unavailable("the extension's host closed the connection"))?;
        let message: Value = serde_json::from_str(&line).unwrap_or_default();
        trace_message(&trace, "from_extension", &message);
        if message["id"] == 0 {
            break message;
        }
    };
    if let Some(error) = hello["error"].as_str() {
        return Err(unavailable(error));
    }
    let hello = hello["result"].clone();
    validate_hello(&hello)?;
    let (to_cdp, frames) = mpsc::unbounded_channel();
    let (commands, mut incoming) = mpsc::unbounded_channel::<String>();
    let relay = Arc::new(Relay {
        out,
        pending: Mutex::default(),
        next: Mutex::new(0),
        tabs: Mutex::default(),
        to_cdp,
        hello: hello.clone(),
        trace,
    });
    let reader = Arc::clone(&relay);
    tokio::spawn(async move {
        // What the extension said stopped the run, when the person stopped it.
        let mut stopped = None;
        let why = loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
                    trace_message(&reader.trace, "from_extension", &message);
                    if message["event"] == "stop" {
                        stopped = Some(message["by"].clone());
                        break CANCELLED.to_owned();
                    }
                    if message["event"].is_string() {
                        if let Some(why) = reader.event(&message) {
                            break why;
                        }
                    } else if let Some(id) = message["id"].as_u64() {
                        let waiter = reader.pending.lock().unwrap().remove(&id);
                        if let Some(waiter) = waiter {
                            let outcome = match message["error"].as_str() {
                                Some(error) => Err(error.to_owned()),
                                None => Ok(message["result"].clone()),
                            };
                            let _ = waiter.send(outcome);
                        }
                    }
                }
                _ => break "ConnectionClosed".to_owned(),
            }
        };
        if let Some(by) = stopped {
            // Commands fail from here on; this event, sent ahead of their failures and the end, says why.
            reader.emit(super::STOPPED_EVENT, json!({"by": by}), None);
        }
        reader.pending.lock().unwrap().clear();
        let _ = reader.to_cdp.send(Frame::Closed(why.into()));
    });
    tokio::spawn(async move {
        // Each command on its own task: a hung one must not hold back a liveness probe or a resume.
        while let Some(line) = incoming.recv().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            let relay = Arc::clone(&relay);
            tokio::spawn(async move {
                let reply = Arc::clone(&relay).command(message).await;
                let _ = relay.to_cdp.send(Frame::Text(reply.to_string()));
            });
        }
    });
    // Only the desktop app says it keeps them, and it debugs its own web contents, not through an extension.
    let desktop = hello["keepsRunTabs"].as_bool() == Some(true);
    let capabilities = Capabilities { keeps_run_tabs: desktop, pdf_viewer_ends_session: !desktop, ..CAPABILITIES };
    Ok(Connection { endpoint: Endpoint { commands, frames, capabilities }, hello })
}

fn unavailable(message: &str) -> BrowserError {
    BrowserError::Unavailable(message.to_owned())
}

/// An older Store copy can speak the same protocol without advertising the commands this build needs.
/// The version explains recovery; only the explicit command inventory establishes compatibility.
fn validate_hello(hello: &Value) -> Result<(), BrowserError> {
    let theirs = hello["protocol"].as_u64().unwrap_or_default();
    if theirs != u64::from(PROTOCOL) {
        let update = if theirs < u64::from(PROTOCOL) { "the fastbrowse extension" } else { "fastbrowse" };
        return Err(unavailable(&format!(
            "the fastbrowse extension speaks relay protocol {theirs} and this fastbrowse speaks {PROTOCOL}: update \
             {update}"
        )));
    }
    let version = hello["extensionVersion"].as_str().unwrap_or("(version not reported)");
    let missing = missing_methods(hello);
    if !missing.is_empty() {
        // A copy that predates the inventory cannot name a single method, so every one reads as missing: name the
        // version it needs instead of a list that says nothing about why.
        let why = if hello["methods"].is_array() {
            format!(
                "the fastbrowse extension {version} does not relay {} of the {} CDP methods this fastbrowse needs \
                 (extension {MIN_EXTENSION_VERSION} or newer relays all of them): {}",
                required_methods().len() - missing.len(),
                required_methods().len(),
                missing.join(", ")
            )
        } else {
            format!(
                "the fastbrowse extension {version} predates extension {MIN_EXTENSION_VERSION} and cannot say \
                 which CDP methods it relays, so it cannot be used for a run"
            )
        };
        return Err(unavailable(&format!(
            "{why}. Install extension {MIN_EXTENSION_VERSION} or newer from the Chrome Web Store once it lists one, \
             or load the copy this fastbrowse ships: run `fastbrowse extension path`, then enable Developer mode on \
             chrome://extensions and choose Load unpacked for the folder it prints. Reloading the Store \
             installation does not install that folder"
        )));
    }
    Ok(())
}

/// The CDP methods this build cannot run without that the extension's hello does not list. A copy older than the
/// inventory sends none, so every method is missing; a newer copy relaying more passes; a copy missing only a
/// best-effort method passes, since the run works without it.
fn missing_methods(hello: &Value) -> Vec<String> {
    let theirs: HashSet<&str> = hello["methods"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    required_methods().into_iter().filter(|method| !theirs.contains(method.as_str())).collect()
}

#[cfg(unix)]
async fn dial(socket: &Path) -> Result<tokio::net::UnixStream, BrowserError> {
    tokio::net::UnixStream::connect(socket)
        .await
        .map_err(|_| unavailable("the fastbrowse extension's host is not listening: open the browser, or reinstall"))
}

#[cfg(windows)]
async fn dial(socket: &Path) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, BrowserError> {
    tokio::net::windows::named_pipe::ClientOptions::new()
        .open(socket)
        .map_err(|_| unavailable("the fastbrowse extension's host is not listening: open the browser, or reinstall"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::protocol::allowed_methods;

    #[test]
    fn an_extension_that_cannot_relay_a_method_this_build_sends_is_named_before_the_run() {
        let ours = required_methods();
        assert_eq!(missing_methods(&json!({"protocol": PROTOCOL})), ours, "a copy older than the list relays none");
        let short: Vec<&String> = ours.iter().filter(|m| *m != "Runtime.callFunctionOn").collect();
        assert_eq!(missing_methods(&json!({"methods": short})), ["Runtime.callFunctionOn"]);
        let mut more = allowed_methods();
        more.push("Some.newerMethod".to_owned());
        assert!(missing_methods(&json!({"methods": more})).is_empty(), "a newer copy relaying more passes");
    }

    #[test]
    fn an_old_store_copy_names_the_required_extension_before_the_run() {
        let error = validate_hello(&json!({"protocol": PROTOCOL})).unwrap_err().to_string();
        assert!(error.contains("version not reported"));
        assert!(error.contains("extension 0.1.2 or newer"));
        assert!(!error.contains("does not relay DOM"));
        let error = validate_hello(&json!({
            "protocol": PROTOCOL, "extensionVersion": "0.1.0", "methods": null
        }))
        .unwrap_err()
        .to_string();
        assert!(error.contains("extension 0.1.0"));
    }

    #[test]
    fn commands_are_required_even_when_the_extension_version_is_newer() {
        let mut hello = json!({"protocol": PROTOCOL, "extensionVersion": "0.1.1", "methods": allowed_methods()});
        assert!(validate_hello(&hello).is_ok());
        hello["extensionVersion"] = json!("99.0.0");
        hello["methods"] = json!([]);
        assert!(validate_hello(&hello).unwrap_err().to_string().contains("does not relay"));
        hello["methods"] = json!(allowed_methods());
        hello["protocol"] = json!(PROTOCOL + 1);
        assert!(validate_hello(&hello).unwrap_err().to_string().contains("relay protocol"));
    }

    /// Store copies can lack optional commands until their next upload, so none may block a run's handshake.
    #[test]
    fn a_copy_that_lacks_only_a_best_effort_method_still_runs() {
        let mut relayed = allowed_methods();
        relayed.retain(|method| !super::super::protocol::BEST_EFFORT.contains(&method.as_str()));
        assert!(missing_methods(&json!({"methods": relayed})).is_empty());
        assert!(validate_hello(&json!({"protocol": PROTOCOL, "methods": relayed})).is_ok());
    }

    /// A Store install cannot pick up the shipped folder by reloading it, so the recovery step has to name the
    /// Developer-mode Load unpacked path that actually installs the directory `extension path` writes.
    #[test]
    fn the_recovery_step_names_loading_the_unpacked_copy_not_reloading_the_store_install() {
        let error = validate_hello(&json!({"protocol": PROTOCOL})).unwrap_err().to_string();
        assert!(error.contains("fastbrowse extension path"), "names the command that prints the folder: {error}");
        assert!(error.contains("Developer mode"), "names where the Developer mode toggle lives: {error}");
        assert!(error.contains("Load unpacked"), "names the action that installs the shipped folder: {error}");
        assert!(!error.contains("click Reload"), "reloading a Store install installs nothing: {error}");
    }

    fn relay() -> Relay {
        relay_to(mpsc::unbounded_channel().0)
    }

    fn relay_to(out: mpsc::UnboundedSender<String>) -> Relay {
        let (to_cdp, _) = mpsc::unbounded_channel();
        Relay {
            out,
            pending: Mutex::default(),
            next: Mutex::new(0),
            tabs: Mutex::default(),
            to_cdp,
            hello: Value::Null,
            trace: Trace::collecting(),
        }
    }

    fn frame(url: &str) -> Value {
        json!({"event": "cdp", "tabId": 7, "method": "Page.frameRequestedNavigation", "params": {"frameId": "F", "url": url}})
    }

    const DETACHED: &str = r#"{"event": "detached", "tabId": 7, "reason": "target_closed"}"#;

    #[test]
    fn a_tab_chrome_takes_away_for_another_extensions_frame_ends_the_run_naming_it() {
        let (out, mut to_extension) = mpsc::unbounded_channel();
        let relay = relay_to(out);
        assert_eq!(relay.event(&frame("chrome-extension://abcdefghijklmnopabcdefghijklmnop/audio-devices.html")), None);
        let why = relay.event(&serde_json::from_str(DETACHED).unwrap()).expect("the run ends");
        assert!(
            why.contains("chrome-extension://abcdefghijklmnopabcdefghijklmnop")
                && why.contains("chrome://extensions/?id=abcdefghijklmnopabcdefghijklmnop"),
            "{why}"
        );
        let lost: Vec<Value> =
            relay.trace.events().into_iter().filter(|event| event["event"] == "extension_tab_lost").collect();
        assert_eq!(lost[0]["foreign_frame"], "chrome-extension://abcdefghijklmnopabcdefghijklmnop");
        // The popup names it too.
        let taken: Value = serde_json::from_str(&to_extension.try_recv().unwrap()).unwrap();
        assert_eq!(
            taken,
            json!({"op": "taken", "tabId": 7, "origin": "chrome-extension://abcdefghijklmnopabcdefghijklmnop"})
        );
    }

    #[test]
    fn a_frame_whose_origin_is_a_per_session_address_links_to_no_extension_page() {
        // #1313: Bitwarden's inline menu frame has a UUID origin, and the link built from it opened nothing.
        let relay = relay();
        relay.event(&frame("chrome-extension://f4a2011c-a215-4438-99a1-3acaa81a2208/overlay/menu.html"));
        let why = relay.event(&serde_json::from_str(DETACHED).unwrap()).expect("the run ends");
        assert!(why.contains("(chrome-extension://f4a2011c-a215-4438-99a1-3acaa81a2208)"), "{why}");
        assert!(why.contains("open chrome://extensions and") && !why.contains("?id="), "{why}");
    }

    #[test]
    fn a_closed_tab_and_fastbrowses_own_frames_still_read_as_a_closed_tab() {
        let relay = relay();
        relay.event(&frame(&format!("chrome-extension://{}/popup.html", EXTENSION_IDS[0])));
        relay.event(&frame("https://example.com/"));
        assert_eq!(relay.event(&serde_json::from_str(DETACHED).unwrap()), None);
    }

    #[test]
    fn only_a_frame_still_holding_another_extensions_page_counts() {
        let relay = relay();
        let request = json!({"event": "cdp", "tabId": 7, "method": "Network.requestWillBeSent",
            "params": {"url": "chrome-extension://abcdefghijklmnopabcdefghijklmnop/icon.png"}});
        relay.event(&request);
        assert_eq!(relay.event(&serde_json::from_str(DETACHED).unwrap()), None, "an extension's image is no frame");
        relay.event(&frame("chrome-extension://abcdefghijklmnopabcdefghijklmnop/audio-devices.html"));
        relay.event(&json!({"event": "cdp", "tabId": 7, "method": "Page.frameDetached", "params": {"frameId": "F"}}));
        assert_eq!(relay.event(&serde_json::from_str(DETACHED).unwrap()), None, "the frame went before the detach");
    }

    #[test]
    fn only_the_native_navigation_error_identifies_access_denial() {
        let native = r#"{"code":-32000,"message":"Not allowed"}"#;
        let denied = Some(ProtocolFailure::NavigationDenied);
        assert_eq!(native_refusal("Page.navigate", native).1, denied);
        assert_eq!(native_refusal("Runtime.evaluate", native).1, None);
        let detached = r#"{"code":-32000,"message":"Not attached to an active page"}"#;
        assert_eq!(native_refusal("Page.startScreencast", detached).1, Some(ProtocolFailure::NotAttached));
        for message in [
            "Not allowed",
            r#"{"code":-32000,"message":"private page text"}"#,
            r#"{"code":-32601,"message":"Not allowed"}"#,
        ] {
            assert_eq!(native_refusal("Page.navigate", message).1, None, "{message}");
        }
    }

    #[tokio::test]
    async fn a_native_navigation_denial_keeps_its_kind_through_the_relay() {
        let (out, mut to_extension) = mpsc::unbounded_channel();
        let relay = Arc::new(relay_to(out));
        let commanding = tokio::spawn({
            let relay = relay.clone();
            async move {
                relay
                    .command(json!({"id": 42, "sessionId": top_session(7),
                    "method": "Page.navigate", "params": {"url": "https://example.test/"}}))
                    .await
            }
        });
        let sent: Value = serde_json::from_str(&to_extension.recv().await.unwrap()).unwrap();
        let id = sent["id"].as_u64().unwrap();
        relay
            .pending
            .lock()
            .unwrap()
            .remove(&id)
            .unwrap()
            .send(Err(r#"{"code":-32000,"message":"Not allowed"}"#.into()))
            .unwrap();
        let response = commanding.await.unwrap();
        assert_eq!(response["error"]["fastbrowseFailure"], "navigation_denied");
    }

    /// Answer the one operation `method` sends to the extension with `error`, and return the CDP reply.
    async fn failed_reply(session: Option<&str>, method: &str, error: &str) -> Value {
        let (out, mut to_extension) = mpsc::unbounded_channel();
        let relay = Arc::new(relay_to(out));
        let mut message = json!({"id": 42, "method": method, "params": {"url": "https://example.test/"}});
        if method == "Target.attachToTarget" {
            message["params"] = json!({"targetId": target_id(7)});
        }
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        let commanding = tokio::spawn(relay.clone().command(message));
        let sent: Value = serde_json::from_str(&to_extension.recv().await.unwrap()).unwrap();
        let waiter = relay.pending.lock().unwrap().remove(&sent["id"].as_u64().unwrap()).unwrap();
        waiter.send(Err(error.into())).unwrap();
        commanding.await.unwrap()
    }

    #[tokio::test]
    async fn why_chrome_refused_a_tab_reaches_the_run_and_page_text_does_not() {
        // #1314: Chrome's reason for refusing a new tab was dropped, so the run said only that createTarget failed.
        let refused = failed_reply(None, "Target.createTarget", "Cannot attach to this target").await;
        assert_eq!(refused["error"]["fastbrowseReason"], "Cannot attach to this target");
        let denied = "Cannot access a chrome-extension:// URL of different extension";
        let reply = failed_reply(None, "Target.attachToTarget", denied).await;
        let reason = reply["error"]["fastbrowseReason"].as_str().unwrap();
        assert!(reason.contains("fbx-tab-7") && reason.contains(denied), "{reason}");
        let native = failed_reply(Some(&top_session(7)), "Runtime.evaluate", "private page text").await;
        assert!(native["error"].get("fastbrowseReason").is_none(), "{native}");
    }

    #[tokio::test]
    async fn a_native_refusal_keeps_its_code_and_its_kind_wrapped_or_bare() {
        // `chrome.debugger` rejects with Chrome's whole error object as text, and Electron's debugger with its message
        // alone. Compared whole against Chrome's wording, the wrapped one named nothing, so a script refused because
        // its document had gone was never sent again and the run ended.
        let wrapped = |code: i64, message: &str| json!({"code": code, "message": message}).to_string();
        for (error, code, kind) in [
            (wrapped(-32602, "uniqueContextId not found"), -32602, json!("context_not_found")),
            (wrapped(-32000, "Cannot find context with specified id"), -32000, json!("context_not_found")),
            (wrapped(-32000, "Not attached to an active page"), -32000, json!("not_attached")),
            ("uniqueContextId not found".into(), -32000, json!("context_not_found")),
            (wrapped(-32000, "Execution context was destroyed."), -32000, Value::Null),
            (wrapped(-32000, "page says: uniqueContextId not found"), -32000, Value::Null),
            (wrapped(-32602, "Invalid parameters"), -32602, Value::Null),
            ("Debugger is not attached to the tab with id: 7.".into(), -32000, Value::Null),
        ] {
            let reply = failed_reply(Some(&top_session(7)), "Runtime.evaluate", &error).await;
            assert_eq!(reply["error"]["code"], code, "{error}");
            assert_eq!(reply["error"]["fastbrowseFailure"], kind, "{error}");
            assert!(reply["error"].get("fastbrowseReason").is_none(), "{error}");
        }
        // The shim writes a browser route's errors itself, so the same words there are not Chrome's answer.
        let own = failed_reply(None, "Target.createTarget", "uniqueContextId not found").await;
        assert!(own["error"].get("fastbrowseFailure").is_none(), "{own}");
    }

    #[tokio::test]
    async fn a_detached_tab_answers_as_a_session_that_is_gone_and_is_asked_nothing_more() {
        let (out, mut to_extension) = mpsc::unbounded_channel();
        let relay = Arc::new(relay_to(out));
        assert_eq!(relay.event(&serde_json::from_str(DETACHED).unwrap()), None);
        let command = json!({"id": 42, "sessionId": top_session(7), "method": "Page.getFrameTree"});
        let reply = relay.command(command).await;
        assert_eq!(reply["error"]["code"], SESSION_NOT_FOUND, "{reply}");
        assert!(to_extension.try_recv().is_err(), "a command reached a tab the run no longer holds");
    }

    /// The extension turns a popup's interception on before it reports the popup, so the popup's first request can be
    /// paused before the run knows the tab. Refused as a tab that is gone, the request was never let go.
    #[tokio::test]
    async fn a_request_paused_before_its_popup_is_reported_is_let_go() {
        let (out, mut to_extension) = mpsc::unbounded_channel();
        let relay = Arc::new(relay_to(out));
        let paused = json!({"event": "cdp", "tabId": 8, "method": "Fetch.requestPaused", "params": {"requestId": "r"}});
        assert_eq!(relay.event(&paused), None);
        let command = json!({"id": 42, "sessionId": top_session(8), "method": "Fetch.continueRequest",
            "params": {"requestId": "r"}});
        let commanding = tokio::spawn(relay.command(command));
        let sent = tokio::time::timeout(std::time::Duration::from_secs(5), to_extension.recv()).await;
        commanding.abort();
        let sent: Value = serde_json::from_str(&sent.expect("the command was not relayed").unwrap()).unwrap();
        assert_eq!((sent["tabId"].as_i64(), sent["method"].as_str()), (Some(8), Some("Fetch.continueRequest")));
    }

    #[tokio::test]
    async fn a_tab_handed_over_is_named_to_the_extension_that_would_close_it() {
        // #887: the extension closes every tab a run opened when the run lets go of it, so a form left for a person
        // to confirm was lost even though the session had not closed its tab.
        let (out, mut to_extension) = mpsc::unbounded_channel();
        let relay = Arc::new(relay_to(out));
        let keeping = tokio::spawn({
            let relay = relay.clone();
            async move { relay.browser_command("Fastbrowse.keepTarget", json!({"targetId": target_id(7)})).await }
        });
        let sent = tokio::time::timeout(std::time::Duration::from_secs(5), to_extension.recv()).await;
        keeping.abort();
        let sent: Value = serde_json::from_str(&sent.expect("an operation sent").unwrap()).unwrap();
        assert_eq!((sent["op"].as_str(), sent["tabId"].as_i64()), (Some("keepTab"), Some(7)));
    }

    #[test]
    fn image_data_stays_out_of_the_trace() {
        let trace = Trace::collecting();
        let frame =
            json!({"event": "cdp", "method": "Page.screencastFrame", "params": {"data": "AAAA", "sessionId": 1}});
        trace_message(&trace, "from_extension", &frame);
        trace_message(&trace, "from_extension", &json!({"id": 3, "result": {"data": "BBBBBB"}}));
        let events = trace.events();
        assert_eq!(events[0]["message"]["params"]["data"], "<4 characters of image data, not traced>");
        assert_eq!(events[0]["message"]["params"]["sessionId"], 1);
        assert_eq!(events[1]["message"]["result"]["data"], "<6 characters of image data, not traced>");
    }
}
