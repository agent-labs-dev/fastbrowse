//! An extra unrequested commit after the requested work is refused without asking the person.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedDriver, ScriptedJev, steps};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{Answer, DecisionClient, DecisionError, DecisionProfile, Evaluation, Question};
use fastbrowse_core::models::{Approval, Authorization, Limits, Operation, StepOutcome};
use fastbrowse_core::page::Control;
use indexmap::IndexMap;
use serde_json::{Value, json};

#[path = "common/form_page.rs"]
mod form_page;
use form_page::FormPage;

struct RequestedPost(ScriptedJev);

impl DecisionClient for RequestedPost {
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
            if let Some(Answer::Noul(answer)) = evaluation.answers.get_mut("irreversible") {
                answer.probability = 0.95;
            }
            if let Some(Question::Noul(question)) = questions.get("requested") {
                let action = question
                    .instructions
                    .split("The steps this run has already taken")
                    .next()
                    .unwrap_or(&question.instructions);
                let requested = action.contains("Post");
                if let Some(Answer::Noul(answer)) = evaluation.answers.get_mut("requested") {
                    answer.probability = if requested { 0.95 } else { 0.0 };
                }
            }
            Ok(evaluation)
        })
    }
}

#[tokio::test]
async fn an_unrequested_commit_after_a_requested_commit_does_not_ask_for_approval() {
    let page = Arc::new(FormPage {
        page: Mutex::new(
            serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Reply", "page_key": "k", "document_key": "doc",
                "captured_at": "2026-09-26T20:00:00Z", "viewport_text": "", "tabs": [],
                "controls": [
                    Control::new("post", "button", "Post", [Operation::Click]),
                    Control::new("next", "button", "Delete", [Operation::Click]),
                ]
            }))
            .unwrap(),
        ),
        confirms_post: false,
    });
    let script = steps("click Post; click Delete").unwrap();
    let asks = Arc::new(AtomicUsize::new(0));
    let asked = asks.clone();
    let agent = Agent::new(
        page,
        Arc::new(RequestedPost(ScriptedJev::new(script.clone()))),
        Arc::new(ScriptedDriver::new(script)),
    )
    .with_person(
        Some(Arc::new(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Approval::Approved })
        })),
        None,
    );
    let result = agent
        .run(
            "Post the requested reply",
            RunOptions {
                start: Some("https://example.test/".into()),
                authorization: Some(Authorization { irreversible_actions: true }),
                limits: Some(Limits { max_steps: Some(5), ..Limits::default() }),
                ..RunOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.steps.first().map(|step| step.outcome), Some(StepOutcome::Executed), "{result:?}");
    assert_eq!(asks.load(Ordering::SeqCst), 0, "an extra unrequested commit must remain a code refusal");
    assert_eq!(result.steps.get(1).map(|step| step.outcome), Some(StepOutcome::Refused), "{result:?}");
}
