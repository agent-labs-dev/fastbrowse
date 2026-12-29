//! Turn-by-turn externally driven browser session built on the same gates, observation, dispatch, and completion
//! machinery as [`Agent::run`].

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastbrowse_clients::validation::{Lines, jev_spend};
use fastbrowse_core::models::{
    BudgetResource, BudgetStop, FailureKind, Operation, RunResult, Status, StepOutcome, UntilCheck,
};
use fastbrowse_core::output_schema::OutputModel;
use fastbrowse_core::page::{BrowserError, Observation};
use fastbrowse_core::protocol::{
    SessionActResult, SessionAction, SessionActionOutcome, SessionClaim, SessionDataCite, SessionDoneResult,
    SessionGiveUpResult, SessionGiveUpStatus, SessionOpenResult, SessionPage, SessionRanAction, SessionStopReason,
};
use fastbrowse_core::schema::Schema;
use fastbrowse_core::telemetry::{BudgetExceeded, Ledger};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::driver::{Act, TerminalAct};
use super::notice::Notice;
use super::state::{Flow, RunState};
use super::{
    Agent, RunOptions, blocked_without_browser, browsing_spend, finishing, out_of_browsing_time, over_spend, state,
    time_limit,
};
use crate::batches::Known;
use crate::error::AgentError;
use crate::policy::HistoryEntry;
use crate::retrieval::WrittenClaim;

/// An open browser session driven turn-by-turn by an external caller (for example Nebula's agent loop) while
/// fastbrowse owns observation, control numbering, secret resolution/redaction, Jev authorization, quote-checked
/// completion, budget accounting, and trace.
pub struct AgentSession {
    session_id: String,
    agent: Agent,
    state: Option<RunState>,
    ledger: Arc<Ledger>,
    deadline: Option<Instant>,
    output_schema: Option<Arc<OutputModel>>,
    until: Option<UntilCheck>,
    known: Arc<Known>,
    current_observation: Option<Observation>,
    terminal: Option<RunResult>,
}

impl AgentSession {
    /// Open a session: admit credentials, navigate to `options.start` if given, run startup task judgments, and return
    /// the initial masked [`SessionPage`].
    pub async fn open(
        agent: Agent,
        session_id: String,
        task: &str,
        options: RunOptions,
    ) -> Result<(Self, SessionOpenResult), AgentError> {
        agent.admit(task, &options, None)?;
        // Keep `session_id` verbatim once admitted so a mid-session secret never corrupts the correlation id.
        agent.redactor().keep(&session_id);
        let ledger =
            options.ledger.clone().unwrap_or_else(|| Arc::new(Ledger::new(options.limits.clone().unwrap_or_default())));
        let began = Instant::now();
        ledger.set_started(Some(began));
        let deadline = ledger.limits.max_seconds.map(|seconds| began + Duration::from_secs_f64(seconds));
        {
            let mut seen = agent.seen();
            seen.artifact_start = agent.page.artifacts().len();
            seen.download_start = agent.page.downloads().len();
            seen.screenshot_artifacts.clear();
            seen.screenshot_attempts.clear();
        }
        if options.start.as_deref().is_some_and(|start| agent.redactor().holds_images_from(Some(start))) {
            agent.page.withhold_frames(true);
        }
        let known = Arc::new(Known::default());
        let mut session = Self {
            session_id: session_id.clone(),
            agent,
            state: None,
            ledger: ledger.clone(),
            deadline,
            output_schema: options.output_schema.clone(),
            until: options.until.clone(),
            known: known.clone(),
            current_observation: None,
            terminal: None,
        };
        let opening = options.start.clone();
        let opened = run_scoped(session.known.clone(), session.ledger.clone(), session.deadline, async {
            let open = async {
                if let Some(url) = opening.as_deref() {
                    session.agent.trace.phase("open", session.agent.page.navigate(url, None)).await?;
                }
                Ok::<_, Flow>(())
            };
            let prepare = async {
                let given = session.agent.mask(&state::with_inputs(task, &options.inputs));
                let judgments = session.agent.task_judgments(&given, &session.agent.mask(task), &ledger).await?;
                let mut run_state = RunState::new(
                    task.to_string(),
                    options.inputs.clone(),
                    options.attachments.clone(),
                    options.authorization.clone().unwrap_or_default(),
                    ledger.clone(),
                );
                run_state.dates = judgments.dates;
                run_state.output_answers = judgments.output;
                run_state.prohibits = judgments.prohibits;
                run_state.raw_context = options.context.clone();
                run_state.caller_start = opening.clone();
                run_state.started_url = opening.clone();
                run_state.chat.record = options.output_schema.as_deref().cloned();
                Ok::<_, Flow>(run_state)
            };
            let (navigated, prepared) = tokio::join!(open, prepare);
            navigated?;
            let mut run_state = prepared?;
            session.agent.tell_page_ready().await;
            if let Some(url) = run_state.started_url.clone() {
                let landed = session.agent.page.address().await?;
                session.agent.learn_credentials([landed.as_str()]);
                run_state.opened = Some(HistoryEntry {
                    effect: Some(format!("went to {landed}")),
                    ..HistoryEntry::new(Some(Operation::Navigate), Some(&url), StepOutcome::Executed, true)
                });
                run_state.start_landing_url = Some(landed);
            }
            let observation = session.agent.observe_step(&mut run_state).await?;
            let page = session.agent.prepare_external_page(&mut run_state, &observation).await?;
            Ok::<_, Flow>((run_state, observation, page))
        })
        .await;
        match opened {
            Ok(Ok((run_state, observation, page))) => {
                session.state = Some(run_state);
                session.current_observation = Some(observation);
                let reply = session.redact_open(SessionOpenResult { session_id, page, terminal_result: None })?;
                Ok((session, reply))
            }
            Ok(Err(flow)) => {
                let result = session.finalize_flow(flow).await;
                let reply = session.redact_open(SessionOpenResult {
                    session_id,
                    page: SessionPage::default(),
                    terminal_result: Some(result),
                })?;
                Ok((session, reply))
            }
            Err(stop) => {
                let budget_result = session.budget_result(stop);
                let result = session.finalize_result(budget_result, false).await;
                let reply = session.redact_open(SessionOpenResult {
                    session_id,
                    page: SessionPage::default(),
                    terminal_result: Some(result),
                })?;
                Ok((session, reply))
            }
        }
    }

    /// Execute one or more browser actions in order through the same dispatch, gate, and page-change rules as
    /// `chat_loop`, stopping early on page change, refusal, screenshot, or a terminal condition.
    pub async fn act(&mut self, actions: Vec<SessionAction>) -> Result<SessionActResult, AgentError> {
        if self.terminal.is_some() {
            return Err(AgentError::Invalid("session has already ended".into()));
        }
        if actions.is_empty() {
            return Err(AgentError::Invalid("actions must not be empty".into()));
        }
        self.agent.learn_credentials_in(&json!(actions));
        let Some(mut observation) = self.current_observation.clone() else {
            return Err(AgentError::Invalid("session has no active page".into()));
        };
        let mut ran = Vec::new();
        let mut stop_reason = SessionStopReason::Completed;
        let mut stopped_at = None;
        let mut already_observed = false;
        let mut terminal_flow: Option<Flow> = None;

        let batch_outcome = run_scoped(self.known.clone(), self.ledger.clone(), self.deadline, async {
            let Some(state) = self.state.as_mut() else { return };
            state.chat.plan_from(&observation);
            // Bounds how far through `actions` the batch may proceed (shrinks when `drop_after_reads` drops
            // non-read actions planned behind leading reads).
            let mut end = actions.len();
            for (index, action) in actions.iter().enumerate() {
                if index >= end {
                    stop_reason = SessionStopReason::Refused;
                    stopped_at = Some(index);
                    break;
                }
                let mut act = Act::Action(action.clone());
                if index > 0 {
                    state.chat.queue = actions[index..end].iter().cloned().map(Act::Action).collect::<VecDeque<_>>();
                    match self.agent.observe_step(state).await {
                        Ok(next_obs) => {
                            observation = next_obs;
                            already_observed = true;
                        }
                        Err(flow) => {
                            stop_reason = SessionStopReason::Terminal;
                            stopped_at = Some(index);
                            terminal_flow = Some(flow);
                            break;
                        }
                    }
                    if state.chat.queue.is_empty() {
                        stop_reason = SessionStopReason::Refused;
                        stopped_at = Some(index);
                        break;
                    }
                    // A key planned behind typing comes back naming the field that now holds the text.
                    let Some(next) = state.chat.queued(&self.agent.redactor(), &observation) else {
                        stop_reason = SessionStopReason::PageChanged;
                        stopped_at = Some(index);
                        break;
                    };
                    act = next;
                }
                already_observed = false;
                let remaining_after = end.saturating_sub(index + 1);
                state.chat.queue = actions[index + 1..end].iter().cloned().map(Act::Action).collect::<VecDeque<_>>();
                let before_history = state.history.len();
                let before_notices = state.chat.notices.len();
                let before_reads = state.chat.reads.len();
                let before_redecided = state.redecided;
                let counted = state.ledger.state().steps;
                let dispatched = self
                    .agent
                    .dispatch(state, &observation, act, self.output_schema.as_deref(), self.until.as_ref())
                    .await;
                {
                    let mut ledger = state.ledger.state();
                    if ledger.steps == counted {
                        ledger.steps += 1;
                    }
                }
                match dispatched {
                    Ok(_) => {
                        let surviving = state.chat.queue.len();
                        let (outcome, early_stop) = classify_action(
                            action,
                            state,
                            before_history,
                            before_notices,
                            before_reads,
                            before_redecided,
                            remaining_after,
                        );
                        ran.push(SessionRanAction { index, action: action.clone(), outcome });
                        if let Some(reason) = early_stop {
                            stop_reason = reason;
                            stopped_at = Some(index);
                            break;
                        }
                        if surviving < remaining_after {
                            // `drop_after_reads` kept leading consecutive reads and truncated actions behind them.
                            end = index + 1 + surviving;
                        }
                    }
                    Err(flow) => {
                        stop_reason = SessionStopReason::Terminal;
                        stopped_at = Some(index);
                        terminal_flow = Some(flow);
                        break;
                    }
                }
            }
            if let Some(state) = self.state.as_mut() {
                state.chat.queue.clear();
                state.chat.judging = None;
            }
        })
        .await;

        if let Err(stop) = batch_outcome {
            let budget_result = self.budget_result(stop);
            let final_result = self.finalize_result(budget_result, false).await;
            return self.redact_act(SessionActResult {
                session_id: self.session_id.clone(),
                stop_reason: SessionStopReason::Terminal,
                stopped_at,
                ran,
                page: SessionPage::default(),
                terminal_result: Some(final_result),
            });
        }
        if let Some(flow) = terminal_flow {
            let final_result = self.finalize_flow(flow).await;
            return self.redact_act(SessionActResult {
                session_id: self.session_id.clone(),
                stop_reason: SessionStopReason::Terminal,
                stopped_at,
                ran,
                page: SessionPage::default(),
                terminal_result: Some(final_result),
            });
        }

        let refreshed = run_scoped(self.known.clone(), self.ledger.clone(), self.deadline, async {
            let Some(state) = self.state.as_mut() else {
                return Err(Flow::Agent(AgentError::Invalid("session has no active state".into())));
            };
            if !already_observed {
                observation = self.agent.observe_step(state).await?;
            }
            let page = self.agent.prepare_external_page(state, &observation).await?;
            Ok::<_, Flow>((observation, page))
        })
        .await;

        match refreshed {
            Ok(Ok((latest, page))) => {
                self.current_observation = Some(latest);
                self.redact_act(SessionActResult {
                    session_id: self.session_id.clone(),
                    stop_reason,
                    stopped_at,
                    ran,
                    page,
                    terminal_result: None,
                })
            }
            Ok(Err(flow)) => {
                let final_result = self.finalize_flow(flow).await;
                self.redact_act(SessionActResult {
                    session_id: self.session_id.clone(),
                    stop_reason: SessionStopReason::Terminal,
                    stopped_at,
                    ran,
                    page: SessionPage::default(),
                    terminal_result: Some(final_result),
                })
            }
            Err(stop) => {
                let budget_result = self.budget_result(stop);
                let final_result = self.finalize_result(budget_result, false).await;
                self.redact_act(SessionActResult {
                    session_id: self.session_id.clone(),
                    stop_reason: SessionStopReason::Terminal,
                    stopped_at,
                    ran,
                    page: SessionPage::default(),
                    terminal_result: Some(final_result),
                })
            }
        }
    }

    /// Propose completion with cited claims and optional structured data. A refused `done` keeps the session open
    /// (unless budget is exhausted) and returns the refusal notices on `page`; an accepted `done` (or terminal stop)
    /// finalizes the session.
    pub async fn done(
        &mut self,
        answer: Vec<SessionClaim>,
        numbered: bool,
        data: Option<Value>,
        cites: Vec<SessionDataCite>,
    ) -> Result<SessionDoneResult, AgentError> {
        if self.terminal.is_some() {
            return Err(AgentError::Invalid("session has already ended".into()));
        }
        self.agent.learn_credentials_in(&json!({ "answer": answer, "data": data, "cites": cites }));
        let mut parsed_claims = Vec::with_capacity(answer.len());
        let mut bad_claim: Option<String> = None;
        for claim in answer {
            let value = serde_json::to_value(&claim).map_err(|error| AgentError::Invalid(error.to_string()))?;
            match serde_json::from_value::<WrittenClaim>(value) {
                Ok(parsed) => parsed_claims.push(parsed),
                Err(error) => {
                    bad_claim = Some(error.to_string());
                    break;
                }
            }
        }
        let outcome = run_scoped(self.known.clone(), self.ledger.clone(), self.deadline, async {
            let Some(state) = self.state.as_mut() else {
                return Err(Flow::Agent(AgentError::Invalid("session has no active state".into())));
            };
            // Refresh observation before completion checks so `until`, quotes, and `final_url` see the live page
            // and budget limits are enforced identically to `chat_loop`.
            let observation = self.agent.observe_step(state).await?;
            if let Some(error) = bad_claim {
                state.chat.notices.push(
                    Notice::new().rule("done was refused: invalid claim: ").quoted(&self.agent, &error).rule("."),
                );
                state.ledger.state().steps += 1;
                check_budget(state)?;
                let page = self.agent.prepare_external_page(state, &observation).await?;
                return Ok(Err((observation, page)));
            }
            let act = Act::Terminal(TerminalAct::Done { answer: parsed_claims, numbered, data, cites });
            let counted = state.ledger.state().steps;
            let dispatched =
                self.agent.dispatch(state, &observation, act, self.output_schema.as_deref(), self.until.as_ref()).await;
            {
                let mut ledger = state.ledger.state();
                if ledger.steps == counted {
                    ledger.steps += 1;
                }
            }
            match dispatched? {
                Some(result) => Ok(Ok(result)),
                None => {
                    check_budget(state)?;
                    let page = self.agent.prepare_external_page(state, &observation).await?;
                    Ok(Err((observation, page)))
                }
            }
        })
        .await;
        match outcome {
            Ok(Ok(Ok(result))) => {
                let result = self.finalize_result(result, true).await;
                self.redact_done(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: true,
                    page: None,
                    result: Some(result),
                })
            }
            Ok(Ok(Err((latest, page)))) => {
                self.current_observation = Some(latest);
                self.redact_done(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: false,
                    page: Some(page),
                    result: None,
                })
            }
            Ok(Err(flow)) => {
                let result = self.finalize_flow(flow).await;
                self.redact_done(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: false,
                    page: None,
                    result: Some(result),
                })
            }
            Err(stop) => {
                let budget_result = self.budget_result(stop);
                let result = self.finalize_result(budget_result, false).await;
                self.redact_done(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: false,
                    page: None,
                    result: Some(result),
                })
            }
        }
    }

    /// End the session short of completion with `status` and `reason`.
    pub async fn give_up(
        &mut self,
        status: SessionGiveUpStatus,
        reason: String,
    ) -> Result<SessionGiveUpResult, AgentError> {
        if self.terminal.is_some() {
            return Err(AgentError::Invalid("session has already ended".into()));
        }
        self.agent.learn_credentials([reason.as_str()]);
        let Some(observation) = self.current_observation.clone() else {
            return Err(AgentError::Invalid("session has no active page".into()));
        };
        let outcome = run_scoped(self.known.clone(), self.ledger.clone(), self.deadline, async {
            let Some(state) = self.state.as_mut() else {
                return Err(Flow::Agent(AgentError::Invalid("session has no active state".into())));
            };
            // A give-up held for a file the run had not told of is sent again at once: this reply has no page to tell
            // it on, and the file is in the result.
            loop {
                let act = Act::Terminal(TerminalAct::GiveUp { status, reason: reason.clone() });
                let (schema, until) = (self.output_schema.as_deref(), self.until.as_ref());
                if let Some(result) = self.agent.dispatch(state, &observation, act, schema, until).await? {
                    return Ok(Some(result));
                }
            }
        })
        .await;
        let result = match outcome {
            Ok(Err(flow)) => self.finalize_flow(flow).await,
            Err(stop) => {
                let budget_result = self.budget_result(stop);
                self.finalize_result(budget_result, false).await
            }
            Ok(Ok(_)) => unreachable!("TerminalAct::GiveUp always stops via Flow"),
        };
        self.redact_give_up(SessionGiveUpResult { session_id: self.session_id.clone(), result })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn ledger(&self) -> &Arc<Ledger> {
        &self.ledger
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal.is_some()
    }

    pub fn terminal_result(&self) -> Option<&RunResult> {
        self.terminal.as_ref()
    }

    /// Finalize a session whose budget or deadline expired while idle between client turns, after the host already
    /// stopped the browser.
    pub async fn finalize_budget_stop(&mut self, stop: Option<BudgetExceeded>) -> Result<RunResult, AgentError> {
        if let Some(result) = self.terminal.clone() {
            return Ok(result);
        }
        let budget_result = self.budget_result(stop);
        let finalized = self.finalize_result(budget_result, false).await;
        let mut redacted = self.redact_typed(&finalized)?;
        redacted.final_frame = finalized.final_frame;
        self.terminal = Some(redacted.clone());
        Ok(redacted)
    }

    fn budget_result(&self, stop: Option<BudgetExceeded>) -> RunResult {
        let notes = self.state.as_ref().map(|state| state.notes.clone()).unwrap_or_default();
        match stop {
            None => {
                let limit = self.ledger.stated().max_seconds.unwrap_or_default();
                let mut result = self.agent.partial_result(
                    &notes,
                    self.state.as_ref(),
                    &self.ledger,
                    Status::BudgetExceeded,
                    Some(time_limit(limit)),
                    Some(BudgetStop { resource: BudgetResource::Seconds, limit }),
                );
                result.failure_kind = Some("Budget/seconds".into());
                result
            }
            Some(reached) => {
                let mut result = self.agent.partial_result(
                    &notes,
                    self.state.as_ref(),
                    &self.ledger,
                    Status::BudgetExceeded,
                    Some(reached.to_string()),
                    Some(reached.budget.clone()),
                );
                result.failure_kind = Some(reached.failure_kind());
                result
            }
        }
    }

    async fn finalize_flow(&mut self, flow: Flow) -> RunResult {
        if let Flow::Browser(BrowserError::NeedsBrowser(message)) = flow {
            let blocked = blocked_without_browser(self.agent.redact(&message));
            return self.finalize_result(blocked, false).await;
        }
        // Keep stop reporting (`composed_partial`, output-intent judgment) inside the same deadline and
        // `browser_reached` guard as `Agent::run` so a hung provider cannot hold the session past budget.
        let stopped = match run_scoped(
            self.known.clone(),
            self.ledger.clone(),
            self.deadline,
            Box::pin(async { self.agent.stopped(flow, self.state.as_mut(), &self.ledger).await }),
        )
        .await
        {
            Ok(stopped) => stopped,
            Err(stop) => self.budget_result(stop),
        };
        self.finalize_result(stopped, false).await
    }

    async fn finalize_result(&mut self, mut result: RunResult, mut loop_returned: bool) -> RunResult {
        let requested_frame = self.state.as_ref().is_some_and(|state| state.output_intent.attaches_screenshot());
        let changed = self.state.as_ref().and_then(|state| finishing::changed_fields(&state.history));
        self.agent.keep_captures(&mut result).await;
        if over_spend(&mut result, &self.ledger) {
            loop_returned = false;
        }
        if result.status.waits_on_person() {
            self.agent.page.hand_over_tab();
        }
        result.cost = self.ledger.breakdown();
        let result = if loop_returned { result } else { self.agent.ending_frame(result, requested_frame).await };
        let result = self.agent.with_changes(result, changed);
        self.terminal = Some(result.clone());
        result
    }

    fn redact_typed<T: Serialize + DeserializeOwned + Schema>(&self, value: &T) -> Result<T, AgentError> {
        self.agent
            .redactor()
            .redacted(value)
            .ok_or_else(|| AgentError::Invalid("the session reply could not be redacted, so it was withheld".into()))
    }

    fn redact_open(&self, mut reply: SessionOpenResult) -> Result<SessionOpenResult, AgentError> {
        let frame = reply.terminal_result.as_mut().and_then(|r| r.final_frame.take());
        let mut redacted = self.redact_typed(&reply)?;
        if let Some(r) = redacted.terminal_result.as_mut() {
            r.final_frame = frame;
        }
        Ok(redacted)
    }

    fn redact_act(&self, mut reply: SessionActResult) -> Result<SessionActResult, AgentError> {
        let frame = reply.terminal_result.as_mut().and_then(|r| r.final_frame.take());
        let mut redacted = self.redact_typed(&reply)?;
        if let Some(r) = redacted.terminal_result.as_mut() {
            r.final_frame = frame;
        }
        Ok(redacted)
    }

    fn redact_done(&self, mut reply: SessionDoneResult) -> Result<SessionDoneResult, AgentError> {
        let frame = reply.result.as_mut().and_then(|r| r.final_frame.take());
        let mut redacted = self.redact_typed(&reply)?;
        if let Some(r) = redacted.result.as_mut() {
            r.final_frame = frame;
        }
        Ok(redacted)
    }

    fn redact_give_up(&self, mut reply: SessionGiveUpResult) -> Result<SessionGiveUpResult, AgentError> {
        let frame = reply.result.final_frame.take();
        let mut redacted = self.redact_typed(&reply)?;
        redacted.result.final_frame = frame;
        Ok(redacted)
    }
}

/// Run `work` inside the session's shared `Known` cache, `jev_spend` ledger scope, and `max_seconds` /
/// `browser_reached` interrupt guard so decision spend and deadlines behave identically to `Agent::run`.
async fn run_scoped<T>(
    known: Arc<Known>,
    ledger: Arc<Ledger>,
    deadline: Option<Instant>,
    work: impl Future<Output = T>,
) -> Result<T, Option<BudgetExceeded>> {
    let work = Box::pin(work);
    let scoped = jev_spend(Lines::Ledger(ledger.clone()), Some(ledger.clone()), async {
        let clock = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            done = work => Ok(done),
            () = clock => Err(None),
            reached = ledger.browser_reached() => Err(Some(reached)),
        }
    });
    crate::batches::knowing(known, scoped).await
}

fn check_budget(state: &RunState) -> Result<(), Flow> {
    state.ledger.check(0.0)?;
    if let Some(stop) = out_of_browsing_time(state) {
        return Err(Flow::Stop(stop));
    }
    browsing_spend(state)?;
    Ok(())
}

fn classify_action(
    action: &SessionAction,
    state: &RunState,
    before_history: usize,
    before_notices: usize,
    before_reads: usize,
    before_redecided: bool,
    remaining_after: usize,
) -> (SessionActionOutcome, Option<SessionStopReason>) {
    if matches!(action, SessionAction::Screenshot) {
        return (SessionActionOutcome::Screenshot, Some(SessionStopReason::Screenshot));
    }
    if matches!(action, SessionAction::ReadText { .. } | SessionAction::ReadControls { .. }) {
        let produced_read = state.chat.reads.len() > before_reads;
        if !produced_read && state.chat.notices.len() > before_notices {
            return (SessionActionOutcome::Refused, Some(SessionStopReason::Refused));
        }
        return (SessionActionOutcome::Read, None);
    }
    if state.redecided && !before_redecided {
        return (SessionActionOutcome::Redrawn, Some(SessionStopReason::PageChanged));
    }
    if state.history.len() > before_history {
        let outcome = match state.history.last().map(|entry| entry.outcome) {
            Some(StepOutcome::Executed) => SessionActionOutcome::Executed,
            Some(StepOutcome::Refused) => SessionActionOutcome::Refused,
            Some(StepOutcome::Failed | StepOutcome::Covered | StepOutcome::Stale) => SessionActionOutcome::Failed,
            None => SessionActionOutcome::Executed,
        };
        let stop = match outcome {
            SessionActionOutcome::Refused | SessionActionOutcome::Failed => Some(SessionStopReason::Refused),
            _ if remaining_after > 0 && state.chat.queue.is_empty() => Some(SessionStopReason::Refused),
            _ => None,
        };
        return (outcome, stop);
    }
    if state.chat.notices.len() > before_notices {
        return (SessionActionOutcome::Refused, Some(SessionStopReason::Refused));
    }
    (SessionActionOutcome::Executed, None)
}
