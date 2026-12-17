mod common;
mod dispatch_support;

use common::{eval_active, find, harness};
use dispatch_support::{action, fill};
use fastbrowse_core::models::{Operation, StepOutcome};
use serde_json::json;

/// A comment editor that redraws its Post button when the text box loses focus, as a component that remounts on
/// blur. The press moves focus, the button under the pointer is replaced while held down, and Chrome sends no click:
/// the first Post did nothing while the step reported it done with nothing said (#1723).
const BLUR_REDRAW: &str = r#"document.body.innerHTML = '<form><textarea aria-label="Reply text"></textarea><span id=slot></span></form>';
window.posts = 0;
const slot = document.getElementById('slot');
const draw = () => { const b = document.createElement('button'); b.type = 'button'; b.textContent = 'Post';
  b.onclick = () => { posts++; }; slot.replaceChildren(b); };
draw(); document.querySelector('textarea').addEventListener('blur', draw); true"#;

/// A Post that submits on mousedown and redraws itself: Chrome sends no click here either, yet the reply was sent.
const PRESS_ACTS: &str = r#"document.body.innerHTML = '<form><textarea aria-label="Reply text"></textarea><span id=slot></span></form>';
window.posts = 0;
const slot = document.getElementById('slot');
const draw = () => { const b = document.createElement('button'); b.type = 'button'; b.textContent = 'Post';
  b.onmousedown = () => { posts++; draw(); }; slot.replaceChildren(b); };
draw(); true"#;

async fn press_post(editor: &str) -> (common::Harness, fastbrowse_core::page::ActResult) {
    let h = harness().await.expect("Chrome required for receipt regression");
    h.page.navigate("data:text/html,<body>Loading comments", None).await.unwrap();
    eval_active(&h.session, editor).await;
    let obs = h.observe().await;
    let typed = h.page.act(&fill(find(&obs, "Reply text"), "Thanks"), &obs).await.unwrap();
    assert_eq!(typed.outcome, StepOutcome::Executed, "{typed:?}");
    let obs = h.observe().await;
    let first = h.page.act(&action(Operation::Click, find(&obs, "Post")), &obs).await.unwrap();
    (h, first)
}

/// The driver is told, and the run's record carries it, so a commit counted for the press is known to be uncertain.
fn says_no_click(result: &fastbrowse_core::page::ActResult) -> bool {
    let told = result.detail.as_deref().is_some_and(|d| d.contains("sent no click") && d.contains("read the page"));
    assert_eq!(told, result.no_click, "{result:?}");
    told
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_press_the_page_redraws_under_the_pointer_says_no_click_was_sent() {
    let (h, first) = press_post(BLUR_REDRAW).await;
    assert_eq!(eval_active(&h.session, "posts").await, json!(0), "the redrawn Post took no click");
    assert!(says_no_click(&first), "{first:?}");
    // Focus has left the text box, so nothing redraws the button now and the retry the driver makes after reading
    // the page lands.
    let obs = h.observe().await;
    let retry = h.page.act(&action(Operation::Click, find(&obs, "Post")), &obs).await.unwrap();
    assert_eq!(eval_active(&h.session, "posts").await, json!(1));
    h.close().await;
    assert_eq!(retry.outcome, StepOutcome::Executed, "{retry:?}");
    assert!(!says_no_click(&retry), "{retry:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_that_acts_on_the_press_and_redraws_is_reported_executed() {
    let (h, first) = press_post(PRESS_ACTS).await;
    let posts = eval_active(&h.session, "posts").await;
    h.close().await;
    assert_eq!(posts, json!(1), "the press posted once");
    // Executed is what the run counts as a commit made, so a second Post is checked against the page instead of
    // being authorized as the first: reported failed, the reply was sent twice.
    assert_eq!(first.outcome, StepOutcome::Executed, "{first:?}");
    assert_eq!(first.failure, None, "{first:?}");
    assert!(says_no_click(&first), "{first:?}");
}
