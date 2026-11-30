//! Retrieval against every call the Python implementation's tests made, as `tests/golden/retrieval.json` holds them.
//! `FASTBROWSE_UPDATE_GOLDEN=1` re-records them (see `common::capture`).

mod common;

use common::capture::*;
use common::*;
use fastbrowse_agent::memory::Notes;
use fastbrowse_agent::retrieval::page_quotes;
use fastbrowse_core::page::Capture;
use fastbrowse_core::py::dump::Dump;
use fastbrowse_core::telemetry::{Ledger, Trace};
use serde_json::{Value, json};

/// Runs one case and returns every way Rust differed from the recording, or with `update` the case re-recorded.
fn replay(case: &Value, update: bool) -> Result<Option<Value>, String> {
    let args = &case["args"];
    let name = case["function"].as_str().unwrap_or_default();
    let ledger_param =
        args.as_object().and_then(|a| a.iter().find(|(_, v)| v.get("$ledger").is_some()).map(|(k, _)| k.clone()));
    let ledger: Option<Ledger> = ledger_param.as_ref().map(|key| ledger_arg(&args[key]));
    let ledgers: Vec<&Ledger> = ledger.iter().collect();
    let log: Option<CallLog> = update.then(CallLog::default);
    let jev = KeyedJev::new(case, ledgers.clone(), log.clone());
    let llm = KeyedLLM::new(case, ledgers, log.clone());
    let trace = Trace::collecting();
    let notes: Option<Notes> = args.get("notes").filter(|n| n.get("$notes").is_some()).map(notes_arg);
    let result: Value = match name {
        "leading_quotes" => json!({"result": page_quotes(&parse::<Capture>(&args["capture"])).dump()}),
        other => return Err(format!("no replay for {other}")),
    };
    if let Some(log) = log {
        return Ok(Some(rerecorded(
            case,
            result,
            notes.as_ref(),
            ledger_param.as_deref().zip(ledger.as_ref()),
            &trace,
            log,
        )));
    }
    let mut problems = Vec::new();
    if result != case["outcome"] {
        problems.push(format!("outcome\n  rust:   {}\n  python: {}", clip(&result), clip(&case["outcome"])));
    }
    if let Some(notes) = &notes
        && case["notes_after"].get("notes").is_some()
    {
        let expected = &case["notes_after"]["notes"];
        let wanted = if expected.get("$same").is_some() { args["notes"]["$notes"].clone() } else { expected.clone() };
        let actual = notes_json(notes);
        if actual != sorted_owners(wanted.clone()) {
            problems.push(format!("notes\n  rust:   {}\n  python: {}", clip(&actual), clip(&wanted)));
        }
    }
    if let (Some(key), Some(ledger)) = (&ledger_param, &ledger) {
        let expected = &case["ledger_after"][key];
        let expected = expected.get("$ledger").unwrap_or(expected);
        // Calls sent side by side bill in whichever order they finish, so the lines are compared as a multiset.
        let actual = unordered_lines(ledger_json(ledger));
        let expected = unordered_lines(expected.clone());
        if !expected.is_null() && actual != expected {
            problems.push(format!("ledger\n  rust:   {}\n  python: {}", clip(&actual), clip(&expected)));
        }
    }
    let events = trace.events();
    let mut written: Vec<String> = events.iter().map(|e| e.to_string()).collect();
    let mut wanted: Vec<String> = case["trace"].as_array().into_iter().flatten().map(|e| e.to_string()).collect();
    written.sort();
    wanted.sort();
    if written != wanted {
        problems.push(format!("trace\n  rust:   {written:?}\n  python: {wanted:?}"));
    }
    let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        jev.finish();
        llm.finish();
    }));
    if let Err(panic) = finished {
        problems.push(panic_text(&panic));
    }
    if problems.is_empty() { Ok(None) } else { Err(problems.join("\n")) }
}

fn clip(value: &Value) -> String {
    let text = value.to_string();
    if text.len() > 3000 {
        format!("{}...", &text[..text.char_indices().nth(3000).map_or(text.len(), |(i, _)| i)])
    } else {
        text
    }
}

#[test]
fn every_recorded_call_makes_the_same_requests_and_decisions() {
    replay_files("retrieval", &["retrieval.json"], |_| None, replay);
}
