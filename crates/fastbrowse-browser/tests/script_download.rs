//! A file the page's own script makes and saves (a canvas or blob export) has no link and changes nothing on screen.
//! The run keeps it, so both the click's receipt and the next look name it.

mod common;
mod dispatch_support;

use common::{Harness, chrome, eval_active, find, harness_on, wait_until};
use dispatch_support::action;
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::Operation;
use fastbrowse_core::page::Action;

const SAVED: &str = "[Saved in this run's downloads: export.png]";

/// A page whose one button saves `export.png`: a canvas export `delay_ms` after the click, or with none, a blob made
/// and saved inside the click itself.
async fn exporting(delay_ms: Option<u32>) -> Option<Harness> {
    let h = harness_on(chrome()?.clone(), Config::default(), SessionOptions::default()).await?;
    h.goto("").await;
    let save = "(blob) => { const link = document.createElement('a'); link.download = 'export.png'; \
                link.href = URL.createObjectURL(blob); link.click(); }";
    let export = match delay_ms {
        Some(delay) => format!("setTimeout(() => document.createElement('canvas').toBlob(save), {delay})"),
        None => "save(new Blob(['png']))".to_owned(),
    };
    let script = format!(
        "document.body.innerHTML = \"<button id='save'>Export</button>\"; const save = {save}; \
         document.getElementById('save').onclick = () => {export};"
    );
    eval_active(h.page.session(), &format!("(() => {{ {script} }})()")).await;
    Some(h)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_file_the_page_script_saves_is_named_to_the_run() {
    let Some(h) = exporting(Some(0)).await else { return };
    let before = h.session.downloads_settled();
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Export")), &obs).await.expect("act");
    let session = &h.session;
    wait_until(move || async move { session.downloads_settled() > before }, 10.0).await;
    let seen = [h.observe().await, h.observe().await];
    h.close().await;
    for look in seen {
        assert!(look.viewport_text.contains(SAVED), "{}", look.viewport_text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_the_receipt_of_a_click_that_saves_a_file_names_it() {
    let Some(h) = exporting(None).await else { return };
    let obs = h.observe().await;
    let result = h.page.act(&action(Operation::Click, find(&obs, "Export")), &obs).await.expect("act");
    h.close().await;
    let detail = result.detail.unwrap_or_default();
    assert!(detail.contains("export.png"), "the click's receipt does not name the file: {detail:?}");
    assert!(result.page_changed, "a saved file is what the click did");
}

/// An export that finishes after the click's receipt is named by the action it lands during, and on the look after.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_slow_export_is_named_once_it_lands() {
    let Some(h) = exporting(Some(3000)).await else { return };
    let before = h.session.downloads_settled();
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, "Export")), &obs).await.expect("act");
    let early = h.observe().await;
    assert!(!early.viewport_text.contains("export.png"), "the export landed before the look: make it slower");
    let waited = h.page.wait(&Action::new(Operation::Wait), &early, 8.0).await.expect("wait");
    let session = &h.session;
    wait_until(move || async move { session.downloads_settled() > before }, 10.0).await;
    let seen = h.observe().await;
    h.close().await;
    assert!(seen.viewport_text.contains(SAVED), "{}", seen.viewport_text);
    let detail = waited.detail.unwrap_or_default();
    assert!(detail.contains("export.png"), "the wait it landed during does not name it: {detail:?}");
}
