//! Numeric data must match its tally even when JSON writes the number with an exponent.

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

struct TokensPage;

impl Page for TokensPage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }
    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async {
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Tokens", "page_key": "tokens", "document_key": "doc",
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": "Token A costs $0.00000001",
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
            let text = "Token A costs $0.00000001";
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Tokens", "captured_at": "2026-11-18T00:00:00Z",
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

async fn check(data: Value, field_schema: Value) {
    let schema = json!({"type":"object", "properties":{"prices":field_schema}, "required":["prices"]});
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let turn = json!({"next":"", "actions":[{
        "tool":"done", "numbered":false,
        "answer":[{"text":"The cheapest token costs $0.00000001.", "quotes":[], "pages":["https://example.test/"],
            "tally":{"op":"min", "of":"token", "field":"price", "written":"$0.00000001"}}],
        "data":{"prices":data}, "cites":[{"field":"prices", "quotes":["Token A costs $0.00000001"]}]
    }]});
    let turns = [turn, json!({"next":"", "actions":[{"tool":"give_up", "status":"refused", "reason":"test over"}]})];
    let result = Agent::new(
        Arc::new(TokensPage),
        Arc::new(Judge(ScriptedJev::new(Vec::new()))),
        Arc::new(Driver(Mutex::new(turns.into_iter().collect()))),
    )
    .run(
        "Find the cheapest token price.",
        RunOptions {
            start: Some("https://example.test/".into()),
            output_schema: Some(Arc::new(model)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.status, Status::Complete, "the same value as the computed tally must complete: {result:?}");
}

#[tokio::test]
async fn a_small_numeric_price_matches_the_same_tallied_price() {
    // The decimal text control proves the page, tally and judgment succeed before JSON changes the representation.
    check(json!("0.00000001"), json!({"type":"string"})).await;
    check(json!(0.00000001), json!({"type":"number"})).await;
}

#[tokio::test]
#[should_panic(expected = "the same value as the computed tally must complete")]
async fn a_different_numeric_price_is_refused() {
    // The control: reading a number by its value must not let a value other than the tally's through.
    check(json!(0.00000002), json!({"type":"number"})).await;
}
