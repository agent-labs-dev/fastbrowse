mod common;

use common::{eval_active, find, harness};
use fastbrowse_core::models::{Operation, StepOutcome};
use fastbrowse_core::page::Action;
use serde_json::json;

/// A same-origin frame's document.write removes the input watch's listeners without a navigation. A trusted click
/// that toggles the replacement document's setting must still count as executed, not as a click that did not land.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_after_frame_document_write_is_not_reported_as_dropped() {
    let h = harness().await.expect("Chrome required for receipt regression");
    h.page.navigate("data:text/html,<iframe srcdoc='<body>Loading settings'></iframe>", None).await.unwrap();
    h.observe().await;
    eval_active(
        &h.session,
        "const d = document.querySelector('iframe').contentDocument; d.open(); \
         d.write('<body><label><input type=checkbox id=setting>Frame setting</label>'); d.close(); true",
    )
    .await;
    let before = h.observe().await;
    let click = Action { target_id: Some(find(&before, "Frame setting").id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&click, &before).await.unwrap();
    let checked =
        eval_active(&h.session, "document.querySelector('iframe').contentDocument.getElementById('setting').checked")
            .await;
    h.close().await;
    assert_eq!(checked, json!(true));
    assert_eq!(result.outcome, StepOutcome::Executed, "the setting changed: {result:?}");
}
