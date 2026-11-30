//! A done refused on a sign-in wall ends needs_login, keeping the validated partial beside the wall.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{Answer, DecisionClient, DecisionError, DecisionProfile, Evaluation, Question};
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{Artifact, CostBasis, CostComponent, CostLine, LLMPurpose, RunResult, Status};
use fastbrowse_core::page::{ActResult, Action, Capture, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

struct WallPage;

impl Page for WallPage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }
    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async {
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Sign in", "page_key": "wall", "document_key": "doc",
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": "Sign in to view your orders.",
                "tabs": [], "controls": [{"id": "signin", "frame_id": null, "sensitive": false, "offscreen": false, "role": "link", "label": "Sign in",
                    "href": "https://example.test/login", "operations": ["click"]}]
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
            let text = "Sign in to view your orders.";
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Sign in", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(text.as_bytes()), "text": text,
                "blocks": [{"source_id": "p", "frame_id": null, "kind": "paragraph", "start": 0, "end": text.len()}]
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

/// The scripted Jev, except that it answers each named yes/no question in `.1` with its probability.
struct Answering(ScriptedJev, &'static [(&'static str, f64)]);

impl DecisionClient for Answering {
    fn profile(&self) -> DecisionProfile {
        self.0.profile()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.0.evaluate(state, questions).await?;
            for (key, probability) in self.1 {
                if let Some(Answer::Noul(answer)) = evaluation.answers.get_mut(*key) {
                    answer.probability = *probability;
                }
            }
            Ok(evaluation)
        })
    }
}

fn give_up() -> Value {
    json!({"next": "", "actions": [{"tool": "give_up", "status": "stuck", "reason": "test over"}]})
}

async fn wall_run(turns: Vec<Value>) -> RunResult {
    let page = Arc::new(WallPage);
    Agent::new(
        page,
        Arc::new(Answering(ScriptedJev::new(Vec::new()), &[("signin_required", 1.0)])),
        Arc::new(Driver(Mutex::new(turns.into_iter().collect()))),
    )
    .run("Report my orders.", RunOptions { start: Some("https://example.test/".into()), ..Default::default() })
    .await
    .unwrap()
}

/// An exact-quote rejection at a wall must route to sign-in before asking for another draft.
#[tokio::test]
async fn test_a_missing_quote_on_a_sign_in_wall_ends_needs_login() {
    let rejected = json!({"next": "", "actions": [{"tool": "done", "answer": [
        {"text": "Order 123 shipped.", "across": false, "quotes": ["Order 123 shipped."]}
    ]}]});
    let result = wall_run(vec![rejected, give_up()]).await;
    assert_eq!(result.status, Status::NeedsLogin, "{result:?}");
}

/// A rejected uncited claim follows the same wall handling as an absent page quote.
#[tokio::test]
async fn test_an_uncited_claim_on_a_sign_in_wall_ends_needs_login() {
    let rejected = json!({"next": "", "actions": [{"tool": "done", "answer": [
        {"text": "Orders require sign-in.", "across": false, "quotes": []}
    ]}]});
    let result = wall_run(vec![rejected, give_up()]).await;
    assert_eq!(result.status, Status::NeedsLogin, "{result:?}");
}

/// The stop raised for a rejected tally must keep the valid evidence beside its wall.
#[tokio::test]
async fn test_a_sign_in_wall_preserves_validated_partial_evidence() {
    let rejected = json!({"next": "", "actions": [{"tool": "done", "answer": [
        {"text": "The page asks for sign-in.", "across": false, "quotes": ["Sign in to view your orders."]},
        {"text": "There are 999 orders.", "across": true, "quotes": [], "tally": {
            "op": "count", "of": "order", "scope": null, "field": null, "rank": null,
            "by": null, "group": null, "written": "999"
        }}
    ]}]});
    let result = wall_run(vec![rejected, give_up()]).await;
    assert_eq!(result.status, Status::NeedsLogin, "{result:?}");
    assert!(result.wall.is_some(), "the sign-in wall is returned");
    assert!(!result.evidence.is_empty(), "the validated quote was lost: {result:?}");
    assert!(result.answer.as_deref().is_some_and(|answer| answer.contains("Partial")), "{result:?}");
}
