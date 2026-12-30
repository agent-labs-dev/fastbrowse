//! Pointer handlers can invalidate a target before its press or replace an editor before typing.
//!
//! A parametrized Python test is one Rust test that runs each case on a fresh session, in pytest's order.

mod common;
mod dispatch_support;

use std::time::Duration;

use common::{eval_read, eval_read_in, eval_value, find, harness, harness_with, js, observe_until, sites, wait_until};
use dispatch_support::{PROXY_ERROR, action, eval_active, failing_proxy, fill, unanswering_proxy};
use fastbrowse_browser::error::BrowserError;
use fastbrowse_browser::page::scripts::UNCOVER_JS;
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_browser::testing;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{Operation, StepOutcome};
use fastbrowse_core::page::{Action, DragPath, DragPoint};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread")]
async fn observes_the_receiving_document_when_an_inlined_iframe_reloads() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        r#"const f = document.createElement('iframe'); f.id = 'reload-frame';
           f.srcdoc = '<form><button>First submit</button></form>'; document.body.append(f);"#,
    )
    .await;
    let before = observe_until(&h.page, "First submit").await;
    eval_active(
        &h.page,
        r#"document.querySelector('#reload-frame').srcdoc = '<form><button>Second submit</button></form>'"#,
    )
    .await;
    let after = observe_until(&h.page, "Second submit").await;

    let first = find(&before, "First submit");
    let second = find(&after, "Second submit");
    assert_eq!(before.document_key, after.document_key);
    assert!(first.frame_id.is_some());
    assert_eq!(first.frame_id, second.frame_id);
    assert!(first.frame_document_key.is_some());
    assert!(second.frame_document_key.is_some());
    assert_ne!(first.frame_document_key, second.frame_document_key);
    assert_ne!(first.form_id, second.form_id);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_screenshot_glance_preserves_action_guards() {
    for change_target in [false, true] {
        let Some(h) = harness().await else { return };
        h.goto("/dispatch.html").await;
        let before = h.observe().await;
        let target = find(&before, "One way").clone();
        eval_active(
            &h.page,
            if change_target {
                "document.querySelector('#target').textContent = 'Another choice'"
            } else {
                "document.title = 'A new clock reading'"
            },
        )
        .await;
        let fresh = h.page.glance().await.expect("glance");
        assert_ne!(before.page_key, fresh.page_key);
        assert_eq!(
            h.page.redrawn(&before, 0.0, Some(&target.id)).await.expect("redraw check"),
            change_target,
            "a glance must preserve the redraw baseline"
        );
        let scroll = h.page.act(&Action::new(Operation::Scroll), &before).await.expect("scroll");
        assert_ne!(scroll.outcome, StepOutcome::Stale, "{scroll:?}");
        let result = h.page.act(&action(Operation::Click, &target), &before).await.expect("act");
        assert_eq!(
            result.outcome,
            if change_target { StepOutcome::Stale } else { StepOutcome::Executed },
            "{result:?}"
        );
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_click_uses_an_exposed_point_but_never_passes_through_a_cover() {
    // Flight rows had a covered centre even when another part of the same control was exposed.
    for nested in ["document", "shadow", "iframe"] {
        for covered in [false, true] {
            let case = format!("nested={nested} covered={covered}");
            let Some(h) = harness().await else { return };
            h.goto("/dispatch.html").await;
            if nested == "iframe" {
                eval_active(
                    &h.page,
                    // Padded, since a frame's document starts inside its padding as well as its border.
                    "document.body.innerHTML = '<iframe width=700 height=300 style=padding:30px src=/dispatch.html></iframe>'",
                )
                .await;
                observe_until(&h.page, "One way").await;
            }
            let root = match nested {
                "document" => "document",
                "iframe" => "document.querySelector('iframe').contentDocument",
                _ => "document.body.appendChild(document.createElement('div')).attachShadow({mode: 'open'})",
            };
            let script = format!(
                "window.fixtureRoot = {root}; {}const cover = fixtureRoot.querySelector('#cover'); \
                 cover.style.display = 'block'; {}window.clickedAt = null; \
                 fixtureRoot.querySelector('#target').addEventListener('click', \
                 e => window.clickedAt = [e.clientX, e.clientY]);",
                if nested == "shadow" {
                    "fixtureRoot.append(...document.querySelectorAll('style, #target, #decoy, #cover')); "
                } else {
                    ""
                },
                if covered { "" } else { "cover.style.cssText += 'left:130px;top:90px;width:40px;height:20px'; " },
            );
            eval_active(&h.page, &script).await;
            let before = h.observe().await;
            let target = find(&before, "One way").clone();
            let result = h.page.act(&action(Operation::Click, &target), &before).await.expect("act");
            let point = eval_active(&h.page, "window.clickedAt").await;
            let after = h.observe().await;
            if covered {
                assert!(result.outcome == StepOutcome::Covered && !result.page_changed, "{case}: {result:?}");
                assert_eq!(point, Value::Null, "{case}");
                assert_eq!(find(&after, "One way").selected, Some(false), "{case}");
            } else {
                assert!(result.outcome == StepOutcome::Executed && result.page_changed, "{case}: {result:?}");
                assert_eq!(point, json!([105, 90]), "{case}");
                assert_eq!(find(&after, "One way").selected, Some(true), "{case}");
                // Python also asserts `effect(before, after, target).set_something`; `effects.py` belongs to the
                // agent layer, which is not ported. The selected flip above is the change it reads.
            }
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_exposed_edge_belonging_to_a_nested_control_is_not_the_target() {
    // A covered row whose exposed edges are its own Delete button must not have Delete pressed for it.
    for nested in
        ["<button>Delete</button>", "<label><input type=checkbox>Archive</label>", "<div role=gridcell>Cell</div>"]
    {
        let Some(h) = harness().await else { return };
        h.goto("/dispatch.html").await;
        let script = format!(
            "const row = document.createElement('div'); row.id = 'target'; row.setAttribute('role', 'option'); \
             row.style.cssText = getComputedStyle(document.getElementById('target')).cssText; \
             row.textContent = 'One way'; document.getElementById('target').replaceWith(row); \
             row.insertAdjacentHTML('beforeend', {}); \
             row.lastElementChild.style.cssText = 'position:absolute;inset:0;margin:0'; \
             const cover = document.getElementById('cover'); cover.style.display = 'block'; \
             cover.style.cssText += 'left:130px;top:90px;width:40px;height:20px';",
            js(nested)
        );
        eval_active(&h.page, &script).await;
        let before = h.observe().await;
        let result = h.page.act(&action(Operation::Click, find(&before, "One way")), &before).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Covered, "{nested}");
        assert_eq!(eval_active(&h.page, "window.clicks").await, json!([]), "{nested}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_transparent_checkbox_filling_its_label_is_the_labels_target() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<label style=\"position:relative;display:inline-block;padding:12px\">\
         Direct service<input type=checkbox style=\"opacity:0;position:absolute;inset:0;margin:0\"></label>'; true",
    )
    .await;
    let obs = h.observe().await;
    let result = h.page.act(&action(Operation::Click, find(&obs, "Direct service")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h.page, "document.querySelector('input').checked").await, json!(true));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_hover_target_filling_a_button_does_not_cover_it() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.head.insertAdjacentHTML('beforeend', '<style>.tip{display:none}.face:hover .tip{display:block}\
         </style>'); document.body.innerHTML = '<button onclick=\"window.pressed = (window.pressed || 0) + 1\" \
         style=\"padding:0\"><span class=face style=\"display:block;padding:12px\">Save<span class=tip>\
         <img alt=\"\" width=8 height=8 src=\"data:image/gif;base64,R0lGODlhAQABAAAAACw=\"></span></span></button>'; true",
    )
    .await;
    let obs = h.observe().await;
    let button = obs.controls.iter().find(|c| c.role == "button").expect("a button");
    let result = h.page.act(&action(Operation::Click, button), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(eval_active(&h.page, "window.pressed").await, json!(1));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_transparent_input_hit_must_be_the_input_or_its_own_label() {
    for associated in [false, true] {
        let Some(h) = harness().await else { return };
        h.goto("/todos.html").await;
        eval_active(
            &h.page,
            &format!(
                "const input = document.querySelectorAll('input')[1]; input.id = 'choice'; \
                 const label = input.nextElementSibling; \
                 label.style.cssText = 'position:absolute;inset:0;background:white'; {}",
                if associated { "label.htmlFor = 'choice';" } else { "" }
            ),
        )
        .await;
        let obs = h.observe().await;
        // An associated visible label is the control itself, named by its text; an unassociated one only covers.
        let target = obs
            .controls
            .iter()
            .find(|c| c.context.as_deref() == Some("walk the dog") || c.label == "walk the dog")
            .expect("the walk the dog control");
        let result = h.page.act(&action(Operation::Click, target), &obs).await.expect("act");
        let expected = if associated { StepOutcome::Executed } else { StepOutcome::Covered };
        assert_eq!(result.outcome, expected, "associated={associated}");
        assert_eq!(result.page_changed, associated, "associated={associated}");
        assert_eq!(eval_active(&h.page, "input.checked").await, json!(associated), "associated={associated}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_element_the_page_makes_pressable_is_offered_and_pressed() {
    let Some(h) = harness().await else { return };
    h.goto("/todos.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<a id=more style=cursor:pointer>More</a><div onclick=\"this.title=1\">Handler</div>\
         <div style=cursor:pointer><span>Nested</span></div><a name=top>Named anchor</a>\
         <div style=cursor:pointer>Wrapper <a href=#inner>Inner link</a></div>'; window.pressed = 0; \
         document.getElementById('more').addEventListener('click', () => window.pressed++);",
    )
    .await;
    let obs = h.observe().await;
    let labels: Vec<(&str, &str)> = obs.controls.iter().map(|c| (c.label.as_str(), c.role.as_str())).collect();
    assert_eq!(
        labels,
        [("More", "button"), ("Handler", "button"), ("Nested", "button"), ("Inner link", "link")],
        "the cursor counts where it starts, and a control inside takes the click",
    );
    let more = obs.controls.iter().find(|c| c.label == "More").expect("More");
    let result = h.page.act(&action(Operation::Click, more), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h.page, "window.pressed").await, json!(1));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_visible_clickable_card_is_offered_when_its_hidden_state_is_nested() {
    let Some(h) = harness().await else { return };
    h.goto("/todos.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div id=card style=cursor:pointer><span>Choice card</span><input type=hidden name=choice value=one></div><div id=other style=cursor:pointer><span>Other card</span><button hidden>Hidden action</button></div>'; window.pressed = 0; document.getElementById('card').addEventListener('click', () => window.pressed++);",
    )
    .await;
    let obs = h.observe().await;
    let cards: Vec<_> = obs.controls.iter().filter(|control| control.role == "button").collect();
    assert_eq!(cards.iter().map(|control| control.label.as_str()).collect::<Vec<_>>(), ["Choice card", "Other card"]);

    let result = h.page.act(&action(Operation::Click, cards[0]), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(eval_active(&h.page, "window.pressed").await, json!(1));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_suggestion_list_is_left_behind_but_a_cover_that_stays_is_refused() {
    let list = "<div id=list style=\\'display:none;position:absolute;left:0;top:40px;width:400px;height:200px;background:#eee\\'>Suggestions</div>";
    for (stays, picks) in [(false, false), (true, false), (false, true)] {
        let case = format!("stays={stays} picks={picks}");
        let Some(h) = harness().await else { return };
        h.goto("/todos.html").await;
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = '<form><input aria-label=From aria-autocomplete=list \
                 style=\\'position:absolute;left:0;top:0\\'><input aria-label=To \
                 style=\\'position:absolute;left:0;top:80px\\'></form>{list}'; \
                 const [from, to] = document.querySelectorAll('input'), list = document.getElementById('list'); \
                 from.onfocus = () => list.style.display = 'block'; \
                 from.onblur = () => {{ if (!{stays}) list.style.display = 'none'; }}; \
                 if ({picks}) {{ list.innerHTML = '<button style=\\'pointer-events:none\\'>Pick</button>'; }}"
            ),
        )
        .await;
        let obs = h.observe().await;
        let from = find(&obs, "From").clone();
        assert_eq!(h.page.act(&fill(&from, "10001"), &obs).await.expect("from").outcome, StepOutcome::Executed);
        let obs = h.observe().await;
        let name = if picks { "Pick" } else { "To" };
        let next = find(&obs, name).clone();
        let act = if picks { action(Operation::Click, &next) } else { fill(&next, "96162") };
        let outcome = h.page.act(&act, &obs).await.expect("next").outcome;
        let left = eval_active(&h.page, "document.activeElement.ariaLabel !== 'From'").await;
        assert_eq!(outcome, if stays || picks { StepOutcome::Covered } else { StepOutcome::Executed }, "{case}");
        assert_eq!(left, json!(!picks), "{case}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_link_inside_a_label_does_not_count_as_its_input() {
    // A link filling the label takes the click itself; the input never toggles.
    let Some(h) = harness().await else { return };
    h.goto("/todos.html").await;
    eval_active(
        &h.page,
        "const input = document.querySelectorAll('input')[1]; input.id = 'choice'; \
         input.style.opacity = '1'; const label = input.nextElementSibling; label.htmlFor = 'choice'; \
         label.style.cssText = 'position:absolute;inset:0;background:white'; \
         label.innerHTML = '<a href=\\'#linked\\' style=\\'display:block;height:100%\\'>walk the dog</a>';",
    )
    .await;
    let obs = h.observe().await;
    let target = obs
        .controls
        .iter()
        .find(|c| {
            c.input_type.as_deref() == Some("checkbox")
                && (c.context.as_deref() == Some("walk the dog") || c.label == "walk the dog")
        })
        .expect("the walk the dog checkbox");
    let result = h.page.act(&action(Operation::Click, target), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Covered);
    assert_eq!(eval_active(&h.page, "[input.checked, location.hash]").await, json!([false, ""]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fingerprint_tracks_selection_without_counting_text_field_values() {
    // Checked and selected properties can change without changing any text or DOM attributes.
    for nested in ["document", "shadow", "iframe"] {
        let Some(h) = harness().await else { return };
        h.goto("/todos.html").await;
        let root = match nested {
            "document" => "document.querySelector('div')",
            "shadow" => "document.querySelector('div').attachShadow({mode: 'open'})",
            _ => "document.querySelector('iframe').contentDocument.body",
        };
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = '<div></div><iframe></iframe>'; window.fixtureRoot = {root}; \
                 fixtureRoot.innerHTML = '<input type=checkbox><select multiple><option>First</option>' \
                 + '<option>Second</option></select><button role=switch aria-checked=false>Nonstop only</button>' \
                 + '<button role=option aria-selected=false>One way</button><input type=text>' \
                 + '<button aria-pressed=false>Bold</button>' \
                 + '<button hidden role=tab aria-selected=false>Slide 2</button>';"
            ),
        )
        .await;
        let mut before = h.page.fingerprint().await.expect("fingerprint");
        for change in [
            "fixtureRoot.querySelector('input').checked = true",
            "fixtureRoot.querySelectorAll('option')[1].selected = true",
            "fixtureRoot.querySelector('[role=switch]').setAttribute('aria-checked', 'true')",
            "fixtureRoot.querySelector('[role=option]').setAttribute('aria-selected', 'true')",
            "fixtureRoot.querySelector('[aria-pressed]').setAttribute('aria-pressed', 'true')",
        ] {
            eval_active(&h.page, change).await;
            let after = h.page.fingerprint().await.expect("fingerprint");
            assert_ne!(after, before, "{nested}: {change}");
            before = after;
        }
        eval_active(
            &h.page,
            "fixtureRoot.querySelector('[type=text]').value = 'requests'; \
             fixtureRoot.querySelector('[role=tab]').setAttribute('aria-selected', 'true')",
        )
        .await;
        // Neither a typed value nor a hidden carousel's selection is progress.
        assert_eq!(h.page.fingerprint().await.expect("fingerprint"), before, "{nested}");
        // A toggle button reads as checked while it is pressed.
        assert_eq!(find(&h.observe().await, "Bold").checked, Some(true), "{nested}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_pointer_entry_rechecks_the_target_before_pressing() {
    for mode in ["move", "animate", "cover", "relabel"] {
        let Some(h) = harness().await else { return };
        h.goto(&format!("/dispatch.html?{mode}")).await;
        let obs = h.observe().await;
        let target = find(&obs, "One way");
        let result = h.page.act(&action(Operation::Click, target), &obs).await.expect("act");
        let state =
            eval_active(&h.page, "[presses, clicks, document.getElementById('target').getAttribute('aria-selected')]")
                .await;
        let (presses, clicks, selected) = (&state[0], &state[1], &state[2]);
        if mode == "move" || mode == "animate" {
            assert_eq!(result.outcome, StepOutcome::Executed, "{mode}");
            assert!(presses == clicks && *presses == json!(["target"]), "{mode}: {state}");
            assert_eq!(*selected, json!("true"), "{mode}");
            assert_eq!(eval_active(&h.page, "pressPositions").await, json!([400]), "{mode}");
        } else {
            let expected = if mode == "cover" { StepOutcome::Covered } else { StepOutcome::Stale };
            assert_eq!(result.outcome, expected, "{mode}");
            assert!(presses == clicks && *presses == json!([]), "{mode}: {state}");
            assert_eq!(*selected, json!("false"), "{mode}");
        }
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_target_changed_in_a_pointer_entry_frame_is_never_pressed() {
    for change in ["cover", "relabel", "detach"] {
        for framed in [false, true] {
            let case = format!("change={change} framed={framed}");
            let Some(h) = harness().await else { return };
            h.goto("").await;
            let mut session_id = h.session.active_session_id().expect("active session");
            if framed {
                // Chrome throttles animation frames in offscreen children; this fixture needs its entry frame to run.
                eval_value(&h.session, &session_id, "document.querySelector('iframe').scrollIntoView()").await;
                let obs = observe_until(&h.page, "Frame button").await;
                let frame_id = find(&obs, "Frame button").frame_id.clone().expect("a frame id");
                session_id = h
                    .session
                    .frame_sessions()
                    .into_iter()
                    .find(|(frame, _)| *frame == frame_id)
                    .map(|(_, session)| session)
                    .expect("the frame's session");
            }
            let mutation = match change {
                "cover" => "document.getElementById('cover').style.display = 'block'",
                "relabel" => "e.textContent = 'Delete reservation'",
                _ => "e.replaceWith(e.cloneNode(true))",
            };
            eval_value(
                &h.session,
                &session_id,
                &format!(
                    "document.body.innerHTML = '<button id=target>One way</button><div id=cover \
                     style=\"display:none;position:fixed;inset:0;background:white;z-index:1\"></div>'; \
                     window.presses = 0; document.addEventListener('mousedown', () => window.presses++); \
                     const e = document.getElementById('target'); \
                     e.onpointerenter = () => requestAnimationFrame(() => {{ {mutation}; }});"
                ),
            )
            .await;
            let obs = observe_until(&h.page, "One way").await;
            let result = h.page.act(&action(Operation::Click, find(&obs, "One way")), &obs).await.expect("act");
            let expected = if change == "cover" { StepOutcome::Covered } else { StepOutcome::Stale };
            assert_eq!(result.outcome, expected, "{case}: {:?}", result.detail);
            assert_eq!(eval_value(&h.session, &session_id, "window.presses").await, json!(0), "{case}");
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_into_a_field_that_formats_what_is_typed_landed() {
    // Each page's field is set up by a script; what lands is told by the insert reaching the field as typed, never by
    // the value the page leaves in it (#1604).
    for (typed, setup, expected) in [
        // A mask rewrites the field on its input event, after the insert reached it.
        ("12/34", "e.addEventListener('input', () => { e.value = '12 / 34'; });", StepOutcome::Executed),
        (
            "4242424242424242",
            "e.addEventListener('input', () => { e.value = '4242 4242 4242 4242'; });",
            StepOutcome::Executed,
        ),
        // The browser cut the insert to the field's length: the text did not reach it.
        ("4242", "e.maxLength = 3;", StepOutcome::Failed),
        // The page refused the insert and left the stale value, which holds the typed characters in order.
        (
            "US",
            "e.value = 'United States'; e.addEventListener('beforeinput', ev => ev.preventDefault());",
            StepOutcome::Failed,
        ),
        // The page refused the insert and wrote the text onto the stale value itself.
        (
            "US",
            "e.value = 'United States'; e.addEventListener('beforeinput', ev => { ev.preventDefault(); e.value += 'US'; });",
            StepOutcome::Failed,
        ),
        // A controlled input rejected the edit and put the previous value back: the receipt was seen, the edit was not kept.
        ("abc", "e.value = '100'; e.addEventListener('input', () => { e.value = '100'; });", StepOutcome::Failed),
        // The same for a clear: the field was emptied and its handler restored the old value.
        ("", "e.value = '100'; e.addEventListener('input', () => { e.value = '100'; });", StepOutcome::Failed),
        // A controlled input that keeps a reformatted edit over a previous value lands.
        ("abc", "e.value = '100'; e.addEventListener('input', () => { e.value = 'ABC'; });", StepOutcome::Executed),
        // A native field inside an editing host, or in a document in design mode, is editable as its host is, but what
        // it shows is its value: its innerText is always empty.
        (
            "12345678",
            "document.designMode = 'on'; e.addEventListener('input', () => { e.value = '1234 5678'; });",
            StepOutcome::Executed,
        ),
        (
            "12345678",
            "const host = document.createElement('div'); host.contentEditable = 'true'; document.body.append(host); \
             host.append(e); e.addEventListener('input', () => { e.value = '1234 5678'; });",
            StepOutcome::Executed,
        ),
        // Such a field holds its blank lines as typed ones, where an editing host's text cannot tell them from a margin.
        (
            "one\ntwo",
            "document.body.innerHTML = '<div contenteditable=true><textarea aria-label=Masked></textarea></div>'; \
             const t = document.querySelector('textarea'); t.value = 'one\\n\\ntwo'; \
             t.addEventListener('beforeinput', ev => ev.preventDefault());",
            StepOutcome::Failed,
        ),
    ] {
        let Some(h) = harness().await else { return };
        h.goto("/dispatch.html").await;
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = '<input aria-label=Masked>'; const e = document.querySelector('input'); {setup}"
            ),
        )
        .await;
        let obs = observe_until(&h.page, "Masked").await;
        let result = h.page.act(&fill(find(&obs, "Masked"), typed), &obs).await.expect("act");
        assert_eq!(result.outcome, expected, "{typed} with {setup}: {:?}", result.detail);
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_waits_for_work_scheduled_in_beforeinput() {
    // #1735: TipTap and ProseMirror update their model in beforeinput and debounce the page's change handler
    // after it. When beforeinput was not tracked as the action's input, settle stopped at the quiet window and
    // returned before that timer ran, so Save was still disabled in the next observation and a key press exposed
    // the edit. The timer here is longer than the quiet window so the observation only sees Save enabled when the
    // fill waits for it.
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div contenteditable=\"true\" role=\"textbox\" aria-label=\"Description\" tabindex=\"0\"><p>Old text</p></div><button disabled>Save</button>'; \
         const editor = document.querySelector('[contenteditable]'); const save = document.querySelector('button'); \
         let timer = null; editor.addEventListener('beforeinput', () => { \
           if (timer !== null) clearTimeout(timer); \
           timer = setTimeout(() => { save.disabled = false; }, 500); });",
    )
    .await;
    let before = observe_until(&h.page, "Description").await;
    let filled =
        h.page.act(&fill(find(&before, "Description"), "First line\nSecond line"), &before).await.expect("act");
    assert_eq!(filled.outcome, StepOutcome::Executed, "{:?}", filled.detail);
    let after = h.observe().await;
    let save = find(&after, "Save");
    assert_eq!(save.disabled, None, "the deferred state update ran before the fill returned: {save:?}");
    assert!(save.operations.contains(&Operation::Click), "{save:?}");
    assert_eq!(eval_active(&h.page, "document.querySelector('button').disabled").await, json!(false));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_follows_a_replacement_only_at_the_original_position() {
    for framed in [false, true] {
        for mode in ["replace", "replace-late", "replace-decoy"] {
            let case = format!("mode={mode} framed={framed}");
            let Some(h) = harness().await else { return };
            h.goto(&format!("/dispatch.html?{mode}")).await;
            if framed {
                eval_active(
                    &h.page,
                    &format!(
                        "document.body.innerHTML = '<iframe width=700 height=300 src=\"/dispatch.html?{mode}\"></iframe>'"
                    ),
                )
                .await;
            }
            let obs = observe_until(&h.page, "Origin").await;
            let result = h.page.act(&fill(find(&obs, "Origin"), "London"), &obs).await.expect("act");
            let decoy = mode == "replace-decoy";
            let expected = if decoy { StepOutcome::Failed } else { StepOutcome::Executed };
            assert_eq!(result.outcome, expected, "{case}: {:?}", result.detail);
            let value = find(&h.observe().await, "Origin").value.clone();
            assert_eq!(value.as_deref(), Some(if decoy { "" } else { "London" }), "{case}");
            let view = if framed { "document.querySelector('iframe').contentWindow" } else { "window" };
            assert_eq!(eval_active(&h.page, &format!("{view}.clicks")).await, json!(["target"]), "{case}");
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_types_nothing_when_its_click_moves_focus_to_a_field_elsewhere() {
    // A date field that opens a calendar dialog with its own field at the top of the page: the original stays on the
    // page behind the dialog, and text typed into it, focused back, broke the search the page ran afterwards.
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let script = "document.body.innerHTML = '<div style=\"height:300px\"></div><input aria-label=\"Departure\">'; \
         window.keys = 0; document.addEventListener('keydown', () => window.keys++, true); \
         const field = document.querySelector('input'); \
         field.addEventListener('click', () => { const d = document.createElement('div'); d.setAttribute('role', \
         'dialog'); d.style.cssText = 'position:fixed;top:0;left:0;background:white'; \
         d.innerHTML = '<input aria-label=\"Departure date\">'; document.body.append(d); \
         d.querySelector('input').focus(); }, {once: true}); true";
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    let obs = observe_until(&h.page, "Departure").await;
    let result = h.page.act(&fill(find(&obs, "Departure"), "2026-12-22"), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed, "{:?}", result.detail);
    assert!(result.detail.as_deref().unwrap_or_default().contains("moved focus"), "{:?}", result.detail);
    assert_eq!(
        eval_active(&h.page, "[window.keys, ...[...document.querySelectorAll('input')].map(e => e.value)]").await,
        json!([0, "", ""])
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_native_date_field_is_committed_through_the_value_setter() {
    // Typing into a native date input lands in whichever locale segment its own picker has focused, not the ISO
    // value a field writer produces, so the value is set the way the picker itself would commit one.
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(&h.page, "document.body.innerHTML = '<label>Start Date<input type=\"date\" id=\"start\"></label>'")
        .await;
    let obs = observe_until(&h.page, "Start Date").await;
    let target = find(&obs, "Start Date");
    assert_eq!(target.input_type.as_deref(), Some("date"));
    let result = h.page.act(&fill(target, "2026-09-28"), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert_eq!(find(&h.observe().await, "Start Date").value.as_deref(), Some("2026-09-28"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_native_date_field_that_refuses_a_malformed_value_fails() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(&h.page, "document.body.innerHTML = '<label>Start Date<input type=\"date\" id=\"start\"></label>'")
        .await;
    let obs = observe_until(&h.page, "Start Date").await;
    let target = find(&obs, "Start Date");
    // A native date input silently keeps an empty value for anything that is not its own ISO shape.
    let result = h.page.act(&fill(target, "28 September 2026"), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_secret_fill_does_not_follow_a_replacement() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html?replace").await;
    let obs = h.observe().await;
    let secret = Action {
        secret: true,
        secret_origin: Some(sites().main.clone()),
        ..fill(find(&obs, "Origin"), "secret-value")
    };
    let result = h.page.act(&secret, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed);
    assert_eq!(find(&h.observe().await, "Origin").value.as_deref(), Some(""));
    assert_eq!(eval_active(&h.page, "clicks").await, json!(["target"]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_secret_fill_into_a_masked_field_landed_and_leaves_no_receipt_in_the_page() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<input aria-label=Card>'; const e = document.querySelector('input'); \
         e.addEventListener('input', () => { e.value = '4242 4242 4242 4242'; });",
    )
    .await;
    let obs = observe_until(&h.page, "Card").await;
    let secret = Action {
        secret: true,
        secret_origin: Some(sites().main.clone()),
        ..fill(find(&obs, "Card"), "4242424242424242")
    };
    let result = h.page.act(&secret, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(eval_read(&h.session, "window.__fastbrowse.insertWatch").await, json!(null));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_fills_receipt_does_not_count_for_the_next_fill() {
    // The first field takes its text as typed; the second refuses the insert and keeps a stale value that holds the
    // typed characters in order. Neither the first fill's receipt nor any listener outlives it.
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<input aria-label=First><input aria-label=Second>'; \
         const second = document.querySelectorAll('input')[1]; second.value = 'United States'; \
         second.addEventListener('beforeinput', ev => ev.preventDefault());",
    )
    .await;
    let obs = observe_until(&h.page, "Second").await;
    let first = h.page.act(&fill(find(&obs, "First"), "US"), &obs).await.expect("act");
    assert_eq!(first.outcome, StepOutcome::Executed, "{:?}", first.detail);
    assert_eq!(eval_read(&h.session, "window.__fastbrowse.insertWatch").await, json!(null));
    let second = h.page.act(&fill(find(&obs, "Second"), "US"), &obs).await.expect("act");
    assert_eq!(second.outcome, StepOutcome::Failed, "{:?}", second.detail);
    assert_eq!(eval_read(&h.session, "window.__fastbrowse.insertWatch").await, json!(null));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_text_that_landed_in_another_field_is_not_the_checked_fields_fill() {
    // Focus moves to the other field as the insert begins, so the text lands there while the checked field keeps a
    // stale value that holds the typed characters in order.
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<input aria-label=Country><div style=\"height:300px\"></div><input aria-label=Other>'; \
         const [country, other] = document.querySelectorAll('input'); country.value = 'United States'; \
         country.addEventListener('beforeinput', () => other.focus());",
    )
    .await;
    let obs = observe_until(&h.page, "Country").await;
    let result = h.page.act(&fill(find(&obs, "Country"), "US"), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed, "{:?}", result.detail);
    assert_eq!(eval_read(&h.session, "window.__fastbrowse.insertWatch").await, json!(null));
    h.close().await;
}

// test_retargeting_requires_the_receiving_document_and_guard_to_survive is not ported: it drives
// `Agent._act_on_twin`, the agent loop's retargeting, which this crate does not have.

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unanswered_click_carries_on_from_the_page() {
    let Some(chrome) = common::chrome() else { return };
    let proxy = unanswering_proxy(chrome.cdp_url.clone(), |command| {
        command["method"] == "Input.dispatchMouseEvent" && command["params"]["type"] == "mouseReleased"
    })
    .await;
    let connection = fastbrowse_core::models::BrowserConnection { cdp_url: proxy, ..chrome.clone() };
    let h = common::harness_on(connection, Config::default(), SessionOptions::default()).await.expect("harness");
    h.goto("/dispatch.html").await;
    let obs = h.observe().await;
    let started = std::time::Instant::now();
    h.page.act(&action(Operation::Click, find(&obs, "One way")), &obs).await.expect("the click carries on");
    assert!(started.elapsed().as_secs() < 30);
    assert_eq!(eval_active(&h.page, "presses").await, json!(["target"]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_uncertain_press_is_never_replayed() {
    // Python patches `page._input` to raise once the second input (the press) has been sent. The proxy does the same
    // from outside: Chrome receives the press, and its reply comes back as an error.
    let Some(chrome) = common::chrome() else { return };
    let mut pressed = false;
    let proxy = failing_proxy(chrome.cdp_url.clone(), move |command| {
        let doomed =
            !pressed && command["method"] == "Input.dispatchMouseEvent" && command["params"]["type"] == "mousePressed";
        pressed |= doomed;
        doomed
    })
    .await;
    let connection = fastbrowse_core::models::BrowserConnection { cdp_url: proxy, ..chrome.clone() };
    let h = common::harness_on(connection, Config::default(), SessionOptions::default()).await.expect("harness");
    h.goto("/dispatch.html").await;
    let obs = h.observe().await;
    let error = h.page.act(&action(Operation::Click, find(&obs, "One way")), &obs).await.expect_err("press is lost");
    assert_eq!(error.to_string(), format!("Input.dispatchMouseEvent failed (CDP {PROXY_ERROR})"));
    // Press and release travel together, so the release has already left: what must hold is one press, never two.
    assert_eq!(eval_active(&h.page, "presses").await, json!(["target"]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_pointer_entry_dialog_does_not_block_a_fresh_hit_test() {
    for deferred in [false, true] {
        let Some(h) = harness().await else { return };
        h.goto("/dispatch.html").await;
        eval_active(
            &h.page,
            &format!(
                "document.getElementById('target').onpointerenter = () => {}",
                if deferred { "requestAnimationFrame(() => confirm('Continue?'))" } else { "confirm('Continue?')" }
            ),
        )
        .await;
        let obs = h.observe().await;
        // The bound catches a click that hangs behind the dialog; a busy CI runner took over 2s to get through it.
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            h.page.act(&action(Operation::Click, find(&obs, "One way")), &obs),
        )
        .await
        .expect("click returns")
        .expect("act");
        assert_eq!(result.outcome, StepOutcome::Failed, "deferred={deferred}");
        assert!(h.session.pending_dialog().is_some(), "deferred={deferred}");
        h.session.handle_dialog(false, None).await.expect("dialog");
        assert_eq!(eval_active(&h.page, "presses").await, json!([]), "deferred={deferred}");
        h.close().await;
    }
}

fn drag(source: &fastbrowse_core::page::Control, destination: &fastbrowse_core::page::Control) -> Action {
    Action { destination_id: Some(destination.id.clone()), ..action(Operation::Drag, source) }
}

fn drawn_drag(target: &fastbrowse_core::page::Control, shift: bool) -> Action {
    Action {
        drag_path: Some(DragPath {
            press: DragPoint { x: 0.2, y: 0.5 },
            points: vec![DragPoint { x: 0.4, y: 0.5 }, DragPoint { x: 0.6, y: 0.5 }, DragPoint { x: 0.8, y: 0.5 }],
            release: DragPoint { x: 0.9, y: 0.5 },
            shift,
        }),
        ..action(Operation::Drag, target)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_same_control_drag_dispatches_every_supplied_point_with_held_buttons() {
    let Some(h) = harness().await else { return };
    h.goto("/canvas-drag.html").await;
    let obs = h.observe().await;
    let target = find(&obs, "Drawing pad");
    assert!(target.drawn == Some(true));
    assert!(target.operations.contains(&Operation::Drag));
    let result = h.page.act(&drawn_drag(target, false), &obs).await.expect("act");

    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(eval_active(&h.page, "result.dataset.drawn").await, json!("5:plain"));
    assert_eq!(eval_active(&h.page, "window.moveButtons").await, json!([1, 1, 1, 1]));
    assert_eq!(eval_active(&h.page, "window.captureDuringMove").await, json!([true, true, true, true]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drawn_drag_with_the_cursor_on_still_draws_and_the_cursor_follows_it() {
    let Some(h) = harness().await else { return };
    let page = fastbrowse_browser::page::CdpPage::new(h.session.clone(), Default::default()).with_cursor();
    h.goto("/canvas-drag.html").await;
    let obs = page.observe().await.expect("observe");
    let result = page.act(&drawn_drag(find(&obs, "Drawing pad"), false), &obs).await.expect("act");

    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(eval_active(&h.page, "result.dataset.drawn").await, json!("5:plain"));
    // The cursor's host is in the page, and the page's own scripts see nothing inside it.
    assert_eq!(
        eval_active(&h.page, "[document.querySelectorAll('[data-fastbrowse-cursor]').length, document.querySelector('[data-fastbrowse-cursor]').shadowRoot]").await,
        json!([1, null])
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_same_control_drag_keeps_shift_on_each_pointer_event() {
    let Some(h) = harness().await else { return };
    h.goto("/canvas-drag.html").await;
    let obs = h.observe().await;
    let result = h.page.act(&drawn_drag(find(&obs, "Drawing pad"), true), &obs).await.expect("act");

    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(eval_active(&h.page, "result.dataset.drawn").await, json!("5:shift"));
    assert_eq!(eval_active(&h.page, "window.shiftEvents").await, json!([true, true, true, true, true, true]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drop_the_page_posts_does_not_hold_the_action() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = `<p id=status>Card A is in To Do.</p>
          <div class=column aria-label='To Do' data-column='To Do' ondragover='event.preventDefault()' ondrop='dropped(event)'>
          <h2>To Do</h2><div class=card aria-label='Card A' draggable=true ondragstart=\"event.dataTransfer.setData('text/plain', 'Card A')\">Card A</div></div>
          <div class=column aria-label=Done data-column=Done ondragover='event.preventDefault()' ondrop='dropped(event)'><h2>Done</h2></div>`;
        window.dropped = e => { e.preventDefault(); const column = e.currentTarget, card = document.querySelector('.card');
          column.appendChild(card); card.setAttribute('aria-label', 'Card A (' + column.dataset.column + ')');
          status.textContent = 'Card A is in ' + column.dataset.column + '.';
          window.response = fetch(location.href, {method: 'POST', body: 'card'}).then(r => (window.kept = r)); };
        true",
    )
    .await;
    let obs = h.observe().await;
    let started = std::time::Instant::now();
    let result = h.page.act(&drag(find(&obs, "Card A"), find(&obs, "Done")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert!(started.elapsed().as_secs_f64() < 2.0, "took {:?}", started.elapsed());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drop_that_takes_no_hits_is_not_released_on_a_different_control() {
    // The destination moves away mid-drag, or holds a nested button that takes hits: either way the pointer would rest
    // on another control, which must not receive the drop.
    for setup in [
        "destination.style.pointerEvents = 'none'; destination.style.left = '600px';",
        "destination.style.pointerEvents = 'none'; document.getElementById('nested').style.pointerEvents = 'auto';",
        "destination.style.pointerEvents = 'none'; destination.innerHTML = \"<button id=delete style='position:absolute;inset:0;pointer-events:auto'>Delete</button>\";",
    ] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = `
                  <div id=source draggable=true aria-label=Card style=\"position:fixed;left:20px;top:20px;width:100px;height:80px\">Card</div>
                  <div id=trash aria-label=Trash style=\"position:fixed;left:220px;top:20px;width:100px;height:80px\">Trash</div>
                  <div id=destination role=button tabindex=0 aria-label=Destination style=\"position:fixed;left:220px;top:20px;width:100px;height:80px\"><button id=nested style='position:absolute;inset:0;pointer-events:none'>Nested</button></div>`;
                window.drops = [];
                document.addEventListener('dragover', e => e.preventDefault());
                document.addEventListener('drop', e => {{ e.preventDefault(); window.drops.push(e.target.id); }});
                source.ondragstart = e => {{ e.dataTransfer.setData('text/plain', 'Card'); {setup} }};
                true"
            ),
        )
        .await;
        let obs = h.observe().await;
        let result = h.page.act(&drag(find(&obs, "Card"), find(&obs, "Destination")), &obs).await.expect("act");
        assert_eq!(eval_active(&h.page, "window.drops").await, json!([]), "{setup}: {result:?}");
        assert_eq!(result.outcome, StepOutcome::Stale, "{setup}: {result:?}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drag_hit_tests_the_destination_before_pressing() {
    for destination_change in ["none", "covered", "renamed"] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(
            &h.page,
            "document.body.innerHTML = `
              <div id=source draggable=true style=\"position:fixed;left:20px;top:20px;width:100px;height:80px\">Card A</div>
              <button id=drop style=\"position:fixed;left:220px;top:20px;width:100px;height:80px\">Done</button>`;
            window.presses = 0;
            source.onpointerdown = () => window.presses++;
            source.ondragstart = e => e.dataTransfer.setData('text/plain', 'Card A');
            drop.ondragover = e => e.preventDefault();
            drop.ondrop = e => { e.preventDefault(); drop.textContent = e.dataTransfer.getData('text/plain'); };
            true",
        )
        .await;
        let obs = h.observe().await;
        let (source, destination) = (find(&obs, "Card A"), find(&obs, "Done"));
        if destination_change != "none" {
            eval_active(
                &h.page,
                if destination_change == "covered" {
                    "document.body.insertAdjacentHTML('beforeend', \
                     '<div style=\"position:fixed;inset:0 auto auto 200px;width:160px;height:120px;z-index:10\"></div>'); true"
                } else {
                    "drop.textContent = 'Trash'; true"
                },
            )
            .await;
        }

        let result = h.page.act(&drag(source, destination), &obs).await.expect("act");
        let none = destination_change == "none";
        let expected = if none { StepOutcome::Executed } else { StepOutcome::Stale };
        assert_eq!(result.outcome, expected, "{destination_change}: {:?}", result.detail);
        assert_eq!(
            eval_active(&h.page, "window.presses").await,
            json!(if none { 1 } else { 0 }),
            "{destination_change}"
        );
        if none {
            assert!(result.page_changed);
            assert_eq!(eval_active(&h.page, "drop.textContent").await, json!("Card A"));
        }
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_default_native_drag_sources_revalidate_the_drop_target() {
    for (kind, source_markup) in [
        (
            "image",
            r#"<img id=source alt="Card A" src="data:image/svg+xml,%3Csvg xmlns=%27http://www.w3.org/2000/svg%27 width=%27100%27 height=%2780%27%3E%3Crect width=%27100%27 height=%2780%27 fill=%27%2389a%27/%3E%3C/svg%3E" style="position:fixed;left:20px;top:20px;width:100px;height:80px;cursor:grab">"#,
        ),
        (
            "link",
            r#"<a id=source href="/dispatch.html" aria-label="Card A" style="display:block;position:fixed;left:20px;top:20px;width:100px;height:80px;cursor:grab">Card A</a>"#,
        ),
    ] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        let html = format!(
            "{source_markup}<button id=drop style=\"position:fixed;left:220px;top:20px;width:100px;height:80px\">Done</button>"
        );
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = {}; const source = document.getElementById('source'); \
                 const drop = document.getElementById('drop'); window.drops = []; \
                 source.ondragstart = event => {{ event.dataTransfer.setData('text/plain', 'Card A'); drop.textContent = 'Trash'; }}; \
                 drop.ondragover = event => event.preventDefault(); \
                 drop.ondrop = event => {{ event.preventDefault(); window.drops.push(event.target.id); }}; true",
                serde_json::to_string(&html).unwrap()
            ),
        )
        .await;
        let observation = h.observe().await;
        let source = find(&observation, "Card A");
        assert!(source.operations.contains(&Operation::Drag), "{kind}: {source:?}");
        let result = h.page.act(&drag(source, find(&observation, "Done")), &observation).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Stale, "{kind}: {:?}", result.detail);
        assert_eq!(eval_active(&h.page, "window.drops").await, json!([]), "{kind}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drag_revalidates_its_endpoints_after_scrolling_and_pointer_entry() {
    for change in ["scroll", "move", "replace", "destination"] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        let handler = match change {
            "scroll" => "drop.style.top = '2000px';",
            "move" => "source.onpointerenter = () => { source.style.top = '200px'; };",
            "replace" => "source.onpointerenter = () => { source.replaceWith(source.cloneNode(true)); };",
            _ => "source.onpointerenter = () => { drop.textContent = 'Trash'; };",
        };
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = `
                  <div id=source draggable=true
                    style=\"position:absolute;left:20px;top:20px;width:100px;height:80px\">Card A</div>
                  <button id=drop style=\"position:absolute;left:220px;top:20px;width:100px;height:80px\">Done</button>`;
                window.presses = [];
                document.addEventListener('pointerdown', e => window.presses.push(e.target.id));
                source.ondragstart = e => e.dataTransfer.setData('text/plain', 'Card A');
                drop.ondragover = e => e.preventDefault();
                drop.ondrop = e => {{ e.preventDefault(); drop.textContent = e.dataTransfer.getData('text/plain'); }};
                {handler}"
            ),
        )
        .await;
        let obs = h.observe().await;
        let result = h.page.act(&drag(find(&obs, "Card A"), find(&obs, "Done")), &obs).await.expect("act");

        let moved = change == "move";
        let expected = if moved { StepOutcome::Executed } else { StepOutcome::Stale };
        assert_eq!(result.outcome, expected, "{change}: {:?}", result.detail);
        assert_eq!(
            eval_active(&h.page, "window.presses").await,
            if moved { json!(["source"]) } else { json!([]) },
            "{change}"
        );
        if moved {
            assert_eq!(eval_active(&h.page, "drop.textContent").await, json!("Card A"));
        }
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_destination_changed_by_the_drag_itself_is_dropped_on_only_if_it_is_the_same_control() {
    let cases: [(&str, &str, &[&str]); 4] = [
        // Another control under the pointer: the native drag is cancelled, so not even the source sees a drop.
        ("renamed", "drop.textContent = 'Trash';", &[]),
        // The same control somewhere else: the release follows it, after the dragover that lets it take the drop.
        ("moved", "drop.style.top = '300px';", &["drop"]),
        ("nudged", "drop.ondragover = () => { drop.style.transform = 'translateY(2px)'; };", &["drop"]),
        // Away and back with no move in between: Chrome still targets the control it last hovered.
        (
            "returned",
            "drop.style.left = '600px'; document.body.insertAdjacentHTML('beforeend', \
             '<div id=decoy style=\"position:fixed;left:220px;top:20px;width:100px;height:80px\"></div>'); \
             decoy.ondragover = e => { if (e.clientX >= 270) { drop.style.left = '220px'; \
             decoy.style.left = '600px'; } };",
            &["drop"],
        ),
    ];
    for (id, change, dropped) in cases {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = `
                  <div id=home style=\"position:fixed;left:0;top:0;width:160px;height:120px\">
                    <div id=source draggable=true
                      style=\"position:absolute;left:20px;top:20px;width:100px;height:80px\">Card A</div></div>
                  <button id=drop style=\"position:fixed;left:220px;top:20px;width:100px;height:80px\">Done</button>`;
                window.drops = [];
                document.addEventListener('dragover', e => e.preventDefault());
                document.addEventListener('drop', e => {{ e.preventDefault(); window.drops.push(e.target.id); }});
                source.ondragstart = e => {{ e.dataTransfer.setData('text/plain', 'Card A'); {change} }}; true"
            ),
        )
        .await;
        let obs = h.observe().await;
        let result = h.page.act(&drag(find(&obs, "Card A"), find(&obs, "Done")), &obs).await.expect("act");

        let expected = if dropped.is_empty() { StepOutcome::Stale } else { StepOutcome::Executed };
        assert_eq!(result.outcome, expected, "{id}: {:?}", result.detail);
        assert_eq!(eval_active(&h.page, "window.drops").await, json!(dropped), "{id}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drag_onto_its_own_source_is_refused_before_pressing() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<button id=source draggable=true>Card A</button>'; \
         window.clicks = 0; source.onclick = () => window.clicks++; true",
    )
    .await;
    let obs = h.observe().await;
    let source = find(&obs, "Card A");
    let result = h.page.act(&drag(source, source), &obs).await.expect("act");

    assert_eq!(result.outcome, StepOutcome::Failed);
    assert_eq!(eval_active(&h.page, "window.clicks").await, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drag_across_frame_sessions_is_refused_before_pressing() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    observe_until(&h.page, "Frame button").await;
    eval_active(
        &h.page,
        "document.body.insertAdjacentHTML('afterbegin', '<div draggable=true id=source>Card A</div>'); \
         window.presses = 0; document.addEventListener('pointerdown', () => window.presses++);",
    )
    .await;
    let obs = h.observe().await;
    let destination = find(&obs, "Frame button");
    let frame_id = destination.frame_id.clone();
    assert!(h.session.frame_sessions().iter().any(|(frame, _)| Some(frame) == frame_id.as_ref()));
    let result = h.page.act(&drag(find(&obs, "Card A"), destination), &obs).await.expect("act");

    assert_eq!(result.outcome, StepOutcome::Failed);
    assert_eq!(result.detail.as_deref(), Some("drag across browser frame sessions is not supported"));
    assert_eq!(eval_active(&h.page, "window.presses").await, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unstable_target_expires_without_a_press() {
    // Python zeroes `_TARGET_STABILITY_SECONDS` and mocks `_before_action` to report the target somewhere new on
    // every check. A control that never stops moving gives `_click_point` the same answer through the real path:
    // each check finds it moved, the stability deadline runs out, and nothing is pressed.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.head.insertAdjacentHTML('beforeend', '<style>@keyframes drift{from{left:20px}to{left:400px}}\
         </style>'); document.body.innerHTML = '<button style=\"position:absolute;top:20px;\
         animation:drift 2s linear infinite alternate\">Drifting</button>'; window.presses = 0; \
         document.addEventListener('mousedown', () => window.presses++); true",
    )
    .await;
    let obs = h.observe().await;
    let result = h.page.act(&action(Operation::Click, find(&obs, "Drifting")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Stale, "{:?}", result.detail);
    assert_eq!(result.detail.as_deref(), Some("target did not stop moving before pointer press"));
    assert_eq!(eval_active(&h.page, "window.presses").await, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_hydration_marking_a_control_enabled_does_not_make_it_stale() {
    // Google Flights adds aria-disabled="false" as it hydrates, after the run first observed its controls.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<button onclick=\"this.dataset.clicked = 1\">Round trip</button>\
         <span role=button tabindex=0 onclick=\"1\">One way</span>'; true",
    )
    .await;
    let obs = h.observe().await;
    let before = h.page.fingerprint().await.expect("fingerprint");
    eval_active(
        &h.page,
        "for (const e of document.querySelectorAll('button,span')) e.setAttribute('aria-disabled', 'false'); true",
    )
    .await;
    // A Wait watches the fingerprint, and enabled is enabled whether the attribute is absent or "false".
    assert_eq!(h.page.fingerprint().await.expect("fingerprint"), before);
    let target = obs.controls.iter().find(|c| c.label == "Round trip").expect("Round trip");
    let result = h.page.act(&action(Operation::Click, target), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_disabled_control_offers_no_hover_and_enabling_it_keeps_it_the_same_control() {
    // A disabled control offers nothing, even when the page listens for the pointer on it; and a redraw that enables
    // it pairs it with the disabled one, so the change reads as Save enabled rather than one Save gone, another shown.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<button disabled>Save</button><button disabled>Preview</button>'; \
         document.querySelectorAll('button')[1].addEventListener('mouseenter', () => {}); true",
    )
    .await;
    let obs = h.observe().await;
    let preview = find(&obs, "Preview");
    assert!(preview.disabled == Some(true) && preview.operations.is_empty(), "{preview:?}");
    let save = find(&obs, "Save");
    eval_active(&h.page, "document.querySelector('button').disabled = false; true").await;
    let enabled = h.observe().await;
    let now = find(&enabled, "Save");
    assert!(now.disabled != Some(true) && !now.operations.is_empty(), "{now:?}");
    assert!(save.retarget_key.is_some());
    assert_eq!(now.retarget_key, save.retarget_key);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_redrawn_submit_keeps_its_pairing_key_when_enabled() {
    // Two forms' Saves share a label, so only the key pairs each with its redrawn self. A disabled submit sends nothing
    // and an enabled one sends its form: that difference in the key left the enabled Save unpaired.
    let cases = [
        ("<button disabled>Save</button>", "<button>Save</button>"),
        ("<input type=submit value=Save disabled>", "<input type=submit value=Save>"),
        ("<fieldset disabled><button>Save</button></fieldset>", "<fieldset><button>Save</button></fieldset>"),
    ];
    for (disabled, enabled) in cases {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(
            &h.page,
            &format!("document.body.innerHTML = '<form>{disabled}</form><form>{disabled}</form>'; true"),
        )
        .await;
        let obs = h.observe().await;
        let was = find(&obs, "Save");
        assert!(was.disabled == Some(true) && was.operations.is_empty(), "{disabled}: {was:?}");
        eval_active(
            &h.page,
            &format!("for (const form of document.querySelectorAll('form')) form.innerHTML = '{enabled}'; true"),
        )
        .await;
        let after = h.observe().await;
        let now = find(&after, "Save");
        assert!(now.disabled != Some(true) && now.operations.contains(&Operation::Click), "{enabled}: {now:?}");
        assert_ne!(now.id, was.id, "{enabled}: the redraw replaced the submit");
        assert!(was.retarget_key.is_some(), "{disabled}");
        assert_eq!(now.retarget_key, was.retarget_key, "{enabled}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_card_holding_only_a_disabled_control_is_still_offered_a_hover() {
    // A picture card's controls can appear only under the pointer; a disabled one it already shows offers nothing.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<ul><li><div role=img aria-label=Cat style=\"width:40px;height:40px;\
         background:red\"></div><button disabled>Delete</button></li></ul>'; true",
    )
    .await;
    let obs = h.observe().await;
    assert!(obs.controls.iter().any(|c| c.operations == [Operation::Hover].into()), "{:?}", obs.controls);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_select_the_page_refuses_is_not_executed() {
    // A change handler that restores the previous option must not read as a first write, which is progress.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<label>Plan <select id=plan><option>Free</option><option>Pro</option>\
         </select></label>'; document.getElementById('plan').onchange = e => { e.target.value = 'Free'; }; true",
    )
    .await;
    let obs = h.observe().await;
    let select = Action { text: Some("Pro".into()), ..action(Operation::Select, find(&obs, "Plan")) };
    let result = h.page.act(&select, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed);
    assert!(result.detail.as_deref().is_some_and(|d| d.contains("'Free'")), "{:?}", result.detail);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_covered_target_reports_visible_overlay_controls() {
    for semantic in [false, true] {
        for detail_race in [false, true] {
            let case = format!("semantic={semantic} detail_race={detail_race}");
            // Python patches `page._evaluate` to raise on the obstruction description; the proxy answers that
            // evaluation with an error instead, as a context lost while describing the obstruction would.
            let h = if detail_race {
                let Some(chrome) = common::chrome() else { return };
                let proxy = failing_proxy(chrome.cdp_url.clone(), |command| {
                    command["method"] == "Runtime.evaluate"
                        && command["params"]["expression"].as_str().is_some_and(|e| e.contains("let cover = null"))
                })
                .await;
                let connection = fastbrowse_core::models::BrowserConnection { cdp_url: proxy, ..chrome.clone() };
                common::harness_on(connection, Config::default(), SessionOptions::default()).await.expect("harness")
            } else {
                let Some(h) = harness_with(Config::default(), SessionOptions::default()).await else { return };
                h
            };
            h.goto("/dispatch.html").await;
            eval_active(
                &h.page,
                "const cover = document.getElementById('cover'); cover.style.display = 'block'; \
                 cover.setAttribute('role','dialog'); cover.setAttribute('aria-label','Basket'); \
                 cover.innerHTML = '<button aria-label=Close>Close</button>'; \
                 cover.firstElementChild.onclick = () => cover.style.display = 'none';",
            )
            .await;
            if !semantic {
                eval_active(
                    &h.page,
                    "const cover = document.getElementById('cover'); cover.removeAttribute('role'); \
                     cover.removeAttribute('aria-label'); \
                     cover.style.cssText = 'display:block;position:fixed;inset:0;width:auto;height:auto;z-index:20'; \
                     cover.innerHTML = '<div style=\"position:absolute;inset:0;background:white\"></div>\
                     <button style=\"position:relative\" aria-label=Close>Close</button>'; \
                     cover.lastElementChild.onclick = () => cover.style.display = 'none';",
                )
                .await;
            }
            let before = h.observe().await;
            let result = h.page.act(&action(Operation::Click, find(&before, "One way")), &before).await.expect("act");
            assert_eq!(result.outcome, StepOutcome::Covered, "{case}");
            let detail = result.detail.clone().unwrap_or_default();
            if detail_race {
                assert_eq!(detail, "Target is covered.", "{case}");
            } else {
                assert!(detail.contains("Close"), "{case}: {detail}");
                if semantic {
                    assert!(detail.contains("Basket"), "{case}: {detail}");
                }
            }
            assert_eq!(eval_active(&h.page, "window.clicks").await, json!([]), "{case}");
            let close = find(&h.observe().await, "Close").clone();
            let closed = h.page.act(&action(Operation::Click, &close), &h.observe().await).await.expect("act");
            assert_eq!(closed.outcome, StepOutcome::Executed, "{case}: {:?}", closed.detail);
            let after = h.observe().await;
            let retried = h.page.act(&action(Operation::Click, find(&after, "One way")), &after).await.expect("act");
            assert_eq!(retried.outcome, StepOutcome::Executed, "{case}: {:?}", retried.detail);
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_covered_target_does_not_offer_its_fixed_parent_controls() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "const shell = document.createElement('div'); shell.style.cssText = 'position:fixed;inset:0'; \
         document.body.append(shell); \
         shell.append(document.getElementById('target'), document.getElementById('cover')); \
         const cover = document.getElementById('cover'); cover.style.display = 'block'; \
         shell.insertAdjacentHTML('beforeend', '<button>Unrelated action</button>'); true",
    )
    .await;
    let obs = h.observe().await;
    let result = h.page.act(&action(Operation::Click, find(&obs, "One way")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Covered);
    let detail = result.detail.unwrap_or_default();
    assert!(!detail.contains("Unrelated action"), "{detail}");
    assert!(!detail.contains("One way"), "{detail}");
    h.close().await;
}

/// A login form whose button sits under a band fixed to the window's foot, as an anchored ad does.
fn anchored_form(scrolls: bool, band: &str) -> String {
    let body = "<form id=login onsubmit=\"event.preventDefault(); window.submitted = (window.submitted || 0) + 1\" \
                style=\"position:absolute;left:20px;bottom:30px\">\
                <input name=user aria-label=Username><input name=pass type=password aria-label=Password>\
                <button id=go onclick=\"window.pressed = (window.pressed || 0) + 1\">Login</button></form>";
    let inside = if band == "iframe" {
        "<iframe aria-label=Advertisement srcdoc=\"<p>Ad</p>\" style=\"width:100%;height:100%;border:0\"></iframe>"
    } else {
        "<button onclick=\"window.adClicks++\">Shop now</button>"
    };
    format!(
        "window.adClicks = 0; document.documentElement.style.height = '100%'; \
         document.body.style.cssText = 'margin:0;position:relative;height:{}'; \
         document.body.innerHTML = {}; \
         const band = document.createElement('ins'); \
         band.style.cssText = 'display:block;position:fixed;left:0;right:0;bottom:0;height:120px;\
         background:white;z-index:9'; \
         band.addEventListener('mousedown', () => window.adClicks++); \
         band.innerHTML = {}; document.body.append(band); \
         document.getElementById('login').style.top = (innerHeight - 70) + 'px'; \
         document.getElementById('login').style.bottom = ''; true",
        // The form starts in the band's place on the first screen, whatever the page's length.
        if scrolls { "3000px" } else { "100%;overflow:hidden" },
        js(body),
        js(inside),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_under_a_band_fixed_to_the_window_is_reached_without_touching_the_band() {
    // expandtesting-login: an ad anchored to the window's foot covered Login twice and the run ended stuck. A
    // person scrolls the button clear of it; where the page cannot scroll, Login is pressed from the keyboard.
    for scrolls in [true, false] {
        for band in ["div", "iframe"] {
            let case = format!("scrolls={scrolls} band={band}");
            let Some(h) = harness().await else { return };
            h.goto("").await;
            eval_active(&h.page, &anchored_form(scrolls, band)).await;
            assert_ne!(
                eval_active(
                    &h.page,
                    "(r => document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)?.id)\
                     (document.getElementById('go').getBoundingClientRect())"
                )
                .await,
                json!("go"),
                "the fixture must start with Login under the band"
            );
            let obs = h.observe().await;
            let result = h.page.act(&action(Operation::Click, find(&obs, "Login")), &obs).await.expect("act");
            assert_eq!(result.outcome, StepOutcome::Executed, "{case}: {:?}", result.detail);
            // A page that scrolls has Login clicked where it was scrolled clear of the band; the keyboard is the
            // fallback.
            assert_eq!(result.detail.is_none(), scrolls, "{case}: {:?}", result.detail);
            assert_eq!(
                eval_active(&h.page, "[window.pressed, window.submitted, window.adClicks]").await,
                json!([1, 1, 0]),
                "{case}"
            );
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_field_under_a_band_is_filled_and_submitted_from_the_keyboard() {
    // The same ad covered the password field once the run had typed the username, so Enter was refused too.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(&h.page, &anchored_form(false, "div")).await;
    let obs = h.observe().await;
    let filled = h.page.act(&fill(find(&obs, "Password"), "hunter2"), &obs).await.expect("act");
    assert_eq!(filled.outcome, StepOutcome::Executed, "{:?}", filled.detail);
    let obs = h.observe().await;
    let entered = h.page.act(&action(Operation::Enter, find(&obs, "Password")), &obs).await.expect("act");
    assert_eq!(entered.outcome, StepOutcome::Executed, "{:?}", entered.detail);
    assert_eq!(
        eval_active(&h.page, "[document.querySelector('[name=pass]').value, window.submitted, window.adClicks]").await,
        json!(["hunter2", 1, 0])
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_key_chord_dispatches_its_modifier_and_dom_key() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<textarea aria-label=Editor>one</textarea>'; const editor = document.querySelector('textarea'); \
         window.keys = []; editor.addEventListener('keydown', e => window.keys.push({key:e.key, code:e.code, ctrl:e.ctrlKey}), true); true",
    )
    .await;
    let before = h.observe().await;
    let editor = find(&before, "Editor");
    let press =
        Action { target_id: Some(editor.id.clone()), text: Some("ctrl+End".into()), ..Action::new(Operation::Press) };
    let result = h.page.act(&press, &before).await.expect("press");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    let after = h.observe().await;
    let enter = h.page.act(&action(Operation::Enter, find(&after, "Editor")), &after).await.expect("enter");
    assert_eq!(enter.outcome, StepOutcome::Executed, "{enter:?}");
    assert_eq!(
        eval_active(&h.page, "window.keys").await,
        json!([
            {"key":"End","code":"End","ctrl":true},
            {"key":"Enter","code":"Enter","ctrl":false}
        ])
    );
    assert_eq!(eval_active(&h.page, "document.querySelector('textarea').value").await, json!("one\n"));
    h.close().await;
}

/// An editor's select-all changes no control or text, but it is a change the next press acts on, so the step reports
/// the page changed and the observation names the selected text (#1574).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_select_all_in_an_editor_is_a_page_change() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div contenteditable role=textbox aria-label=Document>Plain words</div>'; true",
    )
    .await;
    let before = h.observe().await;
    assert_eq!(before.selection, None);
    let press = Action {
        target_id: Some(find(&before, "Document").id.clone()),
        text: Some("ctrl+a".into()),
        ..Action::new(Operation::Press)
    };
    let result = h.page.act(&press, &before).await.expect("press");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert!(result.page_changed, "{result:?}");
    assert_eq!(h.observe().await.selection.as_deref(), Some("Plain words"));
    h.close().await;
}

/// The same words selected at another occurrence are another target for the next key: the page's identity changes
/// though the told selection reads the same.
#[tokio::test(flavor = "multi_thread")]
async fn test_moving_a_selection_to_the_same_words_elsewhere_changes_the_page_key() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div contenteditable role=textbox aria-label=Document><p>same</p><p>same</p></div>'; true",
    )
    .await;
    let select = |occurrence: usize| {
        format!(
            "{{ const words = document.querySelectorAll('p')[{occurrence}].firstChild; \
             getSelection().setBaseAndExtent(words, 0, words, 4); }} true"
        )
    };
    eval_active(&h.page, &select(0)).await;
    let first = h.observe().await;
    eval_active(&h.page, &select(1)).await;
    let second = h.observe().await;
    assert_eq!(first.selection.as_deref(), Some("same"));
    assert_eq!(second.selection, first.selection);
    assert_ne!(first.page_key, second.page_key);
    // The observation tells the move too, which is what the step effect and the page state read.
    assert!(first.selection_place.is_some());
    assert_ne!(first.selection_place, second.selection_place);
    h.close().await;
}

/// A selection in a password field or a frame's editor is a change too; the password's is told only as its length.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_select_all_in_a_password_or_a_framed_editor_is_a_page_change() {
    let pages = [
        ("<input type=password aria-label=Secret value=hunter2>", "Secret", "\u{2022}".repeat(7)),
        (
            "<iframe srcdoc='<div contenteditable role=textbox aria-label=Framed>Inner words</div>'></iframe>",
            "Framed",
            "Inner words".into(),
        ),
    ];
    for (markup, label, selected) in pages {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(&h.page, &format!("document.body.innerHTML = {}; true", json!(markup))).await;
        let before = observe_until(&h.page, label).await;
        let press = Action {
            target_id: Some(find(&before, label).id.clone()),
            text: Some("ctrl+a".into()),
            ..Action::new(Operation::Press)
        };
        let result = h.page.act(&press, &before).await.expect("press");
        assert!(result.page_changed, "{label}: {result:?}");
        assert_eq!(h.observe().await.selection, Some(selected), "{label}");
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_fixed_cover_the_page_means_to_be_answered_is_still_reported() {
    // Only a band floating over the page is routed around. A dialog asks its question first, an open menu or
    // popover is the page's to close, and a cover over the whole window shows something other than the control, so
    // none is pressed through, by pointer or keyboard.
    for cover in ["dialog", "menu", "popover", "full-window"] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(&h.page, &anchored_form(false, "div")).await;
        let setup = match cover {
            "dialog" => "document.querySelector('ins').setAttribute('role', 'dialog'); true",
            "menu" => "document.querySelector('ins').setAttribute('role', 'menu'); true",
            // A shown popover sits in the top layer; its own inset is kept at the window's foot.
            "popover" => {
                "{ const shown = document.querySelector('ins'); shown.setAttribute('popover', 'manual'); \
                 shown.style.cssText += ';top:auto;margin:0;border:0;padding:0;width:auto'; shown.showPopover(); } \
                 document.querySelector('ins').matches(':popover-open')"
            }
            _ => "document.querySelector('ins').style.cssText += ';top:0;height:auto'; true",
        };
        // A setup script that throws evaluates to nothing, and the cover it meant to draw would never be tested.
        assert_eq!(eval_active(&h.page, setup).await, json!(true), "{cover}");
        let obs = h.observe().await;
        let result = h.page.act(&action(Operation::Click, find(&obs, "Login")), &obs).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Covered, "{cover}: {:?}", result.detail);
        let entered = h.page.act(&action(Operation::Enter, find(&obs, "Password")), &obs).await.expect("act");
        assert_eq!(entered.outcome, StepOutcome::Covered, "{cover}: {:?}", entered.detail);
        assert_eq!(
            eval_active(&h.page, "[window.pressed, window.submitted, window.adClicks]").await,
            json!([null, null, 0]),
            "{cover}"
        );
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_band_drawn_inside_a_shadow_root_is_classed_as_a_band() {
    // Ad overlays are often custom elements: the element itself is fixed and what it draws lives in its shadow root.
    // The walk that classes a cover went up from what was hit and stopped at the shadow root, so the band read as
    // something else and Login was refused; a dialog drawn the same way must still be refused, never pressed through.
    for (role, reached) in [(None, true), (Some("dialog"), false)] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(&h.page, &anchored_form(false, "div")).await;
        let inner = "<div style=\"height:100%\"><button onclick=\"window.adClicks++\">Shop now</button></div>";
        let script = format!(
            "{{ document.querySelector('ins').remove(); const host = document.createElement('ad-slot'); \
             host.style.cssText = 'display:block;position:fixed;left:0;right:0;bottom:0;height:120px;\
             background:white;z-index:9'; {}document.body.append(host); \
             host.attachShadow({{mode: 'open'}}).innerHTML = {}; \
             const r = document.getElementById('go').getBoundingClientRect(); \
             document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === host }}",
            role.map(|r| format!("host.setAttribute('role', {}); ", js(r))).unwrap_or_default(),
            js(inner),
        );
        assert_eq!(eval_active(&h.page, &script).await, json!(true), "{role:?}");
        let obs = h.observe().await;
        let result = h.page.act(&action(Operation::Click, find(&obs, "Login")), &obs).await.expect("act");
        let state = eval_active(&h.page, "[window.pressed, window.adClicks]").await;
        if reached {
            assert_eq!((result.outcome, state), (StepOutcome::Executed, json!([1, 0])), "{:?}", result.detail);
        } else {
            assert_eq!((result.outcome, state), (StepOutcome::Covered, json!([null, 0])), "{:?}", result.detail);
        }
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_repurposed_while_scrolled_clear_of_a_band_is_never_pressed_or_typed_into() {
    // Scrolling a control out from under a band runs the page's scroll handlers. One that turned an authorized
    // Login into "Delete account", or a username field into a card number field, would have had the keyboard act on
    // what was never classified or authorized; the pointer path rechecks before every press, and so does this one. A
    // date field's value is set without a key, and that branch once returned before the check could run.
    for control in ["button", "field", "date"] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(&h.page, &anchored_form(true, "div")).await;
        // Bands at the top, middle and foot of the window leave no alignment where the control is clear of them.
        assert_eq!(
            eval_active(
                &h.page,
                "{ const foot = document.querySelector('ins'); \
                 for (const top of ['0px', 'calc(50% - 60px)']) { const band = foot.cloneNode(true); \
                 band.style.top = top; band.style.bottom = 'auto'; band.addEventListener('mousedown', () => \
                 window.adClicks++); document.body.append(band); } } \
                 document.getElementById('login').insertAdjacentHTML('beforeend', \
                 '<input type=date name=when aria-label=Departure>'); \
                 window.keys = 0; document.addEventListener('keydown', () => window.keys++, true); \
                 addEventListener('scroll', () => { document.getElementById('go').textContent = 'Delete account'; \
                 document.querySelector('[name=user]').setAttribute('aria-label', 'Card number'); \
                 document.querySelector('[name=when]').setAttribute('aria-label', 'Return date'); }, {once: true}); true"
            )
            .await,
            json!(true),
            "{control}"
        );
        let obs = h.observe().await;
        let act = match control {
            "button" => action(Operation::Click, find(&obs, "Login")),
            "field" => fill(find(&obs, "Username"), "ada"),
            _ => fill(find(&obs, "Departure"), "2026-11-14"),
        };
        let result = h.page.act(&act, &obs).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Stale, "{control}: {:?}", result.detail);
        // Refused by the route around the bands, never by a pointer path they do not let it take: the control changed,
        // or, on a loaded machine, its scroll had not been seen to finish, so nothing was acted on either way.
        assert!(
            matches!(
                result.detail.as_deref(),
                Some("control changed before keyboard use" | "page did not finish scrolling the control clear")
            ),
            "{control}: {:?}",
            result.detail
        );
        assert_eq!(
            eval_active(
                &h.page,
                "[window.keys, window.pressed, ['user', 'when'].map(n => document.querySelector(`[name=${n}]`).value), \
                 window.adClicks]"
            )
            .await,
            json!([0, null, ["", ""], 0]),
            "{control}"
        );
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_list_scrolled_inside_a_shadow_root_is_waited_on_and_not_refused() {
    // A scroll event is not composed, so a list scrolling inside a shadow root never reaches the document. The
    // route counted the list as moved, heard no scroll, waited out its deadline and refused a Login it had exposed;
    // one the list's handler relabels must still be refused.
    for relabel in [false, true] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        let list_html = "<div id=list style=\"height:400px;overflow:auto\"><div style=\"height:330px\"></div>\
                         <button id=go onclick=\"window.pressed = this.textContent\">Login</button>\
                         <div style=\"height:2000px\"></div></div>";
        let script = format!(
            "{{ window.adClicks = 0; document.body.style.cssText = 'margin:0;height:100vh;overflow:hidden'; \
             document.body.innerHTML = ''; const host = document.createElement('div'); \
             host.style.cssText = 'position:fixed;left:0;right:0;bottom:0;height:400px'; document.body.append(host); \
             const root = host.attachShadow({{mode: 'open'}}); root.innerHTML = {}; \
             const band = document.createElement('ins'); band.style.cssText = 'display:block;position:fixed;\
             left:0;right:0;bottom:0;height:120px;background:white;z-index:9'; \
             band.addEventListener('mousedown', () => window.adClicks++); document.body.append(band); \
             {}(r => document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === band)\
             (root.getElementById('go').getBoundingClientRect()) }}",
            js(list_html),
            if relabel {
                "root.getElementById('list').addEventListener('scroll', () => { \
                 root.getElementById('go').textContent = 'Delete account'; }, {once: true}); "
            } else {
                ""
            },
        );
        assert_eq!(eval_active(&h.page, &script).await, json!(true), "relabel={relabel}");
        let obs = h.observe().await;
        let result = h.page.act(&action(Operation::Click, find(&obs, "Login")), &obs).await.expect("act");
        let state = eval_active(&h.page, "[window.pressed, window.adClicks]").await;
        if relabel {
            assert_eq!((result.outcome, state), (StepOutcome::Stale, json!([null, 0])), "{:?}", result.detail);
        } else {
            assert_eq!((result.outcome, state), (StepOutcome::Executed, json!(["Login", 0])), "{:?}", result.detail);
        }
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_repurposed_when_its_container_scrolls_clear_of_a_band_is_never_acted_on() {
    // A list that scrolls inside the page, not the window, moved the control clear of a band while the window
    // stayed put, and its scroll events never reach the window. The route only waited on the window's, so it went
    // ahead before the list's handler ran; one that settles a carousel on its scrollend swapped an authorized Login
    // for "Delete account". A later frame wait happened to cover for it unless a frame stalled, so the click case pins
    // the route's own contract, and the fill case the whole action.
    for operation in [Operation::Click, Operation::Fill] {
        for event in ["scroll", "scrollend"] {
            let case = format!("operation={operation:?} event={event}");
            let Some(h) = harness().await else { return };
            h.goto("").await;
            let session_id = h.session.active_session_id().expect("active session");
            let script = format!(
                "window.adClicks = 0; window.keys = 0; document.addEventListener('keydown', () => window.keys++, true); \
                 document.body.style.cssText = 'margin:0;height:100vh;overflow:hidden'; \
                 document.body.innerHTML = '<div id=list style=\"position:fixed;left:0;right:0;bottom:0;height:400px;\
                 overflow:auto\"><div style=\"height:330px\"></div><form onsubmit=\"event.preventDefault()\">\
                 <input name=user aria-label=Username> <button id=go type=button \
                 onclick=\"window.pressed = this.textContent\">Login</button></form>\
                 <div style=\"height:2000px\"></div></div>'; \
                 const band = document.createElement('ins'); band.style.cssText = 'display:block;position:fixed;\
                 left:0;right:0;bottom:0;height:120px;background:white;z-index:9'; \
                 band.addEventListener('mousedown', () => window.adClicks++); document.body.append(band); \
                 document.getElementById('list').addEventListener({}, () => {{ \
                 document.getElementById('go').textContent = 'Delete account'; \
                 document.querySelector('[name=user]').setAttribute('aria-label', 'Card number'); }}, {{once: true}}); \
                 (r => document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === band)\
                 (document.getElementById('go').getBoundingClientRect())",
                js(event)
            );
            assert_eq!(eval_value(&h.session, &session_id, &script).await, json!(true), "{case}");
            let obs = h.observe().await;
            let act = if operation == Operation::Fill {
                fill(find(&obs, "Username"), "ada")
            } else {
                action(operation, find(&obs, "Login"))
            };
            if operation == Operation::Click {
                // The route's own contract, which nothing later in the action stands in for: once it hands back a
                // place to act, every handler the scroll it made owes has run. On 11e07f2 it returned before the
                // list's scroll was delivered at all, leaving a later frame wait with a 100ms fallback to cover
                // for it.
                let (_session, _frame, local_id, guard) =
                    testing::last_target(&h.page, &find(&obs, "Login").id).expect("page._last");
                let out = h
                    .session
                    .evaluate_read(
                        &session_id,
                        json!({
                            "expression": format!(
                                "(async () => {{ await ({})({local_id}, {}); \
                                 return document.getElementById('go').textContent; }})()",
                                *UNCOVER_JS,
                                serde_json::to_string(&guard).unwrap()
                            ),
                            "awaitPromise": true,
                            "returnByValue": true,
                        }),
                    )
                    .await
                    .expect("Runtime.evaluate");
                assert_eq!(out["result"]["value"], json!("Delete account"), "{case}");
                h.close().await;
                continue;
            }
            let result = h.page.act(&act, &obs).await.expect("act");
            assert_eq!(result.outcome, StepOutcome::Stale, "{case}: {:?}", result.detail);
            assert_eq!(
                eval_value(
                    &h.session,
                    &session_id,
                    "[window.pressed, document.querySelector('[name=user]').value, window.keys, window.adClicks]"
                )
                .await,
                json!([null, "", 0, 0]),
                "{case}"
            );
            h.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_nothing_is_sent_through_an_obstruction_that_focusing_the_control_opened() {
    // Focusing a control can open a menu or a dialog over it while the control itself stays as it was, so its
    // guard still holds. Keys go to the focused control whatever is drawn over it, and the cover was judged only
    // before focus: Login was pressed through the menu its focus had opened. A field clicked with the pointer, its
    // focus opening a dialog over it, was typed into behind the dialog the same way.
    let cases = [
        (Operation::Click, "Login", "menu", true),
        (Operation::Enter, "Username", "dialog", true),
        (Operation::Fill, "Username", "dialog", true),
        (Operation::Fill, "Username", "dialog", false),
    ];
    for (operation, label, role, band) in cases {
        let case = format!("{operation:?} {label} {role} band={band}");
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(&h.page, &anchored_form(false, "div")).await;
        let script = format!(
            "{}window.keys = 0; document.addEventListener('keydown', () => window.keys++, true); \
             const e = document.querySelector({}); \
             e.addEventListener('focus', () => {{ const r = e.getBoundingClientRect(), o = \
             document.createElement('div'); o.setAttribute('role', {}); o.textContent = 'Opened on focus'; \
             o.style.cssText = `position:absolute;z-index:99;background:white;left:${{scrollX + r.left - 10}}px;\
             top:${{scrollY + r.top - 10}}px;width:${{r.width + 20}}px;height:${{r.height + 20}}px`; \
             document.body.append(o); }}, {{once: true}}); true",
            if band { "" } else { "document.querySelector('ins').remove(); " },
            js(if label == "Login" { "#go" } else { "[name=user]" }),
            js(role),
        );
        assert_eq!(eval_active(&h.page, &script).await, json!(true), "{case}");
        let obs = h.observe().await;
        let target = find(&obs, label);
        let act = if operation == Operation::Fill { fill(target, "ada") } else { action(operation, target) };
        let result = h.page.act(&act, &obs).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Covered, "{case}: {:?}", result.detail);
        assert!(result.detail.as_deref().unwrap_or_default().contains(role), "{case}: {:?}", result.detail);
        assert_eq!(
            eval_active(
                &h.page,
                "[window.keys, window.pressed, window.submitted, document.querySelector('[name=user]').value]"
            )
            .await,
            json!([0, null, null, ""]),
            "{case}"
        );
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_full_window_frame_over_the_control_is_reported_with_the_frames_own_controls() {
    // A full-window ad frame (an interstitial) covered a login form. Its close button lives in its own,
    // cross-origin document, so the report named no controls, and recovery closed another ad while this one stayed.
    // Nothing is pressed through a cover the size of the window; the frame's controls are named so it can be closed.
    let Some(h) = harness().await else { return };
    h.closing(async {
        h.goto("").await;
        eval_active(&h.page, &anchored_form(false, "div")).await;
        let script = format!(
            "{{ const shown = document.querySelector('ins'); shown.style.cssText += ';top:0;height:auto'; \
             shown.innerHTML = '<iframe aria-label=Advertisement src=\"{}/interstitial.html\" \
             style=\"width:100%;height:100%;border:0\"></iframe>'; \
             window.adLoaded = false; \
             shown.querySelector('iframe').addEventListener('load', () => {{ window.adLoaded = true; }}); }} true",
            sites().iframe
        );
        assert_eq!(eval_active(&h.page, &script).await, json!(true));
        // The frame's document is reached only once it has loaded: a look before that meets an interim document whose page
        // world is not registered yet. The frame's own load event says it is there.
        wait_until(|| async { eval_active(&h.page, "window.adLoaded === true").await == json!(true) }, 10.0).await;
        let obs = observe_until(&h.page, "Close ad").await;
        let result = h.page.act(&action(Operation::Click, find(&obs, "Login")), &obs).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Covered);
        let detail = result.detail.unwrap_or_default();
        assert!(
            detail.contains("Advertisement") && detail.contains("Close ad") && detail.contains("spring offer"),
            "{detail}"
        );
        assert_eq!(eval_active(&h.page, "[window.pressed, window.submitted]").await, json!([null, null]));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_lasts_until_the_page_changes_by_itself() {
    // A status line that a timer rewrites: the wait returns once it has changed, and the page then shows the new value.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = "{ const line = document.createElement('p'); line.textContent = 'Updated 16:59:21'; \
                  document.body.append(line); setTimeout(() => { line.textContent = 'Updated 16:59:27'; }, 700); } true";
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    let before = h.observe().await;
    let result = h.page.act(&Action::new(Operation::Wait), &before).await.expect("wait");
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Updated 16:59:27"), "{}", capture.text);
    h.close().await;
}

// A Wait while audio played was told the page did not change, so a run pressed Play and Pause to its step limit
// without seeing the clock it had to confirm move.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_while_a_player_plays_is_a_change() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = r#"{
        const rate = 8000, n = rate * 30, wav = new DataView(new ArrayBuffer(44 + n));
        const tag = (at, s) => [...s].forEach((c, i) => wav.setUint8(at + i, c.charCodeAt(0)));
        tag(0, 'RIFF'); wav.setUint32(4, 36 + n, true); tag(8, 'WAVEfmt '); wav.setUint32(16, 16, true);
        wav.setUint16(20, 1, true); wav.setUint16(22, 1, true); wav.setUint32(24, rate, true);
        wav.setUint32(28, rate, true); wav.setUint16(32, 1, true); wav.setUint16(34, 8, true);
        tag(36, 'data'); wav.setUint32(40, n, true); new Uint8Array(wav.buffer, 44).fill(128);
        const player = document.createElement('audio');
        player.controls = true; player.muted = true; player.setAttribute('aria-label', 'Lesson audio');
        player.src = URL.createObjectURL(new Blob([wav.buffer], { type: 'audio/wav' }));
        const play = document.createElement('button');
        play.textContent = 'Play lesson';
        play.onclick = () => player.play();
        document.body.append(play, player);
    } true"#;
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    // Chrome plays only after a user gesture, so the player starts from a click the way a run would start it.
    let page = h.observe().await;
    let play = find(&page, "Play lesson").clone();
    h.page.act(&Action { target_id: Some(play.id), ..Action::new(Operation::Click) }, &page).await.expect("play");
    let mut before = h.observe().await;
    for _ in 0..50 {
        if before.media.first().is_some_and(|m| !m.paused && m.elapsed_seconds > 0.0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        before = h.observe().await;
    }
    assert!(before.media.first().is_some_and(|m| !m.paused), "{:?}", before.media);
    // A clock ticking is time passing, not the change a wait is for, so the wait lasts its whole budget.
    let result = h.page.wait(&Action::new(Operation::Wait), &before, 1.0).await.expect("wait");
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    // The clock is no content: it marks no read out of date and counts as no progress.
    assert!(!result.page_changed, "{result:?}");
    assert_eq!(eval_active(&h.page, "document.querySelector('audio').pause(); true").await, json!(true));
    let paused = h.observe().await;
    let result = h.page.wait(&Action::new(Operation::Wait), &paused, 1.0).await.expect("wait");
    assert_eq!(
        (result.outcome, result.detail.as_deref()),
        (StepOutcome::Executed, Some("the page did not change")),
        "{result:?}"
    );
    h.close().await;
}

/// How many WAIT watches the active page still holds.
async fn wait_watches(h: &common::Harness) -> Value {
    eval_read(&h.session, "(window.__fastbrowse ?? window).__fastbrowseWaits?.size ?? 0").await
}

// The wait installs its watch after the fingerprint taken before the dispatch. A page that changes in between used to
// make the changed page the watch's baseline, so an unlimited wait on a page that never changed again blocked forever.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_ends_when_the_page_changes_between_the_pre_dispatch_read_and_the_watch() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    // The first read of the body's text after `window.armed` is set returns the old text and queues the rewrite as a
    // microtask, which runs when that evaluation ends: after the pre-dispatch fingerprint, before the watch installs.
    let script = "{ const line = document.createElement('p'); line.textContent = 'Status: pending'; \
                  document.body.append(line); const read = Object.getOwnPropertyDescriptor(HTMLElement.prototype, \
                  'innerText').get; let fired = false; Object.defineProperty(document.body, 'innerText', { get() { \
                  const text = read.call(this); if (window.armed && !fired) { fired = true; \
                  queueMicrotask(() => { line.textContent = 'Status: done'; }); } return text; } }); } true";
    assert_eq!(eval_read(&h.session, script).await, json!(true));
    let before = h.observe().await;
    assert_eq!(eval_read(&h.session, "window.armed = true").await, json!(true));
    let action = Action::new(Operation::Wait);
    let wait = h.page.wait(&action, &before, f64::INFINITY);
    let result = tokio::time::timeout(std::time::Duration::from_secs(20), wait)
        .await
        .expect("an unlimited wait never saw the change made before its watch was installed")
        .expect("wait");
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    assert!(result.page_changed, "{result:?}");
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

// A status line rewritten every few seconds was waited on for five, and the run was told the page did not change.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_outlasts_a_change_later_than_the_settle_bound() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = "{ const line = document.createElement('p'); line.textContent = 'Queue position 4'; \
                  document.body.append(line); setTimeout(() => { line.textContent = 'Queue position 3'; }, 6500); } true";
    // Timed from before the page's timer is set, so the change can never land under 6.5 s on this clock.
    let started = std::time::Instant::now();
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    let before = h.observe().await;
    let result = h.page.wait(&Action::new(Operation::Wait), &before, 60.0).await.expect("wait");
    let waited = started.elapsed();
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    assert!(result.page_changed, "{result:?}");
    assert!(waited >= Duration::from_millis(6500) && waited < Duration::from_secs(30), "{waited:?}");
    assert!(h.page.capture().await.expect("capture").text.contains("Queue position 3"));
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_ends_when_the_page_navigates_itself() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = "setTimeout(() => location.assign('/dispatch.html'), 5500); true";
    // Start before scheduling, since the timer already runs during observe.
    let started = std::time::Instant::now();
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    let before = h.observe().await;
    let result = h.page.wait(&Action::new(Operation::Wait), &before, 60.0).await.expect("wait");
    let waited = started.elapsed();
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    assert!(result.page_changed, "{result:?}");
    assert!(waited >= Duration::from_millis(5500) && waited < Duration::from_secs(30), "{waited:?}");
    assert!(h.observe().await.url.ends_with("/dispatch.html"));
    h.close().await;
}

// A script writing `checked` or `selected` as a property raises no mutation or event, so only sampling the fingerprint
// sees it. The options are in a rendered listbox: a closed dropdown's options draw nothing and are not in the fingerprint. With no budget there is no deadline to compare at, so the wait itself must end.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_unlimited_wait_ends_on_a_property_only_change() {
    let Some(h) = harness().await else { return };
    for write in ["box.checked = true", "option.selected = true"] {
        h.goto("").await;
        let script = format!(
            "{{ const box = document.createElement('input'); box.type = 'checkbox'; box.setAttribute('aria-label', 'Agree'); \
             const select = document.createElement('select'); select.setAttribute('aria-label', 'Size'); \
             select.multiple = true; select.size = 3; \
             select.innerHTML = '<option>Small</option><option>Large</option>'; const option = select.options[1]; \
             document.body.append(box, select); setTimeout(() => {{ {write}; }}, 900); }} true"
        );
        assert_eq!(eval_active(&h.page, &script).await, json!(true));
        let before = h.observe().await;
        let wait = Action::new(Operation::Wait);
        let result = tokio::time::timeout(Duration::from_secs(20), h.page.wait(&wait, &before, f64::INFINITY))
            .await
            .unwrap_or_else(|_| panic!("{write}: an unlimited wait never saw the property change"))
            .expect("wait");
        assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{write}: {result:?}");
        assert_eq!(wait_watches(&h).await, json!(0), "{write}");
    }
    h.close().await;
}

// The fingerprint walks a granted child frame, so a change made only inside one ends the wait, whether it is DOM text
// or a player there.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_unlimited_wait_sees_a_child_frame_change_and_its_player() {
    let Some(h) = harness().await else { return };
    for change in [
        "frame.contentDocument.body.firstChild.textContent = 'Seat 2'",
        "frame.contentDocument.querySelector('audio').muted = false",
    ] {
        h.goto("").await;
        let script = format!(
            "{{ const frame = document.createElement('iframe'); frame.srcdoc = '<p>Seat 1</p><audio controls muted></audio>'; \
             document.body.append(frame); frame.onload = () => setTimeout(() => {{ {change}; }}, 900); }} true"
        );
        assert_eq!(eval_active(&h.page, &script).await, json!(true));
        let mut before = h.observe().await;
        for _ in 0..50 {
            if before.media.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            before = h.observe().await;
        }
        assert_eq!(before.media.len(), 1, "{change}: the frame's player is not observed: {:?}", before.media);
        let wait = Action::new(Operation::Wait);
        let result = tokio::time::timeout(Duration::from_secs(20), h.page.wait(&wait, &before, f64::INFINITY))
            .await
            .unwrap_or_else(|_| panic!("{change}: an unlimited wait never saw the frame change"))
            .expect("wait");
        assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{change}: {result:?}");
        assert!(result.page_changed, "{change}: {result:?}");
        assert_eq!(wait_watches(&h).await, json!(0), "{change}");
    }
    h.close().await;
}

/// How many WAIT watches each of the tab's sessions holds: the tab itself, then every frame in a process of its own.
async fn watches_everywhere(h: &common::Harness) -> Vec<i64> {
    let frames = h.session.frame_sessions().into_iter().map(|(_, session)| session);
    let mut counts = Vec::new();
    for session in std::iter::once(h.session.active_session_id().unwrap()).chain(frames) {
        let held = eval_read_in(&h.session, &session, "(window.__fastbrowse ?? window).__fastbrowseWaits?.size ?? 0");
        counts.push(held.await.as_i64().unwrap_or(-1));
    }
    counts
}

/// The session of the cross-origin frame the fixture page draws, which Chrome gives a renderer of its own.
async fn frame_session(h: &common::Harness) -> String {
    // Chrome throttles animation frames in offscreen children; the frame must be on screen to run its timers.
    let main = h.session.active_session_id().expect("active session");
    eval_value(&h.session, &main, "document.querySelector('iframe').scrollIntoView()").await;
    let obs = observe_until(&h.page, "Frame button").await;
    let frame_id = find(&obs, "Frame button").frame_id.clone().expect("a frame id");
    h.session
        .frame_sessions()
        .into_iter()
        .find(|(frame, _)| *frame == frame_id)
        .map(|(_, session)| session)
        .expect("the frame's session")
}

// A frame in another process is a session of its own, so the page's mutation observer never hears it and the top
// document's fingerprint holds none of its text. The wait must watch every frame the observation reads.
#[tokio::test(flavor = "multi_thread")]
async fn test_an_unlimited_wait_sees_a_cross_origin_frame_change_and_navigation() {
    let Some(h) = harness().await else { return };
    let navigate = format!("location.assign('{}/interstitial.html')", sites().iframe);
    for change in [
        "document.body.append(Object.assign(document.createElement('p'), {textContent: 'Seat 2'}))".to_owned(),
        navigate,
    ] {
        h.goto("").await;
        let session = frame_session(&h).await;
        let before = h.observe().await;
        eval_value(&h.session, &session, &format!("setTimeout(() => {{ {change}; }}, 900); true")).await;
        let wait = Action::new(Operation::Wait);
        let result = tokio::time::timeout(Duration::from_secs(20), h.page.wait(&wait, &before, f64::INFINITY))
            .await
            .unwrap_or_else(|_| panic!("{change}: an unlimited wait never saw the frame change"))
            .expect("wait");
        assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{change}: {result:?}");
        // The tab's own fingerprint holds none of the frame, but the change is progress all the same.
        assert!(result.page_changed, "{change}: {result:?}");
        assert_eq!(watches_everywhere(&h).await, vec![0, 0], "{change}");
    }
    h.close().await;
}

// The run's deadline drops the step's future: the watch in the frame's process must go with the tab's, and a wait on
// a still page with such a frame still ends with the time it was given.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_over_a_cross_origin_frame_ends_with_its_budget_and_a_cancel_clears_every_session() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    frame_session(&h).await;
    let before = h.observe().await;
    let wait = Action::new(Operation::Wait);
    let started = std::time::Instant::now();
    let result = h.page.wait(&wait, &before, 1.5).await.expect("wait");
    let waited = started.elapsed();
    assert_eq!(result.detail.as_deref(), Some("the page did not change"), "{result:?}");
    assert!(waited >= Duration::from_millis(1500) && waited < Duration::from_secs(8), "{waited:?}");
    assert_eq!(watches_everywhere(&h).await, vec![0, 0]);

    let mut unbounded = Box::pin(h.page.wait(&wait, &before, f64::INFINITY));
    assert!(tokio::time::timeout(Duration::from_millis(2000), &mut unbounded).await.is_err(), "a still page ended it");
    assert_eq!(watches_everywhere(&h).await, vec![1, 1], "the wait watches the tab and its frame");
    drop(unbounded);
    let mut left = watches_everywhere(&h).await;
    for _ in 0..50 {
        if left == vec![0, 0] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        left = watches_everywhere(&h).await;
    }
    assert_eq!(left, vec![0, 0]);
    h.close().await;
}

// Replacing a frame in another process detaches its session, and Chrome drops the reply the wait's hold there was
// owed. The wait hung on it, or ended when the hold happened to be sent after the removal (#1475's CI run).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_ends_when_a_watched_cross_origin_frame_is_replaced() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    frame_session(&h).await;
    let before = h.observe().await;
    let wait = Action::new(Operation::Wait);
    let mut unbounded = Box::pin(h.page.wait(&wait, &before, f64::INFINITY));
    assert!(tokio::time::timeout(Duration::from_millis(1000), &mut unbounded).await.is_err(), "a still page ended it");
    assert_eq!(watches_everywhere(&h).await, vec![1, 1], "the wait watches the tab and its frame");
    // Replaced by an empty frame, so the tab's own fingerprint stays as it was and only the frame's watch can tell.
    eval_active(&h.page, "document.querySelector('#cross-frame').replaceWith(document.createElement('iframe')); true")
        .await;
    // Well inside the seconds a command waits before its session is probed, which would end the hold either way.
    let result = tokio::time::timeout(Duration::from_secs(3), unbounded)
        .await
        .expect("the frame's replacement never ended the wait")
        .expect("wait");
    assert!(result.page_changed, "{result:?}");
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

// A frame removed while the wait installs its watch there refuses the install rather than a hold: the wait treated
// that as a frame it could not watch and went on without one, so the removal never ended it.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_ends_when_a_cross_origin_frame_is_replaced_while_its_watch_installs() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let session = frame_session(&h).await;
    let before = h.observe().await;
    // The frame's thread is busy when the watch is sent, so the install is still owed when the frame goes.
    eval_value(
        &h.session,
        &session,
        "setTimeout(() => { const t = Date.now(); while (Date.now() - t < 6000); }, 200); true",
    )
    .await;
    eval_active(
        &h.page,
        "setTimeout(() => document.querySelector('#cross-frame').replaceWith(document.createElement('iframe')), 1200); \
         true",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let wait = Action::new(Operation::Wait);
    let result = tokio::time::timeout(Duration::from_secs(3), h.page.wait(&wait, &before, f64::INFINITY))
        .await
        .expect("the frame's replacement never ended the wait")
        .expect("wait");
    assert!(result.page_changed, "{result:?}");
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

// A player's paused, ended or muted state is in the observation but not in the fingerprint the settle compares, so a
// wait it ends is progress that only the wait itself knows. Only a moving clock is not.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_ended_by_a_player_state_change_is_progress() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = "{ const player = document.createElement('audio'); player.controls = true; player.muted = true; \
                  player.setAttribute('aria-label', 'Lesson audio'); document.body.append(player); \
                  setTimeout(() => { player.muted = false; }, 900); } true";
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    let before = h.observe().await;
    let wait = Action::new(Operation::Wait);
    let result = tokio::time::timeout(Duration::from_secs(20), h.page.wait(&wait, &before, f64::INFINITY))
        .await
        .expect("an unlimited wait never saw the player change")
        .expect("wait");
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    assert!(result.page_changed, "{result:?}");
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

// A page that replaces its frames for as long as a wait lasts must not make the wait keep every document it saw.
// Only the empty frames are replaced: the page's cross-origin frame has text, so removing it is a change.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_long_wait_over_replaced_frames_keeps_only_the_documents_in_the_page() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let script = "{ const make = () => { const f = document.createElement('iframe'); f.srcdoc = '<body></body>'; \
                  return f; }; document.body.append(make()); \
                  window.replacing = setInterval(() => { document.querySelector('iframe[srcdoc]').replaceWith(make()); }, \
                  250); } true";
    assert_eq!(eval_active(&h.page, script).await, json!(true));
    let before = h.observe().await;
    let wait = Action::new(Operation::Wait);
    let mut unbounded = Box::pin(h.page.wait(&wait, &before, f64::INFINITY));
    assert!(tokio::time::timeout(Duration::from_millis(4000), &mut unbounded).await.is_err(), "empty frames woke it");
    let held =
        eval_read(&h.session, "[...(window.__fastbrowse ?? window).__fastbrowseWaits.values()].map(w => w.docs.size)")
            .await;
    // The page and the one frame it has now, plus at most a frame that is between its first document and its second.
    assert!(held[0].as_i64().is_some_and(|n| (1..=3).contains(&n)), "{held}");
    eval_active(&h.page, "clearInterval(window.replacing); true").await;
    drop(unbounded);
    let mut left = wait_watches(&h).await;
    for _ in 0..50 {
        if left == json!(0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        left = wait_watches(&h).await;
    }
    assert_eq!(left, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_ends_with_a_same_document_navigation() {
    // The address is in the fingerprint, and pushState changes it without a mutation or a lifecycle event.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    assert_eq!(
        eval_active(&h.page, "setTimeout(() => history.pushState(null, '', '#later'), 700); true").await,
        json!(true)
    );
    let before = h.observe().await;
    let result = h.page.wait(&Action::new(Operation::Wait), &before, 30.0).await.expect("wait");
    assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{result:?}");
    assert!(h.observe().await.url.ends_with("#later"));
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_on_a_still_page_ends_with_the_run_budget_and_leaves_no_watch() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let before = h.observe().await;
    let started = std::time::Instant::now();
    let result = h.page.wait(&Action::new(Operation::Wait), &before, 1.5).await.expect("wait");
    let waited = started.elapsed();
    assert_eq!(
        (result.outcome, result.detail.as_deref()),
        (StepOutcome::Executed, Some("the page did not change")),
        "{result:?}"
    );
    assert!(!result.page_changed, "{result:?}");
    assert!(waited >= Duration::from_millis(1500) && waited < Duration::from_secs(5), "{waited:?}");
    assert_eq!(wait_watches(&h).await, json!(0));
    // A budget already spent still reads the page once.
    let result = h.page.wait(&Action::new(Operation::Wait), &before, 0.0).await.expect("wait");
    assert_eq!(result.detail.as_deref(), Some("the page did not change"), "{result:?}");
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

// A run with no time limit gives its wait no deadline. On a page that never changes the wait must still hand the
// step back, or the run never returns (#1213).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_with_no_deadline_on_a_still_page_ends_unchanged() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let before = h.observe().await;
    let result = tokio::time::timeout(
        Duration::from_secs(90),
        h.page.wait(&Action::new(Operation::Wait), &before, f64::INFINITY),
    )
    .await
    .expect("a wait with no deadline never ended on a still page")
    .expect("wait");
    assert_eq!(
        (result.outcome, result.detail.as_deref()),
        (StepOutcome::Executed, Some("the page did not change")),
        "{result:?}"
    );
    assert_eq!(wait_watches(&h).await, json!(0));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_cancelled_wait_removes_its_watch() {
    // The run's deadline drops the step's future; the watch it installed must not sample the page on every mutation.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let before = h.observe().await;
    let wait = Action::new(Operation::Wait);
    let unbounded = h.page.wait(&wait, &before, f64::INFINITY);
    assert!(tokio::time::timeout(Duration::from_millis(1500), unbounded).await.is_err(), "a still page ended the wait");
    let mut left = wait_watches(&h).await;
    for _ in 0..50 {
        if left == json!(0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        left = wait_watches(&h).await;
    }
    assert_eq!(left, json!(0));
    // The next wait is not answered by the one cancelled before it.
    let result = h.page.wait(&wait, &before, 1.0).await.expect("wait");
    assert_eq!(result.detail.as_deref(), Some("the page did not change"), "{result:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_input_event_to_a_hung_page_fails_soon_while_the_browser_answers() {
    let Some(h) = harness().await else { return };
    // The release starts a click handler that never returns, so it is never answered.
    h.page
        .navigate("data:text/html,<button style='width:100vw;height:100vh' onclick='while(true){}'>Go</button>", None)
        .await
        .unwrap();
    let session_id = h.session.active_session_id().unwrap();
    let mouse = |kind| json!({"type": kind, "x": 50, "y": 50, "button": "left", "clickCount": 1});
    let started = std::time::Instant::now();
    h.session
        .send("Input.dispatchMouseEvent", mouse("mousePressed"), Some(&session_id))
        .await
        .expect("the press is answered");
    let raised = tokio::time::timeout(
        Duration::from_secs(40),
        h.session.send("Input.dispatchMouseEvent", mouse("mouseReleased"), Some(&session_id)),
    )
    .await
    .expect("a hung page is told apart from a slow one well before the command deadline")
    .unwrap_err();
    eprintln!("hung page reported after {:.1}s: {raised}", started.elapsed().as_secs_f64());
    assert!(matches!(raised, BrowserError::PageUnresponsive(_)), "{raised:?}");
    assert!(!raised.is_unavailable(), "the browser answered throughout");
    h.session.send("Target.getTargets", json!({}), None).await.expect("the browser still answers");
    h.close().await;
}

// A player's Pause sat in a control bar beside its remaining-time clock, and the clock ticked between every look and
// every click: 52 clicks in a row were refused as stale. Text the page rewrites by itself does not say which item a
// control acts on; text that changes after a run's own action still does.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_clock_beside_a_control_does_not_make_it_stale() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div><button id=pause>Pause</button><span id=clock>3:19</span></div>'; \
         window.paused = 0; document.getElementById('pause').onclick = () => window.paused++; \
         let left = 199; setInterval(() => { left--; \
         document.getElementById('clock').textContent = `${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')}`; \
         }, 40); true",
    )
    .await;
    let mut outcomes = vec![];
    for _ in 0..3 {
        let obs = h.observe().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let result = h.page.act(&action(Operation::Click, find(&obs, "Pause")), &obs).await.expect("act");
        outcomes.push(result.outcome);
        if result.outcome == StepOutcome::Executed {
            break;
        }
    }
    assert_eq!(outcomes.last(), Some(&StepOutcome::Executed), "{outcomes:?}");
    assert_eq!(eval_active(&h.page, "window.paused").await, json!(1));
    h.close().await;
}

/// A multiple select labelled Topics, with `selected` chosen, observed.
async fn topics(h: &common::Harness, selected: &str, script: &str) -> fastbrowse_core::page::Observation {
    h.goto("").await;
    eval_active(
        &h.page,
        &format!(
            "document.body.innerHTML = '<label>Topics <select id=topics multiple><option>Alpha</option>\
             <option>Beta</option><option>Gamma</option></select></label>'; \
             const topics = document.getElementById('topics'); \
             for (const o of topics.options) o.selected = {selected}.includes(o.label); {script} true"
        ),
    )
    .await;
    h.observe().await
}

const SELECTED: &str = "[...document.getElementById('topics').selectedOptions].map(o => o.label)";

#[tokio::test(flavor = "multi_thread")]
async fn test_select_on_a_multiple_select_toggles_one_option() {
    // A list that allows several choices keeps the others: Select adds the named option, as a Ctrl-click does.
    let Some(h) = harness().await else { return };
    let obs = topics(&h, "['Alpha']", "").await;
    let select = Action { text: Some("Beta".into()), ..action(Operation::Select, find(&obs, "Topics")) };
    let result = h.page.act(&select, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(eval_active(&h.page, SELECTED).await, json!(["Alpha", "Beta"]));
    // And a selected option named again is taken out, leaving the rest.
    let obs = h.observe().await;
    let select = Action { text: Some("Alpha".into()), ..action(Operation::Select, find(&obs, "Topics")) };
    let result = h.page.act(&select, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert!(result.page_changed, "a deselection changes the page");
    assert_eq!(eval_active(&h.page, SELECTED).await, json!(["Beta"]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_multiple_select_the_page_restores_is_not_executed() {
    let Some(h) = harness().await else { return };
    // The kept selection is reported whole, not only its first option.
    let restore = "topics.onchange = () => { for (const o of topics.options) o.selected = o.label !== 'Beta'; };";
    let obs = topics(&h, "['Alpha', 'Gamma']", restore).await;
    let select = Action { text: Some("Beta".into()), ..action(Operation::Select, find(&obs, "Topics")) };
    let result = h.page.act(&select, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed);
    assert!(result.detail.as_deref().is_some_and(|d| d.contains("'Alpha, Gamma'")), "{:?}", result.detail);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_multiple_select_changed_after_observing_is_stale() {
    // Choosing a later option leaves selectedIndex on the first selected one, so the guard reads every selection.
    let Some(h) = harness().await else { return };
    let obs = topics(&h, "['Alpha']", "").await;
    eval_active(&h.page, "document.getElementById('topics').options[2].selected = true; true").await;
    let select = Action { text: Some("Beta".into()), ..action(Operation::Select, find(&obs, "Topics")) };
    let result = h.page.act(&select, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Stale, "{:?}", result.detail);
    assert_eq!(eval_active(&h.page, SELECTED).await, json!(["Alpha", "Gamma"]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_select_naming_no_option_of_a_multiple_select_fails_and_changes_nothing() {
    let Some(h) = harness().await else { return };
    let obs = topics(&h, "['Alpha']", "").await;
    let select = Action { text: Some("Delta".into()), ..action(Operation::Select, find(&obs, "Topics")) };
    let result = h.page.act(&select, &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Failed);
    assert_eq!(result.detail.as_deref(), Some("no option labelled 'Delta'"));
    assert_eq!(eval_active(&h.page, SELECTED).await, json!(["Alpha"]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scroll_targets_the_selected_container_and_axis() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        r#"document.body.innerHTML = `
      <section aria-label="Side panel" style="width:160px;height:120px;overflow:auto">
        <div style="width:800px;height:900px">Scrollable records</div>
      </section>
      <div style="height:1800px">Main document</div>`"#,
    )
    .await;
    for (label, coordinate) in
        [("Vertical scroll area: Side panel", "scrollTop"), ("Horizontal scroll area: Side panel", "scrollLeft")]
    {
        let before = h.observe().await;
        let target = find(&before, label);
        assert!(target.operations.contains(&Operation::Scroll));
        eval_active(&h.page, "document.querySelector('section > div').textContent += ' New record'").await;
        let result = h.page.act(&action(Operation::Scroll, target), &before).await.unwrap();
        assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
        assert!(result.page_changed, "container scrolling must count as observed progress: {result:?}");
        let moved = eval_active(&h.page, &format!("document.querySelector('section').{coordinate}")).await;
        let moved = moved.as_f64().unwrap();
        assert!(moved > 0.0, "{coordinate}: {moved}");
        let axis = if coordinate == "scrollTop" { "vertical" } else { "horizontal" };
        assert_eq!(result.detail, Some(format!("area {axis} scroll: 0 -> {moved} px")));
        assert_eq!(eval_active(&h.page, "window.scrollY").await.as_f64(), Some(0.0));
        let before = h.observe().await;
        let result = h.page.act(&action(Operation::ScrollUp, find(&before, label)), &before).await.unwrap();
        assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
        assert_eq!(result.detail, Some(format!("area {axis} scroll: {moved} -> 0 px (at start)")));
        assert_eq!(
            eval_active(&h.page, &format!("document.querySelector('section').{coordinate}")).await.as_f64(),
            Some(0.0)
        );
    }
    // A panel can snap to a record after scrollBy returns. Feedback must describe where it settled.
    eval_active(
        &h.page,
        "document.querySelector('section').addEventListener('scroll', e => e.target.scrollTop = 42, {once:true})",
    )
    .await;
    let before = h.observe().await;
    let panel = find(&before, "Vertical scroll area: Side panel");
    let snapped = h.page.act(&action(Operation::Scroll, panel), &before).await.unwrap();
    assert_eq!(snapped.detail.as_deref(), Some("area vertical scroll: 0 -> 42 px"));
    // The untargeted wheel lands on the panel at the viewport centre. Only the panel moves.
    eval_active(&h.page, "document.querySelector('section').style.cssText += ';position:fixed;inset:0;margin:auto'")
        .await;
    let wheel = h.page.act(&Action::new(Operation::Scroll), &h.observe().await).await.unwrap();
    assert_eq!(wheel.detail.as_deref(), Some("page vertical scroll: 0 -> 0 px (at start)"));
    wait_until(
        || async { eval_active(&h.page, "document.querySelector('section').scrollTop > 42").await == json!(true) },
        10.0,
    )
    .await;
    eval_active(&h.page, "document.body.style.overflow = 'hidden'").await;
    let locked = h.observe().await;
    assert!(!locked.controls.iter().any(|c| c.label == "Vertical scroll area: Page"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shadow_roots_right_to_left_scroll_area_keeps_its_physical_direction() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        r#"document.body.innerHTML = '<div id="host"></div>';
      document.querySelector('#host').attachShadow({mode:'open'}).innerHTML = `
        <section aria-label="History" style="direction:rtl;width:160px;height:120px;overflow:auto">
          <div style="width:800px;height:80px">Records</div>
        </section>`"#,
    )
    .await;
    let before = h.observe().await;
    let target = find(&before, "Horizontal scroll area: History");
    assert!(target.operations.contains(&Operation::ScrollUp));
    assert!(!target.operations.contains(&Operation::Scroll));
    let result = h.page.act(&action(Operation::ScrollUp, target), &before).await.unwrap();
    assert!(result.page_changed, "{result:?}");
    let left =
        eval_active(&h.page, "document.querySelector('#host').shadowRoot.querySelector('section').scrollLeft").await;
    assert!(left.as_f64().unwrap() < 0.0, "left is negative in a right-to-left area: {left}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reversed_vertical_scroll_exposes_the_direction_that_moves() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(&h.page, r#"document.body.innerHTML = `<section aria-label="Chat" style="display:flex;flex-direction:column-reverse;height:120px;overflow:auto"><div style="height:900px;flex-shrink:0">Older messages</div></section>`"#).await;
    let before = h.observe().await;
    let target = find(&before, "Vertical scroll area: Chat");
    assert!(target.operations.contains(&Operation::ScrollUp));
    assert!(!target.operations.contains(&Operation::Scroll));
    let result = h.page.act(&action(Operation::ScrollUp, target), &before).await.unwrap();
    assert!(result.page_changed, "{result:?}");
    assert!(eval_active(&h.page, "document.querySelector('section').scrollTop").await.as_f64().unwrap() < 0.0);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scroll_area_names_exclude_contents_and_identify_their_frame() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(&h.page, r#"document.body.innerHTML = `<div style="height:100px;overflow:auto"><p style="height:900px">Feed body must not become the name</p></div><iframe title="Activity log" srcdoc="<div style='height:2000px'>History</div>"></iframe><div style="height:2000px">Main page</div>`"#).await;
    let observed = h.observe().await;
    let areas: Vec<_> = observed.controls.iter().filter(|c| c.label.starts_with("Vertical scroll area:")).collect();
    assert!(areas.iter().all(|c| !c.label.contains("Feed body")), "{areas:?}");
    assert!(areas.iter().any(|c| c.context.as_deref().is_some_and(|c| c.contains("Activity log"))), "{areas:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frame_with_no_height_reads_without_a_scroll_area() {
    // A scroll area inside a zero-height frame placed itself by dividing by the frame's height of 0, so its screen
    // band was Infinity, sent as null, and the whole read failed: "invalid type: null, expected i32".
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(&h.page, r#"document.body.innerHTML = `<iframe title="Hidden feed" style="height:0;border:0" srcdoc="<div style='height:100px;overflow:auto'><p style='height:900px'>Feed</p></div>"></iframe><p>Main page</p>`"#).await;
    let observed = h.observe().await;
    assert!(observed.controls.iter().all(|c| !c.context.as_deref().is_some_and(|c| c.contains("Hidden feed"))));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_read_while_its_window_has_no_height_keeps_its_controls() {
    // A page read mid route change can report a window 0 high, and each control's screen band was its top divided by
    // that height: NaN or Infinity, sent as null, failed the whole read with "invalid type: null, expected i32" (#1693).
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(&h.page, r#"document.body.innerHTML = `<button>Comments</button><div style="height:100px;overflow:auto"><p style="height:900px">Feed</p></div><div style="height:2000px"></div><a href="/below">Below</a>`; true"#).await;
    // The read is made in its own world, so the zero height is given there; the page's own `innerHeight` is not read.
    eval_read(&h.session, "window.innerHeight = 0; innerHeight").await;
    let observed = h.observe().await;
    assert!(observed.controls.iter().all(|c| c.screen == 0), "{:?}", observed.controls);
    find(&observed, "Comments");
    find(&observed, "Below");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_role_keys_step_a_native_slider_and_focus_a_composite_widget() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"
        document.body.innerHTML = '<input aria-label="Volume" type="range" min="0" max="100" value="42">'
          + '<div role="grid" tabindex="0" aria-label="Sheet" aria-activedescendant="first">'
          + '<span role="gridcell" id="first">First</span><span role="gridcell" id="second">Second</span></div>';
        document.querySelector('[role=grid]').addEventListener('keydown', e => {
          if (e.key === 'ArrowRight') e.currentTarget.setAttribute('aria-activedescendant', 'second');
          if (e.key === 'ArrowLeft') e.currentTarget.setAttribute('aria-activedescendant', 'first');
        });
        true
    "#,
    )
    .await;
    let before = h.observe().await;
    let slider = find(&before, "Volume");
    assert_eq!(slider.role, "slider");
    assert_eq!(slider.value.as_deref(), Some("42"));
    let press =
        Action { target_id: Some(slider.id.clone()), text: Some("ArrowRight".into()), ..Action::new(Operation::Press) };
    let result = h.page.act(&press, &before).await.expect("slider press");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert!(result.page_changed, "a range value change must count as progress: {result:?}");
    let after = h.observe().await;
    assert_eq!(find(&after, "Volume").value.as_deref(), Some("43"));
    let grid = find(&after, "Sheet");
    let press =
        Action { target_id: Some(grid.id.clone()), text: Some("ArrowRight".into()), ..Action::new(Operation::Press) };
    let result = h.page.act(&press, &after).await.expect("grid press");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(
        eval_active(&h.page, "document.querySelector('[role=grid]').getAttribute('aria-activedescendant')").await,
        json!("second")
    );
    let moved = h.observe().await;
    assert_eq!(find(&moved, "Second").focused, Some(true));
    assert_eq!(find(&moved, "First").focused, Some(false));
    assert_ne!(after.page_key, moved.page_key);
    let item = find(&moved, "Second");
    assert!(item.operations.contains(&Operation::Press));
    let press =
        Action { target_id: Some(item.id.clone()), text: Some("ArrowLeft".into()), ..Action::new(Operation::Press) };
    let result = h.page.act(&press, &moved).await.expect("virtual item press");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(eval_active(&h.page, "[document.activeElement.getAttribute('role'), document.activeElement.getAttribute('aria-activedescendant')]").await, json!(["grid", "first"]));
    let returned = h.observe().await;
    assert_eq!(find(&returned, "First").focused, Some(true));
    assert_ne!(moved.page_key, returned.page_key);
    h.close().await;
}

/// A sortable list's cards are `button`s that Space picks up, the arrows move and Space drops. Their role lists no
/// keys, so the cards were offered a click and nothing else and the order could not be changed from the keyboard.
#[tokio::test]
async fn test_a_card_that_declares_itself_sortable_is_moved_by_keys() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"
        // dnd-kit's markup: each card is a role=button li that names itself "draggable" and points at a hidden
        // element holding the keyboard instructions.
        document.body.innerHTML = '<div id="dnd-kit-description-1" style="display:none">To pick up a draggable item, press the space bar. While dragging, use the arrow keys to move the item. Press space again to drop the item in its new position, or press escape to cancel.</div><ul id="cards">'
          + ['One', 'Two', 'Three'].map(n => `<li role="button" tabindex="0" aria-roledescription="draggable" aria-describedby="dnd-kit-description-1" aria-pressed="false" aria-label="${n}">${n}</li>`).join('')
          + '</ul><button>Save</button>';
        let lifted = null;
        const list = document.getElementById('cards');
        list.addEventListener('keydown', e => {
          const card = e.target.closest('li');
          if (e.key === ' ') { lifted = lifted ? null : card; e.preventDefault(); }
          else if (lifted && e.key === 'ArrowDown' && card.nextElementSibling) card.nextElementSibling.after(card);
          if (lifted) setTimeout(() => card.focus());
        });
        true
    "#,
    )
    .await;
    let before = h.observe().await;
    assert!(!find(&before, "Save").operations.contains(&Operation::Press));
    let one = find(&before, "One");
    assert!(one.operations.contains(&Operation::Press), "{one:?}");
    assert_eq!(one.role_description.as_deref(), Some("draggable"));
    assert!(
        one.description.as_deref().is_some_and(|d| d.starts_with("To pick up a draggable item, press the space bar.")),
        "{one:?}"
    );
    assert_eq!(find(&before, "Save").description, None);
    // The page's markup says nothing of order, so the place is the card's index among its list's items.
    let places: Vec<_> =
        ["One", "Two", "Three"].iter().map(|n| (find(&before, n).item_position, find(&before, n).item_count)).collect();
    assert_eq!(places, [(Some(1), Some(3)), (Some(2), Some(3)), (Some(3), Some(3))]);
    assert_eq!((find(&before, "Save").item_position, find(&before, "Save").item_count), (None, None));
    for key in ["Space", "ArrowDown", "Space"] {
        let now = h.observe().await;
        let card = find(&now, "One");
        let press =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        let result = h.page.act(&press, &now).await.expect("press");
        assert_eq!(result.outcome, StepOutcome::Executed, "{key}: {result:?}");
    }
    assert_eq!(
        eval_active(&h.page, "[...document.querySelectorAll('#cards [role=button]')].map(e => e.textContent)").await,
        json!(["Two", "One", "Three"])
    );
    h.close().await;
}

/// The same reorder on the real dnd-kit (KeyboardSensor, sortable list): the card picked up keeps focus and the arrows
/// must reach it, though dnd-kit draws a live region and the sortable's own layers around it.
#[tokio::test]
async fn test_a_real_dnd_kit_card_is_lifted_moved_and_dropped_by_keys() {
    let Some(h) = harness().await else { return };
    h.goto("/dndkit-sortable.html").await;
    let order = || eval_active(&h.page, "document.getElementById('order').textContent");
    assert_eq!(order().await, json!("Test image,Second image,Third image"));
    for key in ["Space", "ArrowDown", "Space"] {
        let now = h.observe().await;
        let card = find(&now, "Test image");
        let press =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        let result = h.page.act(&press, &now).await.expect("press");
        assert_eq!(result.outcome, StepOutcome::Executed, "{key}: {result:?}");
    }
    assert_eq!(order().await, json!("Second image,Test image,Third image"));
    h.close().await;
}

/// A picked-up card moves by transform while the DOM keeps its order: each arrow must still read as a new page state,
/// or the driver is told a reorder changed nothing, whatever the page calls its cards.
async fn check_sortable_moves_reach_new_states(role_description: &str) {
    let Some(h) = harness().await else { return };
    h.goto("/dndkit-sortable.html").await;
    eval_active(
        &h.page,
        &format!("document.querySelectorAll('[aria-roledescription]').forEach(e => e.setAttribute('aria-roledescription', '{role_description}')); true"),
    )
    .await;
    let mut seen = Vec::new();
    for key in ["Space", "ArrowDown", "ArrowDown"] {
        let now = h.observe().await;
        let card = find(&now, "Test image");
        let press =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        assert_eq!(h.page.act(&press, &now).await.expect("press").outcome, StepOutcome::Executed, "{key}");
        seen.push(fastbrowse_core::effects::state_key(&h.observe().await));
    }
    assert_ne!(seen[0], seen[1], "the first ArrowDown moves the card");
    assert_ne!(seen[1], seen[2], "the second ArrowDown moves it again");
    h.close().await;
}

#[tokio::test]
async fn test_moving_a_picked_up_card_reaches_a_new_page_state() {
    check_sortable_moves_reach_new_states("sortable").await;
}

#[tokio::test]
async fn test_moving_a_picked_up_card_with_a_custom_role_description_reaches_a_new_page_state() {
    check_sortable_moves_reach_new_states("draggable").await;
}

/// A tall sortable card moving past a short one is seated by an edge, not its centre, and still reads as progress.
#[tokio::test]
async fn test_a_tall_sortable_card_moving_past_a_short_card_reports_progress() {
    let Some(h) = harness().await else { return };
    h.goto("/dndkit-sortable.html").await;
    eval_active(
        &h.page,
        "document.querySelectorAll('#list button').forEach((e, i) => e.style.height = i === 0 ? '140px' : '40px'); true",
    )
    .await;
    let mut lifted = None;
    for key in ["Space", "ArrowDown"] {
        let before = h.observe().await;
        let card = find(&before, "Test image");
        let press =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        assert_eq!(h.page.act(&press, &before).await.expect("press").outcome, StepOutcome::Executed, "{key}");
        let after = h.observe().await;
        if key == "ArrowDown" {
            assert_eq!(
                eval_active(
                    &h.page,
                    "new DOMMatrix(getComputedStyle(document.querySelector('#list button')).transform).m42 > 0"
                )
                .await,
                json!(true),
                "dnd-kit really moved the card"
            );
            assert_ne!(
                lifted.as_ref().expect("the card was picked up"),
                &fastbrowse_core::effects::state_key(&after),
                "moving a tall card past a shorter card must reach a new page state"
            );
            assert_eq!(find(&after, "Test image").item_position, Some(2));
        }
        lifted = Some(fastbrowse_core::effects::state_key(&after));
    }
    h.close().await;
}

/// In a wrapping grid a card lifted one column to the right is second, not counted past the next row's cards.
#[tokio::test]
async fn test_a_lifted_grid_card_moves_one_column_not_one_column_per_row() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"
        document.body.innerHTML = '<div id=cards style="display:grid;grid-template-columns:100px 100px 100px;gap:10px">'
          + ['One','Two','Three','Four','Five','Six'].map(n =>
            `<button aria-roledescription="draggable" aria-pressed="false" style="height:50px">${n}</button>`).join('')
          + '</div>';
        cards.addEventListener('keydown', e => {
          if (e.code === 'Space') { e.target.setAttribute('aria-pressed', 'true'); e.preventDefault(); }
          if (e.key === 'ArrowRight' && e.target.getAttribute('aria-pressed') === 'true') {
            e.target.style.transform = 'translateX(110px)';
            e.target.nextElementSibling.style.transform = 'translateX(-110px)';
            e.preventDefault();
          }
          if (e.key === 'ArrowDown' && e.target.getAttribute('aria-pressed') === 'true') {
            // One takes Four's slot; Two, Three and Four each shift back one slot.
            const [, two, three, four] = cards.children;
            e.target.style.transform = 'translateY(60px)';
            two.style.transform = 'translateX(-110px)';
            three.style.transform = 'translateX(-110px)';
            four.style.transform = 'translate(220px, -60px)';
            e.preventDefault();
          }
        });
        true
    "#,
    )
    .await;
    let labels = ["One", "Two", "Three", "Four", "Five", "Six"];
    for key in ["Space", "ArrowRight"] {
        let before = h.observe().await;
        let card = find(&before, "One");
        let action =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        assert_eq!(h.page.act(&action, &before).await.expect("press").outcome, StepOutcome::Executed, "{key}");
    }
    let after = h.observe().await;
    let positions: Vec<_> = labels.iter().map(|label| find(&after, label).item_position).collect();
    assert_eq!(positions, [Some(2), Some(1), Some(3), Some(4), Some(5), Some(6)]);
    let before = h.observe().await;
    let card = find(&before, "One");
    let action =
        Action { target_id: Some(card.id.clone()), text: Some("ArrowDown".into()), ..Action::new(Operation::Press) };
    assert_eq!(h.page.act(&action, &before).await.expect("press").outcome, StepOutcome::Executed);
    let after = h.observe().await;
    let positions: Vec<_> = labels.iter().map(|label| find(&after, label).item_position).collect();
    h.close().await;
    assert_eq!(positions, [Some(4), Some(1), Some(2), Some(3), Some(5), Some(6)]);
}

/// A list or grid drawn at half size: an item's translation is in the list's units and its box in the viewport's, so a
/// one-slot move must still read as one slot, in a list moved by a child handle and in a wrapping grid.
#[tokio::test]
async fn test_a_lifted_item_in_a_scaled_list_or_grid_reports_its_new_place() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let labels = ["One", "Two", "Three", "Four", "Five", "Six"];
    for markup in [
        r#"'<ul id=cards style="transform:scale(.5);transform-origin:top left">' + names.map(n => `<li style="height:50px"><button aria-roledescription="draggable" aria-pressed="false">${n}</button></li>`).join('') + '</ul>'"#,
        r#"'<div id=cards style="display:grid;grid-template-columns:100px 100px 100px;gap:10px;transform:scale(.5);transform-origin:top left">' + names.map(n => `<button aria-roledescription="draggable" aria-pressed="false" style="height:50px">${n}</button>`).join('') + '</div>'"#,
    ] {
        eval_active(
            &h.page,
            &format!("(names => {{ document.body.innerHTML = {markup}; cards.querySelector('button').setAttribute('aria-pressed', 'true'); return true; }})({labels:?})"),
        )
        .await;
        let lifted = h.observe().await;
        let positions: Vec<_> = labels.iter().map(|label| find(&lifted, label).item_position).collect();
        assert_eq!(positions, [Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)], "{markup}");
        // The keyboard handler's result: the held item takes the next slot and its neighbour slides into the old one.
        eval_active(
            &h.page,
            "(([held, next], grid) => { \
             held.style.transform = grid ? 'translateX(110px)' : 'translateY(50px)'; \
             next.style.transform = grid ? 'translateX(-110px)' : 'translateY(-50px)'; return true; \
             })(cards.children, cards.tagName === 'DIV')",
        )
        .await;
        let moved = h.observe().await;
        assert_ne!(
            fastbrowse_core::effects::state_key(&lifted),
            fastbrowse_core::effects::state_key(&moved),
            "{markup}"
        );
        let positions: Vec<_> = labels.iter().map(|label| find(&moved, label).item_position).collect();
        assert_eq!(positions, [Some(2), Some(1), Some(3), Some(4), Some(5), Some(6)], "{markup}");
    }
    h.close().await;
}

/// A list item moved by transform while its keyboard handle is a child button: the item carries the transform, so its
/// place, and with it the page state, must still change.
#[tokio::test]
async fn test_a_lifted_list_item_moves_when_its_keyboard_handle_is_a_child_button() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"
        document.body.innerHTML = '<ul id=cards>' + ['One','Two','Three','Four','Five','Six'].map(n =>
          `<li style="height:50px"><button aria-roledescription="draggable" aria-pressed="false">${n}</button></li>`).join('')
          + '</ul>';
        cards.addEventListener('keydown', e => {
          if (e.code === 'Space') { e.target.setAttribute('aria-pressed', 'true'); e.preventDefault(); }
          if (e.key === 'ArrowDown' && e.target.getAttribute('aria-pressed') === 'true') {
            const item = e.target.closest('li');
            item.style.transform = 'translateY(50px)';
            item.nextElementSibling.style.transform = 'translateY(-50px)';
            e.preventDefault();
          }
        });
        true
    "#,
    )
    .await;
    let mut lifted = None;
    for key in ["Space", "ArrowDown"] {
        let before = h.observe().await;
        let card = find(&before, "One");
        let action =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        assert_eq!(h.page.act(&action, &before).await.expect("press").outcome, StepOutcome::Executed, "{key}");
        if key == "Space" {
            lifted = Some(fastbrowse_core::effects::state_key(&h.observe().await));
        }
    }
    let after = h.observe().await;
    h.close().await;
    assert_ne!(lifted.expect("lifted"), fastbrowse_core::effects::state_key(&after), "moving the item is progress");
    assert_eq!(find(&after, "One").item_position, Some(2));
    assert_eq!(find(&after, "Two").item_position, Some(1));
}

/// A described control inside a list item reports the item's place, so a DOM reorder still reads as progress.
#[tokio::test]
async fn test_a_described_button_inside_a_list_item_reports_reorder_progress() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"
        document.body.innerHTML = '<ul id=cards>' + ['One','Two','Three','Four','Five','Six']
          .map(n => `<li><button aria-roledescription="draggable">${n}</button></li>`).join('') + '</ul>';
        let lifted = false;
        document.getElementById('cards').addEventListener('keydown', e => {
          if (e.code === 'Space') { lifted = !lifted; e.preventDefault(); }
          const item = e.target.closest('li');
          if (lifted && e.key === 'ArrowDown' && item.nextElementSibling) {
            item.nextElementSibling.after(item);
            e.target.focus();
          }
        });
        true
    "#,
    )
    .await;
    let mut previous = None;
    for key in ["Space", "ArrowDown", "ArrowDown", "ArrowDown", "ArrowDown", "ArrowDown"] {
        let before = h.observe().await;
        let card = find(&before, "One");
        let press =
            Action { target_id: Some(card.id.clone()), text: Some(key.into()), ..Action::new(Operation::Press) };
        assert_eq!(h.page.act(&press, &before).await.expect("press").outcome, StepOutcome::Executed, "{key}");
        let state = fastbrowse_core::effects::state_key(&h.observe().await);
        if key != "Space"
            && let Some(previous) = &previous
        {
            assert_ne!(previous, &state, "a successful ArrowDown must reach a new page state");
        }
        previous = Some(state);
    }
    h.close().await;
}

/// A tree's child group is a separate set from its parent's siblings.
#[tokio::test]
async fn test_tree_positions_are_relative_to_their_sibling_group() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"
        document.body.innerHTML = `
          <div role="tree" aria-label="Files" tabindex="0">
            <div role="treeitem" aria-label="Folder" aria-expanded="true" tabindex="-1">
              Folder
              <div role="group">
                <div role="treeitem" aria-label="Child one" tabindex="-1">Child one</div>
                <div role="treeitem" aria-label="Child two" tabindex="-1">Child two</div>
              </div>
            </div>
            <div role="treeitem" aria-label="Last root" tabindex="-1">Last root</div>
          </div>`;
        true
    "#,
    )
    .await;
    let observed = h.observe().await;
    for (label, position) in [("Folder", 1), ("Last root", 2), ("Child one", 1), ("Child two", 2)] {
        let control = find(&observed, label);
        assert_eq!((control.item_position, control.item_count), (Some(position), Some(2)), "{label}");
    }
    h.close().await;
}

/// The same list moved with the pointer, as its PointerSensor takes it: the last card dragged onto the first. The card
/// declares itself a draggable, so it is offered as a drag source though it carries no `draggable` attribute.
#[tokio::test]
async fn test_a_real_dnd_kit_card_is_dragged_onto_the_first_by_the_pointer() {
    let Some(h) = harness().await else { return };
    h.goto("/dndkit-sortable.html").await;
    let order = || eval_active(&h.page, "document.getElementById('order').textContent");
    let now = h.observe().await;
    let last = find(&now, "Third image");
    assert!(last.operations.contains(&Operation::Drag), "a declared draggable is a drag source: {last:?}");
    let drag = Action {
        target_id: Some(last.id.clone()),
        destination_id: Some(find(&now, "Test image").id.clone()),
        ..Action::new(Operation::Drag)
    };
    let result = h.page.act(&drag, &now).await.expect("drag");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(order().await, json!("Third image,Test image,Second image"));
    h.close().await;
}

#[tokio::test]
async fn test_role_keys_capture_orientation_and_count_custom_slider_progress() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(&h.page, r#"
      document.body.innerHTML = '<div role="slider" style="width:100px;height:20px" tabindex="0" aria-label="Level" aria-valuenow="2" aria-orientation="vertical"></div>'
        + '<div role="tablist" aria-label="Sections" tabindex="0" aria-orientation="vertical"><button role="tab" tabindex="0">Summary</button></div>';
      document.querySelector('[role=slider]').addEventListener('keydown', e => {
        if (e.key === 'ArrowUp') e.currentTarget.setAttribute('aria-valuenow', '3');
      }); true
    "#).await;
    let before = h.observe().await;
    let slider = find(&before, "Level");
    assert!(slider.context.as_deref().is_some_and(|context| context.contains("orientation: vertical")));
    let tab = find(&before, "Summary");
    assert!(tab.context.as_deref().is_some_and(|context| context.contains("orientation: vertical")));
    let press =
        Action { target_id: Some(slider.id.clone()), text: Some("ArrowUp".into()), ..Action::new(Operation::Press) };
    let result = h.page.act(&press, &before).await.expect("custom slider press");
    assert_eq!(result.outcome, StepOutcome::Executed);
    assert!(result.page_changed, "an announced value change must count as progress: {result:?}");
    assert_eq!(find(&h.observe().await, "Level").value.as_deref(), Some("3"));
    h.close().await;
}

// The page swaps "Loading..." for its result after the observation a Wait was decided on and before the Wait reads
// its baseline: the decision was made on a page that no longer exists, and an unlimited wait for the page to change
// from the baseline it read afterwards never ended.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wait_sees_a_change_made_after_the_observation_it_was_decided_on() {
    let Some(h) = harness().await else { return };
    // Once where the viewport shows it and once below it, where only the page's whole text holds it.
    for place in ["afterbegin", "beforeend"] {
        h.goto("").await;
        let script =
            format!("{{ document.body.insertAdjacentHTML('{place}', \"<div id='loading'>Loading...</div>\"); }} true");
        assert_eq!(eval_active(&h.page, &script).await, json!(true));
        let before = h.observe().await;
        // The page's own handler: hide the node, insert a hidden result before it, show that.
        let swap = "{ const loading = document.querySelector('#loading'); loading.style.display = 'none'; \
                loading.insertAdjacentHTML('beforebegin', \"<div id='finish' style='display:none'><h4>Hello World!</h4></div>\"); \
                document.querySelector('#finish').style.display = ''; } true";
        assert_eq!(eval_active(&h.page, swap).await, json!(true));
        let wait = Action::new(Operation::Wait);
        let result = tokio::time::timeout(Duration::from_secs(20), h.page.wait(&wait, &before, f64::INFINITY))
            .await
            .unwrap_or_else(|_| panic!("{place}: an unlimited wait never saw the change made after its observation"))
            .expect("wait");
        assert_eq!((result.outcome, result.detail.as_deref()), (StepOutcome::Executed, None), "{place}: {result:?}");
        assert!(result.page_changed, "{place}: {result:?}");
        assert!(h.page.capture().await.expect("capture").text.contains("Hello World!"), "{place}");
        assert_eq!(wait_watches(&h).await, json!(0), "{place}");
    }
    h.close().await;
}

#[tokio::test]
async fn test_unknown_aria_setsize_does_not_fall_back_to_visible_siblings() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<ul><li role=button aria-label=First aria-posinset=1 aria-setsize=-1>First</li><li role=button aria-label=Second aria-posinset=2 aria-setsize=-1>Second</li></ul>'; true",
    )
    .await;
    let observed = h.observe().await;
    for label in ["First", "Second"] {
        let control = find(&observed, label);
        assert_eq!((control.item_position, control.item_count), (None, None), "{label}: {control:?}");
    }
    h.close().await;
}

#[tokio::test]
async fn test_a_covered_drop_target_is_not_released_on_a_nested_control() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = `
          <div id=source draggable=true style='position:fixed;left:20px;top:20px;width:100px;height:80px'>Card</div>
          <div id=drop role=button tabindex=0 aria-label=Target style='position:fixed;left:220px;top:20px;width:100px;height:80px'>
            <button id=delete style='position:absolute;inset:0'>Delete</button>
          </div>`;
        window.presses = [];
        document.addEventListener('pointerdown', e => window.presses.push(e.target.id));
        source.ondragstart = e => e.dataTransfer.setData('text/plain', 'Card');
        drop.ondragover = e => e.preventDefault();
        drop.ondrop = e => e.preventDefault();
        true",
    )
    .await;
    let observed = h.observe().await;
    let result = h.page.act(&drag(find(&observed, "Card"), find(&observed, "Target")), &observed).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Stale, "{result:?}");
    assert_eq!(eval_active(&h.page, "window.presses").await, json!([]));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_list_sorted_by_the_pages_pointer_script_is_reordered_by_a_drag() {
    let Some(h) = harness().await else { return };
    h.goto("/sortable.html").await;
    let obs = h.observe().await;
    // Nothing in the markup says the handles are dragged; their grab cursor does.
    for label in ["Alpha", "Delta"] {
        assert!(find(&obs, label).operations.contains(&Operation::Drag), "{label}: {:?}", find(&obs, label).operations);
    }
    let result = h.page.act(&drag(find(&obs, "Alpha"), find(&obs, "Charlie")), &obs).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(
        eval_active(&h.page, "document.getElementById('order').textContent").await,
        json!("Bravo, Charlie, Alpha, Delta")
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_pointer_drag_cancels_when_its_destination_is_replaced_before_release() {
    for change in ["rename", "cover"] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        let html = r#"<div id=source style="position:fixed;left:20px;top:20px;width:100px;height:80px;cursor:grab">Card A</div><button id=drop style="position:fixed;left:220px;top:20px;width:100px;height:80px">Done</button>"#;
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = {}; const drop = document.getElementById('drop'); window.drops = []; \
                 let held = false; \
                 document.getElementById('source').addEventListener('pointerdown', () => {{ held = true; }}); \
                 document.addEventListener('pointermove', event => {{ if (held && event.clientX > 150 && !window.changed) {{ window.changed = true; \
                 if ({}) drop.textContent = 'Trash'; else document.body.insertAdjacentHTML('beforeend', \
                 '<div id=zone style=\"position:fixed;left:200px;top:0;width:160px;height:120px;z-index:10\">Trash</div>'); }} }}); \
                 document.addEventListener('pointerup', event => {{ held = false; const hit = document.elementFromPoint(event.clientX, event.clientY); \
                 if (hit && hit.id !== 'source') window.drops.push(hit.textContent); }}); true",
                serde_json::to_string(html).unwrap(),
                change == "rename",
            ),
        )
        .await;
        let observation = h.observe().await;
        let source = find(&observation, "Card A");
        assert!(source.operations.contains(&Operation::Drag), "{change}: {source:?}");
        let result = h.page.act(&drag(source, find(&observation, "Done")), &observation).await.expect("act");
        assert_eq!(result.outcome, StepOutcome::Stale, "{change}: {:?}", result.detail);
        assert_eq!(eval_active(&h.page, "window.drops").await, json!([]), "{change}");
        h.close().await;
    }
}
