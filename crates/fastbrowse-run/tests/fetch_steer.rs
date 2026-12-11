//! A person can steer the HTTP reading attempt as well as a browser attempt.

use std::sync::{Arc, Mutex};

use fastbrowse_agent::scripted::ScriptedJev;
use fastbrowse_clients::environment::Settings;
use fastbrowse_clients::http::{Http, Request, Response, TransportError};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{FaultClass, Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{LLMPurpose, Steering};
use fastbrowse_core::telemetry::Ledger;
use fastbrowse_run::{Host, RunTask, run_task};
use serde_json::Value;

#[derive(Default)]
struct Shown(Mutex<Vec<String>>);

impl LLMClient for Shown {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        _: &'a dyn ResponseSchema,
        _: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose == LLMPurpose::Action
            && let Some(message) = messages.last()
        {
            self.0.lock().unwrap().push(message.content.to_string());
        }
        Box::pin(async { Err(LLMError::failed(FaultClass::Client, "stop after recording the driver's turn")) })
    }
}

async fn steered_read(fetch: bool) {
    let steering = Arc::new(Steering::default());
    let inbox = steering.inbox();
    let shown = Arc::new(Shown::default());
    let http = Http::new(Arc::new(move |_: Request| -> BoxFuture<'static, Result<Response, TransportError>> {
        assert!(steering.send("s1".into(), "Prefer the blue kettle".into()));
        Box::pin(async {
            Ok(Response::new(200, "<html><title>Shop</title><p>Blue kettle</p></html>")
                .with_header("content-type", "text/html"))
        })
    }));
    let host = Host {
        settings: Some(Settings::from_sources::<&str, &str>(&[], None).unwrap()),
        jev: Some(Arc::new(ScriptedJev::new(Vec::new()))),
        llm: Some(shown.clone()),
        http: Some(http),
        steer: Some(inbox),
        ..Host::default()
    };
    run_task(
        RunTask {
            task: "Read the shop page".into(),
            start: Some("https://shop.test/".into()),
            fetch,
            ..RunTask::default()
        },
        host,
    )
    .await
    .expect("a result without starting a browser");
    let prompts = shown.0.lock().unwrap();
    assert!(!prompts.is_empty(), "the HTTP reader reached the driver");
    assert!(
        prompts.iter().any(|prompt| prompt.contains("Prefer the blue kettle")),
        "the person's steer must reach the HTTP driver's next turn: {prompts:?}"
    );
}

#[tokio::test]
async fn a_fetch_only_run_hears_the_person() {
    steered_read(true).await;
}

#[tokio::test]
async fn the_default_http_first_attempt_hears_the_person() {
    steered_read(false).await;
}
