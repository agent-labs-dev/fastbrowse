//! The session records every file a page offers to save, however it was made, and which of them the run's input saved.

mod common;
mod dispatch_support;

use std::time::Instant;

use common::{Harness, chrome, eval_active, find, harness_on, wait_until};
use dispatch_support::action;
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::Operation;
use fastbrowse_core::page::Saved;

/// A page whose body is `body`, with `save(name)` to save a small blob under that name as a page's script does.
async fn page(body: &str) -> Option<Harness> {
    let h = harness_on(chrome()?.clone(), Config::default(), SessionOptions::default()).await?;
    h.goto("").await;
    let script = format!(
        "document.body.innerHTML = {}; window.save = (name) => {{ const link = document.createElement('a'); \
         link.download = name; link.href = URL.createObjectURL(new Blob(['png'])); link.click(); }};",
        serde_json::Value::from(body)
    );
    eval_active(h.page.session(), &format!("(() => {{ {script} }})()")).await;
    Some(h)
}

async fn click(h: &Harness, label: &str) -> fastbrowse_core::page::ActResult {
    let obs = h.observe().await;
    h.page.act(&action(Operation::Click, find(&obs, label)), &obs).await.expect("act")
}

async fn settled(h: &Harness, count: u32) {
    let session = &h.session;
    wait_until(move || async move { session.downloads_settled() >= count }, 10.0).await;
}

fn told(h: &Harness) -> Vec<(String, Saved)> {
    h.session.downloads().into_iter().map(|download| (download.name, download.outcome)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_file_saved_by_the_click_is_progress_and_the_same_file_again_is_not() {
    let Some(h) = page("<button onclick=\"save('export.png')\">Export</button>").await else { return };
    let first = click(&h, "Export").await;
    settled(&h, 1).await;
    let second = click(&h, "Export").await;
    settled(&h, 2).await;
    let downloads = told(&h);
    h.close().await;
    assert!(first.page_changed, "a new file is what the click did");
    assert!(!second.page_changed, "saving an identical file again must not renew progress");
    assert_eq!(downloads, [("export.png".into(), Saved::Kept), ("export.png".into(), Saved::Again)]);
}

/// Chrome left to itself drops the second file a page saves without asking, and announces nothing for it.
#[tokio::test(flavor = "multi_thread")]
async fn test_every_file_one_click_saves_is_recorded() {
    let Some(h) = page("<button onclick=\"save('one.png'); save('two.png')\">Export</button>").await else { return };
    click(&h, "Export").await;
    settled(&h, 2).await;
    let mut names: Vec<String> = told(&h).into_iter().map(|(name, _)| name).collect();
    names.sort();
    h.close().await;
    assert_eq!(names, ["one.png", "two.png"]);
}

/// A slow file from one click lands while a second click is saving a copy of a file already kept: the first click's
/// file is not the second's progress.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_earlier_clicks_slow_file_is_not_a_later_clicks_progress() {
    let body = "<a download href='/files/slow.zip?after=2700'>Slow export</a> \
                <a download href='/files/again.zip?after=1100'>Copy</a>";
    let Some(h) = page(body).await else { return };
    click(&h, "Copy").await;
    settled(&h, 1).await;
    click(&h, "Slow export").await;
    assert_eq!(h.session.downloads_settled(), 1, "the slow file is still on its way");
    let second = click(&h, "Copy").await;
    settled(&h, 3).await;
    let downloads = told(&h);
    h.close().await;
    assert_eq!(downloads.len(), 3, "{downloads:?}");
    assert!(!second.page_changed, "the copy saved nothing new: {downloads:?}");
}

/// The page saves on its own while the run clicks something else: the file is recorded, and the click did nothing.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_file_the_page_saves_by_itself_is_not_the_clicks_progress() {
    let body = "<button onclick=\"\">Idle</button><a href='#' onclick='return false'>Stay</a>";
    let Some(h) = page(body).await else { return };
    let obs = h.observe().await;
    eval_active(h.page.session(), "setTimeout(() => save('timer.png'))").await;
    settled(&h, 1).await;
    let result = h.page.act(&action(Operation::Click, find(&obs, "Idle")), &obs).await.expect("act");
    let downloads = told(&h);
    h.close().await;
    assert!(!result.page_changed);
    assert_eq!(downloads, [("timer.png".into(), Saved::Kept)]);
}

/// A canvas export finishes after the click's own task, so nothing says the click made it. It is recorded all the same.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_later_export_is_recorded_when_it_lands() {
    let body = "<button onclick=\"window.go = () => document.createElement('canvas').toBlob(() => save('late.png'))\">\
                Export</button>";
    let Some(h) = page(body).await else { return };
    click(&h, "Export").await;
    assert_eq!(h.session.downloads_settled(), 0);
    eval_active(h.page.session(), "go()").await;
    settled(&h, 1).await;
    let downloads = told(&h);
    h.close().await;
    assert_eq!(downloads, [("late.png".into(), Saved::Kept)]);
}

/// The input watch reports the link's address and the file arrives from another: left at the first, the download
/// counted as still on its way, and later waits sat out their whole timeout.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_redirected_download_leaves_nothing_to_wait_for() {
    let Some(h) = page("<a download href='/moved-download'>Fetch file</a>").await else { return };
    let result = click(&h, "Fetch file").await;
    settled(&h, 1).await;
    let asked = Instant::now();
    assert!(!h.session.download_settled(1, 30.0).await);
    let waited = asked.elapsed();
    h.close().await;
    assert!(result.page_changed, "a redirected file is still the click's");
    assert!(waited.as_secs() < 5, "waited {waited:?} for a download that had landed");
}
