//! The loop and its step: observe, judge what the last action did, decide, gate and act.

use std::future::Future;
use std::time::Instant;

use fastbrowse_core::decision::{EVEN_ODDS, jev_takes_png};
use fastbrowse_core::effects::{Drawing, Effect, SETTING_ROLES, Setting, drew, effect, rebuilt, state_key};
use fastbrowse_core::llm::Text;
use fastbrowse_core::models::{
    Decider, Event, Image, ImagesHeldEvent, ImagesHeldReason, Operation, Refuser, StepChoice, StepEvent, StepFailure,
    StepOutcome, StepResult,
};
use fastbrowse_core::page::{ActResult, Action, BrowserError, Capture, Control, Observation};
use fastbrowse_core::py::dump::Dump;
use fastbrowse_core::py::text;
use fastbrowse_core::safety::{control_action, may_be_irreversible};
use serde_json::{Map, Value, json};

use super::covered::{Covered, uncover};
use super::finishing::UNREPORTED;
use super::helpers::{decision_label, describe};
use super::state::{DrawnFrom, FailureCause, Flow, Held, RefusedStep, RunState, SiteFailure, Step, Unsure, read_key};

use super::{Agent, REDRAW_WATCH_SECONDS, browsing_deadline};
use crate::policy::{Commit, Decision, FieldChange, Form, HistoryEntry, Submitted};
use fastbrowse_core::output_schema::OutputModel;

/// The key of the prohibition question in the task-judgment request and in the gate's own.
pub(super) const PROHIBITS: &str = "prohibits";

pub(super) struct TaskJudgments {
    pub dates: Vec<crate::dates::DateReference>,
    /// Whether the task forbids some action, when the batch answered it.
    pub prohibits: Option<bool>,
    pub output: Option<Box<indexmap::IndexMap<String, fastbrowse_core::decision::Answer>>>,
}

/// What `unless_redrawn` came back with.
pub(super) enum Watched<T> {
    Done(T),
    /// The page redrew under the work, which was dropped.
    Redrawn,
}

impl Agent {
    pub(super) async fn run_loop(
        &self,
        state: &mut RunState,
        output_schema: Option<&OutputModel>,
        until: Option<&fastbrowse_core::models::UntilCheck>,
    ) -> Step<fastbrowse_core::models::RunResult> {
        state.chat.record = output_schema.cloned();
        self.chat_loop(state, output_schema, until).await
    }

    /// What this step showed the run, in the trace, so a run can be checked against the pages it saw.
    pub(super) fn record_page(&self, state: &RunState, observation: &Observation) {
        self.event("page", || {
            let controls: Vec<Value> = observation
                .controls
                .iter()
                .map(|control| json!({"label": control.label, "value": control.value}))
                .collect();
            Map::from_iter([
                ("step".into(), state.steps.len().into()),
                ("url".into(), observation.url.clone().into()),
                ("title".into(), observation.title.clone().into()),
                ("status".into(), observation.response_status.into()),
                ("text".into(), observation.viewport_text.clone().into()),
                ("controls".into(), controls.into()),
            ])
        });
    }

    /// The page text and reads the driver was sent for the page `record_page` traced last, in the trace. The viewport
    /// alone, which that event holds, left out a total the driver had read a screen below it, and a judge of the trace
    /// failed the right answer as one no page showed.
    pub(super) fn record_shown(&self, state: &RunState, text: String) {
        self.event("shown", || {
            Map::from_iter([("step".into(), state.steps.len().into()), ("text".into(), text.into())])
        });
    }

    pub(super) fn redecide(&self, state: &mut RunState, observation: &Observation) {
        self.event("redecide", || Map::from_iter([("url".into(), observation.url.clone().into())]));
        state.redecided = true;
        Self::discard_decision(state);
    }

    /// Nothing was sent: the commit the gate cleared is not one the run has made, and a pictured target or look left
    /// set would be attached to the previous action by the next observation.
    fn discard_decision(state: &mut RunState) {
        state.committing = false;
        state.approved = false;
        state.keeping = false;
        state.pictured = false;
        state.choices.clear();
    }

    /// `work`'s result, or `Redrawn` when the page redrew under it: `target`, or with none any control offered.
    ///
    /// A page can draw after it settles, and nothing says it will: picking a day in Google Flights' date picker blanks
    /// the prices, the page waits about 400ms with no request, spinner or mutation, and then fetches and draws them.
    /// Watching while the driver's action is gated finds the work doomed, and the next decision is made on the settled page.
    /// Only one redraw per action: a control that never stops changing is still acted on.
    ///
    /// Doomed work still runs before `Redrawn` is returned, to finish the requests it already sent and record what they
    /// cost (#1218), but it sends no new one ([`fastbrowse_core::superseding`]). That costs the rest of one request, about half a
    /// second on Online-Mind2Web, and stays inside the run's time limit.
    pub(super) async fn unless_redrawn<T, F>(
        &self,
        redecided: bool,
        work: F,
        observation: &Observation,
        target: Option<&str>,
    ) -> Step<Watched<T>>
    where
        F: Future<Output = Step<T>>,
    {
        if redecided {
            return work.await.map(Watched::Done);
        }
        let raw = self.raw().unwrap_or_else(|| observation.clone());
        let watching = self.page.redrawn(&raw, REDRAW_WATCH_SECONDS, target);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let work = fastbrowse_core::superseding::superseding(flag.clone(), work);
        tokio::pin!(work);
        tokio::pin!(watching);
        tokio::select! {
            biased;
            done = &mut work => done.map(Watched::Done),
            redrawn = &mut watching => match redrawn {
                Ok(true) => {
                    fastbrowse_core::superseding::supersede(&flag);
                    // Its outcome was decided on a page that is gone, so it is discarded, an error included; the next
                    // decision meets any limit it reached.
                    let _ = work.await;
                    Ok(Watched::Redrawn)
                }
                Ok(false) => work.await.map(Watched::Done),
                Err(error) => Err(error.into()),
            },
        }
    }

    /// Independent task judgments share startup's request. Date extraction runs only when Jev finds a date;
    /// output judgments are kept for their existing point of use, so list walking does not start sooner.
    pub(super) async fn task_judgments(
        &self,
        given: &str,
        raw: &str,
        ledger: &fastbrowse_core::telemetry::Ledger,
    ) -> Step<TaskJudgments> {
        use fastbrowse_core::decision::{Answer, DecisionError, Question};
        fastbrowse_core::decision::reserve(
            ledger,
            self.jev.as_ref(),
            fastbrowse_core::models::JevPurpose::Action,
            0.0,
            1,
        )?;
        // These judgments all read the task alone. Sending them separately reread the same task on every run.
        let mut questions = self.output_questions();
        questions.insert("dates".to_string(), Question::Noul(crate::dates::dates_question()));
        // The authorization gate needs this before its first action, and it reads the task alone, so it rides this
        // request while the start page opens instead of costing the first action a call of its own. The gate judges the
        // task as written, inputs left out, while this request's task has them written in: a message body used as an
        // input could read as a prohibition. Only a task with no inputs is asked here; any other is asked by the gate.
        if given == raw {
            questions.insert(PROHIBITS.to_string(), Question::Noul(fastbrowse_core::safety::prohibits_question()));
        }
        let state = json!({"task": given});
        let asked = self.jev.evaluate(&state, &questions);
        // As with the consent question, a task whose dates could not be asked about runs on with today's date alone:
        // the step that needs Jev next meets the same failure and handles it. Only the budget stops the run here.
        let failed = |error: String, prohibits, output| {
            self.event("task_dates_failed", || Map::from_iter([("error".into(), error.into())]));
            Ok(TaskJudgments { dates: Vec::new(), prohibits, output })
        };
        let mut batched = true;
        let evaluation =
            match fastbrowse_clients::validation::jev_purpose(fastbrowse_core::models::JevPurpose::Action, asked).await
            {
                Ok(evaluation) => evaluation,
                Err(DecisionError::Budget(budget)) => return Err(budget.into()),
                Err(DecisionError::InputTooLarge(_)) => {
                    // A provider's input limit can admit the date question on its own while refusing the batch.
                    // Keep its old request available; the output questions are asked at their point of use.
                    batched = false;
                    questions.retain(|key, _| key == "dates");
                    fastbrowse_core::decision::reserve(
                        ledger,
                        self.jev.as_ref(),
                        fastbrowse_core::models::JevPurpose::Action,
                        0.0,
                        1,
                    )?;
                    let asked = self.jev.evaluate(&state, &questions);
                    match fastbrowse_clients::validation::jev_purpose(
                        fastbrowse_core::models::JevPurpose::Action,
                        asked,
                    )
                    .await
                    {
                        Ok(evaluation) => evaluation,
                        Err(DecisionError::Budget(budget)) => return Err(budget.into()),
                        Err(error) => return failed(error.to_string(), None, None),
                    }
                }
                Err(error) => return failed(error.to_string(), None, None),
            };
        ledger.record([evaluation.cost.clone()])?;
        let names_dates =
            matches!(evaluation.answers.get("dates"), Some(Answer::Noul(answer)) if answer.probability > EVEN_ODDS);
        // An unanswered question stays None: the gate asks it again at the first action, as before.
        let prohibits = match evaluation.answers.get(PROHIBITS) {
            Some(Answer::Noul(answer)) => Some(answer.probability > EVEN_ODDS),
            _ => None,
        };
        let output = batched.then(|| Box::new(evaluation.answers));
        if !names_dates {
            return Ok(TaskJudgments { dates: Vec::new(), prohibits, output });
        }
        let extracted = match crate::dates::task_dates(&*self.llm, given, Some(ledger)).await {
            Ok(extracted) => extracted,
            Err(crate::error::AgentError::Budget(budget)) => return Err(budget.into()),
            Err(error) => return failed(error.to_string(), prohibits, output),
        };
        ledger.record([extracted.cost])?;
        let references = extracted.data.dates;
        self.event("task_dates", || Map::from_iter([("dates".into(), json!(references))]));
        Ok(TaskJudgments { dates: references, prohibits, output })
    }

    /// The decision's action, dropped when the page redraws its target while it is built.
    async fn build(
        &self,
        state: &mut RunState,
        observation: &Observation,
        decision: &Decision,
    ) -> Step<Watched<Action>> {
        let redecided = state.redecided;
        let target = decision.target.as_ref().map(|target| target.id.as_str());
        // Nesting action construction inline with browser dispatch overflowed the native worker stack.
        let building = self.trace.phase("build_action", Box::pin(self.action(state, observation, decision)));
        self.unless_redrawn(redecided, building, observation, target).await
    }

    /// Take one step and record whether it changed the page, which the driver is told.
    pub(super) async fn step(&self, state: &mut RunState, observation: &Observation, decision: &Decision) -> Step {
        let started = Instant::now();
        let facts_before = state.notes.facts().len();
        let label = decision_label(decision);
        let mut typed: Option<String> = None;
        let mut destination = None;
        let mut effect_now: Option<String> = None;
        let mut put_now: Option<(String, Vec<String>)> = None;
        let mut setting = false;
        let mut set: Vec<FieldChange> = Vec::new();
        let frames = self.on_event.is_some() && self.config.step_frames;
        let action = match self.build(state, observation, decision).await? {
            Watched::Done(action) => action,
            Watched::Redrawn => {
                self.redecide(state, observation);
                return Ok(());
            }
        };
        state.redecided = false;
        if state.committing {
            // What this commits can still be redirecting or awaiting a 3-D Secure check when the run ends, and
            // closing the tab would abort it (#748). Handed over here, not when built: a read can discard the built
            // action, and the tab would stay handed over for a commit never sent.
            self.page.hand_over_tab();
        }
        if action.operation == Operation::Fill
            && action.text.as_deref().is_none_or(str::is_empty)
            && require(decision.target.as_ref())?.value.as_deref().is_none_or(str::is_empty)
        {
            // Typing nothing into an empty field does nothing.
            let named = text::repr(&describe(require(decision.target.as_ref())?));
            return Err(Unsure::new(format!("the task gives no text for {named}: leave it empty")).into());
        }
        // Fetching the address just read answers with the same markup, so asking for it again is asking for a
        // browser: a challenge page served as content was fetched twice and then worked around (#1873). The action
        // was built, so the address has passed the navigation gates.
        if action.operation == Operation::Navigate
            && self.page.over_http()
            && self.page.can_browse()
            && action.url.as_ref() == Some(&observation.url)
        {
            return Err(self.page.needs_browser("the model asked to load the page again".into()).into());
        }
        // A click or Enter can replace this page before the step is recorded.
        let frame = if frames { self.frame().await? } else { None };
        if action.secret {
            // Held from the keystrokes on: a page may mirror the value, and only the next reading shows it.
            self.page.withhold_frames(true);
            self.seen().secret_typed = true;
            self.tell_images_held(state, ImagesHeldReason::SecretTyped).await;
        }
        // A drawn control keeps its state in its pixels, which no control or text shows, so its box is pictured before
        // and after the step: told "nothing visible changed" of a canvas switch that turned on, the driver reloaded the
        // page, losing the switch's state, and pressed it again (#1811).
        state.drawn_from = match decision.target.as_ref().filter(|target| target.drawn == Some(true)) {
            Some(target) => {
                // Scrolled into view as the action would, so the picture before shows the box the action uses.
                self.page.reveal(&target.id).await?;
                let picture = self.drawing(&target.id).await?;
                Some(DrawnFrom { page: observation.clone(), id: target.id.clone(), name: describe(target), picture })
            }
            None => None,
        };
        state.drew = None;
        let raw = self.raw().unwrap_or_else(|| observation.clone());
        let acted = {
            let dispatched = async {
                if action.operation == Operation::Wait {
                    // A WAIT lasts until the page changes, which may be later than a few seconds: a status line
                    // rewritten every ten seconds was never seen to move. The driver says how long it will wait, as a
                    // page that never changes held the run to its deadline with the model never told nothing happened.
                    // The run's own deadline bounds it too, and with neither the page ends it after one armed watch.
                    let left = browsing_deadline(&state.ledger, state.compose).map_or(f64::INFINITY, |until| {
                        until.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64()
                    });
                    let seconds = match decision.given {
                        Some(crate::policy::Given::Seconds(asked)) => left.min(asked.max(0.0)),
                        _ => left,
                    };
                    self.page.wait(&action, &raw, seconds).await.map_err(Flow::from)
                } else {
                    self.page.act(&action, &raw).await.map_err(Flow::from)
                }
            };
            self.trace.phase("act", dispatched).await
        };
        let mut result = match acted {
            Ok(result) => result,
            Err(Flow::Browser(BrowserError::PageUnresponsive(_))) if Self::may_reopen(state, decision, &action) => {
                return self.reopen_hung_page(state, observation, decision, started, frame).await;
            }
            Err(error) => return Err(error),
        };
        // A drawn surface's twin is the same surface, which pressed as one element would press its centre.
        if result.outcome == StepOutcome::Stale
            && let Some(target) = &decision.target
            && let Some(retried) = self.act_on_twin(&action, observation, target).await?
        {
            result = retried;
        }
        let executed = result.outcome == StepOutcome::Executed;
        if action.operation == Operation::Navigate
            && result.outcome == StepOutcome::Failed
            && let (Some(url), Some(error)) = (&action.url, &result.detail)
        {
            // The browser retried the address before it gave up, and what it gave is the site failure stated to
            // Jev: it may open the address again, or take another route.
            let since = match &state.site_failure {
                Some(failure) if failure.url == *url => failure.since,
                _ => state.steps.len(),
            };
            let cause = FailureCause::Navigation(self.redact(error));
            // A failed send stands over it, as over any later failure (`note_effect`).
            if !state.site_failure.as_ref().is_some_and(|failure| failure.sent) {
                state.site_failure = Some(SiteFailure { url: url.clone(), cause, since, sent: false });
            }
        }
        if executed && let Some(text) = &action.text {
            typed = Some(if action.secret { "<secret>".to_string() } else { self.mask(text) });
        }
        if executed
            && action.operation == Operation::Drag
            && let Some(id) = &action.destination_id
        {
            // The resulting label or page text may change without naming the control the drag was sent to.
            destination = observation.controls.iter().find(|control| &control.id == id).map(describe);
        }
        let changed = result.page_changed;
        // A read takes in the whole page, so scrolling leaves it as read.
        // Showing another tab leaves the one it left as it was.
        let stayed = matches!(decision.operation, Operation::Scroll | Operation::ScrollUp | Operation::SwitchTab);
        state.changed_page = (executed && changed && !stayed).then(|| read_key(observation));
        state.acted_from = Some(observation.clone());
        // The address a click or navigation asked for, so reading where it landed also reads that address: a
        // site that redirects `/page/2` to `/page/2/` left the asked one unread, and a whole-list answer unverified.
        let asked = match action.operation {
            Operation::Click => decision.target.as_ref().and_then(|target| target.href.as_deref()),
            Operation::Navigate => decision.url.as_deref(),
            _ => None,
        };
        state.followed = asked
            .filter(|_| executed)
            .and_then(|href| url::Url::parse(&observation.url).ok()?.join(href).ok())
            .map(String::from);
        if executed
            && let Some(target) = &decision.target
            && SETTING_ROLES.contains(&target.role.as_str())
        {
            // A menu that closed without the value changing still changes the page, so what the choice set is
            // stated: Google Flights' "One way" was clicked to the step limit while the history said only "changed".
            let landed = match self.observe().await {
                Ok(landed) => landed,
                Err(Flow::Browser(BrowserError::PageUnresponsive(_))) if Self::may_reopen(state, decision, &action) => {
                    return self.reopen_hung_page(state, observation, decision, started, frame).await;
                }
                Err(error) => return Err(error),
            };
            let mut done = effect(observation, &landed, Some(target), false);
            if done.changed {
                uncover(&mut state.covered, observation, &landed, &mut done.summary);
            }
            state.acted_from = None;
            state.settle_change(&landed);
            setting = done.set_something;
            set = done
                .set
                .iter()
                .filter_map(|(id, held)| {
                    let field = landed.controls.iter().find(|c| c.id == *id)?;
                    let left = match held {
                        Setting::Value(Some(value)) => text::repr(value),
                        Setting::Value(None) => "empty".to_string(),
                        Setting::Checked(checked) => (if *checked { "checked" } else { "unchecked" }).to_string(),
                        Setting::Selected(selected) => {
                            (if *selected { "selected" } else { "not selected" }).to_string()
                        }
                    };
                    Some(FieldChange {
                        label: describe(field),
                        value: left,
                        form: Form::of(&landed, field),
                        was_target: observation.document_key == landed.document_key
                            && field.frame_id == target.frame_id
                            && field.id == target.id,
                    })
                })
                .collect();
            // A page that shows a choice only in a label or in text holds it in no field it reports, so the run
            // cannot say which field it set: it says what it clicked.
            let stayed = observation.url == landed.url && observation.document_key == landed.document_key;
            let unreported = set.is_empty() && done.set_something && stayed;
            if unreported {
                set.push(FieldChange {
                    label: describe(target),
                    value: UNREPORTED.to_string(),
                    form: None,
                    was_target: false,
                });
            }
            put_now = (!done.put.is_empty()).then(|| (landed.url.clone(), done.put));
            // A menu that shows its choice in a label or a reordered list has no field to say it was applied, so the
            // driver is told that, or it reads a closed menu as a choice that did not take and picks it again (#1587).
            effect_now = Some(if unreported {
                format!(
                    "{}; the page changed, but no field it reports shows what {} now holds: read the page for the \
                     choice, such as a control's label or the order of a list",
                    done.summary,
                    describe(target)
                )
            } else {
                done.summary
            });
        }
        // What the browser saw the action do (a download, a new tab, why it failed) is stated to Jev beside the
        // page change the next observation finds: a download leaves the page as it was.
        if effect_now.is_none() {
            effect_now = result.detail.as_deref().map(|detail| self.redact(detail));
        }
        let act = result;
        let sent = state.committing && act.outcome == StepOutcome::Executed;
        let form = if decision.operation == Operation::Dialog && act.outcome == StepOutcome::Executed {
            state.dialog_form.take().filter(|_| sent)
        } else {
            decision.target.as_ref().and_then(|target| Form::of(observation, target))
        };
        if act.outcome == StepOutcome::Executed && observation.dialog.is_none() {
            state.dialog_form.clone_from(&form);
        }
        let left_text = act.landed.as_ref().filter(|_| act.outcome != StepOutcome::Executed).map(|landed| {
            let left = landed.value.as_deref().filter(|_| !action.secret);
            left.map_or_else(|| "<secret>".to_string(), |value| self.mask(value))
        });
        // The field's value when the step began, which a later save states beside what the run typed over it.
        let before = typed.as_ref().or(left_text.as_ref()).and(decision.target.as_ref()).and_then(|target| {
            let held = observation.controls.iter().find(|c| c.id == target.id).filter(|c| !c.sensitive)?;
            Some(self.mask(held.value.as_deref().unwrap_or_default()))
        });
        let finished = Instant::now();
        state.history.push(HistoryEntry {
            destination,
            text: typed,
            before,
            effect: effect_now,
            timing: executed.then_some((started, finished)),
            put: put_now,
            pictured: std::mem::take(&mut state.pictured),
            setting: setting.then_some(true),
            set,
            left_text,
            // A step that dispatched nothing submitted nothing.
            submitted: decision
                .target
                .as_ref()
                .filter(|_| act.outcome == StepOutcome::Executed)
                .and_then(|target| Submitted::of(decision.operation, target, observation)),
            commit: sent.then_some(Commit::Sent),
            form,
            document_key: Some(observation.document_key.clone()),
            control_id: decision.target.as_ref().map(|target| target.id.clone()),
            form_id: decision.target.as_ref().and_then(|target| target.form_id.clone()),
            frame_id: decision.target.as_ref().and_then(|target| target.frame_id.clone()),
            place: decision.target.as_ref().and_then(fastbrowse_core::safety::item_place),
            no_click: act.no_click,
            approved: sent && state.approved,
            ..HistoryEntry::new(Some(decision.operation), label.as_deref(), act.outcome, changed)
        });
        let typed = state.history.last().and_then(|entry| entry.text.clone());
        state.chat.ran(match (&decision.target, &act.landed) {
            (Some(target), Some(_)) => typed.map(|text| (target.id.clone(), text)),
            _ => None,
        });
        if let (Some(entry), Some(landed)) = (state.history.last(), &act.landed)
            && let Some(left) = landed.value.as_deref().map(|value| self.mask(value)).or_else(|| entry.text.clone())
            && entry.changed_site()
        {
            // The control is the one the browser reported the text in, which a later read of that control reports, as
            // is what it was left holding: an editor draws its paragraphs in its own spacing, and compared with the
            // characters typed, the run's draft read as the site's text (#1840).
            let step = state.steps_changing_site();
            state.notes.remember_typing(step, &landed.document, &landed.element, &left);
        }
        if let Some(value) = state.history.last().and_then(|entry| entry.text.clone()) {
            self.event("typed", || {
                Map::from_iter([("step".into(), state.steps.len().into()), ("value".into(), value.into())])
            });
        }
        let note = self.redact(act.detail.as_deref().unwrap_or_default());
        let facts: Vec<_> = state.notes.facts()[facts_before.min(state.notes.facts().len())..]
            .iter()
            .map(|fact| self.public_fact(fact, &state.notes))
            .collect();
        let step = StepResult {
            index: state.steps.len() as i64,
            operation: decision.operation,
            decided_by: Decider::Llm,
            outcome: act.outcome,
            failure: act.failure,
            url: observation.url.clone(),
            target: label,
            confidence: Some(decision.confidence()),
            note: (!note.is_empty()).then_some(note),
            facts,
            page_changed: Some(changed),
            duration_ms: (finished - started).as_millis() as i64,
            choices: Vec::new(),
            refused_by: None,
            steer_ids: Vec::new(),
        };
        self.record_step(state, step, false, frame).await?;
        if act.outcome == StepOutcome::Covered
            && let Some(target) = &decision.target
            && let Some(label) = decision_label(decision)
        {
            state.covered.push(Covered { operation: decision.operation, label, target_id: target.id.clone() });
        }
        Ok(())
    }

    /// Record the step whose page stopped answering as failed, and open that page again once. Its frame was taken
    /// before the action, so the step still shows what was acted on.
    async fn reopen_hung_page(
        &self,
        state: &mut RunState,
        observation: &Observation,
        decision: &Decision,
        started: Instant,
        frame: Option<Vec<u8>>,
    ) -> Step {
        state.hung_page_reopened = true;
        let label = decision_label(decision);
        // A click or navigation may have reached a new page before its renderer hung: reopen that page, not the one
        // the step started on. The target metadata answers without the renderer.
        let url = match self.page.active_url().await {
            Ok(Some(url)) => url,
            Ok(None) | Err(_) => observation.url.clone(),
        };
        state.acted_from = None;
        state.followed = None;
        self.event("hung_page_reload", || Map::from_iter([("url".into(), url.clone().into())]));
        let effect = "The page stopped answering and was reopened.".to_string();
        state.history.push(HistoryEntry {
            effect: Some(effect.clone()),
            ..HistoryEntry::new(Some(decision.operation), label.as_deref(), StepOutcome::Failed, false)
        });
        let step = StepResult {
            index: state.steps.len() as i64,
            operation: decision.operation,
            decided_by: Decider::Llm,
            outcome: StepOutcome::Failed,
            failure: Some(StepFailure::BrowserError),
            page_changed: Some(url != observation.url),
            url: url.clone(),
            target: label,
            confidence: Some(decision.confidence()),
            note: Some(effect),
            facts: Vec::new(),
            duration_ms: started.elapsed().as_millis() as i64,
            choices: Vec::new(),
            refused_by: None,
            steer_ids: Vec::new(),
        };
        self.record_step(state, step, false, frame).await?;
        self.page.navigate(&url, None).await?;
        Ok(())
    }

    /// A run reopens one hung page, and never after an authorized commit the renderer may have received: reopening
    /// would let the run replay it.
    fn may_reopen(state: &RunState, decision: &Decision, action: &Action) -> bool {
        if state.hung_page_reopened {
            return false;
        }
        if !state.authorization.irreversible_actions {
            return true;
        }
        let accepts_dialog = decision.operation == Operation::Dialog && action.accept_dialog == Some(true);
        // Visiting an address can commit with no control behind it.
        let navigates = decision.operation == Operation::Navigate;
        !accepts_dialog && !navigates && !may_be_irreversible(decision.operation)
    }

    /// Act on the one control now standing where `target` stood, if the page redrew it since it was observed.
    ///
    /// A control that is the only one retaining its guard and semantics in the same document can inherit that decision.
    /// A new document at the same address, or a changed form, has not passed the original authorization gate.
    pub(super) async fn act_on_twin(
        &self,
        action: &Action,
        observation: &Observation,
        target: &Control,
    ) -> Step<Option<ActResult>> {
        // A drag's authorization covers both ends; a source twin cannot authorize a changed destination. A blur leaves
        // the field that was focused when Jev chose it; a redrawn twin is another field, and leaving it is not that.
        if matches!(action.operation, Operation::Drag | Operation::Blur) {
            return Ok(None);
        }
        let fresh = self.observe().await?;
        if observation.document_key.is_empty()
            || target.retarget_key.as_deref().is_none_or(str::is_empty)
            || fresh.document_key != observation.document_key
            || fresh.url != observation.url
            || fresh.title != observation.title
        {
            return Ok(None);
        }
        let twins: Vec<&Control> = fresh
            .controls
            .iter()
            .filter(|control| {
                // A replacement field need not inherit focus. Ordinary actions verify and acquire their own target;
                // Blur, which must leave the original focused node, is excluded before this comparison.
                Control {
                    id: target.id.clone(),
                    offscreen: target.offscreen,
                    focused: target.focused,
                    ..(*control).clone()
                } == *target
            })
            .collect();
        if twins.len() != 1 {
            return Ok(None);
        }
        self.event("retarget", || Map::from_iter([("target".into(), target.label.clone().into())]));
        let retargeted = Action { target_id: Some(twins[0].id.clone()), ..action.clone() };
        let raw = self.raw().unwrap_or(fresh);
        Ok(Some(self.page.act(&retargeted, &raw).await?))
    }

    /// Note the address reached, and clear a site failure once the run reaches a page state it has not been in.
    pub(super) async fn settle(&self, state: &mut RunState, observation: &Observation) -> Step {
        if state.reached.insert(state_key(observation))
            && let Some(failure) = &state.site_failure
            && !failure.sent
            && (observation.url != failure.url
                || (failure.cause != FailureCause::Reported
                    && observation.response_status.is_some_and(|status| (200..400).contains(&status))))
            && observation.response_status.is_none_or(|status| status < 400)
        {
            state.site_failure = None;
        }
        Ok(())
    }

    /// A sent notice's capture is kept as a read's is: cited but never kept, a result quoting the notice carried no
    /// capture artifact to verify the quote against.
    pub(super) fn record_sent_notice(
        &self,
        state: &mut RunState,
        capture: &Capture,
        shown: &[fastbrowse_core::effects::ShownPiece],
    ) {
        if state.record_sent_notice(capture, shown) {
            self.seen().read_captures.entry(capture.sha256.clone()).or_insert_with(|| capture.text.clone());
        }
    }

    /// Record on the last action what it did, which the next choice and recovery both read.
    pub(super) fn note_effect(&self, state: &mut RunState, observation: &Observation) {
        let drawn = state.drew.take();
        // The document is the site's reply to a commit only when this step sent it and it replaced the page: the gate's
        // flag alone also marked a covered click, and a commit that loaded nothing, with the status of the page before.
        let replied = state.committing
            && observation.dialog.is_none()
            && state.history.last().is_some_and(|last| last.outcome == StepOutcome::Executed)
            && state.acted_from.as_ref().is_some_and(|before| before.document_key != observation.document_key);
        if let Some(status) = observation.response_status {
            if status >= 400 {
                // A 4xx is the site refusing the request, so nothing went through, and the run can correct and send it
                // again (an invalid postcode); only a 5xx leaves unknown whether the server acted on it.
                let sent = replied && status >= 500;
                let steps = state.steps.len();
                let failure = |held: &Option<SiteFailure>| {
                    let since = held
                        .as_ref()
                        .filter(|failure| failure.url == observation.url)
                        .map_or(steps, |failure| failure.since);
                    SiteFailure { sent, ..SiteFailure::http(&observation.url, status, since) }
                };
                // Any later failure says nothing of whether a failed send went through, and replacing it let a page
                // left clear it, so the driver sent it again.
                let keeps = |held: &Option<SiteFailure>| held.as_ref().is_some_and(|held| held.sent && !sent);
                if !keeps(&state.site_failure) {
                    state.site_failure = Some(failure(&state.site_failure));
                }
            } else if status >= 200
                && state.site_failure.as_ref().is_some_and(|failure| {
                    if failure.sent {
                        replied
                    } else {
                        failure.url == observation.url && !matches!(failure.cause, FailureCause::Reported)
                    }
                })
            {
                // A page that loads can still report the site failed; only Jev, reading it, clears that. A failed send
                // is cleared only by a later commit's reply, wherever it lands.
                state.site_failure = None;
            }
        }
        // Taken before any return, so it is set only for the action the gate let go.
        let keeping = std::mem::take(&mut state.keeping);
        state.sent_text.clear();
        let Some(before) = state.acted_from.take() else { return };
        state.settle_change(observation);
        let landed = read_key(observation);
        if let Some(href) = state.followed.take()
            && landed != read_key(&before)
        {
            // Landing on a page already read shows that the address followed leads to it, so the link is marked read
            // from now on. Only a read records the address otherwise, and a read page is not read again: a link whose
            // address the site redirects to an author page the run had read and left was taken back to it repeatedly.
            if state.read_documents.contains_key(&landed) {
                state.read_urls.insert(href.clone());
            }
            state.arrived_by = Some((landed, href));
        }
        // Code knows which step sent what the site failed to answer; the driver, told only "HTTP 503", sent it again.
        let sent_failed = replied && observation.response_status.is_some_and(|status| status >= 500);
        // A commit that sent from the page it stayed on leaves a page nothing has loaded since: a site that draws what it
        // kept only on a load (a posted reply, a deleted item) shows the old copy, and told only what changed the
        // driver read that copy as the site's answer. Code knows what was sent and whether the page was loaded since.
        let unloaded = (state.committing || keeping)
            && observation.dialog.is_none()
            && state.history.last().is_some_and(|last| last.outcome == StepOutcome::Executed)
            && !before.document_key.is_empty()
            && before.document_key == observation.document_key
            && state
                .history
                .last()
                .and_then(|last| last.submitted.as_ref())
                .is_none_or(|sent| sent.stayed_in(observation));
        let missing: Vec<String> = match unloaded {
            true => {
                let page = [&observation.viewport_text, &observation.offscreen_text]
                    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
                    .join(" ");
                super::finishing::sent_by_last(&state.history)
                    .into_iter()
                    .filter(|sent| !shows(&page, &sent.split_whitespace().collect::<Vec<_>>().join(" ")))
                    .collect()
            }
            false => Vec::new(),
        };
        // With no modal on the page, none is left for an earlier step to have opened.
        if observation.modal.as_deref().is_none_or(str::is_empty) {
            state.history.iter_mut().for_each(|entry| entry.opened_modal = None);
        }
        let Some(last) = state.history.last_mut() else { return };
        let waited = last.operation == Some(Operation::Wait);
        if last.outcome == StepOutcome::Executed
            && before.modal.as_deref().is_none_or(str::is_empty)
            && let Some(modal) = observation.modal.as_deref().filter(|modal| !modal.is_empty())
        {
            last.opened_modal = Some((modal.to_string(), observation.document_key.clone()));
        }
        let mut done = if last.operation == Some(Operation::SwitchTab) {
            // Another tab's controls were there all along: compared with the tab left, every one read as added.
            Effect {
                summary: format!("showed the tab at {}", observation.url),
                set_something: false,
                set: Vec::new(),
                added: false,
                changed: false,
                shown: Vec::new(),
                put: Vec::new(),
            }
        } else if (state.committing || keeping || last.pictured)
            && last.outcome == StepOutcome::Executed
            && observation.dialog.is_none()
        {
            // Still set from the gate that let this step go: the next decision is what takes it. Only a commit that
            // was sent has a reply: one the page redrew or covered before it went, or one waiting on a dialog, did
            // not put there the text a page added meanwhile. A control told apart only by its pixels (it has a card)
            // changes no element it names, so the text the page added in reply is all that records it: Leaflet's unnamed triangle swapped one popup for
            // another, read as "showed 1 control: Close popup; removed 1 control: Close popup", and was clicked again.
            if state.committing || keeping {
                state.sent_text = fastbrowse_core::effects::shown_text(&before, observation);
            }
            fastbrowse_core::effects::effect_of_commit(&before, observation, None, waited)
        } else {
            effect(&before, observation, None, waited)
        };
        if last.operation == Some(Operation::Click) && last.outcome == StepOutcome::Executed {
            last.opened_forms = observation
                .controls
                .iter()
                .filter_map(|control| Some((control.frame_id.clone(), control.form_id.clone()?)))
                .filter(|(frame, form)| {
                    !before
                        .controls
                        .iter()
                        .any(|control| control.frame_id == *frame && control.form_id.as_deref() == Some(form.as_str()))
                })
                .collect();
            last.opened_forms.dedup();
            if !last.opened_forms.is_empty() {
                last.document_key = Some(observation.document_key.clone());
            }
        }
        if let Some((name, drawing)) = &drawn {
            drew(&mut done, name, drawing);
            // The browser reads a change from the page's elements, which a repaint leaves alone, so a step whose
            // drawing changed was told "the page did not change" beside it.
            last.page_changed = last.page_changed || *drawing == Drawing::Changed;
        }
        last.added = done.added;
        // A Wait is told how far a playing clock moved, but a clock that moves by itself removes no cover.
        let moved = done.changed && (!waited || effect(&before, observation, None, false).changed);
        if moved && last.outcome == StepOutcome::Executed {
            uncover(&mut state.covered, &before, observation, &mut done.summary);
        }
        // Text or controls changed after the click attempt, so the earlier read is out of date even when the browser
        // did not perform the click.
        if done.changed && last.operation == Some(Operation::Click) {
            // Field by field, since `last` borrows the run's steps: this is `RunState::page_changed`.
            let page = read_key(observation);
            if let Some(read) = state.read_documents.get_mut(&page) {
                *read = true;
            }
        }
        // What the effect says the step put on this page, which a commit that stayed on its document names (a step that
        // went to another page added that page's text, not its own).
        if !done.put.is_empty() {
            let (_, put) = last.put.get_or_insert_with(|| (observation.url.clone(), Vec::new()));
            for piece in &done.put {
                if !put.contains(piece) {
                    put.push(piece.clone());
                }
            }
        }
        if sent_failed {
            done.summary
                .push_str("; this is the site's reply to what this step sent, so whether it went through is unknown");
        }
        if unloaded {
            done.summary.push_str("; the page has not been loaded since this step sent, so it may show an older copy than the site now keeps, and loading it again discards what the page holds only in its own memory");
            if !missing.is_empty() {
                let quoted: Vec<String> = missing.iter().map(|sent| text::repr(sent)).collect();
                done.summary.push_str(&format!(", and the text this step sent is not on it: {}", quoted.join(", ")));
            }
        }
        last.effect = Some(match last.effect.take() {
            Some(detail) => format!("{detail}; {}", done.summary),
            None => done.summary,
        });
    }

    /// Every observation models see has resolved secret values blanked, wherever the page echoes them (`masking`).
    pub(super) async fn observe(&self) -> Step<Observation> {
        let observation = self.trace.phase("observe", self.page.observe()).await?;
        let revealed = self.reveals(&observation);
        let masked = {
            let mut redactor = self.redactor();
            super::masking::keep_code_made(&mut redactor, &observation);
            super::masking::observation(&redactor, &observation)
        };
        let mut seen = self.seen();
        seen.raw = Some(observation);
        seen.secret_on_screen = revealed;
        seen.observed = Some(masked.clone());
        Ok(masked)
    }

    /// The page in front, read whole, with the controls of `observation`, taken of it before this capture.
    pub(super) async fn capture(&self, observation: &Observation) -> Step<Capture> {
        let capture = self.trace.phase("capture", self.page.capture()).await?.with_controls(observation);
        if let Ok(shown) = serde_json::to_value(&capture) {
            self.learn_credentials_shown(&shown);
        }
        Ok(self.masked(&capture))
    }

    /// `capture` with every secret resolved so far blanked. A capture the driver was shown before a secret resolved is
    /// masked again once it resolves: it held a value the page showed before the run typed it, and a done quoting it
    /// carried the value into the notes the composer and Jev read.
    pub(super) fn masked(&self, capture: &Capture) -> Capture {
        let mut redactor = self.redactor();
        super::masking::keep_capture_ids(&mut redactor, capture);
        let mut masked = super::masking::capture(&redactor, capture);
        // Masking keeps lengths, so spans blanked before stay where they were, though the text no longer shows them.
        masked.masked.extend(capture.masked.iter().cloned());
        masked.masked.sort_unstable();
        masked.masked.dedup();
        masked
    }

    /// The viewport for Jev, on a route that takes images and only within the sizes it accepts.
    pub(super) async fn viewport(&self) -> Step<Option<Vec<u8>>> {
        if !self.jev.profile().images {
            return Ok(None);
        }
        Ok(self.screenshots().await?.into_iter().find(|png| jev_takes_png(png)))
    }

    /// No image while a secret shows as page text: pixels cannot be masked like text. Typed fields are masked by the
    /// page itself.
    pub(super) async fn screenshots(&self) -> Step<Vec<Vec<u8>>> {
        Ok(self.image(Shot::Model).await?.into_iter().collect())
    }

    /// Tells the client, once per run, that no image of the page leaves the run from now on, so a viewer that has stopped
    /// getting frames can say why instead of showing a stalled picture.
    pub(super) async fn tell_images_held(&self, state: &mut RunState, reason: ImagesHeldReason) {
        if std::mem::replace(&mut state.chat.images_held_told, true) {
            return;
        }
        if let Some(on_event) = &self.on_event {
            on_event(Event::ImagesHeld(ImagesHeldEvent { kind: Default::default(), reason })).await;
        }
    }

    /// Whether no image of the page may leave the run: from the first address credential it learns to its end, as
    /// its live frames and recording are held (`learn_credentials`). A page can paint its own address, the password
    /// in it, on a canvas, where no text reading finds it.
    pub(super) fn images_withheld(&self) -> bool {
        self.redactor().holds_credentials()
    }

    /// A picture of drawn control `id`'s box for comparing before and after a step, or why none was taken. It never
    /// leaves the run, yet is refused as a model's screenshot is: none while images are held or a secret may show.
    async fn drawing(&self, id: &str) -> Step<Result<Vec<u8>, String>> {
        const SECRET: &str = "no picture of the page is taken while it may show a secret";
        if self.images_withheld() || self.seen().secret_on_screen {
            return Ok(Err(SECRET.to_string()));
        }
        let taken = async { tokio::join!(self.page.glance(), self.page.drawing(id)) };
        let (now, image) = self.trace.phase("drawing", taken).await;
        if self.reveals(&now?) || self.images_withheld() {
            return Ok(Err(SECRET.to_string()));
        }
        match image {
            Ok(Some(png)) => Ok(Ok(png)),
            Ok(None) => Ok(Err("its box was out of view, or this browser takes no picture of one control".to_string())),
            Err(BrowserError::ScreenshotsUnavailable(why)) => Ok(Err(why)),
            Err(error) => Err(error.into()),
        }
    }

    /// Compares the drawn control the last step acted on with its picture from before the step, byte for byte, for
    /// the step's effect. A page that rebuilt the control gave it a new node, whose box is compared instead: told only
    /// "nothing visible changed", a driver whose canvas switch was redrawn on a new node could not know it turned on.
    /// A control removed with no replacement has no drawing left to compare: its removal is told. A new document starts
    /// its ids again, so a control there with the same id is another control: told its pixels as the clicked one's, the
    /// driver read a navigation as the drawing it clicked changing. The navigation is told instead.
    pub(super) async fn compare_drawing(&self, state: &mut RunState, observation: &Observation) -> Step {
        let Some(DrawnFrom { page, id, name, picture }) = state.drawn_from.take() else { return Ok(()) };
        if page.document_key != observation.document_key {
            return Ok(());
        }
        let now = if observation.controls.iter().any(|control| control.id == id) {
            id
        } else {
            match rebuilt(&page, observation).into_iter().find(|(was, _)| *was == id) {
                Some((_, replacement)) => replacement.id.clone(),
                None => return Ok(()),
            }
        };
        let drawing = match (picture, self.drawing(&now).await?) {
            (Ok(before), Ok(after)) if before == after => Drawing::Unchanged,
            (Ok(_), Ok(_)) => Drawing::Changed,
            (Err(why), _) | (_, Err(why)) => Drawing::Unknown(why),
        };
        state.drew = Some((name, drawing));
        Ok(())
    }

    /// The one place an image of the page is taken for anything that leaves the run: a model's screenshot, a step
    /// frame, the final frame and every screenshot artifact. None once the run holds an address credential, and while
    /// a resolved secret may show; a frame is also refused from the first secret typed (`frame`).
    async fn image(&self, shot: Shot) -> Step<Option<Vec<u8>>> {
        if self.images_withheld() {
            return Ok(None);
        }
        let refused = match shot {
            Shot::Model => self.seen().secret_on_screen,
            // A reading cannot show what a frame will: the page may echo the secret as pixels after it.
            Shot::Frame => self.seen().secret_typed,
        };
        if refused {
            return Ok(None);
        }
        // A delayed page update can reveal a secret after the decision's observation. The glance and the image are
        // taken together, and the image is dropped unseen when the glance shows a secret or a credential it brings.
        let phase = match shot {
            Shot::Model => "screenshot",
            Shot::Frame => "frame",
        };
        let taken = async { tokio::join!(self.page.glance(), self.page.screenshot()) };
        let (now, image) = self.trace.phase(phase, taken).await;
        if self.reveals(&now?) || self.images_withheld() {
            return Ok(None);
        }
        match image {
            Ok(image) => Ok(Some(image)),
            Err(BrowserError::ScreenshotsUnavailable(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) async fn record_step(
        &self,
        state: &mut RunState,
        step: StepResult,
        capture_frame: bool,
        frame: Option<Vec<u8>>,
    ) -> Step {
        // The step is what a caller replays the run from, as the result's steps and as the step event, so a secret a
        // step's builder did not think to redact is caught on its way out.
        let step = StepResult {
            steer_ids: std::mem::take(&mut state.chat.steer_ids),
            url: self.redact(&step.url),
            target: step.target.as_deref().map(|target| self.redact(target)),
            note: step.note.as_deref().map(|note| self.redact(note)),
            // A secret resolved between the decision and this record (the step's own fill) is masked here too.
            choices: std::mem::take(&mut state.choices)
                .into_iter()
                .map(|choice| StepChoice {
                    label: self.mask(&choice.label),
                    context: choice.context.as_deref().map(|context| self.mask(context)),
                    ..choice
                })
                .collect(),
            ..step
        };
        state.steps.push(step.clone());
        // A stale step dispatched nothing but is still one the run spent: the step limit is what ends a page that keeps
        // redrawing.
        state.ledger.state().steps += 1;
        let Some(on_event) = &self.on_event else { return Ok(()) };
        let frame = if capture_frame && self.config.step_frames { self.frame().await? } else { frame };
        // A read can learn a credential after it buffered this frame.
        let frame = if self.images_withheld() { None } else { frame.map(Image) };
        on_event(Event::Step(StepEvent { kind: Default::default(), step, frame })).await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_failure(
        &self,
        state: &mut RunState,
        observation: &Observation,
        operation: Operation,
        reason: &str,
        target: Option<String>,
        confidence: Option<f64>,
        page_changed: Option<bool>,
        decided_by: Decider,
    ) -> Step {
        let step = (operation, reason, target, confidence, page_changed, decided_by);
        self.record_undone(state, observation, StepOutcome::Failed, step, None).await
    }

    /// Record a step the authorization gate did not take. Recorded as failed with no failure named, a Post held for
    /// confirmation read as a failure the caller could not get past, and it asked a person to post by hand (#1413).
    pub(super) async fn record_refusal(
        &self,
        state: &mut RunState,
        observation: &Observation,
        decision: &Decision,
        reason: &str,
        label: &str,
        refuser: Refuser,
    ) -> Step {
        state.note_refused(self.refused_step(observation, decision, label));
        let decided_by = Decider::Llm;
        let step = (
            decision.operation,
            reason,
            Some(self.redact(label)),
            Some(decision.confidence()),
            Some(false),
            decided_by,
        );
        self.record_undone(state, observation, StepOutcome::Refused, step, Some(refuser)).await
    }

    /// The step `decision` would have taken, said as the gate says a step it asks about.
    fn refused_step(&self, observation: &Observation, decision: &Decision, label: &str) -> RefusedStep {
        let held = Held::new(observation, decision, label);
        let mut step = match &decision.target {
            Some(target) => {
                control_action(decision.operation, target, decision.destination.as_ref(), &observation.controls)
                    .map_plain(|plain| self.redact(plain))
            }
            None => Text::default()
                .rule(match decision.operation {
                    Operation::Navigate => "open the address ",
                    Operation::Dialog => "accept the dialog ",
                    _ => "act on ",
                })
                .quoting(&text::repr(&self.mask(label)))
                .rule(".\n"),
        };
        if let Some(chord) = &held.chord {
            step = step.rule("The exact key chord to press is ").quoting(&text::repr(&self.redact(chord))).rule(".\n");
        }
        RefusedStep { page: self.mask(&observation.url), held, step }
    }

    async fn record_undone(
        &self,
        state: &mut RunState,
        observation: &Observation,
        outcome: StepOutcome,
        (operation, reason, target, confidence, page_changed, decided_by): (
            Operation,
            &str,
            Option<String>,
            Option<f64>,
            Option<bool>,
            Decider,
        ),
        refused_by: Option<Refuser>,
    ) -> Step {
        let step = StepResult {
            index: state.steps.len() as i64,
            operation,
            decided_by,
            outcome,
            failure: None,
            url: observation.url.clone(),
            target,
            confidence,
            note: Some(reason.to_string()),
            facts: Vec::new(),
            page_changed,
            duration_ms: 0,
            choices: Vec::new(),
            refused_by,
            steer_ids: Vec::new(),
        };
        self.record_step(state, step, true, None).await
    }

    /// A PNG of the page as it is now, or None once a secret has been typed or while one is showing on it.
    ///
    /// The check is made against a fresh reading of the page rather than the last observation, which was taken before
    /// the action ran, and the action may be the one that put the secret there.
    pub(super) async fn frame(&self) -> Step<Option<Vec<u8>>> {
        self.image(Shot::Frame).await
    }

    /// Learn the credentials of every address a page shows, in its text, a link or a field. Chrome can drop the
    /// userinfo of an address a redirect brought from the tab's address once it has answered the server's 401 with
    /// it, so the page's own `document.URL` and its echo of the password were the only places the run met it, and
    /// the bare echo and the `Authorization` value the page showed reached Jev unmasked (#1381). Each string is
    /// scanned on its own: a JSON dump writes a quote as `\"`, and `\` ends a special scheme's authority.
    ///
    /// Only an authority with userinfo after a scheme or `//` is learnt, so an email or a `mailto:` link is not. One a
    /// page shows holds every image for the rest of the run by design: the page may draw it again on a canvas or in
    /// a field, where no text check can find it.
    fn learn_credentials_shown(&self, shown: &Value) {
        fn strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
            match value {
                Value::String(text) => out.push(text),
                Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
                Value::Object(fields) => fields.values().for_each(|item| strings(item, out)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        strings(shown, &mut found);
        self.learn_credentials(found);
    }

    /// Whether a resolved secret shows on the page; live and recorded frames are held back while one does.
    pub(super) fn reveals(&self, observation: &Observation) -> bool {
        // A dialog hides the page text, so its observation cannot prove the pixels contain no secret.
        // An address a redirect or a new tab brings with credentials is learnt here, before its observation is masked
        // for a model or a trace, and from then on the run's frames are held to its end (`learn_credentials`).
        self.learn_credentials(
            std::iter::once(observation.url.as_str())
                .chain(observation.tabs.iter().map(|tab| tab.url.as_str()))
                .chain(observation.history_entry.as_deref()),
        );
        self.learn_credentials_shown(&observation.dump());
        // The page's own address and its tabs' are not drawn on the page, so they are set aside: Chrome keeps a
        // start's credentials in a tab's address, and every model image of such a run was withheld.
        let mut drawn = observation.dump();
        if let Some(fields) = drawn.as_object_mut() {
            fields.remove("url");
            if let Some(tabs) = fields.get_mut("tabs").and_then(Value::as_array_mut) {
                tabs.iter_mut().filter_map(Value::as_object_mut).for_each(|tab| {
                    tab.remove("url");
                });
            }
        }
        let redactor = self.redactor();
        let revealed = observation.dialog.is_some() || redactor.reveals_value(&drawn);
        let held = redactor.holds_credentials();
        drop(redactor);
        self.page.withhold_frames(revealed || held);
        revealed
    }
}

/// Whether `sent` stands in `page` as a text of its own, not inside a longer word: "cat" is not shown by "category",
/// nor "$5" by "$50". Both are whitespace-normalised. An edge of `sent` that is no letter or digit (a price's "$",
/// a sentence's "!") bounds nothing, as the page's characters beside it are not a word's.
pub(super) fn shows(page: &str, sent: &str) -> bool {
    let (first, last) = (sent.chars().next(), sent.chars().next_back());
    page.match_indices(sent).any(|(start, found)| {
        let before = page[..start].chars().next_back();
        let after = page[start + found.len()..].chars().next();
        let bounded = |edge: Option<char>, beside: Option<char>| {
            !edge.is_some_and(char::is_alphanumeric) || !beside.is_some_and(char::is_alphanumeric)
        };
        bounded(first, before) && bounded(last, after)
    })
}

pub(super) fn require(target: Option<&Control>) -> Step<&Control> {
    target.ok_or_else(|| {
        Flow::from(fastbrowse_core::decision::DecisionError::failed("operation needs a target and Jev offered none"))
    })
}

/// What an image of the page is taken for (`Agent::image`).
#[derive(Clone, Copy)]
enum Shot {
    /// For a model to look at.
    Model,
    /// For a caller: a step frame or the final frame.
    Frame,
}

/// The capture the driver was last shown, while the page is still as its plan found it.
pub(super) fn shown_capture<'a>(state: &'a RunState, observation: &Observation) -> Option<&'a Capture> {
    (state.chat.planned_on.as_ref() == Some(&super::driver::read_key(observation)))
        .then(|| state.chat.shown.last().filter(|shown| shown.url == observation.url))
        .flatten()
}
