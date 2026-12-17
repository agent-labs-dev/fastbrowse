//! Settings choose the Jev and LLM routes, and a custom endpoint gets only its own
//! key. Python builds `Settings(**values)`; these tests give the environment variables those values come from, which
//! also covers what pydantic-settings does for Python: names without regard to case, and `.env` under the environment.

mod common;

use std::sync::{Arc, Mutex};

use common::{Script, answer_model, answering, body, config_error, one, settings};
use fastbrowse_clients::environment::{DEFAULT_LLM, DecisionSource, LLMProvider, Settings};
use fastbrowse_clients::http::{Http, Method, Request, Response};
use fastbrowse_clients::validation::jev_purpose;
use fastbrowse_core::decision::{DecisionError, DecisionProfile};
use fastbrowse_core::llm::{Generation, Message};
use fastbrowse_core::models::{CostBasis, CostBreakdown, FailureKind, JevPurpose, LLMPurpose};
use serde_json::{Value, json};

/// Every request's URL, each answered with `status`.
fn urls(status: u16) -> (Http, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    let http = answering(move |request| {
        kept.lock().unwrap().push(request.url.clone());
        Box::pin(async move { Ok(Response::json(status, &json!({"error": "stop"}))) })
    });
    (http, seen)
}

#[tokio::test(start_paused = true)]
async fn test_jev_requests_go_to_the_chosen_source() {
    let cases: [(&[(&str, &str)], &str); 8] = [
        (&[("OPENROUTER_API_KEY", "o")], "https://openrouter.ai/api/v1/systemone"),
        (
            &[("OPENROUTER_API_KEY", "o"), ("TYPESAFE_API_KEY", "t"), ("AI_GATEWAY_API_KEY", "g")],
            "https://openrouter.ai/api/v1/systemone",
        ),
        (
            &[("OPENROUTER_API_KEY", "o"), ("TYPESAFE_API_KEY", "t"), ("FASTBROWSE_DECISION_SOURCE", "typesafe")],
            "https://api.typesafe.ai/v1/systemone",
        ),
        (&[("TYPESAFE_API_KEY", "t"), ("AI_GATEWAY_API_KEY", "g")], "https://api.typesafe.ai/v1/systemone"),
        (
            &[("TYPESAFE_API_KEY", "t"), ("AI_GATEWAY_API_KEY", "g"), ("FASTBROWSE_DECISION_SOURCE", "gateway")],
            "https://ai-gateway.vercel.sh/v4/ai/evaluation-model",
        ),
        (
            &[("AI_GATEWAY_API_KEY", "g"), ("FASTBROWSE_DECISION_BASE_URL", "http://proxy:8080/")],
            "http://proxy:8080/v4/ai/evaluation-model",
        ),
        (
            &[("TYPESAFE_API_KEY", "t"), ("FASTBROWSE_DECISION_BASE_URL", "http://proxy:8080")],
            "http://proxy:8080/v1/systemone",
        ),
        (
            &[("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_DECISION_BASE_URL", "http://proxy:8080/")],
            "http://proxy:8080/v1/systemone",
        ),
    ];
    for (env, expected) in cases {
        let (http, seen) = urls(400);
        let jev = settings(env).decision(&http).unwrap();
        assert!(jev.evaluate(&json!("page"), &one()).await.is_err());
        assert_eq!(*seen.lock().unwrap(), [expected], "{env:?}");
    }
}

#[test]
fn test_a_chosen_source_without_its_key_is_a_configuration_error() {
    let keys = ["OPENROUTER_API_KEY", "TYPESAFE_API_KEY", "AI_GATEWAY_API_KEY"];
    for (source, missing) in [("openrouter", keys[0]), ("typesafe", keys[1]), ("gateway", keys[2])] {
        let mut env: Vec<(&str, &str)> = keys.iter().filter(|key| **key != missing).map(|key| (*key, "key")).collect();
        env.push(("FASTBROWSE_DECISION_SOURCE", source));
        let (http, _) = urls(400);
        assert!(config_error(settings(&env).decision(&http)).contains(missing), "{source}");
    }
}

#[tokio::test(start_paused = true)]
async fn test_failover_requires_both_keys_and_default_routing() {
    for source in DecisionSource::JEV {
        for restriction in ["one_key", "proxy", "model", "default_model"] {
            let mut env = vec![("FASTBROWSE_DECISION_SOURCE", source.as_str())];
            for (key, owner) in [
                ("TYPESAFE_API_KEY", DecisionSource::TypeSafe),
                ("AI_GATEWAY_API_KEY", DecisionSource::Gateway),
                ("OPENROUTER_API_KEY", DecisionSource::OpenRouter),
            ] {
                if restriction != "one_key" || source == owner {
                    env.push((key, "k"));
                }
            }
            if restriction == "proxy" {
                env.push(("FASTBROWSE_DECISION_BASE_URL", "https://proxy.test"));
            }
            let default_pin = match source {
                DecisionSource::OpenRouter => "jev-1.14",
                DecisionSource::TypeSafe => "jev-1.14.0",
                DecisionSource::Gateway => "typesafe-ai/jev-1.14.0",
                _ => unreachable!(),
            };
            match restriction {
                "model" => env.push(("FASTBROWSE_DECISION_MODEL", "custom-jev")),
                "default_model" => env.push(("FASTBROWSE_DECISION_MODEL", default_pin)),
                _ => {}
            }
            let (http, seen) = urls(503);
            let error = settings(&env).decision(&http).unwrap().evaluate(&json!("page"), &one()).await.unwrap_err();
            assert!(matches!(error, DecisionError::RetriesExhausted(_)), "{source} {restriction}: {error}");
            let host = match (restriction, source) {
                ("proxy", _) => "proxy.test",
                (_, DecisionSource::OpenRouter) => "openrouter.ai/api",
                (_, DecisionSource::TypeSafe) => "api.typesafe.ai",
                (_, DecisionSource::Gateway) => "ai-gateway.vercel.sh",
                _ => unreachable!(),
            };
            let path = if source == DecisionSource::Gateway { "/v4/ai/evaluation-model" } else { "/v1/systemone" };
            assert_eq!(*seen.lock().unwrap(), vec![format!("https://{host}{path}"); 6], "{source} {restriction}");
        }
    }
}

/// Every Jev key set, so a request that carried one to another host would show it.
const JEV_KEYS: [(&str, &str); 3] =
    [("TYPESAFE_API_KEY", "t"), ("OPENROUTER_API_KEY", "o"), ("AI_GATEWAY_API_KEY", "g")];

#[tokio::test(start_paused = true)]
async fn test_another_decision_host_gets_its_own_key_its_model_and_no_backup() {
    // Settings, then the URL, Authorization header and model every request carries.
    type Case<'a> = (&'a [(&'a str, &'a str)], &'a str, Option<&'a str>, &'a str);
    let cases: [Case; 8] = [
        (
            &[("FASTBROWSE_DECISION_SOURCE", "aimlapi"), ("AIMLAPI_API_KEY", "m")],
            "https://api.aimlapi.com/v1/decisions",
            Some("Bearer m"),
            "typesafe/jev-1.14",
        ),
        (
            &[
                ("FASTBROWSE_DECISION_SOURCE", "aimlapi"),
                ("AIMLAPI_API_KEY", "m"),
                ("FASTBROWSE_DECISION_MODEL", "openai/gpt-6-luna"),
            ],
            "https://api.aimlapi.com/v1/decisions",
            Some("Bearer m"),
            "openai/gpt-6-luna",
        ),
        (
            &[("FASTBROWSE_DECISION_SOURCE", "perplexity"), ("PERPLEXITY_API_KEY", "p")],
            "https://api.perplexity.ai/v1/decisions",
            Some("Bearer p"),
            "pplx-decider-v1.2",
        ),
        (
            &[("FASTBROWSE_DECISION_SOURCE", "openai"), ("OPENAI_API_KEY", "a")],
            "https://api.openai.com/v1/decisions",
            Some("Bearer a"),
            "gpt-6-luna",
        ),
        (
            &[("FASTBROWSE_DECISION_SOURCE", "telnyx"), ("TELNYX_API_KEY", "x")],
            "https://api.telnyx.com/v2/ai/typesafe/v1/systemone",
            Some("Bearer x"),
            "telnyx/decision-flash",
        ),
        (
            &[("FASTBROWSE_DECISION_SOURCE", "ollama"), ("FASTBROWSE_DECISION_MODEL", "nimble")],
            "http://localhost:11434/v1/systemone",
            None,
            "nimble",
        ),
        (
            &[
                ("FASTBROWSE_DECISION_SOURCE", "custom"),
                ("FASTBROWSE_DECISION_BASE_URL", "https://clm.test/"),
                ("FASTBROWSE_DECISION_MODEL", "clm-latest"),
                ("FASTBROWSE_DECISION_API_KEY", "c"),
            ],
            "https://clm.test/v1/systemone",
            Some("Bearer c"),
            "clm-latest",
        ),
        (
            &[
                ("FASTBROWSE_DECISION_SOURCE", "telnyx"),
                ("TELNYX_API_KEY", "x"),
                ("FASTBROWSE_DECISION_MODEL", "telnyx/decision-pro"),
            ],
            "https://api.telnyx.com/v2/ai/typesafe/v1/systemone",
            Some("Bearer x"),
            "telnyx/decision-pro",
        ),
    ];
    for (env, url, auth, model) in cases {
        let env: Vec<(&str, &str)> = env.iter().copied().chain(JEV_KEYS).collect();
        let script = Script::new((0..6).map(|_| common::text(503, "")));
        let jev = settings(&env).decision(&script.http()).unwrap();
        let error = jev.evaluate(&json!("page"), &one()).await.unwrap_err();
        assert!(matches!(error, DecisionError::RetriesExhausted(_)), "{env:?}: {error}");
        let requests = script.requests();
        assert!(requests.iter().all(|request| request.url == url), "{env:?}");
        assert!(requests.iter().all(|request| request.header("authorization") == auth), "{env:?}");
        let body = &script.bodies()[0];
        assert_eq!(body["model"], model);
        // gpt-6-luna takes OpenAI's shape wherever it is served; every other model System One's.
        assert_eq!(body.get("input").is_some(), model.ends_with("gpt-6-luna"), "{env:?}");
    }
}

/// TypeSafe grants long context to a request carrying its header; OpenRouter and AIMLAPI document it as Jev's context
/// on their routes, and the gateway lists 32,000, so its requests keep Jev's default limits.
#[tokio::test]
async fn test_jev_is_fitted_to_the_context_its_route_documents() {
    // Settings, then the tokens a request may carry and whether it asks for long context.
    type Case<'a> = (&'a [(&'a str, &'a str)], i64, bool);
    let cases: [Case; 5] = [
        (&[("TYPESAFE_API_KEY", "t")], 262_144, true),
        (&[("OPENROUTER_API_KEY", "o")], 262_144, false),
        (&[("FASTBROWSE_DECISION_SOURCE", "aimlapi"), ("AIMLAPI_API_KEY", "m")], 262_144, false),
        (
            &[
                ("FASTBROWSE_DECISION_SOURCE", "aimlapi"),
                ("AIMLAPI_API_KEY", "m"),
                ("FASTBROWSE_DECISION_MODEL", "liquid/d1"),
            ],
            32_000,
            false,
        ),
        (&[("AI_GATEWAY_API_KEY", "g")], 32_000, false),
    ];
    for (env, context, header) in cases {
        let answered = json!({"answers": {"q": {"type": "noul", "noul": 0.5}}, "usage": {"input_tokens": 1}});
        let script = Script::new([common::reply(200, answered)]);
        let jev = settings(env).decision(&script.http()).unwrap();
        assert_eq!(jev.profile().max_largest_tokens, context, "{env:?}");
        let _ = jev.evaluate(&json!("page"), &one()).await;
        let sent = script.requests()[0].header("typesafe-danger-zone-long-context").map(str::to_string);
        assert_eq!(sent.as_deref(), header.then_some("true"), "{env:?}");
    }
}

#[tokio::test]
async fn test_openrouter_fits_aliases_before_sending_and_falls_back_for_missing_models() {
    let catalog = json!({"data": [
        {
            "id": "~liquid/d1-latest",
            "canonical_slug": "~liquid/d1-latest",
            "alias_target": {"name": "LiquidAI: d1.2", "slug": "liquid/d1.2"},
            "context_length": 131072,
            "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["decisions"]},
            "pricing": {"prompt": "0.00000003", "completion": "0"}
        },
        {
            "id": "~typesafe/jev-latest",
            "canonical_slug": "~typesafe/jev-latest",
            "alias_target": {"name": "TypeSafe: Jev 1.14", "slug": "typesafe/jev-1.14"},
            "context_length": 262144,
            "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["decisions"]},
            "pricing": {"prompt": "0.000000042", "completion": "0"}
        }
    ]});
    for (model, context, price, validated) in
        [("~liquid/d1-latest", 131_072, 0.00000003, false), ("~typesafe/jev-latest", 262_144, 0.000000042, true)]
    {
        let response = json!({"answers": {"q": {"type": "noul", "noul": 0.5}}, "usage": {"input_tokens": 1}});
        let script = Script::new([common::reply(200, catalog.clone()), common::reply(200, response)]);
        let configured = settings(&[("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_DECISION_MODEL", model)]);
        let jev = configured.resolve_decision(&script.http()).await.unwrap();
        let profile = jev.profile();
        assert_eq!((profile.max_largest_tokens, profile.max_total_tokens), (context, context));
        assert_eq!(profile.dollars_per_input_token, Some(price));
        assert!(profile.images);
        assert_eq!(profile.validated(), validated);
        jev.evaluate(&json!("page"), &one()).await.unwrap();
        let requests = script.requests();
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(requests[0].url, "https://openrouter.ai/api/v1/models?output_modalities=decisions");
        assert!(requests[0].header("authorization").is_none());
        assert_eq!(body(&requests[1])["model"], model);
    }
    let script = Script::new([common::reply(200, catalog), common::text(503, "")]);
    for model in ["vendor/unlisted", "cloudflare/clef-flash"] {
        let configured = settings(&[("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_DECISION_MODEL", model)]);
        let jev = configured.resolve_decision(&script.http()).await.unwrap();
        assert_eq!(jev.profile(), DecisionProfile::on_openrouter(model));
    }
    assert_eq!(DecisionProfile::on_openrouter("vendor/unlisted"), DecisionProfile::unknown());
}

#[tokio::test]
async fn test_a_resellers_unmetered_call_is_an_unknown_cost_not_the_models_list_price() {
    let answered = json!({"answers": {"q": {"type": "noul", "noul": 0.5}}, "usage": {"input_tokens": 100}});
    let script = Script::new([common::reply(200, answered)]);
    let env = [("FASTBROWSE_DECISION_SOURCE", "aimlapi"), ("AIMLAPI_API_KEY", "m")];
    let jev = settings(&env).decision(&script.http()).unwrap();
    assert!(jev.profile().validated(), "a Jev release the thresholds apply to");
    let evaluation = jev.evaluate(&json!("page"), &one()).await.unwrap();
    assert_eq!((evaluation.cost.basis, evaluation.cost.dollars), (CostBasis::Unknown, None));
}

#[test]
fn test_another_decision_host_names_what_it_is_missing() {
    let (http, _) = urls(400);
    let cases = [
        (vec![("FASTBROWSE_DECISION_SOURCE", "telnyx")], "TELNYX_API_KEY"),
        (vec![("FASTBROWSE_DECISION_SOURCE", "openai")], "OPENAI_API_KEY"),
        (vec![("FASTBROWSE_DECISION_SOURCE", "aimlapi")], "AIMLAPI_API_KEY"),
        (vec![("FASTBROWSE_DECISION_SOURCE", "perplexity")], "PERPLEXITY_API_KEY"),
        (vec![("FASTBROWSE_DECISION_SOURCE", "ollama")], "FASTBROWSE_DECISION_MODEL"),
        (
            vec![("FASTBROWSE_DECISION_SOURCE", "custom"), ("FASTBROWSE_DECISION_MODEL", "m")],
            "FASTBROWSE_DECISION_BASE_URL",
        ),
    ];
    for (env, missing) in cases {
        assert!(config_error(settings(&env).decision(&http)).contains(missing), "{env:?}");
    }
}

#[test]
fn test_the_decision_key_is_not_printed_with_the_settings() {
    let shown = format!("{:?}", settings(&[("FASTBROWSE_DECISION_API_KEY", "hidden"), ("TELNYX_API_KEY", "also")]));
    assert!(!shown.contains("hidden") && !shown.contains("also"));
}

#[tokio::test(start_paused = true)]
async fn test_source_model_defaults_and_explicit_pins() {
    for (source, pin, expected) in [
        ("openrouter", None, "jev-1.14"),
        ("typesafe", None, "jev-1.14.0"),
        ("openrouter", Some("jev-1.13.0"), "jev-1.13.0"),
        ("typesafe", Some("jev-latest"), "jev-latest"),
    ] {
        let script = Script::new([common::text(400, "")]);
        let mut env =
            vec![("OPENROUTER_API_KEY", "o"), ("TYPESAFE_API_KEY", "t"), ("FASTBROWSE_DECISION_SOURCE", source)];
        if let Some(pin) = pin {
            env.push(("FASTBROWSE_DECISION_MODEL", pin));
        }
        assert!(settings(&env).decision(&script.http()).unwrap().evaluate(&json!("page"), &one()).await.is_err());
        assert_eq!(script.bodies()[0]["model"], expected);
    }
}

fn completion(cost: Option<f64>) -> Response {
    let mut usage = json!({"prompt_tokens": 3, "completion_tokens": 2, "input_tokens": 3, "output_tokens": 2});
    if let Some(cost) = cost {
        usage["cost"] = cost.into();
    }
    // One reply both wires read: Chat Completions takes `choices`, and the Responses API, which OpenRouter's OpenAI
    // models use, takes `output`.
    let text = "{\"answer\":\"ok\"}";
    Response::json(
        200,
        &json!({
            "choices": [{"message": {"content": text}}],
            "output": [{"type": "message", "role": "assistant", "phase": "final_answer",
                "content": [{"type": "output_text", "text": text}]}],
            "usage": usage,
        }),
    )
}

/// One READ generation through the LLM the settings build, its requests and its result.
async fn llm_requests(env: &[(&str, &str)], cost: Option<f64>) -> (Vec<Request>, Generation<Value>) {
    let script = Script::new([common::Step::Reply(completion(cost))]);
    let llm = settings(env).llm(&script.http()).unwrap();
    let result = llm.generate_value(LLMPurpose::Compose, &[Message::user("?")], &answer_model(), None).await.unwrap();
    (script.requests(), result)
}

#[tokio::test]
async fn test_llm_prefers_openrouter_when_its_key_is_set() {
    let (seen, result) = llm_requests(&[("OPENROUTER_API_KEY", "o"), ("AI_GATEWAY_API_KEY", "g")], Some(0.0001)).await;
    assert_eq!(seen[0].url, "https://openrouter.ai/api/v1/responses", "the default model is an OpenAI one");
    assert_eq!(seen[0].header("authorization"), Some("Bearer o"));
    assert_eq!(body(&seen[0])["provider"], json!({"require_parameters": true, "sort": "latency", "order": ["openai"]}));
    assert_eq!(result.cost.basis, CostBasis::Metered);
}

#[tokio::test]
async fn test_llm_uses_the_gateway_without_an_openrouter_key() {
    let (seen, result) = llm_requests(&[("AI_GATEWAY_API_KEY", "g")], Some(0.0001)).await;
    assert_eq!(seen[0].url, "https://ai-gateway.vercel.sh/v1/chat/completions");
    // The credential goes only to the host it belongs to.
    assert_eq!(seen[0].header("authorization"), Some("Bearer g"));
    assert_eq!(body(&seen[0])["model"], fastbrowse_clients::environment::DEFAULT_LLM);
    assert_eq!(body(&seen[0])["provider"], json!({"sort": "ttft"}));
    assert_eq!(result.cost.basis, CostBasis::Metered);
}

/// A model behind a provider that drops `response_format`, as DeepSeek on the gateway did: it sees only the messages,
/// so it follows the schema when a message states it and otherwise writes the reported shape, `type` where the plan
/// says `kind`.
fn ignores_response_format(request: &Request) -> Response {
    let sent = body(request);
    let stated = sent["messages"].as_array().unwrap().iter().any(|message| {
        message["content"]
            .as_str()
            .is_some_and(|content| content.contains("JSON Schema") && content.contains("\"kind\""))
    });
    let requirement = if stated { json!({"text": "t", "kind": "fact"}) } else { json!({"text": "t", "type": "fact"}) };
    let reply = json!({"requirements": [requirement], "answer_expected": true, "note": null});
    Response::json(
        200,
        &json!({"choices": [{"message": {"content": reply.to_string()}}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2, "cost": 0.001}}),
    )
}

#[tokio::test]
async fn test_the_gateway_states_the_schema_a_provider_may_not_hold_the_reply_to() {
    // The gateway has no `require_parameters`, so a provider that ignores the schema still serves the request. Stated
    // in the prompt too, the schema reaches the model either way, and a reply in the reported shape is never written.
    let http = answering(|request| {
        let response = ignores_response_format(request);
        Box::pin(async move { Ok(response) })
    });
    let llm = settings(&[("AI_GATEWAY_API_KEY", "g")]).llm(&http).unwrap();
    let messages = [Message::user("Plan the task.")];
    let plan = llm.generate_value(LLMPurpose::Compose, &messages, &common::plan_model(), None).await.unwrap();
    assert_eq!(plan.data["requirements"][0]["kind"], "fact");
    // OpenRouter routes only to providers that hold the reply to the schema, so its prompt carries no copy.
    let script = Script::new([common::Step::Reply(completion(Some(0.001)))]);
    let llm = settings(&[("OPENROUTER_API_KEY", "o")]).llm(&script.http()).unwrap();
    llm.generate_value(LLMPurpose::Compose, &messages, &answer_model(), None).await.unwrap();
    let sent = &script.bodies()[0];
    assert_eq!(sent["input"].as_array().unwrap().len(), 1, "{sent}");
    assert_eq!(sent["text"]["format"]["type"], "json_schema");
}

#[tokio::test]
async fn test_gateway_usage_without_a_cost_is_bounded() {
    // The gateway reports `usage.cost`; a response without it must not read as free, so it is bounded from the
    // model's listed endpoints.
    let endpoints = json!({"data": {"endpoints": [{"context_length": 1000, "pricing": {"prompt": "0.000001"}}]}});
    let script =
        Script::new([common::Step::Reply(completion(None)), common::Step::Reply(Response::json(200, &endpoints))]);
    let llm = settings(&[("AI_GATEWAY_API_KEY", "g")]).llm(&script.http()).unwrap();
    let result = llm.generate_value(LLMPurpose::Compose, &[Message::user("?")], &answer_model(), None).await.unwrap();
    let model = DEFAULT_LLM;
    assert_eq!(script.requests()[1].url, format!("https://ai-gateway.vercel.sh/v1/models/{model}/endpoints"));
    assert_eq!(result.cost.basis, CostBasis::Bounded);
    assert!((result.cost.dollars.unwrap() - 1000.0 * 0.000001 * 1.05).abs() < 1e-12);
}

#[test]
fn test_llm_without_a_key_names_both_settings() {
    let error = config_error(settings(&[]).llm(&Script::default().http()));
    assert!(error.contains("OPENROUTER_API_KEY") && error.contains("AI_GATEWAY_API_KEY"), "{error}");
}

#[test]
fn test_providers_names_the_llm_route() {
    let cases: [(&[(&str, &str)], &str); 3] = [
        (&[("OPENROUTER_API_KEY", "o"), ("AI_GATEWAY_API_KEY", "g")], "via OpenRouter"),
        (&[("AI_GATEWAY_API_KEY", "g")], "via Vercel AI Gateway"),
        (
            &[
                ("OPENROUTER_API_KEY", "o"),
                ("FASTBROWSE_LLM_BASE_URL", "http://127.0.0.1:8000/v1"),
                ("FASTBROWSE_LLM_MODEL", "qwen"),
            ],
            "LLM qwen via local endpoint",
        ),
    ];
    for (env, expected) in cases {
        let providers = settings(env).providers();
        assert!(providers.contains(expected), "{providers}");
    }
}

const LOCAL: [(&str, &str); 2] =
    [("FASTBROWSE_LLM_BASE_URL", "http://127.0.0.1:8000/v1/"), ("FASTBROWSE_LLM_MODEL", "qwen")];

fn local(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    [LOCAL.as_slice(), extra].concat()
}

#[tokio::test]
async fn test_a_base_url_takes_the_llm_from_openrouter_and_the_gateway() {
    let key_sets: [&[(&str, &str)]; 4] = [
        &[],
        &[("OPENROUTER_API_KEY", "o")],
        &[("AI_GATEWAY_API_KEY", "g")],
        &[("OPENROUTER_API_KEY", "o"), ("AI_GATEWAY_API_KEY", "g")],
    ];
    for keys in key_sets {
        let (seen, result) = llm_requests(&local(keys), None).await;
        assert_eq!(
            seen.iter().map(|r| r.url.as_str()).collect::<Vec<_>>(),
            ["http://127.0.0.1:8000/v1/chat/completions"]
        );
        // A keyless local server gets no Authorization header, and never the OpenRouter or gateway key.
        assert_eq!(seen[0].header("authorization"), None);
        assert_eq!(body(&seen[0])["model"], "qwen");
        assert!(body(&seen[0]).get("provider").is_none());
        // Only OpenRouter and the gateway get an output cap; another server may refuse the field.
        assert!(body(&seen[0]).get("max_tokens").is_none());
        assert_eq!(result.data["answer"], "ok");
    }
}

#[test]
fn test_an_empty_base_url_leaves_the_llm_on_openrouter() {
    let loaded = settings(&[("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_BASE_URL", "")]);
    assert_eq!(loaded.llm_source(), LLMProvider::OpenRouter);
}

#[tokio::test]
async fn test_a_base_url_sends_its_own_key_and_no_other() {
    let env = local(&[
        ("OPENROUTER_API_KEY", "o-secret"),
        ("AI_GATEWAY_API_KEY", "g-secret"),
        ("FASTBROWSE_LLM_API_KEY", "local-secret"),
    ]);
    let (seen, _) = llm_requests(&env, None).await;
    assert_eq!(seen[0].header("authorization"), Some("Bearer local-secret"));
    let sent = format!("{:?}{}", seen[0].headers, String::from_utf8_lossy(&seen[0].body));
    assert!(!sent.contains("o-secret") && !sent.contains("g-secret"));
}

#[test]
fn test_the_local_key_is_not_printed_with_the_settings() {
    let loaded = settings(&local(&[("FASTBROWSE_LLM_API_KEY", "local-secret")]));
    assert!(!format!("{loaded:?}").contains("local-secret"));
}

#[test]
fn test_a_base_url_without_a_model_names_the_setting() {
    let loaded = settings(&[("FASTBROWSE_LLM_BASE_URL", "http://127.0.0.1:8000/v1")]);
    assert!(config_error(loaded.llm(&Script::default().http())).contains("FASTBROWSE_LLM_MODEL"));
}

#[tokio::test]
async fn test_strict_off_sends_the_models_own_schema() {
    let (seen, _) = llm_requests(&local(&[("FASTBROWSE_LLM_STRICT", "0")]), None).await;
    let json_schema = &body(&seen[0])["response_format"]["json_schema"];
    assert_eq!(json_schema["strict"], false);
    use fastbrowse_core::llm::ResponseSchema;
    assert_eq!(json_schema["schema"], answer_model().json_schema());
}

#[tokio::test]
async fn test_strict_by_default_on_a_local_endpoint() {
    let (seen, _) = llm_requests(&local(&[]), None).await;
    let json_schema = &body(&seen[0])["response_format"]["json_schema"];
    assert_eq!(json_schema["strict"], true);
    assert_eq!(json_schema["schema"]["additionalProperties"], false);
}

#[tokio::test]
async fn test_extra_body_is_merged_into_each_request() {
    let extra = r#"{"chat_template_kwargs": {"enable_thinking": false}, "top_k": 20}"#;
    let (seen, _) = llm_requests(&local(&[("FASTBROWSE_LLM_EXTRA_BODY", extra)]), None).await;
    let sent = body(&seen[0]);
    assert_eq!(sent["chat_template_kwargs"], json!({"enable_thinking": false}));
    assert_eq!(sent["top_k"], 20);
    assert!(sent["model"] == "qwen" && sent.get("response_format").is_some());
}

#[test]
fn test_an_unusable_extra_body_is_a_configuration_error() {
    for (extra, message) in [
        ("{not json", "not valid JSON"),
        ("[1, 2]", "must be a JSON object"),
        ("\"text\"", "must be a JSON object"),
        (r#"{"model": "other"}"#, "cannot set model"),
        (r#"{"messages": [], "response_format": {}}"#, "cannot set messages, response_format"),
        (r#"{"provider": {}}"#, "cannot set provider"),
        (r#"{"reasoning": {"effort": "high"}}"#, "cannot set reasoning"),
        (r#"{"max_tokens": 1}"#, "cannot set max_tokens"),
    ] {
        let loaded = settings(&local(&[("FASTBROWSE_LLM_EXTRA_BODY", extra)]));
        let error = config_error(loaded.llm(&Script::default().http()));
        assert!(error.contains(message), "{extra}: {error}");
    }
}

#[tokio::test]
async fn test_strict_and_extra_body_do_not_reshape_openrouter_requests() {
    let env = [
        ("OPENROUTER_API_KEY", "o"),
        ("FASTBROWSE_LLM_STRICT", "0"),
        ("FASTBROWSE_LLM_EXTRA_BODY", r#"{"top_k": 20}"#),
    ];
    let (seen, _) = llm_requests(&env, Some(0.0001)).await;
    let sent = body(&seen[0]);
    assert!(sent.get("top_k").is_none());
    assert_eq!(sent["text"]["format"]["strict"], true);
}

#[tokio::test]
async fn test_a_local_endpoint_without_a_price_reports_an_unknown_cost_and_asks_nowhere_else() {
    let (seen, result) = llm_requests(&local(&[]), None).await;
    // No receipt or price lookup: those belong to OpenRouter and the gateway, and the key would follow them.
    assert_eq!(seen.len(), 1);
    assert_eq!((result.cost.basis, result.cost.dollars), (CostBasis::Unknown, None));
    assert_eq!((result.cost.input_tokens, result.cost.output_tokens), (3, 2));
    assert!(CostBreakdown { lines: vec![result.cost] }.has_unknown());
}

#[tokio::test]
async fn test_a_local_endpoint_that_reports_a_price_is_metered() {
    let (_, result) = llm_requests(&local(&[]), Some(0.0)).await;
    assert_eq!((result.cost.basis, result.cost.dollars), (CostBasis::Metered, Some(0.0)));
}

#[test]
fn test_the_local_settings_read_their_documented_variables() {
    let loaded = settings(&[
        ("FASTBROWSE_LLM_BASE_URL", "http://127.0.0.1:8000/v1"),
        ("FASTBROWSE_LLM_API_KEY", "k"),
        ("FASTBROWSE_LLM_STRICT", "0"),
        ("FASTBROWSE_LLM_EXTRA_BODY", r#"{"top_k": 20}"#),
    ]);
    assert_eq!(loaded.llm_source(), LLMProvider::Custom);
    assert_eq!(loaded.llm_api_key.as_ref().map(|key| key.expose()), Some("k"));
    assert!(!loaded.llm_strict);
    assert_eq!(loaded.llm_extra_body.as_deref(), Some(r#"{"top_k": 20}"#));
}

#[tokio::test]
async fn test_a_local_endpoint_gets_no_reasoning_field_by_default() {
    let (seen, _) = llm_requests(&local(&[]), None).await;
    assert!(body(&seen[0]).get("reasoning").is_none());
}

#[tokio::test]
async fn test_a_local_endpoint_gets_the_reasoning_effort_that_was_asked_for() {
    let (seen, _) = llm_requests(&local(&[("FASTBROWSE_LLM_REASONING", "high")]), None).await;
    assert_eq!(body(&seen[0])["reasoning"], json!({"effort": "high"}));
}

#[tokio::test]
async fn test_openrouter_gives_luna_and_gemini_low_reasoning_deepseek_none_and_other_models_their_own() {
    let (seen, _) = llm_requests(&[("OPENROUTER_API_KEY", "o")], Some(0.0001)).await;
    assert_eq!(body(&seen[0])["model"], "openai/gpt-6-luna");
    assert_eq!(body(&seen[0])["reasoning"], json!({"effort": "low"}));
    let env = [("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_MODEL", "google/gemini-3.8-flash")];
    let (seen, _) = llm_requests(&env, Some(0.0001)).await;
    assert_eq!(body(&seen[0])["reasoning"], json!({"effort": "low"}));
    let env = [("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_MODEL", "deepseek/deepseek-v4.1-flash-1017")];
    let (seen, _) = llm_requests(&env, Some(0.0001)).await;
    assert_eq!(body(&seen[0])["reasoning"], json!({"effort": "none"}));
    let env = [("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_MODEL", "qwen/qwen3.5-plus")];
    let (seen, _) = llm_requests(&env, Some(0.0001)).await;
    assert!(body(&seen[0]).get("reasoning").is_none());
    let env = [("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_REASONING", "high")];
    let (seen, _) = llm_requests(&env, Some(0.0001)).await;
    assert_eq!(body(&seen[0])["reasoning"], json!({"effort": "high"}));
}

/// At `low` GPT-6 Luna answered null for a card's title in about 14% of 80 replays of one captured request (a bare
/// "Agnostic: A Spirited Manifesto" card asked for its 'title'), and 0 of 80 at `medium`; the other purposes pass at
/// `low`. A null reading the title of a record that has one sends the run back to gather again.
#[tokio::test]
async fn test_the_field_reader_reasons_at_medium_where_other_purposes_reason_at_low() {
    for (purpose, effort) in [(LLMPurpose::Groups, "medium"), (LLMPurpose::Compose, "low")] {
        let script = Script::new([common::Step::Reply(completion(Some(0.0001)))]);
        let llm = settings(&[("OPENROUTER_API_KEY", "o")]).llm(&script.http()).unwrap();
        llm.generate_value(purpose, &[Message::user("?")], &answer_model(), None).await.unwrap();
        assert_eq!(body(&script.requests()[0])["reasoning"], json!({"effort": effort}), "{purpose:?}");
    }
}

/// An effort the user set is theirs for every purpose, the field reader's included.
#[tokio::test]
async fn test_an_effort_the_user_set_is_not_raised_for_the_field_reader() {
    for setting in ["low", "high"] {
        let script = Script::new([common::Step::Reply(completion(Some(0.0001)))]);
        let env = [("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_REASONING", setting)];
        let llm = settings(&env).llm(&script.http()).unwrap();
        llm.generate_value(LLMPurpose::Groups, &[Message::user("?")], &answer_model(), None).await.unwrap();
        assert_eq!(body(&script.requests()[0])["reasoning"], json!({"effort": setting}));
    }
}

#[tokio::test]
async fn test_openrouter_gets_reasoning_turned_off_when_asked() {
    let (seen, _) =
        llm_requests(&[("OPENROUTER_API_KEY", "o"), ("FASTBROWSE_LLM_REASONING", "none")], Some(0.0001)).await;
    assert_eq!(body(&seen[0])["reasoning"], json!({"effort": "none"}));
}

#[test]
fn test_a_blank_model_on_a_local_endpoint_is_unset() {
    for blank in ["", "   "] {
        let loaded =
            settings(&[("FASTBROWSE_LLM_BASE_URL", "http://127.0.0.1:8000/v1"), ("FASTBROWSE_LLM_MODEL", blank)]);
        assert!(config_error(loaded.llm(&Script::default().http())).contains("FASTBROWSE_LLM_MODEL"));
    }
}

// What pydantic-settings does for Python before any of the above runs.

#[test]
fn a_dotenv_file_is_read_as_python_dotenv_reads_it() {
    let dotenv = "\
# a comment
export OPENROUTER_API_KEY=\"o-key\"  # quoted, exported
FASTBROWSE_LLM_MODEL=qwen   # trailing comment
FASTBROWSE_LLM_STRICT='0'
FASTBROWSE_DECISION_MODEL=jev#1

FASTBROWSE_LLM_EXTRA_BODY={\"top_k\": 20}
";
    let loaded = Settings::from_sources::<&str, &str>(&[], Some(dotenv)).unwrap();
    assert_eq!(loaded.openrouter_api_key.as_ref().map(|key| key.expose()), Some("o-key"));
    assert_eq!(loaded.llm_model.as_deref(), Some("qwen"));
    assert!(!loaded.llm_strict);
    // A `#` with no space before it is part of the value.
    assert_eq!(loaded.decision_model.as_deref(), Some("jev#1"));
    assert_eq!(loaded.llm_extra_body.as_deref(), Some("{\"top_k\": 20}"));
}

#[test]
fn the_environment_beats_dotenv_and_names_ignore_case() {
    let dotenv = "FASTBROWSE_LLM_MODEL=from-file\nopenrouter_api_key=file-key\nFASTBROWSE_CHROME=chromium\n";
    let loaded = Settings::from_sources(
        &[("fastbrowse_llm_model", "from-env"), ("OpenRouter_API_Key", "env-key")],
        Some(dotenv),
    )
    .unwrap();
    assert_eq!(loaded.llm_model.as_deref(), Some("from-env"));
    assert_eq!(loaded.openrouter_api_key.as_ref().map(|key| key.expose()), Some("env-key"));
    assert_eq!(loaded.chrome.as_deref(), Some("chromium"));
    // The keys are read by their own names, never under the FASTBROWSE_ prefix.
    let prefixed = settings(&[("FASTBROWSE_OPENROUTER_API_KEY", "o")]);
    assert!(prefixed.openrouter_api_key.is_none());
}

#[test]
fn the_example_dotenv_reads_as_python_dotenv_reads_it() {
    let example = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.env.example")).unwrap();
    let loaded = Settings::from_sources::<&str, &str>(&[], Some(&example)).unwrap();
    // python-dotenv reads `OPENROUTER_API_KEY=            # url` as the comment itself, since the spaces before the
    // `#` go with the `=` (checked against dotenv_values), so an example copied and never filled sends it as a key.
    assert_eq!(
        loaded.openrouter_api_key.as_ref().map(|key| key.expose()),
        Some("# the default LLM and Jev, https://openrouter.ai/keys")
    );
    assert_eq!(loaded.llm_source(), LLMProvider::OpenRouter);
    assert!(loaded.ai_gateway_api_key.is_none());
}

#[test]
fn an_invalid_setting_is_named_without_its_value() {
    let error =
        Settings::from_sources(&[("FASTBROWSE_LLM_REASONING", "extreme"), ("FASTBROWSE_HEADED", "maybe")], None)
            .unwrap_err()
            .to_string();
    assert_eq!(error, "invalid settings: llm_reasoning, headed");
    let loaded = settings(&[("FASTBROWSE_HEADED", "yes"), ("FASTBROWSE_PROFILE", "/tmp/profile")]);
    assert!(loaded.local_chrome().headed);
}

#[tokio::test(start_paused = true)]
async fn test_a_failed_jev_call_names_its_source_purpose_and_status() {
    // The hosted worker logs the kind alone, and `Jev.Failed` said neither which provider failed nor how.
    for (status, body, kind) in [
        (500, json!({"error": "stop"}), "RetriesExhausted/openrouter/authorization/http-500"),
        (401, json!({"error": "stop"}), "Rejected/openrouter/authorization/http-401"),
        (422, json!({"error": "stop"}), "Failed/openrouter/authorization/http-422"),
        (200, json!({"nothing": "here"}), "Failed/openrouter/authorization/schema"),
    ] {
        let http = answering(move |_| {
            let body = body.clone();
            Box::pin(async move { Ok(Response::json(status, &body)) })
        });
        let jev = settings(&[("OPENROUTER_API_KEY", "o")]).decision(&http).unwrap();
        let state = json!("page");
        let questions = one();
        let error = jev_purpose(JevPurpose::Authorization, jev.evaluate(&state, &questions)).await.unwrap_err();
        assert_eq!(error.failure_kind(), kind, "{status}: {error}");
    }
}
