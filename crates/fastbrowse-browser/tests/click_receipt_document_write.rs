mod common;

use common::{eval_active, find, harness};
use fastbrowse_core::models::{Operation, StepOutcome};
use fastbrowse_core::page::Action;
use serde_json::json;

/// Replacing a document with document.write removes its event listeners without navigating the frame.
/// A trusted click that toggles the replacement document's setting must still count as executed.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_after_document_write_is_not_reported_as_dropped() {
    let h = harness().await.expect("Chrome required for receipt regression");
    h.page.navigate("data:text/html,<body>Loading settings", None).await.unwrap();
    eval_active(
        &h.session,
        "document.open(); document.write('<body><label><input type=checkbox id=setting>Agree</label>'); document.close(); true",
    ).await;
    let before = h.observe().await;
    let click = Action { target_id: Some(find(&before, "Agree").id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&click, &before).await.unwrap();
    assert_eq!(eval_active(&h.session, "document.getElementById('setting').checked").await, json!(true));
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "the setting changed: {result:?}");
}
