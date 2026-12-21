//! The CLI's flags, its preflight errors on both streams, and its exit codes, with `run_task`
//! replaced by a recorder.

mod common;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use common::{Call, Recorder, browser_event, isolated_binary, model_settings, result};
use fastbrowse_cli::cli::{self, Build, Context, Streams};
use fastbrowse_cli::runner::{Host, RunError, RunTask, Runner};
use fastbrowse_clients::environment::{Secret, Settings};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{CostBasis, CostBreakdown, CostComponent, CostLine, RunResult, Status};
use serde_json::Value;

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

/// One CLI invocation: what it wrote to each stream, its exit code, and the run it started, if any.
struct Ran {
    out: String,
    err: String,
    code: i32,
    call: Option<Call>,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).expect("a JSON result on stdout")
    }
}

/// Pinned to config-file-free settings, so a checkout's `.env` cannot add a profile the guards would read.
async fn cli_with(argv: &[&str], settings: Settings, environ: &[(&str, &str)], answer: RunResult) -> Ran {
    cli_built(argv, settings, environ, answer, Build::default()).await
}

async fn cli_built(
    argv: &[&str],
    settings: Settings,
    environ: &[(&str, &str)],
    answer: RunResult,
    build: Build,
) -> Ran {
    let recorder = Recorder { result: Some(answer), ..Recorder::default() };
    let ran = cli_run_by(argv, settings, environ, recorder.runner(), build).await;
    Ran { call: recorder.calls().pop(), ..ran }
}

/// One invocation run by `runner`, which records no call.
async fn cli_run_by(
    argv: &[&str],
    settings: Settings,
    environ: &[(&str, &str)],
    runner: Arc<dyn Runner>,
    build: Build,
) -> Ran {
    let (out, err) = (Buffer::default(), Buffer::default());
    let context = Context {
        runner,
        settings: Arc::new(move || Ok(settings.clone())),
        environ: environ.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>(),
        streams: Streams { out: Arc::new(Mutex::new(out.clone())), err: Arc::new(Mutex::new(err.clone())) },
        build,
        kept_at: Default::default(),
        holds: Default::default(),
    };
    let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
    let code = cli::main(&argv, &context).await;
    Ran { out: out.text(), err: err.text(), code, call: None }
}

async fn cli(argv: &[&str]) -> Ran {
    cli_with(argv, model_settings(), &[], RunResult { answer: Some("ok".into()), ..result(Status::Complete) }).await
}

#[tokio::test]
async fn test_the_version_and_the_json_result_name_the_commit_that_ran() {
    let sha = "e1d478b".to_string() + &"0".repeat(33);
    let built = Build { git_sha: Some(sha.clone()), git_dirty: Some(true), ..Default::default() };
    let answer = || RunResult { answer: Some("ok".into()), ..result(Status::Complete) };
    let version = cli_built(&["--version"], model_settings(), &[], answer(), built.clone()).await;
    assert_eq!(version.out, format!("fastbrowse {} (e1d478b, dirty)\n", env!("CARGO_PKG_VERSION")));
    let ran = cli_built(&["t", "--json"], model_settings(), &[], answer(), built).await;
    assert_eq!(
        ran.json()["build"],
        serde_json::json!({"fastbrowse_version": env!("CARGO_PKG_VERSION"), "git_sha": sha, "git_dirty": true})
    );
    // A release knows only its version, and says so rather than naming a commit.
    let release = cli(&["--version"]).await;
    assert_eq!(release.code, 0);
    assert_eq!(release.out, format!("fastbrowse {}\n", env!("CARGO_PKG_VERSION")));
    assert_eq!(cli(&["t", "--json"]).await.json()["build"]["git_sha"], Value::Null);
}

#[tokio::test]
async fn test_a_preflight_error_under_json_still_leaves_a_result_on_stdout() {
    let ran = cli(&["t", "--start", "https://example.com", "--json", "--secret", "p=NOT_SET"]).await;
    let result = ran.json();
    assert_eq!(result["status"], "error");
    assert!(result["answer"].is_null() && result["steps"] == serde_json::json!([]));
    assert!(result["error"].as_str().unwrap().contains("NOT_SET"));
    assert!(ran.err.contains("NOT_SET"));
    assert_eq!(ran.code, 1);
}

#[tokio::test]
async fn test_cloud_v4_flags_reach_run_task_and_validate_conflicts() {
    let policy = "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f";
    let ext_a = "11111111-2222-4333-8444-555555555555";
    let ext_b = "22222222-2222-4222-8222-222222222222";
    let mut settings = model_settings();
    settings.browser_use_api_key = Some(Secret::new("bu-key"));
    let ran = cli_with(
        &[
            "t",
            "--cloud",
            "--cloud-region",
            "eu",
            "--cloud-allow-resizing",
            "--cloud-network-policy-id",
            policy,
            "--no-cloud-solve-captchas",
            "--no-cloud-pdf-renderer",
            "--no-proxy",
            "--cloud-timeout-minutes",
            "90",
            "--cloud-extension",
            ext_a,
            "--cloud-extension",
            ext_b,
        ],
        settings.clone(),
        &[],
        RunResult { answer: Some("ok".into()), ..result(Status::Complete) },
    )
    .await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    let task = &ran.call.expect("recorded run").task;
    assert_eq!(task.cloud_region, Some(fastbrowse_core::models::CloudRegion::Eu));
    assert!(task.cloud_allow_resizing);
    assert_eq!(task.cloud_network_policy_id.as_deref(), Some(policy));
    assert_eq!(task.cloud_solve_captchas, Some(false));
    assert_eq!(task.cloud_pdf_renderer_enabled, Some(false));
    assert!(task.cloud_no_proxy);
    assert_eq!(task.cloud_timeout_minutes, Some(90));
    assert_eq!(task.cloud_extensions, vec![ext_a.to_owned(), ext_b.to_owned()]);

    let clash = cli_with(
        &["t", "--cloud", "--no-proxy", "--proxy-country", "uk"],
        settings.clone(),
        &[],
        RunResult { answer: Some("ok".into()), ..result(Status::Complete) },
    )
    .await;
    assert_eq!(clash.code, 1);
    assert!(clash.err.contains("--no-proxy") && clash.err.contains("--proxy-country"), "{}", clash.err);

    let local_clash = cli(&["t", "--cloud-region", "eu"]).await;
    assert_eq!(local_clash.code, 1);
    assert!(local_clash.err.contains("--cloud-region"), "{}", local_clash.err);

    let hosted_clash = cli(&["t", "--hosted", "--cloud-region", "eu", "--no-proxy"]).await;
    assert_eq!(hosted_clash.code, 1);
    assert!(
        hosted_clash.err.contains("--cloud-region") && hosted_clash.err.contains("--no-proxy"),
        "{}",
        hosted_clash.err
    );
}

#[tokio::test]
async fn test_a_preflight_error_without_json_writes_nothing_to_stdout() {
    let ran = cli(&["t", "--start", "https://example.com", "--secret", "p=NOT_SET"]).await;
    assert_eq!(ran.out, "");
    assert_eq!(ran.err, "fastbrowse: --secret names unset variables: NOT_SET\n");
}

#[tokio::test]
async fn test_a_limit_argparse_accepts_but_the_run_cannot_use_is_refused_as_a_configuration_error() {
    for (flag, value) in [
        ("--max-steps", "0"),
        ("--max-dollars", "-1"),
        ("--max-seconds", "0"),
        ("--max-seconds", "nan"),
        ("--max-dollars", "nan"),
        ("--max-llm-calls", "0"),
        ("--max-jev-calls", "-2"),
    ] {
        let ran = cli(&["t", "--start", "https://example.com", "--json", flag, value]).await;
        let result = ran.json();
        assert_eq!(result["status"], "error");
        assert!(result["error"].as_str().unwrap().contains(flag) && ran.err.contains(flag));
    }
}

/// Every limit, the output schema and the allowed origins an SDK caller can set reach the run from the CLI too.
#[tokio::test]
async fn test_the_sdk_run_options_reach_the_run_from_the_cli() {
    let dir = std::env::temp_dir().join(format!("fastbrowse-output-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("schema.json");
    std::fs::write(&schema, r#"{"type": "object", "properties": {"price": {"type": "string"}}}"#).unwrap();
    let mut answer = result(Status::Complete);
    answer.data = serde_json::json!({"price": "$3"});
    #[rustfmt::skip]
    let argv = [
        "t", "--fetch", "--start", "https://example.com",
        "--max-seconds", "30", "--max-llm-calls", "5", "--max-jev-calls", "7",
        "--output-schema", schema.to_str().unwrap(),
        "--allowed-origin", "https://example.com", "--allowed-origin", "https://cdn.example.com",
    ];
    let ran = cli_with(&argv, model_settings(), &[], answer).await;
    std::fs::remove_file(&schema).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    assert_eq!(ran.code, 0, "{}", ran.err);
    let task = ran.call.expect("a run").task;
    let limits = task.limits.unwrap();
    assert_eq!((limits.max_seconds, limits.max_llm_calls, limits.max_jev_calls), (Some(30.0), Some(5), Some(7)));
    assert_eq!(task.output_schema.unwrap()["properties"]["price"]["type"], "string");
    assert_eq!(task.allowed_origins.unwrap(), ["https://example.com", "https://cdn.example.com"]);
    // Without --json the data is printed after the status line, as JSON.
    assert!(ran.out.contains("\"price\": \"$3\""), "{}", ran.out);
}

#[tokio::test]
async fn test_an_output_schema_file_that_is_not_a_schema_object_is_refused_before_the_run() {
    let ran = cli(&["t", "--fetch", "--output-schema", "/no/such/schema.json"]).await;
    assert_eq!(ran.code, 1);
    assert!(ran.err.contains("--output-schema /no/such/schema.json"), "{}", ran.err);
    assert!(ran.call.is_none());
}

#[tokio::test]
async fn test_a_credential_without_a_start_page_is_refused_rather_than_dropped() {
    for flag in [["--secret", "p=SET"], ["--bitwarden", "vault-item"]] {
        let argv = ["t", "--json", flag[0], flag[1]];
        let ran = cli_with(&argv, model_settings(), &[("SET", "value")], result(Status::Complete)).await;
        let result = ran.json();
        assert_eq!(result["status"], "error");
        assert!(result["error"].as_str().unwrap().contains("--start") && ran.err.contains("--start"));
    }
}

#[tokio::test]
async fn extension_is_the_default_and_local_alias_without_a_chrome_binary_or_cloud_key() {
    for flags in [&[][..], &["--local"], &["--extension"], &["--local", "--extension"]] {
        let mut argv = vec!["task"];
        argv.extend_from_slice(flags);
        let settings = Settings { chrome: Some("/no/such/chrome".into()), ..model_settings() };
        let ran = cli_with(&argv, settings, &[], result(Status::Complete)).await;
        assert_eq!(ran.code, 0, "{}", ran.err);
        let call = ran.call.unwrap();
        assert!(call.task.extension && !call.task.local && call.task.chrome.is_none());
        assert!(call.host.browser_api_key.is_none());
    }
}

#[tokio::test]
async fn test_fetch_starts_no_browser_and_asks_for_no_cloud_key() {
    let ran = cli(&["t", "--start", "https://example.com", "--fetch"]).await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    let call = ran.call.unwrap();
    assert!(call.task.fetch);
    assert!(call.task.chrome.is_none() && call.host.browser_api_key.is_none());
}

#[tokio::test]
async fn test_fetch_refuses_flags_that_shape_a_browser() {
    for (flag, expected) in [
        (&["--local"][..], "--local"),
        (&["--headed"], "--headed"),
        (&["--cdp-port", "9222"], "--cdp-port"),
        (&["--target-match", "x"], "--target-match"),
        (&["--extension-browser", "Work"], "--extension-browser"),
        // Both set one option, and naming only one sent the user back for a second refusal.
        (&["--extension", "--extension-browser", "Work"], "--extension, --extension-browser"),
        (&["--cursor"], "--cursor"),
        (&["--downloads", "/tmp/d"], "--downloads"),
        // A fetched page can only follow links, so nothing it is given is ever typed, attached or submitted (#1337).
        (&["--input", "name=Ada"], "--input"),
        // A file that does not exist: read before the check, its read error was reported in place of the conflict.
        (&["--file", "/nonexistent/upload.pdf"], "--file"),
        (&["--authorize"], "--authorize"),
        // Refused before either is resolved: an unset variable or a vault lookup was reported in its place.
        (&["--secret", "p=NOT_SET"], "--secret"),
        (&["--bitwarden", "vault-item"], "--bitwarden"),
    ] {
        let mut argv = vec!["t", "--start", "https://example.com", "--fetch"];
        argv.extend_from_slice(flag);
        let ran = cli(&argv).await;
        assert!(ran.call.is_none());
        assert_eq!(
            ran.err,
            format!("fastbrowse: --fetch starts no browser, so it cannot be combined with {expected}\n")
        );
    }
}

#[tokio::test]
async fn test_browser_skips_the_read_first_and_refuses_fetch() {
    let ran = cli(&["t", "--start", "https://example.com", "--browser", "--local"]).await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    let call = ran.call.unwrap();
    assert!(call.task.browser && !call.task.fetch && call.task.extension && call.task.chrome.is_none());
    let ran = cli(&["t", "--start", "https://example.com", "--browser", "--fetch"]).await;
    assert!(ran.call.is_none());
    assert!(ran.err.contains("--fetch") && ran.err.contains("--browser"), "{}", ran.err);
}

#[tokio::test]
async fn extension_and_cloud_refusals_name_the_cli_flags() {
    for (flags, expected) in [
        (&["--headed"][..], "--headed"),
        (&["--profile", "/tmp/kept"], "--profile"),
        (&["--cdp-url", "ws://browser.test/devtools"], "--cdp-url"),
        (&["--cdp-port", "9222"], "--cdp-port"),
        (&["--cloud-profile", "prof_1"], "--cloud-profile"),
        (&["--proxy-country", "uk"], "--proxy-country"),
        (&["--viewport", "800x600"], "--viewport"),
    ] {
        let mut argv = vec!["task", "--json"];
        argv.extend_from_slice(flags);
        let ran = cli(&argv).await;
        assert!(ran.call.is_none());
        let error = ran.json()["error"].as_str().unwrap().to_string();
        // Nothing chose the extension: it is the CLI's browser whenever --cloud and --fetch are absent.
        assert!(
            error.starts_with(
                "a run without --cloud drives the browser the fastbrowse extension is connected in; drop "
            ),
            "{error}"
        );
        assert!(error.contains(expected), "{error}");
        // A refused profile or window says where a separate Chrome comes from; the link's anchor aside, the message
        // names flags, never SDK fields.
        let (refusal, pointer) = error.split_once(". For a separate local Chrome").unwrap_or((&error, ""));
        assert!(!refusal.contains('_') && !refusal.contains("chrome."), "{error}");
        assert_eq!(
            pointer.ends_with("docs/cli.md#a-profile-of-its-own"),
            expected == "--profile" || expected == "--headed"
        );
    }

    let ran = cli(&["task", "--json", "--extension-browser", "Work", "--headed"]).await;
    let error = ran.json()["error"].as_str().unwrap().to_string();
    assert!(error.starts_with(
        "--extension-browser drives the browser the fastbrowse extension is connected in; drop --headed. "
    ));

    // `--local` chose the extension, so the refusal names it rather than a flag that was never passed.
    let ran = cli(&["task", "--json", "--local", "--headed"]).await;
    let error = ran.json()["error"].as_str().unwrap().to_string();
    assert!(error.starts_with("--local drives the browser the fastbrowse extension is connected in; drop --headed. "));

    // Only the given options are named as the ones to drop: never `launch`, which the CLI has no flag for.
    let ran = cli(&["task", "--json", "--headed", "--proxy-country", "uk"]).await;
    let error = ran.json()["error"].as_str().unwrap().to_string();
    assert!(
        error.starts_with(
            "--proxy-country needs the cloud browser: drop it, or drop --headed (and FASTBROWSE_HEADED / FASTBROWSE_PROFILE). "
        ),
        "{error}"
    );

    // A refusal that does not ask for --headed or --profile to be dropped says nothing of a separate Chrome, though
    // one of them was passed.
    for argv in [
        &["task", "--json", "--headed", "--cdp-url", "ws://browser.test/devtools", "--cdp-port", "9222"][..],
        &[" ", "--json", "--headed"],
        &["task", "--json", "--fetch", "--extension", "--headed"],
    ] {
        let error = cli(argv).await.json()["error"].as_str().unwrap().to_string();
        assert!(!error.contains("docs/cli.md"), "{error}");
    }

    // A cloud run has no running browser to pick a tab in, and the CLI cannot attach over DevTools.
    for flag in [&["--attach"][..], &["--target-match", "x"]] {
        let mut argv = vec!["task", "--json", "--cloud"];
        argv.extend_from_slice(flag);
        let ran = cli(&argv).await;
        assert!(ran.call.is_none());
        assert_eq!(ran.json()["error"].as_str().unwrap(), format!("--cloud cannot be combined with {}", flag[0]));
    }
}

#[tokio::test]
async fn extension_ignores_environment_launch_defaults() {
    let settings = Settings { profile: Some("/tmp/kept".into()), headed: true, ..model_settings() };
    let ran = cli_with(&["task"], settings, &[], result(Status::Complete)).await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(ran.call.unwrap().task.extension);
}

#[test]
fn test_secret_preflight_reports_both_unset_variable_and_missing_origin() {
    let pairs = vec![("password".to_string(), "MISSING_PASSWORD".to_string(), None)];
    let error = cli::secrets(&pairs, None, None, &HashMap::new()).unwrap_err().0;
    assert!(error.contains("unset variables: MISSING_PASSWORD"));
    assert!(error.contains("origin"));
}

#[tokio::test]
async fn test_explicit_cloud_overrides_environment_profile() {
    let settings = Settings {
        profile: Some("/tmp/profile".into()),
        browser_use_api_key: Some(Secret::new("browser-key")),
        ..model_settings()
    };
    let ran = cli_with(
        &["task", "--cloud", "--cloud-profile", "signed-in", "--viewport", "800x600", "--proxy-country", "uk"],
        settings,
        &[],
        fastbrowse_cli::options::error_result("test", "test"),
    )
    .await;
    let call = ran.call.unwrap();
    assert_eq!(call.host.browser_api_key.as_deref(), Some("browser-key"));
    assert!(call.task.chrome.is_none() && !call.task.extension);
}

#[tokio::test]
async fn test_cli_login_and_blocked_have_distinct_exit_codes() {
    let mut codes = Vec::new();
    for status in [Status::NeedsLogin, Status::Blocked] {
        let answer = RunResult { status, ..fastbrowse_cli::options::error_result("test", "test") };
        codes.push(cli_with(&["task", "--local"], model_settings(), &[], answer).await.code);
    }
    assert_eq!(codes, [4, 6]);
}

#[tokio::test]
async fn test_login_advice_is_added_only_to_cli_output() {
    let answer =
        RunResult { status: Status::NeedsLogin, ..fastbrowse_cli::options::error_result("test", "Sign-in required") };
    let ran = cli_with(&["task", "--local", "--json"], model_settings(), &[], answer).await;
    assert_eq!(ran.code, 4);
    assert!(ran.json()["error"].as_str().unwrap().contains("--secret NAME=ENV_VAR@https://host"));
}

#[tokio::test]
async fn extension_can_attach_to_a_named_window() {
    let argv = ["t", "--start", "https://example.com", "--attach", "--target-match", "app", "--foreground"];
    let ran = cli(&argv).await;
    assert_eq!(ran.code, 0);
    let call = ran.call.unwrap();
    assert!(call.task.extension && call.task.cdp_port.is_none());
    assert!(call.task.attach && call.task.foreground);
    assert_eq!(call.task.target_match.as_deref(), Some("app"));
    assert!(call.host.browser_api_key.is_none());
}

#[tokio::test]
async fn named_inputs_reach_the_run_with_any_equals_sign_in_their_value() {
    let ran = cli(&["t", "--local", "--input", "person=Ada Lovelace", "--input", "query=a=b"]).await;
    assert_eq!(ran.code, 0);
    let inputs = ran.call.unwrap().task.inputs.unwrap();
    assert_eq!(inputs.get("person").map(String::as_str), Some("Ada Lovelace"));
    assert_eq!(inputs.get("query").map(String::as_str), Some("a=b"));
}

#[tokio::test]
async fn files_reach_the_run_as_attachments_under_their_file_names() {
    let dir = std::env::temp_dir().join(format!("fastbrowse-cli-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shrike_lid.png");
    std::fs::write(&path, b"lid bytes").unwrap();
    let ran = cli(&["upload shrike_lid.png", "--local", "--file", path.to_str().unwrap()]).await;
    let missing = cli(&["t", "--local", "--file", dir.join("absent.stl").to_str().unwrap()]).await;
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(ran.code, 0, "{}", ran.err);
    let attachments = ran.call.unwrap().task.attachments;
    assert_eq!(attachments.len(), 1);
    assert_eq!((attachments[0].name.as_str(), attachments[0].mime_type.as_str()), ("shrike_lid.png", "image/png"));
    assert_eq!(attachments[0].content.0, b"lid bytes");
    assert_eq!(missing.code, 1);
    assert!(missing.err.contains("--file cannot read"), "{}", missing.err);
    assert!(missing.call.is_none());
}

#[tokio::test]
async fn test_cannot_combine_cdp_url_and_cdp_port() {
    let argv = [
        "--cdp-port",
        "9222",
        "t",
        "--start",
        "https://example.com",
        "--json",
        "--cdp-url",
        "ws://browser.test/devtools",
    ];
    let ran = cli(&argv).await;
    assert!(ran.json()["error"].as_str().unwrap().contains("--cdp-url and --cdp-port both name"));
}

#[tokio::test]
async fn test_attach_uses_the_default_extension() {
    let ran = cli(&["t", "--start", "https://example.com", "--json", "--attach"]).await;
    assert_eq!(ran.code, 0, "{}", ran.err);
    let call = ran.call.unwrap();
    assert!(call.task.extension && call.task.attach);
}

/// Every entry the binary has learns its arguments before it quotes one. Only the CLI did, and `fastbrowse-mcp` and
/// `fastbrowse serve` printed a password holding a quote whole in their usage errors, since the structural scan ends
/// an address at the quote.
#[cfg(unix)]
#[test]
fn test_every_entry_masks_the_arguments_it_quotes() {
    use std::os::unix::process::CommandExt;
    let address = "https://ops:pw\"x-entry@h.test/";
    let mut mcp = isolated_binary();
    mcp.arg0("fastbrowse-mcp").args(["--port", address]);
    let mut serve = isolated_binary();
    serve.args(["serve", "--stdio", address]);
    for mut command in [mcp, serve] {
        let output = command.stdin(std::process::Stdio::null()).output().unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{err}");
        assert!(err.contains("https://ops:") && err.contains("@h.test/"), "the address is quoted: {err}");
        assert!(!err.contains("pw\"x-entry") && !err.contains("x-entry"), "{err}");
    }
}

#[test]
fn test_only_serve_as_the_first_argument_is_the_subcommand() {
    // `serve` is taken as a subcommand in one position only, so every other command line is still a task. The
    // preflight refuses a run with no model key, so a task ends as a configuration error, exit 1, where `serve` would
    // have been a usage error, exit 2.
    for argv in [
        &["serve the invoices page", "--cdp-url", "ws://b.test/x"][..],
        &["server", "--cdp-url", "ws://b.test/x"],
        &["--cdp-port", "9222", "serve"],
    ] {
        let output = isolated_binary().args(argv).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{argv:?}: {}", String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stderr).starts_with("fastbrowse: "));
    }
}

#[tokio::test]
async fn test_the_summary_line_names_each_cost_line_the_total_leaves_out() {
    // A cloud run's proxy line settles after the run returns, and the line called it "calls with no reported cost"
    // (#1637).
    for (component, basis, expected) in [
        (CostComponent::Llm, CostBasis::Metered, "($0.0020, 0 steps)"),
        (CostComponent::Llm, CostBasis::Unknown, "($0.0020, no reported cost for llm, 0 steps)"),
        (CostComponent::Proxy, CostBasis::Unsettled, "($0.0020, not yet settled: proxy, 0 steps)"),
    ] {
        let lines = vec![
            CostLine::new(CostComponent::Jev, CostBasis::Metered, Some(0.002)),
            CostLine::new(component, basis, if basis == CostBasis::Unknown { None } else { Some(0.0) }),
        ];
        let answer =
            RunResult { cost: CostBreakdown { lines }, ..fastbrowse_cli::options::error_result("test", "test") };
        let ran = cli_with(&["task", "--local"], model_settings(), &[], answer).await;
        assert!(ran.out.contains(expected), "{}", ran.out);
    }
}

#[tokio::test]
async fn test_the_json_result_gives_the_total_cost_beside_the_status() {
    // The plain line and the MCP result gave a total, and a `--json` caller had to sum the cost lines itself (#1342).
    for (basis, complete) in [(CostBasis::Metered, true), (CostBasis::Unknown, false)] {
        let lines = vec![
            CostLine::new(CostComponent::Jev, CostBasis::Metered, Some(0.002)),
            CostLine::new(CostComponent::Llm, basis, if basis == CostBasis::Unknown { None } else { Some(0.0001) }),
        ];
        let answer = RunResult { cost: CostBreakdown { lines }, ..result(Status::Complete) };
        let ran = cli_with(&["task", "--local", "--json"], model_settings(), &[], answer).await;
        let json = ran.json();
        assert_eq!(json["dollars"], if complete { 0.0021 } else { 0.002 });
        assert_eq!(json["cost_complete"], complete);
        let names: Vec<&String> = json.as_object().unwrap().keys().collect();
        let status = names.iter().position(|name| *name == "status").unwrap();
        assert_eq!(names[status + 1..status + 3], ["dollars", "cost_complete"]);
    }
}

#[tokio::test]
async fn test_the_json_result_carries_the_live_view_the_run_gave() {
    // `--cloud --json` printed the live view only to stderr, so a caller reading stdout never had it.
    for (live_url, expected) in [
        (Some("https://live.example.com/session"), Value::from("https://live.example.com/session")),
        // A run that withholds its view sends none, and the result has no field for it.
        (None, Value::Null),
    ] {
        let recorder = Recorder {
            result: Some(result(Status::Complete)),
            events: vec![browser_event(live_url, None)],
            ..Recorder::default()
        };
        let ran =
            cli_run_by(&["task", "--local", "--json"], model_settings(), &[], recorder.runner(), Build::default())
                .await;
        let json = ran.json();
        assert_eq!(json.get("live_url").cloned().unwrap_or(Value::Null), expected);
        assert_eq!(ran.err.contains("watch live"), live_url.is_some(), "{}", ran.err);
    }
}

#[tokio::test]
async fn test_open_chrome_is_refused_on_a_run_that_does_not_use_the_extension() {
    // The refusal comes before any file or secret is read, so a missing one never hides it.
    for (flag, message) in [
        ("--cloud", "--cloud cannot be combined with --open-chrome"),
        ("--fetch", "--fetch starts no browser, so it cannot be combined with --open-chrome"),
    ] {
        for extra in [&[][..], &["--secret", "p=NOT_SET"][..], &["--file", "/nonexistent/fbx-missing"][..]] {
            let argv: Vec<&str> =
                ["t", "--json", flag, "--open-chrome"].into_iter().chain(extra.iter().copied()).collect();
            let ran = cli(&argv).await;
            assert!(ran.call.is_none());
            assert!(ran.json()["error"].as_str().unwrap().contains(message), "{flag} {extra:?}");
        }
    }
}

#[tokio::test]
async fn test_usage_errors_match_argparse() {
    let usage = include_str!("../generated/cli.txt").split("\n\n").next().unwrap();
    for (argv, message) in [
        (&[][..], "the following arguments are required: task"),
        (&["t", "--cloud", "--local"], "argument --local: not allowed with argument --cloud"),
        (&["t", "--cdp-port", "x"], "argument --cdp-port: invalid int value: 'x'"),
        (
            &["t", "--proxy-country", "gb"],
            "argument --proxy-country: Browser Use's code for the United Kingdom is uk, not gb",
        ),
        (&["t", "--secret", "abc"], "argument --secret: expected NAME=ENV_VAR, got 'abc'"),
        (&["t", "--input", "abc"], "argument --input: expected NAME=VALUE, got 'abc'"),
        (&["t", "--bogus"], "unrecognized arguments: --bogus"),
        (
            &["t", "--max"],
            "ambiguous option: --max could match --max-steps, --max-dollars, --max-seconds, --max-llm-calls, --max-jev-calls",
        ),
        (&["t", "--start"], "argument --start: expected one argument"),
    ] {
        let ran = cli(argv).await;
        assert_eq!(ran.code, 2);
        assert_eq!(ran.out, "");
        assert_eq!(ran.err, format!("{usage}\nfastbrowse: error: {message}\n"));
    }
}

#[tokio::test]
async fn test_help_matches_argparse() {
    let ran = cli(&["--help"]).await;
    assert_eq!(ran.code, 0);
    assert_eq!(ran.out, include_str!("../generated/cli.txt"));
}

#[test]
fn test_the_trace_names_the_build_before_the_run() {
    let dir = std::env::temp_dir().join(format!("fastbrowse-trace-build-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let trace = dir.join("trace.jsonl");
    // The run stops at configuration for want of a model key, before any connection is tried.
    let output = isolated_binary().args(["t", "--cdp-url", "ws://b.test/x", "--trace"]).arg(&trace).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
    let text = std::fs::read_to_string(&trace).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().expect("a trace line")).unwrap();
    assert_eq!(first["event"], "build");
    assert_eq!(first["fastbrowse_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(first["git_sha"], Value::Null);
}

#[test]
fn test_self_update_names_a_release_binary_and_its_upgrade_without_starting_a_run() {
    let output = isolated_binary().arg("self-update").output().unwrap();
    let out = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(out.starts_with(&format!("fastbrowse {} is a release binary at ", env!("CARGO_PKG_VERSION"))), "{out}");
    assert!(out.contains("https://github.com/agent-labs-dev/fastbrowse/releases/latest"), "{out}");
    let extra = isolated_binary().args(["self-update", "now"]).output().unwrap();
    assert_eq!(extra.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&extra.stderr).starts_with("usage: fastbrowse self-update"));
}

#[tokio::test]
async fn test_a_run_that_ends_short_of_complete_keeps_its_trace_and_names_it() {
    let state = std::env::temp_dir().join(format!("fastbrowse-kept-trace-{}", std::process::id()));
    let state_text = state.display().to_string();
    // Each platform's own per-user state directory, pointed at a scratch one.
    let (variable, traces) = if cfg!(target_os = "macos") {
        ("HOME", state.join("Library/Application Support/fastbrowse/traces"))
    } else if cfg!(windows) {
        ("LOCALAPPDATA", state.join("fastbrowse/traces"))
    } else {
        ("XDG_STATE_HOME", state.join("fastbrowse/traces"))
    };
    let home = if variable == "HOME" { state_text.as_str() } else { "/nonexistent" };
    let environ = [("HOME", home), (variable, state_text.as_str())];
    let listed = || std::fs::read_dir(&traces).map(|entries| entries.count()).unwrap_or(0);

    let stuck = cli_with(&["t", "--json"], model_settings(), &environ, result(Status::BudgetExceeded)).await;
    let kept = std::path::PathBuf::from(stuck.json()["trace"].as_str().expect("the trace is named"));
    assert!(kept.starts_with(&traces) && kept.is_file());
    assert!(stuck.err.contains(&format!("  trace: {}", kept.display())));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600, "a trace holds page text");
        assert_eq!(std::fs::metadata(&traces).unwrap().permissions().mode() & 0o777, 0o700);
    }
    assert_eq!(listed(), 1);

    let complete = cli_with(&["t", "--json"], model_settings(), &environ, result(Status::Complete)).await;
    assert_eq!(complete.json().get("trace"), None);
    assert_eq!(listed(), 1, "a complete run leaves nothing behind");

    // A run that fails without a result still names what it kept, in its JSON as well as on stderr.
    let failing: Arc<dyn Runner> = Arc::new(|_: RunTask, _: Host| -> BoxFuture<'static, Result<RunResult, RunError>> {
        Box::pin(async { Err(RunError::Invalid("the model refused the schema".into())) })
    });
    let failed = cli_run_by(&["t", "--json"], model_settings(), &environ, failing, Build::default()).await;
    let named = std::path::PathBuf::from(failed.json()["trace"].as_str().expect("the failed run's trace is named"));
    assert!(named.is_file() && failed.err.contains(&format!("  trace: {}", named.display())));
    assert_eq!((failed.code, listed()), (1, 2));

    // A destination the caller chose replaces the kept one; `0` keeps none at all.
    let chosen = [("HOME", home), (variable, state_text.as_str()), ("FASTBROWSE_TRACE", "0")];
    let opted_out = cli_with(&["t", "--json"], model_settings(), &chosen, result(Status::BudgetExceeded)).await;
    assert_eq!(opted_out.json().get("trace"), None);
    assert_eq!(listed(), 2);
    std::fs::remove_dir_all(&state).unwrap();
}
