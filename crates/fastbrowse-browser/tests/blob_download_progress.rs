//! Re-exporting the same bytes through a fresh object URL must not renew the run's progress budget.

mod common;
mod lifecycle_support;

use fastbrowse_browser::testing;
use lifecycle_support::{FakeChrome, Reply};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn test_exporting_the_same_blob_through_a_new_url_is_not_new_progress() {
    let fake = FakeChrome::start().await;
    let session = fake.session(fake.connection()).await;
    testing::dispatch(
        &session,
        "Runtime.executionContextCreated",
        json!({"context": {"id": 7, "uniqueId": "u7", "auxData": {"isDefault": true, "frameId": "main"}}}),
        Some("session"),
    );
    // Export handlers commonly call URL.createObjectURL(new Blob(...)) on each click. Chrome gives each
    // invocation a different UUID even when the exported filename and content are unchanged.
    for (index, uuid) in ["first-object", "second-object"].into_iter().enumerate() {
        let before = session.downloads_settled();
        fake.fail("Runtime.evaluate", Reply::Result(json!({"result": {"objectId": "blob"}})));
        fake.queue(
            "Runtime.callFunctionOn",
            [
                json!({"result": {"value": {"size": 8, "type": "text/plain"}}}),
                json!({"result": {"value": "YmxvYmZpbGU="}}),
            ],
        );
        testing::dispatch(
            &session,
            "Page.downloadWillBegin",
            json!({"guid": format!("g{index}"), "url": format!("blob:https://example.test/{uuid}"),
                   "suggestedFilename": "report.txt", "frameId": "main"}),
            Some("session"),
        );
        assert!(session.download_settled(before, 3.0).await);
        testing::settle_background(&session).await;
        assert_eq!(session.artifacts().len(), index + 1);
        if index == 1 {
            assert!(
                session.repeated_download(before),
                "the same export saved twice is repeated evidence even though its object URL changed"
            );
        }
    }
    session.close().await.unwrap();
}
