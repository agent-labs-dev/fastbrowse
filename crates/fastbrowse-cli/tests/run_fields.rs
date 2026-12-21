//! Every field of a run, as `protocol/schema.json` describes it for the SDKs, is either reachable from the CLI and the
//! MCP server or named here with the reason it is not. A field added to `RunParams` or `Limits` fails this test until
//! each entry point decides, so the CLI cannot fall behind the SDKs without anyone noticing.

use std::collections::BTreeSet;

use fastbrowse_cli::argparse::Parser;
use fastbrowse_cli::cli::{self, Build};
use fastbrowse_cli::mcp;
use fastbrowse_core::protocol::schema;

/// How an entry point reaches one field: the flags (or tool arguments) that set it, or why none does.
enum Reach {
    Flags(&'static [&'static str]),
    Not(&'static str),
}

use Reach::{Flags, Not};

const NO_CALLER: &str = "a callback into the caller's code, which a separate process has no way to receive";
const SERVE: &str = "names one exchange of the serve protocol; a process runs one task";
const CLOUD_SESSION: &str = "a Browser Use Cloud session setting the SDKs and the hosted service own";

const CLI: &[(&str, Reach)] = &[
    ("run_id", Not(SERVE)),
    ("secrets", Flags(&["--secret", "--bitwarden"])),
    ("frames", Not(NO_CALLER)),
    ("until", Not(NO_CALLER)),
    ("authorize", Not(NO_CALLER)),
    ("task", Flags(&["task"])),
    ("start", Flags(&["--start"])),
    ("context", Flags(&["--context"])),
    ("inputs", Flags(&["--input"])),
    ("attachments", Flags(&["--file"])),
    ("limits", Flags(&["--max-steps", "--max-dollars", "--max-seconds", "--max-llm-calls", "--max-jev-calls"])),
    ("authorization", Flags(&["--authorize"])),
    ("output_schema", Flags(&["--output-schema"])),
    ("downloads", Flags(&["--downloads"])),
    ("record", Flags(&["--record"])),
    ("cursor", Flags(&["--cursor", "--no-cursor"])),
    ("local", Flags(&["--local"])),
    ("launch", Not("starts a Chrome without the extension; a local CLI run always goes through the extension")),
    ("chrome", Flags(&["--headed", "--profile"])),
    ("cloud_profile", Flags(&["--cloud-profile"])),
    ("cdp_url", Flags(&["--cdp-url"])),
    ("cdp_port", Flags(&["--cdp-port"])),
    ("attach", Flags(&["--attach"])),
    ("target_match", Flags(&["--target-match"])),
    ("foreground", Flags(&["--foreground"])),
    ("proxy_country", Flags(&["--proxy-country"])),
    ("viewport", Flags(&["--viewport"])),
    ("cloud_extensions", Flags(&["--cloud-extension"])),
    ("cloud_timeout_minutes", Flags(&["--cloud-timeout-minutes"])),
    ("cloud_region", Flags(&["--cloud-region"])),
    ("cloud_allow_resizing", Flags(&["--cloud-allow-resizing"])),
    ("cloud_network_policy_id", Flags(&["--cloud-network-policy-id"])),
    ("cloud_solve_captchas", Flags(&["--no-cloud-solve-captchas"])),
    ("cloud_pdf_renderer_enabled", Flags(&["--no-cloud-pdf-renderer"])),
    ("cloud_no_proxy", Flags(&["--no-proxy"])),
    ("cloud_metadata", Not(CLOUD_SESSION)),
    ("allowed_origins", Flags(&["--allowed-origin"])),
    ("fetch", Flags(&["--fetch"])),
    ("browser", Flags(&["--browser"])),
    ("extension", Flags(&["--extension"])),
    ("extension_browser", Flags(&["--extension-browser"])),
];

/// The MCP server is set up by its operator's flags and called by a model with the `browse` tool's arguments, so a
/// field is reached through either. A calling model is given only what it can ask for safely: the rest is the
/// operator's, or not offered.
const OPERATOR: &str = "how the browser is reached, which the server does not offer: embed an SDK for it";
const MCP: &[(&str, Reach)] = &[
    ("run_id", Not(SERVE)),
    ("secrets", Flags(&["--secret", "--bitwarden", "bitwarden"])),
    ("frames", Not(NO_CALLER)),
    ("until", Not(NO_CALLER)),
    ("authorize", Not(NO_CALLER)),
    ("task", Flags(&["task"])),
    ("start", Flags(&["start"])),
    ("context", Not("a calling model writes everything it knows into the task")),
    ("inputs", Not("a calling model writes the values into the task")),
    ("attachments", Not("a calling model has no local files to hand over")),
    ("limits", Flags(&["--max-steps", "--max-dollars", "--max-seconds", "max_steps", "max_dollars", "max_seconds"])),
    ("authorization", Flags(&["--allow-authorize", "authorize"])),
    ("output_schema", Flags(&["fields"])),
    ("downloads", Flags(&["--downloads"])),
    ("record", Not("a recording is a file on the server's machine, which a calling model cannot read")),
    ("cursor", Flags(&["--cursor", "--no-cursor"])),
    ("local", Flags(&["--local"])),
    ("launch", Flags(&["--launch"])),
    ("chrome", Flags(&["--headed", "--profile"])),
    ("cloud_profile", Flags(&["--cloud-profile"])),
    ("cdp_url", Not(OPERATOR)),
    ("cdp_port", Not(OPERATOR)),
    ("attach", Not(OPERATOR)),
    ("target_match", Not(OPERATOR)),
    ("foreground", Flags(&["--foreground"])),
    ("proxy_country", Not(CLOUD_SESSION)),
    ("viewport", Not(CLOUD_SESSION)),
    ("cloud_extensions", Not(CLOUD_SESSION)),
    ("cloud_timeout_minutes", Not(CLOUD_SESSION)),
    ("cloud_region", Not(CLOUD_SESSION)),
    ("cloud_allow_resizing", Not(CLOUD_SESSION)),
    ("cloud_network_policy_id", Not(CLOUD_SESSION)),
    ("cloud_solve_captchas", Not(CLOUD_SESSION)),
    ("cloud_pdf_renderer_enabled", Not(CLOUD_SESSION)),
    ("cloud_no_proxy", Not(CLOUD_SESSION)),
    ("cloud_metadata", Not(CLOUD_SESSION)),
    ("allowed_origins", Not("a restriction the server does not offer: embed an SDK to scope a run")),
    ("fetch", Not(OPERATOR)),
    ("browser", Not(OPERATOR)),
    ("extension", Flags(&["--extension"])),
    ("extension_browser", Flags(&["--extension-browser"])),
];

/// `Limits`' fields, each with the flags that set it.
const CLI_LIMITS: &[(&str, Reach)] = &[
    ("max_steps", Flags(&["--max-steps"])),
    ("max_dollars", Flags(&["--max-dollars"])),
    ("max_seconds", Flags(&["--max-seconds"])),
    ("max_llm_calls", Flags(&["--max-llm-calls"])),
    ("max_jev_calls", Flags(&["--max-jev-calls"])),
];
const CALLS: &str = "the server caps a run in dollars, steps and seconds; model call counts are an SDK setting";
const MCP_LIMITS: &[(&str, Reach)] = &[
    ("max_steps", Flags(&["--max-steps", "max_steps"])),
    ("max_dollars", Flags(&["--max-dollars", "max_dollars"])),
    ("max_seconds", Flags(&["--max-seconds", "max_seconds"])),
    ("max_llm_calls", Not(CALLS)),
    ("max_jev_calls", Not(CALLS)),
];

fn properties(definition: &str) -> BTreeSet<String> {
    let defined = &schema()["$defs"][definition]["properties"];
    defined.as_object().unwrap_or_else(|| panic!("no {definition} in the protocol schema")).keys().cloned().collect()
}

fn names(parser: &Parser, extra: &[String]) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = parser.options.iter().map(|opt| opt.flag.to_string()).collect();
    names.extend(parser.positional.map(str::to_string));
    names.extend(extra.iter().cloned());
    names
}

fn assert_reaches(entry: &str, table: &[(&str, Reach)], definition: &str, offered: &BTreeSet<String>) {
    let listed: BTreeSet<String> = table.iter().map(|(field, _)| field.to_string()).collect();
    assert_eq!(
        listed,
        properties(definition),
        "{entry}: every {definition} field needs a row, with the flags that set it or why none does"
    );
    for (field, reach) in table {
        match reach {
            Flags(flags) => {
                for flag in *flags {
                    assert!(offered.contains(*flag), "{entry}: {field} names {flag}, which {entry} does not take");
                }
            }
            Not(reason) => assert!(!reason.is_empty(), "{entry}: {field} needs a reason"),
        }
    }
}

#[test]
fn every_run_field_is_a_cli_flag_or_says_why_not() {
    let offered = names(&cli::parser(&Build::default()), &[]);
    assert_reaches("fastbrowse", CLI, "RunParams", &offered);
    assert_reaches("fastbrowse", CLI_LIMITS, "Limits", &offered);
}

#[test]
fn every_run_field_reaches_the_mcp_server_or_says_why_not() {
    let input: serde_json::Value =
        serde_json::from_str(include_str!("../generated/browse_input_schema.json")).expect("the browse input schema");
    let arguments: Vec<String> = input["properties"].as_object().expect("browse arguments").keys().cloned().collect();
    let offered = names(&mcp::parser(), &arguments);
    assert_reaches("fastbrowse-mcp", MCP, "RunParams", &offered);
    assert_reaches("fastbrowse-mcp", MCP_LIMITS, "Limits", &offered);
}
