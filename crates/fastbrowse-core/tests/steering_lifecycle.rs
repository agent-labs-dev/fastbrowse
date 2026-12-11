//! Once the run drops its inbox, the person's handle must reject further text.

use fastbrowse_core::models::Steering;

#[test]
fn sending_after_the_run_drops_its_inbox_returns_false() {
    let steering = Steering::default();
    let inbox = steering.inbox();
    assert!(steering.send("s1".into(), "Prefer blue".into()));
    assert_eq!(inbox.lock().unwrap().try_recv().unwrap().text, "Prefer blue");
    drop(inbox);
    assert!(
        !steering.send("s2".into(), "The run is over".into()),
        "no run owns an inbox any more, so there is nobody to read this steer"
    );
}
