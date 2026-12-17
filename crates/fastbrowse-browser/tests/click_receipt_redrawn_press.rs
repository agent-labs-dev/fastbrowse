mod common;
mod dispatch_support;

use common::{eval_active, find, harness};
use dispatch_support::{action, fill};
use fastbrowse_core::models::{Operation, StepFailure, StepOutcome};
use serde_json::json;

/// A comment editor that redraws its Post button when the text box loses focus, as a component that remounts on
/// blur. The press moves focus, the button under the pointer is replaced while held down, and Chrome sends no click:
/// the first Post did nothing while the step reported it done (#1723).
const EDITOR: &str = r#"document.body.innerHTML = '<form><textarea aria-label="Reply text"></textarea><span id=slot></span></form>';
window.posts = 0;
const slot = document.getElementById('slot');
const draw = () => { const b = document.createElement('button'); b.type = 'button'; b.textContent = 'Post';
  b.onclick = () => { posts++; }; slot.replaceChildren(b); };
draw(); document.querySelector('textarea').addEventListener('blur', draw); true"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_a_press_the_page_redraws_under_the_pointer_is_reported_as_not_clicked() {
    let h = harness().await.expect("Chrome required for receipt regression");
    h.page.navigate("data:text/html,<body>Loading comments", None).await.unwrap();
    eval_active(&h.session, EDITOR).await;
    let obs = h.observe().await;
    let typed = h.page.act(&fill(find(&obs, "Reply text"), "Thanks"), &obs).await.unwrap();
    assert_eq!(typed.outcome, StepOutcome::Executed, "{typed:?}");
    let obs = h.observe().await;
    let first = h.page.act(&action(Operation::Click, find(&obs, "Post")), &obs).await.unwrap();
    assert_eq!(eval_active(&h.session, "posts").await, json!(0), "the redrawn Post took no click");
    assert_eq!(first.outcome, StepOutcome::Failed, "a press that sent no click is not done: {first:?}");
    assert_eq!(first.failure, Some(StepFailure::BrowserError));
    assert!(first.detail.as_deref().is_some_and(|d| d.contains("sent no click")), "{first:?}");
    // Focus has left the text box, so nothing redraws the button now and the retry the driver is told to make lands.
    let obs = h.observe().await;
    let retry = h.page.act(&action(Operation::Click, find(&obs, "Post")), &obs).await.unwrap();
    assert_eq!(eval_active(&h.session, "posts").await, json!(1));
    h.close().await;
    assert_eq!(retry.outcome, StepOutcome::Executed, "{retry:?}");
}
