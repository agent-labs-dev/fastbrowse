mod common;

use common::{chrome, eval_active, eval_value, find, harness, harness_on, turn, wait_until};
use fastbrowse_browser::session::{SessionOptions, str_of};
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{BrowserConnection, Operation, StepOutcome};
use fastbrowse_core::page::Action;
use serde_json::json;

/// A person's page has already run its scripts before fastbrowse attaches. It is built without preparing a session
/// on that target, so none of the run's new-document scripts can have seen its load.
async fn existing_page(html: &str, title: &str) -> BrowserConnection {
    let owner = harness().await.expect("Chrome required");
    let created = owner.session.send("Target.createTarget", json!({"url": "about:blank"}), None).await.unwrap();
    let target = str_of(&created["targetId"]);
    let attached =
        owner.session.send("Target.attachToTarget", json!({"targetId": target, "flatten": true}), None).await.unwrap();
    let session = str_of(&attached["sessionId"]);
    let expression = format!(
        "document.open(); document.write({}); document.close(); document.title = {}",
        json!(html),
        json!(title)
    );
    eval_value(&owner.session, &session, &expression).await;
    wait_until(
        || async { eval_value(&owner.session, &session, "document.readyState === 'complete'").await == json!(true) },
        5.0,
    )
    .await;
    owner.session.send("Target.detachFromTarget", json!({"sessionId": session}), None).await.unwrap();
    owner.close().await;
    BrowserConnection { attach: true, target_match: Some(title.into()), ..chrome().unwrap().clone() }
}

/// A document that loaded before the run attached may have capture handlers that hid the press from a watch started
/// after them, so a press nobody reported is not a click that failed: the setting changed, and the step says the
/// press is unconfirmed instead of claiming the control was not pressed (a retry would undo the change).
#[tokio::test(flavor = "multi_thread")]
async fn test_an_attached_pages_existing_capture_handler_does_not_hide_a_landed_click() {
    let _turn = turn().await;
    let connection = existing_page(
        "<body><script>for (const type of ['pointerdown','mousedown','mouseup','click']) window.addEventListener(type, e => e.stopImmediatePropagation(), true)</script><label><input type=checkbox id=setting>Agree</label>",
        "receipt-existing-capture",
    )
    .await;
    let h = harness_on(connection, Config::default(), SessionOptions::default()).await.unwrap();
    let before = h.observe().await;
    let click = Action { target_id: Some(find(&before, "Agree").id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&click, &before).await.unwrap();
    assert_eq!(eval_active(&h.session, "document.getElementById('setting').checked").await, json!(true));
    let target = h.session.active_target_id();
    h.session.send("Target.closeTarget", json!({"targetId": target}), None).await.unwrap();
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "the setting changed: {result:?}");
    assert!(result.detail.as_deref().is_some_and(|d| d.contains("not known")), "unconfirmed is stated: {result:?}");
}

/// A frame that had loaded when the run attached has no watch of its own.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_click_in_an_attached_pages_loaded_same_origin_frame_is_received() {
    let _turn = turn().await;
    let connection = existing_page(
        "<body><iframe srcdoc=\"<label><input type=checkbox id=setting>Frame setting</label>\"></iframe>",
        "receipt-existing-frame",
    )
    .await;
    let h = harness_on(connection, Config::default(), SessionOptions::default()).await.unwrap();
    let before = h.observe().await;
    let click = Action { target_id: Some(find(&before, "Frame setting").id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&click, &before).await.unwrap();
    assert_eq!(
        eval_active(&h.session, "document.querySelector('iframe').contentDocument.getElementById('setting').checked")
            .await,
        json!(true)
    );
    let target = h.session.active_target_id();
    h.session.send("Target.closeTarget", json!({"targetId": target}), None).await.unwrap();
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "the frame setting changed: {result:?}");
}

/// Neither document of such a page ran the script the run adds to new ones, so the read declares it in both before it
/// can see what each listens for.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_attached_pages_listeners_are_read_in_the_page_and_its_frame() {
    let _turn = turn().await;
    const LISTEN: &str = "<script>document.querySelector('div').addEventListener('click', () => {})</script>";
    let connection = existing_page(
        &format!("<body><div>Page card</div>{LISTEN}<iframe srcdoc=\"<div>Frame card</div>{LISTEN}\"></iframe>"),
        "listeners-existing-page",
    )
    .await;
    let h = harness_on(connection, Config::default(), SessionOptions::default()).await.unwrap();
    let observation = h.observe().await;
    let target = h.session.active_target_id();
    h.session.send("Target.closeTarget", json!({"targetId": target}), None).await.unwrap();
    h.close().await;
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Page card") && labels.contains(&"Frame card"), "{labels:?}");
}
