//! A listener on an empty surface over the whole viewport is a dismiss layer, not a control to offer.

mod common;
mod dispatch_support;

use common::{eval_active, harness};
use dispatch_support::action;
use fastbrowse_core::models::{Operation, StepOutcome};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn test_an_empty_full_viewport_layer_with_a_listener_is_not_offered() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = r#"{ document.body.innerHTML = '<button id="save" onclick="window.saved = true">Save</button>' +
        '<div id="layer" style="position:fixed;inset:0;z-index:10;pointer-events:none"></div>';
      window.layerHeard = false;
      document.getElementById('layer').addEventListener('click', () => { window.layerHeard = true; }); } true"#;
    eval_active(h.page.session(), script).await;
    let obs = h.observe().await;
    let labels: Vec<_> = obs.controls.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["Save"], "the layer is no control");
    let result = h.page.act(&action(Operation::Click, common::find(&obs, "Save")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(h.page.session(), "[window.saved, window.layerHeard]").await, json!([true, false]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_full_viewport_surface_that_shows_text_is_still_offered() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = r#"{ document.body.innerHTML = '<div id="splash" style="position:fixed;inset:0;z-index:10">Tap to start</div>';
      document.getElementById('splash').addEventListener('click', () => { window.started = true; }); } true"#;
    eval_active(h.page.session(), script).await;
    let obs = h.observe().await;
    let result = h.page.act(&action(Operation::Click, common::find(&obs, "Tap to start")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(h.page.session(), "window.started").await, json!(true));
    h.close().await;
}
