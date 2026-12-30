//! What a site's 5xx reply to a send says never stands as what became of the send, whatever the run does next (#1947).

use super::*;

const FORM: &str = "https://example.test/message";
const SENT: &str = "Your message has been sent.";
const FAILED: &str = "The site's reply to what the run sent reports a failure";
const EARLIER: &str = "a page the site served as a failure in reply to an earlier send";

fn time(second: u32) -> fastbrowse_core::py::datetime::DateTime {
    serde_json::from_value(json!(format!("2026-12-30T03:24:{second:02}Z"))).unwrap()
}

fn page(status: i64, second: u32) -> Observation {
    Observation { response_status: Some(status), captured_at: time(second), ..at(FORM, &[]) }
}

/// A run whose send was answered 503 with `text`, and which then opened the form again.
fn after_failed_send(text: &str) -> (Agent, RunState, Observation) {
    let (reply, form) = (page(503, 10), page(200, 20));
    let jev = Arc::new(DoneCheckJev::new(Default::default(), 1.0, "done"));
    let agent = Agent::new(Arc::new(FinishPage(form.clone())), jev, Arc::new(ScriptedLLM));
    let mut state = run_state();
    state.output_intent = super::super::state::OutputIntent::Text;
    state.history.push(executed(Some(Operation::Click), Some("Send"), true));
    state.site_failure = Some(SiteFailure { sent: true, ..SiteFailure::http(FORM, 503, 0) });
    let shown = |text: &str, second| Capture {
        url: FORM.into(),
        captured_at: time(second),
        ..capture(&[(BlockKind::Paragraph, text)])
    };
    state.keep_shown(shown(text, 11), &reply);
    state.keep_shown(shown("Send the team a message.", 21), &form);
    (agent, state, form)
}

/// Calls done with `claims` on `page`: what the driver is told back, empty when nothing is.
async fn done(agent: &Agent, state: &mut RunState, page: &Observation, claims: serde_json::Value) -> String {
    let answer = serde_json::from_value(claims).unwrap();
    let done = super::super::driver::TerminalAct::Done { answer, numbered: false, data: None, cites: Vec::new() };
    let ended = agent.dispatch(state, page, super::super::driver::Act::Terminal(done), None, None).await;
    assert!(!matches!(ended, Ok(Some(_))), "the run ended on the failed reply: {ended:?}");
    std::mem::take(&mut state.chat.notices).iter().map(|notice| notice.text().to_string()).collect()
}

fn quoting(quote: &str) -> serde_json::Value {
    json!([{"text": "The message was sent.", "quotes": [quote], "pages": [], "tally": null, "within": null}])
}

/// The delivery claim quoted only the 503 page, and a second claim quoting the form carried it past the check.
#[tokio::test]
async fn a_claim_resting_on_the_failed_reply_is_refused_beside_one_that_does_not() {
    let (agent, mut state, form) = after_failed_send(SENT);
    let mut claims = quoting(SENT);
    claims.as_array_mut().unwrap().extend(quoting("Send the team a message.").as_array().unwrap().clone());
    let told = done(&agent, &mut state, &form, claims).await;
    assert!(told.contains(FAILED), "{told}");
}

/// A tally that named no page and quoted nothing cleared the refusal a done with no claim gets, alone or beside a claim
/// the form carries.
#[tokio::test]
async fn a_count_that_cites_nothing_is_refused_while_the_failed_send_stands() {
    let tally = json!({"op": "count", "of": "message sent", "field": null, "written": "1"});
    let count = json!({"text": "1 message was sent.", "quotes": [], "pages": [], "tally": tally, "within": null});
    let form_claim = quoting("Send the team a message.")[0].clone();
    for claims in [json!([count]), json!([count, form_claim])] {
        let (agent, mut state, form) = after_failed_send(SENT);
        state.output_intent = super::super::state::OutputIntent::CarriedOut;
        let told = done(&agent, &mut state, &form, claims.clone()).await;
        assert!(told.contains(FAILED), "{claims}: {told}");
    }
}

/// Calls done with a record whose fields cite `cites`: what the driver is told back.
async fn done_with_fields(cites: serde_json::Value) -> String {
    let (agent, mut state, form) = after_failed_send(SENT);
    let schema = fastbrowse_core::output_schema::output_model(&json!({"type": "object",
        "properties": {"outcome": {"type": "string"}, "form": {"type": "string"}}}))
    .unwrap();
    let act = super::super::driver::Act::Terminal(super::super::driver::TerminalAct::Done {
        answer: Vec::new(),
        numbered: false,
        data: Some(json!({"outcome": "sent", "form": "Send the team a message."})),
        cites: serde_json::from_value(cites).unwrap(),
    });
    // A done that is not refused goes on to the answer's own checks, which these tests script no reply for.
    let _ = agent.dispatch(&mut state, &form, act, Some(&schema), None).await;
    state.chat.notices.iter().map(|notice| notice.text().to_string()).collect()
}

/// A field of the caller's record is a claim too, whatever the fields beside it cite.
#[tokio::test]
async fn a_field_resting_on_the_failed_reply_is_refused_beside_one_that_does_not() {
    let form = json!({"field": "form", "quotes": ["Send the team a message."]});
    let told = done_with_fields(json!([{"field": "outcome", "quotes": [SENT]}, form])).await;
    assert!(told.contains(FAILED), "{told}");
}

/// A field's passages can come in more than one entry, and it rests on all of them.
#[tokio::test]
async fn a_field_cited_in_two_entries_is_judged_on_both() {
    let entry = |field: &str, quote: &str| json!({"field": field, "quotes": [quote]});
    let form = "Send the team a message.";
    let told = done_with_fields(json!([entry("outcome", SENT), entry("outcome", form), entry("form", form)])).await;
    assert!(told.is_empty(), "{told}");
}

/// The refused done left its quote in the notes, and a done that quotes nothing answers from the notes.
#[tokio::test]
async fn a_done_that_quotes_nothing_does_not_answer_from_the_refused_one() {
    for intent in [super::super::state::OutputIntent::Text, super::super::state::OutputIntent::CarriedOut] {
        let (agent, mut state, form) = after_failed_send(SENT);
        state.output_intent = intent;
        for claims in [quoting(SENT), json!([])] {
            let told = done(&agent, &mut state, &form, claims.clone()).await;
            assert!(told.contains(FAILED), "{intent:?} {claims}: {told}");
        }
    }
}

/// A second send that went through cleared the failure, and with it the refusal of the first one's page.
#[tokio::test]
async fn a_later_send_that_goes_through_is_not_shown_by_the_failed_ones_page() {
    let (agent, mut state, form) = after_failed_send(SENT);
    state.site_failure = None;
    let told = done(&agent, &mut state, &form, quoting(SENT)).await;
    assert!(told.contains(EARLIER), "{told}");
    assert!(state.site_failure.is_none(), "the page in front reported no failure");
}

/// Another tab's send went through and cleared the failure, and the run went back to the tab that still showed the 503
/// page: read again there, its confirmation is still the failed send's.
#[tokio::test]
async fn the_failed_reply_read_again_after_a_later_send_is_still_the_failed_one() {
    let (agent, mut state, form) = after_failed_send("");
    let reply = Observation { document_key: "reply".into(), ..page(503, 30) };
    agent.arrive(&mut state, &reply).await.unwrap();
    state.site_failure = None;
    let again = Capture { url: FORM.into(), captured_at: time(41), ..capture(&[(BlockKind::Paragraph, SENT)]) };
    state.keep_shown(again, &Observation { captured_at: time(40), ..reply });
    let told = done(&agent, &mut state, &form, quoting(SENT)).await;
    assert!(told.contains(EARLIER), "{told}");
}

/// The words read off a screenshot are of the page it was taken of, though the form is now open at that address.
#[tokio::test]
async fn a_quote_read_off_a_screenshot_of_the_failed_reply_is_of_that_reply() {
    let (agent, mut state, form) = after_failed_send("");
    let shot = super::super::driver::Act::Action(fastbrowse_core::protocol::SessionAction::Screenshot);
    assert!(agent.dispatch(&mut state, &page(503, 10), shot, None, None).await.unwrap().is_none());
    state.chat.notices.clear();
    let told = done(&agent, &mut state, &form, quoting(SENT)).await;
    assert!(told.contains(FAILED), "{told}");
}

/// A tally names the pages it counts over and quotes nothing off them.
#[tokio::test]
async fn a_count_over_the_failed_reply_alone_is_refused() {
    let (agent, mut state, _) = after_failed_send(SENT);
    // The run went on to another address, so the page the count names is the reply and not the page in front.
    state.chat.shown.retain(|shown| shown.text == SENT);
    let elsewhere = Observation { response_status: Some(200), ..at("https://example.test/account", &[]) };
    let tally = json!({"op": "count", "of": "messages sent", "field": null, "written": "1"});
    let claims =
        json!([{"text": "1 message was sent.", "quotes": [], "pages": [FORM], "tally": tally, "within": null}]);
    let told = done(&agent, &mut state, &elsewhere, claims).await;
    assert!(told.contains(FAILED), "{told}");
}

/// A run that gave up on the failed send answered "The site indicated the message was delivered": from the refused
/// done's note, and from the page itself, which a stop reads whole when no done quoted it.
#[tokio::test]
async fn a_run_that_ends_on_the_failed_send_does_not_answer_with_its_page() {
    for refused_first in [false, true] {
        let (agent, mut state, form) = after_failed_send(SENT);
        if refused_first {
            done(&agent, &mut state, &form, quoting(SENT)).await;
        }
        // The reply is the last page met.
        state.chat.sources.retain(|source| !format!("{source:?}").contains("Send the team"));
        let ledger = state.ledger.clone();
        let stop = Flow::Stop(super::super::state::Stop::new(Status::Error, "Chat/give-up", "The send failed"));
        let result = agent.stopped(stop, Some(&mut state), &ledger).await;
        assert!(state.notes.facts().iter().all(|fact| fact.text != SENT), "given to the answer: {:?}", state.notes);
        assert!(!serde_json::to_string(&result).unwrap().contains(SENT), "{result:?}");
    }
}

/// A Jev that never answers, so the run's clock or its browser's bill runs out on the question.
struct SilentJev;

impl DecisionClient for SilentJev {
    fn profile(&self) -> DecisionProfile {
        DecisionProfile::jev()
    }

    fn evaluate<'a>(
        &'a self,
        _: &'a serde_json::Value,
        _: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(std::future::pending())
    }
}

/// A limit reached while the done was judged dropped the judging with the failed reply's words already in the notes, and
/// the partial answer said the message had been sent.
#[tokio::test(start_paused = true)]
async fn a_run_cut_short_judging_a_done_does_not_answer_with_the_failed_reply() {
    let (_, mut state, form) = after_failed_send(SENT);
    state.output_intent = super::super::state::OutputIntent::Unknown;
    let agent = Agent::new(Arc::new(FinishPage(form.clone())), Arc::new(SilentJev), Arc::new(ScriptedLLM));
    let judging = done(&agent, &mut state, &form, quoting(SENT));
    assert!(tokio::time::timeout(std::time::Duration::from_secs(60), judging).await.is_err(), "the done was judged");
    let ledger = state.ledger.clone();
    let result = agent.out_of_budget(Some(&mut state), &ledger, None);
    assert_eq!(result.status, Status::BudgetExceeded);
    assert!(!serde_json::to_string(&result).unwrap().contains(SENT), "{result:?}");
}

/// The page a send lands on is quoted for claims to cite, unless the site served it as a failure.
#[tokio::test]
async fn a_failed_replys_words_are_not_kept_as_the_sends_notice() {
    for (status, kept) in [(200, 1), (503, 0)] {
        let (agent, mut state, form) = after_failed_send("");
        state.site_failure = None;
        state.acted_from = Some(Observation { document_key: "form".into(), ..form });
        state.committing = true;
        // The words `FinishPage` captures.
        let reply =
            Observation { document_key: "reply".into(), viewport_text: "Record B: 34".into(), ..page(status, 30) };
        agent.arrive(&mut state, &reply).await.unwrap();
        assert_eq!(state.notes.facts().len(), kept, "{status}");
    }
}
