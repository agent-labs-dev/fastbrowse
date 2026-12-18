//! Equal text at two addresses remains two sources when a stopped run recovers pages.

use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{
    Artifact, CostBasis, CostComponent, CostLine, LLMPurpose, Operation, Status, StepOutcome,
};
use fastbrowse_core::page::{ActResult, Action, Capture, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

const URL: &str = "https://example.test/flights";
const SECOND_URL: &str = "https://example.test/flights/second";
const FARE: &str = "Flight AB123 costs USD 472.";

struct FarePage(Mutex<String>);

impl Page for FarePage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        let url = self.0.lock().unwrap().clone();
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "url": url, "title": "Flights", "page_key": "fare", "document_key": "doc",
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": FARE,
                "offscreen_text": "", "tabs": [], "controls": []
            }))
            .unwrap())
        })
    }

    fn document_changed<'a>(&'a self, _: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn navigate<'a>(&'a self, url: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        *self.0.lock().unwrap() = url.to_string();
        Box::pin(async { Ok(()) })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        let url = self.0.lock().unwrap().clone();
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "url": url, "title": "Flights", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(FARE.as_bytes()), "text": FARE,
                "blocks": [{"source_id": "p", "frame_id": null, "kind": "paragraph",
                    "start": 0, "end": FARE.chars().count()}]
            }))
            .unwrap())
        })
    }

    fn act<'a>(&'a self, action: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        assert_eq!(action.operation, Operation::Navigate);
        *self.0.lock().unwrap() = action.url.as_ref().expect("navigation address").clone();
        Box::pin(async {
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: true,
                detail: None,
                moved: true,
                landed: None,
                no_click: false,
            })
        })
    }

    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn withhold_frames(&self, _: bool) {}
    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        let url = self.0.lock().unwrap().clone();
        Box::pin(async move { Ok(url) })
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

/// Quotes the first source, visits the identical second source, then gives up.
#[derive(Default)]
struct Driver {
    turns: Mutex<usize>,
    compositions: Mutex<Vec<String>>,
}

impl LLMClient for Driver {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose == LLMPurpose::Compose {
            self.compositions.lock().unwrap().push(serde_json::to_string(messages).unwrap());
        }
        if purpose != LLMPurpose::Action {
            return ScriptedLLM.generate_value(purpose, messages, schema, ledger);
        }
        let mut turns = self.turns.lock().unwrap();
        let reply = match *turns {
            0 => json!({"next": "", "actions": [{"tool": "done", "answer": [
                {"text": FARE, "quotes": [FARE], "across": false}
            ]}]}),
            1 => json!({"next": "", "actions": [{"tool": "goto", "url": SECOND_URL}]}),
            2 => {
                assert!(serde_json::to_string(messages).unwrap().contains(SECOND_URL));
                json!({"next": "", "actions": [{"tool": "give_up", "status": "site_failed",
                    "reason": "The booking details failed after retries"}]})
            }
            _ => panic!("unexpected driver turn"),
        };
        *turns += 1;
        Box::pin(async move {
            let data = schema.validate_json(&reply.to_string()).map_err(LLMError::schema)?;
            Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Estimated, Some(0.0)) })
        })
    }
}

#[tokio::test]
async fn test_a_stop_recovers_an_identical_page_at_another_address() {
    let driver = Arc::new(Driver::default());
    let page = Arc::new(FarePage(Mutex::new(URL.into())));
    let agent = Agent::new(page, Arc::new(ScriptedJev::new(Vec::new())), driver.clone());
    let result = agent
        .run(
            "Read the fares on both flight pages and their booking details.",
            RunOptions {
                start: Some(URL.into()),
                // Even if the first done is accepted, the caller requires visiting the second page.
                until: Some(Arc::new(|_| Box::pin(async { false }))),
                ..Default::default()
            },
        )
        .await
        .expect("a stopped run");
    assert_eq!(result.status, Status::Error, "{:?}", result.error);
    assert_eq!(*driver.turns.lock().unwrap(), 3);
    let compositions = driver.compositions.lock().unwrap();
    assert!(
        compositions.iter().any(|request| request.contains(SECOND_URL)),
        "the stop must offer the composer the second page as its own source, despite identical text: {compositions:?}"
    );
}
