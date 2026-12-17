//! A press Chrome sent no click for counts as a commit, since a control that acts on the press may have acted, but one
//! that acts on the click did not (#1723). Its retry is judged against the page, or put to the person, never refused
//! as a commit after the ones the task asked for.

use super::*;
use crate::policy::Commit;
use fastbrowse_core::models::{Approval, AuthorizeRequest};
use fastbrowse_core::safety::{DONE, MET};

/// A press of the Post in `form` counted as a commit, with or without a click sent for it, on the gated page.
fn posted(no_click: bool, form: Option<&str>) -> HistoryEntry {
    HistoryEntry {
        no_click,
        commit: Some(Commit::Taken),
        form_id: form.map(Into::into),
        document_key: Some(observation(&[]).document_key),
        ..executed(Some(Operation::Click), Some("Post"), false)
    }
}

/// The run's steps: the reply typed, then a Post counted as a commit, with or without a click sent for it.
fn typed_then_posted(no_click: bool) -> Vec<HistoryEntry> {
    let typed =
        HistoryEntry { text: Some("Thanks".into()), ..executed(Some(Operation::Fill), Some("Reply text"), true) };
    vec![typed, posted(no_click, None)]
}

/// Gates a second Post after `history`, with Jev reading the task as not asking for it again and answering the page
/// check `met`.
async fn retry_post(
    history: Vec<HistoryEntry>,
    authorized: bool,
    approve: Option<fastbrowse_core::models::Approver>,
    met: &'static str,
) -> (Result<(), Flow>, Arc<Conditioned>, RunState) {
    retry_post_in(history, None, authorized, approve, met).await
}

/// As [`retry_post`], for the Post in `form`.
async fn retry_post_in(
    history: Vec<HistoryEntry>,
    form: Option<&str>,
    authorized: bool,
    approve: Option<fastbrowse_core::models::Approver>,
    met: &'static str,
) -> (Result<(), Flow>, Arc<Conditioned>, RunState) {
    let jev = Arc::new(Conditioned {
        answers: IndexMap::from([("irreversible", 0.95), ("requested", 0.1), ("lasting", 0.95), ("conditional", 0.1)]),
        chosen: IndexMap::from([("values", "first"), ("met", met)]),
        asked: Default::default(),
    });
    let agent = Agent::new(Arc::new(NoPage), jev.clone(), Arc::new(ScriptedLLM)).with_person(approve, None);
    let mut state = run_state();
    state.raw_task = "Reply 'Thanks' to the newest comment.".into();
    state.authorization = Authorization { irreversible_actions: authorized };
    state.history = history;
    state.commits = 1;
    let post = Control { form_id: form.map(Into::into), ..button("Post") };
    let page = observation(std::slice::from_ref(&post));
    let decision = Decision { operation_confidence: 0.86, ..code_decision(Operation::Click, Some(post)) };
    let gated = agent.gate_irreversible(&mut state, &page, &decision).await;
    (gated, jev, state)
}

fn approving() -> (fastbrowse_core::models::Approver, Arc<Mutex<Vec<AuthorizeRequest>>>) {
    let asked: Arc<Mutex<Vec<AuthorizeRequest>>> = Arc::default();
    let log = asked.clone();
    let approve: fastbrowse_core::models::Approver = Arc::new(move |request| {
        log.lock().unwrap().push(request);
        Box::pin(async { Approval::Approved })
    });
    (approve, asked)
}

/// Every question about the retry is told the earlier Post sent no click: listed as a plain click, Jev read it as the
/// reply posted.
#[tokio::test]
async fn test_an_authorized_retry_of_a_press_that_sent_no_click_goes_ahead_once_the_page_shows_it_not_done() {
    let (gated, jev, state) = retry_post(typed_then_posted(true), true, None, MET).await;
    gated.expect("the retry is checked against the page, not refused as an extra commit");
    assert!(state.committing);
    let asked = jev.asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "the gate's questions, then the page check");
    for (question, key) in [(0, "requested"), (0, "conditional"), (1, "met")] {
        let said = &asked[question].1[key];
        assert!(said.contains("- click 'Post', for which Chrome sent no click"), "{key}: {said}");
    }
}

/// A Post that sent the reply on the press: the page shows it, and the page check refuses the second.
#[tokio::test]
async fn test_a_retry_of_a_press_that_acted_on_mousedown_is_refused_by_the_page_check() {
    let (gated, jev, _) = retry_post(typed_then_posted(true), true, None, DONE).await;
    let Err(Flow::Unsure(unsure)) = gated else { panic!("the second Post went ahead: {gated:?}") };
    assert!(unsure.reason.contains("has already been done by this run"), "{}", unsure.reason);
    assert_eq!(jev.asked.lock().unwrap().len(), 2, "refused by the page check");
}

/// A run with a person to ask and no authorization: the person approved the first Post, and is asked about the retry
/// with the reason it is asked again.
#[tokio::test]
async fn test_a_retry_of_an_approved_press_that_sent_no_click_is_put_to_the_person() {
    let (approve, asked) = approving();
    let (gated, _, state) = retry_post(typed_then_posted(true), false, Some(approve), MET).await;
    gated.expect("the person approved the retry");
    assert!(state.committing);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].reason.contains("Chrome sent no click for that press"), "{}", asked[0].reason);
}

/// Authorization covers what the task asks for, and the first Post went ahead on the person's word instead: its retry
/// goes back to them, though an authorized run needs no one's word for a press the task asked for.
#[tokio::test]
async fn test_an_authorized_retry_of_a_press_only_the_person_approved_is_put_to_the_person() {
    let (approve, asked) = approving();
    let mut history = typed_then_posted(true);
    let (gated, _, state) = retry_post(history.clone(), true, Some(approve.clone()), MET).await;
    gated.expect("the retry of a requested press is checked against the page");
    assert!(state.committing && !state.approved);
    assert!(asked.lock().unwrap().is_empty());
    history.last_mut().unwrap().approved = true;
    let (gated, jev, state) = retry_post(history, true, Some(approve), MET).await;
    gated.expect("the person approved the retry");
    assert!(state.committing && state.approved);
    assert_eq!(jev.asked.lock().unwrap().len(), 1, "the person decides it, not the page check");
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].reason.contains("Chrome sent no click for that press"), "{}", asked[0].reason);
}

/// A Post Chrome sent a click for is a commit made: one more is refused without asking (#1317).
#[tokio::test]
async fn test_a_retry_of_a_clicked_commit_is_refused_without_asking() {
    let (approve, asked) = approving();
    let (gated, jev, _) = retry_post(typed_then_posted(false), false, Some(approve.clone()), MET).await;
    let Err(Flow::Unsure(unsure)) = gated else { panic!("an extra commit went ahead: {gated:?}") };
    assert!(unsure.reason.contains("after this run made the commits it does ask for"), "{}", unsure.reason);
    assert!(asked.lock().unwrap().is_empty());
    let said = jev.asked.lock().unwrap()[0].1["requested"].clone();
    assert!(!said.contains("no click"), "{said}");
    let (gated, _, _) = retry_post(typed_then_posted(false), true, Some(approve), MET).await;
    assert!(matches!(gated, Err(Flow::Unsure(_))), "{gated:?}");
}

/// A press Chrome sent no click for, then a retry Chrome clicked: the reply is posted, and a third Post is an extra
/// commit refused without asking, though an earlier press of it sent no click.
#[tokio::test]
async fn test_a_press_after_a_clicked_retry_is_refused_without_asking() {
    let mut history = typed_then_posted(true);
    history.push(posted(false, None));
    let (approve, asked) = approving();
    for (authorized, approve) in [(true, None), (false, Some(approve))] {
        let (gated, jev, _) = retry_post(history.clone(), authorized, approve, MET).await;
        let Err(Flow::Unsure(unsure)) = gated else { panic!("an extra commit went ahead: {gated:?}") };
        assert!(unsure.reason.contains("after this run made the commits it does ask for"), "{}", unsure.reason);
        assert_eq!(jev.asked.lock().unwrap().len(), 1, "refused without the page check");
    }
    assert!(asked.lock().unwrap().is_empty());
}

/// A Post under another comment reads alike but is another control: the press Chrome sent no click for was not its.
#[tokio::test]
async fn test_a_same_labelled_control_in_another_form_is_not_the_retry() {
    let typed =
        HistoryEntry { text: Some("Thanks".into()), ..executed(Some(Operation::Fill), Some("Reply text"), true) };
    let history = vec![typed, posted(true, Some("reply-1"))];
    let (approve, asked) = approving();
    for (authorized, approve) in [(true, None), (false, Some(approve))] {
        let (gated, _, _) = retry_post_in(history.clone(), Some("reply-2"), authorized, approve, MET).await;
        let Err(Flow::Unsure(unsure)) = gated else { panic!("another form's Post went ahead: {gated:?}") };
        assert!(unsure.reason.contains("after this run made the commits it does ask for"), "{}", unsure.reason);
    }
    assert!(asked.lock().unwrap().is_empty());
    let (gated, _, _) = retry_post_in(vec![posted(true, Some("reply-1"))], Some("reply-1"), true, None, MET).await;
    gated.expect("the same form's Post is the retry");
}

/// With no authorization and no one to ask, the retry is refused once with the rule stated, as any extra commit is,
/// not stopped for a confirmation no one can give.
#[tokio::test]
async fn test_an_unauthorized_retry_with_no_one_to_ask_is_refused_once() {
    let (gated, _, _) = retry_post(typed_then_posted(true), false, None, MET).await;
    let Err(Flow::Unsure(unsure)) = gated else { panic!("the retry did not refuse once: {gated:?}") };
    assert!(unsure.reason.contains("after this run made the commits it does ask for"), "{}", unsure.reason);
}

/// A reply box whose Post took no click on its first press: Chrome sent none, as when a blur redraws the button.
struct Replying {
    now: Mutex<Observation>,
    presses: std::sync::atomic::AtomicUsize,
    posts: std::sync::atomic::AtomicUsize,
}

impl Page for Replying {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }

    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        let now = self.now.lock().unwrap().clone();
        Box::pin(async move { Ok(now) })
    }

    fn document_changed<'a>(&'a self, _: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    fn navigate<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        Box::pin(async { Ok(capture(&[(BlockKind::Paragraph, "Newest comment: nice work")])) })
    }

    fn act<'a>(&'a self, action: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        use std::sync::atomic::Ordering::SeqCst;
        let no_click = action.target_id.as_deref() == Some("post") && self.presses.fetch_add(1, SeqCst) == 0;
        if action.target_id.as_deref() == Some("post") && !no_click {
            self.posts.fetch_add(1, SeqCst);
        }
        Box::pin(async move {
            Ok(ActResult {
                outcome: StepOutcome::Executed,
                failure: None,
                page_changed: !no_click,
                detail: no_click.then(|| "the page took the press and the release but Chrome sent no click".into()),
                moved: false,
                landed: None,
                no_click,
            })
        })
    }

    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Err(BrowserError::ScreenshotsUnavailable("a scripted page draws nothing".into())) })
    }

    fn withhold_frames(&self, _: bool) {}

    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        let url = self.now.lock().unwrap().url.clone();
        Box::pin(async move { Ok(url) })
    }

    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async { Ok(Some(200)) })
    }

    fn lifecycle_mark(&self) -> u64 {
        0
    }

    fn wait_for_lifecycle(&self, _: u64, _: f64) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
}

/// The browser's word that no click was sent reaches the gate through the run's own record of the step: the person who
/// approved the first Post is asked about the second, and the reply is posted once.
#[tokio::test]
async fn test_a_run_asks_the_person_again_after_a_press_chrome_sent_no_click_for() {
    for authorized in [false, true] {
        asks_again_after_an_unclicked_press(authorized).await;
    }
}

async fn asks_again_after_an_unclicked_press(authorized: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    const ASKED: &[(&str, f64)] = &[("irreversible", 0.9), ("requested", 0.0)];
    let script = "click Post; click Post";
    let page = Arc::new(Replying {
        now: Mutex::new(at("https://forum.test/thread", &[button("Post")])),
        presses: Default::default(),
        posts: Default::default(),
    });
    let (approve, asked) = approving();
    let jev = Noul(ScriptedJev::new(steps(script)), ASKED);
    let agent = Agent::new(page.clone(), Arc::new(jev), driven(steps(script))).with_person(Some(approve), None);
    let options = crate::agent::RunOptions {
        start: Some("https://forum.test/thread".into()),
        limits: Some(Limits { max_steps: Some(2), ..Limits::default() }),
        authorization: Some(Authorization { irreversible_actions: authorized }),
        ..Default::default()
    };
    agent.run("Reply 'Thanks' to the newest comment", options).await.unwrap();
    assert_eq!(asked.lock().unwrap().len(), 2, "the person was not asked about the retry");
    assert_eq!(page.posts.load(SeqCst), 1);
}
