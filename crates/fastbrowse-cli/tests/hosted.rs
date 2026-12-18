//! `fastbrowse --hosted` against a stand-in for the hosted API: what it submits, what it prints, and that a run left
//! behind by an interrupt is cancelled on the service.

mod common;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Recorder, model_settings, result};
use fastbrowse_cli::cli::{self, Build, Context, Streams};
use fastbrowse_core::models::Status;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// One request the stand-in API received.
#[derive(Clone, Debug)]
struct Seen {
    line: String,
    authorization: String,
    body: Value,
}

/// The hosted API: `POST /v1/runs` accepts a run that is running with one step, and each read after that shows it
/// finished as `finish` says, or still running when `finish` is None.
async fn api(finish: Option<Value>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    api_accepting_after(Duration::ZERO, finish).await
}

/// As [`api`], answering `POST /v1/runs` only `accepts` after it arrived.
async fn api_accepting_after(accepts: Duration, finish: Option<Value>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let log = log.clone();
            let finish = finish.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let (head, body) = loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let head = text[..end].to_owned();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase().strip_prefix("content-length:").map(str::to_owned)
                            })
                            .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                        if raw.len() >= end + 4 + length {
                            break (head, raw[end + 4..end + 4 + length].to_vec());
                        }
                    }
                };
                let line = head.lines().next().unwrap_or_default().to_owned();
                let authorization = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase().starts_with("authorization:").then(|| line[14..].trim().to_owned())
                    })
                    .unwrap_or_default();
                log.lock().unwrap().push(Seen {
                    line: line.clone(),
                    authorization,
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                });
                let step =
                    |index: i64| json!({"index": index, "operation": "click", "target": "Search", "outcome": "ok"});
                let running = json!({"id": "run_1", "state": "running", "steps": [step(1)], "live_url": null});
                let reply = if line.starts_with("POST /v1/runs/run_1/cancel") {
                    json!({"id": "run_1", "state": "canceled", "canceled": true, "message": "canceled"})
                } else if line.starts_with("POST /v1/runs") || finish.is_none() {
                    running
                } else {
                    let mut done = finish.clone().unwrap_or_default();
                    done["id"] = "run_1".into();
                    done["steps"] = json!([step(1), step(2)]);
                    done
                };
                if line.starts_with("POST /v1/runs HTTP") {
                    tokio::time::sleep(accepts).await;
                }
                let text = reply.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

struct Ran {
    out: String,
    err: String,
    code: i32,
    local_runs: usize,
}

fn context(environ: &[(&str, &str)], recorder: &Recorder) -> (Context, Buffer, Buffer) {
    let (out, err) = (Buffer::default(), Buffer::default());
    let settings = model_settings();
    let context = Context {
        runner: recorder.runner(),
        settings: Arc::new(move || Ok(settings.clone())),
        environ: environ.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>(),
        streams: Streams { out: Arc::new(Mutex::new(out.clone())), err: Arc::new(Mutex::new(err.clone())) },
        build: Build::default(),
        kept_at: Default::default(),
        holds: Default::default(),
    };
    (context, out, err)
}

async fn cli(argv: &[&str], environ: &[(&str, &str)]) -> Ran {
    let recorder = Recorder { result: Some(result(Status::Complete)), ..Recorder::default() };
    let (context, out, err) = context(environ, &recorder);
    let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
    let code = cli::main(&argv, &context).await;
    Ran { out: out.text(), err: err.text(), code, local_runs: recorder.calls().len() }
}

#[tokio::test]
async fn a_hosted_run_is_submitted_to_the_api_and_its_result_printed() {
    let finish = json!({"state": "succeeded", "status": "complete", "answer": "httpx 0.28.1", "usage": {"charged_micros": 12300}});
    let (base, seen) = api(Some(finish)).await;
    let environ = [("FASTBROWSE_API_KEY", "fbh_test_1"), ("FASTBROWSE_BASE_URL", base.as_str()), ("PW", "hunter2")];
    let argv = [
        "What is the latest httpx?",
        "--hosted",
        "--start",
        "https://pypi.org/",
        "--secret",
        "pw=PW",
        "--max-steps",
        "5",
        "--input",
        "q=httpx",
        "--authorize",
    ];
    let ran = cli(&argv, &environ).await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(ran.local_runs, 0, "a hosted run starts nothing on this machine");
    assert_eq!(ran.out, "complete ($0.0123, 2 steps)\nhttpx 0.28.1\n");
    assert!(ran.err.contains("  hosted run: run_1\n"), "{}", ran.err);
    assert!(ran.err.contains("   1 click Search -> ok\n   2 click Search -> ok\n"), "{}", ran.err);
    let submitted = seen.lock().unwrap()[0].clone();
    assert_eq!(submitted.line, "POST /v1/runs HTTP/1.1");
    assert_eq!(submitted.authorization, "Bearer fbh_test_1");
    assert_eq!(
        submitted.body,
        json!({
            "task": "What is the latest httpx?",
            "authorize": true,
            "start": "https://pypi.org/",
            "limits": {"max_steps": 5},
            "secrets": [{"name": "pw", "value": "hunter2", "origins": ["https://pypi.org"]}],
            "inputs": {"q": "httpx"},
        })
    );
}

/// Only `complete` exits 0: the service's status sets the exit code, and `--json` prints the run as the API gave it.
#[tokio::test]
async fn a_hosted_run_that_stopped_short_exits_with_its_status() {
    let finish = json!({"state": "succeeded", "status": "needs_login", "error": "Sign-in required"});
    let (base, _) = api(Some(finish)).await;
    let environ = [("FASTBROWSE_API_KEY", "fbh_test_1"), ("FASTBROWSE_BASE_URL", base.as_str())];
    let ran = cli(&["t", "--hosted", "--json"], &environ).await;
    assert_eq!(ran.code, 4);
    let printed: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!((printed["id"].as_str(), printed["status"].as_str()), (Some("run_1"), Some("needs_login")));
    assert_eq!(printed["build"]["fastbrowse_version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn a_hosted_run_refuses_what_the_api_cannot_take() {
    let environ = [("FASTBROWSE_API_KEY", "fbh_test_1")];
    let ran = cli(&["t", "--hosted", "--cloud", "--record", "clip.mp4"], &environ).await;
    assert_eq!(ran.code, 1);
    assert_eq!(ran.err, "fastbrowse: --hosted runs the task on the hosted API, which takes no --cloud, --record\n");
    let ran = cli(&["t", "--hosted"], &[]).await;
    assert!(ran.err.contains("--hosted needs FASTBROWSE_API_KEY"), "{}", ran.err);
    let ran =
        cli(&["t", "--hosted"], &[("FASTBROWSE_API_KEY", "k"), ("FASTBROWSE_BASE_URL", "http://api.example")]).await;
    assert!(ran.err.contains("must be https, or http on localhost"), "{}", ran.err);
    assert_eq!(ran.local_runs, 0);
}

/// Interrupted while the service still runs it, the command asks the service to cancel the run, which otherwise keeps
/// browsing and billing with no one waiting for its answer.
#[tokio::test]
async fn an_interrupted_hosted_run_is_cancelled_on_the_service() {
    interrupted_run_is_cancelled(Duration::ZERO, Duration::from_secs(3)).await;
}

/// Interrupted after the service took the run and before its answer arrived, the command has no id to cancel yet: the
/// submission is seen through and the run it names cancelled.
#[tokio::test]
async fn a_hosted_run_interrupted_while_it_is_submitted_is_cancelled_on_the_service() {
    interrupted_run_is_cancelled(Duration::from_secs(2), Duration::from_millis(500)).await;
}

async fn interrupted_run_is_cancelled(accepts: Duration, interrupted_after: Duration) {
    let (base, seen) = api_accepting_after(accepts, None).await;
    let environ = [("FASTBROWSE_API_KEY", "fbh_test_1"), ("FASTBROWSE_BASE_URL", base.as_str())];
    let recorder = Recorder::default();
    let (context, _, _) = context(&environ, &recorder);
    let argv = vec!["t".to_owned(), "--hosted".to_owned()];
    let interrupted = tokio::time::timeout(interrupted_after, cli::main(&argv, &context)).await;
    assert!(interrupted.is_err(), "the run was still going when it was interrupted");
    assert_eq!(seen.lock().unwrap()[0].line, "POST /v1/runs HTTP/1.1");
    let cancelled = tokio::time::timeout(Duration::from_secs(10), async {
        while !seen.lock().unwrap().iter().any(|seen| seen.line == "POST /v1/runs/run_1/cancel HTTP/1.1") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(cancelled.is_ok(), "no cancel reached the service: {:?}", seen.lock().unwrap());
}
