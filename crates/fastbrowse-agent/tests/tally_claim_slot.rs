//! A tally's proposed count can also occur in a record name or scope before its computed slot.

use std::sync::Mutex;

use fastbrowse_agent::memory::{Fact, Notes};
use fastbrowse_agent::retrieval::{compose, page_quotes};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{DecisionClient, DecisionError, DecisionProfile, Evaluation, Question};
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{CostBasis, CostComponent, CostLine, FactReader, LLMPurpose};
use fastbrowse_core::page::Capture;
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde_json::{Value, json};

#[derive(Default)]
struct Questions(Mutex<Vec<IndexMap<String, Question>>>);

impl DecisionClient for Questions {
    fn evaluate<'a>(
        &'a self,
        _: &'a Value,
        questions: &'a IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        self.0.lock().unwrap().push(questions.clone());
        Box::pin(async { Err(DecisionError::failed("Inspect membership without a paid model")) })
    }

    fn profile(&self) -> DecisionProfile {
        DecisionProfile::jev()
    }
}

struct PhaseCount;

impl LLMClient for PhaseCount {
    fn generate_value<'a>(
        &'a self,
        _: LLMPurpose,
        _: &'a [Message],
        schema: &'a dyn ResponseSchema,
        _: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        Box::pin(async move {
            let draft = json!({
                "claims": [{
                    "text": [{"prose": "Phase 2 contains "}, {"computed": true}, {"prose": " records"}],
                    "across": true, "evidence_ids": ["e1"],
                    "tally": {"op": "count", "of": "record", "scope": "in Phase 2", "written": "2"}
                }], "columns": null, "numbered": false
            });
            Ok(Generation {
                data: schema.validate_json(&draft.to_string()).map_err(LLMError::schema)?,
                cost: CostLine::new(CostComponent::Llm, CostBasis::Estimated, Some(0.0)),
            })
        })
    }
}

#[tokio::test]
async fn test_membership_blanks_the_computed_count_and_keeps_the_phase_number() {
    let text = "Phase 2 record Alpha";
    let capture: Capture = serde_json::from_value(json!({
        "url": "https://example.test/phases", "title": "Phases",
        "captured_at": "2026-11-22T00:00:00Z", "sha256": "capture", "text": text,
        "blocks": [{"source_id": "s0", "kind": "record", "frame_id": null,
                    "start": 0, "end": text.chars().count(), "whole_record": true}]
    }))
    .unwrap();
    let mut notes = Notes::new(
        page_quotes(&capture).into_iter().map(|quote| Fact::read(&quote.quote.clone(), quote, FactReader::Code)),
    );
    notes.remember_capture(&capture, 1);
    let jev = Questions::default();
    let _ = compose(&jev, &PhaseCount, "How many records are in Phase 2?", &notes, None, &[]).await;
    let asked: Vec<String> = jev
        .0
        .lock()
        .unwrap()
        .iter()
        .flat_map(|batch| batch.values())
        .filter_map(|q| match q {
            Question::Noul(q) if q.instructions.contains("The claim counting them reads") => {
                Some(q.instructions.to_string())
            }
            _ => None,
        })
        .collect();
    assert!(!asked.is_empty(), "reach the membership question");
    for question in asked {
        assert!(
            question.contains("The claim counting them reads 'Phase 2 contains N records'"),
            "the question must keep the scope and hide the proposed count: {question}"
        );
    }
}
