mod common;

// End-to-end tests of the browser layer against a real headless Chrome and fixture sites.
//
// Where the Python tests replace a session's handler or method (`_prepare_session`, `_on_target_created`,
// `send_raw`, `_before_action`), these put a websocket proxy between the session and Chrome that holds back,
// rewrites, drops or records the CDP messages that code would have seen, so the library runs unchanged.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    Harness, RecordingArtifactSink, chrome, eval_value, find, harness, harness_on, observe_until, sites, turn,
};
use data_encoding::HEXLOWER;
use fastbrowse_browser::adapters::local_chrome::{LocalChromeProcess, find_chrome};
use fastbrowse_browser::error::BrowserError;
use fastbrowse_browser::page::CdpPage;
use fastbrowse_browser::session::{BrowserSession, SessionOptions, str_of};
use fastbrowse_browser::testing;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{Attachment, BrowserConnection, Bytes, LocalChrome, Operation, StepFailure, StepOutcome};
use fastbrowse_core::page::{ActResult, Action, BlockKind, Control, DragPath, DragPoint, Observation, Saved};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

// -- helpers ----------------------------------------------------------------------------------------------------

#[track_caller]
fn wait_until<F, Fut>(predicate: F) -> impl Future<Output = ()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    common::wait_until(predicate, 5.0)
}

async fn eval_active(h: &Harness, expression: &str) -> Value {
    eval_value(&h.session, &active(h), expression).await
}

fn active(h: &Harness) -> String {
    h.session.active_session_id().expect("active session")
}

/// Python's `bool(value)` for what an evaluation returned.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn sha256_hex(content: &[u8]) -> String {
    HEXLOWER.encode(ring::digest::digest(&ring::digest::SHA256, content).as_ref())
}

fn click(target: &Control) -> Action {
    Action { target_id: Some(target.id.clone()), ..Action::new(Operation::Click) }
}

fn hover(target: &Control) -> Action {
    Action { target_id: Some(target.id.clone()), ..Action::new(Operation::Hover) }
}

fn fill(target: &Control, text: &str) -> Action {
    Action { target_id: Some(target.id.clone()), text: Some(text.to_owned()), ..Action::new(Operation::Fill) }
}

async fn act(page: &CdpPage, action: Action, observation: &Observation) -> ActResult {
    page.act(&action, observation).await.expect("act")
}

/// The `loaded_page` fixture: a fresh session on the main site's index.
async fn loaded() -> Option<Harness> {
    let h = harness().await?;
    h.goto("/").await;
    Some(h)
}

// -- a CDP proxy ------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Toward {
    Browser,
    Client,
}

/// What to do with one CDP message: `None` drops it, else it is sent on after the delay. A command carrying
/// `"early_ack": true` is answered at once, as Chrome answers an input event once it accepted it, and is sent on after
/// the delay: the renderer then runs it later than the reply that said it was delivered.
type Hook = Arc<dyn Fn(Toward, Value) -> Option<(Value, Duration)> + Send + Sync>;

mod proxy {
    use futures_util::{SinkExt, Stream, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio_tungstenite::tungstenite::{Error as WsError, Message};

    use super::{Hook, Toward, Value, json};

    /// Listen for one client at a time and relay each to `upstream` through `hook`, returning the address to dial.
    pub async fn start(upstream: String, hook: Hook) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(pump(tcp, upstream.clone(), hook.clone()));
            }
        });
        format!("ws://127.0.0.1:{port}/devtools/browser/proxy")
    }

    async fn pump(tcp: TcpStream, upstream: String, hook: Hook) {
        let Ok(client) = tokio_tungstenite::accept_async(tcp).await else { return };
        let Ok((browser, _)) = tokio_tungstenite::connect_async(upstream.as_str()).await else { return };
        let (mut client_sink, client_stream) = client.split();
        let (mut browser_sink, browser_stream) = browser.split();
        let (to_client, mut client_out) = unbounded_channel::<Message>();
        let (to_browser, mut browser_out) = unbounded_channel::<Message>();
        tokio::spawn(async move {
            while let Some(message) = client_out.recv().await {
                if client_sink.send(message).await.is_err() {
                    return;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(message) = browser_out.recv().await {
                if browser_sink.send(message).await.is_err() {
                    return;
                }
            }
        });
        tokio::spawn(relay(client_stream, to_browser.clone(), Toward::Browser, hook.clone(), to_client.clone()));
        relay(browser_stream, to_client.clone(), Toward::Client, hook, to_browser).await;
    }

    async fn relay(
        mut from: impl Stream<Item = Result<Message, WsError>> + Unpin,
        to: UnboundedSender<Message>,
        toward: Toward,
        hook: Hook,
        back: UnboundedSender<Message>,
    ) {
        // Messages held back go out through one queue, in the order they came in: sleeps of their own wake in either
        // order, and a mouse release that overtook its press is no click.
        let (held, mut held_out) = unbounded_channel::<(tokio::time::Instant, Message)>();
        let held_to = to.clone();
        tokio::spawn(async move {
            while let Some((due, message)) = held_out.recv().await {
                tokio::time::sleep_until(due).await;
                let _ = held_to.send(message);
            }
        });
        while let Some(Ok(message)) = from.next().await {
            let text = match message {
                Message::Text(text) => text,
                // Each side answers its own keepalive.
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) | Message::Binary(_) => continue,
                Message::Close(_) => break,
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
            match hook(toward, value) {
                None => {}
                Some((mut value, delay)) => {
                    if toward == Toward::Browser
                        && value.as_object_mut().is_some_and(|o| o.remove("early_ack").is_some())
                    {
                        let ack = json!({"id": value["id"], "result": {}, "sessionId": value["sessionId"]});
                        let _ = back.send(Message::text(ack.to_string()));
                    }
                    // A hook that turns a command into a reply answers it itself, and Chrome never hears of it.
                    let answered = toward == Toward::Browser && value.get("method").is_none();
                    let to = if answered { back.clone() } else { to.clone() };
                    if delay.is_zero() {
                        let _ = to.send(Message::text(value.to_string()));
                        continue;
                    }
                    let _ = held.send((tokio::time::Instant::now() + delay, Message::text(value.to_string())));
                }
            }
        }
        let _ = to.send(Message::Close(None));
        let _ = back.send(Message::Close(None));
    }
}

/// A session and page on the shared Chrome, reached through a proxy running `hook`.
async fn proxied(connection: BrowserConnection, hook: Hook) -> Option<Harness> {
    let url = proxy::start(connection.cdp_url.clone(), hook).await;
    harness_on(BrowserConnection { cdp_url: url, ..connection }, Config::default(), SessionOptions::default()).await
}

fn expression(value: &Value) -> &str {
    value["params"]["expression"].as_str().unwrap_or_default()
}

fn method(value: &Value) -> &str {
    value["method"].as_str().unwrap_or_default()
}

/// `_announce_late`: hold back Chrome's announcement of new targets, once armed, as a loaded machine did for over two
/// seconds. With `quiet_windows` also armed, the session never hears a window open, as when its handler is replaced.
fn announce_late(late: Arc<AtomicBool>, quiet_windows: Arc<AtomicBool>, seconds: f64) -> Hook {
    Arc::new(move |toward, value| {
        if toward == Toward::Client && late.load(Ordering::SeqCst) {
            if matches!(method(&value), "Target.targetCreated" | "Target.targetInfoChanged") {
                return Some((value, Duration::from_secs_f64(seconds)));
            }
            if method(&value) == "Page.windowOpen" && quiet_windows.load(Ordering::SeqCst) {
                return None;
            }
        }
        Some((value, Duration::ZERO))
    })
}

/// Every command the session sends, with its params.
fn recording(sent: Arc<Mutex<Vec<(String, Value)>>>) -> Hook {
    Arc::new(move |toward, value| {
        if toward == Toward::Browser {
            sent.lock().unwrap().push((method(&value).to_owned(), value["params"].clone()));
        }
        Some((value, Duration::ZERO))
    })
}

// -- tests ------------------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn test_scroll_can_return_to_content_above_the_viewport() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/long-list.html").await;
    let session_id = active(&h);
    let down = act(&h.page, Action::new(Operation::Scroll), &h.observe().await).await;
    assert_eq!(down.outcome, StepOutcome::Executed);
    let (s, sid) = (&h.session, session_id.as_str());
    let scroll_y = || async move { eval_value(s, sid, "window.scrollY").await.as_f64().unwrap_or_default() };
    wait_until(|| async { scroll_y().await > 200.0 }).await;
    let before = scroll_y().await;
    assert_eq!(down.detail, Some(format!("page vertical scroll: 0 -> {before} px")));
    let up = act(&h.page, Action::new(Operation::ScrollUp), &h.observe().await).await;
    assert_eq!(up.outcome, StepOutcome::Executed);
    wait_until(|| async { scroll_y().await < before - 200.0 }).await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_scroll_lands_inside_a_small_window() {
    let Some(h) = harness().await else { return };
    h.goto("/long-list.html").await;
    let session_id = active(&h);
    let small = json!({"width": 400, "height": 300, "deviceScaleFactor": 1, "mobile": false});
    h.session.send("Emulation.setDeviceMetricsOverride", small, Some(&session_id)).await.expect("resize");
    let down = act(&h.page, Action::new(Operation::Scroll), &h.observe().await).await;
    assert_eq!(down.outcome, StepOutcome::Executed);
    let (s, sid) = (&h.session, session_id.as_str());
    wait_until(|| async { eval_value(s, sid, "window.scrollY").await.as_f64().unwrap_or_default() > 200.0 }).await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_observe_lists_controls_and_masks_password() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let sign_in = find(&obs, "Sign in");
    assert!(sign_in.operations.contains(&Operation::Click));

    let password = find(&obs, "Password");
    assert!(password.sensitive);
    let filled = act(&h.page, fill(password, "s3cr3t"), &obs).await;
    assert_eq!(filled.outcome, StepOutcome::Executed);

    let obs2 = h.observe().await;
    let password2 = find(&obs2, "Password");
    assert_eq!(password2.value.as_deref(), Some("\u{2022}".repeat("s3cr3t".len()).as_str()));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_secret_typed_into_text_field_is_masked_but_preserves_value() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let username = find(&obs, "Username");
    let action = Action { secret: true, secret_origin: username.frame_origin.clone(), ..fill(username, "tok-123") };
    assert_eq!(act(&h.page, action, &obs).await.outcome, StepOutcome::Executed);

    let after = h.observe().await;
    let field = find(&after, "Username");
    assert!(field.sensitive && field.value.as_deref() == Some("\u{2022}".repeat("tok-123".len()).as_str()));
    assert_eq!(eval_active(&h, "document.getElementById('username').value").await, json!("tok-123"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_and_click_submits_form_and_page_changed() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let username = find(&obs, "Username");
    let result = act(&h.page, fill(username, "alice"), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    let obs2 = h.observe().await;
    let submit = find(&obs2, "Sign in");
    let result2 = act(&h.page, click(submit), &obs2).await;
    assert_eq!(result2.outcome, StepOutcome::Executed);
    assert!(result2.page_changed);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_the_page_answers_over_fetch_is_judged_by_the_response() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    for (label, changed) in [("Add to cart", true), ("Track", false)] {
        h.goto("/quick-add.html").await;
        let obs = h.observe().await;
        let result = act(&h.page, click(find(&obs, label)), &obs).await;
        assert_eq!((result.outcome, result.page_changed), (StepOutcome::Executed, changed), "{label}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_navigation_that_starts_during_the_settle_wait_is_a_change() {
    // #516: the page reads quiet and unchanged while the action's request is open, then the response starts a
    // navigation, which destroys every later read's execution context until the deadline. That is a change, not an
    // action that left the page as it was.
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let armed = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let destroyed = Arc::new(Mutex::new(Vec::<i64>::new()));
    let (arm, count, ids) = (armed.clone(), reads.clone(), destroyed.clone());
    let hook: Hook = Arc::new(move |toward, value| {
        if !arm.load(Ordering::SeqCst) {
            return Some((value, Duration::ZERO));
        }
        let settle_read = method(&value) == "Runtime.evaluate"
            && value["params"]["expression"].as_str().is_some_and(|e| e.contains("fastbrowse:settle"));
        if toward == Toward::Browser && settle_read && count.fetch_add(1, Ordering::SeqCst) > 0 {
            ids.lock().unwrap().extend(value["id"].as_i64());
        }
        if toward == Toward::Client && value["id"].as_i64().is_some_and(|id| ids.lock().unwrap().contains(&id)) {
            let mut failed =
                json!({"id": value["id"], "error": {"code": -32000, "message": "Execution context was destroyed."}});
            if let Some(session) = value.get("sessionId") {
                failed["sessionId"] = session.clone();
            }
            return Some((failed, Duration::ZERO));
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    let before = h.page.fingerprint().await.expect("fingerprint");
    let requests = h.session.requests_mark();
    // The action's request outlasts the settle; a later, quicker one wakes the settle to read the page again.
    eval_active(&h, "fetch('/slow?ms=8000'); setTimeout(() => fetch('/slow?ms=100'), 1000); 0").await;
    wait_until(|| async { h.session.requests_open_since(requests) }).await;
    armed.store(true, Ordering::SeqCst);
    let changed = h.page.changed_since(&before, Some(requests)).await.expect("settled");
    assert!(reads.load(Ordering::SeqCst) >= 2, "the settle never read the page again");
    assert!(changed);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_covered_click_dispatches_nothing() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let opened = act(&h.page, click(find(&obs, "Open modal")), &obs).await;
    assert_eq!(opened.outcome, StepOutcome::Executed);

    let obs2 = h.observe().await;
    let result = act(&h.page, click(find(&obs2, "Covered target")), &obs2).await;
    assert_eq!(result.outcome, StepOutcome::Covered);
    assert!(!result.page_changed);

    let clicked = eval_active(&h, "document.getElementById('covered-target').dataset.clicked || null").await;
    assert_eq!(clicked, Value::Null);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_visually_hidden_radio_is_pressed_through_its_label() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/swatches.html").await;
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Blue")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(eval_active(&h, "document.getElementById('blue').checked").await, json!(true));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_small_fixed_child_does_not_hide_full_window_cover_from_hit_test() {
    let _turn = turn().await;
    for shadow in [false, true] {
        let Some(h) = loaded().await else { return };
        let session_id = active(&h);
        let html = if shadow {
            concat!(
                "(()=>{document.body.innerHTML = '<button id=target>Covered target</button><x-cover></x-cover>'; ",
                "const host = document.querySelector('x-cover'); ",
                "host.style.cssText = 'display:block;position:fixed;inset:0;z-index:9999;transform:translateZ(0)'; ",
                "const root = host.attachShadow({mode:'open'}); ",
                "root.innerHTML = '<div class=child style=\"position:fixed;background:#000\"></div>'; ",
                "const r = document.getElementById('target').getBoundingClientRect(); ",
                "const child = root.querySelector('.child'); child.style.left = r.left+'px'; ",
                "child.style.top = r.top+'px'; child.style.width = r.width+'px'; ",
                "child.style.height = r.height+'px'; return true})()",
            )
        } else {
            concat!(
                "document.body.innerHTML = '<button id=target>Covered target</button>' + ",
                "'<div style=\"position:fixed;inset:0;z-index:9999;transform:translateZ(0)\">' + ",
                "'<div style=\"position:fixed;left:0;top:0;width:128px;height:128px;background:#000\"></div>' + ",
                "'</div>'; true",
            )
        };
        eval_value(&h.session, &session_id, html).await;
        let obs = h.observe().await;
        let target = find(&obs, "Covered target");
        let result = act(&h.page, click(target), &obs).await;
        assert_eq!(result.outcome, StepOutcome::Covered, "shadow={shadow}");
        let clicked =
            eval_value(&h.session, &session_id, "document.getElementById('target').dataset.clicked || null").await;
        assert_eq!(clicked, Value::Null, "shadow={shadow}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_dom_swap_after_observe_makes_act_stale() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let target = find(&obs, "Swap target");

    eval_active(&h, "document.getElementById('swap-trigger').click(); true").await;

    let result = act(&h.page, click(target), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Stale);
    assert!(!result.page_changed);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_renamed_during_input_readiness_is_stale() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let target = find(&obs, "Swap target");
    eval_active(
        &h,
        "const button = document.getElementById('swap-target'); \
         button.addEventListener('pointerenter', () => { \
             window.addEventListener('fastbrowse-input-ping', () => { button.textContent = 'Updated'; }, {once: true}); \
         }, {once: true}); true",
    )
    .await;
    let result = act(&h.page, click(target), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Stale);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_upload_bytes_match_sha256() {
    let _turn = turn().await;
    use ring::rand::SecureRandom;

    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let file_input = obs.controls.iter().find(|c| c.input_type.as_deref() == Some("file")).expect("file input");
    let mut content = vec![0; 4096];
    ring::rand::SystemRandom::new().fill(&mut content).expect("random bytes");
    let attachment = Attachment {
        name: "payload.bin".into(),
        mime_type: "application/octet-stream".into(),
        content: Bytes(content.clone()),
    };

    let action =
        Action { target_id: Some(file_input.id.clone()), files: vec![attachment], ..Action::new(Operation::Upload) };
    let result = act(&h.page, action, &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    let sha = "document.getElementById('upload-sha').textContent";
    let hr = &h;
    wait_until(move || async move { truthy(&eval_active(hr, sha).await) }).await;
    assert_eq!(eval_active(&h, sha).await, json!(sha256_hex(&content)));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_download_becomes_artifact_with_checksum() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Download attachment")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    let sink = &h.sink;
    wait_until(move || async move { !sink.artifacts.lock().unwrap().is_empty() }).await;
    let artifact = h.sink.artifacts.lock().unwrap()[0].clone();
    let expected = sha256_hex(b"fastbrowse fixture attachment bytes for download checksum test");
    assert_eq!(artifact.sha256, expected);
    assert_eq!(h.session.artifacts(), vec![artifact]);
    h.close().await;
}

/// The orders-report shape: a link whose target is a file, which Chrome downloads instead of navigating. The tab keeps
/// its page, so the click must count the download as its effect, and the next observation must carry its rows.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_that_downloads_is_a_page_change_not_a_dead_click() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        "document.body.innerHTML = \"<p>Download the <a href='/report.csv?short'>Orders report</a>.</p>\";",
    )
    .await;
    let obs = observe_until(&h.page, "Orders report").await;
    let result = act(&h.page, click(find(&obs, "Orders report")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(result.page_changed, "a click that downloaded a file moved the run, not the page");
    let glance = h.page.glance().await.expect("glance after download");
    assert!(!glance.viewport_text.contains("139.79"), "a frame check leaves the download notice pending");
    let landed = h.observe().await;
    assert!(landed.viewport_text.contains("139.79"));
    h.close().await;
}

/// A download of a `blob:` address has no response for `Fetch` to pause: Chrome saves it on its own, so the run reads
/// it back from the page, in a world its scripts cannot reach, and the click that made it is a page change, not a dead
/// click.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_that_downloads_a_blob_keeps_the_file() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        "window.fetch = () => Promise.reject(new Error('the page replaced fetch')); \
         FileReader.prototype.readAsDataURL = function () { throw new Error('the page replaced the reader'); }; \
         document.body.innerHTML = \"<a id='save' download='notes.txt'>Save notes</a>\"; \
         document.getElementById('save').href = URL.createObjectURL(new Blob(['blob download bytes']));",
    )
    .await;
    let obs = observe_until(&h.page, "Save notes").await;
    let result = act(&h.page, click(find(&obs, "Save notes")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(result.page_changed, "a click that downloaded a file moved the run, not the page");
    let artifacts = h.session.artifacts();
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].name, "notes.txt");
    assert_eq!(artifacts[0].sha256, sha256_hex(b"blob download bytes"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_saving_the_same_download_again_is_not_new_progress() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(&h, "document.body.innerHTML = \"<a href='/report.csv?short'>Orders report</a>\";").await;
    let before = observe_until(&h.page, "Orders report").await;
    let first = act(&h.page, click(find(&before, "Orders report")), &before).await;
    let after = h.observe().await;
    let second = act(&h.page, click(find(&after, "Orders report")), &after).await;
    assert!(h.session.download_settled(1, 10.0).await);
    let saved: Vec<Saved> = h.session.downloads().into_iter().map(|download| download.outcome).collect();
    h.close().await;
    assert_eq!(saved, [Saved::Kept, Saved::Again]);
    assert_eq!(first.outcome, StepOutcome::Executed);
    assert!(first.page_changed, "the first file supplies new evidence");
    assert_eq!(second.outcome, StepOutcome::Executed);
    assert!(!second.page_changed, "saving an identical file again must not renew progress");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_cross_origin_iframe_control_is_observed_and_clickable() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = observe_until(&h.page, "Frame button").await;
    let frame_button = find(&obs, "Frame button");
    let frame_id = frame_button.frame_id.clone().expect("a frame's control names its frame");

    let result = act(&h.page, click(frame_button), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    let frame_session_id =
        h.session.frame_sessions().into_iter().find(|(f, _)| *f == frame_id).map(|(_, s)| s).expect("frame session");
    let value = eval_value(&h.session, &frame_session_id, "document.getElementById('frame-button').textContent").await;
    assert_eq!(value, json!("Clicked"));
    h.close().await;
}

/// Two ports of one host are two origins of one site, so Chrome keeps each frame in its parent's process and attaches
/// no session to it, unlike the cross-site frame above. A booking widget served from a sibling subdomain of its host
/// page showed the run the frame and none of its controls. Here one such frame sits in another, each below the fold of
/// the document around it.
#[tokio::test(flavor = "multi_thread")]
async fn test_controls_of_same_site_cross_origin_frames_are_observed_and_take_input() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    let inner = common::serve(frames.clone(), None, posted.clone());
    let middle = common::serve(frames.clone(), Some(format!("http://127.0.0.1:{inner}")), posted.clone());
    let outer = common::serve(frames, Some(format!("http://127.0.0.1:{middle}")), posted);
    h.page.navigate(&format!("http://127.0.0.1:{outer}/outer.html"), None).await.expect("navigate");

    let obs = observe_until(&h.page, "Frame button").await;
    assert_eq!(obs.inaccessible_frames, 0, "{:?}", obs.inaccessible_frame_origins);
    let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(result.page_changed && !result.no_click, "{result:?}");

    let obs = h.observe().await;
    let result = act(&h.page, fill(find(&obs, "Frame field"), "typed"), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");

    let obs = h.observe().await;
    assert_eq!(find(&obs, "Frame field").value.as_deref(), Some("typed"));
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Clicked") && capture.text.contains("Inside the middle frame"), "{}", capture.text);
    h.close().await;
}

/// A window already open when the run attaches has loaded its frames, and reports no navigation for them.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_same_site_frame_loaded_before_the_run_attached_is_read() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    let inner = common::serve(frames.clone(), None, posted.clone());
    let outer = common::serve(frames, Some(format!("http://127.0.0.1:{inner}")), posted);
    let window = {
        let Some(owner) = harness().await else { return };
        let url = format!("http://127.0.0.1:{outer}/middle.html?open-frames");
        let created = owner.session.send("Target.createTarget", json!({"url": url}), None).await.expect("create");
        let window = str_of(&created["targetId"]);
        let attach = json!({"targetId": window, "flatten": true});
        let attached = owner.session.send("Target.attachToTarget", attach, None).await.expect("attach");
        let session = str_of(&attached["sessionId"]);
        // A document is complete only once its frames are.
        wait_until(|| async {
            let loaded = "location.href.includes('open-frames') && document.readyState === 'complete'";
            eval_value(&owner.session, &session, loaded).await == json!(true)
        })
        .await;
        let targets = owner.session.send("Target.getTargets", json!({}), None).await.expect("targets");
        let framed = targets["targetInfos"].as_array().expect("targets").iter().any(|t| t["type"] == "iframe");
        assert!(!framed, "the frame has no target of its own: {targets}");
        owner.close().await;
        window
    };
    let attached = BrowserConnection { attach: true, target_match: Some("open-frames".into()), ..connection };
    let Some(h) = harness_on(attached, Config::default(), SessionOptions::default()).await else { return };
    assert_eq!(h.session.active_target_id(), window);
    let obs = observe_until(&h.page, "Frame button").await;
    let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
    assert!(result.outcome == StepOutcome::Executed && !result.no_click, "{result:?}");
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Clicked"), "{}", capture.text);
    h.session.send("Target.closeTarget", json!({"targetId": window}), None).await.expect("close");
    h.close().await;
}

// -- frames of one site and another origin ------------------------------------------------------------------------

/// `host.html` on one port framing `widget.html` on another, so the frame stays in its parent's process.
async fn framed_widget() -> Option<(Harness, u16, u16)> {
    let h = harness().await?;
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    let inner = common::serve(frames.clone(), None, posted.clone());
    let outer = common::serve(frames, Some(format!("http://127.0.0.1:{inner}")), posted);
    h.page.navigate(&format!("http://127.0.0.1:{outer}/host.html"), None).await.expect("navigate");
    observe_until(&h.page, "Frame button").await;
    Some((h, outer, inner))
}

async fn widget_text(h: &Harness) -> String {
    h.page.capture().await.expect("capture").text
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_point_in_a_bordered_padded_transformed_or_scrolled_frame_lands_where_it_is_drawn() {
    let _turn = turn().await;
    for style in [
        "border:10px solid; padding:40px",
        "transform:scale(0.5); transform-origin:0 0",
        "border:6px solid; padding:12px; transform:rotate(8deg) scale(1.3); margin:80px",
        "margin-top:1700px; margin-left:30px",
        "transform:scale(2); transform-origin:0 0; margin-top:500px",
    ] {
        let Some((h, ..)) = framed_widget().await else { return };
        let script = format!("document.getElementById('widget').style.cssText += ';{style}'");
        eval_active(&h, &script).await;
        let obs = h.observe().await;
        let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
        assert_eq!(result.outcome, StepOutcome::Executed, "{style}: {result:?}");
        assert!(widget_text(&h).await.contains("Clicked 1"), "{style}: {result:?}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_control_under_the_parent_pages_overlay_is_covered_and_nothing_is_pressed() {
    let _turn = turn().await;
    // Over the whole frame from the start, and drawn only once the pointer is over the frame.
    let always = "document.body.append(window.cover)";
    let on_hover = "document.getElementById('widget').addEventListener('pointerenter', \
                    () => document.body.append(window.cover))";
    for show in [always, on_hover] {
        let Some((h, ..)) = framed_widget().await else { return };
        let obs = h.observe().await;
        let setup = format!(
            "window.pressed = 0; window.cover = Object.assign(document.createElement('div'), \
             {{onmousedown: () => window.pressed++}}); \
             window.cover.style.cssText = 'position:fixed; inset:0; background:#000'; {show}"
        );
        eval_active(&h, &setup).await;
        let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
        assert_ne!(result.outcome, StepOutcome::Executed, "{show}: {result:?}");
        assert_eq!(eval_active(&h, "window.pressed").await, json!(0), "{show}: the overlay was pressed");
        assert!(!widget_text(&h).await.contains("Clicked"), "{show}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_change_inside_a_frame_alone_is_a_changed_page() {
    let _turn = turn().await;
    let Some((h, ..)) = framed_widget().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
    assert!(result.page_changed, "{result:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_button_in_a_frame_that_opens_a_file_input_uploads_through_its_chooser() {
    let _turn = turn().await;
    let Some((h, ..)) = framed_widget().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Pick file")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    let obs = h.observe().await;
    assert!(
        obs.controls.iter().any(|c| c.label.contains("Pick file") && c.operations.contains(&Operation::Upload)),
        "{:?}",
        obs.controls.iter().map(|c| (&c.label, &c.operations)).collect::<Vec<_>>()
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_that_is_gone_reads_as_a_stale_target_and_leaves_no_session() {
    let _turn = turn().await;
    let Some((h, outer, _)) = framed_widget().await else { return };
    let obs = h.observe().await;
    eval_active(&h, "document.getElementById('widget').remove()").await;
    let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Stale, "{result:?}");

    h.page.navigate(&format!("http://127.0.0.1:{outer}/host.html"), None).await.expect("navigate");
    observe_until(&h.page, "Frame button").await;
    // Another site takes a process of its own, and Chrome reports nothing of the old document's frames.
    h.page.navigate(&format!("http://localhost:{outer}/widget.html"), None).await.expect("navigate");
    h.observe().await;
    assert!(h.session.frame_sessions().is_empty(), "{:?}", h.session.frame_sessions());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_outside_the_runs_sites_is_given_no_world_of_its_own() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    let inner = common::serve(frames.clone(), None, posted.clone());
    let outer = common::serve(frames, Some(format!("http://127.0.0.1:{inner}")), posted);
    let worlds = Arc::new(Mutex::new(Vec::new()));
    let seen = worlds.clone();
    let hook: Hook = Arc::new(move |_, message: Value| {
        if message["method"] == "Page.createIsolatedWorld" {
            seen.lock().unwrap().push(str_of(&message["params"]["frameId"]));
        }
        Some((message, Duration::ZERO))
    });
    let allowed = Some(vec![format!("http://127.0.0.1:{outer}")]);
    let url = proxy::start(connection.cdp_url.clone(), hook).await;
    let scoped = BrowserConnection { cdp_url: url, allowed_origins: allowed, ..connection };
    let Some(h) = harness_on(scoped, Config::default(), SessionOptions::default()).await else { return };
    h.page.navigate(&format!("http://127.0.0.1:{outer}/host.html"), None).await.expect("navigate");
    let obs = h.observe().await;
    assert!(!obs.controls.iter().any(|c| c.label.contains("Frame button")));
    h.page.capture().await.expect("capture");
    let tree = h.session.send("Page.getFrameTree", json!({}), Some(&active(&h))).await.expect("tree");
    let child = str_of(&tree["frameTree"]["childFrames"][0]["frame"]["id"]);
    assert!(!worlds.lock().unwrap().contains(&child), "{:?}", worlds.lock().unwrap());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_that_navigates_to_a_blob_of_its_own_is_still_read() {
    let _turn = turn().await;
    let Some((h, ..)) = framed_widget().await else { return };
    let obs = h.observe().await;
    act(&h.page, click(find(&obs, "Open blob")), &obs).await;
    observe_until(&h.page, "Blob button").await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_wrapper_that_only_listens_for_clicks_around_a_frame_is_not_a_control() {
    let _turn = turn().await;
    let Some((h, ..)) = framed_widget().await else { return };
    let obs = h.observe().await;
    let labels: Vec<_> = obs.controls.iter().map(|c| &c.label).collect();
    assert!(!labels.iter().any(|label| label.contains("Host page")), "{labels:?}");
    h.close().await;
}

/// Scaled or rotated frames map through their corners; a perspective one does not, and is not pressed into.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_drawn_in_perspective_is_not_pressed() {
    let _turn = turn().await;
    let Some((h, ..)) = framed_widget().await else { return };
    let obs = h.observe().await;
    eval_active(
        &h,
        "document.getElementById('widget').style.cssText += \
         ';transform-origin:0 0; transform:perspective(400px) rotateY(30deg)'",
    )
    .await;
    let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Covered, "{result:?}");
    assert!(!widget_text(&h).await.contains("Clicked"));
    h.close().await;
}

/// A window the run attaches to with `url` already loaded, limited to `allowed`.
async fn attached_to(url: String, allowed: Vec<String>) -> Option<(Harness, String)> {
    let connection = chrome().cloned()?;
    let window = {
        let owner = harness().await?;
        let created = owner.session.send("Target.createTarget", json!({"url": url}), None).await.expect("create");
        let window = str_of(&created["targetId"]);
        let attach = json!({"targetId": window, "flatten": true});
        let attached = owner.session.send("Target.attachToTarget", attach, None).await.expect("attach");
        let session = str_of(&attached["sessionId"]);
        // A document is complete only once its frames are.
        wait_until(|| async {
            let loaded = "location.href !== 'about:blank' && document.readyState === 'complete'";
            eval_value(&owner.session, &session, loaded).await == json!(true)
        })
        .await;
        owner.close().await;
        window
    };
    let scoped =
        BrowserConnection { attach: true, target_match: Some(url), allowed_origins: Some(allowed), ..connection };
    Some((harness_on(scoped, Config::default(), SessionOptions::default()).await?, window))
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_press_on_an_allowed_frames_control_never_lands_in_a_frame_outside_the_runs_sites() {
    let _turn = turn().await;
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    // Outside the grant, in the parent's process and in one of its own.
    for excluded_host in ["127.0.0.1", "localhost"] {
        let excluded = common::serve(frames.clone(), None, posted.clone());
        let inner = common::serve(frames.clone(), Some(format!("http://{excluded_host}:{excluded}")), posted.clone());
        let outer = common::serve(frames.clone(), Some(format!("http://127.0.0.1:{inner}")), posted.clone());
        let allowed = vec![format!("http://127.0.0.1:{outer}"), format!("http://127.0.0.1:{inner}")];
        let url = format!("http://127.0.0.1:{outer}/holder.html");
        let Some((h, window)) = attached_to(url, allowed).await else { return };
        let obs = observe_until(&h.page, "Wrapper").await;
        let result = act(&h.page, click(find(&obs, "Wrapper")), &obs).await;
        assert_eq!(result.outcome, StepOutcome::Covered, "{excluded_host}: {result:?}");
        h.session.send("Target.closeTarget", json!({"targetId": window}), None).await.expect("close");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_showing_a_blob_document_is_given_no_session_in_a_run_limited_to_its_sites() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    let inner = common::serve(frames.clone(), None, posted.clone());
    let outer = common::serve(frames, Some(format!("http://127.0.0.1:{inner}")), posted);
    let allowed = vec![format!("http://127.0.0.1:{outer}"), format!("http://127.0.0.1:{inner}")];
    let scoped = BrowserConnection { allowed_origins: Some(allowed), ..connection };
    let Some(h) = harness_on(scoped, Config::default(), SessionOptions::default()).await else { return };
    h.page.navigate(&format!("http://127.0.0.1:{outer}/host.html"), None).await.expect("navigate");
    let obs = observe_until(&h.page, "Open blob").await;
    act(&h.page, click(find(&obs, "Open blob")), &obs).await;
    wait_until(|| async { h.session.frame_sessions().is_empty() }).await;
    let obs = h.observe().await;
    assert!(!obs.controls.iter().any(|c| c.label.contains("Blob button")));
    h.close().await;
}

/// The frame chain `outer.html` -> `middle.html` -> `iframe.html`, with each inner origin on the host given.
async fn chained(h: &Harness, middle_host: &str, inner_host: &str) {
    let posted = Arc::new(Mutex::new(Vec::new()));
    let frames = common::sites_dir().join("iframe");
    let inner = common::serve(frames.clone(), None, posted.clone());
    let middle = common::serve(frames.clone(), Some(format!("http://{inner_host}:{inner}")), posted.clone());
    let outer = common::serve(frames, Some(format!("http://{middle_host}:{middle}")), posted);
    h.page.navigate(&format!("http://127.0.0.1:{outer}/outer.html"), None).await.expect("navigate");
    observe_until(&h.page, "Frame button").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_frames_of_both_kinds_nested_in_each_other_are_read_and_take_input() {
    let _turn = turn().await;
    // A frame of the page's site holding one of another site, and the other way round.
    for (middle_host, inner_host) in [("127.0.0.1", "localhost"), ("localhost", "localhost")] {
        let Some(h) = harness().await else { return };
        chained(&h, middle_host, inner_host).await;
        let sessions = h.session.frame_sessions();
        let local = sessions.iter().filter(|(_, session)| session.contains('#')).count();
        assert_eq!((sessions.len(), local), (2, 1), "{middle_host}: {sessions:?}");
        let page = active(&h);
        let middle = sessions.iter().find(|(_, s)| h.session.frame_parent_session(s).as_deref() == Some(&page));
        let middle = &middle.expect("the middle frame").1;
        let nested = sessions.iter().any(|(_, s)| h.session.frame_parent_session(s).as_ref() == Some(middle));
        assert!(nested, "{middle_host}: {sessions:?}");
        let obs = h.observe().await;
        let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
        assert_eq!(result.outcome, StepOutcome::Executed, "{middle_host}: {result:?}");
        assert!(result.page_changed, "{middle_host}: {result:?}");
        let capture = h.page.capture().await.expect("capture");
        assert!(capture.text.contains("Clicked"), "{middle_host}: {}", capture.text);
        assert_eq!(capture.inaccessible_frames, 0, "{middle_host}");
        h.close().await;
    }
}

/// The process of a frame can go while one inside it is being read.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_nested_frame_whose_process_goes_away_reads_as_a_stale_target() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let gone = Arc::new(Mutex::new(None::<String>));
    let lost = gone.clone();
    let hook: Hook = Arc::new(move |_, mut message: Value| {
        if message["method"] == "Runtime.evaluate" && message["sessionId"].as_str() == lost.lock().unwrap().as_deref() {
            message = json!({"id": message["id"], "sessionId": message["sessionId"],
                             "error": {"code": -32001, "message": "Session with given id not found."}});
        }
        Some((message, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    chained(&h, "localhost", "localhost").await;
    let obs = h.observe().await;
    let process = h.session.frame_sessions().into_iter().map(|(_, s)| s).find(|s| !s.contains('#'));
    *gone.lock().unwrap() = process;
    let result = act(&h.page, click(find(&obs, "Frame button")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Stale, "{result:?}");
    *gone.lock().unwrap() = None;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drag_in_a_frame_read_through_its_parents_process_is_refused_before_any_press() {
    let _turn = turn().await;
    let Some((h, ..)) = framed_widget().await else { return };
    let obs = h.observe().await;
    let pad = find(&obs, "Drawing pad").id.clone();
    let at = |x, y| DragPoint { x, y };
    let path = DragPath { press: at(0.2, 0.2), points: vec![at(0.5, 0.5)], release: at(0.8, 0.8), shift: false };
    let destination = find(&obs, "Frame button").id.clone();
    for (drag_path, destination_id) in [(Some(path), None), (None, Some(destination))] {
        let drag = Action { target_id: Some(pad.clone()), drag_path, destination_id, ..Action::new(Operation::Drag) };
        let result = act(&h.page, drag, &obs).await;
        assert_eq!(result.outcome, StepOutcome::Failed, "{result:?}");
        assert!(result.detail.as_deref().is_some_and(|d| d.contains("embedded frame")), "{result:?}");
        assert!(!widget_text(&h).await.contains("Stroke"), "the frame was pressed");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_that_opens_a_tab_continues_there() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let opener_tab = obs.tabs.iter().find(|t| t.active).expect("active tab").clone();
    let result = act(&h.page, click(find(&obs, "Open popup")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(result.page_changed);

    let s = &h.session;
    wait_until(move || async move { s.tabs().iter().any(|t| t.url.contains("popup.html")) }).await;
    let obs2 = h.observe().await;
    assert!(obs2.url.contains("popup.html"));
    find(&obs2, "Popup button");

    let switch = Action { tab_id: Some(opener_tab.id.clone()), ..Action::new(Operation::SwitchTab) };
    let back = act(&h.page, switch, &obs2).await;
    assert_eq!(back.outcome, StepOutcome::Executed);
    find(&h.observe().await, "Open popup");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_viewport_is_applied_to_popup_tabs() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let Some(h) = common::harness_on(
        connection,
        Config::default(),
        SessionOptions { viewport: Some((640, 480)), ..Default::default() },
    )
    .await
    else {
        return;
    };
    h.goto("/").await;
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Open popup")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    let s = &h.session;
    wait_until(move || async move { s.tabs().iter().any(|t| t.url.contains("popup.html")) }).await;
    assert_eq!(
        eval_value(&h.session, &h.session.active_session_id().unwrap(), "innerWidth + 'x' + innerHeight").await,
        json!("640x480")
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_new_tab_slow_to_set_up_is_still_followed() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let slow = Arc::new(AtomicBool::new(false));
    let armed = slow.clone();
    // `Runtime.enable` is sent by `prepare_session` alone, so holding it back makes every later setup slow.
    let hook: Hook = Arc::new(move |toward, value| {
        if toward == Toward::Browser && armed.load(Ordering::SeqCst) && method(&value) == "Runtime.enable" {
            // A loaded browser took seconds to answer a new tab's setup, past any fixed allowance for it.
            return Some((value, Duration::from_secs_f64(2.5)));
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    let obs = h.observe().await;
    slow.store(true, Ordering::SeqCst);
    let result = act(&h.page, click(find(&obs, "Open popup")), &obs).await;
    assert!(
        result.outcome == StepOutcome::Executed && result.detail.as_deref() == Some("opened a new tab, now active")
    );
    find(&h.observe().await, "Popup button");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_new_tab_announced_late_is_still_followed() {
    let _turn = turn().await;
    for opener in ["window.open", "link"] {
        let Some(connection) = chrome().cloned() else { return };
        let (late, quiet) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let Some(h) = proxied(connection, announce_late(late.clone(), quiet.clone(), 2.5)).await else { return };
        h.goto("/").await;
        eval_active(
            &h,
            "document.body.insertAdjacentHTML('beforeend', '<a href=\"/popup.html\" target=\"_blank\">New window \
             link</a>')",
        )
        .await;
        let obs = h.observe().await;
        late.store(true, Ordering::SeqCst);
        if opener == "link" {
            // The link names a new browsing context, which is enough to wait for its tab without Chrome saying so.
            quiet.store(true, Ordering::SeqCst);
        }
        let label = if opener == "window.open" { "Open popup" } else { "New window link" };
        let result = act(&h.page, click(find(&obs, label)), &obs).await;
        assert!(
            result.outcome == StepOutcome::Executed && result.detail.as_deref() == Some("opened a new tab, now active"),
            "{opener}: {result:?}"
        );
        find(&h.observe().await, "Popup button");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_new_tab_whose_opener_is_reported_late_is_still_followed() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let armed = Arc::new(AtomicBool::new(false));
    let strip = armed.clone();
    // Chrome can name the opener only in a later update of the target's info.
    let hook: Hook = Arc::new(move |toward, mut value| {
        if toward == Toward::Client
            && strip.load(Ordering::SeqCst)
            && method(&value) == "Target.targetCreated"
            && let Some(info) = value["params"]["targetInfo"].as_object_mut()
        {
            info.remove("openerId");
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    let obs = h.observe().await;
    armed.store(true, Ordering::SeqCst);
    let result = act(&h.page, click(find(&obs, "Open popup")), &obs).await;
    assert!(
        result.outcome == StepOutcome::Executed && result.detail.as_deref() == Some("opened a new tab, now active")
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_that_opens_no_window_does_not_wait_for_one() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let late = Arc::new(AtomicBool::new(false));
    let Some(h) = proxied(connection, announce_late(late.clone(), Arc::default(), 2.5)).await else { return };
    h.goto("/").await;
    let obs = h.observe().await;
    late.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let result = act(&h.page, click(find(&obs, "Shadow button")), &obs).await;
    assert!(result.outcome == StepOutcome::Executed && result.detail.is_none());
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_draw_wait_timeout_does_not_queue_a_second_page_evaluation() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let armed = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let (hold, counted) = (armed.clone(), calls.clone());
    // The measuring evaluation is held unanswered, as a renderer synchronously blocked past the draw wait leaves it.
    let hook: Hook = Arc::new(move |toward, value| {
        if toward == Toward::Browser
            && hold.load(Ordering::SeqCst)
            && method(&value) == "Runtime.evaluate"
            && value["params"]["expression"].as_str().is_some_and(|e| e.contains("const announced = "))
        {
            counted.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    let obs = h.observe().await;
    armed.store(true, Ordering::SeqCst);
    let error = h.page.act(&click(find(&obs, "Shadow button")), &obs).await.expect_err("the page did not draw");
    assert!(matches!(&error, BrowserError::PageUnresponsive(m) if m.message.contains("did not draw")), "{error:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_tab_opened_from_a_cross_site_frame_is_followed() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    // A frame session attaches before its document loads, so wait for the frame's own control first.
    observe_until(&h.page, "Frame button").await;
    let frame_session = h.session.frame_sessions()[0].1.clone();
    let main = &sites().main;
    let inserted = eval_value(
        &h.session,
        &frame_session,
        &format!(
            "document.body.insertAdjacentHTML('beforeend', '<a href=\"{main}/popup.html\" target=\"_blank\">Frame \
             window link</a>'); true"
        ),
    )
    .await;
    assert_eq!(inserted, json!(true), "the link was not inserted into the frame");
    let obs = observe_until(&h.page, "Frame window link").await;
    let result = act(&h.page, click(find(&obs, "Frame window link")), &obs).await;
    assert!(
        result.outcome == StepOutcome::Executed && result.detail.as_deref() == Some("opened a new tab, now active")
    );
    find(&h.observe().await, "Popup button");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_confirm_dialog_handled_via_dialog_operation() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Confirm")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    let s = &h.session;
    wait_until(move || async move { s.pending_dialog().is_some() }).await;

    let obs2 = h.observe().await;
    let dialog = obs2.dialog.as_ref().expect("dialog");
    assert_eq!(dialog.kind, "confirm");

    let accept = Action { accept_dialog: Some(true), ..Action::new(Operation::Dialog) };
    let handled = act(&h.page, accept, &obs2).await;
    assert_eq!(handled.outcome, StepOutcome::Executed);

    let value = eval_active(&h, "document.getElementById('dialog-result').textContent").await;
    assert_eq!(value, json!("confirmed"));
    h.close().await;
}

/// Deleting a draft opened a confirm dialog, and the read that followed evaluated the blocked page until the command
/// deadline, so the run ended unavailable before it could answer the dialog.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_capture_under_a_dialog_returns_without_reading_the_blocked_page() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Confirm")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    let s = &h.session;
    wait_until(move || async move { s.pending_dialog().is_some() }).await;
    let capture = tokio::time::timeout(std::time::Duration::from_secs(5), h.page.capture())
        .await
        .expect("the capture did not wait on the blocked page")
        .expect("a capture");
    assert!(capture.text.is_empty(), "{:?}", capture.text);
    assert!(h.session.pending_dialog().is_some());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_unnamed_card_controls_are_named_by_their_icon_and_card() {
    let _turn = turn().await;
    // A gallery's icon-only trash controls read "button" beside an edit link, so the choice picked the edit link or
    // refused the trash control it could not tie to an image.
    let Some(h) = harness().await else { return };
    h.goto("/gallery.html").await;
    let obs = h.observe().await;
    let buttons: Vec<(&str, Option<&str>)> =
        obs.controls.iter().filter(|c| c.role == "button").map(|c| (c.label.as_str(), c.context.as_deref())).collect();
    assert_eq!(
        buttons,
        vec![
            ("trash icon", Some("old-banner.png")),
            ("trash icon", Some("new-banner.png")),
            ("trash can icon", Some("old-logo.png")),
            // A uniquely named control is still named by its card, so a delete is tied to the image it removes.
            ("Delete image", Some("new-logo.png")),
            ("delete icon", Some("old-icon.png")),
            ("Remove from gallery", Some("new-icon.png")),
            // The card's action row has its own caption, which every card repeats and which names no image.
            ("x circle icon", Some("Alpha")),
        ]
    );
    let trash = obs.controls.iter().find(|c| c.label == "trash can icon").expect("trash can");
    let result = act(&h.page, click(trash), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    let s = &h.session;
    wait_until(move || async move { s.pending_dialog().is_some() }).await;
    let confirm = h.observe().await;
    assert!(confirm.dialog.as_ref().is_some_and(|d| d.message == "Delete old-logo.png?"));
    let accept = Action { accept_dialog: Some(true), ..Action::new(Operation::Dialog) };
    let handled = timeout(Duration::from_secs(10), act(&h.page, accept, &confirm)).await.expect("in time");
    assert_eq!(handled.outcome, StepOutcome::Executed);
    let status = "document.getElementById('status').textContent";
    assert_eq!(eval_active(&h, status).await, json!("Deleted c3"));
    let after = h.observe().await;
    assert!(after.controls.iter().filter(|c| c.label == "trash can icon").map(|c| &c.context).next().is_none());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_identical_labels_carry_their_card_as_context() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let adds: Vec<Option<&str>> =
        obs.controls.iter().filter(|c| c.label == "Add to cart").map(|c| c.context.as_deref()).collect();
    assert_eq!(adds, vec![Some("Brass Kettle"), Some("Copper Pan")]);
    // The price sits in a wrapper closer to the button than the card is; the card is what tells them apart.
    assert_eq!(find(&obs, "Sign in").context, None);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_unique_controls_in_repeated_cards_keep_their_card_context() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = '<section><h2>Comments</h2>' +
          '<div class="comment-card"><p>Ada</p><button>Hide 3 Replies</button></div>' +
          '<div class="comment-card"><p>Grace</p><button>Hide 4 Replies</button></div>' +
          '<div role="row"><span role="cell">Order A</span> <span role="cell"><button>Hide 5 Replies</button></span></div>' +
          '<div role="row"><span role="cell">Order B</span> <span role="cell"><button>Hide 6 Replies</button></span></div></section>'"#,
    )
    .await;
    let obs = observe_until(&h.page, "Hide 3 Replies").await;
    let contexts: Vec<Option<String>> =
        obs.controls.iter().filter(|c| c.label.starts_with("Hide ")).map(|c| c.context.clone()).collect();
    assert_eq!(
        contexts,
        vec![Some("Ada".into()), Some("Grace".into()), Some("Order A".into()), Some("Order B".into())]
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_lazily_built_menu_is_observed_after_the_click_that_opens_it() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let opener = find(&obs, "Search or jump to");
    assert_eq!(act(&h.page, click(opener), &obs).await.outcome, StepOutcome::Executed);
    // No re-observation loop here: the menu must be there on the next observation the agent takes.
    assert!(h.observe().await.controls.iter().any(|c| c.label == "Jump to a repository"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_shadow_dom_button_is_clickable() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Shadow button")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    assert_eq!(eval_active(&h, "window.__shadowClicked === true").await, json!(true));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_record_keeps_a_value_it_only_draws() {
    let Some(h) = loaded().await else { return };
    let card = |rating: &str, title: &str| {
        format!(
            "<article class='card'><p class='rating {rating}'><i></i><i></i></p><h3>{title}</h3><p>Stock</p></article>"
        )
    };
    let html = [card("One", "First"), card("Five", "Second"), card("One", "Third")].concat();
    eval_active(&h, &format!("document.body.innerHTML = {}", json!(html))).await;
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("First") && capture.text.contains("[rating One: no text]"), "{}", capture.text);
    assert!(capture.text.contains("[rating Five: no text]"), "{}", capture.text);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_offsets_slice_exactly_to_each_block() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let capture = h.page.capture().await.expect("capture");
    assert!(!capture.blocks.is_empty(), "expected at least one block");
    for block in &capture.blocks {
        assert!(!capture.block_text(block).is_empty(), "block {} sliced to empty text", block.source_id);
    }
    let headings: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Heading).collect();
    assert!(headings.iter().any(|h| capture.block_text(h) == "Table"));
    let tables: Vec<_> = capture.blocks.iter().filter(|b| b.kind == BlockKind::Table).collect();
    assert!(!tables.is_empty());
    assert!(capture.block_text(tables[0]).contains("Ada"));
    let mut links = capture.blocks.iter().filter(|b| b.kind == BlockKind::Link);
    assert!(links.any(|link| link.href.as_deref() == Some("https://example.com/docs")));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_link_to_another_site_keeps_its_whole_address() {
    // A followed click joins the href to the page, so host and path alone became a path on this site (#830).
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let observation = h.observe().await;
    let hrefs: Vec<_> = observation.controls.iter().filter_map(|control| control.href.as_deref()).collect();
    assert!(hrefs.contains(&"https://example.com/docs"), "{hrefs:?}");
    h.close().await;
}

/// Wikipedia's search box swaps itself for a hydrated copy mid-insertion; the text still landed.
#[tokio::test(flavor = "multi_thread")]
async fn test_fill_succeeds_when_the_field_is_replaced_while_typing() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, fill(find(&obs, "Hydrating field"), "godel"), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);

    let obs2 = h.observe().await;
    assert_eq!(find(&obs2, "Hydrating field").value.as_deref(), Some("godel"));
    assert!(truthy(&eval_active(&h, "!document.getElementById('hydrating')").await));
    h.close().await;
}

/// The fill was approved on what the field clicked declares, so a successor declaring more is another target. A page
/// swapped a search field for an email one under the click, and the text went into it.
#[tokio::test(flavor = "multi_thread")]
async fn test_fill_does_not_follow_focus_to_a_field_that_declares_more() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    for (declares, outcome) in [
        ("autocomplete='off'", StepOutcome::Executed),
        // An overlay's own token names no credential or personal detail.
        ("autocomplete='nope'", StepOutcome::Executed),
        ("autocomplete='address-level2'", StepOutcome::Executed),
        ("autocomplete='cc-number'", StepOutcome::Stale),
        ("type='email'", StepOutcome::Stale),
        ("autocomplete='shipping street-address'", StepOutcome::Stale),
    ] {
        eval_active(
            &h,
            &format!(
                "document.body.innerHTML = '<input id=\"was\" aria-label=\"Find\">'; document.getElementById('was')\
                 .addEventListener('click', e => {{ e.target.outerHTML = \"<input id='now' aria-label='Find' \
                 {declares}>\"; document.getElementById('now').focus(); }});",
                declares = declares.replace('\'', "\\'"),
            ),
        )
        .await;
        let obs = h.observe().await;
        let result = act(&h.page, fill(find(&obs, "Find"), "godel"), &obs).await;
        assert_eq!(result.outcome, outcome, "{declares}: {:?}", result.detail);
        let typed = eval_active(&h, "document.getElementById('now')?.value ?? ''").await;
        assert_eq!(typed == json!("godel"), outcome == StepOutcome::Executed, "{declares}: {typed}");
    }
    h.close().await;
}

/// The replacement must be the target's own: a decoy holding the same text does not vouch for it.
#[tokio::test(flavor = "multi_thread")]
async fn test_fill_fails_when_another_field_holds_the_text_we_could_not_insert() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    let result = act(&h.page, fill(find(&obs, "Rejecting field"), "godel"), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Failed);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_observation_keeps_every_control_and_the_whole_viewport_text() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    eval_active(
        &h,
        "document.body.replaceChildren(); const text = document.createElement('div'); text.textContent = \
         'x'.repeat(8000); document.body.append(text); for (let i = 0; i < 400; i++) { const b = \
         document.createElement('button'); b.textContent = 'Button ' + i; b.style.cssText = \
         'position:absolute;left:20px;top:' + (10000+i*40) + 'px'; document.body.append(b); }",
    )
    .await;
    let observation = h.observe().await;
    assert_eq!(observation.controls.iter().filter(|c| c.role == "button").count(), 400);
    assert_eq!(observation.viewport_text, "x".repeat(8000));
    h.close().await;
}

/// A long list's rows below the viewport are not in its text, so the observation says how much a read would add.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_observation_counts_the_page_text_outside_the_viewport() {
    let Some(h) = loaded().await else { return };
    eval_active(
        &h,
        "document.body.replaceChildren(); const first = document.createElement('p'); first.textContent = 'First row'; \
         const below = document.createElement('p'); below.textContent = 'Mongolia 3086918'; \
         below.style.cssText = 'position:absolute;top:20000px'; const hidden = document.createElement('p'); \
         hidden.textContent = 'never shown'; hidden.style.cssText = 'display:none'; document.body.append(first, below, \
         hidden); scrollTo(0, 0);",
    )
    .await;
    let observation = h.observe().await;
    assert_eq!(observation.viewport_text, "First row");
    assert_eq!(observation.offscreen_text, "Mongolia 3086918");
    h.close().await;
}

/// A getter the page replaces in its own world does not reach the read world: the page's title is read with the
/// browser's getter, so a page that throws from it neither fails the observation nor gets its text into it.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_getter_the_page_replaces_is_read_with_the_browsers_own() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    eval_active(&h, "Object.defineProperty(document, 'title', {get() { throw new Error('echoed-secret'); }});").await;
    let observation = h.page.observe().await.expect("the read world reads the title with the browser's getter");
    assert_eq!(observation.title, "Main site");
    h.close().await;
}

/// Zara's listing draws "VIEW 1 2" as focusable text whose click is a script listener: no role, no href, and no
/// pointer cursor, so the run could not reach page 2 and answered with page 1's five products (BU Bench bu2-082).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_text_page_number_with_a_tabindex_is_offered_and_pressed() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    eval_active(
        &h,
        "document.body.innerHTML = '<ul><li><span id=\\'p1\\' tabindex=\\'0\\'>1</span></li>' + \
         '<li><span id=\\'p2\\' tabindex=\\'0\\'>2</span></li></ul>'; \
         window.picked = ''; \
         document.getElementById('p2').addEventListener('click', () => { window.picked = '2'; });",
    )
    .await;
    let obs = h.observe().await;
    let two = obs.controls.iter().find(|c| c.label == "2").expect("page 2 is offered");
    assert!(two.operations.contains(&Operation::Click), "{:?}", two.operations);
    let target = Action { target_id: Some(two.id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&target, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "window.picked").await, json!("2"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_focusable_menu_with_a_child_label_is_offered_and_opens() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = '<nav><ul><li id="menu" tabindex="0"><div>Projects</div><ul hidden><li><a href="/wind">Wind</a></li></ul></li></ul></nav>';
        document.getElementById('menu').addEventListener('click', event => {
            event.currentTarget.querySelector('ul').hidden = false;
        });"#,
    )
    .await;
    let obs = h.observe().await;
    let menu = obs.controls.iter().find(|control| control.label == "Projects").expect("menu label is offered");
    assert!(menu.operations.contains(&Operation::Click));
    assert!(!obs.controls.iter().any(|control| control.label == "Wind"));
    eval_active(&h, "document.getElementById('menu').setAttribute('aria-label', 'Project categories')").await;
    let named = h.observe().await;
    assert!(named.controls.iter().any(|control| control.label == "Project categories"));
    eval_active(&h, "document.getElementById('menu').removeAttribute('aria-label')").await;
    let fresh = h.observe().await;
    let menu = fresh.controls.iter().find(|control| control.label == "Projects").unwrap();
    let result = h.page.act(&click(menu), &fresh).await.unwrap();
    assert_eq!(result.outcome, StepOutcome::Executed);
    let after = h.observe().await;
    assert!(after.controls.iter().any(|control| control.label == "Wind"));
    assert!(!after.controls.iter().any(|control| control.label == "Projects"));
    h.close().await;
}

/// Unassociated sibling labels left todo toggles absent from the choices offered to the policy.
#[tokio::test(flavor = "multi_thread")]
async fn test_transparent_native_choices_keep_todo_context_and_change_only_state() {
    let _turn = turn().await;
    for kind in ["radio", "checkbox"] {
        let Some(h) = harness().await else { return };
        h.goto("/todos.html").await;
        eval_active(&h, &format!("document.querySelectorAll('input').forEach(e => e.type = '{kind}')")).await;
        let before = h.observe().await;
        let choices: Vec<&Control> = before.controls.iter().filter(|c| c.role == kind).collect();
        assert_eq!(
            choices.iter().map(|c| c.context.as_deref()).collect::<Vec<_>>(),
            vec![Some("buy oat milk"), Some("walk the dog"), Some("ship fastbrowse 0.5")],
            "{kind}"
        );
        assert!(choices.iter().all(|c| c.label == "Toggle Todo" && c.checked == Some(false)), "{kind}");
        let target = choices[1];
        let result = act(&h.page, click(target), &before).await;
        assert!(result.outcome == StepOutcome::Executed && result.page_changed, "{kind}");
        let after = h.observe().await;
        assert_eq!(
            after.controls.iter().filter(|c| c.role == kind).map(|c| c.checked).collect::<Vec<_>>(),
            vec![Some(false), Some(true), Some(false)],
            "{kind}"
        );
        assert_eq!(after.viewport_text, before.viewport_text, "{kind}");
        // Python also asserts `effect(before, after, target).set_something`; `effects.py` is the policy layer's and
        // is not ported, so that check stays with the Python suite.
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_transparent_choice_exception_does_not_admit_hidden_or_disabled_controls() {
    let _turn = turn().await;
    let changes = [
        "e.style.display = 'none'",
        "e.style.visibility = 'hidden'",
        "e.style.width = '0'",
        "e.parentElement.setAttribute('aria-hidden', 'true')",
        "e.parentElement.inert = true",
        "e.parentElement.style.opacity = '0'",
        "e.disabled = true",
        "e.parentElement.setAttribute('aria-disabled', 'true')",
        "e.type = 'text'",
    ];
    for change in changes {
        let Some(h) = harness().await else { return };
        h.goto("/todos.html").await;
        let before = h.observe().await;
        let target = before.controls.iter().find(|c| c.context.as_deref() == Some("walk the dog")).expect("toggle");
        eval_active(&h, &format!("const e = document.querySelectorAll('input')[1]; {change}")).await;
        let result = act(&h.page, click(target), &before).await;
        assert_eq!(result.outcome, StepOutcome::Stale, "{change}");
        // A disabled toggle stays on the page, marked and offering nothing (#1415); a hidden one is gone.
        let after = h.observe().await;
        let kept = after.controls.iter().find(|c| c.id == target.id);
        if change.contains("disabled") {
            let kept = kept.unwrap_or_else(|| panic!("{change}: the disabled toggle is still observed"));
            assert!(kept.disabled == Some(true) && kept.operations.is_empty(), "{change}: {kept:?}");
        } else {
            assert!(kept.is_none(), "{change}");
        }
        assert!(!truthy(&eval_active(&h, "e.checked").await), "{change}");
        h.close().await;
    }
}

/// A `display: contents` parent has no layout box, yet hides nothing.
#[tokio::test(flavor = "multi_thread")]
async fn test_transparent_choice_under_a_boxless_parent_is_offered() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/todos.html").await;
    eval_active(&h, "document.querySelectorAll('input')[1].parentElement.style.display = 'contents'").await;
    assert!(h.observe().await.controls.iter().any(|c| c.context.as_deref() == Some("walk the dog")));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_styled_choice_uses_visible_label_and_native_state() {
    let _turn = turn().await;
    let styles = [
        "opacity:0",
        "display:none",
        "opacity:0;pointer-events:none",
        // TodoMVC's "Mark all as complete": only its label can be clicked.
        "opacity:0;width:1px;height:1px;position:absolute;right:100%",
    ];
    for style in styles {
        for kind in ["radio", "checkbox"] {
            let Some(h) = harness().await else { return };
            h.goto("").await;
            eval_active(
                &h,
                &format!(
                    "document.body.innerHTML = '<input id=choice type={kind} style=\"{style}\"><label \
                     for=choice>Direct service</label>'; true"
                ),
            )
            .await;
            let obs = h.observe().await;
            let target = find(&obs, "Direct service");
            assert!(target.role == kind && target.checked == Some(false), "{style}-{kind}");
            assert_eq!(obs.controls.iter().filter(|c| c.role == kind).count(), 1, "{style}-{kind}");
            assert_eq!(act(&h.page, click(target), &obs).await.outcome, StepOutcome::Executed, "{style}-{kind}");
            assert_eq!(find(&h.observe().await, "Direct service").checked, Some(true), "{style}-{kind}");

            eval_active(&h, "document.querySelector('input').disabled = true").await;
            let disabled = h.observe().await;
            let kept = find(&disabled, "Direct service");
            assert!(kept.disabled == Some(true) && kept.operations.is_empty(), "{style}-{kind}: {kept:?}");
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_styled_choice_rejects_reassociated_label() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<input id=a type=checkbox style=\"opacity:0\"><input id=b type=checkbox \
         style=\"opacity:0\"><label for=a>Direct service</label>'; true",
    )
    .await;
    let obs = h.observe().await;
    let target = find(&obs, "Direct service");
    eval_active(&h, "document.querySelector('label').htmlFor = 'b'").await;
    assert_eq!(act(&h.page, click(target), &obs).await.outcome, StepOutcome::Stale);
    assert!(!truthy(&eval_active(&h, "document.getElementById('b').checked").await));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_link_label_ignores_nested_style_and_script() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = '<a href="/pen"><style>.tw-reset * { box-sizing: border-box; }</style>'
          + '<script>window.x = 1;</script><span>Parker Jotter</span></a>';
        true"#,
    )
    .await;
    assert_eq!(find(&h.observe().await, "Parker Jotter").label, "Parker Jotter");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_activates_picker_before_typing_and_offers_suggestion() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = '<input aria-label="Station" role="combobox" aria-controls="choices">'
          + '<ul id="choices" role="listbox" hidden><li role="option">York Central</li></ul>';
        const input = document.querySelector('input');
        const choices = document.querySelector('ul');
        input.onclick = () => { choices.hidden = false; };
        choices.onclick = () => { input.value = 'York Central'; choices.hidden = true; };
        true"#,
    )
    .await;
    let obs = h.observe().await;
    let target = find(&obs, "Station");
    assert_eq!(act(&h.page, fill(target, "York"), &obs).await.outcome, StepOutcome::Executed);
    let obs = h.observe().await;
    assert_eq!(find(&obs, "Station").value.as_deref(), Some("York"));
    let option = find(&obs, "York Central");
    assert_eq!(act(&h.page, click(option), &obs).await.outcome, StepOutcome::Executed);
    assert_eq!(find(&h.observe().await, "Station").value.as_deref(), Some("York Central"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_frameset_pages_are_read_through_their_frames() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/frames.html").await;
    // A frameset document has no text of its own: everything a user sees is in its frames.
    assert!(h.observe().await.viewport_text.contains("Left pane"));
    let text = h.page.capture().await.expect("capture").text;
    assert!(text.contains("Left pane"));
    assert!(text.contains("Right pane"));
    h.close().await;
}

/// A frame whose document is still loading when its parent is ready is part of the page the navigation opened, so the
/// first observation holds its controls and the next step's effect does not claim them.
async fn a_frame_that_loads_after_its_page_is_in_the_first_observation(path: &str, scoped: bool) {
    let _turn = turn().await;
    let Some(connection) = chrome() else { return };
    // A scoped run holds each new frame paused until its gate is on, so its frame session attaches before the load.
    let allowed_origins = scoped.then(|| vec![sites().main.clone(), sites().iframe.clone()]);
    let connection = BrowserConnection { allowed_origins, ..connection.clone() };
    let Some(h) = harness_on(connection, Config::default(), SessionOptions::default()).await else { return };
    let started = Instant::now();
    h.goto(path).await;
    let navigated = started.elapsed();
    let observation = h.observe().await;
    eprintln!("{path}: navigate {navigated:?}, observe {:?}", started.elapsed() - navigated);
    find(&observation, "Late frame button");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_same_site_frame_that_loads_after_its_page_is_in_the_first_observation() {
    a_frame_that_loads_after_its_page_is_in_the_first_observation("/late-frame.html", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_cross_site_frame_that_loads_after_its_page_is_in_the_first_observation() {
    a_frame_that_loads_after_its_page_is_in_the_first_observation("/late-cross-frame.html", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_scoped_run_waits_for_a_cross_site_frame_that_loads_after_its_page() {
    a_frame_that_loads_after_its_page_is_in_the_first_observation("/late-cross-frame.html", true).await;
}

/// An element whose only sign of being pressable is a pointer listener a script added is offered, and clicking it
/// works; a container whose listener hears its children's clicks, or one holding a control, is not.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_element_with_only_a_script_click_listener_is_offered() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/listened.html").await;
    let started = Instant::now();
    let obs = h.observe().await;
    eprintln!("listened.html: observe {:?}", started.elapsed());
    let labels: Vec<&str> = obs.controls.iter().map(|c| c.label.as_str()).collect();
    for label in ["Remove Combat", "Delegated row", "Plain button", "Dropped listener", "Shadow action"] {
        assert!(labels.contains(&label), "{label:?} not offered in {labels:?}");
    }
    for container in ["Box text", "Script listeners"] {
        assert!(!labels.iter().any(|l| l.contains(container)), "{container:?} offered in {labels:?}");
    }
    let remove = find(&obs, "Remove Combat");
    assert_eq!(remove.role, "button");
    assert_eq!(act(&h.page, click(remove), &obs).await.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, "Nothing chosen");
    let shadow = h.observe().await;
    act(&h.page, click(find(&shadow, "Shadow action")), &shadow).await;
    assert_eq!(eval_active(&h, "document.title").await, "Shadow pressed");
    // A listener the page took away takes its control with it.
    eval_active(&h, "dropListener()").await;
    let labels: Vec<String> = h.observe().await.controls.into_iter().map(|c| c.label).collect();
    assert!(!labels.iter().any(|l| l == "Dropped listener"), "{labels:?}");
    h.close().await;
}

/// A same-origin frame's elements belong to the frame's own script realm, and Chrome's `getEventListeners` reports
/// only the listeners of the realm it was read in, so a span the frame's script listens on was never offered (#1312).
#[tokio::test(flavor = "multi_thread")]
async fn test_an_element_with_only_a_script_click_listener_in_a_frame_is_offered() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/listened-frame.html").await;
    let obs = h.observe().await;
    let labels: Vec<&str> = obs.controls.iter().map(|c| c.label.as_str()).collect();
    for label in ["Remove Combat", "Delegated row", "Dropped listener", "Shadow action"] {
        assert!(labels.contains(&label), "{label:?} not offered in {labels:?}");
    }
    assert_eq!(act(&h.page, click(find(&obs, "Remove Combat")), &obs).await.outcome, StepOutcome::Executed);
    let frame = "document.querySelector('iframe').contentWindow";
    assert_eq!(
        eval_active(&h, &format!("{frame}.document.getElementById('status').textContent")).await,
        "Nothing chosen"
    );
    eval_active(&h, &format!("{frame}.dropListener()")).await;
    let labels: Vec<String> = h.observe().await.controls.into_iter().map(|c| c.label).collect();
    assert!(!labels.iter().any(|l| l == "Dropped listener"), "{labels:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_table_cell_drawn_with_an_icon_is_not_read_as_blank() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    let text = h.page.capture().await.expect("capture").text;
    assert!(text.contains("| First | [flag icon] | [yes] |"), "{text}");
    // A size or weight class shares the icon font's prefix without naming the glyph.
    assert!(text.contains("| Second |  | [xmark icon] |"), "{text}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_menu_shown_on_the_next_animation_frame_opens() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/animated.html").await;
    let obs = h.observe().await;
    let opener = find(&obs, "Trip type");
    assert_eq!(act(&h.page, click(opener), &obs).await.outcome, StepOutcome::Executed);
    assert!(h.observe().await.controls.iter().any(|c| c.label == "One way"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_content_shown_only_under_the_pointer_is_reached_by_hovering() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/hovers.html").await;
    let obs = h.observe().await;
    let hovers: Vec<&Control> = obs.controls.iter().filter(|c| c.operations.contains(&Operation::Hover)).collect();
    // The two avatars and the menu reveal hidden content; the link's hover rule only recolours it.
    let mut labels: Vec<&str> = hovers.iter().map(|c| c.label.as_str()).collect();
    labels.sort_unstable();
    assert_eq!(labels, vec!["Products", "User Avatar", "User Avatar"]);
    let avatars = |controls: &[&Control]| -> Vec<(String, Option<String>)> {
        controls.iter().filter(|c| c.label == "User Avatar").map(|c| (c.id.clone(), c.context.clone())).collect()
    };
    assert_eq!(
        hovers.iter().filter(|c| c.label == "User Avatar").map(|c| c.context.as_deref()).collect::<Vec<_>>(),
        vec![Some("1 of 2"), Some("2 of 2")]
    );
    assert!(!obs.viewport_text.contains("grace"));
    let second = hovers.iter().find(|c| c.context.as_deref() == Some("2 of 2")).expect("second avatar");
    let result = act(&h.page, hover(second), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(result.page_changed);
    let after = h.observe().await;
    assert!(after.viewport_text.contains("name: grace"));
    assert!(!after.viewport_text.contains("name: ada"));
    assert!(after.controls.iter().any(|c| c.label == "View profile"));
    let captured = h.page.capture().await.expect("capture");
    assert!(captured.text.contains("name: grace"));
    let revealed =
        captured.blocks.iter().find(|b| captured.block_text(b).contains("name: grace")).expect("revealed block");
    let context = revealed.control_context.as_ref().expect("control context");
    assert_eq!(context.label, "User Avatar");
    assert_eq!(context.context.as_deref(), Some("2 of 2"));
    assert!(captured.blocks.iter().filter(|b| captured.block_text(b) == "Team").all(|b| b.control_context.is_none()));
    let after_controls: Vec<&Control> = after.controls.iter().collect();
    assert_eq!(avatars(&after_controls), avatars(&hovers));
    let first = after.controls.iter().find(|c| c.context.as_deref() == Some("1 of 2")).expect("first avatar");
    let switched_result = act(&h.page, hover(first), &after).await;
    assert_eq!(switched_result.outcome, StepOutcome::Executed);
    let switched = h.observe().await;
    assert!(h.page.capture().await.expect("capture").text.contains("name: ada"));
    let switched_controls: Vec<&Control> = switched.controls.iter().collect();
    assert_eq!(avatars(&switched_controls), avatars(&hovers));
    h.close().await;
}

/// A media page's delete buttons were rendered by script only while a real pointer was over an image, so no stylesheet
/// rule named them, nothing offered a hover, and the run reported the image it could see as one it could not find.
#[tokio::test(flavor = "multi_thread")]
async fn test_controls_a_script_adds_under_the_pointer_are_reached_by_hovering_their_card() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/hover-gallery.html").await;
    let obs = h.observe().await;
    assert!(!obs.controls.iter().any(|c| c.label == "delete" || c.label == "edit"));
    let card = obs
        .controls
        .iter()
        .find(|c| c.operations.contains(&Operation::Hover) && c.label == "The quest log grouped by zone")
        .unwrap_or_else(|| panic!("no hover target for the second card in {:?}", obs.controls));
    assert_eq!(act(&h.page, hover(card), &obs).await.outcome, StepOutcome::Executed);
    let revealed = h.observe().await;
    // Neither revealed control has a name or an icon class, so each is named from its own class.
    for label in ["edit", "delete"] {
        let control = revealed
            .controls
            .iter()
            .find(|c| c.label == label)
            .unwrap_or_else(|| panic!("no control labelled {label:?} in {:?}", revealed.controls));
        assert_eq!(control.role, "button");
        assert_eq!(control.context.as_deref(), Some("The quest log grouped by zone"), "{label}");
    }
    let delete = find(&revealed, "delete");
    // A control whose class changes what it says it does is no longer the one observed.
    eval_active(&h, "document.querySelector('.delete-button').className = 'share-button'").await;
    assert_eq!(act(&h.page, click(delete), &revealed).await.outcome, StepOutcome::Stale);
    eval_active(&h, "document.querySelector('.share-button').className = 'delete-button'").await;
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!(""));
    assert_eq!(act(&h.page, click(delete), &revealed).await.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!("Deleted m2"));
    h.close().await;
}

/// A card that keeps a link on screen and holds no picture was never offered a hover, though its script listens for
/// the pointer entering it and renders its remove button only then.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_card_whose_script_listens_for_the_pointer_is_offered_a_hover() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/hover-listened.html").await;
    let obs = h.observe().await;
    assert!(!obs.controls.iter().any(|c| c.label == "Remove"));
    let hovers: Vec<&Control> = obs.controls.iter().filter(|c| c.operations.contains(&Operation::Hover)).collect();
    assert_eq!(hovers.len(), 3, "{:?}", obs.controls);
    let card = hovers.iter().find(|c| c.label.starts_with("Battle")).expect("hover target for the second card");
    assert_eq!(act(&h.page, hover(card), &obs).await.outcome, StepOutcome::Executed);
    let revealed = h.observe().await;
    let remove = revealed.controls.iter().find(|c| c.label == "Remove").expect("remove button after the hover");
    assert_eq!(act(&h.page, click(remove), &revealed).await.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!("Removed t2"));
    // A card filled by its link has no point of its own, yet the pointer over the link is inside the card.
    h.goto("/hover-listened.html").await;
    let again = h.observe().await;
    let filled = again
        .controls
        .iter()
        .find(|c| c.label.starts_with("Credits") && c.operations.contains(&Operation::Hover))
        .expect("hover target for the card its link fills");
    assert_eq!(act(&h.page, hover(filled), &again).await.outcome, StepOutcome::Executed);
    let shown = h.observe().await;
    assert!(shown.controls.iter().any(|c| c.label == "Remove"), "{:?}", shown.controls);
    h.close().await;
}

/// React delegates hover to its root, so no card carries a listener: the cards' handlers sit in `__reactProps$*`.
/// The run edits the second card, not the one the pointer last rested on.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_card_whose_hover_a_framework_delegates_to_its_root_is_offered_a_hover() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/hover-delegated.html").await;
    let obs = h.observe().await;
    assert!(!obs.controls.iter().any(|c| c.label == "Edit"));
    let hovers: Vec<&Control> = obs.controls.iter().filter(|c| c.operations.contains(&Operation::Hover)).collect();
    assert_eq!(hovers.len(), 4, "{:?}", obs.controls);
    let first = hovers.iter().find(|c| c.label.contains("Minimap")).expect("hover target for the first card");
    assert_eq!(act(&h.page, hover(first), &obs).await.outcome, StepOutcome::Executed);
    let obs = h.observe().await;
    let second = obs.controls.iter().find(|c| c.operations.contains(&Operation::Hover) && c.label.contains("Walk"));
    assert_eq!(
        act(&h.page, hover(second.expect("hover target for the second card")), &obs).await.outcome,
        StepOutcome::Executed
    );
    let revealed = h.observe().await;
    let edits: Vec<&Control> = revealed.controls.iter().filter(|c| c.label == "Edit").collect();
    assert_eq!(edits.len(), 1, "{:?}", revealed.controls);
    assert_eq!(act(&h.page, click(edits[0]), &revealed).await.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!("Edit c2"));
    let capture = revealed
        .controls
        .iter()
        .find(|c| c.operations.contains(&Operation::Hover) && c.label.contains("Text only capture"))
        .expect("capture-phase hover target");
    assert_eq!(act(&h.page, hover(capture), &revealed).await.outcome, StepOutcome::Executed);
    let capture_revealed = h.observe().await;
    let capture_edit =
        capture_revealed.controls.iter().find(|c| c.label == "Edit").expect("the capture card's revealed Edit");
    assert_eq!(act(&h.page, click(capture_edit), &capture_revealed).await.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!("Edit c4"));
    h.close().await;
}

/// GitHub's repository list draws each card's license as a law icon beside "BSD-3-Clause" in a row of twin spans.
/// The icon is aria-hidden decoration, yet the badge was offered as a hover target on every card, and a run asked
/// for httpx's license hovered one instead of opening the repository.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_label_beside_a_decorative_icon_is_not_a_hover_target() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r##"const icon = '<svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16"><path d="M2 2h12v12H2z"/></svg>';
        document.body.innerHTML = '<ul>' + ['httpx', 'httpcore'].map(name => `<li><h3><a href="#${name}">${name}</a></h3>
          <div><span class="mr-3">Python</span><a class="mr-3 Link" href="#${name}-stars">${icon}15</a>
          <span class="mr-3">${icon}BSD-3-Clause</span></div></li>`).join('') + '</ul>';"##,
    )
    .await;
    let obs = h.observe().await;
    let hovers: Vec<&Control> = obs.controls.iter().filter(|c| c.operations.contains(&Operation::Hover)).collect();
    assert!(hovers.is_empty(), "decorative icons offered hover targets: {hovers:?}");
    find(&obs, "httpx");
    h.close().await;
}

/// A sortable card holds a picture whose alt is its title and a span showing the same title: the card was labelled
/// with both, "Test image Test image". A picture that says something the words beside it do not still names it.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_image_alt_that_repeats_the_visible_title_does_not_double_the_label() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r##"document.body.innerHTML = '<ul>' +
          '<li role="button" tabindex="0"><img alt="Test image" width="16" height="16"><span>Test image</span></li>' +
          '<li role="button" tabindex="0"><img alt="Cover art" width="16" height="16"><span>Second image</span></li>' +
          '<li role="button" tabindex="0"><img alt="Third image" width="16" height="16"></li>' +
          '<li role="button" tabindex="0"><span><img alt="Wrapped image" width="16" height="16"></span><span>Wrapped image</span></li>' +
          '<li role="button" tabindex="0"><img alt="Split image" width="16" height="16">Split <b>image</b></li>' +
          '<li role="button" tabindex="0"><picture><source srcset="a.webp"><img alt="Responsive image" width="16" height="16"></picture><span>Responsive image</span></li>' +
          '<li role="button" tabindex="0"><img alt="Badged image" width="16" height="16">Badged <b>image</b><span>New</span></li>' +
          '<li role="button" tabindex="0"><img alt="Grouped title" width="16" height="16"><span><span>Grouped title</span><span>New</span></span></li>' +
          '<li role="button" tabindex="0"><span><img alt="Grouped thumb" width="16" height="16"><span>New</span></span><span>Grouped thumb</span></li>' +
          '<li role="button" tabindex="0"><span><img alt="Cover art" width="16" height="16"><span>New</span></span><span>Grouped thumb</span></li>' +
          '<li role="button" tabindex="0"><span><img alt="Test image" width="16" height="16"><img alt="New" width="16" height="16"></span><span>Test image</span></li>' +
          '<li role="button" tabindex="0"><span><img alt="Cover art" width="16" height="16"><img alt="Second image" width="16" height="16"></span><span>Second image</span></li></ul>';"##,
    )
    .await;
    let obs = h.observe().await;
    let labels: Vec<&str> = obs.controls.iter().filter(|c| c.role == "button").map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Test image",
            "Cover art Second image",
            "Third image",
            "Wrapped image",
            "Split image",
            "Responsive image",
            "Badged image New",
            "Grouped title New",
            "New Grouped thumb",
            "Cover art New Grouped thumb",
            "New Test image",
            "Cover art Second image"
        ],
        "{:?}",
        obs.controls
    );
    h.close().await;
}

/// Matching an alt against every run of sibling texts built strings quadratic in the node count: a control named by
/// 1,000 spans exhausted a 128 MB heap. The match now grows a run only while it is still the start of the alt.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_named_by_many_spans_beside_an_image_is_observed() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r##"const spans = Array.from({length: 3000}, (_, i) => `<span>word${i} lorem ipsum dolor</span>`).join('');
          document.body.innerHTML = '<div role="button" tabindex="0"><img alt="word7 lorem ipsum dolor" width="16" height="16">' + spans + '</div>';"##,
    )
    .await;
    let obs = h.observe().await;
    let button = obs.controls.iter().find(|c| c.role == "button").expect("the button is offered");
    assert!(
        button.label.starts_with("word0 lorem ipsum dolor word1"),
        "{}",
        &button.label[..80.min(button.label.len())]
    );
    h.close().await;
}

/// A gallery's buttons faded in on hover from opacity 0, so the observation taken right after the hover saw only the
/// transition's starting value and offered none of them.
#[tokio::test(flavor = "multi_thread")]
async fn test_controls_fading_in_under_the_pointer_are_offered_at_once() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/hover-fade.html").await;
    let obs = h.observe().await;
    assert!(!obs.controls.iter().any(|c| c.label == "delete" || c.label == "edit"));
    let card = |obs: &Observation, caption: &str| -> Control {
        obs.controls
            .iter()
            .find(|c| c.operations.contains(&Operation::Hover) && c.label == caption)
            .unwrap_or_else(|| panic!("no hover target for {caption:?} in {:?}", obs.controls))
            .clone()
    };
    let offered = |obs: &Observation, caption: &str| -> Vec<String> {
        obs.controls.iter().filter(|c| c.context.as_deref() == Some(caption)).map(|c| c.label.clone()).collect()
    };
    let second = "The quest log grouped by zone";
    assert_eq!(act(&h.page, hover(&card(&obs, second)), &obs).await.outcome, StepOutcome::Executed);
    let revealed = h.observe().await;
    let labels = offered(&revealed, second);
    assert!(labels.contains(&"delete".to_owned()) && labels.contains(&"edit".to_owned()), "{:?}", revealed.controls);
    let delete = revealed
        .controls
        .iter()
        .find(|c| c.label == "delete" && c.context.as_deref() == Some(second))
        .expect("delete for the second card");
    assert_eq!(act(&h.page, click(delete), &revealed).await.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!("Deleted m2"));

    // Moving to the third card fades its controls in and the second card's out.
    let third = "The settings panel";
    let before = h.observe().await;
    assert_eq!(act(&h.page, hover(&card(&before, third)), &before).await.outcome, StepOutcome::Executed);
    let moved = h.observe().await;
    let labels = offered(&moved, third);
    assert!(labels.contains(&"delete".to_owned()) && labels.contains(&"edit".to_owned()), "{:?}", moved.controls);
    let left = offered(&moved, second);
    assert!(!left.contains(&"delete".to_owned()) && !left.contains(&"edit".to_owned()), "{:?}", moved.controls);
    h.close().await;
}

/// A control that fades in but stays unclickable until the fade ends is not offered while it fades.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fading_control_that_ignores_the_pointer_is_not_offered() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/hover-fade.html").await;
    eval_active(&h, "document.body.classList.add('late')").await;
    let obs = h.observe().await;
    let second = "The quest log grouped by zone";
    let card = obs
        .controls
        .iter()
        .find(|c| c.operations.contains(&Operation::Hover) && c.label == second)
        .unwrap_or_else(|| panic!("no hover target for the second card in {:?}", obs.controls));
    assert_eq!(act(&h.page, hover(card), &obs).await.outcome, StepOutcome::Executed);
    let revealed = h.observe().await;
    assert!(
        !revealed.controls.iter().any(|c| c.context.as_deref() == Some(second) && c.label == "delete"),
        "{:?}",
        revealed.controls
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_visible_option_is_clicked_without_scrolling_its_menu_shut() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/menu.html").await;
    let obs = h.observe().await;
    let trip = obs.controls.iter().find(|c| c.label == "Round trip" && c.role == "button").expect("trip type");
    act(&h.page, click(trip), &obs).await;
    let obs = h.observe().await;
    let option = obs.controls.iter().find(|c| c.label == "One way").expect("option");
    let result = act(&h.page, click(option), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    let after = h.observe().await;
    assert!(after.controls.iter().any(|c| c.role == "button" && c.label == "One way"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_follows_focus_to_the_editor_its_click_opened() {
    let _turn = turn().await;
    for opens in ["", "?late"] {
        let Some(h) = harness().await else { return };
        h.goto(&format!("/overlay.html{opens}")).await;
        let obs = h.observe().await;
        let field = obs.controls.iter().find(|c| c.label == "Where from?").expect("field");
        let result = act(&h.page, fill(field, "Lond"), &obs).await;
        assert_eq!(result.outcome, StepOutcome::Executed, "{opens:?}");
        let after = h.observe().await;
        assert_eq!(
            after.controls.iter().filter(|c| c.role == "option").map(|c| c.label.as_str()).collect::<Vec<_>>(),
            vec!["London", "Londonderry"],
            "{opens:?}"
        );
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_anchor_with_no_destination_but_click_semantics_is_offered_as_a_button() {
    let _turn = turn().await;
    // jQuery UI's datepicker appends its Next/Prev anchors to <body> once the field is focused, with a click
    // handler and no href: they carry no destination, so they must never be offered, or capped, as a pager.
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<a class=\"ui-datepicker-next\" data-handler=\"next\" data-event=\"click\" \
         title=\"Next\" onclick=\"this.dataset.clicked = String(1)\">Next</a>'",
    )
    .await;
    let obs = observe_until(&h.page, "Next").await;
    let control = find(&obs, "Next");
    assert_eq!(control.role, "button");
    assert_eq!(control.href, None);
    let result = act(&h.page, click(control), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    let clicked = eval_active(&h, "document.querySelector('.ui-datepicker-next').dataset.clicked").await;
    assert_eq!(clicked, json!("1"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_what_a_form_holds_is_quotable_but_a_password_is_not() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        concat!(
            "document.body.innerHTML = '<h2>Booking</h2>",
            "<label>Start Date<input type=\"date\" value=\"2026-09-28\"></label>",
            "<p><label for=\"end\">End Date</label><input id=\"end\" type=\"date\" value=\"2026-10-07\"></p>",
            "<select aria-label=\"Size\"><option>Small</option><option selected>Large</option></select>",
            "<label>Password<input type=\"password\" value=\"hunter2\"></label>",
            "<input type=\"text\" value=\"\" placeholder=\"Empty\">",
            "<table><tr><td><label for=\"guests\">Guests</label></td><td><input id=\"guests\" value=\"2\"></td></tr>",
            "</table>'",
        ),
    )
    .await;
    let text = h.page.capture().await.expect("capture").text;
    assert!(text.contains("Guests: 2"), "{text}");
    assert!(text.contains("Start Date: 2026-09-28"), "{text}");
    assert!(text.contains("End Date: 2026-10-07"), "{text}");
    assert!(text.contains("Size: Large"), "{text}");
    assert!(!text.contains("hunter2"));
    assert!(!text.contains("Empty"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_uniquely_named_date_field_still_gets_its_section_heading() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        concat!(
            "document.body.innerHTML = '<section><h2>Date Picker 3</h2>",
            "<label>Start Date<input type=\"date\" id=\"start\"></label>",
            "<label>End Date<input type=\"date\" id=\"end\"></label></section>'",
        ),
    )
    .await;
    let obs = observe_until(&h.page, "Start Date").await;
    let start = find(&obs, "Start Date");
    assert_eq!(start.input_type.as_deref(), Some("date"));
    assert_eq!(start.context.as_deref(), Some("Date Picker 3"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unrelated_sibling_heading_does_not_name_a_unique_control() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    for panel in [
        "aside",
        "section",
        "nav",
        "main",
        "form",
        "fieldset",
        "dialog open",
        "search",
        "div role=region",
        "div role=complementary",
        "div role=navigation",
        "div role=main",
        "div role=form",
        "div role=dialog",
        "div role=alertdialog",
        "div role=search",
        "div role=group",
    ] {
        let tag = panel.split_whitespace().next().unwrap();
        let html = format!(
            "<div id=app><{panel}><h2>Weather</h2><span>100 mi</span></{tag}>\
             <main><label for=q>Search</label><input id=q></main></div>"
        );
        eval_active(&h, &format!("document.body.innerHTML = {}", json!(html))).await;
        let obs = observe_until(&h.page, "Search").await;
        assert_eq!(find(&obs, "Search").context.as_deref(), None, "{panel}");
        eval_active(&h, "document.querySelector('h2').textContent = 'Updated weather'").await;
        let updated = h.observe().await;
        assert_eq!(find(&updated, "Search").context, find(&obs, "Search").context, "{panel}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_pointer_styled_anchor_without_href_is_offered_and_clicked() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<p id=status>idle</p><a class=btn style=cursor:pointer>More</a>'; document.querySelector('a').addEventListener('click', () => document.getElementById('status').textContent = 'clicked')",
    )
    .await;
    let observation = h.observe().await;
    let more = find(&observation, "More");
    assert_eq!(more.role, "button");
    assert!(more.operations.contains(&Operation::Click));
    let result = act(&h.page, click(more), &observation).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.getElementById('status').textContent").await, json!("clicked"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_native_form_constraints_mark_invalid_controls() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        concat!(
            "document.body.innerHTML = '<form id=f><label>Email<input id=email type=email required value=a@example.test></label>",
            "<label>Last name<input id=last required value=Tester></label>",
            "<label>Read only<input id=readonly required readonly></label><button>Submit</button></form>'",
        ),
    )
    .await;
    let before = h.observe().await;
    assert_eq!(find(&before, "Email").invalid, None);
    assert_eq!(find(&before, "Last name").invalid, None);
    eval_active(
        &h,
        "document.getElementById('email').setCustomValidity('Use a valid email'); \
         document.getElementById('last').value = ''; document.getElementById('readonly').setCustomValidity('Not editable'); document.getElementById('f').requestSubmit()",
    )
    .await;
    let validity = eval_active(&h, "[email.validity.valid, last.validity.valid, email.validationMessage, document.getElementById('readonly').willValidate, document.getElementById('readonly').validity.valid]").await;
    assert_eq!(validity, json!([false, false, "Use a valid email", false, false]));
    let after = h.observe().await;
    assert_eq!(find(&after, "Email").invalid, Some(true));
    assert_eq!(find(&after, "Last name").invalid, Some(true));
    assert_eq!(find(&after, "Read only").invalid, None);
    h.close().await;
}

/// An empty required field the page has just shown is not one the browser refused: it says so only after an edit or a
/// submit, and told it earlier a run that had submitted a wizard read the form it reset to as still to fill.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_untouched_required_field_is_not_refused_until_a_submit() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(&h, "document.body.innerHTML = '<form id=f><label>Name<input id=name required></label><button>Go</button></form>'; 0")
        .await;
    let untouched = h.observe().await;
    assert_eq!(find(&untouched, "Name").invalid, None);
    assert_eq!(find(&untouched, "Name").required, Some(true));
    eval_active(&h, "document.getElementById('f').requestSubmit(); 0").await;
    assert_eq!(find(&h.observe().await, "Name").invalid, Some(true));
    h.close().await;
}

/// A refused submit put no page text on screen, so the run saw only that a field was invalid and refilled the one
/// the task named instead of the empty one the browser was complaining about.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_field_the_browser_refuses_carries_its_validation_message() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<form id=f><label>Zip<input id=zip required value=12345></label>\
         <label>Last name<input id=last required></label><button>Continue</button></form>'; 0",
    )
    .await;
    let before = h.observe().await;
    let message =
        |o: &Observation, label: &str| serde_json::to_value(find(o, label)).unwrap()["validation_message"].clone();
    assert_eq!(message(&before, "Zip"), Value::Null);
    let browser_says = eval_active(&h, "document.getElementById('f').requestSubmit(); last.validationMessage").await;
    assert!(browser_says.as_str().is_some_and(|text| !text.is_empty()), "{browser_says}");
    let after = h.observe().await;
    assert_eq!(message(&after, "Last name"), browser_says);
    assert_eq!(message(&after, "Zip"), Value::Null);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_login_route_is_resolved_before_submit_is_enabled() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<base href=/account/><form><label>Email<input type=email></label>\
         <button disabled formaction=login>Sign in</button></form>'; 0",
    )
    .await;
    for disabled in [true, false] {
        let observation = h.observe().await;
        let field = find(&observation, "Email");
        let route: Value = serde_json::from_str(field.submit_semantics.as_deref().unwrap()).unwrap();
        assert!(route["action"].as_str().unwrap().ends_with("/account/login"));
        assert_eq!(route["disabled"].as_bool().unwrap_or(false), disabled);
        eval_active(&h, "document.querySelector('button').disabled = false; 0").await;
    }
    h.close().await;
}

/// A field named `method` makes `form.method` return that field, and a React fiber on it points back at it, so
/// serialising the form's submission as if every property were text threw and ended the run as a browser error.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_form_property_that_is_an_element_does_not_end_observe() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<form id=f><input type=hidden name=method><label>Search<input type=search></label>\
         <button>Go</button></form>'; const field = document.querySelector('[name=method]'); field.fiber = {field}; 0",
    )
    .await;
    assert_eq!(
        eval_active(&h, "document.getElementById('f').method === document.querySelector('[name=method]')").await,
        json!(true)
    );
    let observation = h.observe().await;
    let go = find(&observation, "Go");
    let semantics: Value = serde_json::from_str(go.submit_semantics.as_deref().unwrap()).unwrap();
    assert_eq!(semantics["method"], "");
    h.close().await;
}

/// A post's heading ("Data Entry Form") named a date picker's Submit, and the verifier read the wrong form.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_is_named_by_the_title_nearest_before_it_not_the_posts_first_heading() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        concat!(
            "document.body.innerHTML = '<article><h3>Data Entry Form</h3><p>Pick dates below.</p>",
            "<label>Date Picker 3</label><div><label>Start Date<input type=\"date\"></label>",
            "<button>Submit</button></div></article>",
            "<form><h3>Contact</h3><label for=\"n\">Name</label><input id=\"n\"><button>Submit</button></form>'",
        ),
    )
    .await;
    let obs = observe_until(&h.page, "Start Date").await;
    assert_eq!(find(&obs, "Start Date").context.as_deref(), Some("Date Picker 3"));
    let mut submits: Vec<&str> =
        obs.controls.iter().filter(|c| c.label == "Submit").map(|c| c.context.as_deref().unwrap_or_default()).collect();
    submits.sort_unstable();
    assert_eq!(submits, vec!["Contact", "Date Picker 3"]);
    h.close().await;
}

/// A shared "Options" heading, a hidden label and a label holding an output are not what names a card.
#[tokio::test(flavor = "multi_thread")]
async fn test_twins_keep_their_card_names_past_shared_hidden_and_control_labels() {
    let _turn = turn().await;
    let card = |name: &str| {
        format!(
            "<div><h2>{name}</h2><label hidden>Unavailable</label><label>Total <output>12</output></label>\
             <h3>Options</h3><label>Quantity<input></label><button>Add to cart</button></div>"
        )
    };
    let contexts = |obs: &Observation, label: &str| -> Vec<Option<String>> {
        obs.controls.iter().filter(|c| c.label == label).map(|c| c.context.clone()).collect()
    };
    let twins = vec![Some("Brass Kettle".to_owned()), Some("Copper Pan".to_owned())];
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(&h, &format!("document.body.innerHTML = '{}{}'", card("Brass Kettle"), card("Copper Pan"))).await;
    let obs = observe_until(&h.page, "Add to cart").await;
    for label in ["Add to cart", "Quantity"] {
        assert_eq!(contexts(&obs, label), twins, "{label}");
    }
    // One card's transparent label is not shared, so the shared-title fallback cannot be what skips it.
    eval_active(
        &h,
        "document.body.innerHTML = '<div><h2>Brass Kettle</h2><label style=\"opacity:0\">Sold out</label>\
         <button>Add to cart</button></div><div><h2>Copper Pan</h2><button>Add to cart</button></div>'",
    )
    .await;
    let obs = observe_until(&h.page, "Add to cart").await;
    assert_eq!(contexts(&obs, "Add to cart"), twins);
    h.close().await;
}

/// Two comments by one author posted at the same time began with the same lines, so their Reply buttons read alike and
/// a reply went under the wrong comment (#881).
#[tokio::test(flavor = "multi_thread")]
async fn test_reply_buttons_under_one_authors_comments_are_told_apart_by_their_text() {
    let _turn = turn().await;
    let comment = |text: &str| {
        format!(
            "<div class=\"comment\"><div><span>cjber</span> <span>2 days ago</span></div><p>{text}</p>\
             <button>Reply</button></div>"
        )
    };
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        &format!("document.body.innerHTML = '<div>{}{}</div>'", comment("Is 75 enough?"), comment("Works on 100%")),
    )
    .await;
    let obs = observe_until(&h.page, "Reply").await;
    let contexts: Vec<Option<String>> =
        obs.controls.iter().filter(|c| c.label == "Reply").map(|c| c.context.clone()).collect();
    assert_eq!(
        contexts,
        vec![Some("cjber 2 days ago / Is 75 enough?".into()), Some("cjber 2 days ago / Works on 100%".into())]
    );
    h.close().await;
}

/// A CurseForge comment links its author's name, so an author with two comments made that link a twin, and a twin's
/// label was cut from every card's lines: both Reply buttons and the thread's Post were named by the comment's age,
/// "29 days ago", and a reply went under another commenter's thread (#881).
#[tokio::test(flavor = "multi_thread")]
async fn test_reply_and_post_are_named_by_the_comment_author_a_link_names() {
    let _turn = turn().await;
    let comment = |user: &str, date: &str, text: &str, thread: &str| {
        format!(
            "<li><div class=\"comment\"><div class=\"comment-body\"><div class=\"user-meta\">\
             <a class=\"user\" href=\"#{user}\">{user}</a><div class=\"date\">{date}</div></div>\
             <p>{text}</p><button>Reply</button><button>Quote</button></div></div>{thread}</li>"
        )
    };
    let reply = format!("<ul>{}</ul>", comment("cjber", "28 days ago", "Fixed in 1.2", ""));
    let form = "<form><textarea aria-label=\"Comment text area\"></textarea><button>Post</button></form>";
    let page = |thread_form: &str| {
        format!(
            "<ul>{}{}{}</ul>{form}",
            comment("Syrberus", "30 days ago", "Is 75 enough?", &reply),
            comment("Syrberus", "29 days ago", "Works on 100%", thread_form),
            comment("Belth", "29 days ago", "Thanks", ""),
        )
    };
    let contexts = |obs: &Observation, label: &str| -> Vec<String> {
        obs.controls.iter().filter(|c| c.label == label).map(|c| c.context.clone().unwrap_or_default()).collect()
    };
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(&h, &format!("document.body.innerHTML = {}", serde_json::to_string(&page("")).unwrap())).await;
    let obs = observe_until(&h.page, "Reply").await;
    let replies = contexts(&obs, "Reply");
    assert_eq!(replies.len(), 4, "{replies:?}");
    assert!(replies[0].contains("Syrberus") && replies[2].contains("Syrberus"), "{replies:?}");
    assert_ne!(replies[0], replies[2], "{replies:?}");
    assert!(replies[3].contains("Belth"), "{replies:?}");
    // Reply opened the second comment's thread form: its Post belongs to Syrberus' thread, not to an age.
    eval_active(&h, &format!("document.body.innerHTML = {}", serde_json::to_string(&page(form)).unwrap())).await;
    let obs = observe_until(&h.page, "Post").await;
    let posts = contexts(&obs, "Post");
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert!(posts[0].contains("Syrberus"), "{posts:?}");
    h.close().await;
}

/// Options that are direct children of one list share every ancestor, and an aria-label hides the text inside
/// them, so two "Springfield" options read as "1 of 2" and "2 of 2" and the run picked one blind.
#[tokio::test(flavor = "multi_thread")]
async fn test_same_named_siblings_are_told_apart_by_their_own_visible_descriptor() {
    let _turn = turn().await;
    let contexts = |obs: &Observation| -> Vec<Option<String>> {
        obs.controls.iter().filter(|c| c.label == "Springfield").map(|c| c.context.clone()).collect()
    };
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = '<ul role=listbox>'
        + '<li role=option aria-label="Springfield"><span>Springfield</span><small>City in Illinois</small></li>'
        + '<li role=option aria-label="Springfield"><span>Springfield</span><small>State park in Oregon</small></li>'
        + '</ul>'"#,
    )
    .await;
    let obs = observe_until(&h.page, "Springfield").await;
    assert_eq!(contexts(&obs), vec![Some("City in Illinois".into()), Some("State park in Oregon".into())]);
    // Identical descriptors tell nothing apart, so position stays the fallback.
    eval_active(
        &h,
        r#"document.body.innerHTML = '<ul role=listbox>'
        + '<li role=option aria-label="Springfield"><span>Springfield</span></li>'
        + '<li role=option aria-label="Springfield"><span>Springfield</span></li></ul>'"#,
    )
    .await;
    let obs = observe_until(&h.page, "Springfield").await;
    assert_eq!(contexts(&obs), vec![Some("1 of 2".into()), Some("2 of 2".into())]);
    h.close().await;
}

/// A list's "More" button, named after the last product above it, read as that product's own and was not the list's.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_card_title_does_not_name_a_control_past_the_card() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = '<main><h2>Tablets</h2><div>'
        + '<div class="card"><h4>Fire 7</h4></div><div class="card"><h4>Memo Pad</h4></div>'
        + '</div><button>More</button></main>'"#,
    )
    .await;
    let obs = observe_until(&h.page, "More").await;
    let more = obs.controls.iter().find(|c| c.label == "More").unwrap();
    assert_eq!(more.context.as_deref(), Some("Tablets"));
    h.close().await;
}

/// A jQuery UI datepicker's Next and days were named "Su", its weekday header, so every month read alike: the
/// run could not tell which month it was on and went back and forth past the one it wanted.
#[tokio::test(flavor = "multi_thread")]
async fn test_calendar_twins_are_named_by_the_month_they_show() {
    let _turn = turn().await;
    let calendar = |month: &str| {
        format!(
            "<div><div><a style=\"float:left\">Prev</a><a style=\"float:right\">Next</a>\
             <div><span>{month}</span> <span>2026</span></div></div>\
             <table><thead><tr><th>Su</th><th>Mo</th></tr></thead><tbody><tr><td><a>1</a></td><td><a>2</a></td></tr>\
             </tbody></table></div>"
        )
    };
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        &format!(
            "document.body.innerHTML = '{}{}';for (const a of document.querySelectorAll('a')) a.href = '#';",
            calendar("September"),
            calendar("October")
        ),
    )
    .await;
    let obs = observe_until(&h.page, "Next").await;
    let contexts = |label: &str| -> Vec<Option<&str>> {
        obs.controls.iter().filter(|c| c.label == label).map(|c| c.context.as_deref()).collect()
    };
    for label in ["Prev", "Next"] {
        assert_eq!(contexts(label), vec![Some("September 2026"), Some("October 2026")], "{label}");
    }
    assert_eq!(contexts("2"), vec![Some("September 2026; column: Mo"), Some("October 2026; column: Mo")]);
    h.close().await;
}

/// A calendar with no month heading whose grid repeats days from the next month: a week row's text is one line,
/// "26 27 28 29 30 1 2", so day 26 was offered with its week's other numbers as its context (#648).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_calendar_day_is_not_named_after_the_other_days_in_its_week() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    let week = |days: std::ops::RangeInclusive<u32>| {
        days.map(|day| format!("<td><button>{}</button></td>", (day - 1) % 31 + 1)).collect::<String>()
    };
    let rows: String = [26..=32, 33..=39, 40..=46, 54..=60, 62..=68]
        .into_iter()
        .map(|days| format!("<tr>{}</tr>", week(days)))
        .collect();
    eval_active(
        &h,
        &format!(
            "document.body.innerHTML = '<table><thead><tr><th>Po</th><th>Ut</th><th>St</th><th>Ct</th><th>Pa</th>\
             <th>So</th><th>Ne</th></tr></thead><tbody>{rows}</tbody></table>';"
        ),
    )
    .await;
    let obs = observe_until(&h.page, "26").await;
    let days: Vec<_> = obs.controls.iter().filter(|c| c.label.chars().all(|ch| ch.is_ascii_digit())).collect();
    assert!(days.len() > 30, "{}", days.len());
    for day in days {
        let context = day.context.as_deref().unwrap_or("");
        // A twin's ordinal ("1 of 2") tells repeated days apart; any other number is another day's label.
        let section = context.split(';').next().unwrap_or("");
        let ordinal = section.split(' ').collect::<Vec<_>>();
        let names_twin =
            matches!(ordinal.as_slice(), [n, "of", m] if n.parse::<u32>().is_ok() && m.parse::<u32>().is_ok());
        assert!(
            names_twin || !section.chars().any(|ch| ch.is_ascii_digit()),
            "day {} has context {context:?}",
            day.label
        );
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_uniquely_labelled_control_is_given_its_section_heading() {
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = `
        <section><h2>Billing</h2><div><label>Card <input></label><button>Pay now</button></div></section>
        <section><h2>Delivery</h2><div><a href="/track">Track parcel</a></div></section>`"#,
    )
    .await;
    let obs = observe_until(&h.page, "Track parcel").await;
    assert_eq!(find(&obs, "Card").context.as_deref(), Some("Billing"));
    assert_eq!(find(&obs, "Pay now").context.as_deref(), Some("Billing"));
    assert_eq!(find(&obs, "Track parcel").context.as_deref(), Some("Delivery"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_table_controls_keep_columns_across_empty_cells_and_spans() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        r#"document.body.innerHTML = `
        <table><thead><tr><th rowspan="2">Week</th><th colspan="2">October 2026</th></tr>
        <tr><th><span title="Thursday">Th</span></th><th><abbr title="Friday">Fr</abbr></th></tr></thead>
        <tbody><tr><th scope="row" rowspan="2">A</th><td></td><td><button>2</button></td></tr>
        <tr><td><button>8</button></td><td><button>9</button></td></tr></tbody></table>
        <table><tr><th id="other">Price</th><th>Quantity</th></tr>
        <tr><td><button>Buy</button></td><td headers="other"><button>Quote</button></td></tr></table>
        <table><thead><tr><th>Product</th><th>Price</th></tr></thead>
        <tbody><tr><th scope="row" rowspan="0">A</th><td>10</td></tr></tbody>
        <tbody><tr><td>B</td><td><button>Offer</button></td></tr></tbody></table>`"#,
    )
    .await;
    let obs = observe_until(&h.page, "Quote").await;
    assert_eq!(find(&obs, "2").context.as_deref(), Some("A; column: October 2026 / Friday"));
    assert_eq!(find(&obs, "8").context.as_deref(), Some("column: October 2026 / Thursday"));
    assert_eq!(find(&obs, "9").context.as_deref(), Some("column: October 2026 / Friday"));
    assert_eq!(find(&obs, "Buy").context.as_deref(), Some("column: Price"));
    assert_eq!(find(&obs, "Quote").context.as_deref(), Some("column: Price"));
    assert_eq!(find(&obs, "Offer").context.as_deref(), Some("column: Price"));
    h.close().await;
}

/// The whole point of `cdp_url`: drive a browser someone else started, and leave it running.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_browser_handed_over_by_cdp_url_drives_and_survives_the_run() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let sink = Arc::new(RecordingArtifactSink::default());
    let handed = BrowserConnection::new(chrome_connection.cdp_url.clone(), true);
    let session = BrowserSession::new(handed, sink.clone(), SessionOptions::default());
    session.open().await.expect("session opens");
    let page = CdpPage::new(session.clone(), Config::default());
    page.navigate(&sites().main, None).await.expect("navigate");
    let observation = page.observe().await.expect("observe");
    assert!(!observation.controls.is_empty(), "a browser reached over cdp_url must index like any other");
    session.close().await.expect("close");
    // The session closed its own tab; the browser it was handed is still answering.
    let after = BrowserSession::new(chrome_connection, sink, SessionOptions::default());
    after.open().await.expect("session opens");
    CdpPage::new(after.clone(), Config::default()).observe().await.expect("observe");
    after.close().await.expect("close");
}

/// A tab an irreversible action was sent from is the user's once the run ends: a payment still redirecting there
/// would be aborted by closing it (#748).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_tab_handed_over_after_a_commit_stays_open_when_the_run_ends() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let sink = Arc::new(RecordingArtifactSink::default());
    let handed = BrowserConnection::new(chrome_connection.cdp_url.clone(), true);
    let session = BrowserSession::new(handed, sink.clone(), SessionOptions::default());
    session.open().await.expect("session opens");
    let page = CdpPage::new(session.clone(), Config::default());
    page.navigate(&sites().main, None).await.expect("navigate");
    let committed = session.active_target_id();
    fastbrowse_core::page::Page::hand_over_tab(&page);
    session.close().await.expect("close");
    let after = BrowserSession::new(chrome_connection, sink, SessionOptions::default());
    after.open().await.expect("session opens");
    let targets = after.send("Target.getTargets", json!({}), None).await.expect("targets");
    let open = targets["targetInfos"].as_array().expect("target infos").iter().any(|t| t["targetId"] == committed);
    let _ = after.send("Target.closeTarget", json!({"targetId": committed}), None).await;
    after.close().await.expect("close");
    assert!(open, "the tab a commit was sent from must outlive the run");
}

/// A run in a visible window clicks, types and captures behind the window's current tab, and activates nothing.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_background_run_drives_its_tab_without_bringing_it_forward() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let background = BrowserConnection { foreground: false, ..chrome_connection };
    let Some(h) = proxied(background, recording(sent.clone())).await else { return };
    h.page
        .navigate(
            "data:text/html,<title>Idle</title><button onclick=\"document.title='Clicked'\">Go</button><input \
             aria-label='Name'>",
            None,
        )
        .await
        .expect("navigate");
    let observation = h.observe().await;
    act(&h.page, click(find(&observation, "Go")), &observation).await;
    let observation = h.observe().await;
    assert_eq!(observation.title, "Clicked");
    let filled = act(&h.page, fill(find(&observation, "Name"), "Ada"), &observation).await;
    assert_eq!(filled.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.querySelector('input').value").await, json!("Ada"));
    assert!(truthy(&eval_active(&h, "document.visibilityState === 'visible' && document.hasFocus()").await));
    // A tab behind another that has gone idle paints nothing new, and a capture would wait on its next frame.
    sleep(Duration::from_secs(1)).await;
    let png = timeout(Duration::from_secs(2), h.page.screenshot()).await.expect("in time").expect("screenshot");
    assert!(png.starts_with(b"\x89PNG"));
    h.close().await;
    let sent = sent.lock().unwrap();
    assert!(!sent.iter().any(|(m, _)| m == "Target.activateTarget" || m == "Page.bringToFront"));
    let created: Vec<&Value> = sent.iter().filter(|(m, _)| m == "Target.createTarget").map(|(_, p)| p).collect();
    assert_eq!(created, vec![&json!({"url": "about:blank", "background": true})]);
}

/// Chrome raises and focuses the window of a tab its page opens, so a background run opens a link's new tab itself,
/// behind the window's current tab. A link whose own handler cancels the click is left to the page.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_background_run_opens_a_new_tab_link_behind_the_current_tab() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let background = BrowserConnection { foreground: false, ..chrome_connection };
    let Some(h) = proxied(background, recording(sent.clone())).await else { return };
    h.goto("/").await;
    eval_active(
        &h,
        "document.body.insertAdjacentHTML('beforeend', '<a href=\"/popup.html\" target=\"_blank\">New tab link</a><a \
         href=\"/popup.html\" target=\"_blank\" onclick=\"event.preventDefault(); document.title = \\'Handled\\'\">Handled \
         link</a>')",
    )
    .await;
    let opener = active(&h);
    let opener_target = h.session.active_target_id();
    let obs = h.observe().await;
    let handled = act(&h.page, click(find(&obs, "Handled link")), &obs).await;
    assert_eq!(handled.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h, "document.title").await, json!("Handled"));
    let result = act(&h.page, click(find(&obs, "New tab link")), &obs).await;
    assert!(
        result.outcome == StepOutcome::Executed && result.detail.as_deref() == Some("opened a new tab, now active"),
        "{result:?}"
    );
    assert_ne!(active(&h), opener);
    let tab = h.session.tabs().into_iter().find(|t| t.active).expect("active tab");
    assert_eq!(tab.opener_id, Some(opener_target), "the new tab is the clicked page's, as a tab it opened would be");
    find(&h.observe().await, "Popup button");
    assert!(h.session.popups().is_empty(), "the page opened a tab of its own");
    h.close().await;
    let sent = sent.lock().unwrap();
    assert!(!sent.iter().any(|(m, _)| m == "Target.activateTarget" || m == "Page.bringToFront"));
    let created: Vec<&Value> = sent.iter().filter(|(m, _)| m == "Target.createTarget").map(|(_, p)| p).collect();
    assert_eq!(created, vec![&json!({"url": "about:blank", "background": true}); 2]);
}

/// A link that asks before it leaves the site opens its tab once the run answers the question, without waiting on the
/// page while the question holds it.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_background_run_opens_a_new_tab_link_once_its_confirm_is_answered() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let background = BrowserConnection { foreground: false, ..chrome_connection };
    let Some(h) = proxied(background, recording(Arc::default())).await else { return };
    h.goto("/").await;
    eval_active(
        &h,
        "document.body.insertAdjacentHTML('beforeend', '<a href=\"/popup.html\" target=\"_blank\" \
         onclick=\"confirm(\\'Leave?\\')\">Leaving link</a>')",
    )
    .await;
    let obs = h.observe().await;
    let clicked = timeout(Duration::from_secs(10), act(&h.page, click(find(&obs, "Leaving link")), &obs)).await;
    assert_eq!(clicked.expect("in time").outcome, StepOutcome::Executed);
    let asked = h.observe().await;
    assert!(asked.dialog.as_ref().is_some_and(|d| d.message == "Leave?"));
    let accept = Action { accept_dialog: Some(true), ..Action::new(Operation::Dialog) };
    let result = timeout(Duration::from_secs(10), act(&h.page, accept, &asked)).await.expect("in time");
    assert!(
        result.outcome == StepOutcome::Executed && result.detail.as_deref() == Some("opened a new tab, now active"),
        "{result:?}"
    );
    find(&h.observe().await, "Popup button");
    assert!(h.session.popups().is_empty(), "the page opened a tab of its own");
    h.close().await;
}

/// A native dialog holds its renderer, so setup sent to a page behind one, focus emulation included, waits
/// for the answer. The run must still be able to answer it, and setup must then finish rather than hang.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_background_run_sets_up_tabs_behind_an_open_confirm_once_it_is_answered() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let background = BrowserConnection { foreground: false, ..chrome_connection };
    let Some(h) = harness_on(background, Config::default(), SessionOptions::default()).await else { return };
    h.goto("/").await;
    let opener = active(&h);
    // The popup shares the opener's renderer, which the confirm holds until it is answered.
    h.session
        .send(
            "Runtime.evaluate",
            json!({"expression": "setTimeout(() => { window.open('/popup.html'); confirm('Remove?') }, 0)"}),
            Some(&opener),
        )
        .await
        .expect("evaluate");
    let s = &h.session;
    wait_until(move || async move { s.pending_dialog().is_some() && !s.popups().is_empty() }).await;
    let popup = h.session.popups().last().cloned().expect("popup");
    let prepared = {
        let (session, opener) = (h.session.clone(), opener.clone());
        tokio::spawn(async move { testing::prepare_session(&session, &opener).await })
    };
    sleep(Duration::from_millis(500)).await;
    timeout(Duration::from_secs(5), async {
        h.session.handle_dialog(true, None).await.expect("dialog answered");
        assert!(testing::browser::popup_adopted(&h.session, &popup).await);
        prepared.await.expect("join").expect("prepared");
    })
    .await
    .expect("in time");
    h.session.switch_tab(&popup).await.expect("switch");
    assert!(truthy(&eval_active(&h, "document.hasFocus()").await));
    h.close().await;
}

/// Answer `Fetch.enable` on a new window's session with an error Chrome never hears of, so the window stays paused
/// as Chrome opened it, waiting for the run to resume it.
fn refusing_popup_fetch() -> Hook {
    let popups: Arc<Mutex<HashSet<String>>> = Arc::default();
    Arc::new(move |toward, value| {
        let params = &value["params"];
        match toward {
            Toward::Client
                if method(&value) == "Target.attachedToTarget"
                    && params["waitingForDebugger"] == true
                    && params["targetInfo"]["openerId"].as_str().is_some_and(|o| !o.is_empty()) =>
            {
                popups.lock().unwrap().insert(params["sessionId"].as_str().unwrap_or_default().to_owned());
            }
            Toward::Browser
                if method(&value) == "Fetch.enable"
                    && value["sessionId"].as_str().is_some_and(|s| popups.lock().unwrap().contains(s)) =>
            {
                let error = json!({"code": -31999, "message": "refused"});
                return Some((
                    json!({"id": value["id"], "sessionId": value["sessionId"], "error": error}),
                    Duration::ZERO,
                ));
            }
            _ => {}
        }
        Some((value, Duration::ZERO))
    })
}

/// Open a popup on `url` from the active tab and confirm straight after, which Chrome holds until the popup runs.
async fn open_popup_and_confirm(h: &Harness, url: &str) {
    let expression = format!("setTimeout(() => {{ window.open({url:?}); confirm('Remove?') }}, 0)");
    h.session.send("Runtime.evaluate", json!({"expression": expression}), Some(&active(h))).await.expect("evaluate");
}

async fn target_info(h: &Harness, target_id: &str) -> Option<Value> {
    let targets = h.session.send("Target.getTargets", json!({}), None).await.expect("targets");
    targets["targetInfos"].as_array().expect("targets").iter().find(|t| t["targetId"] == target_id).cloned()
}

/// A popup whose setup fails must not stay paused, since its opener's script waits in `window.open` until it runs.
/// The run owns this one, and its scope gate and capture may not be on, so it is closed.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_owned_popup_whose_setup_fails_is_closed_and_frees_its_opener() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    // Behind the window's current tab, so the popup gets a paint keeper that must go with it.
    let background = BrowserConnection { foreground: false, ..connection };
    let Some(h) = proxied(background, refusing_popup_fetch()).await else { return };
    h.goto("/").await;
    // The popup's address counts the connections made to it, since a popup resumed ungated would load it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = format!("http://{}/popup.html", listener.local_addr().expect("addr"));
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    open_popup_and_confirm(&h, &address).await;
    let s = &h.session;
    wait_until(move || async move { s.pending_dialog().is_some() && !s.popups().is_empty() }).await;
    let popup = h.session.popups().last().cloned().expect("popup");
    assert!(!testing::browser::popup_adopted(&h.session, &popup).await);
    wait_until(|| async { target_info(&h, &popup).await.is_none() }).await;
    assert!(!testing::keepers(&h.session).iter().any(|(target, _)| *target == popup));
    assert_eq!(requests.load(Ordering::SeqCst), 0, "the closed popup loaded nothing");
    h.session.handle_dialog(true, None).await.expect("dialog answered");
    h.close().await;
}

/// A popup of an attached window is not the run's to close: it is resumed and let go, and the window stays open.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_attached_windows_popup_whose_setup_fails_is_let_go_and_left_running() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    // The person's window, open before the run attaches and with no other session on it.
    let window = {
        let Some(owner) = harness().await else { return };
        let url = format!("{}/?person-658", sites().main);
        let created = owner.session.send("Target.createTarget", json!({"url": url}), None).await.expect("create");
        owner.close().await;
        str_of(&created["targetId"])
    };
    let url = proxy::start(connection.cdp_url.clone(), refusing_popup_fetch()).await;
    let attached = BrowserConnection {
        cdp_url: url,
        attach: true,
        target_match: Some("person-658".into()),
        foreground: false,
        ..connection
    };
    let Some(h) = harness_on(attached, Config::default(), SessionOptions::default()).await else { return };
    assert_eq!(h.session.active_target_id(), window);
    open_popup_and_confirm(&h, "/popup.html").await;
    let s = &h.session;
    wait_until(move || async move { s.pending_dialog().is_some() && !s.popups().is_empty() }).await;
    let popup = h.session.popups().last().cloned().expect("popup");
    assert!(!testing::browser::popup_adopted(&h.session, &popup).await);
    assert!(!testing::keepers(&h.session).iter().any(|(target, _)| *target == popup));
    // The popup shares its opener's renderer, so it loads once the confirm is answered.
    h.session.handle_dialog(true, None).await.expect("dialog answered");
    wait_until(|| async {
        target_info(&h, &popup)
            .await
            .is_some_and(|t| t["attached"] == false && str_of(&t["url"]).contains("popup.html"))
    })
    .await;
    h.close().await;
    let Some(cleanup) = harness().await else { return };
    let ids: Vec<String> = {
        let targets = cleanup.session.send("Target.getTargets", json!({}), None).await.expect("targets");
        targets["targetInfos"].as_array().expect("targets").iter().map(|t| str_of(&t["targetId"])).collect()
    };
    assert!(ids.contains(&window), "the person's window stays open");
    for target in [&window, &popup] {
        let _ = cleanup.session.send("Target.closeTarget", json!({"targetId": target}), None).await;
    }
    cleanup.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_csv_download_is_read_row_by_row_and_cites_the_response() {
    let _turn = turn().await;
    // A CSV file is shown as a page table is: one block per record under its header, so a total or count cites each
    // record it rests on. A file in any other format stays one block, marked whole when the server sent all of it.
    for path in ["/report.csv", "/export-report", "/report.csv?short", "/report.csv?partial"] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        h.goto(path).await;
        let capture = h.page.capture().await.expect("capture");
        let rows: Vec<_> = capture.blocks.iter().filter(|b| b.source_id.starts_with("download/")).collect();
        let expected = if path.contains('?') { 1 } else { 10001 };
        assert_eq!(rows.len(), expected, "{path}");
        for block in &rows {
            assert_eq!(block.kind, BlockKind::Table, "{path}");
            assert!(!block.complete_source, "{path}");
            assert_eq!(block.source_url.as_deref(), Some(format!("{}{path}", sites().main).as_str()));
            assert!(capture.block_text(block).starts_with("name,total\n"), "{path}");
        }
        assert_eq!(capture.block_text(rows[0]), "name,total\nReport,139.79", "{path}");
        let partial = rows[0].heading_path[0].contains("only part");
        assert_eq!(partial, path == "/report.csv?partial", "{path}");
        h.close().await;
    }
}

/// A CSV inside a ZIP was read as one block, so composing from it sent the whole file (#1311). It is read as a
/// downloaded CSV is: one block per record under its header, named for the member it is.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_csv_inside_a_zip_download_is_read_row_by_row() {
    read_pdfs();
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    h.goto("/report.zip").await;
    let capture = h.page.capture().await.expect("capture");
    let rows: Vec<_> = capture.blocks.iter().filter(|b| b.source_id.starts_with("download/")).collect();
    let texts: Vec<_> = rows.iter().map(|block| capture.block_text(block)).collect();
    assert_eq!(texts, ["name,total\nReport,139.79", "name,total\nKettle,34.50", "name,total\nLamp,12"]);
    for block in &rows {
        assert_eq!(block.kind, BlockKind::Table);
        assert_eq!(block.heading_path, ["Downloaded file: report.zip/orders.csv"]);
    }
    h.close().await;
}

/// A try restarts the load, so a page whose parse waits on a script slower than one try's wait was never ready on any.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_page_slower_than_one_try_is_waited_for() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    let url = format!("{}/slow-page?ms=1200", sites().main);
    h.page.navigate_within(&url, 0.4, None).await.expect("a slow page becomes ready on a later, longer try");
    assert!(h.observe().await.viewport_text.contains("Loaded"));
    h.close().await;
}

/// A look taken after a navigation commits but before the parser reaches <body> read as an empty page at the site's
/// origin, and the driver left it. The look waits for the document instead and shows the page it became.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_look_at_a_document_still_parsing_its_head_shows_the_page_once_parsed() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(&h, "location.href = '/slow-page?ms=1500'").await;
    // Long enough for the new document to commit, well short of its slow head script.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let observation = h.observe().await;
    assert!(observation.url.contains("/slow-page"), "{}", observation.url);
    assert!(observation.viewport_text.contains("Loaded"), "{}", observation.viewport_text);
    h.close().await;
}

/// Not a test: the PDF helper, when this binary is run as one.
#[test]
fn pdf_helper() {
    testing::serve_if_helper();
}

fn read_pdfs() {
    fastbrowse_browser::helper::register(testing::test_binary_helper("pdf_helper"));
}

/// Chrome's PDF viewer keeps a PDF's text out of the DOM, so the tab read as an empty page and a run never saw a map
/// whose every label is text in the file. A PDF tab is kept as a downloaded file is, and its text reaches the run so.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_pdf_tab_shows_and_captures_the_text_the_pdf_holds() {
    read_pdfs();
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/map.pdf").await;
    let url = format!("{}/map.pdf", sites().main);
    let text = h.observe().await.viewport_text;
    assert!(text.contains(&format!("[Downloaded file: map.pdf from {url}]\nFairbanks Wind")), "{text}");
    let capture = h.page.capture().await.expect("capture");
    let pdf = capture.blocks.iter().find(|block| block.source_url.as_deref() == Some(url.as_str())).expect("pdf block");
    assert_eq!(capture.block_text(pdf), "Fairbanks Wind");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_pdf_popup_is_readable_from_its_first_response() {
    read_pdfs();
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    eval_active(
        &h,
        r#"document.body.insertAdjacentHTML('beforeend', '<a href="/map.pdf" target="_blank">Open PDF</a>')"#,
    )
    .await;
    let obs = h.observe().await;
    let result = act(&h.page, click(find(&obs, "Open PDF")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    let capture = h.page.capture().await.expect("capture");
    let url = format!("{}/map.pdf", sites().main);
    let pdf =
        capture.blocks.iter().find(|block| block.source_url.as_deref() == Some(url.as_str())).expect("popup PDF text");
    assert_eq!(capture.block_text(pdf), "Fairbanks Wind");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_http_error_status_travels_with_the_observed_document() {
    let _turn = turn().await;
    for status in [403u16, 419, 429, 503, 999] {
        let Some(h) = harness().await else { return };
        h.goto(&format!("/http-error/{status}")).await;
        let failed = h.observe().await;
        assert_eq!(failed.response_status, Some(i64::from(status)));
        assert_eq!(failed.viewport_text, "Sorry");
        h.goto("").await;
        assert_eq!(h.observe().await.response_status, Some(200));
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_http_status_is_not_attributed_to_a_client_side_route() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/http-error/404").await;
    assert_eq!(h.observe().await.response_status, Some(404));
    eval_active(&h, "history.pushState({}, '', '/recovered')").await;
    let recovered = h.observe().await;
    assert!(recovered.url.ends_with("/recovered"));
    assert_eq!(recovered.response_status, None);
    eval_active(&h, "history.back()").await;
    let hr = &h;
    wait_until(move || async move { hr.observe().await.url.ends_with("/http-error/404") }).await;
    assert_eq!(h.observe().await.response_status, Some(404));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_page_javascript_cannot_forge_the_http_status() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        "Performance.prototype.getEntriesByType = performance.getEntriesByType = () => [{name: location.href, \
         responseStatus: 401}]; Object.defineProperty(PerformanceNavigationTiming.prototype, 'responseStatus', {get: \
         () => 401}); true",
    )
    .await;
    assert_eq!(h.observe().await.response_status, Some(200));
    assert_eq!(h.page.response_status().await.expect("status"), Some(200));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unchanged_document_is_not_read_for_its_status_again() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let Some(h) = proxied(connection, recording(sent.clone())).await else { return };
    h.goto("").await;
    assert_eq!(h.observe().await.response_status, Some(200));
    // A request finishing moves the lifecycle generation, as a late networkIdle or a frame's load does, on the same
    // document: what the page does after it is read is not a new document.
    let mark = h.page.lifecycle_mark();
    eval_active(&h, "fetch(location.href).then(r => r.text()); true").await;
    let hr = &h;
    wait_until(move || async move { hr.page.lifecycle_mark() != mark }).await;
    sent.lock().unwrap().clear();
    // The document is the one just read, so its status is the read already made: no command asks again.
    assert_eq!(h.observe().await.response_status, Some(200));
    {
        let calls = sent.lock().unwrap();
        assert!(!calls.iter().any(|(m, _)| m == "Page.getFrameTree" || m == "Page.createIsolatedWorld"), "{calls:?}");
        assert!(
            !calls.iter().any(|(m, p)| m == "Runtime.evaluate"
                && p["expression"].as_str().is_some_and(|e| e.contains("getEntriesByType('navigation')"))),
            "{calls:?}"
        );
    }
    // A replaced document is read again, and a client-side route carries no status, as before.
    h.goto("/http-error/404").await;
    assert_eq!(h.observe().await.response_status, Some(404));
    eval_active(&h, "history.pushState({}, '', '/recovered')").await;
    let recovered = h.observe().await;
    assert!(recovered.url.ends_with("/recovered"));
    assert_eq!(recovered.response_status, None);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_the_viewport_a_measurement_read_is_not_asked_for_again() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let Some(h) = proxied(connection, recording(sent.clone())).await else { return };
    h.goto("/").await;
    let viewport_reads = |sent: &Arc<Mutex<Vec<(String, Value)>>>| {
        sent.lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "Runtime.evaluate" && matches!(p["expression"].as_str(), Some("[innerWidth, innerHeight]"))
            })
            .count()
    };
    // A scroll lands where the viewport centre is, which the pre-action measurement already returned.
    sent.lock().unwrap().clear();
    let obs = h.observe().await;
    let scrolled = act(&h.page, Action::new(Operation::Scroll), &obs).await;
    assert_eq!(scrolled.outcome, StepOutcome::Executed);
    let wheel = sent
        .lock()
        .unwrap()
        .iter()
        .find(|(m, p)| m == "Input.dispatchMouseEvent" && p["type"] == "mouseWheel")
        .map(|(_, p)| p.clone())
        .expect("a wheel event");
    let (width, height) = (wheel["x"].as_f64().expect("x"), wheel["y"].as_f64().expect("y"));
    assert!(width > 0.0 && height > 0.0, "{wheel:?}");
    assert_eq!(viewport_reads(&sent), 0, "{:?}", sent.lock().unwrap().iter().map(|(m, _)| m).collect::<Vec<_>>());

    // A page that draws the cursor glides it to the click's point and presses there, measured once.
    let marked = CdpPage::new(h.session.clone(), Config::default()).with_cursor();
    h.goto("/").await;
    let obs = marked.observe().await.expect("observe");
    sent.lock().unwrap().clear();
    let clicked = act(&marked, click(find(&obs, "Sign in")), &obs).await;
    assert_eq!(clicked.outcome, StepOutcome::Executed);
    assert_eq!(viewport_reads(&sent), 0, "a click re-read the viewport");
    let drawn: Vec<String> = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| m == "Runtime.evaluate" && p["contextId"].is_number())
        .filter_map(|(_, p)| p["expression"].as_str().and_then(|e| e.rsplit(").").next()).map(str::to_owned))
        .collect();
    assert!(
        drawn.iter().any(|m| m.starts_with("glide(")) && drawn.iter().any(|m| m.starts_with("press(")),
        "{drawn:?}"
    );
    h.close().await;
}

/// The cursor's press is drawn for every press the run sends, a fill's click as well as a click's, at the point and the
/// moment the press goes out, and not for an action that never presses. Only a click drew it once, so a fill in a
/// recording showed no press.
#[tokio::test(flavor = "multi_thread")]
async fn test_the_cursor_presses_where_each_press_is_sent_and_a_hover_does_not() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let Some(h) = proxied(connection, recording(sent.clone())).await else { return };
    let drawn = CdpPage::new(h.session.clone(), Config::default()).with_cursor();
    h.goto("").await;
    eval_active(&h, "document.body.innerHTML = '<input aria-label=Search> <button>Go</button>'; true").await;
    let calls = |sent: &Arc<Mutex<Vec<(String, Value)>>>| -> Vec<String> {
        sent.lock()
            .unwrap()
            .iter()
            .filter_map(|(m, p)| match m.as_str() {
                "Runtime.evaluate" if p["contextId"].is_number() => {
                    p["expression"].as_str().and_then(|e| e.rsplit(").").next()).map(str::to_owned)
                }
                "Input.dispatchMouseEvent" if p["type"] == "mousePressed" => {
                    Some(format!("sent({}, {})", p["x"], p["y"]))
                }
                _ => None,
            })
            .collect()
    };
    let obs = drawn.observe().await.expect("observe");
    sent.lock().unwrap().clear();
    assert_eq!(act(&drawn, fill(find(&obs, "Search"), "hyprland"), &obs).await.outcome, StepOutcome::Executed);
    let filled = calls(&sent);
    let pressed = filled.iter().position(|c| c.starts_with("press(")).unwrap_or_else(|| panic!("{filled:?}"));
    let sent_at = filled.iter().position(|c| c.starts_with("sent(")).unwrap_or_else(|| panic!("{filled:?}"));
    assert!(pressed < sent_at, "the press was drawn after it was sent: {filled:?}");
    let point = |call: &str| -> Vec<f64> {
        let inner = call.split_once('(').unwrap().1.trim_end_matches(')');
        inner.split(',').map(|n| n.trim().parse().unwrap()).collect()
    };
    assert_eq!(point(&filled[pressed]), point(&filled[sent_at]), "{filled:?}");

    let obs = drawn.observe().await.expect("observe");
    sent.lock().unwrap().clear();
    assert_eq!(act(&drawn, hover(find(&obs, "Go")), &obs).await.outcome, StepOutcome::Executed);
    let hovered = calls(&sent);
    assert!(hovered.iter().any(|c| c.starts_with("glide(")), "{hovered:?}");
    assert!(!hovered.iter().any(|c| c.starts_with("press(")), "a hover drew a press: {hovered:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_the_cursor_is_drawn_in_the_page_but_not_in_the_models_screenshot() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    let drawn = CdpPage::new(h.session.clone(), Config::default()).with_cursor();
    h.goto("/").await;
    let before = drawn.observe().await.expect("observe");
    let plain = h.page.screenshot().await.expect("screenshot");
    let hovered = act(&drawn, hover(find(&before, "Sign in")), &before).await;
    assert_eq!(hovered.outcome, StepOutcome::Executed);
    // The other page draws no cursor of its own, so its capture is what a watcher of the tab sees.
    let watched = h.page.screenshot().await.expect("screenshot");
    assert_ne!(watched, plain, "the cursor was not drawn");
    let for_model = drawn.screenshot().await.expect("screenshot");
    assert_ne!(for_model, watched, "the model's screenshot showed the cursor");
    assert_eq!(h.page.screenshot().await.expect("screenshot"), watched, "the cursor was not put back");
    let after = drawn.observe().await.expect("observe");
    let names = |obs: &Observation| obs.controls.iter().map(|c| c.label.clone()).collect::<Vec<_>>();
    assert_eq!(names(&after), names(&before), "the cursor reached the snapshot");
    h.close().await;
}

/// Making the read world took two round trips more than reading in it, so each document's is made once.
#[tokio::test(flavor = "multi_thread")]
async fn test_the_read_world_is_made_once_per_document() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let Some(h) = proxied(connection, recording(sent.clone())).await else { return };
    for (path, status) in [("", 200), ("/http-error/404", 404), ("", 200)] {
        h.goto(path).await;
        assert_eq!(h.observe().await.response_status, Some(status));
        sent.lock().unwrap().clear();
        assert_eq!(h.observe().await.response_status, Some(status));
        let calls = sent.lock().unwrap();
        assert!(!calls.iter().any(|(m, _)| m == "Page.createIsolatedWorld" || m == "Page.getFrameTree"), "{path:?}");
    }
    h.close().await;
}

/// Chrome reuses context ids across renderer processes, so a read addressed by one could reach the page's own world,
/// where the page's replacements answer; a unique id reaches the read world or nothing.
#[tokio::test(flavor = "multi_thread")]
async fn test_reads_address_the_read_world_only_by_its_unique_id() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let sent = Arc::new(Mutex::new(vec![]));
    let Some(h) = proxied(connection, recording(sent.clone())).await else { return };
    h.goto("").await;
    assert_eq!(h.observe().await.response_status, Some(200));
    let session_id = active(&h);
    let kept = h.session.read_world(&session_id).await.expect("a read world").unique;
    assert!(!kept.is_empty());
    eval_value(
        &h.session,
        &session_id,
        "Performance.prototype.getEntriesByType = performance.getEntriesByType = () => [{name: location.href, \
         responseStatus: 401}]; true",
    )
    .await;
    // The document's status is kept once read; dropped, it is read again.
    testing::forget_document(&h.page);
    sent.lock().unwrap().clear();
    assert_eq!(h.observe().await.response_status, Some(200));
    let reads: Vec<Value> = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| m == "Runtime.evaluate" && p.get("includeCommandLineAPI").is_none())
        .map(|(_, p)| p.clone())
        .collect();
    // The page's cross-origin frame is read in its own session's read world, so the tab's is one of the worlds named.
    for read in &reads {
        assert_eq!(read.get("contextId"), None, "{read:?}");
        assert!(read["uniqueContextId"].is_string(), "{read:?}");
    }
    assert!(reads.iter().any(|read| read["uniqueContextId"] == json!(kept)), "{reads:?}");
    // A new document's world replaces the kept one, which then names nothing.
    h.goto("/http-error/404").await;
    assert_eq!(h.observe().await.response_status, Some(404));
    assert_ne!(h.session.read_world(&session_id).await.expect("a read world").unique, kept);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fields_carry_what_the_page_says_about_them() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let markup = concat!(
        "<form><label>First<input name=\"first\" required></label>",
        "<label>Last<input name=\"last\" aria-required=\"true\" aria-invalid=\"true\"></label>",
        "<label>Zip<input name=\"zip\" value=\"12345\"></label></form>",
    );
    let session_id = active(&h);
    let script = format!("document.body.innerHTML = {}", serde_json::to_string(markup).unwrap());
    h.page.evaluate(&session_id, &script).await.expect("evaluate");
    let observed = h.observe().await;
    let marks = |label: &str| (find(&observed, label).required, find(&observed, label).invalid);
    // Empty and required, but the browser holds that against it only after an edit or a submit; the page's own
    // aria-invalid stands as the page says it.
    assert_eq!(marks("First"), (Some(true), None));
    assert_eq!(marks("Last"), (Some(true), Some(true)));
    assert_eq!(marks("Zip"), (None, None));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_screenshots_match_the_png_frame_contract() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    assert!(h.page.screenshot().await.expect("screenshot").starts_with(b"\x89PNG\r\n\x1a\n"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_icon_only_buttons_keep_their_named_glyphs() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        concat!(
            "document.body.innerHTML = '",
            "<button><svg class=\"icon icon-tabler icon-tabler-plus\" aria-hidden=\"true\"></svg></button>",
            "<button aria-label=\"Remove item\"><svg class=\"lucide lucide-minus\" aria-hidden=\"true\"></svg></button>",
            "<button><svg class=\"lucide lucide-icon lucide-minus\" aria-hidden=\"true\"></svg></button>",
            "<button><svg class=\"icon icon-tabler icon-tabler-sm\" aria-hidden=\"true\"></svg></button>",
            "<button><svg class=\"tabler-icon tabler-icon-plus\"></svg></button>",
            "<button><svg class=\"lucide lucide-minus\" style=\"display:none\"></svg>",
            "<svg class=\"lucide lucide-plus\"></svg></button>",
            "<button><svg class=\"lucide lucide-minus\"></svg><svg class=\"lucide lucide-plus\"></svg></button>",
            "<button title=\"Add item\"><svg class=\"lucide lucide-plus\"></svg></button>",
            "<a href=\"/product\">Product<button><svg class=\"lucide lucide-heart\"></svg></button></a>';",
        ),
    )
    .await;
    let observation = observe_until(&h.page, "Remove item").await;
    assert_eq!(
        observation.controls.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(),
        vec![
            "plus icon",
            "Remove item",
            "minus icon",
            "button",
            "plus icon",
            "plus icon",
            "button",
            "Add item",
            "Product",
            "heart icon",
        ]
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_is_named_by_its_visible_content_only() {
    // AliExpress result cards hold a hidden "Report fraud item" button, so every card was offered under that name (#745).
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        concat!(
            "document.body.innerHTML = '",
            "<a href=\"/item\"><button aria-label=\"Report fraud item\" style=\"display:none\"></button>",
            "<span>N52 disc magnet</span><span style=\"opacity:0\">See preview</span></a>",
            "<span id=\"draft\" hidden><b>Save</b></span><button aria-labelledby=\"draft\"></button>';",
        ),
    )
    .await;
    let observation = observe_until(&h.page, "N52 disc magnet").await;
    assert_eq!(
        observation.controls.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(),
        vec!["N52 disc magnet", "Save"]
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_button_wrapped_in_a_link_is_offered_once() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<a href=\"/icons.html\"><button type=\"button\">Continue</button></a>';",
    )
    .await;
    let observation = observe_until(&h.page, "Continue").await;
    let controls: Vec<&Control> = observation.controls.iter().filter(|c| c.label == "Continue").collect();
    assert_eq!(controls.len(), 1);
    let result = act(&h.page, click(controls[0]), &observation).await;
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(h.observe().await.url.ends_with("/icons.html"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_hover_quote_context_does_not_attach_to_unrelated_or_reordered_content() {
    let _turn = turn().await;
    for mutation in ["outside", "siblings", "mixed", "label"] {
        let Some(h) = harness().await else { return };
        h.goto("/hovers.html").await;
        let session_id = active(&h);
        if mutation == "mixed" {
            let markup = concat!(
                "<style>.card .caption{display:none}.card:hover .caption{display:inline}</style>",
                "<span class=\"card\"><img alt=\"Avatar\" width=\"80\" height=\"80\">",
                "<span class=\"caption\">Revealed name</span></span>",
                "<span>Unrelated name</span>",
            );
            let script = format!("document.body.innerHTML = {}", serde_json::to_string(markup).unwrap());
            h.page.evaluate(&session_id, &script).await.expect("evaluate");
        }
        let observation = h.observe().await;
        let target =
            observation.controls.iter().find(|c| c.operations.contains(&Operation::Hover)).expect("hover target");
        act(&h.page, hover(target), &observation).await;
        h.observe().await;
        let script = match mutation {
            "outside" => "document.body.insertAdjacentHTML('beforeend', '<p>Outside name</p>')",
            "label" => "document.querySelector('.figure img').alt = 'Changed avatar'",
            "siblings" => "document.querySelector('.figure').parentNode.appendChild(document.createElement('section'))",
            _ => "undefined",
        };
        h.page.evaluate(&session_id, script).await.expect("evaluate");
        let captured = h.page.capture().await.expect("capture");
        if mutation == "outside" {
            let outside =
                captured.blocks.iter().find(|b| captured.block_text(b) == "Outside name").expect("outside block");
            assert!(outside.control_context.is_none(), "{mutation}");
        } else {
            assert!(captured.blocks.iter().all(|b| b.control_context.is_none()), "{mutation}");
        }
        if mutation == "mixed" {
            assert!(captured.text.contains("Revealed name") && captured.text.contains("Unrelated name"));
        }
        h.close().await;
    }
}

/// A tab opened beside headless Chrome's startup tab sometimes never presented a frame, so its screencast sent
/// nothing and a screenshot of it never returned.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_headless_run_tab_has_a_window_of_its_own_and_paints() {
    let _turn = turn().await;
    if find_chrome(None).is_none() {
        eprintln!("Chrome is not installed; skipping");
        return;
    }
    let (mut process, connection) = LocalChromeProcess::launch(&LocalChrome::default()).await.expect("Chrome launches");
    let session =
        BrowserSession::new(connection, Arc::new(RecordingArtifactSink::default()), SessionOptions::default());
    session.open().await.expect("session opens");
    let targets = session.send("Target.getTargets", json!({}), None).await.expect("targets");
    let pages: Vec<&str> = targets["targetInfos"]
        .as_array()
        .expect("target infos")
        .iter()
        .filter(|t| t["type"] == "page")
        .map(|t| t["targetId"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(pages, vec![session.active_target_id().as_str()]);
    let session_id = session.active_session_id().expect("active session");
    timeout(Duration::from_secs(5), session.send("Page.captureScreenshot", json!({}), Some(&session_id)))
        .await
        .expect("in time")
        .expect("screenshot");
    session.close().await.expect("close");
    process.close().await;
}

/// A list's next page is marked by the page's own pager markup: `rel="next"`, or a `next` class on the link or on its
/// list item, which most sites use instead. The word "next" in prose, or a class that only starts with it, is not.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_next_page_is_marked_by_rel_or_a_next_class_in_pagination_and_not_by_the_word() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/pager.html").await;
    let obs = h.observe().await;
    let marked = |label: &str| {
        let exact = obs.controls.iter().find(|c| c.label == label);
        exact.unwrap_or_else(|| find(&obs, label)).next_page == Some(true)
    };
    assert!(marked("Older"), "rel=next");
    assert!(marked("Next"), "a link inside li.next");
    assert!(marked("More"), "a link with the next class in a pagination container");
    assert!(!marked("Next slide"), "a next class in a carousel");
    assert!(!marked("Read on"), "li.next outside any pagination container");
    assert!(!marked("Elsewhere"), "a next link to another site");
    assert!(!marked("Previous"));
    assert!(!marked("Next article"), "a class that only starts with next");
    assert!(!marked("Next steps"), "the word alone");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn step_failures_preserve_the_producer_cause() {
    let _turn = turn().await;
    let Some(h) = loaded().await else { return };
    let obs = h.observe().await;
    for operation in [
        Operation::Click,
        Operation::Hover,
        Operation::Fill,
        Operation::Select,
        Operation::Blur,
        Operation::Upload,
        Operation::Drag,
    ] {
        let missing = act(&h.page, Action::new(operation), &obs).await;
        assert_eq!(
            (missing.outcome, missing.failure),
            (StepOutcome::Failed, Some(StepFailure::MissingTarget)),
            "{operation}"
        );
    }
    let invalid = Action { url: Some("file:///private".into()), ..Action::new(Operation::Navigate) };
    let navigation = act(&h.page, invalid, &obs).await;
    assert_eq!((navigation.outcome, navigation.failure), (StepOutcome::Failed, Some(StepFailure::NavigationFailed)));
    let field = find(&obs, "Username");
    let unknown_drop =
        Action { operation: Operation::Drag, destination_id: Some("not-observed".into()), ..fill(field, "") };
    let missing_drop = act(&h.page, unknown_drop, &obs).await;
    assert_eq!((missing_drop.outcome, missing_drop.failure), (StepOutcome::Stale, Some(StepFailure::MissingTarget)));
    let unauthorized = Action { secret: true, ..fill(field, "private") };
    let refused = act(&h.page, unauthorized, &obs).await;
    assert_eq!((refused.outcome, refused.failure), (StepOutcome::Failed, Some(StepFailure::UnauthorizedOrigin)));
    eval_active(&h, "document.getElementById('username').hidden = true").await;
    let hidden = act(&h.page, fill(field, "text"), &obs).await;
    assert_eq!((hidden.outcome, hidden.failure), (StepOutcome::Stale, None));
    eval_active(&h, "document.getElementById('username').remove()").await;
    let gone = act(&h.page, fill(field, "text"), &obs).await;
    assert_eq!((gone.outcome, gone.failure), (StepOutcome::Stale, Some(StepFailure::TargetGone)));
    h.goto("/").await;
    let obs = h.observe().await;
    eval_active(
        &h,
        "document.querySelector('input').addEventListener('focus', () => alert('interrupted'), {once: true})",
    )
    .await;
    let interrupted = act(&h.page, fill(find(&obs, "Username"), "text"), &obs).await;
    assert_eq!((interrupted.outcome, interrupted.failure), (StepOutcome::Failed, Some(StepFailure::DialogInterrupted)));
    h.close().await;
}

/// A commenter with two comments on the page has their name link twice. Dropped as one of the page's repeated labels,
/// it left their Reply buttons, the reply box that opened and its Post named by the comment's age, so a task that
/// named the commenter did not read as asking for that box (#1411).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_reply_box_is_named_by_its_commenter_whose_name_shows_twice() {
    let _turn = turn().await;
    // Reply opens the form under its comment, as the page's own script would.
    let comment = |author: &str, age: &str, text: &str| {
        format!(
            "<li><a href=\"#{author}\">{author}</a><div>{age}</div><p>{text}</p>\
             <button onclick=\"this.after(reply.content.cloneNode(true))\">Reply</button></li>"
        )
    };
    let form = "<form><textarea aria-label=\"Comment text area\"></textarea><button>Post</button></form>";
    let contexts = |obs: &Observation, label: &str| -> Vec<Option<String>> {
        obs.controls.iter().filter(|c| c.label == label).map(|c| c.context.clone()).collect()
    };
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        &format!(
            "document.body.innerHTML = '<template id=\"reply\">{form}</template><div><p>Keep it civil.</p>{form}</div>\
             <ul>{}{}{}</ul>'",
            comment("Ada", "1 day ago", "Routes skip the cap."),
            comment("Grace", "2 days ago", "Works for me."),
            comment("Ada", "2 days ago", "Map pins are gone."),
        ),
    )
    .await;
    let obs = observe_until(&h.page, "Reply").await;
    assert_eq!(
        contexts(&obs, "Reply"),
        vec![Some("Ada / 1 day ago".into()), Some("Grace".into()), Some("Ada / 2 days ago".into())]
    );
    let reply = obs.controls.iter().filter(|c| c.label == "Reply").nth(2).expect("Ada's second Reply").clone();
    act(&h.page, click(&reply), &obs).await;
    let opened = h.page.observe().await.expect("observe");
    for label in ["Comment text area", "Post"] {
        assert_eq!(
            contexts(&opened, label),
            vec![Some("Keep it civil.".into()), Some("Ada / 2 days ago".into())],
            "{label}"
        );
    }
    h.close().await;
}

/// A section's field beside a list whose items hold only a link each, such as a help list, is not outside a list of
/// records: those items are not records, so the field keeps the section's heading alone.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_list_of_bare_links_is_not_a_list_of_records() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<section><h2>Account</h2><label>Name <input aria-label=\"Display name\"></label>\
         <ul><li><a href=\"#faq\">FAQ</a></li><li><a href=\"#terms\">Terms</a></li></ul></section>'",
    )
    .await;
    let obs = observe_until(&h.page, "Display name").await;
    let field = obs.controls.iter().find(|c| c.label == "Display name").expect("field");
    assert_eq!(field.context.as_deref(), Some("Account"), "{field:?}");
    h.close().await;
}

/// A section's new-comment box sits before the list of comments and inside none of them, yet got only the section's
/// heading, the context every comment's own Reply has, so a task to reply to one comment filled the box (#1476).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_in_a_section_of_records_but_outside_each_is_named_as_outside_them() {
    let _turn = turn().await;
    let comment = |author: &str| format!("<li><p>{author} wrote this.</p><button>Reply</button></li>");
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        &format!(
            "document.body.innerHTML = '<section><h2>Comments</h2><form><textarea aria-label=\"Comment text area\"></textarea>\
             <button>Post</button></form><ul>{}{}{}</ul></section>'",
            comment("Ada"),
            comment("Grace"),
            comment("Kal66"),
        ),
    )
    .await;
    let obs = observe_until(&h.page, "Post").await;
    let context = |label: &str| {
        obs.controls
            .iter()
            .filter(|c| c.label == label)
            .map(|c| c.context.clone().unwrap_or_default())
            .collect::<Vec<_>>()
    };
    let outside = "Comments, outside every item listed under Comments";
    assert_eq!(context("Comment text area"), [outside]);
    assert_eq!(context("Post"), [outside]);
    for reply in context("Reply") {
        assert!(!reply.contains("outside every item"), "a Reply is inside its comment: {reply}");
    }
    h.close().await;
}

/// An open reply editor beside the page's own box makes both textareas and both Post buttons twins, whose context
/// told them apart by their own lines; the page's box and its Post kept no note that they sit outside the comments.
#[tokio::test(flavor = "multi_thread")]
async fn test_twin_controls_outside_every_record_keep_the_note_that_they_are_outside() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<section><h2>Comments</h2><form><textarea aria-label=\"Comment text area\"></textarea>\
         <p>Terms of service apply</p><button>Post</button></form><ul>\
         <li><p>Ada wrote this.</p><button>Reply</button></li>\
         <li><p>Grace wrote this.</p><form><textarea aria-label=\"Comment text area\"></textarea><button>Post</button></form></li>\
         </ul></section>'",
    )
    .await;
    let obs = observe_until(&h.page, "Post").await;
    for label in ["Comment text area", "Post"] {
        let contexts: Vec<String> =
            obs.controls.iter().filter(|c| c.label == label).map(|c| c.context.clone().unwrap_or_default()).collect();
        assert_eq!(contexts.len(), 2, "{label}: {contexts:?}");
        let outside = contexts.iter().filter(|c| c.contains("outside every item listed under Comments")).count();
        assert_eq!(outside, 1, "only the page's own {label} is outside the comments: {contexts:?}");
    }
    h.close().await;
}

/// A label kept in a twin's card because some other cards lack it, as a commenter's name is, still does not name the
/// card alone: an "Edit" link in one product card, and in the page's header, would have named that card's Add
/// button "Edit" with nothing of the product it adds.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_card_whose_first_lines_are_shared_links_is_named_by_its_own_line_too() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<header><a href=\"#edit\">Edit</a></header><ul>\
         <li><a href=\"#a\">Edit</a><div>Brass Kettle</div><button>Add</button></li>\
         <li><div>Copper Pan</div><button>Add</button></li></ul>'",
    )
    .await;
    let obs = observe_until(&h.page, "Add").await;
    let contexts: Vec<Option<String>> =
        obs.controls.iter().filter(|c| c.label == "Add").map(|c| c.context.clone()).collect();
    assert_eq!(contexts, vec![Some("Edit / Brass Kettle".into()), Some("Copper Pan".into())]);
    // Two shared links ahead of the product's name, as Edit and Delete in the header and the card, named its Add
    // "Edit / Delete" with nothing of the product.
    eval_active(
        &h,
        "document.body.innerHTML = '<header><a href=\"#edit\">Edit</a><a href=\"#delete\">Delete</a></header><ul>\
         <li><div><a href=\"#a\">Edit</a></div><div><a href=\"#d\">Delete</a></div><div>Brass Kettle</div>\
         <button>Add</button></li><li><div>Copper Pan</div><button>Add</button></li></ul>'",
    )
    .await;
    let obs = observe_until(&h.page, "Add").await;
    let contexts: Vec<Option<String>> =
        obs.controls.iter().filter(|c| c.label == "Add").map(|c| c.context.clone()).collect();
    assert_eq!(contexts, vec![Some("Edit / Delete / Brass Kettle".into()), Some("Copper Pan".into())]);
    h.close().await;
}

/// A press the browser answered but the page never received (a tab in the background dropped them) is not a click that
/// executed: the step says it did not land, so the caller can press again without guessing.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_the_page_never_received_is_not_reported_as_executed() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let swallow = Arc::new(AtomicBool::new(false));
    let hook: Hook = {
        let swallow = swallow.clone();
        Arc::new(move |toward, mut value| {
            if toward == Toward::Browser
                && method(&value) == "Input.dispatchMouseEvent"
                && swallow.load(Ordering::SeqCst)
            {
                value["params"]["type"] = json!("mouseMoved");
            }
            Some((value, Duration::ZERO))
        })
    };
    let background = BrowserConnection { foreground: false, ..chrome_connection };
    let Some(h) = proxied(background, hook).await else { return };
    let page = "data:text/html,<body style='margin:0'><div style='height:3000px'></div>\
        <button onclick=\"window.clicks=(window.clicks||0)+1\">Reply</button><div style='height:2000px'></div>";
    h.page.navigate(page, None).await.expect("navigate");
    let observation = h.observe().await;
    let landed = act(&h.page, click(find(&observation, "Reply")), &observation).await;
    assert_eq!(landed.outcome, StepOutcome::Executed, "{landed:?}");
    assert_eq!(eval_active(&h, "window.clicks").await, json!(1));
    swallow.store(true, Ordering::SeqCst);
    let dropped = act(&h.page, click(find(&observation, "Reply")), &observation).await;
    assert_eq!(dropped.outcome, StepOutcome::Failed, "{dropped:?}");
    assert!(!dropped.page_changed);
    assert_eq!(eval_active(&h, "window.clicks").await, json!(1));
    h.close().await;
}

/// `Input.dispatchMouseEvent` is answered once the browser accepted the event, so a renderer that runs the press later
/// than the answer must not read as a click that never landed: the step waits for the page to receive it.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_the_page_receives_after_the_browser_answered_is_executed() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let late = Arc::new(AtomicBool::new(false));
    let hook: Hook = {
        let late = late.clone();
        Arc::new(move |toward, mut value| {
            if toward == Toward::Browser && method(&value) == "Input.dispatchMouseEvent" && late.load(Ordering::SeqCst)
            {
                value["early_ack"] = json!(true);
                return Some((value, Duration::from_millis(600)));
            }
            Some((value, Duration::ZERO))
        })
    };
    let Some(h) = proxied(chrome_connection, hook).await else { return };
    let page =
        "data:text/html,<body style='margin:0'><button onclick=\"window.clicks=(window.clicks||0)+1\">Reply</button>";
    h.page.navigate(page, None).await.expect("navigate");
    let observation = h.observe().await;
    late.store(true, Ordering::SeqCst);
    let landed = act(&h.page, click(find(&observation, "Reply")), &observation).await;
    assert_eq!(landed.outcome, StepOutcome::Executed, "{landed:?}");
    assert_eq!(eval_active(&h, "window.clicks").await, json!(1), "{landed:?}");
    h.close().await;
}

/// A page whose own window capture handler stops every mouse event still received the press: the checkbox is checked,
/// so the step is not failed and a retry does not undo it, whether or not an earlier press left the browser's user
/// activation set. A press that never reached the page is still failed on the same page.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_a_page_stops_at_the_window_is_not_reported_as_failed() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let swallow = Arc::new(AtomicBool::new(false));
    let hook: Hook = {
        let swallow = swallow.clone();
        Arc::new(move |toward, mut value| {
            if toward == Toward::Browser
                && method(&value) == "Input.dispatchMouseEvent"
                && swallow.load(Ordering::SeqCst)
            {
                value["params"]["type"] = json!("mouseMoved");
            }
            Some((value, Duration::ZERO))
        })
    };
    let Some(h) = proxied(chrome_connection, hook).await else { return };
    let page = "data:text/html,<body style='margin:0'><script>\
        for (const k of ['pointerdown','mousedown','mouseup','click']) \
        window.addEventListener(k, e => e.stopImmediatePropagation(), true)</script>\
        <label><input type=checkbox id=c>Agree</label>";
    h.page.navigate(page, None).await.expect("navigate");
    let observation = h.observe().await;
    let landed = act(&h.page, click(find(&observation, "Agree")), &observation).await;
    assert_eq!(landed.outcome, StepOutcome::Executed, "{landed:?}");
    assert_eq!(eval_active(&h, "document.getElementById('c').checked").await, json!(true));
    // A fresh document, so the checkbox is unchecked again.
    h.page.navigate(page, None).await.expect("navigate");
    let observation = h.observe().await;
    swallow.store(true, Ordering::SeqCst);
    let dropped = act(&h.page, click(find(&observation, "Agree")), &observation).await;
    assert_eq!(dropped.outcome, StepOutcome::Failed, "{dropped:?}");
    assert_eq!(eval_active(&h, "document.getElementById('c').checked").await, json!(false));
    h.close().await;
}

/// A press nothing was seen of is only a failed click when the page answered the read that says so: a page that
/// answers neither the wait nor the read at the deadline leaves the click unconfirmed, not pressed-and-dropped.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_whose_receipt_goes_unanswered_is_unconfirmed_not_failed() {
    let _turn = turn().await;
    let Some(chrome_connection) = chrome().cloned() else { return };
    let silent = Arc::new(AtomicBool::new(false));
    let hook: Hook = {
        let silent = silent.clone();
        Arc::new(move |toward, mut value| {
            if toward == Toward::Browser && silent.load(Ordering::SeqCst) {
                if method(&value) == "Input.dispatchMouseEvent" {
                    value["params"]["type"] = json!("mouseMoved");
                }
                if expression(&value) == "typeof window.__fastbrowse" {
                    return None;
                }
            }
            Some((value, Duration::ZERO))
        })
    };
    let Some(h) = proxied(chrome_connection, hook).await else { return };
    let page =
        "data:text/html,<body style='margin:0'><button onclick=\"window.clicks=(window.clicks||0)+1\">Reply</button>";
    h.page.navigate(page, None).await.expect("navigate");
    let observation = h.observe().await;
    silent.store(true, Ordering::SeqCst);
    let error = h.page.act(&click(find(&observation, "Reply")), &observation).await.expect_err("unconfirmed");
    assert!(matches!(&error, BrowserError::PageUnresponsive(_)), "{error:?}");
    h.close().await;
}

/// Chrome's refusal of `value`, a command's message or its reply, in place of either.
fn refused(value: &Value, code: i64, message: &str) -> Value {
    let mut failed = json!({"id": value["id"], "error": {"code": code, "message": message}});
    if let Some(session) = value.get("sessionId") {
        failed["sessionId"] = session.clone();
    }
    failed
}

/// A script cut off by a navigation has run, so sending it again acts a second time, in a document the action never
/// looked at. Only a script whose world was gone before it started is sent again.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_script_is_sent_again_only_when_its_world_was_gone_before_it_started() {
    const MARK: &str = "/* counted */ 7";
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let sends = Arc::new(AtomicUsize::new(0));
    let refusal = Arc::new(Mutex::new((0, "")));
    let (count, next) = (sends.clone(), refusal.clone());
    let hook: Hook = Arc::new(move |toward, value| {
        if toward == Toward::Browser && expression(&value) == MARK && count.fetch_add(1, Ordering::SeqCst) == 0 {
            let (code, message) = *next.lock().unwrap();
            return Some((refused(&value, code, message), Duration::ZERO));
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    for (code, message, again) in [
        (-32602, "uniqueContextId not found", true),
        (-32000, "Cannot find context with specified id", true),
        (-32000, "Execution context was destroyed.", false),
        (-32000, "Inspected target navigated or closed", false),
    ] {
        sends.store(0, Ordering::SeqCst);
        *refusal.lock().unwrap() = (code, message);
        let params = json!({"expression": MARK, "returnByValue": true});
        let out = h.session.evaluate_read(&active(&h), params).await;
        assert_eq!(sends.load(Ordering::SeqCst), if again { 2 } else { 1 }, "{message}");
        match out {
            Ok(value) => assert!(again && value["result"]["value"] == 7, "{message}: {value}"),
            Err(error) => assert!(!again && error.is_context_lost(), "{message}: {error:?}"),
        }
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_script_its_navigation_cuts_off_runs_once() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    let script = "(async () => { sessionStorage.runs = Number(sessionStorage.runs ?? 0) + 1; \
                  if (!location.search) location.href = '/icons.html?next'; \
                  await new Promise(resolve => setTimeout(resolve, 3000)); })()";
    let params = json!({"expression": script, "returnByValue": true, "awaitPromise": true});
    let out = h.session.evaluate_read(&active(&h), params).await;
    wait_until(|| async { eval_active(&h, "location.search").await == "?next" }).await;
    assert_eq!(eval_active(&h, "sessionStorage.runs").await, "1", "{out:?}");
    assert!(out.is_err_and(|error| error.is_context_lost()));
    h.close().await;
}

/// The same through an action: choosing in a list that allows several toggles the option, so a second run of the script
/// undid the choice the first had made.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_select_whose_reply_is_lost_chooses_once() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let chosen = Arc::new(Mutex::new(Vec::<i64>::new()));
    let ids = chosen.clone();
    let hook: Hook = Arc::new(move |toward, value| {
        let id = value["id"].as_i64();
        if toward == Toward::Browser && expression(&value).contains("e.tagName !== 'SELECT'") {
            ids.lock().unwrap().extend(id);
        }
        if toward == Toward::Client && id.is_some_and(|id| ids.lock().unwrap().first() == Some(&id)) {
            return Some((refused(&value, -32000, "Execution context was destroyed."), Duration::ZERO));
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h,
        "document.body.innerHTML = '<select multiple size=3 aria-label=Categories><option>Bags<option>Quests</select>'; \
         window.changes = 0; document.querySelector('select').addEventListener('change', () => window.changes++); 0",
    )
    .await;
    let observation = h.observe().await;
    let target = find(&observation, "Categories");
    let action =
        Action { target_id: Some(target.id.clone()), text: Some("Quests".into()), ..Action::new(Operation::Select) };
    let result = act(&h.page, action, &observation).await;
    let state = eval_active(&h, "`${window.changes} ${document.querySelector('select').value}`").await;
    assert_eq!(state, "1 Quests", "{result:?}");
    assert_eq!(chosen.lock().unwrap().len(), 1);
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert!(result.detail.as_deref().is_some_and(|detail| detail.contains("not known")), "{result:?}");
    h.close().await;
}

/// A navigation can take the document at any script an action runs, and as an error any of them ended the whole run.
/// Each script of a click, a fill, a scroll and a key press is refused in turn here, and each time the step says what
/// is known: nothing was sent, the field was pressed and nothing typed, or the action was sent.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_navigation_at_any_script_of_an_action_is_a_step_result() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    // Which script to refuse, counting down to 0, and the presses and the other inputs Chrome was sent meanwhile.
    let refuse = Arc::new(AtomicUsize::new(0));
    let (pressed, sent) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (countdown, presses, inputs) = (refuse.clone(), pressed.clone(), sent.clone());
    let hook: Hook = Arc::new(move |toward, value| {
        if toward == Toward::Browser {
            match method(&value) {
                // The read that asks whether a renderer is alive follows a press only when the page's report of it is
                // late, so counted, a loaded machine shifted every later script by one and the sweep skipped the fill's
                // check after its insert.
                "Runtime.evaluate" if expression(&value) == "typeof window.__fastbrowse" => {}
                "Runtime.evaluate" => {
                    let left = countdown.load(Ordering::SeqCst);
                    countdown.store(left.saturating_sub(1), Ordering::SeqCst);
                    if left == 1 {
                        return Some((refused(&value, -32000, "Inspected target navigated or closed"), Duration::ZERO));
                    }
                }
                "Input.dispatchMouseEvent" if value["params"]["type"] == "mousePressed" => {
                    presses.fetch_add(1, Ordering::SeqCst);
                }
                "Input.dispatchMouseEvent" if value["params"]["type"] != "mouseWheel" => {}
                name if name.starts_with("Input.") => {
                    inputs.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    let mut seen = BTreeSet::new();
    for operation in [Operation::Click, Operation::Fill, Operation::Scroll, Operation::Press] {
        for nth in 1.. {
            assert!(nth < 60, "{operation:?} never ran out of scripts to refuse");
            h.goto("/icons.html").await;
            eval_active(
                &h,
                "document.body.innerHTML = '<button>Go</button><input aria-label=Name><div style=\"height:3000px\">'; 0",
            )
            .await;
            let observation = h.observe().await;
            let action = match operation {
                Operation::Click => click(find(&observation, "Go")),
                Operation::Fill => fill(find(&observation, "Name"), "Ada"),
                Operation::Scroll => Action::new(operation),
                _ => Action { text: Some("Tab".into()), ..Action::new(operation) },
            };
            pressed.store(0, Ordering::SeqCst);
            sent.store(0, Ordering::SeqCst);
            refuse.store(nth, Ordering::SeqCst);
            let result = h.page.act(&action, &observation).await;
            let unreached = refuse.swap(0, Ordering::SeqCst) > 0;
            let result = result.unwrap_or_else(|error| panic!("{operation:?}, script {nth}: {error:?}"));
            let told = format!("{operation:?}, script {nth}: {result:?}");
            let (pressed, sent) = (pressed.load(Ordering::SeqCst), sent.load(Ordering::SeqCst));
            let unknown = result.detail.as_deref().is_some_and(|detail| detail.contains("not known"));
            match result.outcome {
                StepOutcome::Stale => {
                    assert_eq!((pressed, sent, result.page_changed), (0, 0, false), "{told}");
                    seen.insert(format!("{operation:?} stale"));
                }
                StepOutcome::Failed => {
                    assert_eq!((operation, pressed, sent), (Operation::Fill, 1, 0), "{told}");
                    seen.insert("fill pressed".into());
                }
                StepOutcome::Executed => {
                    if operation == Operation::Fill {
                        assert_eq!(sent, 1, "{told}");
                    }
                    assert!(!unknown || result.landed.is_none(), "{told}");
                    if unknown {
                        seen.insert(format!("{operation:?} unknown"));
                    }
                }
                _ => panic!("{told}"),
            }
            if unreached {
                assert!(result.outcome == StepOutcome::Executed && !unknown, "{told}");
                break;
            }
        }
    }
    for kind in ["Click stale", "Fill stale", "Scroll stale", "Press stale", "fill pressed", "Fill unknown"] {
        assert!(seen.contains(kind), "{kind} was never reached: {seen:?}");
    }
    h.close().await;
}

fn enter(control: &Control) -> Action {
    Action { target_id: Some(control.id.clone()), ..Action::new(Operation::Enter) }
}

/// A frame in a process of its own can be taken off the page while the driver chooses. Chrome then refuses the frame's
/// session, not its document, and as an error that ended the run.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_removed_before_an_action_leaves_the_step_stale() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    for (operation, action) in [("click", click as fn(&Control) -> Action), ("enter", enter)] {
        h.goto("/").await;
        let observation = observe_until(&h.page, "Frame button").await;
        eval_active(&h, "document.querySelector('iframe').remove(); 0").await;
        wait_until(|| async { h.session.frame_sessions().is_empty() }).await;
        let action = action(find(&observation, "Frame button"));
        let result = h.page.act(&action, &observation).await.expect("a step result");
        assert_eq!(result.outcome, StepOutcome::Stale, "{operation}: {result:?}");
        assert_eq!(result.failure, Some(StepFailure::TargetGone), "{operation}: {result:?}");
        assert!(!result.page_changed, "{operation}: {result:?}");
    }
    h.close().await;
}

/// A key press can close the frame it was made in, which takes the session its release is sent to. The press was sent,
/// so the step says so. The tab's own session refused is the tab gone, which stays an error.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_frame_that_an_enter_closes_is_an_action_sent() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    // The release reaches Chrome once the frame has gone, or is refused as a lost tab's is.
    let refuse = Arc::new(AtomicBool::new(false));
    let refusing = refuse.clone();
    let hook: Hook = Arc::new(move |toward, value| {
        let release = method(&value) == "Input.dispatchKeyEvent" && value["params"]["type"] == "keyUp";
        if toward != Toward::Browser || !release {
            return Some((value, Duration::ZERO));
        }
        if refusing.load(Ordering::SeqCst) {
            return Some((refused(&value, -32001, "Session with given id not found."), Duration::ZERO));
        }
        Some((value, Duration::from_secs(1)))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    let observation = observe_until(&h.page, "Frame field").await;
    eval_active(&h, "addEventListener('message', () => document.querySelector('iframe').remove()); 0").await;
    let (_, frame) = h.session.frame_sessions().into_iter().next().expect("frame session");
    eval_value(&h.session, &frame, "addEventListener('keydown', () => parent.postMessage('close', '*')); 0").await;
    let result = h.page.act(&enter(find(&observation, "Frame field")), &observation).await.expect("a step result");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert!(result.detail.as_deref().is_some_and(|detail| detail.contains("not known")), "{result:?}");
    let after = h.observe().await;
    assert!(after.controls.iter().all(|control| control.label != "Frame field"));

    refuse.store(true, Ordering::SeqCst);
    let error = h.page.act(&enter(find(&after, "Open popup")), &after).await.expect_err("the tab is gone");
    assert_eq!(error.to_string(), "Input.dispatchKeyEvent failed (CDP -32001)");
    h.close().await;
}

/// A navigation that commits just before or just after a fill's typing: the next script runs in the next document, which
/// has its own field focused. Text meant for the first field was typed there, and the check after a fill took the next
/// document's silence for a field that did not keep its text.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_whose_document_is_replaced_types_nowhere_else_and_claims_nothing() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    // The script that starts the watch for the typing, or the one that reads what it saw, reaches Chrome late, as on a
    // slow connection, and the navigation is made meanwhile.
    let hold = Arc::new(Mutex::new(""));
    let (held, reached) = (hold.clone(), Arc::new(AtomicBool::new(false)));
    let late = reached.clone();
    let hook: Hook = Arc::new(move |toward, value| {
        let script = *held.lock().unwrap();
        if toward == Toward::Browser && !script.is_empty() && expression(&value).contains(script) {
            late.store(true, Ordering::SeqCst);
            return Some((value, Duration::from_secs(2)));
        }
        Some((value, Duration::ZERO))
    });
    let Some(h) = proxied(connection, hook).await else { return };
    for (script, outcome, detail) in [
        ("reg.insertWatch = {seen", StepOutcome::Failed, "nothing was typed"),
        ("'insertWatch' in", StepOutcome::Executed, "not known"),
    ] {
        *hold.lock().unwrap() = "";
        h.goto("/icons.html").await;
        eval_active(&h, "document.body.innerHTML = '<input aria-label=Name>'; 0").await;
        let observation = h.observe().await;
        let action = fill(find(&observation, "Name"), "Ada");
        reached.store(false, Ordering::SeqCst);
        *hold.lock().unwrap() = script;
        let (result, ()) = tokio::join!(act(&h.page, action, &observation), async {
            wait_until(|| async { reached.load(Ordering::SeqCst) }).await;
            let next = "location.href = URL.createObjectURL(new Blob(['<input autofocus aria-label=Next>'], \
                        {type: 'text/html'})); 0";
            eval_active(&h, next).await;
        });
        assert_eq!(result.outcome, outcome, "{script}: {result:?}");
        assert!(result.detail.as_deref().is_some_and(|told| told.contains(detail)), "{script}: {result:?}");
        assert_eq!(result.landed, None, "{script}: {result:?}");
        assert!(result.page_changed, "{script}: {result:?}");
        let next = eval_active(&h, "document.querySelector('[aria-label=Next]')?.value").await;
        assert_eq!(next, "", "{script}: the next document's field was typed in");
    }
    h.close().await;
}

/// A design system's submit button tells its type and its form only through its class, so a form it sends to a new tab
/// was not known to open one, and the step ended before the tab was announced.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_custom_elements_submit_to_a_new_tab_is_followed() {
    let _turn = turn().await;
    let Some(connection) = chrome().cloned() else { return };
    let (late, quiet) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (announce, held) = (announce_late(late.clone(), quiet.clone(), 2.5), late.clone());
    // Chrome attaches to a form's tab on its own, which tells of it as soon as the announcement would.
    let hook: Hook = Arc::new(move |toward, value| {
        if toward == Toward::Client && held.load(Ordering::SeqCst) && method(&value) == "Target.attachedToTarget" {
            return Some((value, Duration::from_secs_f64(2.5)));
        }
        announce(toward, value)
    });
    let Some(h) = proxied(connection, hook).await else { return };
    h.goto("/").await;
    eval_active(
        &h,
        "customElements.define('x-submit', class extends HTMLElement { \
           static formAssociated = true; \
           constructor() { super(); this.internals = this.attachInternals(); \
             this.addEventListener('click', () => this.form.requestSubmit()); } \
           get type() { return 'submit'; } \
           get form() { return this.internals.form; } }); \
         document.body.innerHTML = '<form action=\"/popup.html\" target=\"_blank\">\
           <x-submit role=button tabindex=0>Print ticket</x-submit></form>'; 0",
    )
    .await;
    let obs = h.observe().await;
    late.store(true, Ordering::SeqCst);
    quiet.store(true, Ordering::SeqCst);
    let result = act(&h.page, click(find(&obs, "Print ticket")), &obs).await;
    assert_eq!(result.detail.as_deref(), Some("opened a new tab, now active"), "{result:?}");
    h.close().await;
}

/// A custom search field is one by its class's type, so the list it opened over the next control was not known for
/// suggestions to leave behind, and the click on that control was refused as covered.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_custom_search_fields_suggestions_are_left_behind() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/").await;
    eval_active(
        &h,
        "customElements.define('x-search', class extends HTMLElement { \
           constructor() { super(); this.attachShadow({mode: 'closed', delegatesFocus: true}).innerHTML = '<input>'; } \
           get type() { return 'search'; } }); \
         document.body.innerHTML = '<x-search role=textbox aria-label=Find style=\"position:absolute;left:0;top:0\">\
           </x-search><button style=\"position:absolute;left:0;top:80px\">Next</button>\
           <div id=list style=\"display:none;position:absolute;left:0;top:40px;width:400px;height:200px;background:#eee\">\
           Suggestions</div>'; \
         const field = document.querySelector('x-search'), list = document.querySelector('#list'); \
         field.addEventListener('blur', () => list.style.display = 'none'); \
         field.focus(); 0",
    )
    .await;
    let obs = h.observe().await;
    eval_active(&h, "document.querySelector('#list').style.display = 'block'").await;
    let result = act(&h.page, click(find(&obs, "Next")), &obs).await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    h.close().await;
}
