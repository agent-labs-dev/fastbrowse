//! A step on a drawn control is told what its pictures showed, beside what controls and text did (#1811).

use super::*;
use fastbrowse_core::effects::Drawing;

#[test]
fn a_press_that_repainted_a_drawn_switch_is_told_so_and_that_a_reload_drops_it() {
    let page = Observation { document_key: "doc".into(), ..buttons_at(FILES, &["Email alerts"]) };
    let agent = agent();
    let mut state = run_state();
    state.acted_from = Some(page.clone());
    state.committing = true;
    state.drew = Some(("canvas (Email alerts)".into(), Drawing::Changed));
    state.history.push(executed(Some(Operation::Click), Some("canvas (Email alerts)"), false));
    agent.note_effect(&mut state, &page);
    let last = state.history.last().expect("the step");
    assert!(last.page_changed, "a repaint is a change to the page");
    assert_eq!(
        last.effect.as_deref(),
        Some(
            "no control or page text changed; the drawing of \"canvas (Email alerts)\" changed; the page has not been \
             loaded since this step sent, so it may show an older copy than the site now keeps, and loading it again \
             discards what the page holds only in its own memory"
        )
    );
    assert!(state.drew.is_none(), "the comparison is told once, for its own step");
}
