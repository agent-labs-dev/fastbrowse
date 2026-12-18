//! A later page's unquoted frame still supersedes the frame recovered from an earlier page.

use super::*;

#[test]
fn test_a_stop_retires_an_older_frame_when_the_new_page_quotes_only_its_parent() {
    let agent = agent();
    let mut state = run_state();
    let mut old = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 251.")]);
    let mut new =
        capture(&[(BlockKind::Paragraph, "Flights available"), (BlockKind::Paragraph, "Flight AB123 costs USD 472.")]);
    old.captured_at = serde_json::from_value(json!("2026-11-18T00:00:00Z")).unwrap();
    new.captured_at = serde_json::from_value(json!("2026-11-18T00:01:00Z")).unwrap();
    for block in &mut old.blocks {
        block.source_url = Some("https://fares.test/result".into());
        block.frame_id = Some("fare-frame".into());
    }
    new.blocks[1].source_url = Some("https://fares.test/result".into());
    new.blocks[1].frame_id = Some("fare-frame".into());
    state.chat.keep(old.clone());
    state.chat.keep(new.clone());
    let parent = block_evidence(&new, "s0");
    state.record_read(&new, vec![Fact::read(&parent.quote.clone(), parent, FactReader::LlmQuote).answering()], false);

    agent.replay_sources(&mut state);
    let notes = state.notes_to_compose();
    let old_id = crate::memory::fact_id(&crate::retrieval::whole_page_facts(&old)[0]);
    assert!(notes.facts_by_id().contains_key(&old_id), "the stop recovers the earlier frame");
    assert!(
        notes.evidence().values().any(|evidence| evidence.quote == "Flight AB123 costs USD 472."),
        "the newer frame is present in the composition notes too"
    );
    assert!(notes.superseded(&old_id), "the older frame fare must be marked superseded for the stop's composer");
}
