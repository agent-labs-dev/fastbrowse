//! A file the run keeps is not also saved by the browser: Chrome saves its own copy where the run never looks.

mod common;
mod dispatch_support;

use common::{eval_active, find, harness, wait_until};
use dispatch_support::action;
use fastbrowse_core::models::Operation;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn test_a_kept_download_is_not_saved_a_second_time_by_the_browser() {
    let Some(h) = harness().await else { return };
    let directory = std::env::temp_dir().join(format!("fastbrowse-saved-once-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let allow = json!({"behavior": "allow", "downloadPath": directory.to_str().unwrap()});
    h.session.send("Browser.setDownloadBehavior", allow, None).await.expect("local Chrome sets its download folder");
    h.goto("").await;
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Download attachment")), &obs).await.expect("act");
    let sink = &h.sink;
    wait_until(move || async move { !sink.artifacts.lock().unwrap().is_empty() }, 10.0).await;

    // A blob download has no response for Fetch to pause, so Chrome saves it: its file arriving shows Chrome had the
    // time to save the first one too.
    let script = "document.body.innerHTML = \"<a id='save' download='probe.txt'>Save probe</a>\"; \
                  document.getElementById('save').href = URL.createObjectURL(new Blob(['probe']));";
    eval_active(h.page.session(), script).await;
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Save probe")), &obs).await.expect("act");
    let saved = directory.join("probe.txt");
    wait_until(|| async { saved.exists() }, 10.0).await;
    let names: Vec<_> = std::fs::read_dir(&directory).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["probe.txt"], "Chrome saved the run's download too");
    h.close().await;
    let _ = std::fs::remove_dir_all(&directory);
}
