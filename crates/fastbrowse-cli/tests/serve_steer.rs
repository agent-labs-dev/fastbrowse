//! `run/steer` over the serve protocol: the person's text reaches the run, and only the run it is for.

mod common;

use std::sync::{Arc, Mutex};

use common::{Call, browser_event, result, run_params, runner, serving, settings};
use fastbrowse_cli::runner::Runner;
use fastbrowse_core::models::{RunResult, Status};
use serde_json::json;
use tokio::sync::Notify;

/// Stands where the agent does: it waits to be told the run may read its inbox, then answers with what it read.
fn reading(go: Arc<Notify>, read: Arc<Mutex<Vec<(String, String)>>>) -> Arc<dyn Runner> {
    runner(move |args: Call| {
        let (go, read) = (go.clone(), read.clone());
        async move {
            (args.host.on_event.as_ref().unwrap())(browser_event(None, None)).await;
            args.host.cancel.guard(go.notified()).await?;
            let inbox = args.host.steer.as_ref().expect("a run is given an inbox");
            while let Ok(steer) = inbox.lock().unwrap().try_recv() {
                read.lock().unwrap().push((steer.steer_id, steer.text));
            }
            Ok(RunResult { answer: Some("read".into()), ..result(Status::Complete) })
        }
    })
}

#[tokio::test]
async fn test_text_sent_to_the_active_run_reaches_its_inbox_in_order_under_its_steer_id() {
    let (go, read) = (Arc::new(Notify::new()), Arc::new(Mutex::new(Vec::new())));
    let mut client = serving(reading(go.clone(), read.clone()), settings());
    let run = client.call("run", Some(run_params("run-1", json!({}))));
    client.asked_event().await;
    for (id, text) in [("s1", "use the blue one"), ("s2", "and skip the gift wrap")] {
        let reply = client.request("run/steer", Some(json!({"run_id": "run-1", "steer_id": id, "text": text}))).await;
        assert_eq!(reply["result"], json!(null), "{reply}");
    }
    go.notify_one();
    assert_eq!(client.reply(run).await["result"]["status"], "complete");
    assert_eq!(
        *read.lock().unwrap(),
        [("s1".to_string(), "use the blue one".to_string()), ("s2".into(), "and skip the gift wrap".into())]
    );
}

#[tokio::test]
async fn test_text_for_a_run_that_is_not_active_is_refused() {
    let (go, read) = (Arc::new(Notify::new()), Arc::new(Mutex::new(Vec::new())));
    let mut client = serving(reading(go.clone(), read.clone()), settings());
    let idle = client.request("run/steer", Some(json!({"run_id": "run-1", "steer_id": "s1", "text": "hi"}))).await;
    assert_eq!(idle["error"]["code"], -32602, "{idle}");
    let run = client.call("run", Some(run_params("run-1", json!({}))));
    client.asked_event().await;
    let other = client.request("run/steer", Some(json!({"run_id": "run-2", "steer_id": "s1", "text": "hi"}))).await;
    assert_eq!(other["error"]["code"], -32602, "{other}");
    go.notify_one();
    client.reply(run).await;
    assert!(read.lock().unwrap().is_empty());
}
