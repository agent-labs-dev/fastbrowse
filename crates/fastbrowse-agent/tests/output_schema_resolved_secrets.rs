//! A schema must stop reaching the provider once a resolver reveals a secret it contains.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{Artifact, LLMPurpose, SecretRef, SecretResolver, StepOutcome};
use fastbrowse_core::page::{ActResult, Action, BrowserError, Capture, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

struct StaticPage;

impl Page for StaticPage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }
    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        Box::pin(async {
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Product", "page_key": "k", "document_key": "doc",
                "captured_at": "2026-11-23T00:00:00Z", "controls": [{
                    "id": "main:password", "frame_id": null, "frame_origin": "https://example.test",
                    "role": "textbox", "label": "Password", "operations": ["fill"], "sensitive": true,
                    "offscreen": false
                }], "viewport_text": "Kettle", "tabs": []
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
                "url": "https://example.test/", "title": "Product", "captured_at": "2026-11-23T00:00:00Z",
                "sha256": "kettle", "text": "Kettle", "blocks": [
                    {"source_id": "p", "frame_id": null, "kind": "paragraph", "start": 0, "end": 6}
                ]
            }))
            .unwrap())
        })
    }
    fn act<'a>(&'a self, _: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        Box::pin(async {
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: false,
                detail: None,
                moved: false,
                landed: None,
                no_click: false,
            })
        })
    }
    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Err(BrowserError::ScreenshotsUnavailable("scripted page".into())) })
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

struct Provider {
    sent_after_resolution: Mutex<Vec<Value>>,
    resolved: Arc<AtomicBool>,
}

impl LLMClient for Provider {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        let resolved = self.resolved.load(Ordering::SeqCst);
        if purpose == LLMPurpose::Action && resolved {
            self.sent_after_resolution.lock().unwrap().push(schema.json_schema());
        }
        Box::pin(async move {
            if purpose != LLMPurpose::Action {
                return ScriptedLLM.generate_value(purpose, messages, schema, ledger).await;
            }
            Ok(Generation {
                data: if resolved {
                    json!({"next": "", "actions": [{"tool": "give_up", "status": "refused", "reason": "test over"}]})
                } else {
                    json!({"next": "", "actions": [{"tool": "type_secret", "id": "1", "name": "pw"}]})
                },
                cost: fastbrowse_core::models::CostLine::new(
                    fastbrowse_core::models::CostComponent::Llm,
                    fastbrowse_core::models::CostBasis::Metered,
                    Some(0.0),
                ),
            })
        })
    }
}

struct RemoteSecret(Arc<AtomicBool>);

impl SecretResolver for RemoteSecret {
    fn available(&self) -> Vec<SecretRef> {
        vec![SecretRef { name: "pw".into(), origins: vec!["https://example.test".into()] }]
    }

    fn resolve<'a>(&'a self, name: &'a str, origin: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if name == "pw" && origin == "https://example.test" {
                self.0.store(true, Ordering::SeqCst);
                Some("SchemaCanaryPass123".into())
            } else {
                None
            }
        })
    }
}

async fn assert_no_schema_secret_after_resolution(schema: Value) {
    let resolved = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(Provider { sent_after_resolution: Mutex::new(Vec::new()), resolved: resolved.clone() });
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let agent = Agent::new(Arc::new(StaticPage), Arc::new(ScriptedJev::new(Vec::new())), provider.clone())
        .with_secrets(Some(Arc::new(RemoteSecret(resolved.clone()))));
    let result = agent
        .run(
            "Fill the password and report the product.",
            RunOptions {
                start: Some("https://example.test/".into()),
                output_schema: Some(Arc::new(model)),
                ..Default::default()
            },
        )
        .await
        .expect("a mid-run refusal ends the run as a result");
    assert_eq!(result.status, fastbrowse_core::models::Status::Error, "{result:?}");
    let error = result.error.clone().unwrap_or_default();
    assert!(error.contains("output_schema"), "{error}");
    assert!(!error.contains("SchemaCanaryPass123"), "the refusal named the value: {error}");
    assert!(resolved.load(Ordering::SeqCst), "the remote secret was never resolved");
    let sent = provider.sent_after_resolution.lock().unwrap();
    assert!(sent.is_empty(), "the provider received a registered secret in a response schema after resolution");
}

#[tokio::test]
async fn test_description_is_checked_after_remote_secret_resolution() {
    assert_no_schema_secret_after_resolution(json!({"type": "object", "properties": {
        "name": {"type": "string", "description": "SchemaCanaryPass123"}
    }}))
    .await;
}

#[tokio::test]
async fn test_property_name_and_cites_enum_are_checked_after_remote_secret_resolution() {
    assert_no_schema_secret_after_resolution(json!({"type": "object", "properties": {
        "SchemaCanaryPass123": {"type": "string"}
    }}))
    .await;
}

#[tokio::test]
async fn test_enum_is_checked_after_remote_secret_resolution() {
    assert_no_schema_secret_after_resolution(json!({"type": "object", "properties": {
        "name": {"type": "string", "enum": ["SchemaCanaryPass123", "Kettle"]}
    }}))
    .await;
}
