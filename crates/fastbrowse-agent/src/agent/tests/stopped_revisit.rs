//! A revisited page is the latest source even if an intervening read retired its notes.

use super::*;

#[tokio::test]
async fn test_a_stop_reads_a_revisited_page_whose_notes_were_retired() {
    let agent = Agent::new(Arc::new(NoPage), Arc::new(ScriptedJev::new(Vec::new())), Arc::new(ScriptedLLM));
    let mut state = run_state();
    state.output_intent = super::super::state::OutputIntent::Text;
    let mut old = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 251.")]);
    let mut new = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 472.")]);
    old.captured_at = serde_json::from_value(json!("2026-11-18T00:00:00Z")).unwrap();
    new.captured_at = serde_json::from_value(json!("2026-11-18T00:01:00Z")).unwrap();
    let old_fare = Fact::read(&old.text, block_evidence(&old, "s0"), FactReader::LlmQuote).answering();
    let new_fare = Fact::read(&new.text, block_evidence(&new, "s0"), FactReader::LlmQuote).answering();
    let old_id = crate::memory::fact_id(&old_fare);
    let new_id = crate::memory::fact_id(&new_fare);
    state.chat.keep(old.clone());
    state.record_read(&old, vec![old_fare], false);
    state.chat.keep(new.clone());
    state.record_read(&new, vec![new_fare], false);
    assert!(!state.notes.current(&old_id));
    assert!(state.notes.current(&new_id));

    // The driver sees the first fare again, then gives up without another done.
    old.captured_at = serde_json::from_value(json!("2026-11-18T00:02:00Z")).unwrap();
    state.chat.keep(old);
    let ledger = state.ledger.clone();
    let stop = Flow::Stop(super::super::state::Stop::new(Status::Error, "Chat/give-up", "Details unavailable"));
    let result = agent.stopped(stop, Some(&mut state), &ledger).await;

    assert_eq!(result.status, Status::Error);
    assert!(!state.notes.superseded(&old_id), "the fare on the page most recently shown must stand again");
}
