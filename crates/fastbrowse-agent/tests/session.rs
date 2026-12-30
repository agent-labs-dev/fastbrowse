//! End-to-end unit/integration tests for `AgentSession` driven by an external caller.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, AgentSession, RunOptions};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{
    Answer, ChoiceAnswer, DecisionClient, DecisionError, DecisionProfile, Evaluation, NoulAnswer, Question,
};
use fastbrowse_core::llm::ExternalLlm;
use fastbrowse_core::models::{
    Approval, Artifact, CostBasis, CostComponent, CostLine, Limits, Operation, SecretRef, SecretResolver, Status,
};
use fastbrowse_core::page::{
    ActResult, Action, BrowserError, Capture, Control, Download, FillReceiver, Observation, Page, Saved,
};
use fastbrowse_core::protocol::{
    SessionAction, SessionActionOutcome, SessionClaim, SessionGiveUpStatus, SessionStopReason,
};
use indexmap::IndexMap;
use serde_json::{Value, json};

#[derive(Clone)]
struct ScriptedDecision {
    probs: Arc<Mutex<HashMap<String, f64>>>,
    default_prob: f64,
}

impl ScriptedDecision {
    fn new(default_prob: f64) -> Self {
        Self { probs: Arc::default(), default_prob }
    }

    fn with(self, key: &str, prob: f64) -> Self {
        self.probs.lock().unwrap().insert(key.to_string(), prob);
        self
    }
}

impl DecisionClient for ScriptedDecision {
    fn profile(&self) -> DecisionProfile {
        DecisionProfile::jev()
    }

    fn evaluate<'a>(
        &'a self,
        _state: &'a Value,
        questions: &'a IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let probs = self.probs.lock().unwrap();
            let answers = questions
                .iter()
                .map(|(key, question)| {
                    let answer = match question {
                        Question::Choice(q) => {
                            let choice = ["allowed", "own", "any", "none", "no", "direct", "text"]
                                .into_iter()
                                .find(|candidate| q.criteria.contains_key(*candidate))
                                .map(str::to_string)
                                .unwrap_or_else(|| q.criteria.keys().next().cloned().unwrap_or_default());
                            let mut probabilities = IndexMap::new();
                            for opt in q.criteria.keys() {
                                probabilities.insert(opt.clone(), if opt == &choice { 0.9 } else { 0.05 });
                            }
                            Answer::Choice(ChoiceAnswer {
                                kind: Default::default(),
                                choice,
                                probabilities,
                                confidence: 0.9,
                            })
                        }
                        _ => {
                            let p = probs.get(key).copied().unwrap_or(self.default_prob);
                            Answer::Noul(NoulAnswer { kind: Default::default(), probability: p })
                        }
                    };
                    (key.clone(), answer)
                })
                .collect();
            Ok(Evaluation {
                model: "scripted".into(),
                answers,
                cost: CostLine::new(CostComponent::Jev, CostBasis::Metered, Some(0.0)),
                input_tokens: 0,
                requests: 1,
            })
        })
    }
}

struct MockPage {
    pages: Mutex<Vec<Observation>>,
    index: Mutex<usize>,
    actions: Mutex<Vec<Action>>,
    withheld: Mutex<bool>,
    downloads: Mutex<Vec<Download>>,
    under_way: AtomicBool,
    /// Whether a file lands during the next capture of the page.
    saves_on_capture: AtomicBool,
}

impl MockPage {
    fn new(pages: Vec<Observation>) -> Self {
        Self {
            pages: Mutex::new(pages),
            index: Mutex::new(0),
            actions: Mutex::default(),
            withheld: Mutex::new(false),
            downloads: Mutex::default(),
            under_way: AtomicBool::default(),
            saves_on_capture: AtomicBool::default(),
        }
    }

    fn current(&self) -> Observation {
        let pages = self.pages.lock().unwrap();
        let index = *self.index.lock().unwrap();
        pages[index.min(pages.len() - 1)].clone()
    }
}

impl Page for MockPage {
    fn navigate<'a>(&'a self, _url: &'a str, _frame: Option<&'a str>) -> BoxFuture<'a, Result<(), BrowserError>> {
        Box::pin(async { Ok(()) })
    }

    fn observe(&self) -> BoxFuture<'_, Result<Observation, BrowserError>> {
        Box::pin(async { Ok(self.current()) })
    }

    fn act<'a>(
        &'a self,
        action: &'a Action,
        _observation: &'a Observation,
    ) -> BoxFuture<'a, Result<ActResult, BrowserError>> {
        Box::pin(async move {
            self.actions.lock().unwrap().push(action.clone());
            let mut idx = self.index.lock().unwrap();
            let len = self.pages.lock().unwrap().len();
            let moved = if matches!(action.operation, Operation::Click | Operation::Fill) && *idx + 1 < len {
                *idx += 1;
                true
            } else {
                false
            };
            let mut result: ActResult = serde_json::from_value(json!({
                "outcome": "executed",
                "page_changed": moved || action.operation == Operation::Fill,
                "moved": moved,
            }))
            .unwrap();
            if action.operation == Operation::Fill {
                result.landed =
                    Some(FillReceiver { element: "field".into(), document: "document".into(), value: None });
            }
            Ok(result)
        })
    }

    fn capture(&self) -> BoxFuture<'_, Result<Capture, BrowserError>> {
        Box::pin(async {
            if self.saves_on_capture.swap(false, Ordering::SeqCst) {
                self.downloads.lock().unwrap().push(saved("export.png"));
            }
            let obs = self.current();
            let end = obs.viewport_text.chars().count() as i64;
            let blocks = if end > 0 {
                vec![json!({
                    "source_id": format!("src-{}", obs.document_key),
                    "kind": "paragraph",
                    "frame_id": null,
                    "start": 0,
                    "end": end,
                })]
            } else {
                vec![]
            };
            Ok(serde_json::from_value(json!({
                "url": obs.url,
                "title": obs.title,
                "text": obs.viewport_text,
                "captured_at": obs.captured_at,
                "sha256": format!("sha-{}", obs.document_key),
                "blocks": blocks,
            }))
            .unwrap())
        })
    }

    fn address(&self) -> BoxFuture<'_, Result<String, BrowserError>> {
        Box::pin(async { Ok(self.current().url) })
    }

    fn screenshot(&self) -> BoxFuture<'_, Result<Vec<u8>, BrowserError>> {
        Box::pin(async { Ok(vec![137, 80, 78, 71, 13, 10, 26, 10]) })
    }

    fn artifacts(&self) -> Vec<Artifact> {
        vec![]
    }

    fn downloads(&self) -> Vec<Download> {
        self.downloads.lock().unwrap().clone()
    }

    fn download_under_way(&self) -> bool {
        self.under_way.load(Ordering::SeqCst)
    }

    fn document_changed<'a>(&'a self, _before: &'a Observation) -> BoxFuture<'a, Result<bool, BrowserError>> {
        Box::pin(async { Ok(false) })
    }

    fn redrawn<'a>(
        &'a self,
        _before: &'a Observation,
        _timeout: f64,
        _target: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, BrowserError>> {
        Box::pin(async { Ok(false) })
    }

    fn response_status(&self) -> BoxFuture<'static, Result<Option<i64>, BrowserError>> {
        Box::pin(async { Ok(Some(200)) })
    }

    fn lifecycle_mark(&self) -> u64 {
        0
    }

    fn wait_for_lifecycle(&self, _mark: u64, _timeout: f64) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }

    fn withhold_frames(&self, held: bool) {
        *self.withheld.lock().unwrap() = held;
    }
}

fn obs(url: &str, doc: &str, text: &str, controls: Vec<Control>) -> Observation {
    serde_json::from_value(json!({
        "url": url,
        "title": format!("Title {doc}"),
        "page_key": format!("pk-{doc}"),
        "document_key": doc,
        "captured_at": "2026-12-21T10:00:00Z",
        "viewport_text": text,
        "tabs": [],
        "controls": controls,
    }))
    .unwrap()
}

struct StaticSecret {
    name: String,
    origin: String,
    value: String,
}

impl SecretResolver for StaticSecret {
    fn available(&self) -> Vec<SecretRef> {
        vec![SecretRef { name: self.name.clone(), origins: vec![self.origin.clone()] }]
    }

    fn resolve<'a>(&'a self, name: &'a str, origin: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { (name == self.name && origin == self.origin).then(|| self.value.clone()) })
    }
}

/// Jev-only (`ExternalLlm`) session: open -> batch act stops on page change with exact index ->
/// uncited `done` refused leaving session open -> cited `done` completes with zero LLM spend.
#[tokio::test]
async fn external_session_runs_batch_stops_on_page_change_and_completes_with_cited_claims_without_llm() {
    let page1 = obs(
        "https://shop.test/items",
        "doc1",
        "Catalog page. Click Next to see the price.",
        vec![
            Control::new("main:1", "button", "Next", [Operation::Click]),
            Control::new("main:2", "button", "Other", [Operation::Click]),
        ],
    );
    let page2 = obs("https://shop.test/price", "doc2", "Total price is $42.00.", vec![]);
    let mock = Arc::new(MockPage::new(vec![page1, page2]));
    // `reports` > 0.5 so text answer is expected; `irreversible` = 0.0 so click is harmless.
    let jev = Arc::new(ScriptedDecision::new(0.0).with("reports", 0.9));
    let agent = Agent::new(mock.clone(), jev, Arc::new(ExternalLlm));

    let (mut session, opened) =
        AgentSession::open(agent, "sess-1".into(), "Read the total price.", RunOptions::default()).await.unwrap();
    assert!(opened.terminal_result.is_none());
    assert_eq!(opened.page.url, "https://shop.test/items");
    assert!(opened.page.rendered.contains("Next"), "{}", opened.page.rendered);

    // Send 2 clicks; the first navigates to doc2 so the second must not run.
    let acted = session
        .act(vec![SessionAction::Click { id: "1".into() }, SessionAction::Click { id: "2".into() }])
        .await
        .unwrap();
    assert_eq!(acted.stop_reason, SessionStopReason::PageChanged);
    assert_eq!(acted.stopped_at, Some(1));
    assert_eq!(acted.ran.len(), 1);
    assert_eq!(acted.ran[0].index, 0);
    assert_eq!(acted.ran[0].outcome, SessionActionOutcome::Executed);
    assert_eq!(acted.page.url, "https://shop.test/price");
    assert!(acted.page.rendered.contains("Total price is $42.00."), "{}", acted.page.rendered);
    assert_eq!(mock.actions.lock().unwrap().len(), 1);

    // Uncited / misquoted done is refused while keeping the session open.
    let refused = session
        .done(
            vec![SessionClaim {
                text: "The price is $99.00.".into(),
                quotes: vec!["Total price is $99.00.".into()],
                pages: vec![],
                tally: None,
                within: None,
            }],
            false,
            None,
            vec![],
        )
        .await
        .unwrap();
    assert!(!refused.accepted);
    assert!(refused.result.is_none());
    let refused_page = refused.page.expect("refused done returns page with notices");
    assert!(
        refused_page.notices.iter().any(|notice| notice.contains("done was refused")),
        "{:?}",
        refused_page.notices
    );

    // Cited done completes directly without calling any LLM.
    let finished = session
        .done(
            vec![SessionClaim {
                text: "The total price is $42.00.".into(),
                quotes: vec!["Total price is $42.00.".into()],
                pages: vec![],
                tally: None,
                within: None,
            }],
            false,
            None,
            vec![],
        )
        .await
        .unwrap();
    assert!(finished.accepted, "{:?}", finished.page.as_ref().map(|p| &p.notices));
    let result = finished.result.expect("accepted done returns terminal RunResult");
    assert_eq!(result.status, Status::Complete);
    assert!(
        result.answer.as_deref().unwrap_or_default().starts_with("The total price is $42.00."),
        "{:?}",
        result.answer
    );
    assert!(!result.citations.is_empty());
    assert!(
        result.cost.lines.iter().all(|line| line.component != CostComponent::Llm),
        "external session should record zero LLM spend: {:?}",
        result.cost.lines
    );
    assert!(session.terminal_result().is_some());
}

/// A site that swaps its search field for another as it takes text leaves the id the batch named on no control: the
/// Enter planned behind the typing is sent to the focused field that holds the text, as in a run (#1872).
#[tokio::test]
async fn external_session_sends_a_planned_enter_to_the_field_that_took_the_text() {
    let search = Control::new("main:1", "searchbox", "Search", [Operation::Fill]);
    let swapped = Control {
        focused: Some(true),
        value: Some("cats".into()),
        ..Control::new("main:2", "combobox", "Search", [Operation::Fill])
    };
    let page = |control| obs("https://wiki.test/", "doc1", "Search the wiki.", vec![control]);
    let mock = Arc::new(MockPage::new(vec![page(search), page(swapped)]));
    let agent = Agent::new(mock.clone(), Arc::new(ScriptedDecision::new(0.0)), Arc::new(ExternalLlm));
    let (mut session, _) =
        AgentSession::open(agent, "sess-enter".into(), "Search for cats.", RunOptions::default()).await.unwrap();

    let acted = session
        .act(vec![
            SessionAction::Type { id: "1".into(), text: "cats".into() },
            SessionAction::Key { id: "1".into(), key: "Enter".into() },
        ])
        .await
        .unwrap();

    assert_eq!(acted.stop_reason, SessionStopReason::Completed, "{:?}", acted.page.notices);
    let sent: Vec<_> = mock.actions.lock().unwrap().iter().map(|a| (a.operation, a.target_id.clone())).collect();
    assert_eq!(
        sent,
        [(Operation::Fill, Some("main:1".into())), (Operation::Enter, Some("main:2".into()))],
        "{:?}",
        acted.page.notices
    );
}

#[tokio::test]
async fn external_session_give_up_preserves_status_and_reason() {
    let page = obs("https://bank.test/login", "doc1", "Please sign in.", vec![]);
    let agent =
        Agent::new(Arc::new(MockPage::new(vec![page])), Arc::new(ScriptedDecision::new(0.0)), Arc::new(ExternalLlm));
    let (mut session, _) =
        AgentSession::open(agent, "sess-giveup".into(), "Check balance", RunOptions::default()).await.unwrap();

    let given_up = session.give_up(SessionGiveUpStatus::NeedsLogin, "Login wall requires MFA".into()).await.unwrap();
    assert_eq!(given_up.result.status, Status::NeedsLogin);
    assert!(given_up.result.error.as_deref().unwrap_or_default().contains("Login wall requires MFA"));
    assert!(session.terminal_result().is_some());
}

#[tokio::test]
async fn external_session_enforces_authorization_gate_and_approver_callback() {
    let page = obs(
        "https://shop.test/checkout",
        "doc1",
        "Checkout",
        vec![
            Control::new("main:1", "button", "Delete account", [Operation::Click]),
            Control::new("main:2", "button", "Place order", [Operation::Click]),
        ],
    );
    // Irreversible = 0.95, requested = 0.1 -> held for approval.
    let jev = Arc::new(ScriptedDecision::new(0.0).with("irreversible", 0.95).with("requested", 0.1));
    let mock = Arc::new(MockPage::new(vec![page]));
    let decisions = Arc::new(Mutex::new(vec![Approval::Approved, Approval::Declined]));
    let decisions_cb = decisions.clone();
    let approve = Arc::new(move |_req| {
        let next = decisions_cb.lock().unwrap().pop().unwrap_or(Approval::Declined);
        Box::pin(async move { next }) as BoxFuture<'static, Approval>
    });
    let agent = Agent::new(mock.clone(), jev, Arc::new(ExternalLlm)).with_person(Some(approve), None);
    let (mut session, _) =
        AgentSession::open(agent, "sess-auth".into(), "Look at checkout", RunOptions::default()).await.unwrap();

    // First attempt on button 1: approver declines -> action is refused and never sent to page.
    let declined = session.act(vec![SessionAction::Click { id: "1".into() }]).await.unwrap();
    assert_eq!(declined.stop_reason, SessionStopReason::Refused);
    assert_eq!(declined.ran[0].outcome, SessionActionOutcome::Refused);
    assert!(mock.actions.lock().unwrap().is_empty());

    // Approving button 2 lets it execute on the page.
    let approved = session.act(vec![SessionAction::Click { id: "2".into() }]).await.unwrap();
    assert_eq!(approved.stop_reason, SessionStopReason::Completed, "{:?}", approved.page.notices);
    assert_eq!(approved.ran[0].outcome, SessionActionOutcome::Executed);
    assert_eq!(mock.actions.lock().unwrap().len(), 1);
    assert_eq!(approved.page.step, 2);
}

#[tokio::test]
async fn external_session_resolves_secret_withholds_frames_and_redacts_echo() {
    let secret_value = "s3cr3t-t0k3n-xyz";
    let mut pw = Control::new("main:1", "textbox", "Password", [Operation::Fill]);
    pw.frame_origin = Some("https://auth.test".into());
    let page1 = obs("https://auth.test/login", "doc1", "Enter password", vec![pw]);
    // Page echoes the typed secret back: must be redacted from rendered output and screenshot withheld.
    let page2 = obs("https://auth.test/login", "doc1", &format!("Welcome {secret_value}"), vec![]);
    let mock = Arc::new(MockPage::new(vec![page1.clone(), page2]));
    let resolver = Arc::new(StaticSecret {
        name: "LOGIN_PW".into(),
        origin: "https://auth.test".into(),
        value: secret_value.into(),
    });
    let jev = Arc::new(ScriptedDecision::new(0.0).with("requested", 0.95));
    let agent = Agent::new(mock.clone(), jev, Arc::new(ExternalLlm)).with_secrets(Some(resolver));
    let (mut session, opened) =
        AgentSession::open(agent, "sess-secret".into(), "Log in", RunOptions::default()).await.unwrap();
    assert!(opened.page.notices.iter().any(|n| n.contains("LOGIN_PW")), "{:?}", opened.page.notices);

    let typed = session.act(vec![SessionAction::TypeSecret { id: "1".into(), name: "LOGIN_PW".into() }]).await.unwrap();
    assert_eq!(typed.ran.len(), 1, "typed={typed:?}");
    assert_eq!(typed.ran[0].outcome, SessionActionOutcome::Executed, "{:?}", typed.page.notices);
    assert!(*mock.withheld.lock().unwrap(), "typing a secret must withhold frames; notices={:?}", typed.page.notices);
    assert_eq!(mock.actions.lock().unwrap().len(), 1, "notices={:?}", typed.page.notices);
    assert_eq!(mock.actions.lock().unwrap()[0].text.as_deref(), Some(secret_value));
    assert!(!typed.page.rendered.contains(secret_value));

    // Requesting a screenshot after secret echoed on the page is withheld so pixels never leak the secret.
    let shot = session.act(vec![SessionAction::Screenshot]).await.unwrap();
    assert_eq!(shot.stop_reason, SessionStopReason::Screenshot);
    assert!(shot.page.screenshot.is_none(), "screenshot must be withheld while secret shows on screen");
    assert!(shot.page.notices.iter().any(|n| n.contains("No screenshot was taken")), "{:?}", shot.page.notices);
}

#[tokio::test]
async fn external_session_enforces_max_steps_on_refused_done_and_redacts_goto_credentials() {
    let page = obs("https://shop.test/items", "doc1", "Total price is $42.00.", vec![]);
    let mock = Arc::new(MockPage::new(vec![page]));
    let jev = Arc::new(ScriptedDecision::new(0.0).with("reports", 0.9));
    let agent = Agent::new(mock, jev, Arc::new(ExternalLlm));
    let options =
        RunOptions { limits: Some(Limits { max_steps: Some(2), ..Limits::default() }), ..RunOptions::default() };

    let (mut session, _) = AgentSession::open(agent, "sess-budget".into(), "Read the price.", options).await.unwrap();

    // Step 1: goto with embedded credentials must redact the password from `ran` and withhold screenshots.
    let acted =
        session.act(vec![SessionAction::Goto { url: "https://alice:hunter2@shop.test/items".into() }]).await.unwrap();
    assert!(!serde_json::to_string(&acted).unwrap().contains("hunter2"), "credentials leaked in act result: {acted:?}");
    assert_eq!(acted.ran.len(), 1);

    // Step 2: refused done counts toward `max_steps` and ends the session with `budget_exceeded`.
    let refused = session
        .done(
            vec![SessionClaim {
                text: "Wrong price.".into(),
                quotes: vec!["not on page".into()],
                pages: vec![],
                tally: None,
                within: None,
            }],
            false,
            None,
            vec![],
        )
        .await
        .unwrap();
    assert!(!refused.accepted);
    let result = refused.result.expect("hitting max_steps on refused done must finalize session");
    assert_eq!(result.status, Status::BudgetExceeded);
    assert!(session.terminal_result().is_some());
}

#[tokio::test]
async fn external_session_runs_consecutive_reads_before_stopping_at_following_action() {
    let page = obs(
        "https://shop.test/items",
        "doc1",
        "Line one of the catalog.\nLine two of the catalog.",
        vec![Control::new("main:1", "button", "Buy", [Operation::Click])],
    );
    let mock = Arc::new(MockPage::new(vec![page]));
    let jev = Arc::new(ScriptedDecision::new(0.0));
    let agent = Agent::new(mock.clone(), jev, Arc::new(ExternalLlm));

    let (mut session, _) =
        AgentSession::open(agent, "sess-reads".into(), "Read the catalog.", RunOptions::default()).await.unwrap();

    let acted = session
        .act(vec![
            SessionAction::ReadText { from: 0, page: None, lines: 10, find: None },
            SessionAction::ReadText { from: 0, page: None, lines: 10, find: None },
            SessionAction::Click { id: "1".into() },
        ])
        .await
        .unwrap();
    assert_eq!(acted.ran.len(), 2, "both leading reads must run before stopping at Click: {acted:?}");
    assert_eq!(acted.ran[0].outcome, SessionActionOutcome::Read);
    assert_eq!(acted.ran[1].outcome, SessionActionOutcome::Read);
    assert_eq!(acted.stop_reason, SessionStopReason::Refused);
    assert_eq!(acted.stopped_at, Some(2));
    assert!(mock.actions.lock().unwrap().is_empty(), "Click behind reads must not run");
}

/// Files that land between an external driver's calls are told on the next page it is given, each once, whether
/// that call was an action or a done.
#[tokio::test]
async fn external_session_is_told_of_each_saved_file_once() {
    let page =
        obs("https://edit.test/", "doc1", "Editor", vec![Control::new("main:1", "button", "Zoom", [Operation::Click])]);
    let mock = Arc::new(MockPage::new(vec![page]));
    let jev = Arc::new(ScriptedDecision::new(0.0).with("reports", 0.9));
    let agent = Agent::new(mock.clone(), jev, Arc::new(ExternalLlm));
    let (mut session, _) =
        AgentSession::open(agent, "sess-files".into(), "Export the image.", RunOptions::default()).await.unwrap();
    let saved = |name: &str, outcome| Download { name: name.into(), outcome, unread: None };
    let told = |notices: &[String]| -> Vec<String> {
        notices.iter().filter(|notice| notice.starts_with("Note: the run ")).cloned().collect()
    };

    mock.downloads
        .lock()
        .unwrap()
        .extend([saved("export.png", Saved::Kept), saved("big.mov", Saved::Refused("The file is 2.0 GiB".into()))]);
    let refused = session.done(vec![], false, None, vec![]).await.unwrap();
    assert!(!refused.accepted, "a done written before the files were told is held");
    assert_eq!(
        told(&refused.page.unwrap().notices),
        [
            "Note: the run saved a file to its downloads: 'export.png'",
            "Note: the run did not keep a file the page offered, and nothing was saved: 'big.mov'. The file is 2.0 GiB",
        ]
    );

    let acted = session.act(vec![SessionAction::Click { id: "1".into() }]).await.unwrap();
    assert!(told(&acted.page.notices).is_empty(), "{:?}", acted.page.notices);

    mock.downloads.lock().unwrap().push(saved("second.png", Saved::Kept));
    let acted = session.act(vec![SessionAction::Click { id: "1".into() }]).await.unwrap();
    assert_eq!(told(&acted.page.notices), ["Note: the run saved a file to its downloads: 'second.png'"]);
}

/// A link the browser shows in the tab saves nothing, and only a saved file was ever told: the driver took the address
/// it reached for a download and named the file (#1900).
#[tokio::test]
async fn a_driver_is_told_when_its_actions_saved_no_file() {
    const NONE: &str = "These actions have saved no file to the run's downloads so far.";
    const COMING: &str =
        "These actions have saved no file to the run's downloads yet, and one may still be downloading.";
    let mock = editor();
    let mut session = open_on(&mock, RunOptions::default()).await;
    let click = || vec![SessionAction::Click { id: "1".into() }];
    let said = |notices: &[String], line: &str| {
        let results = notices.iter().find(|notice| notice.starts_with("What your last actions did:"));
        results.expect("the click is reported").ends_with(line)
    };
    let told = |notices: &[String]| said(notices, NONE);

    assert!(told(&session.act(click()).await.unwrap().page.notices));

    mock.downloads.lock().unwrap().push(saved("export.png"));
    assert!(!told(&session.act(click()).await.unwrap().page.notices), "this click saved one");

    assert!(told(&session.act(click()).await.unwrap().page.notices), "an earlier file is not this click's");

    mock.under_way.store(true, Ordering::SeqCst);
    let notices = session.act(click()).await.unwrap().page.notices;
    assert!(said(&notices, COMING) && !told(&notices), "{notices:?}");
}

/// The page is captured between the two notices, and a file that settled meanwhile was told as saved beside a line that
/// none was.
#[tokio::test]
async fn a_file_that_settles_while_the_page_is_captured_is_told_on_the_next_page() {
    let mock = editor();
    let mut session = open_on(&mock, RunOptions::default()).await;
    let click = || vec![SessionAction::Click { id: "1".into() }];
    let none = |notices: &[String]| notices.iter().any(|notice| notice.contains("have saved no file"));
    let kept = |notices: &[String]| notices.iter().any(|notice| notice.contains("saved a file to its downloads"));
    mock.saves_on_capture.store(true, Ordering::SeqCst);
    let first = session.act(click()).await.unwrap().page.notices;
    assert!(none(&first) != kept(&first), "{first:?}");
    let second = session.act(click()).await.unwrap().page.notices;
    assert!(kept(&first) || kept(&second), "{second:?}");
}

#[tokio::test]
async fn a_file_an_earlier_run_saved_does_not_count_as_one_of_this_runs() {
    let mock = editor();
    let agent = Agent::new(mock.clone(), Arc::new(ScriptedDecision::new(0.0)), Arc::new(ExternalLlm));
    mock.downloads.lock().unwrap().push(saved("earlier.png"));
    let (mut session, _) =
        AgentSession::open(agent, "sess-none".into(), "Say what the editor shows.", RunOptions::default())
            .await
            .unwrap();
    let acted = session.act(vec![SessionAction::Click { id: "1".into() }]).await.unwrap();
    assert!(
        acted.page.notices.iter().any(|notice| notice.contains("These actions have saved no file")),
        "{:?}",
        acted.page.notices
    );
}

fn saved(name: &str) -> Download {
    Download { name: name.into(), outcome: Saved::Kept, unread: None }
}

/// The page an external driver reads "Draft saved." on, with one button.
fn editor() -> Arc<MockPage> {
    let button = Control::new("main:1", "button", "Zoom", [Operation::Click]);
    Arc::new(MockPage::new(vec![obs("https://edit.test/", "doc1", "Draft saved.", vec![button])]))
}

async fn open_on(mock: &Arc<MockPage>, options: RunOptions) -> AgentSession {
    let jev = Arc::new(ScriptedDecision::new(0.0).with("reports", 0.9));
    let agent = Agent::new(mock.clone(), jev, Arc::new(ExternalLlm));
    AgentSession::open(agent, "sess-saves".into(), "Say what the editor shows.", options).await.unwrap().0
}

async fn done(session: &mut AgentSession) -> (bool, Vec<String>) {
    let claim = SessionClaim {
        text: "The editor shows that the draft is saved.".into(),
        quotes: vec!["Draft saved.".into()],
        pages: vec![],
        tally: None,
        within: None,
    };
    let reply = session.done(vec![claim], false, None, vec![]).await.unwrap();
    let notices = reply.page.map(|page| page.notices).unwrap_or_default();
    (reply.accepted, notices.into_iter().filter(|notice| notice.starts_with("Note: the run ")).collect())
}

/// `until` is asked after every other wait of a done, so a file pushed there is one that lands during them.
fn saving_on_until(mock: &Arc<MockPage>, times: usize) -> RunOptions {
    let (mock, left) = (mock.clone(), Arc::new(Mutex::new(times)));
    RunOptions {
        until: Some(Arc::new(move |_| {
            let mut left = left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                mock.downloads.lock().unwrap().push(saved("export.png"));
            }
            Box::pin(async { true })
        })),
        ..RunOptions::default()
    }
}

#[tokio::test]
async fn external_session_holds_a_done_for_a_file_that_lands_while_it_is_checked() {
    let mock = editor();
    let mut session = open_on(&mock, saving_on_until(&mock, 1)).await;
    let (accepted, told) = done(&mut session).await;
    assert!(!accepted);
    assert_eq!(told, ["Note: the run saved a file to its downloads: 'export.png'"]);
    assert!(done(&mut session).await.0);
}

#[tokio::test]
async fn external_session_is_not_held_open_by_a_page_that_keeps_saving() {
    let mock = editor();
    let mut session = open_on(&mock, saving_on_until(&mock, usize::MAX)).await;
    assert!(!done(&mut session).await.0);
    assert!(done(&mut session).await.0, "no step was taken since the last hold");
}

#[tokio::test]
async fn external_session_holds_a_done_again_after_another_step() {
    let mock = editor();
    let mut session = open_on(&mock, saving_on_until(&mock, usize::MAX)).await;
    assert!(!done(&mut session).await.0);
    session.act(vec![SessionAction::Click { id: "1".into() }]).await.unwrap();
    assert!(!done(&mut session).await.0, "a file from the new step is told before the run ends");
}

/// A page kept from an earlier run still lists that run's files.
#[tokio::test]
async fn external_session_is_not_told_of_an_earlier_runs_files() {
    let mock = editor();
    mock.downloads.lock().unwrap().push(saved("earlier.png"));
    let agent = Agent::new(mock.clone(), Arc::new(ScriptedDecision::new(0.0)), Arc::new(ExternalLlm));
    let (_, opened) =
        AgentSession::open(agent, "sess-again".into(), "Say what the editor shows.", RunOptions::default())
            .await
            .unwrap();
    assert!(!opened.page.notices.iter().any(|notice| notice.contains("earlier.png")), "{:?}", opened.page.notices);
}
