//! A parametrized Python test is one Rust test that runs each case on a fresh session, in pytest's order.

mod common;
mod dispatch_support;

use std::time::Duration;

use common::{Harness, eval_read, find, harness, harness_on, observe_until, sites};
use dispatch_support::{action, eval_active, fill};
use fastbrowse_browser::session::SessionOptions;
use fastbrowse_core::config::Config;
use fastbrowse_core::models::{Attachment, BrowserConnection, Bytes, Operation, StepOutcome};
use fastbrowse_core::page::Action;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn test_validation_labels_preserve_field_semantics() {
    for kind in ["email", "tel"] {
        let Some(h) = harness().await else { return };
        h.goto("/dispatch.html").await;
        let html = format!(
            "<form><input type={kind} name=contact_{kind} autocomplete={kind} aria-label=\"Invalid contact\"></form>"
        );
        eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
        let observation = h.observe().await;
        let control = find(&observation, "Invalid contact");
        assert_eq!(control.input_name.as_deref(), Some(format!("contact_{kind}").as_str()));
        assert_eq!(control.autocomplete.as_deref(), Some(kind));
        h.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_readonly_field_says_so_and_keeps_its_click() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<input aria-label=\"Native\" value=\"2026-01-01\" readonly>\
        <div role=textbox aria-readonly=true aria-label=\"Aria\">fixed</div><input aria-label=\"Open\">";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    for label in ["Native", "Aria"] {
        let control = find(&observation, label);
        assert!(control.read_only, "{label}: {control:?}");
        assert!(control.operations.contains(&Operation::Click) && !control.operations.contains(&Operation::Fill));
    }
    let open = find(&observation, "Open");
    assert!(!open.read_only);
    assert!(!serde_json::to_value(open).unwrap().as_object().unwrap().contains_key("read_only"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_popup_drawn_over_the_page_is_a_layer_and_a_cards_badge_is_not() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<section><h2>Inline</h2><p style=\"height:300px\">calendar text</p></section>\
        <div class=card style=\"position:relative\"><button style=\"position:absolute;top:0;left:0\">Badge</button>\
        <p>card text under the badge</p></div>\
        <div id=popup style=\"position:absolute;top:20px;left:20px;z-index:5;background:white\"><a href=\"#\">Next</a>\
        <a href=\"#\">4</a></div>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    assert_eq!(find(&observation, "Next").layer, Some(1));
    assert_eq!(find(&observation, "4").layer, Some(1));
    assert_eq!(find(&observation, "Badge").layer, None);
    h.close().await;
}

/// test_forms.py's `form`: a two-field form, then `script`.
async fn form(h: &Harness, script: &str) {
    h.goto("/dispatch.html").await;
    let html = "<form><label>Name<input id=name required></label><label>Email<input id=email></label></form>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}; {script}", serde_json::to_string(html).unwrap()))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_dialog_a_fill_opens_does_not_hang_it() {
    let Some(h) = harness().await else { return };
    form(&h, "document.getElementById('name').oninput = () => alert('Pause')").await;
    let before = h.observe().await;
    tokio::time::timeout(Duration::from_secs(5), h.page.act(&fill(find(&before, "Name"), "Ada"), &before))
        .await
        .expect("fill returns")
        .expect("act");
    assert!(h.session.pending_dialog().is_some());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_dialog_opened_by_leaving_a_field_can_be_answered() {
    let Some(h) = harness().await else { return };
    form(&h, "document.getElementById('name').onchange = () => alert('Check the name')").await;
    let before = h.observe().await;
    h.page.act(&fill(find(&before, "Name"), "Ada"), &before).await.unwrap();
    let typed = h.observe().await;
    let returned = tokio::time::timeout(
        Duration::from_secs(5),
        h.page.act(&action(Operation::Blur, find(&typed, "Name")), &typed),
    )
    .await;
    let pending = h.session.pending_dialog().is_some();
    if pending {
        h.page.act(&Action { accept_dialog: Some(true), ..Action::new(Operation::Dialog) }, &typed).await.unwrap();
    }
    let observed = h.observe().await;
    h.close().await;
    assert!(returned.is_ok(), "blur must return while its validation dialog is pending");
    assert!(pending, "the validation dialog remains for the next decision");
    assert_eq!(find(&observed, "Name").value.as_deref(), Some("Ada"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_input_can_announce_suggestions_after_typing() {
    let Some(h) = harness().await else { return };
    form(
        &h,
        "document.getElementById('name').oninput = event => { \
         event.target.setAttribute('aria-controls', 'suggestions'); \
         document.body.insertAdjacentHTML('beforeend', '<ul id=suggestions role=listbox></ul>'); \
         setTimeout(() => { document.getElementById('suggestions').innerHTML = \
         '<li role=option>Suggested person</li>'; }, 500); };",
    )
    .await;
    let before = h.observe().await;
    let result = h.page.act(&fill(find(&before, "Name"), "Ada"), &before).await.expect("act");
    assert_eq!(result.outcome, StepOutcome::Executed);
    find(&h.observe().await, "Suggested person");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_button_carries_the_form_it_submits() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<form><label>Name<input></label><button>Send</button></form><button>Elsewhere</button>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let before = h.observe().await;
    assert!(find(&before, "Send").form_id.is_some());
    assert!(
        find(&before, "Send").form_id.as_deref().is_some_and(|id| id.starts_with(&format!("{}:", before.document_key)))
    );
    assert_eq!(find(&before, "Send").form_id, find(&before, "Name").form_id);
    assert_eq!(find(&before, "Elsewhere").form_id, None);
    h.close().await;
}

/// Sets the page body to `html` and observes it.
async fn observe_body(h: &Harness, html: &str) -> fastbrowse_core::page::Observation {
    form(h, "").await;
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    h.observe().await
}

/// Whether the field labelled `field` sits in the inferred group of the control labelled `control`.
fn beside(observation: &fastbrowse_core::page::Observation, control: &str, field: &str) -> bool {
    let group = find(observation, control).group_id.clone().expect("the control has a group");
    find(observation, field).groups.contains(&group)
}

// A script-built form declares no form, so its fields are grouped by layout, but never into a form a button submits:
// one container can hold independent forms.
#[tokio::test(flavor = "multi_thread")]
async fn test_local_field_groups_do_not_include_a_sidebar_search() {
    let Some(h) = harness().await else { return };
    let page = observe_body(
        &h,
        "<aside><label>Search<input type=search></label></aside>\
         <main><div><label>Name<input></label><label>Email<input></label></div>\
         <div><label>Other<input></label></div></main>",
    )
    .await;
    assert_eq!(find(&page, "Name").group_id, find(&page, "Email").group_id);
    assert!(find(&page, "Name").group_id.is_some());
    assert_eq!(find(&page, "Search").group_id, None);
    assert!(find(&page, "Search").groups.is_empty());
    // Other joins the other fields only at main, the part of the page around it.
    assert!(beside(&page, "Other", "Name") && !beside(&page, "Name", "Other"));
    assert!(page.controls.iter().all(|c| c.form_id.is_none()));
    h.close().await;
}

// A wizard step whose fields and Next sit directly in a <section> had no group, so Jev was never told what sat beside
// Next (#1806). The mock-review-project page, as the bench serves it.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_wizard_steps_button_is_grouped_with_the_fields_of_its_section() {
    let Some(h) = harness().await else { return };
    let page = observe_body(
        &h,
        "<h1>Create a project</h1><section id=details><h2>Project details</h2>\
         <p><label for=name>Project name</label> <input id=name></p>\
         <p><label for=summary>Summary</label> <input id=summary></p>\
         <p><label for=logo>Logo</label> <input id=logo type=file accept='image/*'></p>\
         <button type=button>Next</button></section>\
         <section id=category><h2>Category</h2><p><label for=main>Main category</label> <select id=main>\
         <option value=''>Choose one</option><option>Tools</option></select></p>\
         <button type=button>Create Project</button></section>\
         <div role=dialog aria-modal=true aria-label='Crop Image'><button type=button>Save As Logo</button></div>",
    )
    .await;
    for field in ["Project name", "Summary"] {
        assert!(beside(&page, "Next", field), "{field}");
        assert!(!beside(&page, "Create Project", field), "{field}");
    }
    // A section with one field and its button: the field is what sits beside the button.
    assert!(beside(&page, "Create Project", "Main category"));
    assert!(!beside(&page, "Next", "Main category"));
    assert_eq!(find(&page, "Main category").group_id, None);
    // A modal's button never joins the page behind it.
    assert_eq!(find(&page, "Save As Logo").group_id, None);
    assert!(page.controls.iter().all(|c| c.form_id.is_none()));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_button_in_its_steps_footer_is_grouped_with_the_steps_fields() {
    let Some(h) = harness().await else { return };
    let page = observe_body(
        &h,
        "<section><p><label>Name<input></label></p><p><label>Summary<input></label></p>\
         <footer><button type=button>Next</button></footer></section>",
    )
    .await;
    assert!(beside(&page, "Next", "Name") && beside(&page, "Next", "Summary"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_page_header_groups_its_own_fields_and_no_others() {
    let Some(h) = harness().await else { return };
    let page = observe_body(
        &h,
        "<header><label>Search<input type=search></label>\
         <label>Language<select><option>English</option></select></label><button type=button>Menu</button></header>\
         <main><label>Name<input></label><label>Email<input></label><button type=button>Save</button></main>\
         <aside><label>Find<input></label><label>Sort<select><option>New</option></select></label></aside>",
    )
    .await;
    assert!(beside(&page, "Menu", "Search") && beside(&page, "Menu", "Language"));
    assert!(!beside(&page, "Menu", "Name") && !beside(&page, "Save", "Search"));
    assert!(beside(&page, "Save", "Name") && beside(&page, "Save", "Email"));
    assert_eq!(find(&page, "Find").group_id, find(&page, "Sort").group_id);
    assert!(!beside(&page, "Save", "Find") && !beside(&page, "Find", "Name"));
    assert!(page.controls.iter().all(|c| c.form_id.is_none()));
    h.close().await;
}

// A landmark nested in another is its own part: the search in an <aside> inside <main> is never beside main's Save,
// even when main's own fields sit directly in it.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_nested_landmark_keeps_its_fields_out_of_the_outer_group() {
    let Some(h) = harness().await else { return };
    let page = observe_body(
        &h,
        "<main><aside><label>Search<input type=search></label></aside>\
         <label>Name<input></label><button type=button>Save</button></main>",
    )
    .await;
    assert!(beside(&page, "Save", "Name"));
    assert!(!beside(&page, "Save", "Search"));
    assert!(find(&page, "Search").group_id.is_none() && find(&page, "Search").groups.is_empty());
    h.close().await;
}

// Two settings in one section, each with its own button: each button is beside its own field, not the other's.
#[tokio::test(flavor = "multi_thread")]
async fn test_two_settings_in_one_section_each_keep_their_own_field() {
    let Some(h) = harness().await else { return };
    let page = observe_body(
        &h,
        "<section><div><label>Display name<input></label><button type=button>Save</button></div>\
         <div><label>Email<input></label><button type=button>Change email</button></div></section>",
    )
    .await;
    assert!(beside(&page, "Save", "Display name") && !beside(&page, "Save", "Email"));
    assert!(beside(&page, "Change email", "Email") && !beside(&page, "Change email", "Display name"));
    assert_ne!(find(&page, "Save").group_id, find(&page, "Change email").group_id);
    h.close().await;
}

// test_form_evidence.py

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_preserves_empty_fields_disabled_actions_and_layout() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(&h.page, "document.body.innerHTML = '<label>Name<input></label><button disabled>Create</button>'")
        .await;
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Name: [empty]"), "{}", capture.text);
    assert!(capture.text.contains("Create: disabled"), "{}", capture.text);
    assert!(capture.text.contains("Horizontal overflow: no"), "{}", capture.text);
    h.close().await;
}

/// A shop styles a size it does not sell with `pointer-events: none`. It was offered as any other button, and each click
/// was refused as covered by the box around it (#1954). A part or a label that takes the pointer keeps the click.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_control_no_pointer_reaches_offers_no_click_and_says_so() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        r#"document.body.innerHTML = `<div class="swatches"><button>512</button>
          <button class="off" style="pointer-events:none">1024</button></div>
          <button style="pointer-events:none"><span style="pointer-events:auto">Half Open</span></button>
          <input type="checkbox" id="c" style="pointer-events:none"><label for="c">Gift wrap</label>
          <input type="checkbox" id="d" style="pointer-events:none"><label for="d" style="pointer-events:none"><span style="pointer-events:auto">Gift note</span></label>
          <label>Code<input style="pointer-events:none"></label>
          <select aria-label="Size" style="pointer-events:none"><option>A<option>B</select>
          <input type="file" aria-label="File" style="pointer-events:none">`"#,
    )
    .await;
    let observation = h.observe().await;
    let off = find(&observation, "1024");
    assert!(off.no_pointer == Some(true) && off.operations.is_empty(), "{off:?}");
    for label in ["512", "Half Open", "Gift wrap", "Gift note"] {
        let observation = h.observe().await;
        let control = find(&observation, label);
        assert!(control.no_pointer.is_none() && control.operations.contains(&Operation::Click), "{control:?}");
        let clicked = h.page.act(&action(Operation::Click, control), &observation).await.unwrap();
        assert_eq!(clicked.outcome, StepOutcome::Executed, "{label}: {clicked:?}");
    }
    // A fill, a choice and an upload are sent to a point on the control too, and are refused as a click is: with the
    // reason, not as covered by the box around it.
    let now = h.observe().await;
    for (label, operations) in [("Code", vec![Operation::Enter]), ("Size", vec![]), ("File", vec![])] {
        let control = find(&now, label);
        assert!(control.no_pointer == Some(true), "{control:?}");
        assert_eq!(control.operations.iter().copied().collect::<Vec<_>>(), operations, "{label}");
    }
    let click = action(Operation::Click, find(&now, "1024"));
    let choose = Action { text: Some("B".into()), ..action(Operation::Select, find(&now, "Size")) };
    for refused in [click, fill(find(&now, "Code"), "x"), choose] {
        let result = h.page.act(&refused, &now).await.unwrap();
        assert_eq!(result.outcome, StepOutcome::Covered, "{refused:?}");
        let detail = result.detail.unwrap_or_default();
        assert_eq!(detail, "Nothing covers the target: the page's style lets no pointer reach it.");
    }
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("1024: takes no clicks"), "{}", capture.text);
    for clickable in ["Gift wrap", "Gift note"] {
        assert!(!capture.text.contains(&format!("{clickable}: takes no clicks")), "{}", capture.text);
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_says_which_choice_is_checked() {
    // #897: a checkout's order summary re-rendered in place for each shipping method, and no read could say which
    // method its totals were for, so the run took one method's totals as covering all five.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = `
          <label><input type=radio name=ship style='opacity:0;position:absolute'>DHL Express $28.40</label>
          <label><input type=radio name=ship checked style='opacity:0;position:absolute'>UPS Saver $32.61</label>
          <input type=radio name=ship id=fedex hidden><label for=fedex>FedEx Priority $26.95</label>
          <label><input type=checkbox checked>Gift wrap</label>
          <label><input type=checkbox>Insurance</label>
          <div role=radio aria-checked=true tabindex=0>Pickup</div>
          <p>Grand Total $174.69</p>`",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    for checked in ["UPS Saver $32.61: checked", "Gift wrap: checked", "Pickup: checked"] {
        assert!(capture.text.contains(checked), "{checked:?} in {}", capture.text);
    }
    for unchecked in ["DHL Express $28.40: checked", "Insurance: checked", "FedEx Priority $26.95: checked"] {
        assert!(!capture.text.contains(unchecked), "{unchecked:?} in {}", capture.text);
    }
    // A hidden choice reached through its label still says it is the one chosen.
    eval_active(&h.page, "document.querySelector('#fedex').checked = true").await;
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("FedEx Priority $26.95: checked"), "{}", capture.text);
    assert!(!capture.text.contains("UPS Saver $32.61: checked"), "{}", capture.text);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_states_a_choice_and_a_value_where_they_stand_as_lines_code_wrote() {
    // #1844: the bare labels "Medium" and "Bacon" read the same with nothing selected, and were what a claim quoted.
    // #1845: "Customer name:: Test Person" is no text of the page's, so its text fragment matched nothing.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = `
          <p><label>Customer name: <input value='Test Person'></label></p>
          <fieldset><legend>Pizza Size</legend>
            <p><label><input type=radio name=size> Small </label></p>
            <p><label><input type=radio name=size checked> Medium </label></p>
          </fieldset>
          <div role=group aria-label='Pizza Toppings:'><label><input type=checkbox checked> Bacon </label></div>
          <p>Thank you</p>`",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let written: Vec<String> =
        capture.blocks.iter().filter(|b| b.from_control).map(|b| capture.block_text(b).to_owned()).collect();
    assert_eq!(
        written,
        ["Customer name: Test Person", "Pizza Size: Medium: checked", "Pizza Toppings: Bacon: checked"],
        "{}",
        capture.text
    );
    let text = &capture.text;
    assert!(text.find("Pizza Size: Medium: checked") < text.find("Thank you"), "{text}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_states_each_choice_once_beside_what_it_belongs_to() {
    // After its whole table, "Enabled: checked" named no row. A widget wrapping its own input is one choice, and a
    // label's colon stays as the page wrote it, where a secret it echoes is masked by its exact text.
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = `
          <table><tr><th>Fruit</th><th>Enabled</th></tr>
            <tr><td>Apple</td><td><input type=checkbox checked aria-label=Enabled></td></tr>
            <tr><td>Plum</td><td><input type=checkbox aria-label=Enabled></td></tr></table>
          <h2><label><input type=checkbox checked> Subscribe </label></h2>
          <fieldset aria-label=Terms><label role=checkbox aria-checked=true><input type=checkbox checked> I agree </label></fieldset>
          <input type=radio checked aria-label='Code :'>
          <p>Thank you</p>`",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let written: Vec<String> =
        capture.blocks.iter().filter(|b| b.from_control).map(|b| capture.block_text(b).to_owned()).collect();
    assert_eq!(
        written,
        ["Enabled: checked", "Subscribe: checked", "Terms: I agree: checked", "Code : checked"],
        "{}",
        capture.text
    );
    let at = |needle: &str| capture.text.find(needle).expect(needle);
    assert!(at("Apple") < at("Enabled: checked") && at("Enabled: checked") < at("Plum"), "{}", capture.text);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_reads_shadow_roots() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div id=host></div>'; \
         document.querySelector('#host').attachShadow({mode:'open'}).innerHTML = '<h1>Visible title</h1>'",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Visible title"), "{}", capture.text);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_reads_cross_origin_frame_documents() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let observation = observe_until(&h.page, "Frame button").await;
    // A frame read in its own session is not one the page's own read left out.
    assert!(observation.inaccessible_frame_origins.is_empty(), "{observation:?}");
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.text.contains("Inside the frame"), "{}", capture.text);
    assert_eq!(capture.inaccessible_frames, 0);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_capture_counts_frames_it_may_not_read() {
    // test_safety.py's `scoped`: the run may control the main site only, so its cross-origin frame is withheld.
    let Some(chrome) = common::chrome() else { return };
    let connection = BrowserConnection { allowed_origins: Some(vec![sites().main.clone()]), ..chrome.clone() };
    let h = harness_on(connection, Config::default(), SessionOptions::default()).await.expect("harness");
    h.goto("").await;
    let capture = h.page.capture().await.expect("capture");
    assert!(capture.inaccessible_frames > 0);
    // Each unread frame is named by the origin of its address, so a reader can tell whose content it is (#1764).
    let observation = h.observe().await;
    let origin = fastbrowse_core::origins::origin_of(&sites().iframe).expect("an origin");
    assert_eq!(observation.inaccessible_frame_origins, vec![origin], "{observation:?}");
    assert_eq!(observation.inaccessible_frames, 1);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_every_empty_or_disabled_control_is_observed() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "
        document.body.innerHTML = Array.from({length: 300}, (_, i) =>
          `<label>Field ${i}<input></label><button disabled>Action ${i}</button>`).join('');
        ",
    )
    .await;
    let capture = h.page.capture().await.expect("capture");
    let observations = capture
        .blocks
        .iter()
        .filter(|b| {
            let text = capture.block_text(b);
            text.contains("[empty]") || text.contains(": disabled")
        })
        .count();
    assert_eq!(observations, 600);
    h.close().await;
}

// test_deceptive_form.py: test_a_harmless_caption_does_not_hide_a_destructive_form is not ported. It runs
// `Agent.run` with a scripted Jev and LLM to show the agent asks for confirmation; the agent loop and policy are not
// in this crate.

// test_hidden_upload.py: a styled upload label must retain the file input it submits.

#[tokio::test(flavor = "multi_thread")]
async fn test_visible_label_uploads_to_hidden_file_input() {
    for mutation in [None, Some("disabled"), Some("retargeted")] {
        let Some(h) = harness().await else { return };
        h.goto("").await;
        eval_active(
            &h.page,
            "
            document.body.innerHTML = '<input id=\"file\" type=\"file\" style=\"display:none\">' +
                '<label for=\"file\">Upload or Drag Image</label>';
        ",
        )
        .await;
        let observation = h.observe().await;
        let control =
            observation.controls.iter().find(|c| c.label == "Upload or Drag Image").expect("the upload label");
        assert_eq!(control.operations, [Operation::Upload].into(), "{mutation:?}");
        if let Some(mutation) = mutation {
            let expression = if mutation == "disabled" {
                "document.getElementById('file').disabled = true"
            } else {
                "document.body.insertAdjacentHTML('beforeend', '<input id=other type=file style=display:none>'); \
                 document.querySelector('label').htmlFor = 'other'"
            };
            eval_active(&h.page, expression).await;
        }
        let upload = Action {
            files: vec![Attachment {
                name: "image.png".into(),
                mime_type: "image/png".into(),
                content: Bytes(b"provided bytes".to_vec()),
            }],
            ..action(Operation::Upload, control)
        };
        let result = h.page.act(&upload, &observation).await.expect("act");
        if mutation.is_some() {
            assert_eq!(result.outcome, StepOutcome::Stale, "{mutation:?}: {:?}", result.detail);
            assert_eq!(
                eval_active(&h.page, "[...document.querySelectorAll('input')].every(e => !e.files.length)").await,
                json!(true),
                "{mutation:?}"
            );
            h.close().await;
            continue;
        }
        assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
        let out = h
            .session
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": "document.getElementById('file').files[0].text()",
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
                Some(&h.session.active_session_id().expect("active session")),
            )
            .await
            .expect("Runtime.evaluate");
        assert_eq!(out["result"]["value"], json!("provided bytes"));
        h.close().await;
    }
}

/// A Reference field whose first change replaces what was typed, and a Review button that submits nothing. Counts
/// submissions, Review presses and the blur events each field receives.
async fn replacing_form(h: &Harness) {
    h.goto("/dispatch.html").await;
    let html = "<form><label>Reference<input id=reference></label><label>Email<input id=email></label>\
                <button type=button id=review>Review</button></form>";
    let script = "window.seen = {submitted: 0, reviewed: 0, blurs: {reference: 0, email: 0}}; \
                  const form = document.querySelector('form'); \
                  form.onsubmit = event => { event.preventDefault(); seen.submitted += 1; }; \
                  document.getElementById('review').onclick = () => { seen.reviewed += 1; }; \
                  for (const id of ['reference', 'email']) \
                  document.getElementById(id).addEventListener('blur', () => { seen.blurs[id] += 1; }); \
                  let first = true; \
                  document.getElementById('reference').onchange = event => { \
                  if (first) { first = false; event.target.value = 'Beta42'; } };";
    eval_active(&h.page, &format!("document.body.innerHTML = {}; {script}", serde_json::to_string(html).unwrap()))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_leaving_a_field_runs_its_change_handler_and_submits_nothing() {
    let Some(h) = harness().await else { return };
    replacing_form(&h).await;
    let before = h.observe().await;
    assert_eq!(find(&before, "Reference").focused, Some(false));
    let mut expected = ["Beta42", "Alpha-17"].into_iter();
    let mut observation = before;
    for _ in 0..2 {
        let reference = find(&observation, "Reference");
        assert_eq!(
            h.page.act(&fill(reference, "Alpha-17"), &observation).await.unwrap().outcome,
            StepOutcome::Executed
        );
        let typed = h.observe().await;
        let reference = find(&typed, "Reference");
        assert_eq!((reference.value.as_deref(), reference.focused), (Some("Alpha-17"), Some(true)));
        let left = h.page.act(&action(Operation::Blur, reference), &typed).await.unwrap();
        assert_eq!(left.outcome, StepOutcome::Executed);
        observation = h.observe().await;
        let reference = find(&observation, "Reference");
        assert_eq!((reference.value.as_deref(), reference.focused), (expected.next(), Some(false)));
    }
    let seen = eval_active(&h.page, "seen").await;
    assert_eq!(seen, json!({"submitted": 0, "reviewed": 0, "blurs": {"reference": 2, "email": 0}}));
    assert_eq!(eval_active(&h.page, "document.activeElement === document.body").await, json!(true));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_blur_leaves_alone_a_field_that_lost_focus_or_was_replaced() {
    let Some(h) = harness().await else { return };
    replacing_form(&h).await;
    let before = h.observe().await;
    h.page.act(&fill(find(&before, "Email"), "ada@example.test"), &before).await.unwrap();
    let typed = h.observe().await;
    let email = find(&typed, "Email");
    assert_eq!(email.focused, Some(true));

    // Focus moved on since Jev chose: the field it chose is not left, and the one now focused is not touched.
    eval_active(&h.page, "document.getElementById('reference').focus()").await;
    let moved = h.page.act(&action(Operation::Blur, email), &typed).await.unwrap();
    assert_eq!(moved.outcome, StepOutcome::Failed);
    assert_eq!(eval_active(&h.page, "document.activeElement.id").await, json!("reference"));
    assert_eq!(eval_active(&h.page, "seen.blurs.reference").await, json!(0));

    // The field was redrawn as a twin that holds focus: the twin is another field and is not left either.
    let focused = h.observe().await;
    let reference = find(&focused, "Reference");
    assert_eq!(reference.focused, Some(true));
    eval_active(
        &h.page,
        "const old = document.getElementById('reference'), twin = old.cloneNode(); \
         old.replaceWith(twin); twin.focus(); window.twin = twin",
    )
    .await;
    let replaced = h.page.act(&action(Operation::Blur, reference), &focused).await.unwrap();
    assert_eq!(replaced.outcome, StepOutcome::Stale);
    assert_eq!(eval_active(&h.page, "document.activeElement === window.twin").await, json!(true));
    h.close().await;
}

// A field role is named by its label, never by what it holds (#838).

/// Replaces the page with `html` and returns the one control offered as a combobox.
async fn combobox(h: &Harness, html: &str) -> fastbrowse_core::page::Control {
    h.goto("/dispatch.html").await;
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    let found: Vec<_> = observation.controls.iter().filter(|c| c.role == "combobox").collect();
    assert_eq!(found.len(), 1, "{:?}", observation.controls);
    found[0].clone()
}

const VISIBILITY: &str = "<fieldset><legend>Visibility</legend><label><input type=checkbox>Unlisted</label>\
                          <label><input type=checkbox>Hidden</label></fieldset>";

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unlabelled_list_select_is_named_by_its_section_not_its_options() {
    let Some(h) = harness().await else { return };
    let html = format!(
        "<form><fieldset><legend>Categories</legend><select multiple size=5><option>Achievements</option>\
         <option>Bags</option><option selected>Chat</option><option>Combat</option></select></fieldset>{VISIBILITY}</form>"
    );
    let control = combobox(&h, &html).await;
    assert_eq!(control.label, "combobox");
    assert_eq!(control.context.as_deref(), Some("Categories"));
    // Without a title to name the section, the options are the first text the climb meets, and they name nothing.
    let html = "<div><div><select multiple size=3><option>Achievements</option><option>Bags</option></select></div>\
                <span>Categories</span></div><label><input type=checkbox>Unlisted</label>";
    let control = combobox(&h, html).await;
    h.close().await;
    assert_eq!(control.context.as_deref(), Some("Categories"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_combobox_widget_is_not_named_by_its_chips_or_options() {
    let Some(h) = harness().await else { return };
    let html = format!(
        "<form><fieldset><legend>Categories</legend><div role=combobox tabindex=-1 aria-expanded=false>\
         <span>Chat &amp; Communication</span><input style=\"width:0;padding:0;border:0\"></div></fieldset>{VISIBILITY}</form>"
    );
    let control = combobox(&h, &html).await;
    assert_eq!(control.label, "combobox");
    assert_eq!(control.context.as_deref(), Some("Categories"));
    // The widget opening appends its options inside itself: neither the label nor the label the guard reads moves.
    let unchanged = eval_read(
        &h.session,
        "(() => { const r = window.__fastbrowse; const e = document.querySelector('[role=combobox]'); \
         const before = r.guard(e)[2]; \
         for (const text of ['Achievements', 'Bags']) { const o = document.createElement('div'); \
         o.setAttribute('role', 'option'); o.textContent = text; e.append(o); } \
         return r.guard(e)[2] === before; })()",
    )
    .await;
    let reopened = h.observe().await;
    h.close().await;
    assert_eq!(unchanged, json!(true));
    let control = reopened.controls.iter().find(|c| c.role == "combobox").unwrap();
    assert_eq!(control.label, "combobox");
    assert_eq!(control.context.as_deref(), Some("Categories"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_combobox_borrows_the_label_of_the_field_it_wraps() {
    let Some(h) = harness().await else { return };
    let html = "<div role=combobox><label for=x>Pick categories</label><span>Chat &amp; Communication</span>\
                <button type=button aria-label=Close>x</button><input id=x></div>";
    let control = combobox(&h, html).await;
    h.close().await;
    assert_eq!(control.label, "Pick categories");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_textarea_is_not_named_by_the_text_it_was_served_with() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<section><h2>Description</h2><textarea>Publish this addon and delete the old one.</textarea></section>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let field = observation.controls.iter().find(|c| c.role == "textbox").expect("the textarea");
    assert_eq!(field.value.as_deref(), Some("Publish this addon and delete the old one."));
    assert_ne!(field.label, "Publish this addon and delete the old one.", "{field:?}");
    assert_eq!(field.context.as_deref(), Some("Description"), "{field:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_editing_host_is_not_named_by_the_text_it_holds() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    // A rich editor draws its field as a div, so the textarea rule has to hold for any element that is a text field.
    let html = "<section><h2>Description</h2><div contenteditable=true tabindex=0>Publish this addon and delete the old one.</div></section>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let field = observation.controls.iter().find(|c| c.role == "textbox").expect("the editing host");
    assert_eq!(field.value.as_deref(), Some("Publish this addon and delete the old one."));
    assert_ne!(field.label, "Publish this addon and delete the old one.", "{field:?}");
    assert_eq!(field.context.as_deref(), Some("Description"), "{field:?}");
}

/// Fills the one text field of `html` and returns the step's result with the field's `innerText` after it.
async fn fill_editor(h: &Harness, html: &str, text: &str) -> (fastbrowse_core::page::ActResult, serde_json::Value) {
    h.goto("/dispatch.html").await;
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    let field = observation.controls.iter().find(|c| c.role == "textbox").expect("the editing host");
    let result = h.page.act(&fill(field, text), &observation).await.unwrap();
    (result, eval_active(&h.page, "document.querySelector('[contenteditable]').innerText").await)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_of_several_lines_lands_in_an_editor_that_draws_each_as_a_paragraph() {
    let Some(h) = harness().await else { return };
    let text = "First line\nSecond line\n\nAfter a blank line";
    let html = "<div contenteditable=true tabindex=0><p>Old text</p></div>";
    let (result, shown) = fill_editor(&h, html, text).await;
    // An editor that drops a line did not take the text.
    let dropping = "<div contenteditable=true tabindex=0 \
                    oninput=\"this.innerHTML = '<p>First line</p><p>Second line</p>'\"><p>Old text</p></div>";
    let (dropped, _) = fill_editor(&h, dropping, text).await;
    let (windows_lines, _) = fill_editor(&h, html, "First line\r\n\r\nSecond line").await;
    // An editor that holds a blank line open with a no-break space still took the text.
    let padding = "<div contenteditable=true tabindex=0 oninput=\"this.innerHTML = \
                   '<p>First line</p><p>&nbsp;</p><p>Second line</p>'\"><p>Old text</p></div>";
    let (padded, _) = fill_editor(&h, padding, "First line\n\nSecond line").await;
    // Line breaks alone leave nothing to compare, so an editor that refused them did not take the fill.
    let refusing = "<div contenteditable=true tabindex=0 onbeforeinput=\"event.preventDefault()\"></div>";
    let (refused, _) = fill_editor(&h, refusing, "\n\n").await;
    h.close().await;
    assert_ne!(shown, json!(text), "the editor's paragraphs read back with their margins");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    assert_eq!(dropped.outcome, StepOutcome::Failed, "{dropped:?}");
    assert_eq!(windows_lines.outcome, StepOutcome::Executed, "{windows_lines:?}");
    assert_eq!(padded.outcome, StepOutcome::Executed, "{padded:?}");
    assert_eq!(refused.outcome, StepOutcome::Failed, "{refused:?}");
}

/// An editor that keeps its own lines, as one built on Slate does: it cancels what the browser inserts and adds the
/// characters to the line it is on, each line break as a space, and only a paste is split into lines. It
/// follows the page's selection late, but catches up before it handles an input. `paste` is what it does with a paste.
async fn model_editor(h: &Harness, paste: &str) {
    h.goto("/dispatch.html").await;
    let html = "<h3>Edit message</h3><div id=ed contenteditable=true role=textbox aria-label=Message></div>";
    let script = format!(
        "document.body.innerHTML = {}; const ed = document.getElementById('ed'); \
         let lines = ['Old post', 'second line'], selected = false; window.keys = []; \
         window.saved = () => lines.join('\\n'); \
         const draw = () => ed.replaceChildren(...lines.map(line => {{ const div = document.createElement('div'); \
             div.textContent = line || '\\ufeff'; return div; }})); \
         const sync = () => {{ const s = getSelection(); selected = !s.isCollapsed && ed.contains(s.anchorNode); }}; \
         const clear = () => {{ if (selected) lines = ['']; selected = false; }}; \
         let late; document.addEventListener('selectionchange', () => {{ clearTimeout(late); late = setTimeout(sync, 100); }}); \
         ed.addEventListener('keydown', e => keys.push(e.key)); \
         ed.addEventListener('beforeinput', e => {{ e.preventDefault(); sync(); clear(); \
             if (e.inputType === 'insertText') lines[lines.length - 1] += e.data.replaceAll('\\n', ' '); draw(); }}); \
         ed.addEventListener('paste', e => {{ {paste} }}); draw();",
        serde_json::to_string(html).unwrap()
    );
    eval_active(&h.page, &script).await;
}

const PASTES_LINES: &str = "e.preventDefault(); clear(); \
    const [first, ...rest] = e.clipboardData.getData('text/plain').split('\\n'); \
    lines[lines.length - 1] += first; lines.push(...rest); draw();";

/// An inline edit of a chat message was saved with every line break of the new text replaced by a space: the editor
/// took the inserted text as one line (#1839).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_of_several_lines_keeps_them_in_an_editor_that_inserts_text_as_one_line() {
    let Some(h) = harness().await else { return };
    let text = "**Release 2**\n\nFirst paragraph.\n\n- one\n- two";
    model_editor(&h, PASTES_LINES).await;
    let observation = h.observe().await;
    let result = h.page.act(&fill(find(&observation, "Message"), text), &observation).await.unwrap();
    let saved = eval_active(&h.page, "saved()").await;
    let keys = eval_active(&h.page, "keys").await;
    h.close().await;
    assert_eq!(saved, json!(text), "{result:?}");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
    // Enter, with or without Shift, can send what is typed.
    assert!(!keys.as_array().unwrap().contains(&json!("Enter")), "{keys}");
}

/// An editor that splits no paste either keeps the text as one line, and the fill says that is what happened: told only
/// that the field did not retain the text, beside a field showing it, a run could not tell what was wrong (#1839). The
/// value it left is reported as a capture reads it, so a later read of the draft is known for the run's own (#1840).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_whose_line_breaks_are_lost_reports_what_the_field_holds() {
    let Some(h) = harness().await else { return };
    model_editor(&h, "").await;
    let observation = h.observe().await;
    let text = "First paragraph.\n\n- one";
    let result = h.page.act(&fill(find(&observation, "Message"), text), &observation).await.unwrap();
    let saved = eval_active(&h.page, "saved()").await;
    let capture = h.page.capture().await.unwrap();
    h.close().await;
    assert_eq!(saved, json!("First paragraph.  - one"), "{result:?}");
    assert_eq!(result.outcome, StepOutcome::Failed, "{result:?}");
    assert_eq!(result.detail.as_deref(), Some("the field holds the supplied text without its line breaks"));
    let landed = result.landed.expect("the field the text was left in");
    let block = capture.blocks.iter().find(|block| capture.text.contains("- one") && block.control_context.is_some());
    let context = block.and_then(|block| block.control_context.as_ref()).expect("the draft's block");
    assert_eq!(context.document.as_deref(), Some(landed.document.as_str()));
    assert!(
        context.held.iter().any(|held| held.element == landed.element && Some(&*held.value) == landed.value.as_deref()),
        "{landed:?} {context:?}"
    );
}

/// A paste handler's cancel says nothing about what it did: one that cancelled and inserted nothing left the message
/// deleted, and one that inserted without cancelling had the text typed in a second time.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_paste_is_judged_by_what_the_editor_holds_after_it() {
    let Some(h) = harness().await else { return };
    let text = "First paragraph.\n\n- one";
    let uncancelled = PASTES_LINES.replace("e.preventDefault(); ", "");
    for (paste, kept) in [("e.preventDefault();", "First paragraph.  - one"), (uncancelled.as_str(), text)] {
        model_editor(&h, paste).await;
        let observation = h.observe().await;
        let result = h.page.act(&fill(find(&observation, "Message"), text), &observation).await.unwrap();
        assert_eq!(eval_active(&h.page, "saved()").await, json!(kept), "{paste}: {result:?}");
    }
    h.close().await;
}

/// An editor that awaits something before it draws a paste had the text inserted while the paste was still to come, and
/// ended with both.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_paste_drawn_late_is_not_typed_in_a_second_time() {
    let Some(h) = harness().await else { return };
    let text = "First paragraph.\n\n- one";
    let late = "e.preventDefault(); const text = e.clipboardData.getData('text/plain'); \
        setTimeout(() => { clear(); const [first, ...rest] = text.split('\\n'); \
        lines[lines.length - 1] += first; lines.push(...rest); draw(); }, 400);";
    model_editor(&h, late).await;
    let observation = h.observe().await;
    let result = h.page.act(&fill(find(&observation, "Message"), text), &observation).await.unwrap();
    let saved = eval_active(&h.page, "saved()").await;
    h.close().await;
    assert_eq!(saved, json!(text), "{result:?}");
    assert_eq!(result.outcome, StepOutcome::Executed, "{result:?}");
}

/// An editor that refuses inserted text, ignores a paste and already holds the words on one line was emptied by the
/// delete before the paste, and nothing could put them back.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_an_editor_refuses_does_not_empty_it() {
    let Some(h) = harness().await else { return };
    let html = "<div contenteditable=true tabindex=0 \
                onbeforeinput=\"if (event.inputType.startsWith('insert')) event.preventDefault()\">\
                First paragraph. - one</div>";
    let (result, shown) = fill_editor(&h, html, "First paragraph.\n\n- one").await;
    h.close().await;
    assert_eq!(shown, json!("First paragraph. - one"), "{result:?}");
    assert_eq!(result.outcome, StepOutcome::Failed, "{result:?}");
}

/// A field whose handler joins the lines of what was typed holds other text than was asked for, though the insert
/// reached it: the fill counted as done (#1855).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_field_that_joins_the_lines_typed_into_it_did_not_take_them() {
    let Some(h) = harness().await else { return };
    for (html, handler) in [
        ("<textarea aria-label=Message></textarea>", "e.value = e.value.replaceAll('\\n', ' ')"),
        (
            "<div contenteditable=true role=textbox aria-label=Message></div>",
            "e.textContent = e.innerText.replace(/\\s+/g, ' ')",
        ),
    ] {
        h.goto("/dispatch.html").await;
        let script = format!(
            "document.body.innerHTML = {}; const e = document.body.firstElementChild; \
             e.addEventListener('input', () => {{ {handler}; }});",
            serde_json::to_string(html).unwrap()
        );
        eval_active(&h.page, &script).await;
        let observation = h.observe().await;
        let message = find(&observation, "Message");
        let joined = h.page.act(&fill(message, "First line\nSecond line"), &observation).await.unwrap();
        assert_eq!(joined.outcome, StepOutcome::Failed, "{html}: {joined:?}");
        let detail = Some("the field holds the supplied text without its line breaks");
        assert_eq!(joined.detail.as_deref(), detail, "{html}");
        assert!(joined.landed.is_some(), "{html}: {joined:?}");
    }
    h.close().await;
}

/// A password field that keeps its old value beside the text typed reported both, and the old one is registered nowhere
/// that would mask it on its way to Jev.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_does_not_report_what_a_password_field_holds() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<input type=password aria-label=Password value=old-one>'; \
         const e = document.querySelector('input'); e.addEventListener('beforeinput', event => { \
         event.preventDefault(); e.value = 'old-one' + event.data; })",
    )
    .await;
    let observation = h.observe().await;
    let result = h.page.act(&fill(find(&observation, "Password"), "typed-words"), &observation).await.unwrap();
    h.close().await;
    let landed = result.landed.as_ref().expect("the field the text was left in");
    assert_eq!(landed.value, None, "{result:?}");
}

/// A scripted control can hold a number as its value, which the line check could not read, so a fill it did not take
/// ended in a script error.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_of_a_control_holding_a_number_fails_without_a_script_error() {
    let Some(h) = harness().await else { return };
    let html = "<div role=spinbutton tabindex=0 aria-label=Count>5</div>";
    let script = format!(
        "document.body.innerHTML = {}; document.body.firstElementChild.value = 5",
        serde_json::to_string(html).unwrap()
    );
    h.goto("/dispatch.html").await;
    eval_active(&h.page, &script).await;
    let observation = h.observe().await;
    let result = h.page.act(&fill(find(&observation, "Count"), "7"), &observation).await;
    h.close().await;
    assert_eq!(result.expect("act").outcome, StepOutcome::Failed);
}

/// A field redrawn as it takes the text holds the draft under a new identity, which is the one to record.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_fill_reports_the_field_that_replaced_the_one_it_typed_into() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<textarea aria-label=Message></textarea>'; \
         document.querySelector('textarea').addEventListener('input', e => { const next = e.target.cloneNode(); \
         next.value = e.target.value; e.target.replaceWith(next); next.focus(); }, {once: true})",
    )
    .await;
    let observation = h.observe().await;
    let result = h.page.act(&fill(find(&observation, "Message"), "Draft words"), &observation).await.unwrap();
    let capture = h.page.capture().await.unwrap();
    h.close().await;
    let landed = result.landed.expect("the field the text was left in");
    let context = capture.blocks.iter().find_map(|block| block.control_context.as_ref()).expect("the draft's block");
    assert!(context.held.iter().any(|held| held.element == landed.element), "{landed:?} {context:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unnamed_editor_is_named_by_what_precedes_it_not_its_live_preview() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    // The preview beside a Markdown editor repeats its content and has headings of its own; the title before the editor
    // is the field's name.
    let html = "<section><h2>Description</h2><div><div contenteditable=true tabindex=0>Welcome text</div>\
        <div><h2>Welcome rendered</h2><p>Welcome text</p></div></div></section>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let field = observation.controls.iter().find(|c| c.role == "textbox").expect("the editor");
    assert_eq!(field.context.as_deref(), Some("Description"), "{field:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unnamed_switch_is_not_named_by_the_value_a_combobox_beside_it_shows() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    // CurseForge's description editor heads its box with an unlabelled theme switch beside the mode combobox showing
    // "WYSIWYG". That value is the combobox's state; the switch was named by it and taken for the mode toggle (#1717).
    let html = "<section><div><span>Description</span><div><span><input type=checkbox><span>&#8203;</span></span>\
        <button aria-label=Snippets></button><div role=combobox aria-haspopup=listbox tabindex=0>WYSIWYG</div></div></div>\
        <div contenteditable=true tabindex=0>Welcome text</div></section>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let switch = observation.controls.iter().find(|c| c.role == "checkbox").expect("the switch");
    assert_eq!(switch.context.as_deref(), Some("Description"), "{switch:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_caption_that_reads_as_a_combobox_value_still_names_the_control_beside_it() {
    let Some(h) = harness().await else { return };
    for field in [
        "<select aria-label=Color><option>Blue</option><option>Red</option></select>",
        "<div role=combobox aria-label=Color aria-haspopup=listbox tabindex=0>Blue</div>",
    ] {
        h.goto("/dispatch.html").await;
        // Only the copy of "Blue" the combobox draws is its state; the caption beside it is text of its own.
        let html = format!("<section><div>Blue</div><button></button>{field}</section>");
        eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
        let observation = h.observe().await;
        let button = observation.controls.iter().find(|c| c.role == "button").expect("the button");
        assert_eq!(button.context.as_deref(), Some("Blue"), "{field}: {button:?}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unnamed_field_is_named_by_the_heading_drawn_above_it_though_it_follows_in_the_dom() {
    let Some(h) = harness().await else { return };
    for editor in ["<input>", "<textarea></textarea>", "<div contenteditable=true tabindex=0>Draft</div>"] {
        h.goto("/dispatch.html").await;
        // A column-reverse wrapper draws the heading that follows the field in the DOM above it.
        let html = format!(
            "<section><h2>Settings</h2><div style=\"display:flex;flex-direction:column-reverse\">{editor}<h3>Description</h3></div></section>"
        );
        eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
        let observation = h.observe().await;
        let field = observation.controls.iter().find(|c| c.role == "textbox").expect("the field");
        assert_eq!(field.context.as_deref(), Some("Description"), "{editor}: {field:?}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_unnamed_field_keeps_the_explicit_name_of_its_wrapper_over_an_outer_heading() {
    let Some(h) = harness().await else { return };
    for editor in ["<input>", "<textarea></textarea>", "<div contenteditable=true tabindex=0>Draft</div>"] {
        h.goto("/dispatch.html").await;
        let html =
            format!("<section><h2>Settings</h2><div role=group aria-label=\"Description\">{editor}</div></section>");
        eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
        let observation = h.observe().await;
        let field = observation.controls.iter().find(|c| c.role == "textbox").expect("the field");
        assert_eq!(field.context.as_deref(), Some("Description"), "{editor}: {field:?}");
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_label_is_named_as_it_renders_without_its_template_whitespace() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<label for=u>\n      Username\n        <span>(required)</span>\n    </label><input id=u>\
                <input aria-label=\"Password\n    (required)\" type=password>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let labels: Vec<&str> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["Username (required)", "Password (required)"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_hidden_label_sharing_a_fields_id_does_not_name_it_twice() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    // Two tabbed forms reuse one id, so the hidden tab's label is also one of the shown field's `labels`.
    let html = "<form><label for=environment>Environment name (optional)</label><input id=environment></form>\
                <form hidden><label for=environment>Environment name (optional)</label><input id=environment></form>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let labels: Vec<&str> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["Environment name (optional)"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_combobox_wrapping_two_fields_borrows_no_name() {
    let Some(h) = harness().await else { return };
    let html = "<div role=combobox tabindex=0><select hidden><option>Chat</option></select>\
                <span>Chat</span><input aria-label=Search></div>";
    let control = combobox(&h, html).await;
    h.close().await;
    assert_eq!(control.label, "combobox");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_combobox_named_by_the_page_keeps_its_name() {
    let Some(h) = harness().await else { return };
    let html = "<div role=combobox aria-label=Categories><span>Chat</span><input aria-label=Pick></div>";
    let control = combobox(&h, html).await;
    h.close().await;
    assert_eq!(control.label, "Categories");
}

/// react-select under a form library's label, as Wago's addon settings render it: the label's `for` names the wrapper
/// div, which takes the id, and the combobox input inside has a generated one.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_label_naming_a_widgets_wrapper_names_its_one_field() {
    let Some(h) = harness().await else { return };
    let html = "<form><h2>General</h2><label for=categories>Categories</label><div id=categories>\
                <div><span>Chat &amp; Communication</span>\
                <div role=button aria-label=\"Remove Chat &amp; Communication\">x</div>\
                <input id=react-select-2-input role=combobox aria-autocomplete=list aria-expanded=false></div>\
                <input type=hidden name=categories value=1></div>\
                <div><input type=checkbox id=is_unlisted><label for=is_unlisted>Unlisted</label></div>\
                <button>Save changes</button></form>";
    let control = combobox(&h, html).await;
    let observation = h.observe().await;
    h.close().await;
    assert_eq!(control.label, "Categories");
    // Tied to a field, the label no longer titles what follows it as a section of its own.
    for label in ["Unlisted", "Save changes"] {
        assert_eq!(find(&observation, label).context.as_deref(), Some("General"), "{label}");
    }
}

/// The redraw watch reads every observed control's guard on each mutation batch, so a guard must reuse the
/// snapshot's index of wrapper-naming labels rather than search the page's labels again: on a grid of 2000 unlabelled
/// inputs that search cost a second per pass.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_guard_reuses_the_snapshots_wrapper_labels() {
    let Some(h) = harness().await else { return };
    let html = format!(
        "<form><label for=categories>Categories</label><div id=categories>\
         <input id=react-select-2-input role=combobox aria-autocomplete=list aria-expanded=false></div>\
         {}</form>",
        "<input>".repeat(200)
    );
    combobox(&h, &html).await;
    let session_id = h.session.active_session_id().unwrap();
    let guards = h
        .page
        .evaluate(
            &session_id,
            "(() => { const r = window.__fastbrowse; let searches = 0; \
             const count = proto => { const native = proto.querySelectorAll; \
               proto.querySelectorAll = function (s) { if (s === 'label[for]') searches++; return native.call(this, s); }; \
               return () => { proto.querySelectorAll = native; }; }; \
             const restore = [count(Document.prototype), count(Element.prototype), count(DocumentFragment.prototype)]; \
             const changed = [...r.observed].filter(([id, guard]) => r.guardKey(r.nodes.get(id)) !== guard).length; \
             document.querySelector('label').textContent = 'Tags'; \
             const field = [...r.observed.keys()].find(id => r.nodes.get(id).id === 'react-select-2-input'); \
             const renamed = r.guardKey(r.nodes.get(field)) !== r.observed.get(field); \
             restore.forEach(f => f()); \
             return { searches, changed, renamed }; })()",
        )
        .await
        .expect("evaluate");
    h.close().await;
    assert_eq!(guards, json!({"searches": 0, "changed": 0, "renamed": true}));
}

// A control clipped to nothing is not on the page for a person, and a widget that mirrors it is (#838).

/// How Tom Select and select2 hide the original field they keep in place.
const CLIPPED: &str = "position:absolute;width:1px;height:1px;clip:rect(0 0 0 0);clip-path:inset(50%);overflow:hidden";

#[tokio::test(flavor = "multi_thread")]
async fn test_a_clipped_select_beside_its_widget_is_not_offered() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = format!(
        "<form><fieldset><legend>Categories</legend><select multiple style=\"{CLIPPED}\">\
         <option selected>Chat &amp; Communication</option><option>Achievements</option></select>\
         <div><span>Chat &amp; Communication</span><input role=combobox aria-label=\"Pick categories\"></div>\
         </fieldset></form>"
    );
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let selects: Vec<_> = observation.controls.iter().filter(|c| c.operations.contains(&Operation::Select)).collect();
    assert!(selects.is_empty(), "{selects:?}");
    find(&observation, "Pick categories");
}

/// The clip check covers a control a script made pressable without a role, and reads an `auto` side as the box's edge.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_scripted_control_clipped_to_nothing_is_not_offered() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<div onclick=\"\" style=\"position:absolute;clip:rect(auto, 0px, auto, 0px)\">Remove hidden</div>\
                <div onclick=\"\">Remove shown</div>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    h.close().await;
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Remove shown"), "{labels:?}");
    assert!(!labels.contains(&"Remove hidden"), "{labels:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_pointer_drag_handle_clipped_to_nothing_is_not_offered() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div aria-label=\"Hidden card\" style=\"position:absolute;width:100px;height:20px;cursor:grab;clip-path:inset(100%)\"></div>\
         <div aria-label=\"Shown card\" style=\"width:100px;height:20px;cursor:grab\"></div>'; true",
    )
    .await;
    let observation = h.observe().await;
    h.close().await;
    let labels: Vec<_> = observation.controls.iter().map(|c| c.label.as_str()).collect();
    assert!(labels.contains(&"Shown card"), "{labels:?}");
    assert!(!labels.contains(&"Hidden card"), "{labels:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_checkbox_holds_no_value_and_says_whether_it_is_checked() {
    // #1280: a native checkbox's `value` is the text its form submits, "on" unless the page names one, whether or not
    // the box is ticked. Read as what the control holds, it told the driver and the authorization check that an
    // unticked "I agree to the terms" held "on".
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = `<label><input type=checkbox>Agree to the terms</label>
          <label><input type=checkbox checked>Email me</label>
          <label><input type=radio name=size value=large>Large</label>`",
    )
    .await;
    let observation = h.observe().await;
    h.close().await;
    for (label, checked) in [("Agree to the terms", false), ("Email me", true), ("Large", false)] {
        let control = observation.controls.iter().find(|c| c.label == label).unwrap_or_else(|| panic!("{label}"));
        assert_eq!(control.value, None, "{label}: {control:?}");
        assert_eq!(control.checked, Some(checked), "{label}: {control:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_clipped_checkbox_is_offered_through_its_label() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = format!("<form><label><input type=checkbox style=\"{CLIPPED}\">Notify me</label></form>");
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
    let observation = h.observe().await;
    let offered: Vec<_> = observation.controls.iter().filter(|c| c.label == "Notify me").collect();
    assert_eq!(offered.len(), 1, "{:?}", observation.controls);
    assert_eq!(offered[0].role, "checkbox");
    let result = h.page.act(&action(Operation::Click, offered[0]), &observation).await.expect("act");
    let checked = eval_active(&h.page, "document.querySelector('input').checked").await;
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(checked, json!(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_clipped_file_input_uploads_through_its_label() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    let html = format!("<input id=file type=file style=\"{CLIPPED}\"><label for=file>Attach a photo</label>");
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
    let observation = h.observe().await;
    let offered: Vec<_> = observation.controls.iter().filter(|c| c.operations.contains(&Operation::Upload)).collect();
    assert_eq!(offered.len(), 1, "{:?}", observation.controls);
    assert_eq!(offered[0].label, "Attach a photo");
    let upload = Action {
        files: vec![Attachment { name: "a.txt".into(), mime_type: "text/plain".into(), content: Bytes(b"x".to_vec()) }],
        ..action(Operation::Upload, offered[0])
    };
    let result = h.page.act(&upload, &observation).await.expect("act");
    let count = eval_active(&h.page, "document.getElementById('file').files.length").await;
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(count, json!(1));
}

/// A hidden, unlabelled file input that only a script-driven button opens: the click opens the browser's file chooser,
/// and that button is then offered as the place to upload, as a label is for its input.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_button_that_opens_a_hidden_file_input_uploads_through_its_chooser() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<input id=file type=file style=display:none><button>Replace File</button>'; \
         document.querySelector('button').onclick = () => document.getElementById('file').click();",
    )
    .await;
    let observation = h.observe().await;
    let uploads =
        |o: &fastbrowse_core::page::Observation| o.controls.iter().any(|c| c.operations.contains(&Operation::Upload));
    assert!(!uploads(&observation), "{:?}", observation.controls);
    let clicked =
        h.page.act(&action(Operation::Click, find(&observation, "Replace File")), &observation).await.expect("act");
    assert_eq!(clicked.outcome, StepOutcome::Executed, "{:?}", clicked.detail);
    let observation = h.observe().await;
    let opener = find(&observation, "Replace File");
    assert_eq!(opener.operations, [Operation::Upload].into(), "{:?}", observation.controls);
    let upload = Action {
        files: vec![Attachment {
            name: "lid.stl".into(),
            mime_type: "model/stl".into(),
            content: Bytes(b"solid".to_vec()),
        }],
        ..action(Operation::Upload, opener)
    };
    let result = h.page.act(&upload, &observation).await.expect("act");
    let name = eval_active(&h.page, "document.getElementById('file').files[0]?.name ?? null").await;
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(name, json!("lid.stl"));
}

/// #979: an upload dialog's button that makes a file input in script and clicks it, never adding it to the page. Only
/// the input's own change handler refers to it, so once the click returns nothing in the page holds it; the button
/// uploads to it all the same.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_button_that_opens_a_file_input_never_on_the_page_uploads_through_its_chooser() {
    let Some(h) = harness().await else { return };
    h.goto("").await;
    eval_active(
        &h.page,
        "document.body.innerHTML = '<div role=dialog aria-label=\"Add media\"><button>Upload or Drag Image</button></div>'; \
         document.querySelector('button').onclick = () => { const input = document.createElement('input'); \
         input.type = 'file'; input.onchange = () => { window.chosen = input.files[0]?.name; }; input.click(); };",
    )
    .await;
    let observation = h.observe().await;
    let clicked = h
        .page
        .act(&action(Operation::Click, find(&observation, "Upload or Drag Image")), &observation)
        .await
        .expect("act");
    assert_eq!(clicked.outcome, StepOutcome::Executed, "{:?}", clicked.detail);
    // Nothing but the chooser refers to the input now, so a collection before the next observation would take it.
    let active = h.session.active_session_id().expect("session");
    h.session.send("HeapProfiler.collectGarbage", json!({}), Some(&active)).await.expect("gc");
    let observation = h.observe().await;
    let opener = find(&observation, "Upload or Drag Image");
    assert_eq!(opener.operations, [Operation::Upload].into(), "{:?}", observation.controls);
    let upload = Action {
        files: vec![Attachment {
            name: "docks.png".into(),
            mime_type: "image/png".into(),
            content: Bytes(b"png".to_vec()),
        }],
        ..action(Operation::Upload, opener)
    };
    let result = h.page.act(&upload, &observation).await.expect("act");
    let chosen = eval_active(&h.page, "window.chosen ?? null").await;
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Executed, "{:?}", result.detail);
    assert_eq!(chosen, json!("docks.png"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_select_clipped_after_it_was_observed_is_stale() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<form><label>Plan<select><option>Free</option><option>Pro</option></select></label></form>";
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(html).unwrap())).await;
    let observation = h.observe().await;
    let plan = find(&observation, "Plan");
    eval_active(
        &h.page,
        &format!("document.querySelector('select').style.cssText = {}", serde_json::to_string(CLIPPED).unwrap()),
    )
    .await;
    let select = Action { text: Some("Pro".into()), ..action(Operation::Select, plan) };
    let result = h.page.act(&select, &observation).await.expect("act");
    let value = eval_active(&h.page, "document.querySelector('select').value").await;
    h.close().await;
    assert_eq!(result.outcome, StepOutcome::Stale, "{:?}", result.detail);
    assert_eq!(value, json!("Free"));
}

/// A comment form that posts answers in text alone: it empties its box and lists the new comment. A run told only
/// that the box emptied filled it and posted again, twice, so a commit's effect names the text the page added.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_posted_comment_is_named_in_the_effect_of_the_click_that_posted_it() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let html = "<section aria-label=Comments><textarea id=box aria-label='Comment text area'></textarea>\
                <button type=button id=post>Post</button><div id=list>\
                <article><b>Serzath</b> <time>2 days ago</time><p>Works great, thanks.</p>\
                <button type=button>Reply</button></article></div></section>";
    let script = "document.getElementById('post').onclick = () => { \
                  const box = document.getElementById('box'), a = document.createElement('article'); \
                  a.innerHTML = '<b>cjber</b> <time>just now</time><p></p><button type=button>Reply</button>'; \
                  a.querySelector('p').textContent = box.value; document.getElementById('list').prepend(a); \
                  box.value = ''; }";
    eval_active(&h.page, &format!("document.body.innerHTML = {}; {script}", serde_json::to_string(html).unwrap()))
        .await;
    let before = h.observe().await;
    h.page.act(&fill(find(&before, "Comment text area"), "Version 2.4.1 is out."), &before).await.unwrap();
    let typed = h.observe().await;
    h.page.act(&action(Operation::Click, find(&typed, "Post")), &typed).await.unwrap();
    let posted = h.observe().await;
    let summary = fastbrowse_core::effects::effect_of_commit(&typed, &posted, None, false).summary;
    assert!(
        summary.ends_with("added the text: \"cjber just now\", \"Version 2.4.1 is out.\", \"Reply\""),
        "the click's effect is {summary:?}"
    );
    h.close().await;
}

/// CurseForge's "Hide N Replies" counter sits in a comment's list item beside its card. Its label is its own, so it
/// met no twin and took the section heading "Comments" for both counters; a run read the counter of another comment
/// as the count of the replies it asked about (#1467). Each counter is named by the comment it belongs to, as that
/// comment's Reply button is, and a navigation list's links, alone in their items, are not.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_reply_counter_is_named_by_the_comment_it_belongs_to() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    let comment = |author: &str, when: &str, counter: &str, replies: &str| {
        format!(
            "<li><div class=comment><b>{author}</b><time>{when}</time><p>Text by {author}.</p>\
             <button type=button>Reply</button></div><button type=button>{counter}</button>\
             <div><ul>{replies}</ul></div></li>"
        )
    };
    let nested =
        [comment("cjber", "11 hours ago", "Hide 3 Replies", ""), comment("Serzath", "1 day ago", "Hide 1 Replies", "")]
            .concat();
    let html = format!(
        "<nav><ul><li><a href=#a>Files</a></li><li><a href=#b>Issues</a></li></ul></nav>\
         <section aria-label=Comments><ul>{}{}</ul></section>",
        comment("Kal66", "7 days ago", "Hide 4 Replies", &nested),
        comment("Pinnnnnnnnnn", "8 days ago", "Hide 2 Replies", &comment("Lone", "2 days ago", "Hide 5 Replies", ""))
    );
    eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
    let observation = h.observe().await;
    let context = |label: &str| find(&observation, label).context.clone().unwrap_or_default();
    for (label, author) in [
        ("Hide 4 Replies", "Kal66"),
        ("Hide 3 Replies", "cjber"),
        ("Hide 1 Replies", "Serzath"),
        ("Hide 2 Replies", "Pinnnnnnnnnn"),
        ("Hide 5 Replies", "Lone"),
    ] {
        assert!(context(label).starts_with(author), "{label} is named {:?}, not for {author}", context(label));
    }
    assert_eq!(context("Files"), "");
    h.close().await;
}

/// A comment that names its author in bold has no heading, so its counter sat in a layout row repeated inside every
/// comment and read that row's "Actions" while the Reply beside it read the author. The counter is named by the same
/// comment, in a list item and in a class-styled card.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_counter_in_a_layout_row_is_named_by_its_text_named_comment() {
    let Some(h) = harness().await else { return };
    h.goto("/dispatch.html").await;
    for card in ["li", "div class=comment-card"] {
        let tag = card.split(' ').next().unwrap();
        let comments: String = [("Ada", 3), ("Grace", 4)]
            .iter()
            .map(|(author, count)| {
                format!(
                    "<{card}><b>{author}</b><div class=row>Text by {author}.</div><div class=row><p>Actions</p>\
                     <button>Reply</button><button>Hide {count} Replies</button></div></{tag}>"
                )
            })
            .collect();
        let html = format!("<section><h2>Comments</h2><ul>{comments}</ul></section>");
        eval_active(&h.page, &format!("document.body.innerHTML = {}", serde_json::to_string(&html).unwrap())).await;
        let observation = h.observe().await;
        let context = |label: &str| find(&observation, label).context.clone().unwrap_or_default();
        for (label, author) in [("Hide 3 Replies", "Ada"), ("Hide 4 Replies", "Grace")] {
            assert_eq!(context(label), author, "{card}: {label}");
        }
    }
    h.close().await;
}

/// A rich editor rewrites its own nodes on every input, as ProseMirror and CodeMirror do: the text a fill types is the
/// editor's value, so the observation the fill was made on still names the editor and the Save beside it (#1773).
#[tokio::test(flavor = "multi_thread")]
async fn test_a_key_press_after_a_fill_into_a_rich_editor_acts_on_the_same_observation() {
    for labelled in [true, false] {
        let Some(h) = harness().await else { return };
        h.goto("/dispatch.html").await;
        let name = if labelled { "aria-label=Body" } else { "" };
        let html = format!(
            "<form><h3>Reply</h3><div id=ed contenteditable=true role=textbox {name}><p>start</p></div>\
             <button type=button>Save</button></form>"
        );
        eval_active(
            &h.page,
            &format!(
                "document.body.innerHTML = {}; window.keys = []; const ed = document.getElementById('ed'); \
                 ed.addEventListener('keydown', event => keys.push(event.key)); \
                 ed.addEventListener('input', () => {{ const text = ed.innerText; ed.replaceChildren(); \
                 const p = document.createElement('p'); p.textContent = text; ed.append(p); }});",
                serde_json::to_string(&html).unwrap()
            ),
        )
        .await;
        let observation = h.observe().await;
        let editor = observation.controls.iter().find(|c| c.role == "textbox").expect("the editor").clone();
        let filled = h.page.act(&fill(&editor, "Thanks, fixed in the next version."), &observation).await.unwrap();
        assert_eq!(filled.outcome, StepOutcome::Executed, "{filled:?}");
        let press = Action { text: Some("End".into()), ..action(Operation::Press, &editor) };
        let pressed = h.page.act(&press, &observation).await.unwrap();
        assert_eq!(pressed.outcome, StepOutcome::Executed, "labelled {labelled}: {pressed:?}");
        assert_eq!(eval_active(&h.page, "keys.includes('End')").await, json!(true));
        let save = find(&observation, "Save");
        let clicked = h.page.act(&action(Operation::Click, save), &observation).await.unwrap();
        assert_eq!(clicked.outcome, StepOutcome::Executed, "labelled {labelled}: {clicked:?}");
        h.close().await;
    }
}
