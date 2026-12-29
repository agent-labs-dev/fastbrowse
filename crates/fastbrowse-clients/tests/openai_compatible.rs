//! Python shortens its retry and deadline constants by monkeypatching them; here they stay Python's and the clock is
//! paused, so a full retry ladder passes at once. Python cancels a task and lets an abandoned
//! request run to its deadline so its receipt can be read; here the future is dropped, and a request in flight is
//! charged as unknown at once. The tests that depend on that wait say how the Rust behaviour differs.

mod common;

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{Model, Script, Step, answering, reply, result_model, text};
use fastbrowse_clients::http::{Http, Response, TransportError};
use fastbrowse_clients::openai_compatible::{
    LLMOptions, OpenAICompatibleLLM, ROUTED_OUTPUT_TOKENS, gateway_provider_routing,
};
use fastbrowse_clients::providers::LLMProvider;
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{FaultClass, Generation, LLMClient, LLMError, Message, Role};
use fastbrowse_core::models::{Bytes, CostBasis, LLMPurpose, Limits};
use fastbrowse_core::py::base64;
use fastbrowse_core::schema::{Field, ModelTy, Ty, json_schema, strict_schema};
use fastbrowse_core::telemetry::{Ledger, Trace};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

const OPENROUTER: &str = "https://openrouter.ai/api/v1";

fn client(http: Http, base_url: &str, purpose: LLMPurpose, model: &str) -> OpenAICompatibleLLM {
    keyed("key", http, base_url, purpose, model)
}

fn keyed(key: &str, http: Http, base_url: &str, purpose: LLMPurpose, model: &str) -> OpenAICompatibleLLM {
    let models = HashMap::from([(purpose, model.to_string())]);
    OpenAICompatibleLLM::new(key, http, base_url, models, LLMOptions::default()).unwrap()
}

async fn generate(
    llm: &OpenAICompatibleLLM,
    purpose: LLMPurpose,
    messages: &[Message],
    ledger: Option<&Ledger>,
) -> Result<Generation<Value>, LLMError> {
    let schema = result_model();
    llm.generate_value(purpose, messages, &schema, ledger).await
}

fn completion(content: Value, usage: Value) -> Step {
    reply(200, json!({"choices": [{"message": {"content": content}}], "usage": usage}))
}

fn truncated(content: &str) -> Step {
    reply(
        200,
        json!({"choices": [{"message": {"content": content}, "finish_reason": "length"}], "usage": {"completion_tokens": 9}}),
    )
}

fn stopped(content: &str, written: Option<i64>) -> Step {
    let mut body = json!({"choices": [{"message": {"content": content}, "finish_reason": "stop"}]});
    if let Some(written) = written {
        body["usage"] = json!({"completion_tokens": written});
    }
    reply(200, body)
}

fn caps(script: &Script) -> Vec<Value> {
    script.bodies().iter().map(|body| body["max_tokens"].clone()).collect()
}

fn capped(max_dollars: Option<f64>) -> Ledger {
    Ledger::new(Limits { max_dollars, ..Limits::default() })
}

/// Runs `future` until `signal` fires, then drops it, which is how a Rust caller cancels. True when it was cancelled.
async fn cancelled<F: Future>(future: F, signal: &Notify) -> bool {
    tokio::select! {
        _ = future => false,
        _ = signal.notified() => true,
    }
}

fn ok(response: Response) -> BoxFuture<'static, Result<Response, TransportError>> {
    Box::pin(async move { Ok(response) })
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-12 + 1e-6 * b.abs()
}

/// A cached message ends in a breakpoint, which Bedrock needs before it caches anything, and the cache counts a
/// provider reports are summed over the calls a repair makes.
#[tokio::test]
async fn test_a_cached_prefix_is_marked_and_its_cache_tokens_are_counted() {
    let cached = json!({"prompt_tokens": 20, "completion_tokens": 5, "cost": 0.001,
                        "prompt_tokens_details": {"cached_tokens": 12, "cache_write_tokens": 0}});
    let written = json!({"prompt_tokens": 20, "completion_tokens": 5, "cost": 0.001,
                         "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 12}});
    let script =
        Script::new([completion(json!(r#"{"count":"wrong"}"#), written), completion(json!(r#"{"count":3}"#), cached)]);
    let llm = client(script.http(), "https://llm.test/v1/", LLMPurpose::Compose, "reader");
    let messages = [Message::user("State").cached(), Message::user("Count")];
    let result = generate(&llm, LLMPurpose::Compose, &messages, None).await.unwrap();
    assert_eq!((result.cost.cache_read_tokens, result.cost.cache_write_tokens), (Some(12), Some(12)));
    let body = &script.bodies()[0];
    assert_eq!(
        body["messages"][0],
        json!({"role": "user", "content": [{"type": "text", "text": "State", "cache_control": {"type": "ephemeral"}}]})
    );
    assert_eq!(body["messages"][1], json!({"role": "user", "content": "Count"}));
}

/// The gateway ignores `cache_control` for an OpenAI model, which then writes its cache at the end of every request.
#[tokio::test]
async fn test_the_gateway_marks_an_openai_model_with_its_own_breakpoint() {
    for (model, field) in [("openai/gpt-6-luna", "prompt_cache_breakpoint"), ("anthropic/claude", "cache_control")] {
        let script = Script::new([completion(json!(r#"{"count":3}"#), json!({"cost": 0.0}))]);
        let models = HashMap::from([(LLMPurpose::Compose, model.to_string())]);
        let options = LLMOptions { provider: LLMProvider::Gateway, ..LLMOptions::default() };
        let llm = OpenAICompatibleLLM::new("key", script.http(), "https://llm.test/v1/", models, options).unwrap();
        generate(&llm, LLMPurpose::Compose, &[Message::user("State").cached()], None).await.unwrap();
        let body = &script.bodies()[0];
        assert!(body["messages"][0]["content"][0].get(field).is_some(), "{model}: {body}");
        assert_eq!(body.get("prompt_cache_options").is_some(), field == "prompt_cache_breakpoint", "{model}");
    }
    // Explicit mode with no mark would cache nothing, so an endpoint that takes no mark is not asked for it.
    let script = Script::new([completion(json!(r#"{"count":3}"#), json!({"cost": 0.0}))]);
    let models = HashMap::from([(LLMPurpose::Compose, "openai/gpt-6-luna".to_string())]);
    let options = LLMOptions { provider: LLMProvider::Gateway, cache_breakpoints: false, ..LLMOptions::default() };
    let llm = OpenAICompatibleLLM::new("key", script.http(), "https://llm.test/v1/", models, options).unwrap();
    generate(&llm, LLMPurpose::Compose, &[Message::user("State").cached()], None).await.unwrap();
    assert!(script.bodies()[0].get("prompt_cache_options").is_none());
}

#[tokio::test]
async fn test_schema_repair_keeps_images_and_accounts_for_both_calls() {
    let png = b"\x89PNG\r\n\x1a\nimage".to_vec();
    let jpeg = b"\xff\xd8\xffimage".to_vec();
    let usage = json!({"prompt_tokens": 20, "completion_tokens": 5, "cost": 0.001});
    let script = Script::new([
        completion(json!(r#"{"count":"wrong"}"#), usage.clone()),
        completion(json!(r#"{"count":3}"#), usage),
    ]);
    let llm = client(script.http(), "https://llm.test/v1/", LLMPurpose::Compose, "reader");
    let message = Message {
        role: Role::User,
        content: "Count".into(),
        images: vec![Bytes(png.clone()), Bytes(jpeg.clone())],
        cache_through: false,
    };
    let result = generate(&llm, LLMPurpose::Compose, &[message], None).await.unwrap();
    assert_eq!(result.data["count"], 3);
    assert_eq!(result.cost.basis, CostBasis::Metered);
    assert_eq!(result.cost.dollars, Some(0.002));
    assert_eq!((result.cost.input_tokens, result.cost.output_tokens), (40, 10));
    assert_eq!(result.cost.purpose, Some(LLMPurpose::Compose));
    for request in script.requests() {
        assert_eq!(request.url, "https://llm.test/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer key"));
    }
    let bodies = script.bodies();
    let body = &bodies[0];
    assert_eq!(body["model"], "reader");
    // A routed request caps its output, so a degenerate generation ends in seconds rather than minutes.
    assert_eq!(body["max_tokens"], 32_768);
    // Strict output requires every property and no defaults; a docstring is the field's only guidance.
    let json_schema = &body["response_format"]["json_schema"];
    let schema = &json_schema["schema"];
    let properties = schema["properties"].as_object().unwrap();
    assert_eq!(json_schema["strict"], true);
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(properties.keys().collect::<Vec<_>>()));
    assert!(properties.values().all(|field| field.get("default").is_none()));
    assert_eq!(properties["tags"]["description"], "What was counted.");
    assert_eq!(body["provider"], json!({"require_parameters": true, "sort": "latency"}));
    assert_eq!(
        body["messages"][0],
        json!({"role": "user", "content": [
            {"type": "text", "text": "Count"},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", base64::encode(&png))}},
            {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{}", base64::encode(&jpeg))}},
        ]})
    );
    let retry = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(retry.len(), 3);
    let last = retry[2].to_string();
    assert!(last.contains("Validation errors") && last.contains("count"));
}

#[tokio::test]
async fn test_unknown_price_retains_all_token_counts() {
    for (first, second) in [(Value::Null, Value::Null), (json!(0.01), Value::Null), (Value::Null, json!(0.02))] {
        let script = Script::new([
            completion(json!("not json"), json!({"prompt_tokens": 7, "completion_tokens": 2, "cost": first})),
            completion(json!(r#"{"count":0}"#), json!({"prompt_tokens": 7, "completion_tokens": 2, "cost": second})),
        ]);
        let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "planner");
        let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
        assert_eq!((result.cost.basis, result.cost.dollars), (CostBasis::Unknown, None));
        assert_eq!((result.cost.input_tokens, result.cost.output_tokens), (14, 4));
    }
}

#[tokio::test]
async fn test_a_priced_response_names_the_model_that_served_it_on_the_cost_line() {
    let llm_for = |script: &Script| client(script.http(), "https://llm.test", LLMPurpose::Compose, "requested");
    let usage = json!({"prompt_tokens": 7, "completion_tokens": 2, "cost": 0.01});

    let served = Script::new([reply(
        200,
        json!({"model": "provider/served-build", "choices": [{"message": {"content": r#"{"count":0}"#}}], "usage": usage}),
    )]);
    let result = generate(&llm_for(&served), LLMPurpose::Compose, &[], None).await.unwrap();
    assert_eq!((result.cost.basis, result.cost.model.as_deref()), (CostBasis::Metered, Some("provider/served-build")));

    // A response that names no model falls back to the one asked for.
    let silent = Script::new([completion(json!(r#"{"count":0}"#), usage)]);
    let result = generate(&llm_for(&silent), LLMPurpose::Compose, &[], None).await.unwrap();
    assert_eq!(result.cost.model.as_deref(), Some("requested"));
}

#[tokio::test]
async fn test_exactly_one_retry_then_llm_error() {
    let key = "sk-secret-key";
    // A rejected property is named in the error's path, and the model can name one after anything it read.
    let content = format!(r#"{{"{key}":1}}"#);
    let script = Script::new([completion(json!(content), Value::Null), completion(json!(content), Value::Null)]);
    let llm = keyed(key, script.http(), "https://llm.test", LLMPurpose::Compose, "planner");
    let error = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap_err();
    assert!(error.to_string().contains("after one retry"), "{error}");
    assert_eq!(script.requests().len(), 2);
    assert!(!error.to_string().contains(key));
}

#[tokio::test]
async fn test_invalid_image_is_not_silently_dropped() {
    let script = Script::new([]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "planner");
    let message = Message {
        role: Role::User,
        content: "See image".into(),
        images: vec![Bytes(b"GIF89a".to_vec())],
        cache_through: false,
    };
    let error = generate(&llm, LLMPurpose::Compose, &[message], None).await.unwrap_err();
    assert!(error.to_string().contains("PNG and JPEG"));
    assert!(script.requests().is_empty(), "an unsupported image must fail before sending");
}

#[tokio::test(start_paused = true)]
async fn test_an_overloaded_model_is_retried_then_reported_without_a_schema_repair() {
    // A 429 is a transport condition: repeat it, then report it rather than asking to fix the JSON. Python shortens the
    // ladder to three requests; the full one is six.
    let rate_limited = format!("rate limited{}", "x".repeat(2000));
    let script = Script::new((0..6).map(|_| text(429, &rate_limited)));
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "planner");
    let ledger = capped(None);
    let error = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap_err();
    assert_eq!(ledger.state().lines.iter().map(|line| line.physical_requests).sum::<Option<i64>>(), Some(6));
    assert_eq!(ledger.breakdown().known_dollars(), 0.0);
    assert!(matches!(error, LLMError::RetriesExhausted(_)));
    assert!(error.to_string().contains("429") && error.to_string().len() < 500);
    assert_eq!(script.requests().len(), 6);
}

#[tokio::test]
async fn test_a_retry_reserves_its_own_call_and_keeps_an_unreadable_attempts_cost() {
    // A re-ask is a second billable generation: it must spend budget and never lose its cost.
    let unreadable = || reply(200, json!({"choices": [], "usage": {"cost": 0.02, "prompt_tokens": "invalid"}}));
    let script = Script::new([unreadable(), unreadable(), completion(json!(r#"{"count":1}"#), json!({"cost": 0.01}))]);
    let llm = client(script.http(), "https://llm.test/v1/", LLMPurpose::Compose, "reader");
    let messages = [Message::user("Count")];
    let ledger = Ledger::new(Limits { max_llm_calls: Some(1), ..Limits::default() });
    let error = generate(&llm, LLMPurpose::Compose, &messages, Some(&ledger)).await.unwrap_err();
    assert!(matches!(error, LLMError::Budget(_)));
    assert_eq!(script.requests().len(), 1);
    let result = generate(&llm, LLMPurpose::Compose, &messages, Some(&Ledger::new(Limits::default()))).await.unwrap();
    // The first attempt's usage could not be read, so the total cannot claim to be metered.
    assert_eq!(script.requests().len(), 3);
    assert_eq!(result.data["count"], 1);
    assert_eq!((result.cost.basis, result.cost.dollars), (CostBasis::Unknown, None));
}

#[tokio::test(start_paused = true)]
async fn test_an_error_status_retry_does_not_add_llm_cost() {
    let script = Script::new([text(503, ""), completion(json!(r#"{"count":1}"#), json!({"cost": 0.01}))]);
    let ledger = Ledger::new(Limits { max_llm_calls: Some(2), ..Limits::default() });
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "reader");
    let result = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap();
    ledger.record([result.cost.clone()]).unwrap();
    assert_eq!(ledger.state().llm_calls, 2);
    assert_eq!(result.cost.physical_requests, Some(2));
    assert_eq!((result.cost.basis, result.cost.dollars), (CostBasis::Metered, Some(0.01)));
    assert!(!ledger.breakdown().has_unknown());
}

#[tokio::test]
async fn test_a_response_cut_off_at_the_routed_cap_is_asked_once_more() {
    // A provider's decoder can write whitespace inside the JSON until the cap; asked again, it answered.
    let script = Script::new([truncated(r#"{"count":""#), stopped(r#"{"count":5}"#, None)]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "composer");
    let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
    assert_eq!(result.data["count"], 5);
    assert_eq!(script.requests().len(), 2);
    assert_eq!(caps(&script), [json!(32_768), json!(32_768)]);
    assert_eq!(result.cost.physical_requests, Some(2));
}

#[tokio::test]
async fn test_a_response_that_ran_out_of_tokens_before_any_text_is_truncation() {
    // A reasoning model can spend its whole output maximum before it writes; that is not an empty or refused completion.
    let empty = || reply(200, json!({"choices": [{"message": {"content": null}, "finish_reason": "length"}]}));
    let script = Script::new([empty(), empty()]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "reader");
    let error = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap_err();
    assert!(error.to_string().contains("cut off"));
    assert_eq!(script.requests().len(), 2);
}

#[tokio::test]
async fn test_json_that_ends_mid_value_is_truncation_even_when_the_provider_says_it_stopped() {
    let cut = || stopped(r#"{"count":"cut off mid-str"#, Some(7));
    let script = Script::new([cut(), cut()]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "reader");
    let error = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap_err();
    assert!(error.to_string().contains("cut off before its JSON ended (compose)"), "{error}");
    assert!(!error.to_string().contains("schema"));
    assert_eq!(script.requests().len(), 2);
}

#[tokio::test]
async fn test_a_response_the_provider_filtered_is_named_as_filtered_not_cut_off() {
    let filtered =
        reply(200, json!({"choices": [{"message": {"content": r#"{"count":"#}, "finish_reason": "content_filter"}]}));
    let script = Script::new([filtered]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "reader");
    let error = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap_err();
    assert_eq!(error.fault().map(|fault| fault.class), Some(fastbrowse_core::llm::FaultClass::Filtered));
    assert!(!error.to_string().contains("cut off"), "{error}");
    assert_eq!(script.requests().len(), 1);
}

#[tokio::test]
async fn test_complete_json_marked_truncated_never_becomes_a_citable_read() {
    let script = Script::new([truncated(r#"{"count":5}"#), truncated(r#"{"count":5}"#)]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "reader");
    let error = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap_err().to_string();
    assert!(error.contains("cut off") && error.ends_with("(compose)"), "{error}");
    assert_eq!(script.requests().len(), 2);
}

#[test]
fn test_a_strict_schema_states_the_array_bounds_validation_enforces() {
    // A model is held only to rules it was told: the bound validation checks goes out in the schema.
    let bounded = ModelTy::frozen(
        "Bounded",
        vec![Field::default("items", Ty::list(Ty::Str).constrained("maxItems", 2), json!([]))],
    )
    .ty();
    let strict = strict_schema(&json_schema(&bounded)).unwrap().to_string();
    assert!(strict.contains("\"maxItems\":2") && !strict.contains("default"), "{strict}");
}

#[test]
fn test_a_strict_schema_refuses_a_map_with_free_keys() {
    // Gemini through the Vercel AI Gateway returns such a map empty where OpenRouter fills it.
    let keyed = ModelTy::frozen("Keyed", vec![Field::required("entries", Ty::map(Ty::Int))]).ty();
    let error = strict_schema(&json_schema(&keyed)).unwrap_err();
    assert!(error.to_string().contains("free keys"));
}

#[tokio::test(start_paused = true)]
async fn test_cancelled_generation_records_dispatched_costs_and_paid_retries_once() {
    for paid_retry in [false, true] {
        for max_dollars in [None, Some(1.0)] {
            let mut steps = vec![];
            if paid_retry {
                steps.push(completion(json!(r#"{"count":"wrong"}"#), json!({"cost": 0.01})));
            }
            steps.push(Step::Cancel);
            let script = Script::new(steps);
            let ledger = capped(max_dollars);
            let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "planner");
            assert!(cancelled(generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)), &script.cancel).await);
            let lines = ledger.state().lines.clone();
            assert_eq!(lines.len(), if paid_retry { 2 } else { 1 });
            assert_eq!(
                lines.iter().map(|line| line.physical_requests).sum::<Option<i64>>(),
                Some(script.requests().len() as i64)
            );
            assert_eq!((lines.last().unwrap().basis, lines.last().unwrap().dollars), (CostBasis::Unknown, None));
            if paid_retry {
                assert_eq!(lines[0].dollars, Some(0.01));
            }
            if max_dollars.is_some() {
                assert!(ledger.check(0.0).unwrap_err().to_string().contains("reported no cost"));
            }
        }
    }
}

#[tokio::test]
async fn test_cancelled_generation_before_dispatch_does_not_wait_or_record_spend() {
    // Python stops the call inside a patched `_send`; a Rust future dropped before it is polled has sent nothing.
    let script = Script::new([]);
    let ledger = capped(Some(0.25));
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "planner");
    drop(generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)));
    assert!(script.requests().is_empty());
    assert!(ledger.state().lines.is_empty());
    ledger.check(0.0).unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_abandoned_generation_is_charged_for_its_request_in_flight() {
    // Python waits for the abandoned response and records its metered receipt. Drop cannot wait, so the request in
    // flight is charged as unknown, which a dollar cap then refuses to enforce past.
    for purpose in [LLMPurpose::Compose, LLMPurpose::Compose] {
        let script = Script::new([Step::Cancel]);
        let ledger = capped(Some(0.25));
        let llm = client(script.http(), "https://llm.test", purpose, "model");
        assert!(cancelled(generate(&llm, purpose, &[], Some(&ledger)), &script.cancel).await);
        assert_eq!(ledger.state().llm_calls, 1);
        let lines = ledger.state().lines.clone();
        assert_eq!(lines.len(), 1);
        assert_eq!((lines[0].basis, lines[0].dollars), (CostBasis::Unknown, None));
        assert!(ledger.check(0.0).is_err());
    }
}

fn without_cost(id: &str) -> Value {
    json!({"id": id, "choices": [{"message": {"content": r#"{"count":3}"#}}], "usage": {"prompt_tokens": 7, "completion_tokens": 2}})
}

/// A transport answering completions with `completion` and every GET with `receipt`.
fn receipts(completion: Value, receipt: Value) -> Http {
    answering(move |request| {
        let body = if request.method.as_str() == "GET" { receipt.clone() } else { completion.clone() };
        ok(Response::json(200, &body))
    })
}

#[tokio::test]
async fn test_missing_field_cost_recovers_matching_provider_receipt() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let http = answering(move |request| {
        record.lock().unwrap().push(request.url.clone());
        if request.method.as_str() == "GET" {
            return ok(Response::json(200, &json!({"data": {"id": "generation-1", "total_cost": 0.001}})));
        }
        ok(Response::json(200, &without_cost("generation-1")))
    });
    let ledger = capped(Some(0.25));
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
    let result = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap();
    ledger.record([result.cost.clone()]).unwrap();
    assert_eq!(seen.lock().unwrap().last().unwrap(), "https://openrouter.ai/api/v1/generation?id=generation-1");
    assert_eq!((result.cost.dollars, result.cost.basis), (Some(0.001), CostBasis::Metered));
    assert_eq!(result.cost.input_tokens, 7);
}

#[tokio::test(start_paused = true)]
async fn test_untrusted_or_missing_receipt_keeps_spend_guard() {
    for receipt in [
        json!({"id": "another-generation", "total_cost": 0.0}),
        json!({"id": "generation-1", "total_cost": -1}),
        json!({"id": "generation-1", "total_cost": null}),
    ] {
        let llm = client(
            receipts(without_cost("generation-1"), json!({"data": receipt})),
            OPENROUTER,
            LLMPurpose::Compose,
            "writer",
        );
        let ledger = capped(Some(0.25));
        let result = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap();
        assert!(ledger.record([result.cost]).unwrap_err().to_string().contains("cannot be enforced"));
    }
}

#[tokio::test(start_paused = true)]
async fn test_cancelled_receipt_lookup_bounds_the_generation_charge_from_the_listing_read_before_it() {
    // A capped call reads its model's listing before it sends, so a receipt lookup dropped after the answer is bounded;
    // with no ceiling listed the charge stays unknown and the cap refuses to go on.
    for (listing, basis) in
        [(endpoints(), CostBasis::Bounded), (json!({"data": {"endpoints": []}}), CostBasis::Unknown)]
    {
        let script = Script::new([reply(200, listing), reply(200, without_cost("generation-1")), Step::Cancel]);
        let ledger = capped(Some(0.25));
        let llm = client(script.http(), OPENROUTER, LLMPurpose::Compose, "writer");
        assert!(cancelled(generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)), &script.cancel).await);
        assert!(script.requests()[0].url.ends_with("/models/writer/endpoints"));
        let lines = ledger.state().lines.clone();
        assert_eq!(lines.len(), 1);
        assert_eq!((lines[0].basis, lines[0].input_tokens), (basis, 7));
        assert_eq!(ledger.check(0.0).is_err(), basis == CostBasis::Unknown);
    }
}

#[tokio::test(start_paused = true)]
async fn test_a_dropped_receipt_lookup_bounds_every_request_its_answer_stands_for() {
    // A request that stalled past its deadline carried the same prompt as the retry that was answered, so a receipt
    // lookup dropped after that answer is bounded once for each of them.
    let mut charged = Vec::new();
    for stalled in [false, true] {
        let mut steps = vec![reply(200, endpoints())];
        steps.extend(stalled.then_some(Step::Stall));
        steps.extend([reply(200, without_cost("generation-1")), Step::Cancel]);
        let script = Script::new(steps);
        let ledger = capped(Some(28.0));
        let llm = client(script.http(), OPENROUTER, LLMPurpose::Compose, "writer");
        assert!(cancelled(generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)), &script.cancel).await);
        let lines = ledger.state().lines.clone();
        assert_eq!((lines.len(), lines[0].basis), (1, CostBasis::Bounded));
        charged.push(lines[0].dollars.unwrap());
    }
    assert!((charged[1] - 2.0 * charged[0]).abs() < 1e-12, "{charged:?}");
}

#[tokio::test(start_paused = true)]
async fn test_a_capped_first_call_dropped_in_flight_is_bounded_so_the_run_can_go_on() {
    // A capped run's first call to a model, dropped before any listing had been read, was charged as unknown and the
    // run stopped with "cannot be enforced" (#1291). An uncapped call reads no listing before it sends.
    let (listing, sent) = (format!("{OPENROUTER}/models/writer/endpoints"), format!("{OPENROUTER}/chat/completions"));
    for (max_dollars, steps, urls, basis) in [
        (Some(28.0), vec![reply(200, endpoints()), Step::Cancel], vec![listing, sent.clone()], CostBasis::Bounded),
        (None, vec![Step::Cancel], vec![sent], CostBasis::Unknown),
    ] {
        let script = Script::new(steps);
        let ledger = capped(max_dollars);
        let llm = client(script.http(), OPENROUTER, LLMPurpose::Compose, "writer");
        assert!(cancelled(generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)), &script.cancel).await);
        assert_eq!(script.requests().iter().map(|request| request.url.clone()).collect::<Vec<_>>(), urls);
        let lines = ledger.state().lines.clone();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].basis, basis);
        ledger.check(0.0).unwrap();
    }
}

#[tokio::test]
async fn test_gateway_byok_receipt_includes_estimated_provider_spend() {
    for base_url in ["https://ai-gateway.vercel.sh/v1", OPENROUTER] {
        let receipt = json!({"data": {"id": "generation-byok", "is_byok": true, "total_cost": 0.001, "upstream_inference_cost": 0.3}});
        let llm = client(receipts(without_cost("generation-byok"), receipt), base_url, LLMPurpose::Compose, "writer");
        let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
        assert_eq!(result.cost.basis, CostBasis::Estimated);
        assert!(approx(result.cost.dollars.unwrap(), 0.301));
        assert!(capped(Some(0.25)).record([result.cost]).is_err());
    }
}

#[tokio::test]
async fn test_a_byok_replys_inline_fee_is_settled_from_its_receipt() {
    // The inline cost of a bring-your-own-key reply is the gateway's fee alone; read as the charge, a cap of a quarter
    // passed a call that spent thirty cents upstream.
    let mut completion = without_cost("generation-byok");
    completion["usage"]["cost"] = json!(0.001);
    completion["usage"]["is_byok"] = json!(true);
    let receipt = json!({"data": {"id": "generation-byok", "is_byok": true, "total_cost": 0.001, "upstream_inference_cost": 0.3}});
    let llm = client(receipts(completion, receipt), OPENROUTER, LLMPurpose::Compose, "writer");
    let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
    assert_eq!(result.cost.basis, CostBasis::Estimated);
    assert!(approx(result.cost.dollars.unwrap(), 0.301));
}

#[tokio::test(start_paused = true)]
async fn test_byok_receipt_without_valid_upstream_keeps_unknown_cost() {
    for upstream in [None, Some(Value::Null), Some(json!(-1)), Some(json!("invalid"))] {
        for base_url in ["https://ai-gateway.vercel.sh/v1", OPENROUTER] {
            let mut receipt = json!({"id": "byok", "is_byok": true, "total_cost": 0});
            if let Some(upstream) = &upstream {
                receipt["upstream_inference_cost"] = upstream.clone();
            }
            let completion = json!({"id": "byok", "choices": [{"message": {"content": r#"{"count":3}"#}}]});
            let llm = client(receipts(completion, json!({"data": receipt})), base_url, LLMPurpose::Compose, "writer");
            let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
            assert_eq!(result.cost.basis, CostBasis::Unknown, "{upstream:?} {base_url}");
            assert!(capped(Some(0.25)).record([result.cost]).unwrap_err().to_string().contains("cannot be enforced"));
        }
    }
}

#[tokio::test]
async fn test_receipt_does_not_double_count_normal_provider_spend() {
    for base_url in ["https://ai-gateway.vercel.sh/v1", OPENROUTER] {
        for (byok, upstream, basis, amount) in [
            (Some(json!(false)), json!(0.3), CostBasis::Metered, Some(0.001)),
            (Some(json!(true)), json!(0), CostBasis::Metered, Some(0.001)),
            (None, json!(0.3), CostBasis::Estimated, Some(0.301)),
            (Some(json!("true")), json!(0.3), CostBasis::Unknown, None),
        ] {
            let mut receipt = json!({"id": "generation", "total_cost": 0.001, "upstream_inference_cost": upstream});
            if let Some(byok) = &byok {
                receipt["is_byok"] = byok.clone();
            }
            let completion = json!({"id": "generation", "choices": [{"message": {"content": r#"{"count":3}"#}}]});
            // A distrusted receipt on OpenRouter goes on to a price lookup; this one has no price list, so it stays
            // unknown as the Python test's handler leaves it.
            let llm = client(receipts(completion, json!({"data": receipt})), base_url, LLMPurpose::Compose, "writer");
            let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
            assert_eq!(result.cost.basis, basis, "{byok:?} {base_url}");
            match amount {
                None => assert_eq!(result.cost.dollars, None),
                Some(amount) => assert!(approx(result.cost.dollars.unwrap(), amount)),
            }
        }
    }
}

fn endpoints() -> Value {
    json!({"data": {"id": "writer", "endpoints": [
        {"context_length": 1000, "pricing": {"prompt": "0.000001", "completion": "0.000004", "request": "0"}},
        {"context_length": 2000, "max_completion_tokens": 500, "pricing": {"prompt": "0.000002", "completion": "0.000003", "image": "0.01", "discount": 0.5}},
    ]}})
}

/// The largest window at the highest token price, the image fee once, and the BYOK fee on top.
const CEILING: f64 = (2000.0 * 0.000004 + 0.01) * 1.05;

#[tokio::test(start_paused = true)]
async fn test_requests_without_a_response_are_bounded_so_a_capped_run_can_go_on() {
    // Every attempt timed out, so no cost was reported; the run must hear the failure, not a stopped budget. Python
    // shortens the ladder to two requests; all six are bounded here, from one price lookup.
    let looked_up = Arc::new(Mutex::new(Vec::new()));
    let record = looked_up.clone();
    let http = answering(move |request| {
        if request.method.as_str() == "GET" {
            record.lock().unwrap().push(url::Url::parse(&request.url).unwrap().path().to_string());
            return ok(Response::json(200, &endpoints()));
        }
        Box::pin(async { Err(TransportError::Timeout("ReadTimeout")) })
    });
    let image = Message {
        role: Role::User,
        content: "Write".into(),
        images: vec![Bytes(b"\x89PNG\r\n\x1a\n0".to_vec())],
        cache_through: false,
    };
    let ledger = capped(Some(28.0));
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
    let error = generate(&llm, LLMPurpose::Compose, &[image], Some(&ledger)).await.unwrap_err();
    assert!(matches!(error, LLMError::RetriesExhausted(_)), "{error}");
    assert_eq!(*looked_up.lock().unwrap(), ["/api/v1/models/writer/endpoints"]);
    let lines = ledger.state().lines.clone();
    assert_eq!(lines.len(), 6);
    assert!(lines.iter().all(|line| line.basis == CostBasis::Bounded));
    assert!(approx(ledger.breakdown().known_dollars(), 6.0 * CEILING));
    ledger.check(0.0).unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_the_prompt_room_is_the_largest_window_less_its_listed_output_and_is_read_once() {
    let looked_up = Arc::new(Mutex::new(0));
    let count = looked_up.clone();
    let http = answering(move |_| {
        *count.lock().unwrap() += 1;
        ok(Response::json(200, &endpoints()))
    });
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "reader");
    assert_eq!(llm.context_tokens(LLMPurpose::Compose).await, Some(1500));
    assert_eq!(llm.context_tokens(LLMPurpose::Compose).await, Some(1500));
    assert_eq!(*looked_up.lock().unwrap(), 1);
    // A host that lists no windows is not asked.
    let script = Script::default();
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Compose, "reader");
    assert_eq!(llm.context_tokens(LLMPurpose::Compose).await, None);
    assert!(script.requests().is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_malformed_success_retains_an_unreceipted_physical_request() {
    for (base, basis) in [("https://llm.test", CostBasis::Unknown), (OPENROUTER, CostBasis::Bounded)] {
        for body in ["not JSON", "null", "[]"] {
            let http = answering(move |request| {
                if request.url.ends_with("/endpoints") {
                    return ok(Response::json(200, &endpoints()));
                }
                ok(Response::new(200, body))
            });
            let ledger = capped(None);
            let llm = client(http, base, LLMPurpose::Compose, "writer");
            let error = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap_err();
            assert!(matches!(error, LLMError::Failed(_)), "{error}");
            let lines = ledger.state().lines.clone();
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].physical_requests, Some(1));
            assert_eq!(lines[0].basis, basis, "{base}: {body}");
            assert_eq!(lines[0].dollars.is_none(), basis == CostBasis::Unknown);
            if let Some(dollars) = lines[0].dollars {
                assert!(dollars > 0.0);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn test_a_response_without_cost_or_receipt_is_bounded() {
    let http = answering(|request| {
        if request.url.ends_with("/endpoints") {
            return ok(Response::json(200, &endpoints()));
        }
        if request.method.as_str() == "GET" {
            return ok(Response::new(404, ""));
        }
        ok(Response::json(200, &without_cost("generation-1")))
    });
    let ledger = capped(Some(28.0));
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
    let result = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap();
    ledger.record([result.cost.clone()]).unwrap();
    assert_eq!(result.cost.basis, CostBasis::Bounded);
    assert!(approx(result.cost.dollars.unwrap(), 2000.0 * 0.000004 * 1.05));
    assert_eq!(result.cost.input_tokens, 7);
}

// A request far smaller than its model's window is bounded by what it sent: a cancelled one-field prompt to a model
// with a large window was charged as if it had filled that window.
#[tokio::test(start_paused = true)]
async fn test_a_small_request_is_bounded_by_its_own_bytes_and_output_cap_not_the_window() {
    let sent = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let seen = sent.clone();
    let http = answering(move |request| {
        if request.url.ends_with("/endpoints") {
            return ok(Response::json(
                200,
                &json!({"data": {"endpoints": [
                    {"context_length": 1_000_000, "pricing": {"prompt": "0.000001", "completion": "0.000004"}}
                ]}}),
            ));
        }
        if request.method.as_str() == "GET" {
            return ok(Response::new(404, ""));
        }
        *seen.lock().unwrap() = request.body.len();
        ok(Response::json(200, &without_cost("generation-1")))
    });
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
    let result = generate(&llm, LLMPurpose::Compose, &[], None).await.unwrap();
    let tokens = *sent.lock().unwrap() as f64 + ROUTED_OUTPUT_TOKENS as f64;
    assert_eq!(result.cost.basis, CostBasis::Bounded);
    assert!(approx(result.cost.dollars.unwrap(), tokens * 0.000004 * 1.05), "{:?}", result.cost.dollars);
}

// An image can bill prompt tokens beside its per-image fee at a rate no listing publishes, so a request that carries one
// is bounded by the whole window, plus the per-image fee, however short its text.
#[tokio::test(start_paused = true)]
async fn test_a_request_with_an_image_keeps_the_window_bound() {
    let http = answering(|request| {
        if request.url.ends_with("/endpoints") {
            return ok(Response::json(
                200,
                &json!({"data": {"endpoints": [
                    {"context_length": 1_000_000, "pricing": {"prompt": "0.000001", "completion": "0.000004", "image": "0.01"}}
                ]}}),
            ));
        }
        if request.method.as_str() == "GET" {
            return ok(Response::new(404, ""));
        }
        ok(Response::json(200, &without_cost("generation-1")))
    });
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
    let message = Message {
        role: Role::User,
        content: "Count".into(),
        images: vec![Bytes(b"\x89PNG\r\n\x1a\nimage".to_vec())],
        cache_through: false,
    };
    let result = generate(&llm, LLMPurpose::Compose, &[message], None).await.unwrap();
    assert_eq!(result.cost.basis, CostBasis::Bounded);
    assert!(approx(result.cost.dollars.unwrap(), (1_000_000.0 * 0.000004 + 0.01) * 1.05), "{:?}", result.cost.dollars);
}

#[tokio::test(start_paused = true)]
async fn test_a_gateway_response_without_cost_or_receipt_is_bounded() {
    // The gateway's endpoints payload as it serves one: a dearer priority tier on one endpoint, a peak multiplier and
    // a dearer zone on the other. The dearest is the zone's 0.0000025 at peak, 0.000005, against 0.0000045 on the
    // priority tier.
    let looked_up = Arc::new(Mutex::new(Vec::new()));
    let record = looked_up.clone();
    let http = answering(move |request| {
        if request.url.ends_with("/endpoints") {
            record.lock().unwrap().push(url::Url::parse(&request.url).unwrap().path().to_string());
            return ok(Response::json(
                200,
                &json!({"data": {"endpoints": [
                    {"context_length": 1000, "pricing": {"prompt": "0.0000003", "completion": "0.0000025", "request": "0",
                        "discount": 0, "service_tiers": {"priority": {"prompt": "0.00000054", "completion": "0.0000045"}}}},
                    {"context_length": 2000, "pricing": {"prompt": "0.0000005", "completion": "0.000002", "web_search": "0",
                        "peak_pricing": {"multiplier": 2, "windows": [{"start_minute_utc": 60, "end_minute_utc": 240}]}},
                        "inference_regions": [{"scope": "zone", "geo_region": "us",
                            "pricing": {"prompt": "0.00000075", "completion": "0.0000025"}}]},
                    {"context_length": 1000, "pricing": {"prompt": "0.0000001"}, "inference_regions": null},
                ]}}),
            ));
        }
        if request.method.as_str() == "GET" {
            return ok(Response::json(404, &json!({"error": "Usage event not found"})));
        }
        ok(Response::json(200, &without_cost("gen_1")))
    });
    let ledger = capped(Some(28.0));
    let llm = client(http, "https://ai-gateway.vercel.sh/v1", LLMPurpose::Compose, "google/writer");
    let result = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap();
    ledger.record([result.cost.clone()]).unwrap();
    assert_eq!(*looked_up.lock().unwrap(), ["/v1/models/google/writer/endpoints"]);
    assert_eq!(result.cost.basis, CostBasis::Bounded);
    assert!(approx(result.cost.dollars.unwrap(), 2000.0 * 0.000005 * 1.05));
    ledger.check(0.0).unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_a_price_overridden_for_part_of_the_week_is_bounded_by_its_dearest() {
    // OpenRouter lists DeepSeek's weekend and off-peak prices as `overrides`, each a price set with the window it
    // holds in. Read as one price, the list failed the whole lookup, so compose sent 8.44 MB unpacked (#760).
    // A long-prompt set names its threshold as `min_prompt_tokens`; read as a price, 272000 dollars a token bounded
    // one unanswered call at $299,880,000,000.
    let http = answering(move |request| {
        if request.url.ends_with("/endpoints") {
            return ok(Response::json(
                200,
                &json!({"data": {"endpoints": [
                    {"context_length": 2000, "max_completion_tokens": 500, "pricing": {
                        "prompt": "0.0000003", "completion": "0.0000025", "discount": 0,
                        "overrides": [
                            {"utc_days": ["saturday", "sunday"], "prompt": "0.00000015", "completion": "0.0000006"},
                            {"utc_start": 0, "utc_end": 100, "prompt": "0.000001", "completion": "0.000004"},
                            {"min_prompt_tokens": 272000, "prompt": "0.0000006", "completion": "0.000003"},
                        ]}},
                ]}}),
            ));
        }
        if request.method.as_str() == "GET" {
            return ok(Response::json(404, &json!({"error": "Usage event not found"})));
        }
        ok(Response::json(200, &without_cost("gen_1")))
    });
    let ledger = capped(Some(28.0));
    let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
    assert_eq!(llm.context_tokens(LLMPurpose::Compose).await, Some(1500));
    let result = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap();
    assert_eq!(result.cost.basis, CostBasis::Bounded);
    assert!(approx(result.cost.dollars.unwrap(), 2000.0 * 0.000004 * 1.05));
}

#[tokio::test(start_paused = true)]
async fn test_a_price_with_no_ceiling_keeps_the_spend_guard() {
    for price in [json!("-1"), json!("free"), Value::Null] {
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = lookups.clone();
        let http = answering(move |request| {
            if request.method.as_str() == "GET" {
                counted.fetch_add(1, Ordering::SeqCst);
                let endpoint = json!({"context_length": 1000, "pricing": {"prompt": "0.000001", "completion": price}});
                return ok(Response::json(200, &json!({"data": {"endpoints": [endpoint]}})));
            }
            Box::pin(async { Err(TransportError::Timeout("ReadTimeout")) })
        });
        let ledger = capped(Some(28.0));
        let llm = client(http, OPENROUTER, LLMPurpose::Compose, "writer");
        let error = generate(&llm, LLMPurpose::Compose, &[], Some(&ledger)).await.unwrap_err();
        assert!(matches!(error, LLMError::Budget(_)) && error.to_string().contains("cannot be enforced"), "{error}");
        assert!(ledger.breakdown().has_unknown());
        // No ceiling is cached from a price that cannot hold one, so the capped call's read before it sends and each
        // unanswered request ask again.
        assert_eq!(lookups.load(Ordering::SeqCst), 7);
    }
}

#[test]
fn test_extra_fields_cannot_replace_the_ones_the_client_sets() {
    let extra: Map<String, Value> =
        serde_json::from_value(json!({"response_format": {}, "model": "x", "top_k": 1})).unwrap();
    let options = LLMOptions { extra_body: extra, ..LLMOptions::default() };
    let error =
        OpenAICompatibleLLM::new("", Script::new([]).http(), "http://127.0.0.1:8000/v1", HashMap::new(), options)
            .err()
            .unwrap();
    assert!(error.contains("model, response_format"), "{error}");
}

/// `FASTBROWSE_LLM_EXTRA_BODY` is the operator's to fill, a provider's own token included, and nothing structural tells
/// a credential among its values. The provider gets it whole; the trace keeps its keys, each value withheld (#1381).
#[tokio::test]
async fn test_the_trace_keeps_the_extra_bodys_keys_and_withholds_its_values() {
    let extra: Map<String, Value> =
        serde_json::from_value(json!({"top_k": 20, "routing": {"token": "xb-t0ken"}})).unwrap();
    let script = Script::new([completion(json!(r#"{"count": 1}"#), json!({}))]);
    let trace = Trace::collecting();
    let models = HashMap::from([(LLMPurpose::Compose, "m".to_string())]);
    let options = LLMOptions { extra_body: extra, ..LLMOptions::default() };
    let llm = OpenAICompatibleLLM::new("key", script.traced(&trace), "https://llm.test/v1", models, options).unwrap();
    generate(&llm, LLMPurpose::Compose, &[Message::user("?")], None).await.unwrap();
    let sent = script.bodies()[0].clone();
    assert_eq!((sent["top_k"].clone(), sent["routing"]["token"].clone()), (json!(20), json!("xb-t0ken")));
    let http: Vec<Value> = trace.events().into_iter().filter(|event| event["event"] == "http").collect();
    let request = &http[0]["request"];
    assert_eq!(
        (request["top_k"].clone(), request["routing"].clone()),
        (json!("<withheld>"), json!({"token": "<withheld>"}))
    );
    assert_eq!(request["model"], "m", "what the client wrote is traced as it was sent");
}

#[tokio::test]
async fn test_an_error_that_echoes_a_key_from_a_custom_header_is_scrubbed() {
    let script = Script::new([Step::Reply(Response::json(400, &json!({"error": {"message": "bad key sk-custom"}})))]);
    let options = LLMOptions { auth_header: Some("x-gateway-key"), ..LLMOptions::default() };
    let models = HashMap::from([(LLMPurpose::Compose, "m".to_string())]);
    let llm = OpenAICompatibleLLM::new("sk-custom", script.http(), "https://llm.test", models, options).unwrap();
    let error = generate(&llm, LLMPurpose::Compose, &[Message::user("?")], None).await.unwrap_err().to_string();
    assert_eq!(script.requests()[0].header("x-gateway-key"), Some("sk-custom"));
    assert!(!error.contains("sk-custom"), "{error}");
}

/// OpenRouter relays OpenAI's moderation flag on a prompt as a 400 (#1737): the request is refused as sent, once, and
/// not as a failed answer or a refused key.
#[tokio::test]
async fn test_a_provider_moderation_400_is_a_refused_request() {
    let flagged = json!({"error": {
        "message": "Invalid prompt: your prompt was flagged as potentially violating our usage policy.",
        "code": 400,
        "metadata": {"provider_name": "OpenAI"},
    }});
    let script = Script::new([Step::Reply(Response::json(400, &flagged))]);
    let models = HashMap::from([(LLMPurpose::Action, "m".to_string())]);
    let llm = OpenAICompatibleLLM::new("k", script.http(), "https://llm.test", models, LLMOptions::default()).unwrap();
    let error = generate(&llm, LLMPurpose::Action, &[Message::user("?")], None).await.unwrap_err();
    let LLMError::Refused(fault) = &error else { panic!("{error:?}") };
    assert_eq!((fault.class, fault.purpose), (FaultClass::Http(400), Some(LLMPurpose::Action)));
    assert_eq!(script.requests().len(), 1);
}

/// Claude Haiku 5.5 answers the driver's schema with a 400 before it writes anything (#1891). The schema is stated in
/// the prompt instead, and later requests skip the refusal.
#[tokio::test]
async fn test_a_schema_claude_cannot_compile_is_stated_in_the_prompt() {
    let refused = || {
        let message = "The compiled grammar is too large, which would cause performance issues.";
        reply(400, json!({"error": {"message": message, "code": 400}}))
    };
    let answered = || completion(json!("```json\n{\"count\": 3}\n```"), json!({"cost": 0.001}));
    for routing in [LLMOptions::default().provider_routing, Some(gateway_provider_routing())] {
        let script = Script::new([refused(), answered(), answered()]);
        let models = HashMap::from([(LLMPurpose::Action, "anthropic/claude-haiku-5.5".to_string())]);
        let options = LLMOptions { provider_routing: routing, ..LLMOptions::default() };
        let llm = OpenAICompatibleLLM::new("k", script.http(), "https://llm.test", models, options).unwrap();
        for _ in 0..2 {
            let result = generate(&llm, LLMPurpose::Action, &[Message::user("?")], None).await.unwrap();
            assert_eq!(result.data["count"], 3);
        }
        let sent = script.bodies();
        assert_eq!(sent.len(), 3, "only the first request is refused");
        let schema = &sent[0]["response_format"]["json_schema"]["schema"];
        assert_eq!(schema["type"], "object");
        for body in &sent[1..] {
            assert!(body.get("response_format").is_none());
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 2, "the schema is stated once");
            assert!(messages[1]["content"].as_str().unwrap().contains(&schema.to_string()));
        }
    }
}

/// A 400 with another cause is refused again without the schema, and reported as the refusal it is.
#[tokio::test]
async fn test_a_claude_request_refused_for_another_reason_is_still_refused() {
    let refused = || reply(400, json!({"error": {"message": "prompt is too long", "code": 400}}));
    let script = Script::new([refused(), refused()]);
    let llm = client(script.http(), "https://llm.test", LLMPurpose::Action, "anthropic/claude-haiku-5.5");
    let error = generate(&llm, LLMPurpose::Action, &[Message::user("?")], None).await.unwrap_err();
    assert!(matches!(&error, LLMError::Refused(fault) if fault.class == FaultClass::Http(400)), "{error:?}");
    assert!(error.to_string().contains("prompt is too long"), "{error}");
    assert_eq!(script.unused(), 0);
}

#[tokio::test]
async fn test_a_keyless_client_sends_no_authorization_and_scrubs_nothing() {
    let reply = || completion(json!(r#"{"count": 1, "local": 2}"#), Value::Null);
    let script = Script::new([reply(), reply()]);
    let options = LLMOptions { provider_routing: None, ..LLMOptions::default() };
    let models = HashMap::from([(LLMPurpose::Compose, "qwen".to_string())]);
    let llm = OpenAICompatibleLLM::new("", script.http(), "http://127.0.0.1:8000/v1", models, options).unwrap();
    let error = generate(&llm, LLMPurpose::Compose, &[Message::user("?")], None).await.unwrap_err().to_string();
    let requests = script.requests();
    assert!(!requests.is_empty() && requests.iter().all(|request| request.header("authorization").is_none()));
    // No placeholder key stands in for a missing one, so nothing in an error is mistaken for it and blanked.
    assert!(error.contains("local") && !error.contains("[api key]"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn test_silence_before_a_slow_action_still_reports_the_transport_failure() {
    let calls = AtomicUsize::new(0);
    let mut http = answering(move |request| {
        let attempt = calls.fetch_add(1, Ordering::SeqCst);
        let timeout = request.timeout;
        Box::pin(async move {
            if attempt == 0 {
                // Connection setup precedes the transport's silence timer.
                tokio::time::sleep(timeout + std::time::Duration::from_secs(1)).await;
                return Err(TransportError::Timeout("ReadTimeout"));
            }
            if attempt == 1 {
                tokio::time::sleep(timeout * 2).await;
            }
            Ok(Response::json(200, &json!({"choices": [{"message": {"content": r#"{"count":1}"#}}]})))
        })
    });
    let trace = Trace::collecting();
    http.trace = trace.clone();
    let llm = client(http, "https://llm.test", LLMPurpose::Action, "model");
    let result = generate(&llm, LLMPurpose::Action, &[Message::user("Count")], None).await.unwrap();
    assert_eq!(result.cost.physical_requests, Some(3));
    assert_eq!(trace.events().iter().filter(|event| event["event"] == "request_transient").count(), 1);
}

#[tokio::test(start_paused = true)]
async fn test_keep_alive_cannot_hold_an_action_but_a_compose_can_finish() {
    for purpose in [LLMPurpose::Action, LLMPurpose::Compose] {
        let mut http = answering(move |request| {
            let gap = request.timeout / 3;
            Box::pin(async move {
                // The transport keeps receiving a frame before its silence timer runs out.
                for _ in 0..8 {
                    tokio::time::sleep(gap).await;
                }
                let answer = json!({"choices": [{"message": {"content": r#"{"count":1}"#}}], "usage": {"cost": 0.01}});
                Ok(Response::json(200, &answer))
            })
        });
        let trace = Trace::collecting();
        http.trace = trace.clone();
        let llm = client(http, "https://llm.test", purpose, "model");
        let result = generate(&llm, purpose, &[Message::user("Count")], None).await.unwrap();
        assert!(!trace.events().iter().any(|event| event["event"] == "request_transient"));
        assert_eq!(result.data["count"], 1);
        if purpose == LLMPurpose::Action {
            assert_eq!(result.cost.physical_requests, Some(2));
            assert_eq!((result.cost.basis, result.cost.dollars), (CostBasis::Estimated, Some(0.02)));
        } else {
            assert_eq!(result.cost.physical_requests, Some(1));
            assert_eq!(result.cost.dollars, Some(0.01));
        }
    }
}

/// A provider on a local socket that sends its response head, then `chunks` body pieces `gap` apart.
async fn trickling(chunks: &'static [&'static str], gap: std::time::Duration) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        let length: usize = chunks.iter().map(|chunk| chunk.len()).sum();
        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n");
        socket.write_all(head.as_bytes()).await.unwrap();
        for chunk in chunks {
            tokio::time::sleep(gap).await;
            socket.write_all(chunk.as_bytes()).await.unwrap();
        }
        std::future::pending::<()>().await;
    });
    format!("http://{address}/v1/chat/completions")
}

#[tokio::test]
async fn test_a_long_answer_that_keeps_arriving_is_read_to_its_end() {
    // A model writing a long answer is not cut off: the provider's keep-alive bytes show it is still working, so only
    // silence ends an attempt, never the time the answer takes in all.
    let chunks: &[&str] = &["\n ", "\n ", "\n ", "{\"ok\": ", "true}"];
    let url = trickling(chunks, std::time::Duration::from_millis(100)).await;
    let response = Http::hyper().post_json(&url, &json!({}), &[], 0.3).await.unwrap();
    assert_eq!(response.json_value(), Some(json!({"ok": true})));
}

#[tokio::test]
async fn test_a_provider_that_falls_silent_times_out() {
    let url = trickling(&["\n ", "{}"], std::time::Duration::from_millis(500)).await;
    let error = Http::hyper().post_json(&url, &json!({}), &[], 0.1).await.unwrap_err();
    assert_eq!(error, TransportError::Timeout("TimeoutError"));
}

#[tokio::test]
async fn test_an_optional_object_goes_out_as_nullable_leaves_and_comes_back_whole() {
    // On 12 of 21 DeepSeek endpoints the decoder answered null for every optional object, so no read claim was cited.
    let cite = ModelTy::frozen("Cite", vec![Field::required("first", Ty::Str), Field::required("last", Ty::Str)]).ty();
    let tally =
        ModelTy::frozen("Tally", vec![Field::required("span", cite.clone()), Field::required("prefix", Ty::Str)]).ty();
    let claim = ModelTy::frozen(
        "Claim",
        vec![
            Field::required("cite", Ty::optional(cite)).doc("The blocks the claim reads."),
            Field::required("field", Ty::optional(tally)),
        ],
    )
    .ty();
    let reply = json!({"cite__first": "main/:5", "cite__last": "main/:6", "field__span__first": null,
        "field__span__last": null, "field__prefix": null});
    let script = Script::new([completion(json!(reply.to_string()), json!({}))]);
    let llm = client(script.http(), "https://llm.test/v1/", LLMPurpose::Compose, "deepseek/deepseek-v4.1-flash-1017");
    let message = Message { role: Role::User, content: "Read".into(), images: vec![], cache_through: false };
    let result = llm.generate_value(LLMPurpose::Compose, &[message], &Model(claim), None).await.unwrap();
    assert_eq!(result.data, json!({"cite": {"first": "main/:5", "last": "main/:6"}, "field": null}));
    let body = &script.bodies()[0];
    let schema = &body["response_format"]["json_schema"]["schema"];
    let names: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
    assert_eq!(names, ["cite__first", "cite__last", "field__span__first", "field__span__last", "field__prefix"]);
    assert_eq!(schema["required"], json!(names));
    assert_eq!(schema["properties"]["cite__first"]["anyOf"][1], json!({"type": "null"}));
    assert_eq!(schema["properties"]["cite__first"]["description"], "The blocks the claim reads.");
    assert_eq!(body["temperature"], 0.0);
    // DeepSeek goes to the endpoints measured to copy text exactly, never to Together, which changed it.
    assert_eq!(
        body["provider"],
        json!({"require_parameters": true, "sort": "latency", "order": ["parasail", "deepinfra", "inference-net"], "ignore": ["together"]})
    );
}

#[tokio::test]
async fn test_optional_object_aliases_do_not_overwrite_literal_property_names() {
    let nested = ModelTy::frozen("Nested", vec![Field::required("b", Ty::Str)]).ty();
    let model = ModelTy::frozen(
        "Collision",
        vec![Field::required("a", Ty::optional(nested)), Field::required("a__b", Ty::Str)],
    )
    .ty();
    let reply = json!({"a__b__1": "nested value", "a__b": "literal value"});
    let script = Script::new([completion(json!(reply.to_string()), json!({}))]);
    let llm = client(script.http(), "https://llm.test/v1/", LLMPurpose::Compose, "deepseek/deepseek-v4.1-flash-1017");
    let message = Message { role: Role::User, content: "Read".into(), images: vec![], cache_through: false };
    let result = llm.generate_value(LLMPurpose::Compose, &[message], &Model(model), None).await.unwrap();
    assert_eq!(result.data, json!({"a": {"b": "nested value"}, "a__b": "literal value"}));
    let body = &script.bodies()[0];
    let schema = &body["response_format"]["json_schema"]["schema"];
    assert_eq!(schema["required"], json!(["a__b__1", "a__b"]));
    assert_eq!(script.requests().len(), 1);
}

#[tokio::test]
async fn test_a_half_answered_optional_object_comes_back_as_none_rather_than_failing_validation() {
    // DeepSeek answered a comparison's operator without its limit, and a tally field without its span: the original
    // schema allows no object there, but not half of one, so both runs failed validation twice and stopped.
    let cite = ModelTy::frozen("Cite", vec![Field::required("first", Ty::Str), Field::required("last", Ty::Str)]).ty();
    let tally =
        ModelTy::frozen("Tally", vec![Field::required("span", cite.clone()), Field::required("prefix", Ty::Str)]).ty();
    let claim = ModelTy::frozen(
        "Claim",
        vec![Field::required("cite", Ty::optional(cite)), Field::required("field", Ty::optional(tally))],
    )
    .ty();
    let reply = json!({"cite__first": "main/:5", "cite__last": null, "field__span__first": null,
        "field__span__last": null, "field__prefix": "Total"});
    let script = Script::new([completion(json!(reply.to_string()), json!({}))]);
    let trace = Trace::collecting();
    let models = HashMap::from([(LLMPurpose::Compose, "deepseek/deepseek-v4.1-flash-1017".to_string())]);
    let llm =
        OpenAICompatibleLLM::new("key", script.traced(&trace), "https://llm.test/v1/", models, LLMOptions::default())
            .unwrap();
    let message = Message { role: Role::User, content: "Read".into(), images: vec![], cache_through: false };
    let result = llm.generate_value(LLMPurpose::Compose, &[message], &Model(claim), None).await.unwrap();
    assert_eq!(result.data, json!({"cite": null, "field": null}));
    assert_eq!(script.requests().len(), 1);
    // What the reply lost is in the trace, not only in the result.
    let dropped: Vec<Value> = trace.events().into_iter().filter(|e| e["event"] == "half_objects_dropped").collect();
    assert_eq!(dropped, [json!({"event": "half_objects_dropped", "purpose": "compose", "paths": ["cite", "field"]})]);
}
