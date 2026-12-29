//! What tests/browser/conftest.py provides, for the Rust suites: a real headless Chrome shared by a test binary, the
//! fixture sites served on two hosts (the main site on 127.0.0.1, its iframe on localhost, so Chrome puts the frame
//! in a process of its own), an in-memory artifact sink, and a session and page per test.
//!
//! Without Chrome every browser test returns early, as Python's skip does, after saying so on stderr.

#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use data_encoding::HEXLOWER;
use fastbrowse_browser::adapters::local_chrome::{LocalChromeProcess, find_chrome};
use fastbrowse_browser::error::BrowserError;
use fastbrowse_browser::page::CdpPage;
use fastbrowse_browser::session::{BrowserSession, SessionOptions};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{Artifact, ArtifactKind, ArtifactSink, BrowserConnection, LocalChrome};
use fastbrowse_core::page::{Control, Observation};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

pub fn sites_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/browser/sites")
}

/// Test double for `ArtifactSink`: keeps every artifact in memory for assertions.
#[derive(Default)]
pub struct RecordingArtifactSink {
    pub artifacts: Mutex<Vec<Artifact>>,
}

impl ArtifactSink for RecordingArtifactSink {
    fn put<'a>(
        &'a self,
        kind: ArtifactKind,
        name: &'a str,
        mime_type: &'a str,
        content: &'a [u8],
    ) -> BoxFuture<'a, std::io::Result<Artifact>> {
        Box::pin(async move {
            let digest = ring::digest::digest(&ring::digest::SHA256, content);
            let artifact = Artifact {
                kind,
                name: name.to_owned(),
                mime_type: mime_type.to_owned(),
                size_bytes: content.len() as i64,
                sha256: HEXLOWER.encode(digest.as_ref()),
                uri: format!("memory://{name}"),
            };
            self.artifacts.lock().unwrap().push(artifact.clone());
            Ok(artifact)
        })
    }
}

pub struct Sites {
    pub main: String,
    pub iframe: String,
    /// Bodies the fixture pages POSTed, oldest first.
    pub posted: Arc<Mutex<Vec<String>>>,
}

fn respond(stream: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &[u8]) {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        404 => "Not Found",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn serve_one(mut stream: TcpStream, directory: &Path, iframe_origin: Option<&str>, posted: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_lowercase(), value.trim().to_owned());
        }
    }
    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/").to_owned());
    if method == "POST" {
        // What a page sent is the one view of it a test has when the browser belongs to another process.
        let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0; length];
        let _ = reader.read_exact(&mut body);
        posted.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
        respond(&mut stream, 204, &[], b"");
        return;
    }
    let html = ("Content-Type", "text/html".to_owned());
    if let Some(query) = path.strip_prefix("/slow?ms=") {
        // A response that takes as long as asked, for a page that answers an action over fetch.
        thread::sleep(std::time::Duration::from_millis(query.parse().unwrap_or(0)));
        let body = b"{}";
        respond(
            &mut stream,
            200,
            &[("Content-Type", "application/json".to_owned()), ("Content-Length", "2".into())],
            body,
        );
        return;
    }
    if let Some(query) = path.strip_prefix("/slow-page?ms=") {
        // A page whose parse waits on a slow script in its head, as a site behind a slow proxy does.
        let body = format!("<html><head><script src=\"/slow?ms={query}\"></script></head><body>Loaded</body></html>");
        respond(&mut stream, 200, &[html, ("Content-Length", body.len().to_string())], body.as_bytes());
        return;
    }
    if let Some(query) = path.strip_prefix("/slow-frame?ms=") {
        // A frame's document whose parse waits on a slow script, so it has its control only after its parent settled.
        let head = format!("<head><script src=\"/slow?ms={query}\"></script></head>");
        let body = format!("<html>{head}<body><button>Late frame button</button></body></html>");
        respond(&mut stream, 200, &[html, ("Content-Length", body.len().to_string())], body.as_bytes());
        return;
    }
    if let Some(status) = path.strip_prefix("/http-error/") {
        let body = b"<html><body>Sorry</body></html>";
        respond(&mut stream, status.parse().unwrap_or(500), &[html, ("Content-Length", body.len().to_string())], body);
        return;
    }
    if path.starts_with("/report.csv") || path == "/export-report" {
        let mut body = b"name,total\nReport,139.79\n".to_vec();
        if path != "/report.csv?short" && path != "/report.csv?partial" {
            body.extend(b"item,1\n".repeat(10000));
        }
        let mut headers = vec![];
        if path == "/report.csv?partial" {
            headers.push(("Content-Range", format!("bytes 0-{}/1000", body.len() - 1)));
        }
        let mime = if path == "/export-report" { "text/plain" } else { "text/csv; charset=utf-8" };
        headers.push(("Content-Type", mime.to_owned()));
        if path == "/export-report" {
            headers.push(("Content-Disposition", "attachment; filename=\"report.CSV\"".to_owned()));
        }
        headers.push(("Content-Length", body.len().to_string()));
        respond(&mut stream, if path == "/report.csv?partial" { 206 } else { 200 }, &headers, &body);
        return;
    }
    if path == "/report.zip" {
        // A ZIP holding a CSV, as sec.gov offers its market data (#1311).
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("orders.csv", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"name,total\nReport,139.79\nKettle,34.50\nLamp,12\n").unwrap();
        let body = zip.finish().unwrap().into_inner();
        let headers = [("Content-Type", "application/zip".to_owned()), ("Content-Length", body.len().to_string())];
        respond(&mut stream, 200, &headers, &body);
        return;
    }
    if let Some(name) = path.strip_prefix("/package.json") {
        // A package index's JSON, served as JSON: Chrome shows it in its JSON viewer. `?broken` serves text that is
        // not all JSON under the same type.
        let body: &[u8] = if name == "?broken" {
            br#"{"info":{"name":"httpx"}"#
        } else {
            br#"{"info":{"name":"httpx","version":"0.28.1"},"urls":[{"filename":"httpx-0.28.1.tar.gz"}]}"#
        };
        let headers = [("Content-Type", "application/json".to_owned()), ("Content-Length", body.len().to_string())];
        respond(&mut stream, 200, &headers, body);
        return;
    }
    if path == "/map.pdf" || path == "/map.pdf?attachment" || path == "/map.pdf?inline" {
        // Served inline, as a site links a PDF: Chrome shows it in its viewer instead of downloading it, with or
        // without a filename. As an attachment it is a download like any file.
        let body = include_bytes!("../fixtures/wind.pdf");
        let mut headers =
            vec![("Content-Type", "application/pdf".to_owned()), ("Content-Length", body.len().to_string())];
        if path.ends_with("?attachment") {
            headers.push(("Content-Disposition", "attachment; filename=\"map.pdf\"".to_owned()));
        }
        if path.ends_with("?inline") {
            headers.push(("Content-Disposition", "inline; filename=\"map.pdf\"".to_owned()));
        }
        respond(&mut stream, 200, &headers, body);
        return;
    }
    if path == "/moved-download" {
        respond(&mut stream, 302, &[("Location", "/files/moved.zip".to_owned())], b"");
        return;
    }
    if path.starts_with("/files/") {
        // A file whose server is slow to answer, as a loaded machine or a far host is: `?after=` holds the headers.
        if let Some((_, after)) = path.split_once("?after=") {
            thread::sleep(std::time::Duration::from_millis(after.parse().unwrap_or(0)));
        }
        let body = b"PK fixture release archive";
        let headers = [("Content-Type", "application/zip".to_owned()), ("Content-Length", body.len().to_string())];
        respond(&mut stream, 200, &headers, body);
        return;
    }
    if path == "/download" {
        let body = b"fastbrowse fixture attachment bytes for download checksum test";
        let headers = [
            ("Content-Type", "application/octet-stream".to_owned()),
            ("Content-Disposition", "attachment; filename=\"spike.bin\"".to_owned()),
            ("Content-Length", body.len().to_string()),
        ];
        respond(&mut stream, 200, &headers, body);
        return;
    }
    let file = path.split('?').next().unwrap_or("/");
    if let Some(origin) = iframe_origin
        && (file == "/" || file.ends_with(".html"))
    {
        let name = if file == "/" { "index.html" } else { file.trim_start_matches('/') };
        let Ok(content) = std::fs::read_to_string(directory.join(name)) else {
            respond(&mut stream, 404, &[], b"");
            return;
        };
        let body = content.replace("__IFRAME_ORIGIN__", origin).into_bytes();
        respond(&mut stream, 200, &[html, ("Content-Length", body.len().to_string())], &body);
        return;
    }
    let target = directory.join(file.trim_start_matches('/'));
    match std::fs::read(&target) {
        Ok(body) if target.is_file() => {
            respond(&mut stream, 200, &[html, ("Content-Length", body.len().to_string())], &body);
        }
        _ => respond(&mut stream, 404, &[], b""),
    }
}

/// Serve `directory` as conftest's `_handler_for` does, on 127.0.0.1, returning the port.
pub fn serve(directory: PathBuf, iframe_origin: Option<String>, posted: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (directory, origin, posted) = (directory.clone(), iframe_origin.clone(), posted.clone());
            thread::spawn(move || serve_one(stream, &directory, origin.as_deref(), &posted));
        }
    });
    port
}

pub fn sites() -> &'static Sites {
    static SITES: OnceLock<Sites> = OnceLock::new();
    SITES.get_or_init(|| {
        let posted = Arc::new(Mutex::new(vec![]));
        let iframe = format!("http://localhost:{}", serve(sites_dir().join("iframe"), None, posted.clone()));
        let main =
            format!("http://127.0.0.1:{}", serve(sites_dir().join("main"), Some(iframe.clone()), posted.clone()));
        Sites { main, iframe, posted }
    })
}

/// The shared headless Chrome's connection, or None (with a note) when Chrome is not installed.
pub fn chrome() -> Option<&'static BrowserConnection> {
    static CHROME: OnceLock<Option<BrowserConnection>> = OnceLock::new();
    CHROME
        .get_or_init(|| {
            if find_chrome(None).is_none() {
                eprintln!("Chrome is not installed; skipping browser tests");
                return None;
            }
            // Launched on a thread and runtime of its own, since each test's runtime ends with the test.
            let launched = thread::spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
                let (process, connection) =
                    runtime.block_on(LocalChromeProcess::launch(&LocalChrome::default())).expect("Chrome launches");
                watch_for_exit(process.pid());
                // The handle is kept for the binary's life: dropping it would end Chrome under the next test.
                std::mem::forget(process);
                connection
            });
            Some(launched.join().expect("launch thread"))
        })
        .as_ref()
}

/// A test binary has no teardown for statics, so a watcher ends Chrome when the binary exits.
fn watch_for_exit(chrome: Option<u32>) {
    let Some(chrome) = chrome else { return };
    let me = std::process::id();
    let script = format!("while kill -0 {me} 2>/dev/null; do sleep 0.5; done; kill {chrome} 2>/dev/null");
    let _ = Command::new("sh").args(["-c", &script]).stdin(Stdio::null()).stdout(Stdio::null()).spawn();
}

/// `find`: the first control whose label contains `label`.
pub fn find<'a>(observation: &'a Observation, label: &str) -> &'a Control {
    observation.controls.iter().find(|c| c.label.contains(label)).unwrap_or_else(|| {
        panic!(
            "no control labelled like {label:?} in {:?}",
            observation.controls.iter().map(|c| &c.label).collect::<Vec<_>>()
        )
    })
}

/// `wait_until`: poll `predicate` every 50ms until it holds, failing after `timeout_seconds`.
///
/// A failure names the caller's line, since a test that waits more than once must say which wait ran out. The outer
/// function is not async because `#[track_caller]` does not reach into an async body.
#[track_caller]
pub fn wait_until<F, Fut>(mut predicate: F, timeout_seconds: f64) -> impl Future<Output = ()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let caller = std::panic::Location::caller();
    async move {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_seconds);
        while Instant::now() < deadline {
            if predicate().await {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("condition was not met in {timeout_seconds}s, waited for at {caller}");
    }
}

/// `observe_until`: observe until a control is actually there, since an attached frame session predates its document.
/// A failure names the caller's line and the controls the last observation held.
#[track_caller]
pub fn observe_until<'a>(page: &'a CdpPage, label: &'a str) -> impl Future<Output = Observation> + 'a {
    let caller = std::panic::Location::caller();
    async move {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let observation = page.observe().await.expect("observe");
            if observation.controls.iter().any(|c| c.label.contains(label)) {
                return observation;
            }
            if Instant::now() >= deadline {
                let seen: Vec<&str> = observation.controls.iter().map(|c| c.label.as_str()).collect();
                panic!("no control labelled {label:?} in 5s, waited for at {caller}; the page showed {seen:?}");
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
}

/// `eval_value`, keeping the failure: a read that straddles a navigation can fail.
pub async fn try_eval(session: &BrowserSession, session_id: &str, expression: &str) -> Result<Value, BrowserError> {
    let mut out = session
        .send("Runtime.evaluate", json!({"expression": expression, "returnByValue": true}), Some(session_id))
        .await?;
    Ok(out["result"]["value"].take())
}

/// `eval_value`: `Runtime.evaluate` by value in `session_id`, outside the page's own evaluate; null when the
/// expression threw or returned nothing.
pub async fn eval_value(session: &BrowserSession, session_id: &str, expression: &str) -> Value {
    try_eval(session, session_id, expression).await.expect("Runtime.evaluate")
}

/// `Runtime.evaluate` by value in the active tab's read world, where snapshot.js and its registry live; null when the
/// expression threw or returned nothing.
pub async fn eval_read(session: &BrowserSession, expression: &str) -> Value {
    eval_read_in(session, &session.active_session_id().expect("active session"), expression).await
}

/// [`eval_read`] in a given session, such as a cross-origin frame's.
pub async fn eval_read_in(session: &BrowserSession, session_id: &str, expression: &str) -> Value {
    let mut out = session
        .evaluate_read(session_id, json!({"expression": expression, "returnByValue": true}))
        .await
        .expect("Runtime.evaluate");
    out["result"]["value"].take()
}

/// `eval_value` in the active tab, the session nearly every test evaluates in.
pub async fn eval_active(session: &BrowserSession, expression: &str) -> Value {
    eval_value(session, &session.active_session_id().expect("active session"), expression).await
}

/// A string as a JS literal, for splicing into a script.
pub fn js(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

pub struct Harness {
    pub session: BrowserSession,
    pub page: CdpPage,
    pub sink: Arc<RecordingArtifactSink>,
    _turn: Turn,
}

/// One browser test at a time per binary, as pytest runs them: a tab behind another is throttled, so parallel tests
/// measured settles and scroll waits that no run sees, and Chrome refuses a burst of DevTools handshakes. With even
/// two tabs at work a menu shown on the next animation frame was read before it drew and a plain click outlasted its
/// two-second bound, and a second scoped session on the browser resumes this one's paused popups. A test takes the
/// turn itself to hold it across sessions, or for sessions it opens by hand. A test that opens a second session
/// already holds the turn, so the turn is counted per test thread rather than taken twice.
pub struct Turn(Option<tokio::sync::OwnedSemaphorePermit>);

thread_local! {
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Wait for this test's turn on the shared Chrome; held until the returned value drops.
pub async fn turn() -> Turn {
    static TURNS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let held = HELD.with(|held| held.replace(held.get() + 1));
    if held > 0 {
        return Turn(None);
    }
    let turns = TURNS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1))).clone();
    Turn(Some(turns.acquire_owned().await.expect("turns are never closed")))
}

impl Drop for Turn {
    fn drop(&mut self) {
        HELD.with(|held| held.set(held.get().saturating_sub(1)));
    }
}

impl Harness {
    pub async fn close(self) {
        let _ = self.session.close().await;
    }

    /// `work` on this harness, then close it whether `work` returned or panicked, so a failed assertion leaves no session
    /// open for the next test on the shared Chrome. The panic is raised again after the close.
    pub async fn closing<T>(&self, work: impl Future<Output = T>) -> T {
        use futures_util::FutureExt;
        let outcome = std::panic::AssertUnwindSafe(work).catch_unwind().await;
        let _ = self.session.close().await;
        outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    pub async fn goto(&self, path: &str) {
        self.page.navigate(&format!("{}{path}", sites().main), None).await.expect("navigate");
    }

    pub async fn observe(&self) -> Observation {
        self.page.observe().await.expect("observe")
    }
}

/// A session and page on the shared Chrome, with `config` and `options`; None without Chrome.
pub async fn harness_with(config: Config, options: SessionOptions) -> Option<Harness> {
    harness_on(chrome()?.clone(), config, options).await
}

pub async fn harness_on(connection: BrowserConnection, config: Config, options: SessionOptions) -> Option<Harness> {
    let turn = turn().await;
    let sink = Arc::new(RecordingArtifactSink::default());
    let session = BrowserSession::new(connection, sink.clone(), options);
    session.open().await.expect("session opens");
    let page = CdpPage::new(session.clone(), config);
    Some(Harness { session, page, sink, _turn: turn })
}

/// conftest's `page` fixture: a fresh session with the default config.
pub async fn harness() -> Option<Harness> {
    harness_with(Config::default(), SessionOptions::default()).await
}

/// The control whose label is `label`, as tests look one up.
pub fn control<'a>(observation: &'a Observation, label: &str) -> &'a fastbrowse_core::page::Control {
    observation.controls.iter().find(|c| c.label == label).unwrap_or_else(|| {
        panic!(
            "no control labelled {label:?} in {:?}",
            observation.controls.iter().map(|c| &c.label).collect::<Vec<_>>()
        )
    })
}
