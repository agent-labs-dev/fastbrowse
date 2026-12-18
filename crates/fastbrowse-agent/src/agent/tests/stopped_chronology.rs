//! Recovering pages at a stop must preserve the order in which the driver saw them.

use super::*;

#[tokio::test]
async fn test_a_stop_does_not_supersede_a_noted_new_fare_with_an_older_capture() {
    let agent = Agent::new(Arc::new(NoPage), Arc::new(ScriptedJev::new(Vec::new())), Arc::new(ScriptedLLM));
    let mut state = run_state();
    state.output_intent = super::super::state::OutputIntent::Text;
    let mut old = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 251.")]);
    let mut new = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 472.")]);
    old.captured_at = serde_json::from_value(json!("2026-11-18T00:00:00Z")).unwrap();
    new.captured_at = serde_json::from_value(json!("2026-11-18T00:01:00Z")).unwrap();
    state.chat.keep(old.clone());
    state.chat.keep(new.clone());
    // A refused done can already have quoted the newer page when the driver gives up.
    let fare = Fact::read(&new.text, block_evidence(&new, "s0"), FactReader::LlmQuote).answering();
    let fare_id = crate::memory::fact_id(&fare);
    state.record_read(&new, vec![fare], false);
    assert!(state.notes.current(&fare_id));
    let ledger = state.ledger.clone();
    let stop = Flow::Stop(super::super::state::Stop::new(Status::Error, "Chat/give-up", "Details unavailable"));

    let result = agent.stopped(stop, Some(&mut state), &ledger).await;

    assert_eq!(result.status, Status::Error);
    assert!(
        state.notes.current(&fare_id),
        "recovering the older USD 251 page must not mark the newer USD 472 quote superseded"
    );
}

#[tokio::test]
async fn test_a_stop_preserves_a_new_quote_after_recovering_an_older_frame() {
    let agent = Agent::new(Arc::new(NoPage), Arc::new(ScriptedJev::new(Vec::new())), Arc::new(ScriptedLLM));
    let mut state = run_state();
    state.output_intent = super::super::state::OutputIntent::Text;
    let mut old = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 251.")]);
    let mut new = capture(&[(BlockKind::Paragraph, "Flight AB123 costs USD 472.")]);
    old.captured_at = serde_json::from_value(json!("2026-11-18T00:00:00Z")).unwrap();
    new.captured_at = serde_json::from_value(json!("2026-11-18T00:01:00Z")).unwrap();
    old.url = "https://example.test/search".into();
    old.blocks[0].source_url = Some(new.url.clone());
    old.blocks[0].frame_id = Some("fare-frame".into());
    state.chat.keep(old.clone());
    state.chat.keep(new.clone());
    // A refused done can already have quoted the newer page when the driver gives up.
    let fare = Fact::read(&new.text, block_evidence(&new, "s0"), FactReader::LlmQuote).answering();
    let fare_id = crate::memory::fact_id(&fare);
    state.record_read(&new, vec![fare], false);
    assert!(state.notes.current(&fare_id));
    let ledger = state.ledger.clone();
    let stop = Flow::Stop(super::super::state::Stop::new(Status::Error, "Chat/give-up", "Details unavailable"));

    let result = agent.stopped(stop, Some(&mut state), &ledger).await;

    assert_eq!(result.status, Status::Error);
    assert!(
        state.notes.current(&fare_id),
        "recovering the older embedded USD 251 page must not supersede the newer USD 472 quote at the frame address"
    );
}
