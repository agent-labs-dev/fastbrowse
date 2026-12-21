//! `fastbrowse --hosted`: the whole run on the hosted fastbrowse API, with `FASTBROWSE_API_KEY`.
//!
//! `--cloud` swaps only the browser for a Browser Use Cloud one; the agent, its models and its billing stay on this
//! machine. `--hosted` sends the task to the hosted API, which runs the agent, the models and the browser and bills the
//! key's account, so this command only submits it, shows its steps as they land and prints the result (#1583).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fastbrowse_clients::environment::{ConfigurationError, dotenv, parse_dotenv};
use fastbrowse_clients::http::{Http, Response};
use fastbrowse_core::models::Status;
use fastbrowse_core::py::json::{self, Style};
use fastbrowse_core::safety::{Redactor, learnt, live, origin_of};
use fastbrowse_core::telemetry::Trace;
use serde_json::{Map, Value, json};

use crate::cli::{Args, Context, Holds, exit_code};
use crate::options;

pub const KEY_ENV: &str = "FASTBROWSE_API_KEY";
pub const BASE_URL_ENV: &str = "FASTBROWSE_BASE_URL";
const DEFAULT_BASE_URL: &str = "https://api.fastbrowse.ai";
const POLL: Duration = Duration::from_secs(2);
const REQUEST_SECONDS: f64 = 60.0;
/// The most a submission or a cancel takes from start to end, a silence bound alone leaving a reply that trickles in
/// unbounded: an interrupted command holds itself open this long for each (`Holds`).
const REQUEST: Duration = Duration::from_secs(60);
/// How long the API may stay unreachable before the wait gives up. A deploy or a network blip passes within it; past
/// it the run is still going on the service, so the error names the run to look up rather than guessing its end.
const UNREACHABLE: Duration = Duration::from_secs(120);

/// The flags given that the hosted API takes no equivalent of: each picks or shapes a browser on this machine, writes a
/// file here, or limits a model call the service meters itself. Named so a flag is never silently dropped.
fn not_carried(args: &Args) -> Vec<&'static str> {
    [
        (args.cloud, "--cloud"),
        (args.local, "--local"),
        (args.headed, "--headed"),
        (args.profile.is_some(), "--profile"),
        (args.cloud_profile.is_some(), "--cloud-profile"),
        (args.cdp_url.is_some(), "--cdp-url"),
        (args.cdp_port.is_some(), "--cdp-port"),
        (args.attach, "--attach"),
        (args.target_match.is_some(), "--target-match"),
        (args.foreground, "--foreground"),
        (args.proxy_country.is_some(), "--proxy-country"),
        (args.no_proxy, "--no-proxy"),
        (args.viewport.is_some(), "--viewport"),
        (args.cloud_region.is_some(), "--cloud-region"),
        (args.cloud_allow_resizing, "--cloud-allow-resizing"),
        (args.cloud_network_policy_id.is_some(), "--cloud-network-policy-id"),
        (args.no_cloud_solve_captchas, "--no-cloud-solve-captchas"),
        (args.no_cloud_pdf_renderer, "--no-cloud-pdf-renderer"),
        (args.cloud_timeout_minutes.is_some(), "--cloud-timeout-minutes"),
        (!args.cloud_extension.is_empty(), "--cloud-extension"),
        (args.bitwarden.is_some(), "--bitwarden"),
        (!args.file.is_empty(), "--file"),
        (args.max_llm_calls.is_some(), "--max-llm-calls"),
        (args.max_jev_calls.is_some(), "--max-jev-calls"),
        (args.downloads.is_some(), "--downloads"),
        (args.record.is_some(), "--record"),
        (args.fetch, "--fetch"),
        (args.browser, "--browser"),
        (args.extension, "--extension"),
        (args.extension_browser.is_some(), "--extension-browser"),
        (args.open_chrome, "--open-chrome"),
        (args.trace.is_some(), "--trace"),
        (args.cursor.is_some(), "--cursor/--no-cursor"),
    ]
    .into_iter()
    .filter_map(|(given, flag)| given.then_some(flag))
    .collect()
}

/// The API's address and key, from the process environment over the `.env` file the settings are read from. The key
/// travels in a header, so a plain `http` address is refused except on this machine, as the hosted SDK refuses it.
fn endpoint(process: &HashMap<String, String>) -> Result<(String, String), ConfigurationError> {
    let dotenv = dotenv().map(|text| parse_dotenv(&text)).unwrap_or_default();
    let read = |name: &str| {
        let written = || dotenv.iter().rev().find(|(key, _)| key == name).map(|(_, value)| value);
        process.get(name).or_else(written).filter(|value| !value.is_empty())
    };
    let key = read(KEY_ENV).ok_or_else(|| {
        ConfigurationError(format!("--hosted needs {KEY_ENV}: make a key at https://console.fastbrowse.ai"))
    })?;
    let base = read(BASE_URL_ENV).map_or(DEFAULT_BASE_URL, String::as_str);
    let parsed = url::Url::parse(base).map_err(|error| ConfigurationError(format!("{BASE_URL_ENV}: {error}")))?;
    let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && local) {
        return Err(ConfigurationError(format!("{BASE_URL_ENV} must be https, or http on localhost")));
    }
    Ok((base.trim_end_matches('/').to_owned(), key.clone()))
}

/// The run as `POST /v1/runs` takes it. A secret's value goes with the run, typed only on the origin it names or the
/// start's, as a local run types it; the service seals it for the run and never returns it.
fn request(args: &Args, environ: &HashMap<String, String>) -> Result<Value, ConfigurationError> {
    let missing = options::unset_variables(&args.secret, environ);
    if !missing.is_empty() {
        return Err(ConfigurationError(format!("--secret names unset variables: {}", missing.join(", "))));
    }
    let start_origin = args.start.as_deref().map(origin_of);
    let mut secrets = Vec::new();
    for (name, variable, origin) in &args.secret {
        let origin = origin.clone().or_else(|| start_origin.clone()).ok_or_else(|| {
            ConfigurationError(format!(
                "--secret needs an origin for {name}: give --start, or NAME=ENV_VAR@https://host"
            ))
        })?;
        secrets.push(json!({"name": name, "value": environ[variable], "origins": [origin]}));
    }
    let mut limits = Map::new();
    for (name, value) in [
        ("max_steps", args.max_steps.map(Value::from)),
        ("max_seconds", args.max_seconds.map(Value::from)),
        ("max_dollars", args.max_dollars.map(Value::from)),
    ] {
        if let Some(value) = value {
            limits.insert(name.into(), value);
        }
    }
    let mut body = Map::new();
    body.insert("task".into(), args.task.clone().into());
    body.insert("authorize".into(), args.authorize.into());
    let optional = [
        ("start", args.start.clone().map(Value::from)),
        ("context", args.context.clone().map(Value::from)),
        ("limits", (!limits.is_empty()).then_some(Value::Object(limits))),
        ("secrets", (!secrets.is_empty()).then_some(Value::Array(secrets))),
        (
            "inputs",
            (!args.input.is_empty()).then(|| {
                args.input
                    .iter()
                    .map(|(name, value)| (name.clone(), Value::from(value.as_str())))
                    .collect::<Map<_, _>>()
                    .into()
            }),
        ),
        ("allowed_origins", (!args.allowed_origin.is_empty()).then(|| args.allowed_origin.clone().into())),
        ("output_schema", args.output_schema.as_deref().map(crate::cli::output_schema).transpose()?.map(Value::Object)),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            body.insert(name.into(), value);
        }
    }
    Ok(Value::Object(body))
}

/// The refusal a response that is not a success carries: the API states its reason in `detail`.
/// The API may echo the submission back in it (a 422 holding a secret's value), so it is redacted like the trace.
fn refused(what: &str, response: &Response, redactor: &Mutex<Redactor>) -> String {
    let detail = response.json_value().and_then(|body| body.get("detail").cloned());
    let detail = match detail {
        Some(Value::String(text)) => text,
        Some(other) => json::write(&other, Style::HTTPX),
        None => response.text(),
    };
    let text = format!("the hosted API refused the {what} (HTTP {}): {detail}", response.status);
    redactor.lock().unwrap_or_else(PoisonError::into_inner).redact(&text)
}

/// A submitted run the command has not seen end. Dropped before then (Ctrl-C, SIGTERM), it asks the service to cancel,
/// since the run otherwise keeps browsing and billing on the service with no one waiting for it, and holds the
/// command open until the cancel is answered or its deadline passes.
struct Submitted {
    http: Http,
    url: String,
    headers: Vec<(String, String)>,
    redactor: Arc<Mutex<Redactor>>,
    ended: bool,
    holds: Holds,
    /// The submission's hold, dropped after the cancel's is taken so the command is held throughout.
    _held: Arc<()>,
}

impl Drop for Submitted {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let (http, url, headers) = (self.http.clone(), format!("{}/cancel", self.url), self.headers.clone());
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let held = self.holds.hold(Instant::now() + REQUEST);
            handle.spawn(async move {
                let _held = held;
                let _ =
                    tokio::time::timeout(REQUEST, http.post_json(&url, &json!({}), &headers, REQUEST_SECONDS)).await;
            });
        }
    }
}

/// Submit the run. Spawned as a task of its own, because the service can accept a run whose response has not arrived:
/// interrupted then, the command would not know the run to cancel. The task outlives the interrupt, held open by
/// `holds` until its deadline, and with no one left to take its output, the accepted run is dropped and so cancelled.
/// The service offers no cancel that needs no run id, so seeing the response through is the only way to stop the run.
async fn submit(
    http: Http,
    base: String,
    headers: Vec<(String, String)>,
    body: Value,
    redactor: Arc<Mutex<Redactor>>,
    holds: Holds,
    held: Arc<()>,
) -> Result<(Submitted, Value), ConfigurationError> {
    let unreached = |why: &str| ConfigurationError(format!("the hosted API could not be reached ({why})"));
    let response =
        tokio::time::timeout(REQUEST, http.post_json(&format!("{base}/v1/runs"), &body, &headers, REQUEST_SECONDS))
            .await
            .map_err(|_| unreached("Timeout"))?
            .map_err(|error| unreached(error.name()))?;
    if !response.is_success() {
        return Err(ConfigurationError(refused("run", &response, &redactor)));
    }
    let run = response.json_value().unwrap_or_default();
    let id = run.get("id").and_then(Value::as_str).unwrap_or_default();
    Ok((
        Submitted { http, url: format!("{base}/v1/runs/{id}"), headers, redactor, ended: false, holds, _held: held },
        run,
    ))
}

/// The client the run's requests go through, its trace redacted of every secret the run sends and every credential an
/// address in it carries, request and response alike, as a local run's is: the process-wide trace
/// (`FASTBROWSE_TRACE`) took the submission with each secret's value in it.
fn client(body: &Value) -> (Http, Arc<Mutex<Redactor>>) {
    let mut redactor = learnt(body);
    for secret in body.get("secrets").and_then(Value::as_array).into_iter().flatten() {
        let field = |name: &str| secret.get(name).and_then(Value::as_str).unwrap_or_default();
        redactor.declare(field("name"), field("value"));
    }
    let redactor = Arc::new(Mutex::new(redactor));
    live(&redactor);
    (Http::hyper().with_trace(Trace::disabled().redacting(redactor.clone())), redactor)
}

/// The status a finished run reports, or the one its state implies when the service stopped it before the agent
/// reported one: an expired or failed run is an error, a canceled one is cancelled.
fn status_of(run: &Value) -> Status {
    let reported = run.get("status").and_then(Value::as_str).and_then(Status::parse);
    reported.unwrap_or_else(|| match run.get("state").and_then(Value::as_str) {
        Some("canceled") => Status::Cancelled,
        _ => Status::Error,
    })
}

/// Run `args` on the hosted API and print its result as the local CLI prints one; the exit code is the status's.
pub async fn run(args: &Args, context: &Context) -> Result<i32, ConfigurationError> {
    let given = not_carried(args);
    if !given.is_empty() {
        return Err(ConfigurationError(format!(
            "--hosted runs the task on the hosted API, which takes no {}",
            given.join(", ")
        )));
    }
    let (base, key) = endpoint(&context.environ)?;
    let body = request(args, &context.environ)?;
    let (http, redactor) = client(&body);
    let headers = vec![("authorization".to_owned(), format!("Bearer {key}"))];
    let holds = context.holds.clone();
    let held = holds.hold(Instant::now() + REQUEST);
    let (mut submitted, mut run) = match tokio::spawn(submit(http, base, headers, body, redactor, holds, held)).await {
        Ok(accepted) => accepted?,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    };
    let id = run.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
    let streams = &context.streams;
    streams.eprint(&format!("  hosted run: {id}"));
    let mut shown_live = false;
    let mut shown_steps = 0;
    let mut unreachable_since: Option<Instant> = None;
    loop {
        if !shown_live && let Some(live) = run.get("live_url").and_then(Value::as_str).filter(|url| !url.is_empty()) {
            streams.eprint(&format!("  watch live: {live}"));
            shown_live = true;
        }
        let steps = run.get("steps").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        for step in steps.iter().skip(shown_steps) {
            let field = |name: &str| step.get(name).and_then(Value::as_str).unwrap_or_default();
            let index = step.get("index").and_then(Value::as_i64).unwrap_or_default();
            let label =
                [field("operation"), field("target")].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>();
            streams.eprint(&format!("  {index:>2} {} -> {}", label.join(" "), field("outcome")));
        }
        shown_steps = shown_steps.max(steps.len());
        if !matches!(run.get("state").and_then(Value::as_str), Some("queued" | "running")) {
            break;
        }
        tokio::time::sleep(POLL).await;
        match submitted.http.get(&submitted.url, &submitted.headers, REQUEST_SECONDS).await {
            Ok(response) if response.is_success() => {
                unreachable_since = None;
                run = response.json_value().unwrap_or_default();
            }
            Ok(response) if response.status != 429 && response.status < 500 => {
                submitted.ended = true;
                return Err(ConfigurationError(refused(&format!("read of run {id}"), &response, &submitted.redactor)));
            }
            // A busy or restarting service, or a dropped connection: the run goes on there, so the wait does too.
            _ => {
                let since = *unreachable_since.get_or_insert_with(Instant::now);
                if since.elapsed() > UNREACHABLE {
                    submitted.ended = true;
                    return Err(ConfigurationError(format!(
                        "the hosted API stopped answering; run {id} may still be going: GET /v1/runs/{id} reads it"
                    )));
                }
            }
        }
    }
    submitted.ended = true;
    let status = status_of(&run);
    if args.json {
        let mut fields = match run {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        fields.insert("build".into(), context.build.fields().into());
        streams.print(&json::write(&Value::Object(fields), Style::PYDANTIC.indented(2)));
    } else {
        let charged = run.pointer("/usage/charged_micros").and_then(Value::as_i64).unwrap_or_default();
        streams.print(&format!("{} (${:.4}, {shown_steps} steps)", status.as_str(), charged as f64 / 1_000_000.0));
        let data =
            run.get("data").filter(|data| !data.is_null()).map(|data| json::write(data, Style::PYDANTIC.indented(2)));
        let text = |name: &str| run.get(name).and_then(Value::as_str).map(str::to_owned);
        let parts: Vec<String> =
            [text("error"), text("answer"), data].into_iter().flatten().filter(|part| !part.is_empty()).collect();
        streams.print(&parts.join("\n\n"));
    }
    Ok(exit_code(status))
}
