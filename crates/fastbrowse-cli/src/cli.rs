//! Run one task from the terminal.
//!
//! ```text
//! fastbrowse "What is the latest version of httpx?" --start https://pypi.org/
//! fastbrowse "Send the form" --start https://example.com/contact --authorize --json
//! ```
//!
//! The user's browser through the extension by default; `--cloud` opts into a Browser Use Cloud browser, and `--hosted`
//! sends the whole run to the hosted fastbrowse API. The answer goes to
//! stdout, progress and warnings to stderr, and the exit code says how the run ended: 0 only for `complete`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::open_chrome::Opened;
use fastbrowse_clients::environment::ConfigurationError;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{
    Authorization, CloudRegion, CostBasis, Event, FailureKind, Limits, LocalChrome, SecretValue, Status,
};
use fastbrowse_core::protocol::{Base64Bytes, RunAttachment};
use fastbrowse_core::py::dump::Dump;
use fastbrowse_core::py::json::{self, Style};
use fastbrowse_core::safety::{ScopedSecrets, origin_of};
use fastbrowse_core::telemetry::{TRACE_ENV, Trace, trace_to};
use fastbrowse_run::Field;
use indexmap::IndexMap;

use crate::argparse::{Exit, Opt, Parsed, Parser, py_float, py_int};
use crate::bitwarden;
use crate::options;
use crate::runner::{Host, RunError, RunTask, Runner};
use crate::serve::SettingsSource;

pub fn exit_code(status: Status) -> i32 {
    match status {
        Status::Complete => 0,
        Status::Error => 1,
        Status::NeedsLogin => 4,
        Status::NeedsInput => 5,
        Status::Blocked => 6,
        Status::BudgetExceeded => 7,
        Status::Cancelled => 12,
    }
}

/// Where the CLI writes, shared with the run's progress callback.
#[derive(Clone)]
pub struct Streams {
    pub out: Arc<Mutex<dyn Write + Send>>,
    pub err: Arc<Mutex<dyn Write + Send>>,
}

impl Streams {
    pub fn stdio() -> Streams {
        Streams { out: Arc::new(Mutex::new(std::io::stdout())), err: Arc::new(Mutex::new(std::io::stderr())) }
    }

    pub fn print(&self, text: &str) {
        let mut out = self.out.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = writeln!(out, "{text}").and_then(|()| out.flush());
    }

    pub fn eprint(&self, text: &str) {
        let mut err = self.err.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = writeln!(err, "{text}").and_then(|()| err.flush());
    }
}

/// What a run of the CLI depends on besides its arguments, so a test can stand in for each.
pub struct Context {
    pub runner: Arc<dyn Runner>,
    pub settings: SettingsSource,
    pub environ: HashMap<String, String>,
    pub streams: Streams,
    pub build: Build,
    /// Where the running run keeps its trace, read by the interrupt handler, which drops the run before it can say.
    pub kept_at: crate::kept_trace::KeptAt,
    /// Work the interrupt handler waits out past its usual settle, read after it drops the run.
    pub holds: Holds,
}

/// Work an interrupted command sees through, each piece until its own deadline, beyond the usual settle the stops a
/// dropped run spawns get. A hosted submission can wait a whole request deadline for the response that names its run,
/// and the cancel of that run another: cut off at the settle, the run kept browsing and billing on the service.
#[derive(Clone, Default)]
pub struct Holds(Arc<Mutex<Vec<Held>>>);

/// One piece of held work: alive while its token is, waited for until its deadline.
type Held = (std::sync::Weak<()>, std::time::Instant);

impl Holds {
    /// Hold the command open until `deadline`, or until every clone of the returned token is dropped.
    pub fn hold(&self, deadline: std::time::Instant) -> Arc<()> {
        let token = Arc::new(());
        let mut holds = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        holds.retain(|(held, _)| held.strong_count() > 0);
        holds.push((Arc::downgrade(&token), deadline));
        token
    }

    /// Whether held work is still going and its deadline not yet past.
    pub fn held(&self) -> bool {
        let now = std::time::Instant::now();
        let holds = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        holds.iter().any(|(held, deadline)| held.strong_count() > 0 && *deadline > now)
    }
}

/// Which commit is running, as `fastbrowse.build.identity()` works it out: the Python command passes it in, and the
/// binary on its own knows only its version, so both are None there.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Build {
    pub git_sha: Option<String>,
    pub git_dirty: Option<bool>,
    /// The environment the Python package was installed into, which `self-update` names; None for the binary.
    pub wheel: Option<crate::update::Wheel>,
    /// The real path of the script this install runs as, which the extension registry keys on, where the process's own
    /// executable is the interpreter. None for the binary, and when no script is known.
    pub identity: Option<std::path::PathBuf>,
}

impl Build {
    /// `fastbrowse 0.9.0 (e1d478b, dirty)` from a checkout, and `fastbrowse 0.9.0` from a release.
    pub fn version_line(&self) -> String {
        let mut line = format!("fastbrowse {}", env!("CARGO_PKG_VERSION"));
        if let Some(sha) = &self.git_sha {
            let short: String = sha.chars().take(7).collect();
            let dirty = if self.git_dirty == Some(true) { ", dirty" } else { "" };
            line.push_str(&format!(" ({short}{dirty})"));
        }
        line
    }

    pub(crate) fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::from_iter([
            ("fastbrowse_version".into(), env!("CARGO_PKG_VERSION").into()),
            ("git_sha".into(), self.git_sha.clone().into()),
            ("git_dirty".into(), self.git_dirty.into()),
        ])
    }
}

pub fn parser(build: &Build) -> Parser {
    Parser {
        prog: "fastbrowse",
        help: include_str!("../generated/cli.txt"),
        version: Some(build.version_line()),
        options: vec![
            Opt::version(),
            Opt::value("--start"),
            Opt::value("--context"),
            Opt::flag("--cloud"),
            Opt::flag("--local"),
            Opt::flag("--hosted"),
            Opt::flag("--headed"),
            Opt::value("--profile"),
            Opt::value("--cloud-profile"),
            Opt::value("--cdp-url"),
            Opt::value("--cdp-port"),
            Opt::flag("--attach"),
            Opt::value("--target-match"),
            Opt::flag("--foreground"),
            Opt::value("--proxy-country"),
            Opt::flag("--no-proxy"),
            Opt::value("--viewport"),
            Opt::value("--cloud-region"),
            Opt::flag("--cloud-allow-resizing"),
            Opt::value("--cloud-network-policy-id"),
            Opt::flag("--no-cloud-solve-captchas"),
            Opt::flag("--no-cloud-pdf-renderer"),
            Opt::value("--cloud-timeout-minutes"),
            Opt::append("--cloud-extension"),
            Opt::flag("--authorize"),
            Opt::append("--secret"),
            Opt::value("--bitwarden"),
            Opt::append("--input"),
            Opt::append("--file"),
            Opt::value("--max-steps"),
            Opt::value("--max-dollars"),
            Opt::value("--max-seconds"),
            Opt::value("--max-llm-calls"),
            Opt::value("--max-jev-calls"),
            Opt::value("--output-schema"),
            Opt::append("--allowed-origin"),
            Opt::value("--downloads"),
            Opt::flag("--json"),
            Opt::value("--record"),
            Opt::flag("--fetch"),
            Opt::flag("--browser"),
            Opt::flag("--extension"),
            Opt::value("--extension-browser"),
            Opt::flag("--open-chrome"),
            Opt::value("--trace"),
            Opt::flag("--cursor"),
            Opt::flag("--no-cursor"),
        ],
        positional: Some("task"),
        exclusive: vec![("--cloud", "--local"), ("--cursor", "--no-cursor")],
    }
}

/// The parsed command line, every value converted as argparse's `type=` converts it.
pub struct Args {
    pub task: String,
    pub start: Option<String>,
    pub context: Option<String>,
    pub cloud: bool,
    pub local: bool,
    /// Run the whole task on the hosted fastbrowse API instead of this machine.
    pub hosted: bool,
    pub headed: bool,
    pub profile: Option<PathBuf>,
    pub cloud_profile: Option<String>,
    pub cdp_url: Option<String>,
    pub cdp_port: Option<i64>,
    pub attach: bool,
    pub target_match: Option<String>,
    pub foreground: bool,
    pub proxy_country: Option<String>,
    pub no_proxy: bool,
    pub viewport: Option<(u32, u32)>,
    pub cloud_region: Option<CloudRegion>,
    pub cloud_allow_resizing: bool,
    pub cloud_network_policy_id: Option<String>,
    pub no_cloud_solve_captchas: bool,
    pub no_cloud_pdf_renderer: bool,
    pub cloud_timeout_minutes: Option<i64>,
    pub cloud_extension: Vec<String>,
    pub authorize: bool,
    pub secret: Vec<(String, String, Option<String>)>,
    pub bitwarden: Option<String>,
    /// Named values the task shows beside their names: `--input NAME=VALUE`.
    pub input: Vec<(String, String)>,
    /// Local files the run may attach to a page's file input: `--file PATH`.
    pub file: Vec<PathBuf>,
    pub max_steps: Option<i64>,
    pub max_dollars: Option<f64>,
    pub max_seconds: Option<f64>,
    pub max_llm_calls: Option<i64>,
    pub max_jev_calls: Option<i64>,
    /// A JSON Schema file the run's `data` must fill: `--output-schema FILE`.
    pub output_schema: Option<PathBuf>,
    /// The only origins the run may open: `--allowed-origin ORIGIN`, repeatable.
    pub allowed_origin: Vec<String>,
    pub downloads: Option<PathBuf>,
    pub json: bool,
    pub record: Option<PathBuf>,
    pub fetch: bool,
    pub browser: bool,
    /// Drive the user's own browser through the fastbrowse extension.
    pub extension: bool,
    /// Which browser the extension is connected in, by its label; implies `extension`.
    pub extension_browser: Option<String>,
    /// Start Chrome when no browser has the extension connected, and wait for it to connect.
    pub open_chrome: bool,
    /// Where the run's trace is appended as JSON lines, or `-` for stderr.
    pub trace: Option<String>,
    /// `--cursor` or `--no-cursor`; neither draws the cursor wherever the page can be seen.
    pub cursor: Option<bool>,
}

/// The cursor a run was asked for: `--cursor` draws it in every run, `--no-cursor` turns it off.
pub(crate) fn cursor_choice(cursor: bool, no_cursor: bool) -> Option<bool> {
    match (cursor, no_cursor) {
        (true, _) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    }
}

fn int_value(value: &str) -> Result<(), String> {
    py_int(value).map(drop).ok_or_else(|| format!("invalid int value: {}", fastbrowse_core::py::text::repr(value)))
}

fn float_value(value: &str) -> Result<(), String> {
    py_float(value).map(drop).ok_or_else(|| format!("invalid float value: {}", fastbrowse_core::py::text::repr(value)))
}

pub fn parse(argv: &[String], build: &Build) -> Result<Args, Exit> {
    let parsed: Parsed = parser(build).parse(argv, |flag, value| match flag {
        "--cdp-port" | "--cloud-timeout-minutes" | "--max-steps" | "--max-llm-calls" | "--max-jev-calls" => {
            int_value(value)
        }
        "--max-dollars" | "--max-seconds" => float_value(value),
        "--proxy-country" => fastbrowse_run::country_code(value).map(drop),
        "--cloud-region" => cloud_region_value(value).map(drop),
        "--viewport" => viewport_value(value),
        "--secret" => options::scoped_secret(value).map(drop),
        "--input" => named_input(value).map(drop),
        _ => Ok(()),
    })?;
    let text = |flag: &str| parsed.value(flag).map(str::to_string);
    let path = |flag: &str| parsed.value(flag).map(PathBuf::from);
    Ok(Args {
        task: parsed.positional.clone().unwrap_or_default(),
        start: text("--start").map(|value| options::start_url(&value)).filter(|value| !value.is_empty()),
        context: text("--context"),
        cloud: parsed.flag("--cloud"),
        local: parsed.flag("--local"),
        hosted: parsed.flag("--hosted"),
        headed: parsed.flag("--headed"),
        profile: path("--profile"),
        cloud_profile: text("--cloud-profile"),
        cdp_url: text("--cdp-url"),
        cdp_port: parsed.value("--cdp-port").and_then(py_int),
        attach: parsed.flag("--attach"),
        target_match: text("--target-match"),
        foreground: parsed.flag("--foreground"),
        proxy_country: parsed.value("--proxy-country").and_then(|value| fastbrowse_run::country_code(value).ok()),
        no_proxy: parsed.flag("--no-proxy"),
        viewport: parsed.value("--viewport").and_then(|value| parse_viewport(value).ok()),
        cloud_region: parsed.value("--cloud-region").and_then(|value| cloud_region_value(value).ok()),
        cloud_allow_resizing: parsed.flag("--cloud-allow-resizing"),
        cloud_network_policy_id: text("--cloud-network-policy-id"),
        no_cloud_solve_captchas: parsed.flag("--no-cloud-solve-captchas"),
        no_cloud_pdf_renderer: parsed.flag("--no-cloud-pdf-renderer"),
        cloud_timeout_minutes: parsed.value("--cloud-timeout-minutes").and_then(py_int),
        cloud_extension: parsed.all("--cloud-extension").to_vec(),
        authorize: parsed.flag("--authorize"),
        secret: parsed.all("--secret").iter().filter_map(|value| options::scoped_secret(value).ok()).collect(),
        bitwarden: text("--bitwarden"),
        input: parsed.all("--input").iter().filter_map(|value| named_input(value).ok()).collect(),
        file: parsed.all("--file").iter().map(PathBuf::from).collect(),
        max_steps: parsed.value("--max-steps").and_then(py_int),
        max_dollars: parsed.value("--max-dollars").and_then(py_float),
        max_seconds: parsed.value("--max-seconds").and_then(py_float),
        max_llm_calls: parsed.value("--max-llm-calls").and_then(py_int),
        max_jev_calls: parsed.value("--max-jev-calls").and_then(py_int),
        output_schema: path("--output-schema"),
        allowed_origin: parsed.all("--allowed-origin").to_vec(),
        downloads: path("--downloads"),
        json: parsed.flag("--json"),
        record: path("--record"),
        fetch: parsed.flag("--fetch"),
        browser: parsed.flag("--browser"),
        extension: parsed.flag("--extension"),
        extension_browser: text("--extension-browser"),
        open_chrome: parsed.flag("--open-chrome"),
        trace: text("--trace"),
        cursor: cursor_choice(parsed.flag("--cursor"), parsed.flag("--no-cursor")),
    })
}

/// The files `--file` names, each under its own file name, with their bytes read by `read_attachments`. A task can only
/// name a path, and a run had no way to put that file in a page's file input, so an upload it was asked for stopped
/// `stuck` (#878).
fn attachments(paths: &[PathBuf]) -> Result<Vec<RunAttachment>, ConfigurationError> {
    paths
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| ConfigurationError(format!("--file {} names no file", path.display())))?;
            // The type a browser's own file picker would give: by extension, and none for one it does not know.
            let mime_type = mime_guess::from_path(path).first_raw().unwrap_or_default().to_owned();
            Ok(RunAttachment { name, mime_type, content: Base64Bytes(Vec::new()) })
        })
        .collect()
}

/// Read the bytes of the files `paths` names into `attachments`, once the run is known to take them: read first, a
/// `--fetch` run named a missing file instead of the conflict, and a named pipe blocked it before any check.
fn read_attachments(attachments: &mut [RunAttachment], paths: &[PathBuf]) -> Result<(), ConfigurationError> {
    for (attachment, path) in attachments.iter_mut().zip(paths) {
        let content = std::fs::read(path)
            .map_err(|error| ConfigurationError(format!("--file cannot read {}: {error}", path.display())))?;
        attachment.content = Base64Bytes(content);
    }
    // Every upload past the limit fails, so a run given more would only spend its steps on uploads that cannot land.
    let total: usize = attachments.iter().map(|attachment| attachment.content.0.len()).sum();
    let limit = Config::default().max_upload_bytes;
    if total as i64 > limit {
        return Err(ConfigurationError(format!("--file totals {total} bytes, over the {limit} byte upload limit")));
    }
    Ok(())
}

/// The JSON Schema object `--output-schema` names, read now so a bad file fails before a browser is opened.
pub(crate) fn output_schema(
    path: &std::path::Path,
) -> Result<serde_json::Map<String, serde_json::Value>, ConfigurationError> {
    let refuse = |why: String| ConfigurationError(format!("--output-schema {}: {why}", path.display()));
    let text = std::fs::read_to_string(path).map_err(|error| refuse(error.to_string()))?;
    match serde_json::from_str(&text).map_err(|error| refuse(error.to_string()))? {
        serde_json::Value::Object(schema) => Ok(schema),
        _ => Err(refuse("expected a JSON Schema object".into())),
    }
}

/// `NAME=VALUE`, the value taken as given, `=` and all.
fn named_input(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((name, input)) if !name.trim().is_empty() => Ok((name.trim().to_string(), input.to_string())),
        _ => Err(format!("expected NAME=VALUE, got {}", fastbrowse_core::py::text::repr(value))),
    }
}

fn cloud_region_value(value: &str) -> Result<CloudRegion, String> {
    CloudRegion::parse(&value.trim().to_ascii_lowercase())
        .ok_or_else(|| format!("{} is not a cloud region: expected us or eu", fastbrowse_core::py::text::repr(value)))
}

fn viewport_value(value: &str) -> Result<(), String> {
    parse_viewport(value).map(|_| ()).map_err(|error| error.to_string())
}

fn parse_viewport(value: &str) -> Result<(u32, u32), &'static str> {
    let Some((width, height)) = value.split_once('x') else { return Err("expected WIDTHxHEIGHT") };
    let width = width.parse().map_err(|_| "expected WIDTHxHEIGHT")?;
    let height = height.parse().map_err(|_| "expected WIDTHxHEIGHT")?;
    if width == 0 || height == 0 {
        return Err("expected WIDTHxHEIGHT greater than zero");
    }
    Ok((width, height))
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod viewport_tests {
    use super::*;

    /// A file no upload can carry is refused when the run starts, not after it spends its steps (#878).
    #[test]
    fn a_file_over_the_upload_limit_or_without_a_name_is_refused_at_start() {
        let dir = std::env::temp_dir().join(format!("fastbrowse-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        std::fs::File::create(&big).unwrap().set_len(Config::default().max_upload_bytes as u64 + 1).unwrap();
        let paths = std::slice::from_ref(&big);
        let mut named = attachments(paths).unwrap();
        assert!(read_attachments(&mut named, paths).unwrap_err().0.contains("upload limit"));
        assert!(attachments(&[PathBuf::from("..")]).unwrap_err().0.contains("names no file"));
        std::fs::remove_file(&big).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    fn args(value: &str) -> Vec<String> {
        vec!["read".into(), "--local".into(), "--viewport".into(), value.into()]
    }

    #[test]
    fn viewport_flag_parses_typed_dimensions() {
        assert_eq!(parse(&args("640x480"), &Build::default()).unwrap().viewport, Some((640, 480)));
    }

    #[test]
    fn viewport_flag_rejects_malformed_and_zero_dimensions() {
        for value in ["640", "0x480", "640x0", "640by480"] {
            assert!(parse(&args(value), &Build::default()).is_err(), "{value}");
        }
    }
}

/// Values read now, so a missing one fails before a browser is opened.
///
/// The scope is never taken from wherever the run has got to: a credential that followed the browser would be typed
/// on any origin a redirect, an ad frame or a link on a compromised page led to. `NAME=ENV_VAR@https://host` states the
/// scope per secret and needs no `--start`; a secret that states none takes the start origin, and one with neither is
/// refused. `--bitwarden` still needs `--start`: the vault item is matched by origin.
pub fn secrets(
    pairs: &[(String, String, Option<String>)],
    bitwarden: Option<&str>,
    start: Option<&str>,
    environ: &HashMap<String, String>,
) -> Result<Option<ScopedSecrets>, ConfigurationError> {
    let mut problems = Vec::new();
    let missing = options::unset_variables(pairs, environ);
    if !missing.is_empty() {
        problems.push(format!("--secret names unset variables: {}", missing.join(", ")));
    }
    let unscoped: Vec<&str> =
        pairs.iter().filter(|(_, _, origin)| origin.is_none()).map(|(name, _, _)| name.as_str()).collect();
    if start.is_none() {
        if !unscoped.is_empty() {
            problems.push(format!(
                "--secret needs an origin for {}: give --start, or NAME=ENV_VAR@https://host",
                unscoped.join(", ")
            ));
        }
        if bitwarden.is_some() {
            problems.push("--bitwarden needs --start: the vault item is matched against its origin".into());
        }
    }
    if !problems.is_empty() {
        return Err(ConfigurationError(problems.join("; ")));
    }
    let fallback = start.map(origin_of);
    let mut scoped: IndexMap<String, (SecretValue, Vec<String>)> = IndexMap::new();
    for (name, variable, origin) in pairs {
        let Some(origin) = origin.clone().or_else(|| fallback.clone()) else {
            // Unreachable while the guard above stands, and here so that relaxing that guard cannot silently produce a
            // secret with no scope, which `per_secret` would then hold for nobody rather than refuse.
            return Err(ConfigurationError(format!("--secret {name} has no origin to be typed on")));
        };
        scoped.insert(name.clone(), (SecretValue::Plain(environ[variable].clone()), vec![origin]));
    }
    if let (Some(item), Some(start)) = (bitwarden, start) {
        let origin = origin_of(start);
        let vault = bitwarden::login(item, &origin).map_err(|error| ConfigurationError(error.0))?;
        let declared: IndexMap<String, SecretValue> =
            scoped.iter().map(|(name, (value, _))| (name.clone(), value.clone())).collect();
        options::merged_secrets(&declared, &vault).map_err(ConfigurationError)?;
        for (name, value) in vault {
            scoped.insert(name, (value, vec![origin.clone()]));
        }
    }
    Ok((!scoped.is_empty()).then(|| ScopedSecrets::per_secret(scoped)))
}

/// The run's limits, with a rejected one refused the way every other bad flag is, as a configuration error.
fn limits(args: &Args) -> Result<Limits, ConfigurationError> {
    let counts = [
        ("--max-steps", args.max_steps),
        ("--max-llm-calls", args.max_llm_calls),
        ("--max-jev-calls", args.max_jev_calls),
    ];
    let amounts = [("--max-dollars", args.max_dollars), ("--max-seconds", args.max_seconds)];
    let bad: Vec<&str> = counts
        .iter()
        .filter(|(_, value)| value.is_some_and(|value| value <= 0))
        .map(|(flag, _)| *flag)
        .chain(
            amounts
                .iter()
                .filter(|(_, value)| value.is_some_and(|value| value.is_nan() || value <= 0.0))
                .map(|(flag, _)| *flag),
        )
        .collect();
    if !bad.is_empty() {
        return Err(ConfigurationError(format!("{} must be greater than zero", bad.join(", "))));
    }
    Ok(Limits {
        max_steps: args.max_steps.or(Limits::default().max_steps),
        max_dollars: args.max_dollars,
        max_seconds: args.max_seconds,
        max_llm_calls: args.max_llm_calls,
        max_jev_calls: args.max_jev_calls,
    })
}

/// Prints each step and the live view to stderr as the run goes, keeping the live view for `--json` too: printed only
/// to stderr, a caller reading the result on stdout never had it.
fn progress(
    streams: Streams,
    steps: Arc<std::sync::atomic::AtomicUsize>,
    live: Arc<std::sync::Mutex<Option<String>>>,
) -> fastbrowse_core::models::EventHandler {
    Arc::new(move |event: Event| {
        let streams = streams.clone();
        let steps = steps.clone();
        let live = live.clone();
        Box::pin(async move {
            match event {
                Event::Browser(browser) => {
                    // The run withholds a view it may not give, so an event with one may show it.
                    if let Some(live_url) = browser.live_url.filter(|url| !url.is_empty()) {
                        streams.eprint(&format!("  watch live: {live_url}"));
                        *live.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(live_url);
                    }
                }
                Event::Step(event) => {
                    steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let step = &event.step;
                    let label = options::step_label(step);
                    streams.eprint(&format!("  {:>2} {label} -> {}", step.index, step.outcome.as_str()));
                }
                Event::BrowserWarning(_) | Event::ImagesHeld(_) => {}
            }
        })
    })
}

const OWN_CHROME: &str = "https://github.com/agent-labs-dev/fastbrowse/blob/main/docs/cli.md#a-profile-of-its-own";

/// The exit code of a run that got as far as starting, or the configuration error that stopped it.
pub async fn run(args: &Args, context: &Context) -> Result<i32, ConfigurationError> {
    if args.hosted {
        return crate::hosted::run(args, context).await;
    }
    let explicit_extension = args.extension || args.extension_browser.is_some();
    let extension = explicit_extension || (!args.cloud && !args.fetch);
    if args.cloud {
        // `--attach` and `--target-match` pick a tab in a browser already running, which a cloud run never has.
        // Name only the flags given: a list of every incompatible flag points at ones the user never passed.
        let given: Vec<&str> = [
            (args.headed, "--headed"),
            (args.profile.is_some(), "--profile"),
            (args.cdp_url.is_some(), "--cdp-url"),
            (args.cdp_port.is_some(), "--cdp-port"),
            (args.fetch, "--fetch"),
            (args.extension, "--extension"),
            (args.extension_browser.is_some(), "--extension-browser"),
            (args.attach, "--attach"),
            (args.target_match.is_some(), "--target-match"),
            (args.open_chrome, "--open-chrome"),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect();
        if !given.is_empty() {
            return Err(ConfigurationError(format!("--cloud cannot be combined with {}", given.join(", "))));
        }
    }
    if args.fetch && args.open_chrome {
        return Err(ConfigurationError(
            "--fetch starts no browser, so it cannot be combined with --open-chrome".into(),
        ));
    }
    let cdp_port = args
        .cdp_port
        .map(|port| {
            u16::try_from(port)
                .map_err(|_| ConfigurationError(format!("--cdp-port expects a port from 1 to 65535, got {port}")))
        })
        .transpose()?;
    let cloud_timeout_minutes = args
        .cloud_timeout_minutes
        .map(|minutes| {
            u32::try_from(minutes).map_err(|_| {
                ConfigurationError(format!("--cloud-timeout-minutes must be between 1 and 240, got {minutes}"))
            })
        })
        .transpose()?;
    let limits = limits(args)?;
    let settings = (context.settings)()?;
    let chrome = if args.cloud {
        None
    } else {
        // An existing browser cannot take launch options, and a browserless run has no window to shape.
        (args.headed || args.profile.is_some()).then(|| LocalChrome {
            binary: None,
            headed: args.headed,
            profile: args.profile.clone(),
        })
    };
    let mut task = RunTask {
        task: args.task.clone(),
        start: args.start.clone(),
        context: args.context.clone(),
        limits: Some(limits),
        authorization: Some(Authorization { irreversible_actions: args.authorize }),
        downloads: args.downloads.clone(),
        record: args.record.clone(),
        inputs: (!args.input.is_empty()).then(|| args.input.iter().cloned().collect()),
        attachments: attachments(&args.file)?,
        cursor: args.cursor,
        local: args.local && !extension,
        chrome,
        cloud_profile: args.cloud_profile.clone(),
        cdp_url: args.cdp_url.clone(),
        cdp_port,
        attach: args.attach,
        target_match: args.target_match.clone(),
        foreground: args.foreground,
        viewport: args.viewport,
        proxy_country: args.proxy_country.clone(),
        cloud_no_proxy: args.no_proxy,
        cloud_region: args.cloud_region,
        cloud_allow_resizing: args.cloud_allow_resizing,
        cloud_network_policy_id: args.cloud_network_policy_id.clone(),
        cloud_solve_captchas: args.no_cloud_solve_captchas.then_some(false),
        cloud_pdf_renderer_enabled: args.no_cloud_pdf_renderer.then_some(false),
        cloud_timeout_minutes,
        cloud_extensions: args.cloud_extension.clone(),
        fetch: args.fetch,
        browser: args.browser,
        extension,
        extension_browser: args.extension_browser.clone(),
        output_schema: args.output_schema.as_deref().map(output_schema).transpose()?,
        allowed_origins: (!args.allowed_origin.is_empty()).then(|| args.allowed_origin.clone()),
        ..RunTask::default()
    };
    let secrets_given = !args.secret.is_empty() || args.bitwarden.is_some();
    fastbrowse_run::check_named(&task, secrets_given, &|field| flag_name(field, args)).map_err(|refusal| {
        // Dropping --profile or --headed leaves the run in the person's own Chrome, and a cloud browser cannot reach
        // localhost, so the refusal alone left a caller who needs a separate browser with no way forward (#1842).
        let own_chrome = refusal.drop.iter().any(|field| matches!(field, Field::ChromeHeaded | Field::ChromeProfile));
        let error = refusal.error;
        ConfigurationError(if own_chrome {
            format!(
                "{error}. For a separate local Chrome, headless with its own profile, use the Python SDK: {OWN_CHROME}"
            )
        } else {
            error.to_string()
        })
    })?;
    read_attachments(&mut task.attachments, &args.file)?;
    // Check secrets before browser setup so a missing credential names what the operator needs to supply.
    let secrets = secrets(&args.secret, args.bitwarden.as_deref(), args.start.as_deref(), &context.environ)?;
    let browser_api_key = options::environment(&task, &settings)?;
    if args.open_chrome {
        let binary = settings.local_chrome().binary;
        match crate::open_chrome::open(&context.environ, binary.as_deref(), args.extension_browser.as_deref()).await? {
            Opened::Connected => context.streams.eprint("  opened Chrome; its extension connected"),
            Opened::NotConnected => context.streams.eprint("  opened Chrome; its extension did not connect"),
            Opened::Nothing => {}
        }
    }
    // Every local run writes its own trace, kept only when it ends short of complete, so a failure nobody traced can
    // still be read afterwards (#1414). It starts after the last check that can refuse the run, so a refused run
    // leaves no file behind that nothing names.
    let kept = crate::kept_trace::directory(args.trace.as_deref(), &context.environ)
        .and_then(|directory| crate::kept_trace::KeptTrace::start(&directory));
    if let Some(kept) = &kept {
        kept.trace().event("build", || context.build.fields());
        *context.kept_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kept.path().to_owned());
    }
    let mut pending = crate::stats::Pending::start(&context.environ);
    let live_url: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
    let host = Host {
        browser_api_key,
        settings: Some(settings),
        secrets: secrets.map(|secrets| Arc::new(secrets) as _),
        on_event: Some(progress(context.streams.clone(), pending.steps(), live_url.clone())),
        http: kept.as_ref().map(|kept| fastbrowse_clients::http::Http::hyper().with_trace(kept.trace())),
        ..Host::default()
    };
    let outcome = context.runner.run(task, host).await;
    pending.stop();
    let status = outcome.as_ref().ok().map(|result| result.status);
    let trace = kept.and_then(|kept| kept.finish(status));
    *context.kept_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let mut result = match outcome {
        Ok(result) => result,
        // Stopped from the browser: the extension's Stop, Cancel on Chrome's debugging bar, or the user closing the
        // run's last tab. The reason says which.
        Err(RunError::Cancelled(receipt)) => fastbrowse_core::models::RunResult {
            status: Status::Cancelled,
            ..options::cancelled_result("Cancelled", receipt.why().to_owned(), receipt)
        },
        Err(RunError::AfterSpending { error, receipt }) => {
            options::cancelled_result(error.failure_kind(), error.to_string(), receipt)
        }
        // Reported here rather than through `main`, which no longer has the kept trace's path to name.
        Err(error) => {
            let message = error.to_string();
            let result = options::error_result(error.failure_kind(), &message);
            pending.record(&result);
            return Ok(fail(args, context, &message, trace.as_deref()));
        }
    };
    // The opt-in local log, appended before anything is printed so a crash in reporting still leaves the run counted.
    pending.record(&result);
    if result.status == Status::NeedsLogin {
        result.error = Some(format!(
            "{}. Pass --secret NAME=ENV_VAR@https://host with the password in that environment variable; credentials \
             in task text are not used.{}",
            result.error.as_deref().unwrap_or("Sign-in credentials required"),
            if extension { "" } else { " Or pass --extension to run in your own Chrome, where you are signed in." }
        ));
    }
    let streams = &context.streams;
    if args.json {
        let live_url = live_url.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let dumped = json_result(&result, live_url.as_deref(), trace.as_deref(), &context.build);
        streams.print(&json::write(&dumped, Style::PYDANTIC.indented(2)));
    } else {
        // A local LLM endpoint reports no price, and printing only the priced lines would read as the whole bill. Each
        // line left out is named by what it is: a cloud proxy settles after the run returns, and calling it "calls with
        // no reported cost" sent a reader looking for unpriced model calls that were not there (#1637).
        let mut spend = format!("${:.4}", result.cost.known_dollars());
        for (basis, missing) in
            [(CostBasis::Unknown, "no reported cost for"), (CostBasis::Unsettled, "not yet settled:")]
        {
            let mut labels: Vec<String> = Vec::new();
            for line in result.cost.lines.iter().filter(|line| line.basis == basis) {
                let label = line.label();
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
            if !labels.is_empty() {
                spend.push_str(&format!(", {missing} {}", labels.join(", ")));
            }
        }
        streams.print(&format!("{} ({spend}, {} steps)", result.status.as_str(), result.steps.len()));
        // A run that stopped short can carry both: why it stopped, and what it had read by then.
        let data = (!result.data.is_null()).then(|| json::write(&result.data, Style::PYDANTIC.indented(2)));
        let parts: Vec<&str> = [result.error.as_deref(), result.answer.as_deref(), data.as_deref()]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect();
        streams.print(&parts.join("\n\n"));
    }
    if let Some(frame) = &result.final_frame {
        match options::keep_screenshot(frame, args.downloads.as_deref()) {
            Ok(path) => streams.eprint(&format!("  screenshot: {}", path.display())),
            Err(error) => streams.eprint(&format!("  screenshot not kept: {error}")),
        }
    }
    if let Some(path) = &trace {
        streams.eprint(&format!("  trace: {}", path.display()));
    }
    if args.record.is_some() {
        if result.recordings.is_empty() {
            streams.eprint("  not recorded");
        } else {
            let paths: Vec<String> = result.recordings.iter().map(|path| path.display().to_string()).collect();
            streams.eprint(&format!("  recorded: {}", paths.join(", ")));
        }
    }
    Ok(exit_code(result.status))
}

/// What a command learns from how it was started, before it says anything about it: every argument and every value of
/// the environment and of the `.env` file the settings are read from, each read as one whole address, and counted
/// among the live runs so a log line is masked by them too. A usage error, a refusal or a settings error quotes them,
/// and masked after the fact by structure alone, a password holding a quote was printed whole (#1381). Every entry the
/// binary has (the CLI, `fastbrowse serve`, `fastbrowse-mcp` and the subcommands) learns through this one path; when
/// only the CLI did, `fastbrowse-mcp --port 'https://ops:pw"x@h/'` printed the password.
pub struct Invocation(Arc<Mutex<fastbrowse_core::safety::Redactor>>);

impl Invocation {
    pub fn learn(argv: &[String], environ: &HashMap<String, String>) -> Invocation {
        let dotenv =
            fastbrowse_clients::environment::dotenv().map(|text| fastbrowse_clients::environment::parse_dotenv(&text));
        let dotenv: Vec<String> = dotenv.unwrap_or_default().into_iter().map(|(_, value)| value).collect();
        let environment: Vec<&String> = environ.values().collect();
        let learnt =
            Arc::new(Mutex::new(fastbrowse_core::safety::learnt(&serde_json::json!([argv, environment, dotenv]))));
        fastbrowse_core::safety::live(&learnt);
        Invocation(learnt)
    }

    pub fn mask(&self, text: &str) -> String {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).mask(text)
    }
}

/// What follows the `serve` check: parse, run, and report a configuration error on both streams when `--json`
/// was asked for, so a caller parsing stdout still gets a result.
pub async fn main(argv: &[String], context: &Context) -> i32 {
    let invocation = Invocation::learn(argv, &context.environ);
    let masked = |text: &str| invocation.mask(text);
    let args = match parse(argv, &context.build) {
        Ok(args) => args,
        Err(Exit::Print(text)) => {
            let mut out = context.streams.out.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = out.write_all(masked(&text).as_bytes()).and_then(|()| out.flush());
            return 0;
        }
        Err(Exit::Usage(text)) => {
            let mut err = context.streams.err.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = err.write_all(masked(&text).as_bytes()).and_then(|()| err.flush());
            return 2;
        }
    };
    let destination = args.trace.as_deref().or(context.environ.get(TRACE_ENV).map(String::as_str));
    if let Some(destination) = destination
        && let Err(error) = trace_to(Some(destination))
    {
        context.streams.eprint(&masked(&format!("fastbrowse: cannot write the trace to {destination}: {error}")));
        return 1;
    }
    Trace::disabled().event("build", || context.build.fields());
    match run(&args, context).await {
        Ok(code) => code,
        Err(error) => fail(&args, context, &masked(&error.0), None),
    }
}

/// Report a run that produced no result, naming the trace it kept, and return the exit code.
fn fail(args: &Args, context: &Context, message: &str, trace: Option<&Path>) -> i32 {
    if args.json {
        context.streams.print(&json::write(
            &json_result(&options::error_result("Configuration", message), None, trace, &context.build),
            Style::PYDANTIC.indented(2),
        ));
    }
    context.streams.eprint(&format!("fastbrowse: {message}"));
    if let Some(path) = trace {
        context.streams.eprint(&format!("  trace: {}", path.display()));
    }
    1
}

/// The result `--json` prints: its total cost beside its status, as the plain output and the MCP result give it, since
/// a caller otherwise summed the cost lines itself (#1342), the cloud browser's live view when the run gave one, and the
/// build that produced it, so a result file names its commit.
fn json_result(
    result: &fastbrowse_core::models::RunResult,
    live_url: Option<&str>,
    trace: Option<&std::path::Path>,
    build: &Build,
) -> serde_json::Value {
    let mut fields = serde_json::Map::new();
    let serde_json::Value::Object(dumped) = result.dump() else { return result.dump() };
    for (name, value) in dumped {
        let status = name == "status";
        fields.insert(name, value);
        if status {
            fields.insert("dollars".into(), fastbrowse_core::py::round(result.cost.known_dollars(), 6).into());
            fields.insert("cost_complete".into(), (!result.cost.has_unknown()).into());
        }
    }
    if let Some(live_url) = live_url {
        fields.insert("live_url".into(), live_url.into());
    }
    if let Some(trace) = trace {
        fields.insert("trace".into(), trace.display().to_string().into());
    }
    fields.insert("build".into(), build.fields().into());
    fields.into()
}

/// The flags the user typed for a run option a refusal names. Several flags can set one option (`--extension`,
/// `--extension-browser` and `--local`; `--secret` and `--bitwarden`), so the ones passed are the ones named; an option
/// with no flag keeps its SDK name.
fn flag_name(field: Field, args: &Args) -> String {
    let flags: Vec<&str> = match field {
        Field::Fetch => vec!["--fetch"],
        Field::Browser => vec!["--browser"],
        Field::Local => vec!["--local"],
        Field::Chrome => [(args.headed, "--headed"), (args.profile.is_some(), "--profile")]
            .into_iter()
            .filter_map(|(given, flag)| given.then_some(flag))
            .collect(),
        Field::ChromeHeaded => vec!["--headed"],
        Field::ChromeProfile => vec!["--profile"],
        Field::CloudProfile => vec!["--cloud-profile"],
        Field::CdpUrl => vec!["--cdp-url"],
        Field::CdpPort => vec!["--cdp-port"],
        Field::Attach => vec!["--attach"],
        Field::TargetMatch => vec!["--target-match"],
        Field::Foreground => vec!["--foreground"],
        Field::ProxyCountry => vec!["--proxy-country"],
        Field::CloudNoProxy => vec!["--no-proxy"],
        Field::CloudRegion => vec!["--cloud-region"],
        Field::CloudAllowResizing => vec!["--cloud-allow-resizing"],
        Field::CloudNetworkPolicyId => vec!["--cloud-network-policy-id"],
        Field::CloudSolveCaptchas => vec!["--no-cloud-solve-captchas"],
        Field::CloudPdfRendererEnabled => vec!["--no-cloud-pdf-renderer"],
        Field::CloudExtensions => vec!["--cloud-extension"],
        Field::CloudTimeoutMinutes => vec!["--cloud-timeout-minutes"],
        Field::Viewport => vec!["--viewport"],
        Field::Record => vec!["--record"],
        Field::Cursor => vec!["--cursor"],
        Field::Downloads => vec!["--downloads"],
        // Without `--cloud` or `--fetch` the CLI drives the extension whatever was passed, and `--local` means it too.
        Field::Extension => {
            let chose: Vec<&str> = [
                (args.extension, "--extension"),
                (args.extension_browser.is_some(), "--extension-browser"),
                (args.local, "--local"),
            ]
            .into_iter()
            .filter_map(|(given, flag)| given.then_some(flag))
            .collect();
            if chose.is_empty() {
                return "a run without --cloud".into();
            }
            chose
        }
        Field::Inputs => vec!["--input"],
        Field::Attachments => vec!["--file"],
        Field::Authorization => vec!["--authorize"],
        Field::Secrets => [(!args.secret.is_empty(), "--secret"), (args.bitwarden.is_some(), "--bitwarden")]
            .into_iter()
            .filter_map(|(given, flag)| given.then_some(flag))
            .collect(),
        Field::Launch | Field::ChromeBinary | Field::CloudMetadata => vec![],
        Field::AllowedOrigins => vec!["--allowed-origin"],
    };
    if flags.is_empty() { field.sdk_name().to_string() } else { flags.join(", ") }
}
