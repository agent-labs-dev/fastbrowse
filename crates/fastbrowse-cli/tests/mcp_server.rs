//! The MCP server's gates and the shape of what it returns, driven through MCP messages
//! with `run_task` replaced by a recorder, so no browser and no model keys.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Call, START, browser_event, result, runner, step, step_event};
use fastbrowse_cli::mcp::{
    self, DeclaredSecret, McpServer, Outbox, ServerConfig, Session, bounded, configure, is_loopback, parse,
};
use fastbrowse_cli::runner::{RunError, Runner};
use fastbrowse_clients::environment::{DecisionSource, Settings};
use fastbrowse_core::models::{
    BrowserUsed, BrowserVia, BudgetResource, BudgetStop, CostBreakdown, Limits, RunResult, Status,
};
use fastbrowse_core::protocol::CancellationReceipt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};

fn parsed<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn answered(status: Status) -> RunResult {
    RunResult {
        answer: Some("The backpack costs $29.99.".into()),
        data: json!({"price": 29.99}),
        evidence: vec![parsed(json!({
            "source_id": "s1", "url": START, "frame_id": null, "captured_at": "2026-09-19T00:00:00Z",
            "capture_sha256": "0".repeat(64), "start": 0, "end": 6, "quote": "$29.99",
        }))],
        steps: vec![step(0), step(1)],
        cost: serde_json::from_value::<CostBreakdown>(json!({"lines": [
            {"component": "jev", "basis": "metered", "dollars": 0.004},
            {"component": "browser", "basis": "unknown"},
        ]}))
        .unwrap(),
        artifacts: vec![parsed(json!({
            "kind": "download", "name": "receipt.pdf", "mime_type": "application/pdf", "size_bytes": 10,
            "sha256": "1".repeat(64), "uri": "file:///downloads/receipt.pdf",
        }))],
        final_url: Some(START.into()),
        ..result(status)
    }
}

/// Stands in for `run_task`: keeps what it was called with and plays the events a run would send.
#[derive(Clone)]
struct Recorder {
    result: RunResult,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Recorder {
    fn new(result: RunResult) -> Recorder {
        Recorder { result, calls: Arc::default() }
    }

    fn runner(&self) -> Arc<dyn Runner> {
        let recorder = self.clone();
        runner(move |args: Call| {
            let recorder = recorder.clone();
            async move {
                recorder.calls.lock().unwrap().push(args.clone());
                let on_event = args.host.on_event.clone().unwrap();
                on_event(browser_event(Some("https://live.example.com/session"), None)).await;
                for index in 0..recorder.result.steps.len() {
                    on_event(step_event(index as i64, None)).await;
                }
                Ok(recorder.result.clone())
            }
        })
    }

    fn last(&self) -> Call {
        self.calls.lock().unwrap().last().cloned().expect("a run was started")
    }

    fn called(&self) -> bool {
        !self.calls.lock().unwrap().is_empty()
    }
}

/// A connected, initialized session and what the server sent it.
struct Client {
    server: Arc<McpServer>,
    session: Arc<Session>,
    outbox: Outbox,
    inbox: mpsc::UnboundedReceiver<Value>,
    ids: i64,
}

impl Client {
    fn new(config: ServerConfig, runner: Arc<dyn Runner>) -> Client {
        let (sender, inbox) = mpsc::unbounded_channel();
        let outbox: Outbox = Arc::new(move |message| {
            let _ = sender.send(message);
        });
        let mut client =
            Client { server: McpServer::new(config, runner), session: Arc::default(), outbox, inbox, ids: 0 };
        client.send(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}));
        client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        self.server.receive(&self.session, message.to_string().as_bytes(), &self.outbox);
    }

    async fn reply(&mut self, id: i64, notices: &mut Vec<String>) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), self.inbox.recv()).await.unwrap().unwrap();
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
            match message["method"].as_str() {
                Some("notifications/progress") => {
                    let params = &message["params"];
                    let total =
                        params.get("total").and_then(Value::as_f64).map_or("unlimited".into(), |t| format!("{t}"));
                    notices.push(format!("{}/{total} {}", params["progress"], params["message"].as_str().unwrap()));
                }
                Some("notifications/message") => notices.push(message["params"]["data"].as_str().unwrap().into()),
                _ => {}
            }
        }
    }

    fn start_call(&mut self, arguments: Value) -> i64 {
        self.ids += 1;
        let id = self.ids;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "browse", "arguments": arguments, "_meta": {"progressToken": "p"}}}));
        id
    }

    async fn call(&mut self, arguments: Value) -> (Value, Vec<String>) {
        let id = self.start_call(arguments);
        let mut notices = Vec::new();
        let reply = self.reply(id, &mut notices).await;
        (reply["result"].clone(), notices)
    }
}

async fn call(config: ServerConfig, recorder: &Recorder, arguments: Value) -> (Value, Vec<String>) {
    Client::new(config, recorder.runner()).call(arguments).await
}

fn text(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn test_a_run_returns_structured_output_with_citations_and_reports_each_step() {
    let recorder = Recorder::new(answered(Status::Complete));
    let config = ServerConfig { downloads: Some("downloads".into()), ..ServerConfig::default() };
    let (result, notices) =
        call(config, &recorder, json!({"task": "What does the backpack cost?", "start": START})).await;
    assert_eq!(result["isError"], false);
    let structured = &result["structuredContent"];
    assert_eq!(structured["status"], "complete");
    assert_eq!(structured["citations"], json!([{"quote": "$29.99", "url": START}]));
    assert_eq!(structured["steps"], 2);
    assert_eq!(structured["dollars"], 0.004);
    assert_eq!(structured["cost_complete"], false);
    assert_eq!(structured["live_url"], "https://live.example.com/session");
    assert_eq!(structured["downloads"][0]["name"], "receipt.pdf");
    assert!(structured["next_step"].is_null());
    assert_eq!(result["content"][0]["type"], "text");
    assert!(notices.join(" ").contains("Add to cart"));
    assert!(notices.contains(&"1.0/100 click Add to cart -> executed".to_string()), "{notices:?}");
    assert!(notices.iter().any(|notice| notice.contains("watch live")));
}

#[tokio::test]
async fn test_the_result_names_the_browser_that_ran() {
    // `--json` named it and the MCP result did not, so a caller could not check which browser or profile ran (#1342).
    let browser = BrowserUsed { via: BrowserVia::Cloud, profile: Some("signed-in".into()), browser: None };
    let recorder = Recorder::new(RunResult { browser: Some(browser), ..answered(Status::Complete) });
    let (result, _) = call(ServerConfig::default(), &recorder, json!({"task": "t", "start": START})).await;
    assert_eq!(
        result["structuredContent"]["browser"],
        json!({"via": "cloud", "profile": "signed-in", "browser": null})
    );
    let (fetched, _) =
        call(ServerConfig::default(), &Recorder::new(answered(Status::Complete)), json!({"task": "t", "start": START}))
            .await;
    assert!(fetched["structuredContent"]["browser"].is_null());
}

#[tokio::test]
async fn test_downloads_are_not_listed_when_the_server_keeps_none() {
    let (result, _) =
        call(ServerConfig::default(), &Recorder::new(answered(Status::Complete)), json!({"task": "t", "start": START}))
            .await;
    assert_eq!(result["structuredContent"]["downloads"], json!([]));
}

#[tokio::test]
async fn test_a_captured_screenshot_reaches_the_caller_as_a_file() {
    // `final_frame` is left out of JSON, so without this the answer said "captured" and the image was lost.
    let directory = std::env::temp_dir().join(format!("fastbrowse-mcp-shot-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let recorder = Recorder::new(RunResult { final_frame: Some(b"final png".to_vec()), ..answered(Status::Complete) });
    let config = ServerConfig { downloads: Some(directory.clone()), ..ServerConfig::default() };
    let (result, _) = call(config, &recorder, json!({"task": "t", "start": START})).await;
    let screenshot = &result["structuredContent"]["screenshot"];
    assert_eq!(screenshot["mime_type"], "image/png");
    let path = PathBuf::from(screenshot["uri"].as_str().unwrap().strip_prefix("file://").unwrap());
    assert!(path.starts_with(std::fs::canonicalize(&directory).unwrap()));
    assert_eq!(std::fs::read(&path).unwrap(), b"final png");
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn test_a_call_that_ends_short_of_complete_names_its_kept_trace() {
    // A failed signed-in call left nothing to read unless the server had been started traced (#1414).
    let traces = std::env::temp_dir().join(format!("fastbrowse-mcp-traces-{}", std::process::id()));
    std::fs::create_dir_all(&traces).unwrap();
    let config = || ServerConfig { traces: Some(traces.clone()), ..ServerConfig::default() };
    let recorder = Recorder::new(answered(Status::BudgetExceeded));
    let (result, _) = call(config(), &recorder, json!({"task": "t", "start": START})).await;
    let kept = PathBuf::from(result["structuredContent"]["trace"].as_str().expect("the trace is named"));
    assert!(kept.starts_with(&traces));
    // The run writes through the client it was handed, so what it traces lands in that file.
    let http = recorder.calls.lock().unwrap()[0].host.http.clone().expect("the run is handed a traced client");
    http.trace.event("probe", serde_json::Map::new);
    assert!(std::fs::read_to_string(&kept).unwrap().contains(r#""event": "probe""#));

    let (complete, _) =
        call(config(), &Recorder::new(answered(Status::Complete)), json!({"task": "t", "start": START})).await;
    assert!(complete["structuredContent"]["trace"].is_null());
    assert_eq!(std::fs::read_dir(&traces).unwrap().count(), 1, "a complete call leaves nothing behind");
    std::fs::remove_dir_all(&traces).unwrap();
}

#[tokio::test]
async fn test_authorize_is_refused_unless_the_operator_allowed_it() {
    let recorder = Recorder::new(answered(Status::Complete));
    let (result, _) =
        call(ServerConfig::default(), &recorder, json!({"task": "Buy it", "start": START, "authorize": true})).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("--allow-authorize"));
    assert!(!recorder.called());
    let config = ServerConfig { allow_authorize: true, ..ServerConfig::default() };
    call(config, &recorder, json!({"task": "Buy it", "start": START, "authorize": true})).await;
    assert!(recorder.last().task.authorization.unwrap().irreversible_actions);
}

/// serde's error quoted the value it could not read and the key it did not know, so a refused call repeated an
/// address's password to the caller; it is masked by structure, since no run has learnt it (#1381).
#[tokio::test]
async fn test_a_refused_call_masks_the_credential_it_quotes() {
    let recorder = Recorder::new(answered(Status::Complete));
    for arguments in [
        json!({"task": "Read it", "max_steps": "https://ops:mcp-d00r@h.test/"}),
        json!({"task": "Read it", "https://ops:mcp-d00r@h.test/": 1}),
    ] {
        let (result, _) = call(ServerConfig::default(), &recorder, arguments.clone()).await;
        assert_eq!(result["isError"], true, "{arguments}");
        assert!(!text(&result).contains("mcp-d00r"), "{}", text(&result));
    }
    assert!(!recorder.called());
}

/// A closed value is code's word, not the caller's: a password whose letters it happens to hold (`plet` in
/// `complete`, `ext` in a content item's `text`) masked it into one no client can read. Free text is still masked, a
/// key the caller chose included, and the text block is the masked result: masked after it was written as JSON, it
/// showed a password holding a quote, which JSON escapes.
#[tokio::test]
async fn test_a_credential_masks_free_text_and_never_a_closed_value() {
    let task =
        "Compare https://a:plet@h.test/, https://b:ext@h.test/, https://c:loud@h.test/ and https://d:tep@h.test/";
    // Only a string that is an address whole is learnt past the quote.
    let start = "https://e:q\"uot@shop.example.com/cart";
    let recorder = Recorder::new(RunResult {
        answer: Some("plet ext loud tep q\"uot".into()),
        data: json!({"plet": ["ext"], "price": 29.99}),
        browser: Some(BrowserUsed { via: BrowserVia::Cloud, profile: Some("loud".into()), browser: None }),
        budget: Some(BudgetStop { resource: BudgetResource::Steps, limit: 3.0 }),
        ..answered(Status::Complete)
    });
    let (result, _) = call(ServerConfig::default(), &recorder, json!({"task": task, "start": start})).await;
    assert_eq!(result["content"][0]["type"], "text", "{result}");
    let structured = &result["structuredContent"];
    assert_eq!(structured["status"], "complete", "{structured}");
    assert_eq!(structured["browser"]["via"], "cloud", "{structured}");
    assert_eq!(structured["budget"]["resource"], "steps", "{structured}");
    let blank = |length: usize| "\u{2022}".repeat(length);
    assert_eq!(structured["browser"]["profile"], blank(4), "{structured}");
    assert_eq!(structured["answer"], [4, 3, 4, 3, 5].map(blank).join(" "), "{structured}");
    assert_eq!(structured["data"], json!({blank(4): [blank(3)], "price": 29.99}), "{structured}");
    assert_eq!(serde_json::from_str::<Value>(&text(&result)).unwrap(), *structured);

    let refused = json!({"task": task, "max_steps": "ext"});
    let (result, _) = call(ServerConfig::default(), &recorder, refused).await;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["content"][0]["type"], "text", "{result}");
    assert!(!text(&result).contains("ext"), "{result}");
}

/// The method and the id are the caller's strings too: a method whose password holds a quote was quoted past the
/// quote, and an id is echoed whole to be matched, so one holding a credential is refused with a null id (#1381).
#[tokio::test]
async fn test_a_method_and_an_id_are_learnt_before_a_refusal_quotes_them() {
    let recorder = Recorder::new(answered(Status::Complete));
    let mut client = Client::new(ServerConfig::default(), recorder.runner());
    client.send(json!({"jsonrpc": "2.0", "id": 7, "method": "https://admin:m3th\"t4il@h.test/"}));
    client.send(json!({"jsonrpc": "2.0", "id": "https://ops:1d-pw@h.test/", "method": "tools/list"}));
    client.send(json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
        "params": {"name": "https://ops:t00l-pw@h.test/", "arguments": {}}}));
    let mut sent = Vec::new();
    while let Ok(Some(message)) = tokio::time::timeout(Duration::from_millis(200), client.inbox.recv()).await {
        sent.push(message);
    }
    let refused_id = sent.iter().find(|message| message["id"].is_null()).unwrap_or_else(|| panic!("{sent:?}"));
    assert_eq!(refused_id["error"]["code"], -32600, "{refused_id}");
    assert!(sent.iter().any(|message| message["id"] == 7), "{sent:?}");
    let written = serde_json::to_string(&sent).unwrap();
    for password in ["m3th", "t4il", "1d-pw", "t00l-pw"] {
        assert!(!written.contains(password), "{password}: {written}");
    }
    assert!(!recorder.called());
}

/// Every message the client sends is learnt for the session's life, whatever it is: a credential that came in a
/// notification or in a reply to nothing, then quoted outside any address by a later refusal, was quoted whole when
/// each message was learnt only for its own replies. A short password learnt there refuses no ordinary id and leaves
/// the envelope as written.
#[tokio::test]
async fn test_every_message_is_learnt_for_the_session_before_anything_quotes_it() {
    let mut client = Client::new(ServerConfig::default(), Recorder::new(answered(Status::Complete)).runner());
    client.send(json!({"jsonrpc": "2.0", "method": "notifications/x", "params": {"a": "https://u:n0t\"e-pw@h.test/"}}));
    client.send(json!({"jsonrpc": "2.0", "id": 99, "result": {"a": "https://u:r3\"sult-pw@h.test/"}}));
    client.send(json!({"jsonrpc": "2.0", "id": 98, "error": {"code": 1, "message": "https://u:0@h.test/"}}));
    for (id, name) in [("req-1", "n0t\"e-pw"), ("req-2", "r3\"sult-pw")] {
        client.send(json!({"jsonrpc": "2.0", "id": id, "method": "prompts/get", "params": {"name": name}}));
    }
    let mut sent = Vec::new();
    while let Ok(Some(message)) = tokio::time::timeout(Duration::from_millis(200), client.inbox.recv()).await {
        sent.push(message);
    }
    let replies: Vec<&Value> = sent.iter().filter(|message| message["id"].is_string()).collect();
    assert_eq!(replies.len(), 2, "{sent:?}");
    for reply in replies {
        assert_eq!(reply["jsonrpc"], "2.0", "{reply}");
        assert!(reply["error"]["message"].as_str().unwrap().starts_with("Unknown prompt: "), "{reply}");
    }
    let written = serde_json::to_string(&sent).unwrap();
    for password in ["e-pw", "sult-pw"] {
        assert!(!written.contains(password), "{password}: {written}");
    }
}

#[tokio::test]
async fn test_a_stop_before_an_irreversible_step_says_what_the_caller_can_do() {
    let held = RunResult { failure_kind: Some("Confirm/irreversible".into()), ..answered(Status::NeedsInput) };
    let recorder = Recorder::new(held);
    let (result, _) = call(ServerConfig::default(), &recorder, json!({"task": "Buy it", "start": START})).await;
    assert!(result["structuredContent"]["next_step"].as_str().unwrap().contains("--allow-authorize"));
}

#[tokio::test]
async fn test_a_call_cannot_raise_the_servers_limits() {
    let recorder = Recorder::new(answered(Status::Complete));
    let ceilings =
        Limits { max_steps: Some(20), max_dollars: Some(0.5), max_seconds: Some(120.0), ..Limits::default() };
    let config = ServerConfig { ceilings, ..ServerConfig::default() };
    let arguments = json!({"task": "t", "start": START, "max_steps": 500, "max_dollars": 9.0, "max_seconds": 10});
    call(config, &recorder, arguments).await;
    let limits = recorder.last().task.limits.unwrap();
    assert_eq!((limits.max_steps, limits.max_dollars, limits.max_seconds), (Some(20), Some(0.5), Some(10.0)));
}

#[test]
fn test_limits_left_unset_fall_back_to_the_ceilings() {
    let ceilings = Limits { max_steps: Some(20), max_dollars: None, max_seconds: Some(120.0), ..Limits::default() };
    let limits = bounded(&ceilings, None, Some(0.2), None);
    assert_eq!((limits.max_steps, limits.max_dollars, limits.max_seconds), (Some(20), Some(0.2), Some(120.0)));
}

#[tokio::test]
async fn test_secrets_reach_a_run_only_on_their_own_origin() {
    let secret =
        DeclaredSecret { name: "password".into(), value: "hunter2".into(), origin: "https://shop.example.com".into() };
    let config = ServerConfig { secrets: vec![secret], ..ServerConfig::default() };
    let recorder = Recorder::new(answered(Status::Complete));
    call(config.clone(), &recorder, json!({"task": "Sign in", "start": START})).await;
    let resolver = recorder.last().host.secrets.unwrap();
    assert_eq!(resolver.available().iter().map(|r| r.name.clone()).collect::<Vec<_>>(), ["password"]);
    assert_eq!(resolver.resolve("password", "https://shop.example.com").await.as_deref(), Some("hunter2"));
    assert_eq!(resolver.resolve("password", "https://evil.example.com").await, None);
    call(config, &recorder, json!({"task": "Sign in", "start": "https://other.example.com/"})).await;
    assert!(recorder.last().host.secrets.is_none());
}

#[tokio::test]
async fn test_secret_values_never_appear_in_the_tool_listing() {
    let secret =
        DeclaredSecret { name: "password".into(), value: "hunter2".into(), origin: "https://shop.example.com".into() };
    let config = ServerConfig { secrets: vec![secret], ..ServerConfig::default() };
    let mut client = Client::new(config, Recorder::new(answered(Status::Complete)).runner());
    client.send(json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"}));
    let listing = client.reply(9, &mut Vec::new()).await.to_string();
    assert!(listing.contains("password on https://shop.example.com"));
    assert!(!listing.contains("hunter2"));
}

#[tokio::test]
async fn test_a_bitwarden_item_must_be_one_the_server_offers() {
    let recorder = Recorder::new(answered(Status::Complete));
    let config = ServerConfig { bitwarden: vec!["Shop".into()], ..ServerConfig::default() };
    let (result, _) = call(config, &recorder, json!({"task": "t", "start": START, "bitwarden": "Bank"})).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("not an item this server offers"));
    assert!(!recorder.called());
}

#[tokio::test]
async fn test_start_must_be_a_web_url() {
    for start in ["file:///etc/passwd", "javascript:alert(1)", "shop.example.com", "https://"] {
        let recorder = Recorder::new(answered(Status::Complete));
        let (result, _) = call(ServerConfig::default(), &recorder, json!({"task": "t", "start": start})).await;
        assert_eq!(result["isError"], true, "{start}");
        assert!(!recorder.called());
    }
}

#[tokio::test]
async fn test_fields_become_the_runs_output_schema() {
    let recorder = Recorder::new(answered(Status::Complete));
    let fields = json!({"price": {"type": "number", "description": "In USD"}, "listed": {"type": "date"}});
    call(ServerConfig::default(), &recorder, json!({"task": "t", "start": START, "fields": fields})).await;
    let schema = recorder.last().task.output_schema.unwrap();
    assert_eq!(
        Value::Object(schema),
        json!({
            "type": "object",
            "properties": {"price": {"type": "number", "description": "In USD"}, "listed": {"type": "string"}},
            "required": ["price", "listed"],
        })
    );
}

#[tokio::test]
async fn test_a_configuration_error_in_a_run_is_a_tool_error() {
    let missing_key = runner(|_| async { Err(RunError::Configuration("set OPENROUTER_API_KEY for the LLM".into())) });
    let (result, _) =
        Client::new(ServerConfig::default(), missing_key).call(json!({"task": "t", "start": START})).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("OPENROUTER_API_KEY"));
}

#[tokio::test]
async fn test_a_cancelled_run_keeps_its_receipt_beside_the_tool_error() {
    let receipt = CancellationReceipt {
        steps: vec![step(0)],
        cost: answered(Status::Complete).cost,
        recordings: vec![PathBuf::from("run.mp4")],
        ..Default::default()
    };
    let spent = receipt.clone();
    let stopped = runner(move |_| {
        let spent = spent.clone();
        async move { Err(RunError::Cancelled(spent)) }
    });
    let (result, _) = Client::new(ServerConfig::default(), stopped).call(json!({"task": "t", "start": START})).await;
    assert_eq!(result["isError"], true);
    assert_eq!(text(&result), "Error executing tool browse: the run was cancelled");
    // Not structured content: that is checked against the browse output schema, which a receipt is not.
    assert!(result.get("structuredContent").is_none());
    let kept: CancellationReceipt = parsed(result["_meta"]["fastbrowse.ai/cancellation"].clone());
    assert_eq!(kept, receipt);
    // The unpriced browser stays unpriced rather than becoming $0.
    assert_eq!(result["_meta"]["fastbrowse.ai/cancellation"]["cost"]["lines"][1]["dollars"], Value::Null);
}

fn settings(change: impl Fn(&mut Settings)) -> Settings {
    let mut settings = common::model_settings();
    change(&mut settings);
    settings
}

fn argv(arguments: &[&str]) -> Vec<String> {
    arguments.iter().map(|argument| argument.to_string()).collect()
}

#[test]
fn test_configure_reads_secrets_and_ceilings_from_flags() {
    let args = parse(&argv(&[
        "--local",
        "--secret",
        "password=SHOP_PASSWORD@https://Shop.example.com",
        "--max-dollars",
        "0.25",
        "--allow-authorize",
    ]))
    .unwrap();
    let environ = HashMap::from([("SHOP_PASSWORD".to_string(), "hunter2".to_string())]);
    let config = configure(
        &args,
        &settings(|s| {
            s.ai_gateway_api_key = None;
            s.chrome = None;
        }),
        &environ,
    )
    .unwrap();
    assert_eq!(
        config.secrets,
        [DeclaredSecret {
            name: "password".into(),
            value: "hunter2".into(),
            origin: "https://shop.example.com".into()
        }]
    );
    assert_eq!(config.ceilings.max_dollars, Some(0.25));
    assert!(config.allow_authorize);
    // #1005: `--local` runs every call in the operator's own Chrome; `--launch` starts a separate one.
    assert!(config.extension);
    let configured_binary = configure(&args, &settings(|_| {}), &environ).unwrap();
    assert!(!configured_binary.extension, "an explicitly configured binary selects a launched browser");
    let launched = configure(&parse(&argv(&["--launch"])).unwrap(), &settings(|_| {}), &environ).unwrap();
    assert!(!launched.extension && launched.browser_api_key.is_none());
}

#[test]
fn test_configure_refuses_a_setup_that_cannot_work() {
    type Change = fn(&mut Settings);
    let cases: Vec<(&[&str], Change, &str)> = vec![
        (&["--secret", "password=UNSET@https://a.example"], |_| {}, "unset variables: UNSET"),
        (&["--profile", "p", "--max-concurrent", "2"], |_| {}, "one Chrome at a time"),
        (&[], |_| {}, "BROWSER_USE_API_KEY"),
        (&["--local", "--cloud-profile", "p"], |_| {}, "cloud_profile needs the cloud browser"),
        (&["--headed"], |s| s.chrome = Some("no-such-chrome".into()), "Chrome was not found"),
        // FASTBROWSE_HEADED alone still means local Chrome, as it did before cloud became the default.
        (
            &[],
            |s| {
                s.chrome = Some("no-such-chrome".into());
                s.headed = true;
            },
            "Chrome was not found",
        ),
        (
            &["--local"],
            |s| {
                s.openrouter_api_key = None;
                s.ai_gateway_api_key = None;
            },
            "OPENROUTER_API_KEY",
        ),
        (
            &["--local"],
            |s| {
                s.ai_gateway_api_key = None;
                s.decision_source = Some(DecisionSource::Gateway);
            },
            "AI_GATEWAY_API_KEY",
        ),
        (&["--max-steps", "0"], |_| {}, "--max-steps"),
        (&["--max-dollars", "-1"], |_| {}, "--max-dollars"),
        (&["--max-seconds", "nan"], |_| {}, "--max-seconds"),
    ];
    for (arguments, change, message) in cases {
        let args = parse(&argv(arguments)).unwrap();
        let error = configure(&args, &settings(change), &HashMap::new()).unwrap_err().0;
        assert!(error.contains(message), "{arguments:?}: {error}");
    }
}

#[test]
fn test_a_secret_flag_must_name_an_origin() {
    for value in ["password=VAR", "password@https://a.example", "=VAR@https://a.example", "p=V@https://a.example/login"]
    {
        assert!(matches!(parse(&argv(&["--secret", value])), Err(fastbrowse_cli::argparse::Exit::Usage(_))), "{value}");
    }
}

#[test]
fn test_a_stand_in_run_that_names_nothing_is_refused() {
    assert!(matches!(parse(&argv(&["--run-task", "nope"])), Err(fastbrowse_cli::argparse::Exit::Usage(_))));
}

#[test]
fn test_a_secret_origin_is_parsed_as_an_origin() {
    let args = parse(&argv(&["--secret", "p=V@https://a.example:8443"])).unwrap();
    assert_eq!(args.secret, [("p".to_string(), "V".to_string(), "https://a.example:8443".to_string())]);
}

#[test]
fn test_loopback_hosts() {
    for (host, loopback) in [("127.0.0.1", true), ("::1", true), ("localhost", true), ("0.0.0.0", false)] {
        assert_eq!(is_loopback(host), loopback, "{host}");
    }
}

/// Every loopback address runs without a token, so each needs the Host and Origin checks that stop DNS rebinding.
#[tokio::test]
async fn test_every_loopback_address_checks_host_and_origin() {
    let server = McpServer::new(ServerConfig::default(), Recorder::new(answered(Status::Complete)).runner());
    let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { mcp::http::serve_on(listener, server, "127.0.0.2").await });
    let post = async |headers: &str| {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.2", port)).await.unwrap();
        let request = format!(
            "POST /mcp HTTP/1.1\r\n{headers}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\
             Connection: close\r\n\r\n{{}}"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    };
    for host in ["evil.test:80", "evil.test", "localhost.evil.test", "localhost:80@evil.test", "evil@localhost"] {
        assert!(post(&format!("Host: {host}")).await.starts_with("HTTP/1.1 421"), "{host}");
    }
    let origin = format!("Host: 127.0.0.2:{port}\r\nOrigin: http://evil.test:80");
    assert!(post(&origin).await.starts_with("HTTP/1.1 403"));
    for host in
        [format!("127.0.0.2:{port}"), "127.0.0.2".into(), "localhost".into(), "LOCALHOST".into(), "[::1]".into()]
    {
        let own = post(&format!("Host: {host}\r\nOrigin: http://{host}")).await;
        assert!(own.starts_with("HTTP/1.1 406"), "{host}: {own}");
    }
}

async fn http(port: u16, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn test_http_needs_the_bearer_token_except_for_the_health_check() {
    let config = ServerConfig { mcp_token: Some("s3cret".into()), ..ServerConfig::default() };
    let server = McpServer::new(config, Recorder::new(answered(Status::Complete)).runner());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { mcp::http::serve_on(listener, server, "127.0.0.1").await });
    let request = |method: &str, path: &str, token: Option<&str>| {
        let authorization = token.map_or(String::new(), |token| format!("Authorization: Bearer {token}\r\n"));
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{authorization}\
             Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )
    };
    assert!(http(port, &request("GET", "/healthz", None)).await.starts_with("HTTP/1.1 200 OK"));
    let refused = http(port, &request("POST", "/mcp", None)).await;
    assert!(refused.starts_with("HTTP/1.1 401"));
    assert!(refused.to_lowercase().contains("www-authenticate: bearer"));
    assert!(http(port, &request("POST", "/mcp", Some("nope"))).await.starts_with("HTTP/1.1 401"));
    // Past the gate, the MCP app answers (406 here: the probe does not accept an event stream).
    let allowed = http(port, &request("POST", "/mcp", Some("s3cret"))).await;
    assert!(allowed.starts_with("HTTP/1.1 406"), "{allowed}");
}

/// A header value a refusal quotes is learnt with the body's strings before the refusal is written: an unsupported
/// `MCP-Protocol-Version` holding an address was quoted whole, as were an id and a body that is not JSON (#1381).
#[tokio::test]
async fn test_http_learns_the_headers_and_body_it_quotes_before_refusing() {
    let server = McpServer::new(ServerConfig::default(), Recorder::new(answered(Status::Complete)).runner());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { mcp::http::serve_on(listener, server, "127.0.0.1").await });
    let post = |headers: &str, body: &str| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n\
             {body}",
            body.len()
        )
    };
    let opened = http(
        port,
        &post(
            "",
            &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}})
            .to_string(),
        ),
    )
    .await;
    let session = opened
        .lines()
        .find_map(|line| line.to_lowercase().strip_prefix("mcp-session-id: ").map(str::to_string))
        .unwrap_or_else(|| panic!("{opened}"));
    let session = format!("Mcp-Session-Id: {session}\r\n");
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
    // The quote ends an address for the structural scan, so only learning the header masks the password whole.
    let bad_version = "MCP-Protocol-Version: https://ops:v3r\"hdr-pw@h.test\r\n";
    let version = http(port, &post(&format!("{session}{bad_version}"), &ping)).await;
    assert!(version.starts_with("HTTP/1.1 400") && version.contains("Unsupported protocol version"), "{version}");
    let delete = format!(
        "DELETE /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{session}{bad_version}Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let deleted = http(port, &delete).await;
    assert!(deleted.starts_with("HTTP/1.1 400") && deleted.contains("Unsupported protocol version"), "{deleted}");
    let id = json!({"jsonrpc": "2.0", "id": "https://ops:1d-pw@h.test/", "method": "ping"}).to_string();
    let id = http(port, &post(&session, &id)).await;
    assert!(id.starts_with("HTTP/1.1 400") && id.contains("the id is an address with a credential"), "{id}");
    let garbled = http(port, &post(&session, "https://ops:n0tjs0n@h.test/")).await;
    assert!(garbled.starts_with("HTTP/1.1 400") && garbled.contains("not JSON"), "{garbled}");
    for (response, password) in [(&version, "hdr-pw"), (&deleted, "hdr-pw"), (&id, "1d-pw"), (&garbled, "n0tjs0n")] {
        assert!(!response.contains(password), "{response}");
    }
}

#[tokio::test]
async fn test_a_run_that_overruns_its_deadline_keeps_its_cancellation_receipt() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let seen = cancelled.clone();
    let hangs = runner(move |args: Call| {
        let seen = seen.clone();
        async move {
            args.host.cancel.tripped().await;
            seen.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_millis(10)).await;
            Err(RunError::Cancelled(CancellationReceipt::default()))
        }
    });
    let config = ServerConfig { grace_seconds: 0.05, ..ServerConfig::default() };
    let (result, _) = Client::new(config, hangs).call(json!({"task": "t", "start": START, "max_seconds": 0.01})).await;
    assert_eq!(result["isError"], true);
    assert_eq!(text(&result), "Error executing tool browse: the run was cancelled");
    assert!(result["_meta"]["fastbrowse.ai/cancellation"].is_object());
    assert!(cancelled.load(Ordering::Acquire), "the timed-out run was dropped before observing cancellation");
}

#[tokio::test]
async fn test_a_timeout_keeps_a_completed_result_from_cleanup() {
    let finished = runner(|args: Call| async move {
        args.host.cancel.tripped().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        Ok(answered(Status::Complete))
    });
    let config = ServerConfig { grace_seconds: 0.05, ..ServerConfig::default() };
    let (result, _) =
        Client::new(config, finished).call(json!({"task": "t", "start": START, "max_seconds": 0.01})).await;
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["status"], "complete");
}

#[tokio::test]
async fn test_a_noncooperative_timeout_returns_after_the_cleanup_grace() {
    let hangs = runner(|_| async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(answered(Status::Complete))
    });
    let config = ServerConfig { grace_seconds: 0.02, ..ServerConfig::default() };
    let (result, _) = Client::new(config, hangs).call(json!({"task": "t", "start": START, "max_seconds": 0.01})).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("overran max_seconds=0.01"));
}

#[tokio::test]
async fn test_an_external_cancel_replies_immediately_and_keeps_cleanup_running() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cleaned = Arc::new(Notify::new());
    let completed = Arc::new(AtomicBool::new(false));
    let (began, allowed, finished, done) = (started.clone(), release.clone(), cleaned.clone(), completed.clone());
    let runner = runner(move |args: Call| {
        let (began, allowed, finished, done) = (began.clone(), allowed.clone(), finished.clone(), done.clone());
        async move {
            began.notify_one();
            args.host.cancel.tripped().await;
            allowed.notified().await;
            done.store(true, Ordering::Release);
            finished.notify_one();
            Err(RunError::Cancelled(CancellationReceipt::default()))
        }
    });
    let mut client = Client::new(ServerConfig::default(), runner);
    let id = client.start_call(json!({"task": "t", "start": START}));
    started.notified().await;
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId": id}}));
    let mut notices = Vec::new();
    let reply = client.reply(id, &mut notices).await;
    assert_eq!(reply["error"]["message"], "Request cancelled");
    assert!(!completed.load(Ordering::Acquire), "the response must not wait for cleanup");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), cleaned.notified()).await.expect("run cleanup completed");
    assert!(completed.load(Ordering::Acquire));
}

#[tokio::test]
async fn test_an_external_cancel_names_the_trace_the_run_keeps() {
    // The cancel reply goes out before the run ends, so it named no trace though the cancelled run keeps one (#1414).
    let traces = std::env::temp_dir().join(format!("fastbrowse-mcp-cancel-traces-{}", std::process::id()));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cleaned = Arc::new(Notify::new());
    let (began, allowed, finished) = (started.clone(), release.clone(), cleaned.clone());
    let runner = runner(move |args: Call| {
        let (began, allowed, finished) = (began.clone(), allowed.clone(), finished.clone());
        async move {
            began.notify_one();
            args.host.cancel.tripped().await;
            allowed.notified().await;
            finished.notify_one();
            Err(RunError::Cancelled(CancellationReceipt::default()))
        }
    });
    let config = ServerConfig { traces: Some(traces.clone()), ..ServerConfig::default() };
    let mut client = Client::new(config, runner);
    let id = client.start_call(json!({"task": "t", "start": START}));
    started.notified().await;
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId": id}}));
    let reply = client.reply(id, &mut Vec::new()).await;
    assert_eq!(reply["error"]["message"], "Request cancelled");
    let kept = PathBuf::from(
        reply["error"]["data"].as_str().and_then(|data| data.strip_prefix("trace: ")).expect("the trace is named"),
    );
    assert!(kept.starts_with(&traces));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), cleaned.notified()).await.expect("run cleanup completed");
    assert!(kept.exists(), "a cancelled run keeps its trace");
    std::fs::remove_dir_all(&traces).unwrap();
}

#[tokio::test]
async fn test_cancelled_calls_stop_notifications_before_replying_but_finish_cleanup() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cleaned = Arc::new(Notify::new());
    let run = runner({
        let (started, release, cleaned) = (started.clone(), release.clone(), cleaned.clone());
        move |args: Call| {
            let (started, release, cleaned) = (started.clone(), release.clone(), cleaned.clone());
            async move {
                let on_event = args.host.on_event.as_ref().unwrap();
                on_event(step_event(0, None)).await;
                started.notify_one();
                args.host.cancel.tripped().await;
                release.notified().await;
                on_event(step_event(1, None)).await;
                on_event(browser_event(Some("https://live.example.com/late"), None)).await;
                cleaned.notify_one();
                Err(RunError::Cancelled(CancellationReceipt::default()))
            }
        }
    });
    let mut client = Client::new(ServerConfig::default(), run);
    let id = client.start_call(json!({"task":"t", "start":START}));
    tokio::time::timeout(Duration::from_secs(2), started.notified()).await.unwrap();
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":id}}));
    let mut notices = Vec::new();
    assert_eq!(client.reply(id, &mut notices).await["error"]["message"], "Request cancelled");
    assert_eq!(notices.len(), 1, "active progress must still be delivered");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), cleaned.notified()).await.unwrap();
    assert!(client.inbox.try_recv().is_err(), "cleanup must not publish events for an answered call");
}

#[tokio::test]
async fn test_a_cancelled_cleanup_cannot_remove_a_reused_request_id() {
    let first_started = Arc::new(Notify::new());
    let second_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = runner({
        let first_started = first_started.clone();
        let second_started = second_started.clone();
        let release_first = release_first.clone();
        let calls = calls.clone();
        move |args: Call| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let first_started = first_started.clone();
            let second_started = second_started.clone();
            let release_first = release_first.clone();
            async move {
                if n == 0 {
                    first_started.notify_one();
                    args.host.cancel.tripped().await;
                    release_first.notified().await;
                } else {
                    second_started.notify_one();
                    args.host.cancel.tripped().await;
                }
                Err(RunError::Cancelled(CancellationReceipt::default()))
            }
        }
    });
    let mut client = Client::new(ServerConfig::default(), runner);
    let first = client.start_call(json!({"task": "first", "start": START}));
    assert_eq!(first, 1);
    tokio::time::timeout(Duration::from_secs(2), first_started.notified()).await.expect("first run started");
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":1}}));
    assert_eq!(client.reply(1, &mut Vec::new()).await["error"]["message"], "Request cancelled");

    // Reuse id 1 while the first call is still inside its cleanup grace.
    client.send(json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"browse", "arguments":{"task":"second", "start":START}}}));
    release_first.notify_one();
    tokio::time::timeout(Duration::from_secs(2), second_started.notified()).await.expect("second run started");
    client.send(json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":1}}));
    assert_eq!(client.reply(1, &mut Vec::new()).await["error"]["message"], "Request cancelled");
}

#[tokio::test]
async fn test_a_call_waiting_for_a_slot_does_not_spend_its_own_time_limit() {
    // The deadline is fixed when it is built, so building it before the wait would expire in the queue.
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (on_start, on_release) = (started.clone(), release.clone());
    let both = runner(move |args: Call| {
        let (started, release) = (on_start.clone(), on_release.clone());
        async move {
            if args.task.task == "first" {
                started.notify_one();
                release.notified().await;
            }
            Ok(answered(Status::Complete))
        }
    });
    let mut client = Client::new(ServerConfig { max_concurrent: 1, ..ServerConfig::default() }, both);
    client.start_call(json!({"task": "first", "start": START}));
    // The waiting call's whole limit passes while the slot is held.
    let waiting = client.start_call(json!({"task": "second", "start": START, "max_seconds": 0.2}));
    started.notified().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    release.notify_one();
    let result = client.reply(waiting, &mut Vec::new()).await;
    assert_eq!(result["result"]["isError"], false, "{result}");
}

#[test]
fn test_a_secret_may_be_named_for_the_account_it_belongs_to() {
    // The `@` that introduces the origin is the one after the variable, not the one in an email-shaped name.
    let args = parse(&argv(&["--secret", "user@example.com=LOGIN@https://shop.example"])).unwrap();
    assert_eq!(
        args.secret,
        [("user@example.com".to_string(), "LOGIN".to_string(), "https://shop.example".to_string())]
    );
}

#[tokio::test]
async fn test_budget_stop_details_survive_the_mcp_transport() {
    let run = RunResult {
        budget: Some(BudgetStop { resource: BudgetResource::Steps, limit: 20.0 }),
        ..answered(Status::BudgetExceeded)
    };
    let (result, _) =
        call(ServerConfig::default(), &Recorder::new(run), json!({"task": "Find it", "start": START})).await;
    assert_eq!(result["structuredContent"]["budget"], json!({"resource": "steps", "limit": 20.0}));
}

#[tokio::test]
async fn an_assembly_error_keeps_its_receipt_beside_the_tool_error() {
    let receipt = CancellationReceipt {
        steps: vec![step(0)],
        cost: answered(Status::Complete).cost,
        recordings: vec![PathBuf::from("run.mp4")],
        ..Default::default()
    };
    let spent = receipt.clone();
    let failed = runner(move |_| {
        let receipt = spent.clone();
        async move {
            Err(RunError::AfterSpending {
                error: Box::new(RunError::Configuration("browser key missing".into())),
                receipt,
            })
        }
    });
    let (result, _) = Client::new(ServerConfig::default(), failed).call(json!({"task": "t", "start": START})).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("browser key missing"));
    assert!(result.get("structuredContent").is_none());
    let kept: CancellationReceipt = parsed(result["_meta"]["fastbrowse.ai/receipt"].clone());
    assert_eq!(kept, receipt);
}

#[tokio::test]
async fn a_deadline_keeps_an_assembly_error_receipt_returned_during_cleanup() {
    let receipt = CancellationReceipt {
        steps: vec![step(0)],
        cost: answered(Status::Complete).cost,
        recordings: vec![PathBuf::from("run.mp4")],
        ..Default::default()
    };
    let spent = receipt.clone();
    let failed = runner(move |args: Call| {
        let receipt = spent.clone();
        async move {
            args.host.cancel.tripped().await;
            Err(RunError::AfterSpending {
                error: Box::new(RunError::Recording("recording failed during cleanup".into())),
                receipt,
            })
        }
    });
    let config = ServerConfig { grace_seconds: 1.0, ..ServerConfig::default() };
    let (result, _) = Client::new(config, failed).call(json!({"task": "t", "start": START, "max_seconds": 0.01})).await;
    assert_eq!(result["isError"], true);
    assert!(text(&result).contains("recording failed during cleanup"));
    let kept: CancellationReceipt = parsed(result["_meta"]["fastbrowse.ai/receipt"].clone());
    assert_eq!(kept, receipt);
}

#[test]
fn a_failed_run_names_its_cause_in_next_step() {
    use fastbrowse_cli::mcp::next_step;
    let cause = "Runtime.evaluate exceeded its command deadline";
    let ended = |status, retryable, error: Option<&str>| RunResult {
        status,
        retryable,
        error: error.map(str::to_owned),
        ..result(status)
    };
    for retryable in [true, false] {
        let told =
            next_step(&ended(Status::Error, retryable, Some(cause)), false).expect("a failed run has a next step");
        assert!(told.contains(cause), "{told}");
        assert_eq!(told.contains("Call again later"), retryable, "{told}");
        assert!(!next_step(&ended(Status::Error, retryable, None), false).expect("next step").contains("Cause"));
    }
    assert!(next_step(&ended(Status::Complete, false, Some(cause)), false).is_none());
    let limited = next_step(&ended(Status::BudgetExceeded, false, Some(cause)), false).expect("next step");
    assert!(!limited.contains(cause), "{limited}");
}

#[test]
fn a_stop_before_an_irreversible_step_and_a_bot_check_each_say_what_to_do() {
    use fastbrowse_cli::mcp::next_step;
    let held = RunResult { failure_kind: Some("Confirm/irreversible".into()), ..result(Status::NeedsInput) };
    assert!(next_step(&held, true).expect("next step").contains("call again with authorize"));
    assert!(next_step(&held, false).expect("next step").contains("--allow-authorize"));
    let missing = next_step(&result(Status::NeedsInput), true).expect("next step");
    assert!(missing.contains("required value"), "{missing}");
    let walled = RunResult {
        wall: Some(fastbrowse_core::models::Wall {
            kind: fastbrowse_core::models::WallKind::BotCheck,
            origin: START.into(),
            fields: Vec::new(),
            seen_at_ms: 0,
        }),
        ..result(Status::Blocked)
    };
    assert!(next_step(&walled, false).expect("next step").contains("bot check"));
    assert!(next_step(&result(Status::Blocked), false).expect("next step").contains("refused a step"));
}
