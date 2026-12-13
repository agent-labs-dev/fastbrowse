//! A download the run handles itself, kept or refused, is not also saved by the browser: Chrome would save its own copy
//! where the run never looks. The browser's own download events say whether it began one.

mod common;
mod dispatch_support;
mod safety_support;

use common::{Harness, chrome, eval_active, find, harness_on, wait_until};
use dispatch_support::action;
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{BrowserConnection, Operation};
use safety_support::{CdpProxy, cdp_proxy};
use serde_json::json;

/// A session whose every CDP message goes through a logging proxy, with the browser's download events on.
async fn proxied(max_download_bytes: usize) -> Option<(Harness, CdpProxy)> {
    let connection = chrome()?;
    let proxy = cdp_proxy(&connection.cdp_url).await;
    let proxied = BrowserConnection { cdp_url: proxy.url.clone(), ..connection.clone() };
    let options = SessionOptions { max_download_bytes, ..SessionOptions::default() };
    let h = harness_on(proxied, Config::default(), options).await?;
    let directory = std::env::temp_dir().join(format!("fastbrowse-saved-once-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let allow = json!({"behavior": "allow", "downloadPath": directory.to_str().unwrap(), "eventsEnabled": true});
    h.session.send("Browser.setDownloadBehavior", allow, None).await.expect("local Chrome sets its download folder");
    Some((h, proxy))
}

/// Clicks a link to `href` and waits until the run has kept or refused what it led to. The page's own blob download
/// then proves the proxy sees the browser's download events, so a download that never began is the absence of one.
async fn download_began(max_download_bytes: usize, href: &str) -> Option<bool> {
    let (h, proxy) = proxied(max_download_bytes).await?;
    h.goto("").await;
    let start = proxy.len();
    let before = h.session.downloads_settled();
    let script = format!("document.body.innerHTML = \"<a id='go' href='{href}'>Fetch file</a>\";");
    eval_active(h.page.session(), &script).await;
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Fetch file")), &obs).await.expect("act");
    assert!(h.session.download_settled(before, 10.0).await, "{href} was neither kept nor refused");

    let probe = "document.body.innerHTML = \"<a id='save' download='probe.txt'>Save probe</a>\"; \
                 document.getElementById('save').href = URL.createObjectURL(new Blob(['probe']));";
    eval_active(h.page.session(), probe).await;
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Save probe")), &obs).await.expect("act");
    let proxy = &proxy;
    wait_until(
        move || async move {
            proxy.events_since(start, "Browser.downloadProgress").iter().any(|e| e["params"]["state"] == "completed")
        },
        10.0,
    )
    .await;
    let began = proxy
        .events_since(start, "Browser.downloadWillBegin")
        .iter()
        .any(|e| e["params"]["url"].as_str().is_some_and(|url| url.ends_with(href)));
    h.close().await;
    Some(began)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_kept_file_is_not_saved_a_second_time_by_the_browser() {
    for href in ["/download", "/map.pdf?attachment"] {
        let Some(began) = download_began(usize::MAX, href).await else { return };
        assert!(!began, "Chrome began its own download of the kept {href}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_refused_file_is_not_saved_by_the_browser() {
    let Some(began) = download_began(10, "/download").await else { return };
    assert!(!began, "Chrome began its own download of the refused file");
}
