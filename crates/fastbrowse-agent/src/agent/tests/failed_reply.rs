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

/// A second send that went through cleared the failure, and with it the refusal of the first one's page.
#[tokio::test]
async fn a_later_send_that_goes_through_is_not_shown_by_the_failed_ones_page() {
    let (agent, mut state, form) = after_failed_send(SENT);
    state.site_failure = None;
    let told = done(&agent, &mut state, &form, quoting(SENT)).await;
    assert!(told.contains(EARLIER), "{told}");
    assert!(state.site_failure.is_none(), "the page in front reported no failure");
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
