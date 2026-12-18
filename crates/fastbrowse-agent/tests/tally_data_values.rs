//! A matching scalar must not validate unrelated values in a structured data field.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{Answer, DecisionClient, DecisionError, DecisionProfile, Evaluation, Question};
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{Artifact, CostBasis, CostComponent, CostLine, LLMPurpose, Status};
use fastbrowse_core::page::{ActResult, Action, Capture, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde_json::{Value, json};

struct FlightsPage;

impl Page for FlightsPage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }
    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async {
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Flights", "page_key": "flights", "document_key": "doc",
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": "Flight A costs $476",
                "tabs": [], "controls": []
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
            let text = "Flight A costs $476";
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Flights", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(text.as_bytes()), "text": text,
                "blocks": [{"source_id": "p", "frame_id": null, "kind": "record", "whole_record": true, "start": 0, "end": text.len()}]
            }))
            .unwrap())
        })
    }
    fn act<'a>(&'a self, _: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        panic!("a DONE must not act on the page")
    }
    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn withhold_frames(&self, _: bool) {}
    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        Box::pin(async { Ok("https://example.test/".into()) })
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

struct Driver(Mutex<VecDeque<Value>>);

impl LLMClient for Driver {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose != LLMPurpose::Action {
            return ScriptedLLM.generate_value(purpose, messages, schema, ledger);
        }
        let turn = self.0.lock().unwrap().pop_front().expect("a scripted turn");
        Box::pin(async move {
            let data = schema.validate_json(&turn.to_string()).map_err(LLMError::schema)?;
            Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.0)) })
        })
    }
}

// Classify the structured result as comparative, and select the sole record's price for its minimum.
struct Judge(ScriptedJev);

impl DecisionClient for Judge {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }
    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            for (key, question) in questions {
                if let (Question::Choice(q), Some(Answer::Choice(answer))) = (question, evaluation.answers.get_mut(key))
                {
                    let pick = if key.starts_with("place:") {
                        Some("place")
                    } else if q.criteria.contains_key("n0") {
                        Some("n0")
                    } else {
                        None
                    };
                    if let Some(pick) = pick {
                        answer.choice = pick.into();
                        answer.probabilities = IndexMap::from([(pick.into(), 1.0)]);
                    }
                }
            }
            Ok(evaluation)
        })
    }
}

async fn check(data: Value, field_schema: Value, should_refuse: bool) {
    let schema = json!({"type":"object", "properties":{"prices":field_schema}, "required":["prices"]});
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let turn = json!({"next":"", "actions":[{
        "tool":"done", "numbered":false,
        "answer":[{"text":"The cheapest flight costs $476.", "quotes":[], "pages":["https://example.test/"],
            "tally":{"op":"min", "of":"flight", "field":"price", "written":"$476"}}],
        "data":{"prices":data}, "cites":[{"field":"prices", "quotes":["Flight A costs $476"]}]
    }]});
    let turns = [turn, json!({"next":"", "actions":[{"tool":"give_up", "status":"refused", "reason":"test over"}]})];
    let result = Agent::new(
        Arc::new(FlightsPage),
        Arc::new(Judge(ScriptedJev::new(Vec::new()))),
        Arc::new(Driver(Mutex::new(turns.into_iter().collect()))),
    )
    .run(
        "Find the cheapest and most expensive flight prices.",
        RunOptions {
            start: Some("https://example.test/".into()),
            output_schema: Some(Arc::new(model)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    if should_refuse {
        assert_ne!(
            result.status,
            Status::Complete,
            "a checked minimum of $476 must not validate an unworked maximum of $489: {result:?}"
        );
    } else {
        assert_eq!(result.status, Status::Complete, "the valid control must reach a completed tally: {result:?}");
    }
}

#[tokio::test]
async fn a_matching_nested_minimum_does_not_validate_a_wrong_maximum() {
    let schema = json!({"type":"object", "properties":{"lowest_price":{"type":"number"},"highest_price":{"type":"number"}},
        "required":["lowest_price"]});
    check(json!({"lowest_price":476}), schema.clone(), false).await;
    check(json!({"lowest_price":476,"highest_price":489}), schema, true).await;
}

#[tokio::test]
async fn a_matching_array_item_does_not_validate_a_wrong_sibling() {
    let schema = json!({"type":"array", "items":{"type":"number"}});
    check(json!([476]), schema.clone(), false).await;
    check(json!([476, 489]), schema, true).await;
}
