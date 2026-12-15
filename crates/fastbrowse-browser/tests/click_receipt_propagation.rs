mod common;

use common::{eval_active, find, harness};
use fastbrowse_core::models::{Operation, StepOutcome};
use fastbrowse_core::page::Action;
use serde_json::json;

/// Opening settings installs capture handlers while the opening click's activation is still set. The next click
/// toggles a setting the page cannot see events for, and must not be failed: a retry would undo the change.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_setting_click_during_existing_activation_is_not_reported_as_failed() {
    let h = harness().await.expect("Chrome is required for the receipt regression");
    let page = "data:text/html,<body><button onclick=\"\
        for (const k of ['pointerdown','mousedown','mouseup','click']) \
        window.addEventListener(k, e => e.stopImmediatePropagation(), true)\">Open settings</button>\
        <label><input type=checkbox id=setting>Agree</label>";
    h.page.navigate(page, None).await.expect("navigate");
    let before = h.observe().await;
    let open = Action { target_id: Some(find(&before, "Open settings").id.clone()), ..Action::new(Operation::Click) };
    let opened = h.page.act(&open, &before).await.expect("open settings");
    assert_eq!(opened.outcome, StepOutcome::Executed, "{opened:?}");
    let before = h.observe().await;
    assert_eq!(eval_active(&h.session, "navigator.userActivation.isActive").await, json!(true));
    let click = Action { target_id: Some(find(&before, "Agree").id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&click, &before).await.expect("click setting");
    assert_eq!(eval_active(&h.session, "document.getElementById('setting').checked").await, json!(true));
    assert_eq!(result.outcome, StepOutcome::Executed, "the setting was changed: {result:?}");
    h.close().await;
}
