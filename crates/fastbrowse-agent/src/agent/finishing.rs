//! How a run ends: the driver calls done, and the answer is what it quoted, each quote found in what was read.

use fastbrowse_core::models::{Decider, Evidence, Operation, RunResult, Status, StepOutcome, UntilCheck};
use fastbrowse_core::page::Observation;
use fastbrowse_core::py::text;
use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::acting::Carried;
use super::helpers::unsent_fact;
use super::notice::Notice;
use super::recovery::{DONE, Idle};
use super::state::{Extent, FailureCause, OutputIntent, RunState, SiteFailure, Step, Stop};
use super::{Agent, Outcome};
use std::collections::HashSet;

use crate::memory::{Fact, Notes};
use crate::retrieval::{ComposedAnswer, Screenshot, compose_answer, draft_answer, written_answer};
use crate::verification::{ExtractOptions, Extraction, RecordSchema, extract};

impl Agent {
    /// Refuse a done for `reason`: spend a recovery on it and tell the driver why, in those words.
    async fn refuse(
        &self,
        state: &mut RunState,
        observation: &Observation,
        reason: Notice,
        gives_up_as: Status,
    ) -> Step {
        self.recover(state, observation, reason.text(), gives_up_as).await?;
        state.chat.notices.push(Notice::new().rule("done was refused: ").then(reason));
        Ok(())
    }

    /// Whether the answer goes out with a screenshot of the page the run ends on, which the checks that judge it are
    /// told: the task asks for one and there is a browser page to picture. A run over HTTP has no rendered page, and
    /// one stopped there on a screenshot task was told a screenshot came with its answer when none could. A run that
    /// holds an address credential takes no image (`images_withheld`), and the checks are told why.
    pub(super) fn screenshot(&self, intent: OutputIntent) -> Screenshot {
        if !intent.attaches_screenshot() || self.page.over_http() {
            Screenshot::Absent
        } else if self.images_withheld() {
            Screenshot::Withheld
        } else {
            Screenshot::Attached
        }
    }

    async fn observe_if_changed(&self, observation: &Observation) -> Step<Observation> {
        let raw = self.raw().unwrap_or_else(|| observation.clone());
        if self.page.document_changed(&raw).await? {
            return self.observe().await;
        }
        Ok(observation.clone())
    }

    /// The final result of a DONE, or None when the caller's `until` sends the loop back to work.
    pub(super) async fn finish(
        &self,
        state: &mut RunState,
        observation: &Observation,
        output_schema: Option<&RecordSchema>,
        until: Option<&UntilCheck>,
    ) -> Step<Option<RunResult>> {
        // A form filled and left unsent is an ending of its own when that is where the task said to stop and ask.
        if let Some(unsent) = unsent_fact(&state.history, observation)
            && self.stops_to_confirm(state, observation).await?
        {
            return Err(Stop::new(Status::NeedsConfirmation, "Confirm/unsent-form", unsent).into());
        }
        let intent = self.output_intent(state).await?;
        if intent.attaches_screenshot() && self.page.over_http() {
            return Err(self
                .page
                .needs_browser("The requested output needs a screenshot of the rendered page.".into())
                .into());
        }
        // A task to carry out is not done by reading, or by waiting to read again. Over HTTP nothing can be carried
        // out, and what scripts build on the page was never there to see. A hover only shows what is under the pointer,
        // as a scroll shows what is below: a run that hovered an image whose delete button it never reached had deleted
        // nothing.
        let acted = state.history.iter().any(crate::policy::HistoryEntry::acted);
        let reason = "The task asks for something to be carried out, and no step has done it.";
        // Served markup is not the page a browser shows: it holds what a stylesheet hides and lacks what scripts build,
        // such as a success message kept hidden until a form is sent (#894). A task with a step to take, whatever it
        // wants reported, is finished in a browser, as it is in a run that never fetched.
        if !acted && self.page.over_http() && (state.asks_steps || intent == OutputIntent::CarriedOut) {
            return Err(self.page.needs_browser(reason.into()).into());
        }
        if !acted && output_schema.is_none() && matches!(intent, OutputIntent::CarriedOut) {
            // What was read did not do it, so it answers nothing yet.
            state.notes = Notes::default();
            state.to_carry_out = true;
            self.refuse(state, observation, Notice::new().rule(reason), Status::Stuck).await?;
            return Ok(None);
        }
        // Acting is not having done everything asked: a read that answers can come before the steps the task put first.
        // A step the site refuses is no step left to take: the run reads and answers, and ends unverified (#779).
        // A step tried and not carried out, such as a click on a covered button, is asked about too: a task that wants
        // text after a step is not one whose only step is reading. So is a task that asks for a step when none has been
        // taken: a page can already show what it asks to be made (#1186).
        // A page served as a 5xx reply to what the run sent is not its outcome, whatever it says: code knows the status,
        // and Jev, asked whether a "Thank you, your message has been sent" page served with 503 reports a failure,
        // answered 0.50, so the run completed on it. A page found elsewhere showing the result is still judged.
        let failed_reply = state.site_failure.as_ref().is_some_and(|failure| failure.sent)
            && observation.response_status.is_some_and(|status| status >= 500);
        let carried = if failed_reply {
            Some(Carried::SiteFailed)
        } else if state.history.iter().any(crate::policy::HistoryEntry::acts) || state.asks_steps {
            Some(self.actions_done(state, observation).await?)
        } else {
            self.site_failed(state, observation).await?.then_some(Carried::SiteFailed)
        };
        // A page reporting that the site failed is not where the task ends: the failure can clear, so the run is sent
        // back to retry it, and past the stall budget it ends as that failure (unavailable) rather than complete on an
        // error panel.
        let here = state.site_failure.as_ref().filter(|failure| failure.url == observation.url);
        if carried == Some(Carried::SiteFailed) {
            // A failed send stands wherever the run is now: looking for its result elsewhere and finding another failure
            // does not make sending it again safe.
            let sent = state.site_failure.as_ref().is_some_and(|failure| failure.sent);
            if !sent && here.is_none_or(|failure| failure.cause == FailureCause::Reported) {
                let since = here.map_or(state.steps.len(), |failure| failure.since);
                state.site_failure = Some(SiteFailure {
                    url: observation.url.clone(),
                    cause: FailureCause::Reported,
                    since,
                    sent: false,
                });
            }
            // Told to repeat the action that led to a failed send, the driver sent a message again, which can make it
            // twice when the first went through.
            let reason = if sent {
                "The site's reply to what the run sent reports a failure, so the task is not done and whether it went \
                through is unknown: sending it again can make it twice. Look for its result where the site shows it, or \
                give up as unavailable."
            } else {
                "The page reports that the site failed to deliver what was asked, so the task is not done: open the page \
                again with goto(its address), which loads it afresh, or repeat the action that led to it."
            };
            self.refuse(state, observation, Notice::new().rule(reason), Status::Unavailable).await?;
            return Ok(None);
        }
        if here.is_some_and(|failure| failure.cause == FailureCause::Reported) {
            state.site_failure = None;
        }
        if let Some(carried) = carried {
            state.refused = carried == Carried::Refused;
            state.undone = match carried {
                Carried::Undone(step) => Some(step),
                Carried::Done | Carried::Refused | Carried::SiteFailed => None,
            };
            if let Some(step) = state.undone.as_deref() {
                // The step is the task's own wording, which a caller can write a secret into.
                let reason = Notice::new()
                    .rule("The task step ")
                    .quoted(self, &format!("{step:?}"))
                    .rule(" has not been carried out, so it is not done.");
                self.refuse(state, observation, reason, Status::Stuck).await?;
                return Ok(None);
            }
        }
        // Jev can say DONE on what it never read, or on a page its last action changed, and an answer comes only from
        // what it read.
        let unread = state.read_documents.get(&super::state::read_key(observation)) != Some(&false);
        if intent != OutputIntent::Image
            && output_schema.is_none()
            && (state.notes.facts().is_empty() || (!observation.document_key.is_empty() && unread))
        {
            let capture = self.capture().await?;
            self.read(state, capture, observation, state.compose).await?;
        }
        // Ending on a failed page with nothing read is that failure, not a finished task.
        if state.notes.facts().is_empty()
            && let Some(failure) = state.site_failure.as_ref().filter(|failure| failure.url == observation.url)
        {
            return Err(failure.stop().into());
        }
        // A drawn page's answer may be only in its pixels, so it is read before the run treats "nothing read" as a
        // step short of the answer. Without this the run recovers on a page whose answer is in the image it shows.
        if intent != OutputIntent::Image && output_schema.is_none() {
            self.read_drawn_page(state, observation).await?;
        }
        // A task over a whole list, or over pages of it the task names, is not done while a next page it covers is
        // unread: Jev judged the extent from the task, and finishing from the pages reached called part of the list the
        // whole (#750), or ended on one record's own page after leaving the list (#798). A page past the ones the task
        // names is not opened (#824). Each such page is opened once at most.
        if state.extent.walks()
            && let Some(next) = state.unread_pager_page().cloned()
        {
            return self.open_unread_page(state, observation, next).await;
        }
        // DONE on nothing that answers, when the task wants to be told something, is a step short of the answer. Notes
        // can hold facts that answer nothing, such as the link a page offered the steps, and no answer is drafted from
        // them: DONE there ended a run complete with no answer (#1174).
        if output_schema.is_none()
            && !state.notes.answered()
            && !state.compose
            && matches!(intent, OutputIntent::Text | OutputIntent::TextAndImage)
        {
            self.refuse(state, observation, Notice::new().rule(UNANSWERED), Status::Unverified).await?;
            return Ok(None);
        }
        let Some(result) = Box::pin(self.conclude_attempt(state, observation, output_schema, true)).await? else {
            return Ok(None);
        };
        let reached = match until {
            // The embedder is shown the address as events show it: its credentials and secrets masked (#1381).
            Some(until) => until(observation.url.clone()).await,
            None => true,
        };
        if reached {
            return Ok(Some(result));
        }
        let reason = "The caller's until condition failed on this page.";
        state.history.push(crate::policy::HistoryEntry {
            effect: Some(reason.to_string()),
            ..crate::policy::HistoryEntry::new(Some(Operation::Done), None, StepOutcome::Failed, false)
        });
        self.record_failure(state, observation, Operation::Done, reason, None, None, None, Decider::Code).await?;
        Box::pin(self.count_progress(state, false, observation, Idle::performed(DONE), Status::Stuck)).await?;
        Ok(None)
    }

    /// The caller's schema, filled from a capture taken inside this branch so it overlaps the answer, each field chosen
    /// to agree with `answer`'s claims.
    pub(super) async fn schema_fields(
        &self,
        state: &RunState,
        output_schema: Option<&RecordSchema>,
        answer: Option<&ComposedAnswer>,
    ) -> Step<Option<Extraction>> {
        let Some(schema) = output_schema else { return Ok(None) };
        let capture = self.capture().await?;
        let claims: Option<Vec<String>> =
            answer.map(|answer| answer.claims.iter().map(|claim| claim.text.clone()).collect());
        let options = ExtractOptions {
            notes: Some(&state.notes),
            tokens: self.config.tokens.clone(),
            ledger: Some(&state.ledger),
            answer: claims.as_deref().filter(|claims| !claims.is_empty()),
        };
        Ok(Some(extract(&*self.jev, &self.model_task(state), &capture, schema, &options).await?))
    }

    /// Open a next page of the list that a task over the whole list, or over pages of it it names, left unread, as a
    /// step the run's code chose.
    async fn open_unread_page(
        &self,
        state: &mut RunState,
        observation: &Observation,
        next: String,
    ) -> Step<Option<RunResult>> {
        state.pager_followed.insert(next.clone());
        self.event("unread_next_page", || serde_json::Map::from_iter([("url".into(), next.clone().into())]));
        let _ = self.open_by_code(state, observation, next).await?;
        Ok(None)
    }

    /// Open `url` as a step the run's code chose. False when the step did not open it: refused by a gate, or the page
    /// changed under it, which the history shows as no executed navigation.
    pub(super) async fn open_by_code(
        &self,
        state: &mut RunState,
        observation: &Observation,
        next: String,
    ) -> Step<bool> {
        let before = state.history.len();
        let decision = crate::policy::Decision {
            operation: Operation::Navigate,
            url: Some(next),
            target: None,
            tab_id: None,
            operation_confidence: 1.0,
            destination: None,
            replayed: false,
            by_code: true,
            given: None,
        };
        match Box::pin(self.step(state, observation, &decision)).await {
            Err(super::state::Flow::Unsure(unsure)) => {
                self.refuse(state, observation, Notice::new().quoted(self, &unsure.reason), unsure.gives_up_as).await?;
            }
            other => other?,
        }
        Ok(state.history[before..]
            .iter()
            .any(|entry| entry.operation == Some(Operation::Navigate) && entry.outcome == StepOutcome::Executed))
    }

    /// Read a drawn page's screenshot into the notes when nothing read answers the task.
    ///
    /// A drawn page's answer is only in its pixels: the text layer cannot quote it. The task's wording may allow
    /// saying the value is not visible, and a person looking at the same screen reads it off the image; without this
    /// the run reports nothing while the value is in view. The read runs wherever the run is about to answer or give
    /// up on such a page, so a run that stalls before `conclude` still reads what the screen showed.
    pub(super) async fn read_drawn_page(&self, state: &mut RunState, observation: &Observation) -> Step {
        // How a page looks is in its pixels whether or not it shows a picture, and whatever its text answered. Jev is
        // asked that with the task's output, at the first DONE; a run giving up before one reads only drawn pages.
        // An answer the chat driver named in quotes is the answer, so only a task about how the page looks, which the
        // driver cannot see, reads the pixels beside it.
        let drawn_unanswered = observation.visual_content && state.chat.answer.is_none() && !state.notes.answered();
        if !drawn_unanswered && !state.appearance {
            return Ok(());
        }
        // Jev's image profile constrains its own questions; this image goes to the LLM reader instead.
        let Some(png) = self.screenshots().await?.into_iter().next() else { return Ok(()) };
        let image = crate::policy::screenshot_reference(&png);
        let read = state.notes.facts().iter().any(|fact| fact.evidence.as_ref().is_some_and(|e| e.source_id == image));
        if read || state.unanswered_images.contains(&image) {
            return Ok(());
        }
        let name = format!("{image}.png");
        let first_attempt = self.seen().screenshot_attempts.insert(name.clone());
        if first_attempt {
            // The run deadline covers this write too; a failed sink must not stop the image reader.
            match self.page.keep_screenshot(&name, &png).await {
                Ok(Some(artifact)) => self.seen().screenshot_artifacts.push(artifact),
                Ok(None) => {}
                Err(_) => self
                    .event("screenshot_not_kept", || Map::from_iter([("error".into(), "artifact sink failed".into())])),
            }
        }
        let reading =
            crate::retrieval::read_image(&*self.llm, &self.model_task(state), png.clone(), Some(&state.ledger)).await?;
        state.ledger.record([reading.cost.clone()])?;
        // A look is never in the text layer, so only a reading of text can merely repeat it.
        let reading_text = reading.data.text.filter(|text| {
            !text.trim().is_empty() && (state.appearance || !state.notes.repeats_page_text(text, &observation.url))
        });
        if let Some(text) = reading_text {
            let fact = Fact::read_from_image(&self.mask(&text), &observation.url, observation.captured_at, &png);
            // An image read has no capture, so its trace event keeps the fact with its evidence: `Notes::add` rebuilds
            // it, as `Notes::record` rebuilds a page read. Without it a trace lost every answer read off a screenshot.
            self.event("image_read", || {
                Map::from_iter([
                    ("step".into(), state.steps.len().into()),
                    ("url".into(), observation.url.clone().into()),
                    ("facts".into(), serde_json::to_value([&fact]).unwrap_or_default()),
                ])
            });
            state.notes.add(fact);
            state.compose = true;
        } else {
            state.unanswered_images.insert(image);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn conclude(
        &self,
        state: &mut RunState,
        observation: &Observation,
        output_schema: Option<&RecordSchema>,
    ) -> Step<RunResult> {
        Ok(self.conclude_attempt(state, observation, output_schema, false).await?.expect("terminal conclusion"))
    }

    async fn conclude_attempt(
        &self,
        state: &mut RunState,
        observation: &Observation,
        output_schema: Option<&RecordSchema>,
        refuse_unanswered: bool,
    ) -> Step<Option<RunResult>> {
        let intent = self.output_intent(state).await?;
        if intent != OutputIntent::Image && output_schema.is_none() {
            self.read_drawn_page(state, observation).await?;
        }
        let mut evidence: Vec<Evidence> = state.notes.facts().iter().filter_map(|fact| fact.evidence.clone()).collect();
        let reports = intent != OutputIntent::CarriedOut;
        let answered = if intent == OutputIntent::Image {
            None
        } else if intent == OutputIntent::CarriedOut && !state.refused {
            // A task that asks to be told nothing is answered by what was read: writing it up cost a task to open a
            // page 1 to 4.5 seconds of composing (#910). A step the site refused is reported, as REFUSED says.
            draft_answer(&outcome_notes(state))
        } else if let Some(written) = state.chat.answer.clone() {
            // The driver wrote the answer from the pages it walked, so it stands as written, with no composer. Its
            // tallies are worked out against every note a composer is given: against every note, a count over pages 2
            // to 3 took in the records of page 1, read whole on the way.
            let (notes, task, ledger) = (state.notes_to_compose(), self.model_task(state), state.ledger.clone());
            let steps = state.executed_steps();
            let answer =
                written_answer(&*self.jev, &*self.llm, &task, &written, &notes, Some(&ledger), reports, &steps);
            Some(self.trace.phase("tally", answer).await?)
        } else if state.compose {
            let (notes, task, ledger) = (state.notes_to_compose(), self.model_task(state), state.ledger.clone());
            let steps = state.executed_steps();
            let screenshot = self.screenshot(intent);
            let composed =
                compose_answer(&*self.jev, &*self.llm, &task, &notes, Some(&ledger), reports, screenshot, &steps);
            Some(self.trace.phase("compose", composed).await?)
        } else {
            draft_answer(&state.notes)
        };
        // A task that wants to be told something is not done on facts none of which answers it: such a run ended
        // `complete` with no answer (#1343).
        let unanswered = output_schema.is_none()
            && answered.is_none()
            && matches!(intent, OutputIntent::Text | OutputIntent::TextAndImage);
        if unanswered && refuse_unanswered {
            self.refuse(state, observation, Notice::new().rule(UNANSWERED), Status::Unverified).await?;
            return Ok(None);
        }
        // A tally the driver wrote that code cannot work out, or works out as another value, goes back to the driver
        // with what code found: ended `unverified` instead, a run whose driver could have rewritten the claim was over.
        // The refusal is one action that changed nothing, as a malformed quote's is: spent as a recovery, two wrong
        // counts ended the run under the default stall budget before the corrected third one ran.
        if refuse_unanswered
            && state.chat.answer.is_some()
            && let Some(problem) = answered.as_ref().and_then(|answer| answer.problem.clone())
        {
            state.chat.queue.clear();
            state
                .chat
                .notices
                .push(Notice::new().rule("done was refused: ").quoted(self, &problem).rule(" Rewrite the answer."));
            Box::pin(self.count_progress(state, false, observation, None.into(), Status::Unverified)).await?;
            return Ok(None);
        }
        let mut answer_text = None;
        let mut citations = Vec::new();
        let answer_problem = answered.as_ref().and_then(|answer| answer.problem.clone());
        // Each field is chosen from what the answer gives, so data cannot name what the answer does not.
        let extraction = self.schema_fields(state, output_schema, answered.as_ref()).await?;
        if let Some(composed) = answered {
            let (text, cited) = self.public_answer(&composed);
            answer_text = (!text.is_empty()).then_some(text);
            citations = cited;
        }
        let mut data = Value::Null;
        let mut status = if answer_problem.is_some() { Status::Unverified } else { Status::Complete };
        // Each check that leaves the answer unverified names itself, and the first, as with `error`, is the kind.
        let mut kind = answer_problem.is_some().then_some("Done/answer-problem");
        // A problem can quote a withheld claim, which can hold what the run typed.
        let mut error = answer_problem.map(|problem| self.redact(&problem));
        // A whole-list answer from part of the list is not the whole: a limit or a refused page left one unread. The same
        // holds for the pages a task names.
        if state.extent.walks()
            && let Some(unread) = state.unread_list_pages().next()
        {
            status = Status::Unverified;
            let message = match state.extent {
                Extent::Pages(Some((first, last))) => format!(
                    "The task covers pages {first} to {last} of the list; {unread} was not read, so the answer covers only part of them."
                ),
                _ => format!(
                    "The list continues at {unread}, which this run did not read, so the answer covers only part of it."
                ),
            };
            error.get_or_insert_with(|| self.redact(&message));
            kind.get_or_insert("Done/list-unread");
        }
        if unanswered {
            status = Status::Unverified;
            error.get_or_insert_with(|| UNANSWERED.to_string());
            kind.get_or_insert("Done/unanswered");
        }
        if state.refused {
            status = Status::Unverified;
            error.get_or_insert_with(|| self.redact(REFUSED));
            kind.get_or_insert("Done/refused");
        }
        if let Some(extraction) = extraction {
            data = extraction.data.unwrap_or(Value::Null);
            evidence.extend(extraction.evidence);
            if let Some(problem) = &extraction.problem {
                status = Status::Unverified;
                // An unverified result says what could not be verified, never `error: null`.
                error.get_or_insert_with(|| self.redact(problem));
                kind.get_or_insert("Done/extraction-problem");
            }
        }
        let outcome = Outcome {
            error,
            answer: answer_text,
            data,
            evidence: one_citation_per_quote(evidence, &state.notes),
            citations,
            ..Outcome::default()
        };
        if let Some(observed) = self.observed() {
            self.observe_if_changed(&observed).await?;
        }
        let mut result = self.result(Some(state), &state.ledger.clone(), status, outcome);
        result.failure_kind = kind.map(Into::into);
        Ok(Some(self.ending_frame(result, intent.attaches_screenshot()).await))
    }
}

pub(super) const UNANSWERED: &str = "Nothing read so far answers the task, so it is not done.";

/// Said before the fields a run that ended without finishing changed, each with what it left there.
pub(super) const CHANGED: &str =
    "This run ended without finishing after changing fields on the page, which may still hold what it entered:";

/// Said before the commits a run that ended without finishing sent, each with the fields of its own form it entered. A
/// run that posted two replies and then stopped on a later click said both replies may still be in their fields (#1317).
pub(super) const COMMITTED: &str =
    "This run sent these commits before it ended, each with what it entered in that commit's form:";

/// Said of a commit the run sent and then ended before the next page showed whether it was taken.
pub(super) const UNSEEN: &str = "the run ended before the page showed whether it was taken";

/// What a clicked option, box or switch is said to have left when the page changed without any field reporting a
/// new value, checked or selected state, as a select that shows its choice only in its label does.
pub(super) const UNREPORTED: &str = "clicked, but no field on the page reports what it now holds";

/// The values the latest step, a commit, sent: what its form held as it went, each field's latest fill as
/// `changed_fields` counts it (a fill a later fill replaced is not sent). A secret is its marker, not a value the page
/// could show, so it is left out. Empty when the step is no commit, or reports no form, as `changed_fields` sends none
/// of a form-less field either.
pub(super) fn sent_by_last(history: &[crate::policy::HistoryEntry]) -> Vec<String> {
    if !history.last().is_some_and(|last| last.form.is_some()) {
        return Vec::new();
    }
    let (committed, _) = walk(history, true);
    committed
        .last()
        .filter(|commit| commit.index + 1 == history.len())
        .map(|commit| commit.typed.iter().filter(|text| *text != "<secret>").cloned().collect())
        .unwrap_or_default()
}

/// A field's latest state: the step that directly targeted it, what it was left holding as recorded, and the text a
/// fill typed.
type Left = (Option<usize>, String, Option<String>);

/// Each field of a form, as the steps left it.
type Fields<'a> = IndexMap<(Option<&'a crate::policy::Form>, &'a str), Left>;

/// A commit among the executed steps, and what it sent from its own form.
struct Sent {
    index: usize,
    line: String,
    typed: Vec<String>,
}

/// Each commit the executed steps sent, with what it entered in its form, and the fields left changed after them.
/// `latest_sent` counts the latest step as a commit even before it records one: the step being noted is the commit.
fn walk(history: &[crate::policy::HistoryEntry], latest_sent: bool) -> (Vec<Sent>, Fields<'_>) {
    // Each field's latest value, with its form and the step that directly targeted it.
    let mut changed = Fields::new();
    let mut committed = Vec::new();
    for (index, entry) in history.iter().enumerate().filter(|(_, entry)| entry.outcome == StepOutcome::Executed) {
        let form = entry.form.as_ref();
        let mut put = |form, field, left, was_target: bool, typed| {
            let key = (form, field);
            changed.shift_remove(&key);
            changed.insert(key, (was_target.then_some(index), left, typed));
        };
        match (entry.operation, &entry.text, entry.target.as_deref()) {
            (Some(Operation::Fill | Operation::Select), Some(text), Some(target)) => {
                put(form, target, text::repr(text), true, Some(text.clone()))
            }
            _ => entry.set.iter().for_each(|field| {
                put(field.form.as_ref(), field.label.as_str(), field.value.clone(), field.was_target, None);
            }),
        }
        let last = latest_sent && index + 1 == history.len();
        let Some(commit) = entry.commit.or(last.then_some(crate::policy::Commit::Taken)) else { continue };
        let step = match (entry.operation, entry.target.as_deref()) {
            (Some(operation), Some(target)) => format!("{operation} {}", text::repr(target)),
            (Some(operation), None) => operation.to_string(),
            (None, _) => "a step".to_string(),
        };
        let mut entered = Vec::new();
        let mut typed = Vec::new();
        changed.retain(|(from, field), (by, left, text)| {
            let sent = *from == form && (form.is_some() || *by == Some(index));
            if sent {
                entered.push(format!("{field}: {left}"));
                typed.extend(text.clone());
            }
            !sent
        });
        let mut line = format!("- {step}");
        if commit == crate::policy::Commit::Sent {
            line += &format!(" ({UNSEEN})");
        }
        if !entered.is_empty() {
            line += &format!(", with {}", entered.join("; "));
        }
        committed.push(Sent { index, line, typed });
    }
    (committed, changed)
}

/// What a run's executed steps did to the page: each commit it sent, as [`COMMITTED`] says it, with what it entered in
/// the commit's own form, then the fields left changed, the latest change to each, as [`CHANGED`] says it: text typed
/// or an option chosen, quoted as recorded (a secret by its marker), and what a click left in each field it changed, as
/// the page read it after the click. A commit sends only its own form, as the page reports it, so a field of another
/// form stays among the changed fields. Without a form, only the committing control's own change is sent.
pub(super) fn changed_fields(history: &[crate::policy::HistoryEntry]) -> Option<String> {
    let (committed, changed) = walk(history, false);
    let committed = (!committed.is_empty()).then(|| {
        let lines: Vec<&str> = committed.iter().map(|commit| commit.line.as_str()).collect();
        format!("{COMMITTED}\n{}", lines.join("\n"))
    });
    let changed = (!changed.is_empty()).then(|| {
        let lines: Vec<String> =
            changed.iter().map(|((_, field), (_, left, _))| format!("- {field}: {left}")).collect();
        format!("{CHANGED}\n{}", lines.join("\n"))
    });
    match (committed, changed) {
        (Some(committed), Some(changed)) => Some(format!("{committed}\n\n{changed}")),
        (committed, changed) => committed.or(changed),
    }
}

/// What the answer of a run that stopped with a step of its task undone says first: what it read can show what was
/// asked for, and without this a run that never pressed the keys its task named answered that the saved description
/// matched, as if the task were done (#937).
pub(super) fn undone_notice(step: &str) -> String {
    format!(
        "The task step {step:?} was not carried out, so this answer reports what was read, not that the task was done."
    )
}

/// The error of a run whose finish check found a step the site does not allow; the answer names the step.
pub(super) const REFUSED: &str = "A step the task asks for was not carried out because the site does not allow it, as the page or the recent actions show. The answer reports what was and was not done.";

/// What a task carried out read once its last step that changes the site was taken: the outcome it reports. What was
/// read before it was kept for those steps, such as a value read on one page and entered on another, and answering with
/// it reported a write task's start page, "Save: disabled", the disabled Save button beside the field it was about to
/// change (#939). A fact drawn from other facts holds what they quote: it is kept when every quote it rests on was
/// read after that step. A read that joined two spans of "hello" into one answering fact had no quote of its own, was
/// dropped, and a run asked to write "hello" and read it back ended `complete` with no answer (#1343).
pub(super) fn outcome_notes(state: &RunState) -> Notes {
    let taken = state.history.iter().filter(|entry| entry.changed_site()).count();
    let notes = &state.notes;
    let after = |evidence: &Evidence| notes.steps_taken(evidence) == Some(taken);
    let sources = notes.evidence();
    let keep: HashSet<String> = notes
        .facts_by_id()
        .iter()
        .filter(|(key, fact)| match &fact.evidence {
            Some(evidence) => after(evidence),
            None => {
                let quotes: Vec<&Evidence> =
                    notes.expand_evidence_ids([key.as_str()]).iter().filter_map(|id| sources.get(id)).collect();
                !quotes.is_empty() && quotes.into_iter().all(after)
            }
        })
        .map(|(key, _)| key.clone())
        .collect();
    let mut outcome = notes.clone();
    outcome.retain(|key, _| keep.contains(key));
    outcome
}

/// The answer's notes and each schema field cite independently; the same read is one citation, its latest.
/// `notes` are the reads the run holds beyond those cited: a read the answer did not select can still be the later
/// capture of one it did.
pub(super) fn one_citation_per_quote(evidence: Vec<Evidence>, notes: &Notes) -> Vec<Evidence> {
    let known: Vec<Evidence> = evidence.iter().cloned().chain(crate::retrieval::noted_evidence(notes)).collect();
    crate::retrieval::latest_reads(evidence, |e| Some(e.clone()), &known, |e| notes.record_of(e).map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::one_citation_per_quote;
    use crate::memory::Notes;

    #[test]
    fn the_same_words_read_again_are_cited_as_of_their_latest_read() {
        let read = |sha: &str, start: u32, at: &str| {
            serde_json::from_value(json!({
                "source_id": "main/:76", "url": "https://example.test/#/edit", "frame_id": null, "captured_at": at,
                "capture_sha256": sha, "start": start, "end": start + 14, "quote": "Save: disabled",
            }))
            .unwrap()
        };
        let cited = one_citation_per_quote(
            vec![
                read("before-edit", 17198, "2026-11-21T20:29:37Z"),
                read("after-reload", 17234, "2026-11-21T20:30:12Z"),
            ],
            &Notes::default(),
        );
        assert_eq!(cited.len(), 1);
        assert_eq!((cited[0].capture_sha256.as_str(), cited[0].start), ("after-reload", 17234));
    }

    #[test]
    fn an_older_capture_appended_after_a_newer_read_does_not_replace_it() {
        let read = |sha: &str, start: u32, at: &str| {
            serde_json::from_value(json!({
                "source_id": "main/:76", "url": "https://example.test/#/edit", "frame_id": null, "captured_at": at,
                "capture_sha256": sha, "start": start, "end": start + 14, "quote": "Save: disabled",
            }))
            .unwrap()
        };
        let cited = one_citation_per_quote(
            vec![
                read("after-reload", 17234, "2026-11-21T20:30:12Z"),
                read("before-edit", 17198, "2026-11-21T20:29:37Z"),
            ],
            &Notes::default(),
        );
        assert_eq!(cited.len(), 1);
        assert_eq!((cited[0].capture_sha256.as_str(), cited[0].start), ("after-reload", 17234));
    }

    #[test]
    fn identical_quotes_in_one_capture_keep_distinct_source_spans() {
        let read = |source_id: &str, start: u32| {
            serde_json::from_value(json!({
                "source_id": source_id, "url": "https://example.test/records", "frame_id": null,
                "captured_at": "2026-11-21T20:30:12Z", "capture_sha256": "same-capture",
                "start": start, "end": start + 3, "quote": "GBP 5",
            }))
            .unwrap()
        };
        let cited = one_citation_per_quote(vec![read("record-a", 10), read("record-b", 30)], &Notes::default());
        assert_eq!(cited.len(), 2);
        assert_eq!(
            cited.iter().map(|item| (item.source_id.as_str(), item.start)).collect::<Vec<_>>(),
            [("record-a", 10), ("record-b", 30)]
        );
    }
}
