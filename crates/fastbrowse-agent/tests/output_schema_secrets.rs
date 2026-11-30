//! A caller's output schema is sent to the model as written, so a run whose schema holds a secret is refused.

use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{Artifact, LLMPurpose, SecretValue};
use fastbrowse_core::page::{ActResult, Action, BrowserError, Capture, Observation, Page, PageResult};
use fastbrowse_core::safety::ScopedSecrets;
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
                "captured_at": "2026-11-23T00:00:00Z", "controls": [], "viewport_text": "Kettle", "tabs": []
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
        Box::pin(async { panic!("this test takes no page actions") })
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

#[derive(Default)]
struct Provider(Mutex<Vec<Value>>);

impl LLMClient for Provider {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose == LLMPurpose::Action {
            self.0.lock().unwrap().push(schema.json_schema());
        }
        Box::pin(async move {
            if purpose != LLMPurpose::Action {
                return ScriptedLLM.generate_value(purpose, messages, schema, ledger).await;
            }
            Ok(Generation {
                data: json!({"next": "", "actions": [{"tool": "give_up", "status": "refused", "reason": "test over"}]}),
                cost: fastbrowse_core::models::CostLine::new(
                    fastbrowse_core::models::CostComponent::Llm,
                    fastbrowse_core::models::CostBasis::Metered,
                    Some(0.0),
                ),
            })
        })
    }
}

async fn assert_schema_is_refused(schema: Value) {
    let model = fastbrowse_core::output_schema::output_model(&schema).unwrap();
    let provider = Arc::new(Provider::default());
    let secrets = ScopedSecrets::new(
        [("password".into(), SecretValue::Plain("SchemaCanaryPass123".into()))],
        "https://example.test",
    );
    let agent = Agent::new(Arc::new(StaticPage), Arc::new(ScriptedJev::new(Vec::new())), provider.clone())
        .with_secrets(Some(Arc::new(secrets)));
    let refusal = agent
        .run(
            "Report the product.",
            RunOptions {
                start: Some("https://example.test/".into()),
                output_schema: Some(Arc::new(model)),
                ..Default::default()
            },
        )
        .await
        .expect_err("a schema holding a secret must be refused");
    let message = refusal.to_string();
    assert!(message.contains("output_schema"), "{message}");
    assert!(!message.contains("SchemaCanaryPass123"), "the refusal named the value: {message}");
    assert!(provider.0.lock().unwrap().is_empty(), "a request reached the provider");
}

#[tokio::test]
async fn test_schema_descriptions_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"name": {
            "type": "string", "description": "The product name; SchemaCanaryPass123"
        }}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_enum_values_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"name": {"type": "string", "enum": ["SchemaCanaryPass123", "Kettle"]}}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_property_names_and_cite_fields_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object", "properties": {"SchemaCanaryPass123": {"type": "string"}}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_addresses_with_credentials_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"name": {"type": "string", "description": "See https://user:hunter2pw@example.test/"}}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_definition_names_and_refs_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"item": {"$ref": "#/$defs/SchemaCanaryPass123"}},
        "required": ["item"],
        "$defs": {"SchemaCanaryPass123": {"type": "string"}}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_titles_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"name": {"type": "string", "title": "SchemaCanaryPass123"}}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_consts_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"name": {"const": "SchemaCanaryPass123"}}
    }))
    .await;
}

#[tokio::test]
async fn test_schema_defaults_are_refused() {
    assert_schema_is_refused(json!({
        "type": "object",
        "properties": {"name": {"type": "string", "default": "SchemaCanaryPass123"}}
    }))
    .await;
}

/// `examples` is a keyword a run cannot fill, so it never reaches a model; the secret is refused with it.
#[test]
fn test_schema_examples_never_reach_a_model() {
    let schema = json!({
        "type": "object",
        "properties": {"name": {"type": "string", "examples": ["Kettle", "SchemaCanaryPass123"]}}
    });
    assert!(fastbrowse_core::output_schema::output_model(&schema).is_err());
}
