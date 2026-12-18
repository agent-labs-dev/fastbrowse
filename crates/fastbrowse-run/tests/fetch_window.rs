//! Fetched screens must window text even when one source block spans several screens.

use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_clients::http::{Http, Request, Response, TransportError};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{CostBasis, CostComponent, CostLine, LLMPurpose, Operation};
use fastbrowse_core::page::{Action, Page};
use fastbrowse_core::telemetry::Ledger;
use fastbrowse_run::fetch::FetchedPage;
use serde_json::{Value, json};

fn page() -> Arc<FetchedPage> {
    let body = format!("<p>Start {}Distant paragraph ending</p><p>Distant footer</p>", "ordinary words ".repeat(3000));
    served(body)
}

fn served(body: String) -> Arc<FetchedPage> {
    let http = Http::new(Arc::new(move |_: Request| -> BoxFuture<'static, Result<Response, TransportError>> {
        let response = Response::new(200, body.clone()).with_header("content-type", "text/html");
        Box::pin(async move { Ok(response) })
    }));
    Arc::new(FetchedPage::new(http, None, None).without_browser())
}

#[derive(Default)]
struct Driver(Mutex<Vec<String>>);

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
        self.0.lock().unwrap().push(messages.last().unwrap().content.to_string());
        Box::pin(async move {
            let reply =
                json!({"next": "", "actions": [{"tool": "give_up", "status": "refused", "reason": "test over"}]});
            let data = schema.validate_json(&reply.to_string()).map_err(LLMError::schema)?;
            Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.0)) })
        })
    }
}

#[tokio::test]
async fn test_a_long_paragraph_does_not_put_distant_screens_in_the_first_request() {
    let page = page();
    let driver = Arc::new(Driver::default());
    Agent::new(page.clone(), Arc::new(ScriptedJev::new(Vec::new())), driver.clone())
        .run("Read the page", RunOptions { start: Some("https://example.test/".into()), ..Default::default() })
        .await
        .expect("run");
    assert!(page.capture().await.unwrap().text.contains("Distant footer"), "the whole source stays readable");
    let requests = driver.0.lock().unwrap();
    assert!(!requests.is_empty(), "the driver gets a turn");
    assert!(
        !requests[0].contains("Distant paragraph ending"),
        "the first viewport must not include text more than ten screens down inside one paragraph"
    );
}

#[tokio::test]
async fn test_a_scroll_inside_a_long_paragraph_keeps_a_viewport() {
    let page = page();
    page.navigate("https://example.test/", None).await.unwrap();
    let before = page.observe().await.unwrap();
    let moved = page.act(&Action::new(Operation::Scroll), &before).await.unwrap();
    assert!(moved.page_changed, "the long paragraph continues on the next screen");
    let capture = page.capture().await.unwrap();
    assert!(
        capture.blocks.iter().any(|block| block.in_viewport),
        "a viewport inside a paragraph still contains source text; no placed blocks makes the renderer send the whole page"
    );
}

#[tokio::test]
async fn test_the_last_blocks_end_determines_how_far_the_page_can_scroll() {
    let page = served(format!("<p>{}</p>", "ordinary words ".repeat(3000)));
    page.navigate("https://example.test/", None).await.unwrap();
    let before = page.observe().await.unwrap();
    let moved = page.act(&Action::new(Operation::Scroll), &before).await.unwrap();
    assert!(moved.page_changed, "a single paragraph spanning several screens still scrolls");
}
