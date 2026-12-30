//! How a run ends: the driver calls done, and the answer is what it quoted, each quote found in what was read.

use fastbrowse_core::llm::LLMError;
use fastbrowse_core::models::{Decider, Evidence, Operation, RunResult, Status, StepOutcome, UntilCheck};
use fastbrowse_core::page::Observation;
use fastbrowse_core::py::text;
use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::helpers::{unsent_fact, unsent_fields};
use super::notice::Notice;
use super::state::{FailureCause, OutputIntent, RunState, SiteFailure, Step, Stop};
use super::{Agent, Outcome};
use std::collections::HashSet;

use crate::memory::{Fact, Notes};
use crate::retrieval::{Screenshot, WrittenAnswer, compose_answer, draft_answer, written_answer};

/// The stop of a run that finished on a page asking to sign in before it shows what the task asks for (#1582).
fn sign_in_wall() -> Stop {
    Stop::new(
        Status::NeedsLogin,
        "Finish/sign-in-wall",
        "The page asks to sign in before it shows what the task asks for.",
    )
}

impl Agent {
    /// A done refused on a sign-in wall ends the run there: no answer is to be rewritten, and the page the run stands
    /// on is what the caller has to act on (#1582).
    pub(super) async fn stop_at_wall(&self, state: &mut RunState, observation: &Observation) -> Step {
        match self.signin_required(state, observation).await? {
            true => Err(sign_in_wall().into()),
            false => Ok(()),
        }
    }

    /// Refuse a done for `reason` and tell the driver why, in those words. The driver plans again from it: the run
    /// goes on until it finishes, gives up or spends its budget. Actions queued behind the done were planned on the
    /// belief that it would end the run, so they are dropped.
    pub(super) fn refuse(&self, state: &mut RunState, reason: Notice) {
        state.chat.queue.clear();
        state.chat.refused = Some(reason.clone());
        state.chat.notices.push(Notice::new().rule("done was refused: ").then(reason));
    }

    /// Tell the driver what code's checks found against a done's values. The done is not refused: sent again with
    /// those values, its answer stands.
    fn advise(&self, state: &mut RunState, findings: &str) {
        let notice = Notice::new().rule("done is not refused, and its answer stands. Code checked it and found: ");
        state.chat.notices.push(notice.quoted(self, findings).rule(
            " Check each claim named here against the page text you saw, then send done, quoting the passages each \
             claim rests on: as it is where the page bears it out, corrected where it does not. A value you change is \
             checked again when its claim has a tally.",
        ));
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

    /// What the task wants back, or a handoff to a browser when it wants the rendered page's pixels and the page is
    /// served over HTTP, which has none. The run asks it before its first step: the answer is the task judgments the
    /// run already holds, and a fetched step taken first only ended in this handoff.
    pub(super) async fn intent_the_page_can_serve(&self, state: &mut RunState) -> Step<OutputIntent> {
        let intent = self.output_intent(state).await?;
        if intent.attaches_screenshot() && self.page.over_http() {
            return Err(self
                .page
                .needs_browser("The requested output needs a screenshot of the rendered page.".into())
                .into());
        }
        Ok(intent)
    }

    /// The final result of a DONE, or None when the caller's `until` sends the loop back to work.
    pub(super) async fn finish(
        &self,
        state: &mut RunState,
        observation: &Observation,
        until: Option<&UntilCheck>,
    ) -> Step<Option<RunResult>> {
        // A form filled and left unsent is an ending of its own when that is where the task said to stop and ask.
        if let Some(unsent) = unsent_fact(&unsent_fields(&state.history, observation))
            && self.stops_to_confirm(state, observation).await?
        {
            return Err(Stop::new(Status::NeedsInput, "Confirm/unsent-form", unsent).into());
        }
        let intent = self.intent_the_page_can_serve(state).await?;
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
        // A caller's record is what such a run hands back, so a done whose data was accepted has done what it can by
        // reading: refused here, a run asked to "open the page and fill the record" was refused every done and stalled.
        if !acted && state.chat.data.is_none() && matches!(intent, OutputIntent::CarriedOut) {
            // What was read did not do it, so it answers nothing yet.
            state.notes.forget_reads();
            self.refuse(state, Notice::new().rule(reason));
            return Ok(None);
        }
        // Whether the task's steps were carried out is the driver's call: it sees each page and what its actions did.
        // A page served as a 5xx reply to what the run sent is not its outcome, whatever it says: code knows the status,
        // and Jev, asked whether a "Thank you, your message has been sent" page served with 503 reports a failure,
        // answered 0.50, so the run completed on it. Nor is it the outcome once the run has left it: a run opened the
        // form again, which loaded with 200, and completed quoting nothing but that page (#1947). A page found elsewhere
        // showing the result is still judged.
        let rests_on_failed_reply = state.chat.rests_on_failed_reply;
        let send_failed = state.send_failed();
        // A later send that went through leaves no failure standing, and is not shown by the page of the one that failed.
        if rests_on_failed_reply && !send_failed {
            self.refuse(
                state,
                Notice::new().rule(
                    "A claim or field in it cites only a page the site served as a failure in reply to an earlier send, \
                     which does not show what the task asks for done. Cite a page that shows the result of the send \
                     that went through, or leave that claim out.",
                ),
            );
            return Ok(None);
        }
        let failed_reply = rests_on_failed_reply || (send_failed && state.on_failed_reply(observation));
        let site_failed = failed_reply || self.site_failed(state, observation).await?;
        // A page reporting that the site failed is not where the task ends: the failure can clear, so the run is sent
        // back to retry it, or to give up, rather than complete on an error panel.
        let here = state.site_failure.as_ref().filter(|failure| failure.url == observation.url);
        if site_failed {
            // A failed send stands wherever the run is now: looking for its result elsewhere and finding another failure
            // does not make sending it again safe.
            if !send_failed && here.is_none_or(|failure| failure.cause == FailureCause::Reported) {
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
            let reason = if !send_failed && state.built_address(&observation.url) {
                // A 404 at an address the driver made up says the address may be wrong, not that the site failed; told
                // to reload it, the driver opened the same one three times.
                "The page reports a failure, but this address is one the run built itself: the task did not write it \
                and no page the run was shown linked to it, so the address may be what is wrong, not the site. Go back \
                to an address the task or a page gave and carry on from there, or give up."
            } else if send_failed {
                "The site's reply to what the run sent reports a failure, so the task is not done and whether it went \
                through is unknown: sending it again can make it twice. Look for its result where the site shows it and \
                quote that, with no claim or field citing only that reply, or, when it is nowhere to see, give_up as \
                site_failed: a sign-in or other wall met while looking for it does not change that the site's failure is \
                what stops the task."
            } else {
                "The page reports that the site failed to deliver what was asked, so the task is not done from this page: \
                open the page again with goto(its address), which loads it afresh, repeat the action that led to it, go \
                back to a page that loaded and finish from there with what the run did, or give up."
            };
            self.refuse(state, Notice::new().rule(reason));
            return Ok(None);
        }
        if here.is_some_and(|failure| failure.cause == FailureCause::Reported) {
            state.site_failure = None;
        }
        // Ending on a failed page with nothing read is that failure, not a finished task.
        if state.notes.facts().is_empty()
            && let Some(failure) = state.site_failure.as_ref().filter(|failure| failure.url == observation.url)
        {
            return Err(failure.stop().into());
        }
        // The run's own text, still in the field it typed it into, shows what was typed and not that the site took it. A
        // run whose save the site refused twice ended complete citing its replacement in the open editor, while the
        // posted message kept its old words (#1840). Code knows whose text a quote is; Jev says whether the task wants
        // more than the typing.
        if let Some(reason) = self.undelivered(state, observation).await? {
            self.stop_at_wall(state, observation).await?;
            self.refuse(state, reason);
            return Ok(None);
        }
        // A drawn page's answer may be only in its pixels, so it is read before the run treats "nothing read" as a
        // step short of the answer. Without this the run recovers on a page whose answer is in the image it shows.
        if intent != OutputIntent::Image {
            self.read_drawn_page(state, observation).await?;
        }
        // DONE on nothing that answers, when the task wants to be told something, is a step short of the answer. Notes
        // can hold facts that answer nothing, such as the link a page offered the steps, and no answer is drafted from
        // them: DONE there ended a run complete with no answer (#1174).
        // A caller's record that states no value (an empty object, only nulls) is a complete answer with nothing to
        // quote: a value it did state was cited at done.
        if !state.notes.answered()
            && !state.compose
            && !state.chat.data.as_ref().is_some_and(states_nothing)
            && matches!(intent, OutputIntent::Text | OutputIntent::TextAndImage)
        {
            self.stop_at_wall(state, observation).await?;
            self.refuse(state, Notice::new().rule(UNANSWERED));
            return Ok(None);
        }
        let Some(result) = Box::pin(self.conclude_attempt(state, observation)).await? else {
            return Ok(None);
        };
        let reached = match until {
            // The embedder is shown the address as events show it: its credentials and secrets masked (#1381).
            Some(until) => until(observation.url.clone()).await,
            None => true,
        };
        if reached {
            // Asked last, after every wait above: a file can land during any of them.
            return Ok((!self.hold_for_downloads(state, "done")).then_some(result));
        }
        let reason = "The caller's until condition failed on this page.";
        state.history.push(crate::policy::HistoryEntry {
            effect: Some(reason.to_string()),
            ..crate::policy::HistoryEntry::new(Some(Operation::Done), None, StepOutcome::Failed, false)
        });
        self.record_failure(state, observation, Operation::Done, reason, None, None, None, Decider::Code).await?;
        Ok(None)
    }

    /// Why a done rests on text the run typed and left in a field, when the task wants that field's text taken by the
    /// site: one of its claims quotes nothing else, no action has sent what was typed, or, when it quotes no page text
    /// but such drafts, a field still holds it. None when every claim quotes other page text, or the task wants no more
    /// than the typing.
    async fn undelivered(&self, state: &mut RunState, observation: &Observation) -> Step<Option<Notice>> {
        const TYPED: &str = "text this run typed, still in its field, which shows what was typed and not that the site \
            took it.";
        let mut quotes_page = false;
        // A field can rest on each check below, and is put to Jev once.
        let mut asked = HashSet::new();
        if let Some(cited) = state.chat.rests_on_typing.clone() {
            if cited.typed_by.is_empty() {
                return Ok(None);
            }
            quotes_page = cited.quotes_page;
            let why = Notice::new().rule("it rests on ").rule(TYPED);
            let fields = typed_into(state, cited.typed_by);
            if let Some(refusal) = self.wanted_more(state, observation, &mut asked, fields, why).await? {
                return Ok(Some(refusal));
            }
        }
        // Data holding a value cites it, so a done that quotes nothing states none.
        let unsent = unsent_fields(&state.history, observation);
        if let Some(fact) = unsent_fact(&unsent) {
            let why = Notice::new().quoted(self, &fact);
            if let Some(refusal) = self.wanted_more(state, observation, &mut asked, unsent, why).await? {
                return Ok(Some(refusal));
            }
        }
        // A click after the typing is no sign the site took it: a refused save leaves the field as typed.
        if quotes_page || !state.notes.has_typing() {
            return Ok(None);
        }
        let capture = self.capture(observation).await?;
        let controls = capture.blocks.iter().filter_map(|block| block.control_context.as_ref());
        let held: Vec<usize> = controls.flat_map(|control| state.notes.typing_held(control)).collect();
        let why = Notice::new().rule("a field still holds ").rule(TYPED);
        let fields = typed_into(state, held);
        self.wanted_more(state, observation, &mut asked, fields, why).await
    }

    /// `why` as a refusal naming the first of `fields` whose text the task wants the site to take; None when it wants
    /// none taken.
    async fn wanted_more(
        &self,
        state: &mut RunState,
        observation: &Observation,
        asked: &mut HashSet<String>,
        fields: Vec<String>,
        why: Notice,
    ) -> Step<Option<Notice>> {
        for field in fields {
            if !asked.insert(field.clone()) {
                continue;
            }
            if self.asks_to_deliver(state, observation, &field).await? {
                return Ok(Some(
                    why.rule(" The task asks for more than typing it into ").quoted(self, &text::repr(&field)).rule(
                        ". Carry out what is left, then quote where the site shows it took the text, such as its \
                         notice, the published text, or the page opened again; or give_up when the site does not take it.",
                    ),
                ));
            }
        }
        Ok(None)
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
            match crate::retrieval::read_image(&*self.llm, &self.model_task(state), png.clone(), Some(&state.ledger))
                .await
            {
                Ok(reading) => reading,
                Err(crate::error::AgentError::Llm(LLMError::Unconfigured)) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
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
            let id = crate::memory::fact_id(&fact);
            state.notes.add(fact);
            state.chat.sources.push(super::driver::Source::Added(vec![state.notes.note_id(&id)]));
            state.compose = true;
        } else {
            state.unanswered_images.insert(image);
        }
        Ok(())
    }

    /// The result of a done the checks before it let through, or None when the answer it makes is refused.
    pub(super) async fn conclude_attempt(
        &self,
        state: &mut RunState,
        observation: &Observation,
    ) -> Step<Option<RunResult>> {
        let intent = self.output_intent(state).await?;
        if intent != OutputIntent::Image {
            self.read_drawn_page(state, observation).await?;
        }
        let evidence: Vec<Evidence> = state.notes.facts().iter().filter_map(|fact| fact.evidence.clone()).collect();
        let reports = intent != OutputIntent::CarriedOut;
        // Data is the result whatever the answer shows, so a field Jev judged to need a tally is checked against the
        // claims' tallies even where no written answer is worked out: a task asking for a screenshot or an action
        // shipped a lowest price of $489 its claim's tally worked out as $476.
        let data_advice = match state.chat.answer.clone().filter(WrittenAnswer::checks_data) {
            Some(written) if matches!(intent, OutputIntent::Image | OutputIntent::CarriedOut) => {
                let (notes, task, ledger) = (state.notes_to_compose(), self.model_task(state), state.ledger.clone());
                let steps = self.run_record(state);
                let checked =
                    written_answer(&*self.jev, &*self.llm, &task, &written, &notes, Some(&ledger), false, &steps);
                let checked = match self.trace.phase("tally", checked).await {
                    Ok(checked) => checked,
                    Err(crate::error::AgentError::Llm(LLMError::Unconfigured)) => {
                        self.refuse(
                            state,
                            Notice::new().rule(
                                "no LLM is configured to compute tallies for this answer; supply direct cited claims or configure an LLM.",
                            ),
                        );
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                checked.advice
            }
            _ => None,
        };
        let answered = if intent == OutputIntent::Image {
            None
        } else if intent == OutputIntent::CarriedOut {
            // A task that asks to be told nothing is answered by what was read: writing it up cost a task to open a
            // page 1 to 4.5 seconds of composing (#910).
            draft_answer(&outcome_notes(state))
        } else if let Some(written) = state.chat.answer.clone() {
            // The driver wrote the answer from the pages it walked, so it stands as written, with no composer. Its
            // tallies are worked out against every note a composer is given: against every note, a count over pages 2
            // to 3 took in the records of page 1, read whole on the way.
            let (notes, task, ledger) = (state.notes_to_compose(), self.model_task(state), state.ledger.clone());
            let steps = self.run_record(state);
            let answer =
                written_answer(&*self.jev, &*self.llm, &task, &written, &notes, Some(&ledger), reports, &steps);
            let answer = match self.trace.phase("tally", answer).await {
                Ok(answer) => answer,
                Err(crate::error::AgentError::Llm(LLMError::Unconfigured)) => {
                    self.refuse(
                        state,
                        Notice::new().rule(
                            "no LLM is configured to compute tallies for this answer; supply direct cited claims or configure an LLM.",
                        ),
                    );
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            Some(answer)
        } else if state.compose {
            let (notes, task, ledger) = (state.notes_to_compose(), self.model_task(state), state.ledger.clone());
            let steps = self.run_record(state);
            let screenshot = self.screenshot(intent);
            let composed =
                compose_answer(&*self.jev, &*self.llm, &task, &notes, Some(&ledger), reports, screenshot, &steps);
            let composed = match self.trace.phase("compose", composed).await {
                Ok(composed) => composed,
                Err(crate::error::AgentError::Llm(LLMError::Unconfigured)) => {
                    self.refuse(
                        state,
                        Notice::new().rule(
                            "no LLM is configured to compose an answer from notes; supply cited claims in `answer` or configure an LLM.",
                        ),
                    );
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            Some(composed)
        } else {
            draft_answer(&state.notes)
        };
        // Each problem goes back to the driver as a refused done, with the fact it needs to fix it: ended as a status
        // of its own instead, a run whose driver could have read on or rewritten the claim was over.
        // A task that wants to be told something is not done on facts none of which answers it: such a run ended
        // `complete` with no answer (#1343).
        let unanswered = answered.is_none()
            && !state.chat.data.as_ref().is_some_and(states_nothing)
            && matches!(intent, OutputIntent::Text | OutputIntent::TextAndImage);
        if unanswered {
            self.stop_at_wall(state, observation).await?;
            self.refuse(state, Notice::new().rule(UNANSWERED));
            return Ok(None);
        }
        // Code's checks of the driver's values are advice, told once for the same values: a code gate that refused them
        // had the driver copy code's count over its own right one (#1764), and with one notice a run, a wrong count
        // changed to another wrong one shipped unchecked.
        let checked = answered.as_ref().and_then(|answer| answer.advice.clone()).or(data_advice);
        let advice = [checked, state.chat.unchecked.clone()]
            .into_iter()
            .flatten()
            .reduce(|checked, unchecked| format!("{checked} {unchecked}"));
        let values = state.chat.answer.as_ref().map(WrittenAnswer::worked_values).unwrap_or_default();
        let advice = advice.filter(|_| !state.chat.advised.contains(&values));
        let problem = answered.as_ref().and_then(|answer| answer.problem.clone());
        if problem.is_some() || advice.is_some() {
            self.stop_at_wall(state, observation).await?;
        }
        if let Some(problem) = problem {
            // An answer that fails its checks on the page the site failed is that failure: a DONE on a 404 that read
            // only "Not Found" is refused for "no supported claims", naming nothing of the 404.
            if let Some(failure) = state.site_failure.as_ref().filter(|failure| failure.url == observation.url) {
                return Err(failure.stop().into());
            }
            // Advice waits for an answer that passes: told beside a refusal that its answer stands, the driver is told
            // both to rewrite it and to send it again.
            self.refuse(state, Notice::new().quoted(self, &problem).rule(" Rewrite the answer."));
            return Ok(None);
        }
        if let Some(advice) = advice {
            state.chat.queue.clear();
            state.chat.advised.insert(values);
            self.advise(state, &advice);
            return Ok(None);
        }
        let mut answer_text = None;
        let mut citations = Vec::new();
        if let Some(composed) = answered {
            let (text, cited) = self.public_answer(&composed);
            answer_text = (!text.is_empty()).then_some(text);
            citations = cited;
        }
        // The driver's record, checked against the caller's schema when its done was accepted.
        let data = state.chat.data.clone().unwrap_or(Value::Null);
        let outcome = Outcome {
            answer: answer_text,
            data,
            evidence: one_citation_per_quote(evidence, &state.notes),
            citations,
            ..Outcome::default()
        };
        if let Some(observed) = self.observed() {
            self.observe_if_changed(&observed).await?;
        }
        let result = self.result(Some(state), &state.ledger.clone(), Status::Complete, outcome);
        Ok(Some(self.ending_frame(result, intent.attaches_screenshot()).await))
    }
}

pub(super) const UNANSWERED: &str =
    "Nothing quoted so far answers the task, so it is not done: done's answer quotes the page text that answers it.";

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

/// The field each of `steps`, counted as `steps_changing_site` counts them, typed into.
fn typed_into(state: &RunState, steps: Vec<usize>) -> Vec<String> {
    let taken: Vec<_> = state.history.iter().filter(|entry| entry.changed_site()).collect();
    steps.into_iter().filter_map(|step| taken.get(step.checked_sub(1)?)?.target.clone()).collect()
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

/// Each commit the executed steps sent, with what it entered in its form, and the fields left changed after them, by a
/// failed fill that left text too.
/// `latest_sent` counts the latest step as a commit even before it records one: the step being noted is the commit.
fn walk(history: &[crate::policy::HistoryEntry], latest_sent: bool) -> (Vec<Sent>, Fields<'_>) {
    // Each field's latest value, with its form and the step that directly targeted it.
    let mut changed = Fields::new();
    let mut committed = Vec::new();
    for (index, entry) in history
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.outcome == StepOutcome::Executed || entry.left_text.is_some())
    {
        let form = entry.form.as_ref();
        let mut put = |form, field, left, was_target: bool, typed| {
            let key = (form, field);
            changed.shift_remove(&key);
            changed.insert(key, (was_target.then_some(index), left, typed));
        };
        match (entry.operation, entry.entered(), entry.target.as_deref()) {
            (Some(Operation::Fill | Operation::Select), Some(text), Some(target)) => {
                put(form, target, text::repr(text), true, Some(text.to_string()))
            }
            _ => entry.set.iter().for_each(|field| {
                put(field.form.as_ref(), field.label.as_str(), field.value.clone(), field.was_target, None);
            }),
        }
        let last = latest_sent && index + 1 == history.len() && entry.outcome == StepOutcome::Executed;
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

/// What a task carried out read once its last step that changes the site was taken: the outcome it reports. What was
/// read before it was kept for those steps, such as a value read on one page and entered on another, and answering with
/// it reported a write task's start page, "Save: disabled", the disabled Save button beside the field it was about to
/// change (#939). A fact drawn from other facts holds what they quote: it is kept when every quote it rests on was
/// read after that step. A read that joined two spans of "hello" into one answering fact had no quote of its own, was
/// dropped, and a run asked to write "hello" and read it back ended `complete` with no answer (#1343).
pub(super) fn outcome_notes(state: &RunState) -> Notes {
    let taken = state.steps_changing_site();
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

/// Whether a record holds no value: null, an object of such, or an empty list. A value it holds is a claim about the
/// page, so it cites a quote; one it lacks has nothing to cite.
pub(super) fn states_nothing(record: &Value) -> bool {
    match record {
        Value::Null => true,
        Value::Object(fields) => fields.values().all(states_nothing),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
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
