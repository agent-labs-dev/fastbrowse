//! `session/*` over the serve protocol: lifecycle, Jev-only configuration, busy/wrong-session errors,
//! credential masking, cancellation, callbacks across turns, and EOF teardown.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{CHROME, result, serving, settings};
use fastbrowse_cli::runner::{Host, RunError, RunTask, Runner, SessionHandle};
use fastbrowse_clients::environment::{LLMProvider, Secret, Settings};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{AuthorizeRequest, Operation, RunResult, Status};
use fastbrowse_core::protocol::{
    CancellationReceipt, ErrorCode, SessionActResult, SessionAction, SessionActionOutcome, SessionClaim,
    SessionCloseResult, SessionDataCite, SessionDoneResult, SessionGiveUpResult, SessionGiveUpStatus,
    SessionOpenResult, SessionPage, SessionRanAction, SessionStopReason,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

struct FakeSession {
    session_id: String,
    host: Host,
    closed: Arc<AtomicBool>,
    gate: Option<Arc<Notify>>,
    step: usize,
}

impl SessionHandle for FakeSession {
    fn act(&mut self, actions: Vec<SessionAction>) -> BoxFuture<'_, Result<SessionActResult, RunError>> {
        Box::pin(async move {
            if let Some(gate) = &self.gate {
                let wait = self.host.cancel.guard(gate.notified()).await;
                if wait.is_err() {
                    self.closed.store(true, Ordering::SeqCst);
                    return Err(RunError::Cancelled(CancellationReceipt::default()));
                }
            }
            self.step += 1;
            let action = actions[0].clone();
            if let SessionAction::Click { id } = &action
                && id == "auth"
                && let Some(approve) = &self.host.approve
            {
                let req = AuthorizeRequest {
                    operation: Operation::Click,
                    target: "Place order".into(),
                    reason: "irreversible".into(),
                    irreversible: Some(0.95),
                    requested: Some(0.1),
                };
                let approval = approve(req).await;
                let approved = approval == fastbrowse_core::models::Approval::Approved;
                return Ok(SessionActResult {
                    session_id: self.session_id.clone(),
                    stop_reason: if approved { SessionStopReason::Completed } else { SessionStopReason::Refused },
                    stopped_at: (!approved).then_some(0),
                    ran: vec![SessionRanAction {
                        index: 0,
                        action,
                        outcome: if approved { SessionActionOutcome::Executed } else { SessionActionOutcome::Refused },
                    }],
                    page: SessionPage {
                        url: "https://shop.test/checkout".into(),
                        title: "Checkout".into(),
                        rendered: if approved { "ordered".into() } else { "held".into() },
                        notices: vec![],
                        screenshot: None,
                        step: self.step,
                    },
                    terminal_result: None,
                });
            }
            Ok(SessionActResult {
                session_id: self.session_id.clone(),
                stop_reason: SessionStopReason::Completed,
                stopped_at: None,
                ran: vec![SessionRanAction { index: 0, action, outcome: SessionActionOutcome::Executed }],
                page: SessionPage {
                    url: "https://shop.test/next".into(),
                    title: "Next".into(),
                    rendered: "Total: $42".into(),
                    notices: vec![],
                    screenshot: None,
                    step: self.step,
                },
                terminal_result: None,
            })
        })
    }

    fn done(
        &mut self,
        answer: Vec<SessionClaim>,
        _numbered: bool,
        _data: Option<Value>,
        _cites: Vec<SessionDataCite>,
    ) -> BoxFuture<'_, Result<SessionDoneResult, RunError>> {
        Box::pin(async move {
            if answer.is_empty() {
                return Ok(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: false,
                    page: Some(SessionPage {
                        url: "https://shop.test/next".into(),
                        title: "Next".into(),
                        rendered: "Total: $42".into(),
                        notices: vec!["done was refused: no claims".into()],
                        screenshot: None,
                        step: self.step,
                    }),
                    result: None,
                });
            }
            if let Some(until) = &self.host.until
                && !until("https://shop.test/next".into()).await
            {
                return Ok(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: false,
                    page: Some(SessionPage {
                        url: "https://shop.test/next".into(),
                        title: "Next".into(),
                        rendered: "Total: $42".into(),
                        notices: vec!["until failed".into()],
                        screenshot: None,
                        step: self.step,
                    }),
                    result: None,
                });
            }
            self.closed.store(true, Ordering::SeqCst);
            Ok(SessionDoneResult {
                session_id: self.session_id.clone(),
                accepted: true,
                page: None,
                result: Some(RunResult {
                    answer: Some(answer[0].text.clone()),
                    final_url: Some("https://shop.test/next".into()),
                    ..result(Status::Complete)
                }),
            })
        })
    }

    fn give_up(
        &mut self,
        status: SessionGiveUpStatus,
        reason: String,
    ) -> BoxFuture<'_, Result<SessionGiveUpResult, RunError>> {
        Box::pin(async move {
            self.closed.store(true, Ordering::SeqCst);
            let mapped = match status {
                SessionGiveUpStatus::NeedsLogin => Status::NeedsLogin,
                SessionGiveUpStatus::NeedsInput => Status::NeedsInput,
                SessionGiveUpStatus::BotCheck | SessionGiveUpStatus::Refused => Status::Blocked,
                SessionGiveUpStatus::SiteFailed => Status::Error,
            };
            Ok(SessionGiveUpResult {
                session_id: self.session_id.clone(),
                result: RunResult { error: Some(reason), ..result(mapped) },
            })
        })
    }

    fn close(&mut self) -> BoxFuture<'_, SessionCloseResult> {
        Box::pin(async move {
            self.closed.store(true, Ordering::SeqCst);
            SessionCloseResult {
                session_id: self.session_id.clone(),
                result: None,
                receipt: Some(CancellationReceipt::default()),
            }
        })
    }
}

struct SessionRunner {
    closed: Arc<AtomicBool>,
    gate: Option<Arc<Notify>>,
}

impl Runner for SessionRunner {
    fn run(&self, _task: RunTask, _host: Host) -> BoxFuture<'static, Result<RunResult, RunError>> {
        Box::pin(async { Ok(result(Status::Complete)) })
    }

    fn open_session(
        &self,
        session_id: String,
        _task: RunTask,
        host: Host,
    ) -> BoxFuture<'static, Result<(Box<dyn SessionHandle>, SessionOpenResult), RunError>> {
        let closed = self.closed.clone();
        let gate = self.gate.clone();
        Box::pin(async move {
            let reply = SessionOpenResult {
                session_id: session_id.clone(),
                page: SessionPage {
                    url: "https://shop.test/".into(),
                    title: "Home".into(),
                    rendered: "[1] button \"Next\"".into(),
                    notices: vec![],
                    screenshot: None,
                    step: 0,
                },
                terminal_result: None,
            };
            Ok((Box::new(FakeSession { session_id, host, closed, gate, step: 0 }) as Box<dyn SessionHandle>, reply))
        })
    }
}

#[tokio::test]
async fn test_session_open_act_refused_done_accepted_done_and_idempotent_close() {
    let closed = Arc::new(AtomicBool::new(false));
    let runner = Arc::new(SessionRunner { closed: closed.clone(), gate: None });
    let mut client = serving(runner, settings());

    let opened = client
        .result(
            "session/open",
            Some(json!({ "session_id": "s-1", "task": "Read total", "local": true, "launch": true })),
        )
        .await;
    assert_eq!(opened["session_id"], "s-1");
    assert_eq!(opened["page"]["url"], "https://shop.test/");

    // Concurrent session/open or run is refused as Busy.
    let busy = client.request("session/open", Some(json!({ "session_id": "s-2", "task": "Other" }))).await;
    assert_eq!(busy["error"]["code"], ErrorCode::Busy.code());
    let busy_run = client.request("run", Some(json!({ "run_id": "r-1", "task": "Other" }))).await;
    assert_eq!(busy_run["error"]["code"], ErrorCode::Busy.code());

    // Wrong session_id is refused as InvalidParams.
    let wrong =
        client.request("session/act", Some(json!({ "session_id": "wrong", "actions": [{ "tool": "back" }] }))).await;
    assert_eq!(wrong["error"]["code"], ErrorCode::InvalidParams.code());

    let acted = client
        .result("session/act", Some(json!({ "session_id": "s-1", "actions": [{ "tool": "click", "id": "1" }] })))
        .await;
    assert_eq!(acted["stop_reason"], "completed");
    assert_eq!(acted["page"]["url"], "https://shop.test/next");

    let refused = client.result("session/done", Some(json!({ "session_id": "s-1" }))).await;
    assert_eq!(refused["accepted"], false);
    assert!(refused["result"].is_null());

    let accepted = client
        .result(
            "session/done",
            Some(json!({
                "session_id": "s-1",
                "answer": [{ "text": "Total is $42", "quotes": ["Total: $42"] }]
            })),
        )
        .await;
    assert_eq!(accepted["accepted"], true);
    assert_eq!(accepted["result"]["status"], "complete");
    assert_eq!(accepted["result"]["answer"], "Total is $42");
    assert!(closed.load(Ordering::SeqCst));

    // Close is idempotent after terminal done and returns the cached result.
    let c1 = client.result("session/close", Some(json!({ "session_id": "s-1" }))).await;
    let c2 = client.result("session/close", Some(json!({ "session_id": "s-1" }))).await;
    assert_eq!(c1, c2);
    assert_eq!(c1["result"]["status"], "complete");

    // Server is free for another session after terminal end.
    let next = client
        .result("session/open", Some(json!({ "session_id": "s-3", "task": "Another", "local": true, "launch": true })))
        .await;
    assert_eq!(next["session_id"], "s-3");
}

#[tokio::test]
async fn test_session_allows_jev_only_env_without_llm_key_and_rejects_malformed_llm_config() {
    let closed = Arc::new(AtomicBool::new(false));
    let runner = Arc::new(SessionRunner { closed, gate: None });

    // Jev-only: typesafe_api_key set, NO openrouter / ai_gateway / llm_api_key.
    let jev_only: fastbrowse_cli::serve::SettingsSource = Arc::new(|| {
        Ok(Settings {
            typesafe_api_key: Some(Secret::new("ts-test-key")),
            chrome: Some(CHROME.into()),
            ..Settings::default()
        })
    });
    let mut client = serving(runner.clone(), jev_only);
    let opened = client
        .result(
            "session/open",
            Some(json!({ "session_id": "jev-only", "task": "Browse", "local": true, "launch": true })),
        )
        .await;
    assert_eq!(opened["session_id"], "jev-only");

    // Malformed explicit LLM config: gateway provider + custom base URL must still be rejected.
    let malformed: fastbrowse_cli::serve::SettingsSource = Arc::new(|| {
        Ok(Settings {
            typesafe_api_key: Some(Secret::new("ts-test-key")),
            llm_provider: Some(LLMProvider::Gateway),
            llm_base_url: Some("https://custom.example/v1".into()),
            chrome: Some(CHROME.into()),
            ..Settings::default()
        })
    });
    let mut client = serving(runner, malformed);
    let err = client
        .request(
            "session/open",
            Some(json!({ "session_id": "bad-llm", "task": "Browse", "local": true, "launch": true })),
        )
        .await;
    assert_eq!(err["error"]["code"], ErrorCode::Configuration.code());
}

#[tokio::test]
async fn test_session_id_with_credential_is_refused_without_echoing_it() {
    let runner = Arc::new(SessionRunner { closed: Arc::default(), gate: None });
    let mut client = serving(runner, settings());
    let secret = "https://alice:super-secret-pw@bank.test/";
    let reply = client.request("session/open", Some(json!({ "session_id": secret, "task": "Check" }))).await;
    assert_eq!(reply["error"]["code"], ErrorCode::InvalidParams.code());
    assert!(!reply.to_string().contains("super-secret-pw"));
}

#[tokio::test]
async fn test_session_callbacks_persist_across_act_and_done_turns() {
    let runner = Arc::new(SessionRunner { closed: Arc::default(), gate: None });
    let mut client = serving(runner, settings());

    client
        .result(
            "session/open",
            Some(json!({
                "session_id": "s-cb",
                "task": "Buy",
                "local": true,
                "launch": true,
                "authorize": true,
                "until": true
            })),
        )
        .await;

    // Act triggers run/authorize callback with run_id = session_id.
    client.send(json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/act",
        "params": { "session_id": "s-cb", "actions": [{ "tool": "click", "id": "auth" }] }
    }));
    let asked = client.receive().await;
    assert_eq!(asked["method"], "run/authorize");
    assert_eq!(asked["params"]["run_id"], "s-cb");
    client.respond(&asked, json!(true));
    let acted = client.receive().await;
    assert_eq!(acted["id"], 10);
    assert_eq!(acted["result"]["stop_reason"], "completed");

    // Done triggers run/until callback with run_id = session_id.
    client.send(json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "session/done",
        "params": { "session_id": "s-cb", "answer": [{ "text": "Done", "quotes": ["Total: $42"] }] }
    }));
    let until = client.receive().await;
    assert_eq!(until["method"], "run/until");
    assert_eq!(until["params"]["run_id"], "s-cb");
    client.respond(&until, json!(true));
    let done = client.receive().await;
    assert_eq!(done["id"], 11);
    assert_eq!(done["result"]["accepted"], true);
}

#[tokio::test]
async fn test_eof_closes_open_session_and_run_cancel_stops_in_flight_act() {
    // 1. Client EOF closes open session cleanly.
    let closed_eof = Arc::new(AtomicBool::new(false));
    let runner_eof = Arc::new(SessionRunner { closed: closed_eof.clone(), gate: None });
    let mut client = serving(runner_eof, settings());
    client
        .result("session/open", Some(json!({ "session_id": "s-eof", "task": "Hold", "local": true, "launch": true })))
        .await;
    assert!(!closed_eof.load(Ordering::SeqCst));
    client.close_input();
    let code = client.exit_code().await;
    assert_eq!(code, 0);
    assert!(closed_eof.load(Ordering::SeqCst), "EOF must explicitly close active session");

    // 2. run/cancel stops an in-flight session/act.
    let closed_cancel = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(Notify::new());
    let runner_cancel = Arc::new(SessionRunner { closed: closed_cancel.clone(), gate: Some(gate) });
    let mut client = serving(runner_cancel, settings());
    client
        .result(
            "session/open",
            Some(json!({ "session_id": "s-cancel", "task": "Wait", "local": true, "launch": true })),
        )
        .await;
    client.send(json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "session/act",
        "params": { "session_id": "s-cancel", "actions": [{ "tool": "click", "id": "1" }] }
    }));
    let cancel_reply = client.request("run/cancel", Some(json!({ "run_id": "s-cancel" }))).await;
    assert_eq!(cancel_reply["result"], Value::Null);
    let act_reply = client.receive().await;
    assert_eq!(act_reply["id"], 20);
    assert_eq!(act_reply["error"]["code"], ErrorCode::Cancelled.code());
    assert!(closed_cancel.load(Ordering::SeqCst));
}

#[tokio::test]
async fn test_idle_run_cancel_closes_session_and_short_credential_preserves_enum_and_session_id() {
    let closed = Arc::new(AtomicBool::new(false));
    let runner = Arc::new(SessionRunner { closed: closed.clone(), gate: None });
    let mut client = serving(runner, settings());

    // Learn a short credential ("com") that is a substring of enum value "completed", then learn "sess" mid-session
    // (a substring of session_id "sess-1"): neither the enum wire string nor session_id may be corrupted.
    let opened = client
        .result(
            "session/open",
            Some(json!({
                "session_id": "sess-1",
                "task": "Visit https://u:com@example.test/",
                "local": true,
                "launch": true
            })),
        )
        .await;
    assert_eq!(opened["session_id"], "sess-1");

    let acted = client
        .result(
            "session/act",
            Some(json!({
                "session_id": "sess-1",
                "actions": [{ "tool": "goto", "url": "https://u:sess@example.test/" }]
            })),
        )
        .await;
    assert_eq!(acted["session_id"], "sess-1");
    assert_eq!(acted["stop_reason"], "completed");

    // Cancelling while the session is idle between turns must close it and free the server.
    let cancel = client.request("run/cancel", Some(json!({ "run_id": "sess-1" }))).await;
    assert_eq!(cancel["result"], Value::Null);
    assert!(closed.load(Ordering::SeqCst), "idle run/cancel must close the session");

    let close_reply = client.result("session/close", Some(json!({ "session_id": "sess-1" }))).await;
    assert!(close_reply["receipt"].is_object());

    let reopened = client
        .result("session/open", Some(json!({ "session_id": "s-next", "task": "Next", "local": true, "launch": true })))
        .await;
    assert_eq!(reopened["session_id"], "s-next");
}
