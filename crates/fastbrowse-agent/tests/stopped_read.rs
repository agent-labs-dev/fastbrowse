//! A give-up keeps the answer on a page shown before any done quoted it.

use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{Artifact, CostBasis, CostComponent, CostLine, JevPurpose, LLMPurpose, Status};
use fastbrowse_core::page::{ActResult, Action, Capture, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

const URL: &str = "https://example.test/flights";
const FARE: &str = "Flight AB123 costs USD 472.";

struct FarePage;

impl Page for FarePage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async {
            Ok(serde_json::from_value(json!({
                "url": URL, "title": "Flights", "page_key": "fare", "document_key": "doc",
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": FARE,
                "offscreen_text": "", "tabs": [], "controls": []
            }))
            .unwrap())
        })
    }

    fn document_changed<'a>(&'a self, _: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn navigate<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        Box::pin(async {
            Ok(serde_json::from_value(json!({
                "url": URL, "title": "Flights", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(FARE.as_bytes()), "text": FARE,
                "blocks": [{"source_id": "p", "frame_id": null, "kind": "paragraph",
                    "start": 0, "end": FARE.chars().count()}]
            }))
            .unwrap())
        })
    }

    fn act<'a>(&'a self, _: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        panic!("giving up does not act on the page")
    }

    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn withhold_frames(&self, _: bool) {}
    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        Box::pin(async { Ok(URL.into()) })
    }
    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async { Ok(Some(200)) })
    }
    fn lifecycle_mark(&self) -> u64 {
        0
    }
    fn wait_for_lifecycle(&self, _: u64, _: f64) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

/// Gives up on its first turn, and records the purpose of each request it is sent.
#[derive(Default)]
struct GivesUpAfterReading(Mutex<Vec<LLMPurpose>>);

impl LLMClient for GivesUpAfterReading {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        self.0.lock().unwrap().push(purpose);
        if !matches!(purpose, LLMPurpose::Action | LLMPurpose::Compose) {
            return ScriptedLLM.generate_value(purpose, messages, schema, ledger);
        }
        Box::pin(async move {
            let reply = if purpose == LLMPurpose::Action {
                assert!(serde_json::to_string(messages).unwrap().contains(FARE), "the driver read the fare");
                json!({"next": "I read the fare, but the booking details failed after retries.",
                    "actions": [{"tool": "give_up", "status": "site_failed", "reason": "Details unavailable"}]})
            } else {
                json!({"claims": [{"text": [{"prose": FARE}], "evidence_ids": ["e0"]}]})
            };
            let data = schema.validate_json(&reply.to_string()).map_err(LLMError::schema)?;
            Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Estimated, Some(0.0)) })
        })
    }
}

#[tokio::test]
async fn test_a_site_failed_give_up_returns_the_fare_the_driver_read_before_any_done() {
    let llm = Arc::new(GivesUpAfterReading::default());
    let agent = Agent::new(Arc::new(FarePage), Arc::new(ScriptedJev::new(Vec::new())), llm.clone());
    let result = agent
        .run(
            "Read the fare and booking details for AB123.",
            RunOptions { start: Some(URL.into()), ..Default::default() },
        )
        .await
        .expect("a stopped run");
    assert_eq!((result.status, result.retryable), (Status::Error, true));
    let answer = result.answer.unwrap_or_default();
    assert!(answer.contains(FARE), "the fare shown to the driver was lost: {answer:?}");
    assert!(answer.contains("Partial evidence only."), "{answer}");
    assert!(result.evidence.iter().any(|evidence| evidence.quote.contains(FARE)));
    // The stop's cost: one compose request over the page read whole, beside the driver's turn, the Jev question on its
    // action, one on whether the page reports the failure it gave up on, and one on whether the composed claim needs a
    // tally. Before, the stop made no compose
    // call and returned no answer.
    assert_eq!(*llm.0.lock().unwrap(), [LLMPurpose::Action, LLMPurpose::Compose]);
    let purposes: Vec<_> = result.cost.lines.iter().filter_map(|line| line.decision_purpose).collect();
    assert_eq!(purposes.len(), 3, "the stop adds only the failure and tally questions: {purposes:?}");
    assert_eq!(purposes.iter().filter(|purpose| **purpose == JevPurpose::TallyNeed).count(), 1, "{purposes:?}");
}
