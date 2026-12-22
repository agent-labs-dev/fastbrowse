mod common;

use common::{control, eval_active, harness, harness_with, turn};
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_core::config::Config;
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
/// read and its fingerprint threw with it and ended every read of mytravel.state.gov (#1780). Only the page's world has
/// that proxy, so the frame is read as any other.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_whose_document_is_a_revoked_proxy_is_still_read() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<button>Outside</button><iframe class="sandbox"></iframe>';
          document.querySelector('iframe').contentDocument.body.innerHTML = '<button>Inside the sandbox</button>';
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
    assert!(labels.contains(&"Inside the sandbox"), "{labels:?}");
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

/// Salesforce's sandbox makes a hidden same-origin frame, points every global of its window at the page's own, and
/// reopens its document, which drops the window's listeners. The run's script for the page's world was found by a global,
/// so marking the frame reached the page's script instead: the frame was never read, and the page lost its listener
/// reader (#1780).
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_whose_globals_are_the_pages_is_still_read() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<div id="outside">Outside</div><iframe sandbox="allow-same-origin allow-scripts"></iframe>';
          document.querySelector('#outside').addEventListener('click', () => {});
          const frame = document.querySelector('iframe').contentWindow;
          for (const key of Reflect.ownKeys(frame)) {
            if (Object.getOwnPropertyDescriptor(frame, key).configurable && key in window)
              Object.defineProperty(frame, key, { configurable: true, get: () => window[key], set: value => { window[key] = value; } });
          }
          frame.document.open();
          frame.document.write('<div id="inside">Inside the sandbox</div>');
          frame.document.close();
          frame.document.querySelector('#inside').addEventListener('click', () => {});
        })()"##,
    )
    .await;
    let observation = h.page.observe().await.expect("observe a frame whose globals are the page's");
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Outside"), "{labels:?}");
    assert!(labels.contains(&"Inside the sandbox"), "{labels:?}");
    h.close().await;
}

/// A custom element whose field sits in its own shadow root and whose class answers for the field's value, as a design
/// system's text field does. Only the page's world has that class, so the check after a fill read no value from the
/// element and reported a fill that went in as one the field did not keep; and a refill, finding no `select` either,
/// selected nothing in the field and added to its text.
#[tokio::test(flavor = "multi_thread")]
async fn a_custom_elements_field_takes_a_fill_and_a_refill() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    for mode in ["open", "closed"] {
        h.goto("/icons.html").await;
        let script = r##"(() => {
          customElements.define('x-field', class extends HTMLElement {
            constructor() {
              super();
              this.root = this.attachShadow({ mode: 'MODE', delegatesFocus: true });
              this.root.innerHTML = '<input style="width:190px">';
            }
            get value() { return this.root.querySelector('input').value; }
            set value(value) { this.root.querySelector('input').value = value; }
          });
          document.body.innerHTML = '<x-field role="textbox" tabindex="0" aria-label="Name" style="display:block;width:200px;height:30px"></x-field>';
        })()"##;
        eval_active(&h.session, &script.replace("MODE", mode)).await;
        for text in ["Ada", "Grace"] {
            let observation = h.observe().await;
            let target = observation.controls.iter().find(|c| c.label == "Name" && c.role == "textbox").expect("field");
            let action =
                Action { target_id: Some(target.id.clone()), text: Some(text.into()), ..Action::new(Operation::Fill) };
            let result = h.page.act(&action, &observation).await.expect("fill a custom element");
            let value = eval_active(&h.session, "document.querySelector('x-field').value").await;
            assert_eq!(value, text, "{mode}: {result:?}");
            assert_eq!(result.outcome, StepOutcome::Executed, "{mode}: {result:?}");
        }
    }
    h.close().await;
}

/// An editing host is judged by the text it shows, and its class may call anything `value`: the HTML it holds, what it
/// held when last left, a number, a method. A fill that went in was reported as one the field did not keep, or threw.
/// The same hosts refusing the text are still told as not having kept it.
#[tokio::test(flavor = "multi_thread")]
async fn an_editing_hosts_fill_is_checked_against_its_text_whatever_its_class_calls_value() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    let mut wrong = Vec::new();
    for value in [
        "get value() { return this.innerHTML; }",
        "get value() { return this.left ?? ''; }",
        "get value() { return 7; }",
        "value() { return this.innerText; }",
        "get value() { return this.innerText; }",
    ] {
        for refuses in [false, true] {
            h.goto("/icons.html").await;
            let script = r##"(() => {
              customElements.define('x-editor', class extends HTMLElement {
                connectedCallback() {
                  this.addEventListener('blur', () => { this.left = this.innerText; });
                  if (REFUSES) this.addEventListener('beforeinput', event => event.preventDefault());
                }
                VALUE
              });
              document.body.innerHTML = '<x-editor contenteditable role="textbox" aria-label="Note" style="display:block;width:200px;height:30px"></x-editor>';
            })()"##;
            eval_active(&h.session, &script.replace("VALUE", value).replace("REFUSES", &refuses.to_string())).await;
            let observation = h.observe().await;
            let target = control(&observation, "Note");
            let action = Action {
                target_id: Some(target.id.clone()),
                text: Some("Ada & Co".into()),
                ..Action::new(Operation::Fill)
            };
            let result = h.page.act(&action, &observation).await;
            let told = format!("{value}, refuses {refuses}: {result:?}");
            let text = eval_active(&h.session, "document.querySelector('x-editor').innerText.trim()").await;
            assert_eq!(text, if refuses { "" } else { "Ada & Co" }, "{told}");
            if result.is_err() || result.is_ok_and(|result| (result.outcome == StepOutcome::Executed) == refuses) {
                wrong.push(told);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    h.close().await;
}

/// A custom element's class can be the one place its checked state shows. Read from the run's world it was always
/// undefined, so switching it left the page's fingerprint as it was and the click read as having changed nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_custom_elements_checked_state_is_part_of_the_fingerprint() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          customElements.define('x-switch', class extends HTMLElement {
            #on = false;
            get checked() { return this.#on; }
            set checked(on) { this.#on = on; }
          });
          document.body.innerHTML = '<x-switch role="switch" tabindex="0" style="display:block;width:40px;height:20px"></x-switch>';
        })()"##,
    )
    .await;
    let before = h.page.fingerprint().await.expect("fingerprint");
    assert_eq!(h.page.fingerprint().await.expect("fingerprint"), before);
    eval_active(&h.session, "document.querySelector('x-switch').checked = true").await;
    assert_ne!(h.page.fingerprint().await.expect("fingerprint"), before);
    h.close().await;
}

/// A checked or selected state belongs to an element, not to its name: a page can give it to one element of a class and
/// not another, or only once the element is used. One answer kept for every element of the name left the later change out
/// of the fingerprint.
#[tokio::test(flavor = "multi_thread")]
async fn a_choice_state_one_custom_element_gains_later_is_part_of_the_fingerprint() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    let mut missed = Vec::new();
    for property in ["checked", "selected"] {
        h.goto("/icons.html").await;
        eval_active(
            &h.session,
            r##"(() => {
              customElements.define('x-item', class extends HTMLElement {});
              document.body.innerHTML = '<x-item>Group</x-item>'
                + '<x-item id="pick" role="checkbox" tabindex="0" style="display:block;width:100px;height:30px">Pick</x-item>';
            })()"##,
        )
        .await;
        h.observe().await;
        let mut before = h.page.fingerprint().await.expect("fingerprint");
        for state in [true, false] {
            eval_active(&h.session, &format!("document.querySelector('#pick').{property} = {state}; true")).await;
            h.observe().await;
            let after = h.page.fingerprint().await.expect("fingerprint");
            if after == before {
                missed.push(format!("{property} = {state}"));
            }
            before = after;
        }
    }
    assert!(missed.is_empty(), "{missed:?}");
    h.close().await;
}

/// The page's world answers in JSON, and `JSON.stringify` calls any `toJSON` the page defines. One on arrays turned the
/// list of event types into a string, where a search for `click` finds `dblclick`, so text that listens only for a
/// double click was offered as a button.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_defines_to_json_does_not_change_what_an_element_listens_for() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          document.body.innerHTML = '<span id="cart">Open cart</span><hr><span id="words">Plain words</span>';
          document.querySelector('#cart').addEventListener('click', () => {});
          document.querySelector('#words').addEventListener('dblclick', () => {});
          Array.prototype.toJSON = function () { return `[${[].map.call(this, x => JSON.stringify(x)).join()}]`; };
        })()"##,
    )
    .await;
    for _ in 0..2 {
        let observation = h.observe().await;
        let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
        assert!(labels.contains(&"Open cart"), "{labels:?}");
        assert!(!labels.contains(&"Plain words"), "{labels:?}");
        // A changed page is read afresh, the second time through the question that asks about every element together.
        eval_active(&h.session, "document.body.append('more')").await;
    }
    h.close().await;
}

/// The run's question is an event with a secret name, and the page's own getters run while it is answered, where
/// `window.event` is the event being handled: a page could read the name there and ask questions of its own. A value
/// JSON cannot carry threw out of the answer as an error of the page's.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_getter_learns_nothing_of_the_question_that_reads_it() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          window.seen = [];
          window.errors = [];
          window.addEventListener('error', event => window.errors.push(event.message));
          const look = () => window.seen.push(window.event?.type ?? '');
          customElements.define('x-count', class extends HTMLElement {
            get value() { look(); return 1n; }
          });
          Object.prototype.toJSON = function () { look(); return this; };
          document.body.innerHTML = '<x-count role="textbox" tabindex="0" aria-label="Count" style="display:block;width:90px;height:30px"></x-count>';
        })()"##,
    )
    .await;
    let observation = h.observe().await;
    assert_eq!(control(&observation, "Count").value, None);
    let seen = eval_active(&h.session, "window.seen.join('|') + '#' + window.seen.length").await;
    let seen = seen.as_str().expect("what the getters saw");
    let (names, count) = seen.rsplit_once('#').expect("count");
    assert_ne!(count, "0", "the page's getter never ran");
    assert!(names.chars().all(|c| c == '|'), "{names}");
    assert_eq!(eval_active(&h.session, "window.errors.join()").await, "");
    h.close().await;
}

/// What the page's world keeps for the run is looked up by name, and a name it has not set yet was answered by the
/// page's `Object.prototype`: a value there stood for Chrome's listener API, so no listener was ever read, and a setter
/// there was handed that API.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_neither_blocks_nor_receives_the_listener_api() {
    let _turn = turn().await;
    let Some(h) = harness().await else { return };
    let mut wrong = Vec::new();
    for inherited in [
        "Object.prototype.listeners = null",
        "Object.prototype.listeners = () => ({})",
        "Object.defineProperty(Object.prototype, 'listeners', { set(value) { window.got.push(typeof value); } })",
        "Object.defineProperty(Object.prototype, 'value', { get() { return 1; }, set(value) { window.got.push(typeof value); } })",
        "Object.defineProperty(window, 'getEventListeners', { configurable: true, get() { window.got.push('read'); } })",
    ] {
        h.goto("/icons.html").await;
        let script = r##"(() => {
          window.got = [];
          document.body.innerHTML = '<span id="cart">Open cart</span>';
          document.querySelector('#cart').addEventListener('click', () => {});
          INHERITED;
        })()"##;
        eval_active(&h.session, &script.replace("INHERITED", inherited)).await;
        let observation = h.observe().await;
        let got = eval_active(&h.session, "window.got.join()").await;
        // A page that defines the global itself answers for its own elements.
        let own = inherited.contains("getEventListeners");
        let found = observation.controls.iter().any(|control| control.label == "Open cart");
        if got != "" || !(found || own) {
            wrong.push(format!("{inherited}: got {got}, control found {found}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    h.close().await;
}

/// A page's own `getEventListeners` was called as a method of what its world keeps for the run, so it got that object
/// as `this`, and the built-in collections there looked their methods up on prototypes the page can replace.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_function_is_never_handed_what_its_world_keeps_for_the_run() {
    let _turn = turn().await;
    // The cookie banner script runs in the page's world too, on the page's own collections.
    let options = SessionOptions { refuse_cookie_banners: false, ..SessionOptions::default() };
    let Some(h) = harness_with(Config::default(), options).await else { return };
    h.goto("/icons.html").await;
    eval_active(
        &h.session,
        r##"(() => {
          window.calls = 0;
          window.handed = [];
          window.getEventListeners = function () {
            'use strict';
            window.calls++;
            if (this !== undefined && this !== window) window.handed.push('getEventListeners');
            return { click: [{}] };
          };
          document.body.innerHTML = '<button id="cart">Open cart</button>';
          const { port1, port2 } = new MessageChannel();
          port1.onmessage = () => { document.body.append('delivered'); };
          document.querySelector('#cart').addEventListener('click', () => {
            port2.postMessage(1);
            clearTimeout(setTimeout(() => {}, 50));
            requestAnimationFrame(() => setTimeout(() => { document.body.append('drawn'); }, 5));
          });
          for (const type of [Map, Set, WeakMap, Array]) {
            for (const name of Object.getOwnPropertyNames(type.prototype)) {
              const native = Object.getOwnPropertyDescriptor(type.prototype, name).value;
              if (typeof native !== 'function' || name === 'constructor') continue;
              type.prototype[name] = function (...given) {
                window.handed[window.handed.length] = `${type.name}.${name}`;
                return Reflect.apply(native, this, given);
              };
            }
          }
        })()"##,
    )
    .await;
    let observation = h.observe().await;
    let action =
        Action { target_id: Some(control(&observation, "Open cart").id.clone()), ..Action::new(Operation::Click) };
    let result = h.page.act(&action, &observation).await.expect("click");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    h.observe().await;
    let text = eval_active(&h.session, "document.body.innerText").await;
    let text = text.as_str().expect("the page's text");
    assert!(text.contains("delivered") && text.contains("drawn"), "{text}");
    let handed = "`${window.calls > 0} ${JSON.stringify(window.handed)}`";
    assert_eq!(eval_active(&h.session, handed).await, "true []");
    h.close().await;
}
