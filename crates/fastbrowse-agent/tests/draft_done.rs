//! A done that rests on text the run typed, still in the field it was typed into, does not show the site took it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, RunOptions};
use fastbrowse_agent::scripted::{ScriptedJev, ScriptedLLM};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::decision::{Answer, DecisionClient, DecisionError, DecisionProfile, Evaluation, Question};
use fastbrowse_core::llm::{Generation, LLMClient, LLMError, Message, ResponseSchema};
use fastbrowse_core::models::{
    Artifact, Authorization, CostBasis, CostComponent, CostLine, Held, LLMPurpose, Limits, Operation, RunResult,
    SourceControl, Status, StepOutcome,
};
use fastbrowse_core::output_schema::output_model;
use fastbrowse_core::page::{ActResult, Action, Capture, FillReceiver, Observation, Page, PageResult};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

const OLD: &str = "Ship on Monday.";
const NEW: &str = "Ship on Friday.\n\nBring snacks.";
/// What the editor holds of [`NEW`]: it draws each paragraph with a margin, so its text is not the characters typed.
const HELD: &str = "Ship on Friday.\n\n\nBring snacks.";

const NOTE: &str = "Ask Sam about parking.";

/// A posted message open in an inline editor, whose draft shows beside a Save that the site refuses unless `saves`.
#[derive(Default)]
struct EditPage {
    saves: bool,
    /// The fill reports it failed, though the text it typed is in the editor.
    fill_fails: bool,
    /// The new words also stand on the page, as a proposal, until the editor holds them.
    proposed: bool,
    /// A Notes field stands beside the message, in the page for the whole run.
    notes: bool,
    noted: AtomicBool,
    reopened: AtomicBool,
    drafted: AtomicBool,
    saved: AtomicBool,
    /// How many documents the page has been: each load is a new one, with the editor closed.
    loads: Mutex<usize>,
}

impl EditPage {
    fn editing(&self) -> bool {
        (!self.saved.load(Ordering::SeqCst) || self.reopened.load(Ordering::SeqCst)) && *self.loads.lock().unwrap() < 2
    }

    fn document(&self) -> String {
        format!("doc-{}", self.loads.lock().unwrap())
    }

    /// The page's paragraphs, each with the field it is in.
    fn paragraphs(&self) -> Vec<(&'static str, Option<&'static str>)> {
        let message =
            if self.editing() { self.drafted.load(Ordering::SeqCst) } else { self.saved.load(Ordering::SeqCst) };
        let message = if message { NEW } else { OLD };
        let editor = self.editing().then_some("Message");
        let shown = message.split("\n\n").map(|line| (line, editor));
        let proposed = self.proposed && !self.drafted.load(Ordering::SeqCst);
        let proposal = proposed.then_some(NEW).into_iter().flat_map(|text| text.split("\n\n"));
        let noted = self.noted.load(Ordering::SeqCst).then_some((NOTE, Some("Notes")));
        let channel = std::iter::once(("Team channel", None));
        channel.chain(proposal.map(|line| (line, None))).chain(shown).chain(noted).collect()
    }
}

impl Page for EditPage {
    fn artifacts(&self) -> Vec<Artifact> {
        Vec::new()
    }
    fn observe(&self) -> BoxFuture<'_, PageResult<Observation>> {
        let value = if self.drafted.load(Ordering::SeqCst) { HELD } else { OLD };
        let control = |id: &str, role: &str, label: &str, operation: &str| {
            json!({"id": id, "frame_id": null, "frame_origin": "https://example.test", "sensitive": false,
                   "offscreen": false, "role": role, "label": label, "operations": [operation]})
        };
        let mut controls = Vec::new();
        if self.editing() {
            let mut editor = control("main:7", "textbox", "Message", "fill");
            editor["value"] = json!(value);
            editor["form_id"] = json!("message");
            let mut save = control("main:8", "button", "Save", "click");
            save["form_id"] = json!("message");
            save["submit_semantics"] = json!("{}");
            controls = vec![editor, save];
        } else if self.saved.load(Ordering::SeqCst) {
            controls = vec![control("main:9", "button", "Edit", "click")];
        }
        if self.notes {
            let mut notes = control("main:6", "textbox", "Notes", "fill");
            notes["value"] = json!(if self.noted.load(Ordering::SeqCst) { NOTE } else { "" });
            controls.push(notes);
        }
        let text: Vec<&str> = self.paragraphs().into_iter().map(|(text, _)| text).collect();
        let key = format!("{}-{}", self.document(), text.join("|"));
        let document = self.document();
        Box::pin(async move {
            Ok(serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Team channel", "page_key": key, "document_key": document,
                "captured_at": "2026-11-18T00:00:00Z", "viewport_text": text.join("\n"), "tabs": [],
                "controls": controls
            }))
            .unwrap())
        })
    }
    fn document_changed<'a>(&'a self, seen: &'a Observation) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(seen.document_key != self.document()) })
    }
    fn navigate<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> BoxFuture<'a, PageResult<()>> {
        *self.loads.lock().unwrap() += 1;
        Box::pin(async { Ok(()) })
    }
    fn capture(&self) -> BoxFuture<'_, PageResult<Capture>> {
        let (mut text, mut blocks, mut contexts) = (String::new(), Vec::new(), Vec::new());
        let held = if self.drafted.load(Ordering::SeqCst) { HELD } else { OLD };
        for (at, (paragraph, field)) in self.paragraphs().into_iter().enumerate() {
            if at > 0 {
                text.push_str("\n\n");
            }
            let start = text.len();
            text.push_str(paragraph);
            blocks.push(json!({"source_id": format!("p{at}"), "frame_id": null, "kind": "paragraph", "start": start,
                               "end": text.len()}));
            contexts.push(field.map(|label| SourceControl {
                role: "textbox".into(),
                label: label.into(),
                context: None,
                document: Some(self.document()),
                held: vec![match label {
                    "Notes" => Held { element: "main:6".into(), value: NOTE.into() },
                    _ => Held { element: "main:7".into(), value: held.into() },
                }],
            }));
        }
        Box::pin(async move {
            let mut capture: Capture = serde_json::from_value(json!({
                "url": "https://example.test/", "title": "Team channel", "captured_at": "2026-11-18T00:00:00Z",
                "sha256": fastbrowse_core::py::sha256_hex(text.as_bytes()), "text": text, "blocks": blocks
            }))
            .unwrap();
            for (block, context) in capture.blocks.iter_mut().zip(contexts) {
                block.control_context = context;
            }
            Ok(capture)
        })
    }
    fn act<'a>(&'a self, action: &'a Action, _: &'a Observation) -> BoxFuture<'a, PageResult<ActResult>> {
        let fill = action.operation == Operation::Fill;
        let failed = fill && self.fill_fails;
        let noting = action.target_id.as_deref() == Some("main:6");
        match action.target_id.as_deref() {
            Some("main:6") => self.noted.store(true, Ordering::SeqCst),
            Some("main:9") => self.reopened.store(true, Ordering::SeqCst),
            _ if fill => self.drafted.store(true, Ordering::SeqCst),
            _ => self.saved.store(self.saves, Ordering::SeqCst),
        }
        let landed = fill.then(|| FillReceiver {
            element: if noting { "main:6" } else { "main:7" }.into(),
            document: self.document(),
            value: Some(if noting { NOTE } else { HELD }.into()),
        });
        Box::pin(async move {
            Ok(ActResult {
                outcome: if failed { StepOutcome::Failed } else { StepOutcome::Executed },
                failure: None,
                page_changed: fill || self.saves,
                detail: None,
                moved: false,
                landed,
                no_click: false,
            })
        })
    }
    fn redrawn<'a>(&'a self, _: &'a Observation, _: f64, _: Option<&'a str>) -> BoxFuture<'a, PageResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn screenshot(&self) -> BoxFuture<'_, PageResult<Vec<u8>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn withhold_frames(&self, _: bool) {}
    fn address(&self) -> BoxFuture<'_, PageResult<String>> {
        Box::pin(async { Ok("https://example.test/".into()) })
    }
    fn response_status(&self) -> BoxFuture<'_, PageResult<Option<i64>>> {
        Box::pin(async { Ok(Some(200)) })
    }
    fn lifecycle_mark(&self) -> u64 {
        0
    }
    fn wait_for_lifecycle(&self, _: u64, _: f64) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

/// Answers each action turn from a script, keeping the last message each was sent.
struct Driver(Mutex<VecDeque<Value>>, Mutex<Vec<String>>);

impl LLMClient for Driver {
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        if purpose != LLMPurpose::Action {
            return ScriptedLLM.generate_value(purpose, messages, schema, ledger);
        }
        self.1.lock().unwrap().push(messages.last().unwrap().content.to_string());
        let turn = self.0.lock().unwrap().pop_front().expect("a scripted turn");
        Box::pin(async move {
            let data = schema.validate_json(&turn.to_string()).map_err(LLMError::schema)?;
            Ok(Generation { data, cost: CostLine::new(CostComponent::Llm, CostBasis::Metered, Some(0.0)) })
        })
    }
}

/// The scripted Jev, which reads the task as asking for what was typed to be saved when `delivers`, and as something to
/// carry out rather than report when `carries_out`.
struct Reads {
    scripted: ScriptedJev,
    delivers: bool,
    carries_out: bool,
    /// The one field whose text `delivers` is about; None for every field.
    field: Option<&'static str>,
    /// What each question was asked about.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Default for Reads {
    fn default() -> Self {
        let scripted = ScriptedJev::new(Vec::new());
        Reads { scripted, delivers: false, carries_out: false, field: None, asked: Arc::default() }
    }
}

impl DecisionClient for Reads {
    fn profile(&self) -> DecisionProfile {
        self.scripted.profile()
    }
    fn evaluate<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a indexmap::IndexMap<String, Question>,
    ) -> BoxFuture<'a, Result<Evaluation, DecisionError>> {
        Box::pin(async move {
            let mut evaluation = self.scripted.evaluate(state, questions).await?;
            for (key, question) in questions {
                self.asked.lock().unwrap().push(serde_json::to_string(question).unwrap());
                let (Question::Choice(question), Some(Answer::Choice(answer))) =
                    (question, evaluation.answers.get_mut(key))
                else {
                    continue;
                };
                if question.criteria.contains_key("no") {
                    answer.choice = "no".into();
                } else if question.criteria.contains_key("delivered") {
                    let about = self
                        .field
                        .is_none_or(|field| serde_json::to_string(&question.instructions).unwrap().contains(field));
                    answer.choice = if self.delivers && about { "delivered" } else { "typed" }.into();
                } else if question.criteria.contains_key("carried_out") && self.carries_out {
                    answer.choice = "carried_out".into();
                }
            }
            Ok(evaluation)
        })
    }
}

fn turn(action: Value) -> Value {
    json!({"next": "", "actions": [action]})
}

fn edit() -> Value {
    turn(json!({"tool": "type", "id": "1", "text": NEW}))
}

fn save() -> Value {
    turn(json!({"tool": "click", "id": "2"}))
}

/// A done that quotes the new message, wherever the page shows it.
fn done() -> Value {
    turn(json!({"tool": "done", "answer": [
        {"text": "The message says to ship on Friday.", "quotes": ["Ship on Friday."]},
        {"text": "It asks for snacks.", "quotes": ["Bring snacks."]}
    ]}))
}

fn give_up() -> Value {
    turn(json!({"tool": "give_up", "status": "site_failed", "reason": "the save was refused"}))
}

/// The run's result and what the driver was told on each turn.
async fn run(page: EditPage, delivers: bool, turns: Vec<Value>) -> (RunResult, Vec<String>) {
    run_for(page, delivers, turns, None).await
}

/// [`run`], for a caller that asks for a record.
async fn run_for(page: EditPage, delivers: bool, turns: Vec<Value>, schema: Option<Value>) -> (RunResult, Vec<String>) {
    let reads = Reads { delivers, ..Default::default() };
    run_reading(page, reads, turns, schema).await
}

/// [`run_for`], with the Jev that reads the task.
async fn run_reading(
    page: EditPage,
    reads: Reads,
    turns: Vec<Value>,
    schema: Option<Value>,
) -> (RunResult, Vec<String>) {
    let driver = Arc::new(Driver(Mutex::new(turns.into_iter().collect()), Mutex::default()));
    let result = Agent::new(Arc::new(page), Arc::new(reads), driver.clone())
        .run(
            "Edit the message.",
            RunOptions {
                start: Some("https://example.test/".into()),
                authorization: Some(Authorization { irreversible_actions: true }),
                limits: Some(Limits { max_steps: Some(10), ..Default::default() }),
                output_schema: schema.map(|schema| Arc::new(output_model(&schema).unwrap())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let told = driver.1.lock().unwrap().clone();
    (result, told)
}

const REFUSED: &str = "done was refused: it rests on text this run typed";

/// A done that quotes nothing and states no data.
fn uncited() -> Value {
    turn(json!({"tool": "done", "answer": []}))
}

/// A run whose fill was reported failed and whose save the site refused ended complete, citing the replacement text in
/// the still open editor, while the posted message kept its old words (#1840).
#[tokio::test]
async fn test_a_draft_the_site_refused_to_save_does_not_complete_an_edit() {
    for fill_fails in [true, false] {
        let page = EditPage { fill_fails, ..Default::default() };
        let (result, told) = run(page, true, vec![edit(), save(), done(), give_up()]).await;
        assert_ne!(result.status, Status::Complete, "{result:?}");
        assert!(told.last().unwrap().contains(REFUSED), "{told:?}");
    }
}

/// The same words quoted where the site published them are evidence, whether the editor closed on them or the page was
/// opened again.
#[tokio::test]
async fn test_a_saved_edit_completes_on_the_published_text() {
    let page = EditPage { saves: true, fill_fails: true, ..Default::default() };
    let (result, told) = run(page, true, vec![edit(), save(), done()]).await;
    assert_eq!(result.status, Status::Complete, "{told:?}");
}

/// A task that leaves saving to the person is done with the draft in the field.
#[tokio::test]
async fn test_a_draft_completes_a_task_that_asks_only_for_it_to_be_filled_in() {
    let reads = Reads::default();
    let asked = reads.asked.clone();
    let (result, told) = run_reading(EditPage::default(), reads, vec![edit(), done()], None).await;
    // The draft rests on more than one of the done's checks, and its field is put to Jev once.
    let delivery = asked.lock().unwrap().iter().filter(|question| question.contains("\"delivered\"")).count();
    assert_eq!(delivery, 1);
    assert_eq!(result.status, Status::Complete, "{told:?}");
}

/// A done that quotes nothing says no more than a draft does, so it is refused while nothing has sent what was typed.
#[tokio::test]
async fn test_an_uncited_done_does_not_complete_an_unsent_edit() {
    let page = EditPage { fill_fails: true, ..Default::default() };
    let (result, told) = run(page, true, vec![edit(), uncited(), give_up()]).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains("done was refused: No action has sent what was typed"), "{told:?}");
}

/// A click after the typing sends nothing the site refuses: the field still holds what was typed.
#[tokio::test]
async fn test_an_uncited_done_does_not_complete_a_refused_save() {
    let (result, told) = run(EditPage::default(), true, vec![edit(), save(), uncited(), give_up()]).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains("done was refused: a field still holds text this run typed"), "{told:?}");
}

/// A record that states nothing is no more evidence than none.
#[tokio::test]
async fn test_an_empty_record_does_not_complete_an_unsent_edit() {
    let empty = turn(json!({"tool": "done", "answer": [], "numbered": false, "data": {"receipt": null}, "cites": []}));
    let schema = json!({"type": "object", "properties": {"receipt": {"type": ["string", "null"]}}});
    let (result, told) = run_for(EditPage::default(), true, vec![edit(), empty, give_up()], Some(schema)).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains("done was refused: No action has sent what was typed"), "{told:?}");
}

/// Page text quoted beside the draft does not carry the claim that quotes only the draft.
#[tokio::test]
async fn test_a_claim_resting_on_the_draft_is_refused_beside_one_quoting_the_page() {
    let beside = turn(json!({"tool": "done", "answer": [
        {"text": "This is the team channel.", "quotes": ["Team channel"]},
        {"text": "The message says to ship on Friday.", "quotes": ["Ship on Friday."]}
    ]}));
    let (result, told) = run(EditPage::default(), true, vec![edit(), save(), beside, give_up()]).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains(REFUSED), "{told:?}");
}

/// Each cited field of a record is its own statement: one quoting only the draft is not carried by another's page text.
#[tokio::test]
async fn test_a_cited_field_resting_on_the_draft_is_refused_beside_one_quoting_the_page() {
    let record = turn(json!({"tool": "done", "answer": [], "numbered": false,
        "data": {"channel": "Team channel", "message": "Ship on Friday."},
        "cites": [{"field": "channel", "quotes": ["Team channel"]},
                  {"field": "message", "quotes": ["Ship on Friday."]}]}));
    let schema =
        json!({"type": "object", "properties": {"channel": {"type": "string"}, "message": {"type": "string"}}});
    let (result, told) =
        run_for(EditPage::default(), true, vec![edit(), save(), record, give_up()], Some(schema)).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains(REFUSED), "{told:?}");
}

/// A done refused because nothing was carried out drops what it read, not the record of what a failed fill left.
#[tokio::test]
async fn test_a_refused_done_does_not_forget_the_text_a_failed_fill_left() {
    let page = EditPage { fill_fails: true, ..Default::default() };
    let reads = Reads { delivers: true, carries_out: true, ..Default::default() };
    let (result, told) = run_reading(page, reads, vec![edit(), done(), save(), done(), give_up()], None).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains(REFUSED), "{told:?}");
}

/// An editor opened again on the saved message holds the words the run typed, after the page had shown them published.
/// They were read off the newest page alone, so a done was refused over a save the site had taken.
#[tokio::test]
async fn test_a_saved_edit_completes_with_the_editor_open_again() {
    let page = EditPage { saves: true, ..Default::default() };
    let reopen = turn(json!({"tool": "click", "id": "3"}));
    let (result, told) = run(page, true, vec![edit(), save(), reopen, done()]).await;
    assert_eq!(result.status, Status::Complete, "{told:?}");
}

/// The same words on a page from before they were typed show nothing about whether the site took them.
#[tokio::test]
async fn test_words_shown_before_they_were_typed_do_not_complete_an_edit() {
    let page = EditPage { proposed: true, ..Default::default() };
    let (result, told) = run(page, true, vec![edit(), save(), done(), give_up()]).await;
    assert_ne!(result.status, Status::Complete, "{result:?}");
    assert!(told.last().unwrap().contains(REFUSED), "{told:?}");
}

/// A message saved and a note left in its field, each quoted: only the field whose text the task wants the site to take
/// holds a done back. Jev was asked about the whole task, so the note was refused over the message's save.
#[tokio::test]
async fn test_a_draft_the_task_leaves_alone_does_not_hold_back_a_saved_edit() {
    let note = turn(json!({"tool": "type", "id": "3", "text": NOTE}));
    let both = turn(json!({"tool": "done", "answer": [
        {"text": "The message says to ship on Friday.", "quotes": ["Ship on Friday."]},
        {"text": "The note asks about parking.", "quotes": [NOTE]}
    ]}));
    for (field, completes) in [("Message", true), ("Notes", false)] {
        let page = EditPage { saves: true, notes: true, ..Default::default() };
        let reads = Reads { delivers: true, field: Some(field), ..Default::default() };
        let turns = vec![note.clone(), edit(), save(), both.clone(), give_up()];
        let (result, told) = run_reading(page, reads, turns, None).await;
        assert_eq!(result.status == Status::Complete, completes, "{field}: {told:?}");
        if !completes {
            let last = told.last().unwrap();
            assert!(last.contains(REFUSED) && last.contains("Notes"), "{told:?}");
        }
    }
}

/// The save sends the text a failed fill left in its form, so the question that authorizes it states that text: it was
/// authorized without the words it would publish (#1856).
#[tokio::test]
async fn test_a_save_is_judged_with_the_text_a_failed_fill_left() {
    for fill_fails in [true, false] {
        let page = EditPage { saves: true, fill_fails, ..Default::default() };
        let reads = Reads { delivers: true, ..Default::default() };
        let asked = reads.asked.clone();
        run_reading(page, reads, vec![edit(), save(), done()], None).await;
        let asked = asked.lock().unwrap();
        let gate = asked.iter().find(|question| question.contains("the run replaced")).expect("a question on the save");
        assert!(gate.contains(OLD) && gate.contains("Bring snacks."), "{gate}");
    }
}
