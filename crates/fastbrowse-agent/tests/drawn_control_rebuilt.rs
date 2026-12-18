//! Rebuilding a drawn control does not prove that its drawing stayed the same, and a new document's control that
//! reuses its id is not it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedDriver, ScriptedJev, steps};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{Artifact, LLMPurpose, Limits, Operation, StepOutcome};
use fastbrowse_core::page::{ActResult, Action, BrowserError, Capture, Control, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

/// A canvas switch the page redraws on a new node when clicked. `pictured` is whether that new node's box can be
/// pictured afterwards. `navigates` makes the click load a new document whose canvas reuses the old node's id.
struct RebuiltCanvas {
    rebuilt: AtomicBool,
    pictured: bool,
    navigates: bool,
}

impl Page for RebuiltCanvas {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        let rebuilt = self.rebuilt.load(Ordering::SeqCst);
        let id = if rebuilt && !self.navigates { "new" } else { "old" };
        let document = if rebuilt && self.navigates { "next-doc" } else { "doc" };
        let control = Control {
            drawn: Some(true),
            retarget_key: Some("alerts-canvas".into()),
            ..Control::new(id, "canvas", "Alerts", [Operation::Click])
        };
        Box::pin(async move {
            let mut page: Observation = serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Alerts", "page_key": if rebuilt { "new" } else { "old" },
                "document_key": document, "captured_at": "2026-12-18T00:00:00Z",
                "viewport_text": "Alerts", "controls": [], "tabs": []
            }))
            .unwrap();
            // Browser-only retarget keys are deliberately omitted when a Control is serialized.
            page.controls = vec![control];
            Ok(page)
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
                "url": "https://example.test/", "title": "Alerts", "captured_at": "2026-12-18T00:00:00Z",
                "sha256": "empty", "text": "", "blocks": []
            }))
            .unwrap())
        })
    }
    fn act<'a>(&'a self, action: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        assert_eq!(action.operation, Operation::Click);
        self.rebuilt.store(true, Ordering::SeqCst);
        Box::pin(async {
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: true,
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
    fn drawing<'a>(&'a self, _: &'a str) -> BoxFuture<'a, PageResult<Option<Vec<u8>>>> {
        let rebuilt = self.rebuilt.load(Ordering::SeqCst);
        let pixels = (!rebuilt || self.pictured).then(|| vec![u8::from(rebuilt)]);
        Box::pin(async move { Ok(pixels) })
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

struct RecordingDriver {
    driver: ScriptedDriver,
    shown: Mutex<Vec<String>>,
}

impl LLMClient for RecordingDriver {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose == LLMPurpose::Action {
            self.shown.lock().unwrap().push(messages.last().unwrap().content.to_string());
        }
        self.driver.generate_value(purpose, messages, schema, ledger)
    }
}

/// What the driver is told after clicking the canvas, from the request that follows the click.
async fn told_after_click(pictured: bool, navigates: bool) -> String {
    let driver = Arc::new(RecordingDriver {
        driver: ScriptedDriver::new(steps("click Alerts").unwrap()),
        shown: Mutex::new(Vec::new()),
    });
    let agent = Agent::new(
        Arc::new(RebuiltCanvas { rebuilt: AtomicBool::new(false), pictured, navigates }),
        Arc::new(ScriptedJev::new(Vec::new())),
        driver.clone(),
    );
    agent
        .run(
            "Turn on Alerts.",
            RunOptions {
                start: Some("https://example.test/".into()),
                limits: Some(Limits { max_steps: Some(4), ..Limits::default() }),
                ..RunOptions::default()
            },
        )
        .await
        .unwrap();
    driver.shown.lock().unwrap()[1].clone()
}

#[tokio::test]
async fn a_rebuilt_canvas_compares_its_replacement() {
    let after = told_after_click(true, false).await;
    assert!(
        after.contains("the drawing of") && after.contains("\" changed"),
        "The replacement keeps the retarget key, so its box is compared with the picture from before: {after}"
    );
    assert!(!after.contains("nothing visible changed"), "{after}");
}

#[tokio::test]
async fn a_rebuilt_canvas_whose_replacement_cannot_be_pictured_is_told_unknown() {
    let after = told_after_click(false, false).await;
    assert!(
        after.contains("whether the drawing of") && after.contains("is unknown: its box was out of view"),
        "A replacement with no picture is not a drawing that stayed the same: {after}"
    );
    assert!(!after.contains("nothing visible changed"), "{after}");
}

#[tokio::test]
async fn a_new_document_reusing_the_canvas_id_is_not_compared() {
    let after = told_after_click(true, true).await;
    assert!(after.contains("loaded a new document"), "{after}");
    assert!(
        !after.contains("the drawing of"),
        "The new document's canvas is not the clicked control; only the navigation is told: {after}"
    );
}
