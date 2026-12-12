//! Text appended below the fold is a different page state: a queued done must not run on rows the driver never saw.

mod common;

use common::{eval_active, harness, turn};

#[tokio::test(flavor = "multi_thread")]
async fn text_added_below_the_viewport_changes_the_page_key() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    eval_active(
        &h.session,
        "document.body.innerHTML = '<p>Results</p><div style=height:3000px></div><p id=rows>Row one</p>'",
    )
    .await;
    let before = h.observe().await;
    eval_active(&h.session, "document.querySelector('#rows').textContent += ' Row two'").await;
    let after = h.observe().await;
    assert_eq!(after.viewport_text, before.viewport_text);
    assert_ne!(after.page_key, before.page_key);
    h.close().await;
}
