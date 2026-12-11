//! The public Rust crate exposes the types needed to approve and steer a run.

use std::sync::Arc;

use fastbrowse::{Approval, AuthorizeRequest, Host, Steering};

#[test]
fn a_rust_embedder_can_build_the_persons_host() {
    let steering = Steering::default();
    let host = Host {
        approve: Some(Arc::new(|request: AuthorizeRequest| {
            assert!(!request.target.is_empty());
            Box::pin(async { Approval::Approved })
        })),
        steer: Some(steering.inbox()),
        ..Host::default()
    };
    assert!(host.approve.is_some());
    assert!(steering.send("s1".into(), "Prefer blue".into()));
}
