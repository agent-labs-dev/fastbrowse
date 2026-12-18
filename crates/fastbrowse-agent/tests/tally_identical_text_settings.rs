//! Changing only selected state must retain each scope of a stated extreme.

use fastbrowse_agent::memory::{Fact, Notes};
use fastbrowse_agent::retrieval::{compose, page_quotes};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{
    Answer, ChoiceAnswer, ChoiceTag, DecisionClient, DecisionError, DecisionProfile, Evaluation, NoulAnswer, NoulTag,
    Question,
};
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{CostBasis, CostComponent, CostLine, FactReader, LLMPurpose};
use fastbrowse_core::page::Capture;
use fastbrowse_core::telemetry::Ledger;
use indexmap::IndexMap;
use serde_json::{Value, json};

struct ScopeJudge;

impl DecisionClient for ScopeJudge {
    fn profile(&self) -> DecisionProfile {
        DecisionProfile::jev()
    }

    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        let answers = questions
            .iter()
            .map(|(key, question)| {
                let answer = match question {
                    Question::Noul(_) => Answer::Noul(NoulAnswer { kind: NoulTag, probability: 1.0 }),
                    Question::Choice(choice) => {
                        let selected = if choice.instructions.contains("Cheapest from") {
                            if state["controls_on_the_page"][0]["checked"] == true { "s0" } else { "no_record" }
                        } else if choice.criteria.contains_key("n0") {
                            "n0"
                        } else {
                            choice.criteria.keys().next().unwrap().as_str()
                        };
                        assert!(choice.criteria.contains_key(selected), "{choice:?}");
                        Answer::Choice(ChoiceAnswer {
                            kind: ChoiceTag,
                            choice: selected.into(),
                            probabilities: IndexMap::from([(selected.into(), 1.0)]),
                            confidence: 1.0,
                        })
                    }
                    _ => panic!("unexpected question"),
                };
                (key.clone(), answer)
            })
            .collect();
        Box::pin(async move {
            Ok(Evaluation {
                model: "scope".into(),
                answers,
                input_tokens: 1,
                cost: CostLine::new(CostComponent::Jev, CostBasis::Estimated, Some(0.0)),
                requests: 1,
            })
        })
    }
}

struct Minimum;

impl LLMClient for Minimum {
    fn generate_value<'a>(
        &'a self,
        _: LLMPurpose,
        _: &'a [Message],
        schema: &'a dyn ResponseSchema,
        _: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        Box::pin(async move {
            let draft = json!({"claims": [{"text": [{"computed": true}], "across": true,
                "evidence_ids": ["e1"], "tally": {"op": "min", "of": "nonstop flight",
                "field": "price", "written": "$489"}}], "columns": null, "numbered": false});
            Ok(Generation {
                data: schema.validate_json(&draft.to_string()).map_err(LLMError::schema)?,
                cost: CostLine::new(CostComponent::Llm, CostBasis::Estimated, Some(0.0)),
            })
        })
    }
}

#[tokio::test]
async fn a_stated_minimum_survives_a_setting_change_with_identical_captured_text() {
    let record = "Flight Alpha nonstop $489";
    let summary = "Cheapest from $472";
    let text = format!("{record}\n\n{summary}");
    let mut notes = Notes::default();
    // A toggle button's aria-pressed changes without changing any text. Capture hashes text only.
    for (second, checked) in [(1, true), (2, false)] {
        let capture: Capture = serde_json::from_value(json!({
            "url": "https://flights.test/", "title": "Flights",
            "captured_at": format!("2026-11-22T00:00:0{second}Z"),
            "sha256": fastbrowse_core::py::sha256_hex(text.as_bytes()), "text": text,
            "controls": [{"role": "button", "label": "Nonstop", "checked": checked}],
            "blocks": [
                {"source_id": "record", "kind": "record", "frame_id": null,
                 "start": 0, "end": record.len(), "whole_record": true},
                {"source_id": "summary", "kind": "paragraph", "frame_id": null,
                 "start": record.len() + 2, "end": text.len()}
            ]
        }))
        .unwrap();
        let facts =
            page_quotes(&capture).into_iter().map(|e| Fact::read(&e.quote.clone(), e, FactReader::Code)).collect();
        notes.record(&capture, second, facts);
    }
    let answer = compose(&ScopeJudge, &Minimum, "Find the cheapest nonstop flight", &notes, None, &[]).await.unwrap();
    assert!(
        answer.problem.is_some(),
        "The filtered reading stated $472, so $489 must still be refused after turning the filter off: {answer:?}"
    );
}
