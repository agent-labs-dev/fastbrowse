//! A `download` attribute makes Chrome save a response whose headers mark no file, which `Fetch` lets through as a
//! page. The run keeps it in its downloads like any other, and keeps a file `Fetch` already read once.

mod common;
mod dispatch_support;

use common::{chrome, eval_active, find, harness_on};
use dispatch_support::action;
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::Operation;

/// The names of the files kept after clicking a `download` link to `href`.
async fn kept_after_saving(href: &str) -> Option<Vec<String>> {
    let h = harness_on(chrome()?.clone(), Config::default(), SessionOptions::default()).await?;
    h.goto("").await;
    let before = h.session.downloads_settled();
    let script = format!("document.body.innerHTML = \"<a download='saved.bin' href='{href}'>Save it</a>\";");
    eval_active(h.page.session(), &script).await;
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Save it")), &obs).await.expect("act");
    assert!(h.session.download_settled(before, 10.0).await, "{href} was neither kept nor refused");
    // Chrome announces the download after `Fetch` is answered; give a second read the time it would take to land.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let kept = h.session.artifacts().into_iter().map(|artifact| artifact.name).collect();
    h.close().await;
    Some(kept)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_download_attribute_on_a_page_response_is_kept() {
    let Some(kept) = kept_after_saving("/package.json").await else { return };
    assert_eq!(kept, ["saved.bin"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_download_attribute_on_a_file_response_is_kept_once() {
    let Some(kept) = kept_after_saving("/files/x.zip").await else { return };
    assert_eq!(kept, ["x.zip"]);
}
