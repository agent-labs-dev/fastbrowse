mod common;

use common::{control, eval_active, harness, turn};
use fastbrowse_core::models::{Operation, StepOutcome};
use fastbrowse_core::page::Action;

/// Salesforce's LWC synthetic shadow replaces `Node.prototype.getRootNode`, and its replacement returns null for a node
/// whose owner it lost track of; its `MutationObserver.prototype.observe` then reads a field off that null. Every read
/// of mytravel.state.gov ended in a JavaScriptError there (#1780). The page here replaces both the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_whose_get_root_node_returns_null_is_still_read() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<div class="owned"><button>Schedule appointment</button><a href="#more">Read more</a></div>';
          const nativeRoot = Node.prototype.getRootNode;
          Node.prototype.getRootNode = function (options) {
            return this.closest?.('.owned') || this.parentElement?.closest('.owned') ? null : nativeRoot.call(this, options);
          };
          const nativeObserve = MutationObserver.prototype.observe;
          MutationObserver.prototype.observe = function (target, options) {
            target.$$lwcNodeObservers$$ ||= [];
            return nativeObserve.call(this, target, options);
          };
        })()"##,
    )
    .await;
    let observation = h.page.observe().await.expect("observe a page whose getRootNode returns null");
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Schedule appointment"), "{labels:?}");
    assert!(labels.contains(&"Read more"), "{labels:?}");
    h.close().await;
}

/// Salesforce's sandbox frame has no `src`, and its window answers `frameElement` with null to the parent that reads it.
/// The read followed that null to the frame's owner and ended every read of mytravel.state.gov (#1780).
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_whose_window_hides_its_frame_element_is_still_read() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<button>Outside</button><iframe></iframe>';
          const frame = document.querySelector('iframe');
          frame.contentDocument.body.innerHTML = '<button>Inside the sandbox</button>';
          Object.defineProperty(frame.contentWindow, 'frameElement', { get: () => null });
        })()"##,
    )
    .await;
    let observation = h.page.observe().await.expect("observe a frame that hides its frame element");
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Outside"), "{labels:?}");
    assert!(labels.contains(&"Inside the sandbox"), "{labels:?}");
    h.close().await;
}

/// Salesforce's sandbox hands out a frame's `contentDocument` as a proxy it has revoked, so any read of it throws; the
/// read and its fingerprint threw with it and ended every read of mytravel.state.gov (#1780). Such a frame is one the
/// read cannot see into, as a cross-origin frame is.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_whose_document_is_a_revoked_proxy_is_left_out() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<button>Outside</button><iframe class="sandbox"></iframe>';
          const { proxy, revoke } = Proxy.revocable({}, {});
          revoke();
          const native = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, 'contentDocument');
          Object.defineProperty(HTMLIFrameElement.prototype, 'contentDocument', {
            configurable: true,
            get() { return this.classList.contains('sandbox') ? proxy : native.get.call(this); },
          });
        })()"##,
    )
    .await;
    let observation = h.page.observe().await.expect("observe a frame whose document is a revoked proxy");
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Outside"), "{labels:?}");
    assert!(h.page.fingerprint().await.is_ok(), "the fingerprint read the revoked document");
    let capture = h.page.capture().await.expect("capture a frame whose document is a revoked proxy");
    assert!(capture.text.contains("Outside"), "{}", capture.text);
    h.close().await;
}

/// Salesforce's LWC replaces `Node.prototype.contains` with one that checks which component owns each node, and a node
/// it lost track of has no owner to read. The read and a click's checks call `contains` throughout (#1780). The page
/// here replaces it with one that throws for the nodes it owns.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_whose_contains_throws_is_still_read_and_clicked() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<div class="owned"><h2>Appointments</h2><button onclick="this.textContent = \'Scheduled\'">Schedule appointment</button></div>';
          const native = Node.prototype.contains;
          Node.prototype.contains = function (other) {
            if (this.closest?.('.owned') || other?.parentElement?.closest('.owned')) return null.owner;
            return native.call(this, other);
          };
        })()"##,
    )
    .await;
    let observation = h.page.observe().await.expect("observe a page whose contains throws");
    let target = control(&observation, "Schedule appointment");
    let action = Action { target_id: Some(target.id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&action, &observation).await.expect("click on a page whose contains throws");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert!(h.page.observe().await.expect("observe").controls.iter().any(|c| c.label == "Scheduled"));
    h.close().await;
}
