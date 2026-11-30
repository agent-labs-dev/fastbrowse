//! A record written through DeepSeek's flattened wire schema must keep its nested fields.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::ScriptedJev;
use fastbrowse_clients::http::{Http, Request, Response, Transport, TransportError};
use fastbrowse_clients::openai_compatible::{LLMOptions, OpenAICompatibleLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{Artifact, LLMPurpose, RunResult, Status};
use fastbrowse_core::page::{ActResult, Action, BrowserError, Capture, Observation, Page, PageResult};
use serde_json::json;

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
struct Provider(Mutex<usize>);

impl Transport for Provider {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, TransportError>> {
        let mut calls = self.0.lock().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let schema = &body["response_format"]["json_schema"]["schema"];
        let done = schema["properties"]["actions"]["items"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["properties"]["tool"]["enum"][0] == "done")
            .unwrap();
        let fields = done["properties"]["data"]["properties"].as_object().unwrap();
        // The model writes precisely the property the actual outgoing schema offers.
        let key = fields.keys().next().unwrap();
        let data = if key == "seller" { json!({"seller": {"name": "Kettle"}}) } else { json!({key: "Kettle"}) };
        let turn = if *calls == 0 {
            json!({"next": "", "actions": [{
                "tool": "done", "answer": [], "numbered": false, "data": data,
                "cites": [{"field": "seller", "quotes": ["Kettle"]}]
            }]})
        } else {
            json!({"next": "", "actions": [{"tool": "give_up", "status": "stuck", "reason": "test over"}]})
        };
        *calls += 1;
        Box::pin(async move {
            Ok(Response::json(
                200,
                &json!({
                    "choices": [{"message": {"content": turn.to_string()}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 10}
                }),
            ))
        })
    }
}

async fn record(closed: bool, model_id: &str) -> RunResult {
    let model = fastbrowse_core::output_schema::output_model(&json!({
        "type": "object",
        "properties": {"seller": {
            "type": "object", "properties": {"name": {"type": "string"}},
            "required": ["name"], "additionalProperties": false
        }},
        "additionalProperties": !closed
    }))
    .unwrap();
    let llm = OpenAICompatibleLLM::new(
        "test-key",
        Http::new(Arc::new(Provider::default())),
        "https://llm.test/v1/",
        HashMap::from([(LLMPurpose::Action, model_id.into())]),
        LLMOptions::default(),
    )
    .unwrap();
    let agent = Agent::new(Arc::new(StaticPage), Arc::new(ScriptedJev::new(Vec::new())), Arc::new(llm));
    agent
        .run(
            "Report the product seller.",
            RunOptions {
                start: Some("https://example.test/".into()),
                output_schema: Some(Arc::new(model)),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn test_done_preserves_a_present_optional_object_through_deepseek() {
    let result = record(true, "deepseek/deepseek-v4.1-flash-1017").await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({"seller": {"name": "Kettle"}}));
}

#[tokio::test]
async fn test_done_does_not_silently_drop_a_flattened_optional_object_in_an_open_record() {
    let result = record(false, "deepseek/deepseek-v4.1-flash-1017").await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({"seller": {"name": "Kettle"}}));
}

#[tokio::test]
async fn test_the_same_record_completes_without_deepseek_flattening() {
    let result = record(true, "reader").await;
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.data, json!({"seller": {"name": "Kettle"}}));
}
