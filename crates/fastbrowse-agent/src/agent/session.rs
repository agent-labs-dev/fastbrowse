//! Turn-by-turn externally driven browser session built on the same gates, observation, dispatch, and completion
//! machinery as [`Agent::run`].

use std::collections::VecDeque;
use std::sync::Arc;

use fastbrowse_core::models::{Operation, RunResult, StepOutcome, UntilCheck};
use fastbrowse_core::output_schema::OutputModel;
use fastbrowse_core::page::Observation;
use fastbrowse_core::protocol::{
    SessionActResult, SessionAction, SessionActionOutcome, SessionClaim, SessionDataCite, SessionDoneResult,
    SessionGiveUpResult, SessionGiveUpStatus, SessionOpenResult, SessionPage, SessionRanAction, SessionStopReason,
};
use fastbrowse_core::telemetry::Ledger;
use serde_json::{Value, json};

use super::driver::{Act, TerminalAct};
use super::notice::Notice;
use super::state::{Flow, RunState};
use super::{Agent, RunOptions, finishing, over_spend, state};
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
        let ledger =
            options.ledger.clone().unwrap_or_else(|| Arc::new(Ledger::new(options.limits.clone().unwrap_or_default())));
        agent.seen().artifact_start = agent.page.artifacts().len();
        if options.start.as_deref().is_some_and(|start| agent.redactor().holds_images_from(Some(start))) {
            agent.page.withhold_frames(true);
        }
        let known = Arc::new(Known::default());
        let mut session = Self {
            session_id: session_id.clone(),
            agent,
            state: None,
            ledger: ledger.clone(),
            output_schema: options.output_schema.clone(),
            until: options.until.clone(),
            known: known.clone(),
            current_observation: None,
            terminal: None,
        };
        let opening = options.start.clone();
        let opened = crate::batches::knowing(known.clone(), async {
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
            Ok((run_state, observation, page)) => {
                session.state = Some(run_state);
                session.current_observation = Some(observation);
                let reply = SessionOpenResult { session_id, page, terminal_result: None };
                Ok((session, reply))
            }
            Err(flow) => {
                let result = session.finalize_flow(flow).await;
                let reply =
                    SessionOpenResult { session_id, page: SessionPage::default(), terminal_result: Some(result) };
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
        let known = self.known.clone();
        let mut ran = Vec::new();
        let mut stop_reason = SessionStopReason::Completed;
        let mut stopped_at = None;
        let mut already_observed = false;
        let mut terminal_flow: Option<Flow> = None;
        let mut terminal_result: Option<RunResult> = None;

        crate::batches::knowing(known, async {
            let Some(state) = self.state.as_mut() else { return };
            state.chat.plan_from(&observation);
            for (index, action) in actions.iter().enumerate() {
                if index > 0 {
                    // Place the remaining batch in `chat.queue` so `observe_step` (quiet-action check) and `queued`
                    // (page/modal/control change checks) enforce the exact same rules as `chat_loop`.
                    state.chat.queue = actions[index..].iter().cloned().map(Act::Action).collect::<VecDeque<_>>();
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
                        // `observe_step` dropped the queue (quiet action or steering).
                        stop_reason = SessionStopReason::Refused;
                        stopped_at = Some(index);
                        break;
                    }
                    if state.chat.queued(&self.agent.redactor(), &observation).is_none() {
                        stop_reason = SessionStopReason::PageChanged;
                        stopped_at = Some(index);
                        break;
                    }
                }
                already_observed = false;
                let remaining_after = actions.len().saturating_sub(index + 1);
                state.chat.queue = actions[index + 1..].iter().cloned().map(Act::Action).collect::<VecDeque<_>>();
                let before_history = state.history.len();
                let before_notices = state.chat.notices.len();
                let before_redecided = state.redecided;
                let counted = state.ledger.state().steps;
                let dispatched = self
                    .agent
                    .dispatch(
                        state,
                        &observation,
                        Act::Action(action.clone()),
                        self.output_schema.as_deref(),
                        self.until.as_ref(),
                    )
                    .await;
                {
                    let mut ledger = state.ledger.state();
                    if ledger.steps == counted {
                        ledger.steps += 1;
                    }
                }
                match dispatched {
                    Ok(Some(result)) => {
                        ran.push(SessionRanAction {
                            index,
                            action: action.clone(),
                            outcome: SessionActionOutcome::Executed,
                        });
                        stop_reason = SessionStopReason::Terminal;
                        stopped_at = Some(index);
                        terminal_result = Some(result);
                        break;
                    }
                    Ok(None) => {
                        let (outcome, early_stop) = classify_action(
                            action,
                            state,
                            before_history,
                            before_notices,
                            before_redecided,
                            remaining_after,
                        );
                        ran.push(SessionRanAction { index, action: action.clone(), outcome });
                        if let Some(reason) = early_stop {
                            stop_reason = reason;
                            stopped_at = Some(index);
                            break;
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

        if let Some(result) = terminal_result {
            let final_result = self.finalize_result(result, true).await;
            return Ok(SessionActResult {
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
            return Ok(SessionActResult {
                session_id: self.session_id.clone(),
                stop_reason: SessionStopReason::Terminal,
                stopped_at,
                ran,
                page: SessionPage::default(),
                terminal_result: Some(final_result),
            });
        }

        let refreshed = crate::batches::knowing(self.known.clone(), async {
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
            Ok((latest, page)) => {
                self.current_observation = Some(latest);
                Ok(SessionActResult {
                    session_id: self.session_id.clone(),
                    stop_reason,
                    stopped_at,
                    ran,
                    page,
                    terminal_result: None,
                })
            }
            Err(flow) => {
                let final_result = self.finalize_flow(flow).await;
                Ok(SessionActResult {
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

    /// Propose completion with cited claims and optional structured data. A refused `done` keeps the session open and
    /// returns the refusal notices on `page`; an accepted `done` (or terminal stop) finalizes the session.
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
        let Some(observation) = self.current_observation.clone() else {
            return Err(AgentError::Invalid("session has no active page".into()));
        };
        let mut written_claims = Vec::with_capacity(answer.len());
        for claim in answer {
            let value = serde_json::to_value(&claim).map_err(|error| AgentError::Invalid(error.to_string()))?;
            match serde_json::from_value::<WrittenClaim>(value) {
                Ok(parsed) => written_claims.push(parsed),
                Err(error) => {
                    if let Some(state) = self.state.as_mut() {
                        state.chat.notices.push(
                            Notice::new()
                                .rule("done was refused: invalid claim: ")
                                .quoted(&self.agent, &error.to_string())
                                .rule("."),
                        );
                        let page = crate::batches::knowing(self.known.clone(), async {
                            self.agent.prepare_external_page(state, &observation).await
                        })
                        .await;
                        return match page {
                            Ok(page) => Ok(SessionDoneResult {
                                session_id: self.session_id.clone(),
                                accepted: false,
                                page: Some(page),
                                result: None,
                            }),
                            Err(flow) => {
                                let result = self.finalize_flow(flow).await;
                                Ok(SessionDoneResult {
                                    session_id: self.session_id.clone(),
                                    accepted: false,
                                    page: None,
                                    result: Some(result),
                                })
                            }
                        };
                    }
                    return Err(AgentError::Invalid(error.to_string()));
                }
            }
        }
        let act = Act::Terminal(TerminalAct::Done { answer: written_claims, numbered, data, cites });
        let outcome = crate::batches::knowing(self.known.clone(), async {
            let Some(state) = self.state.as_mut() else {
                return Err(Flow::Agent(AgentError::Invalid("session has no active state".into())));
            };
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
                    let page = self.agent.prepare_external_page(state, &observation).await?;
                    Ok(Err(page))
                }
            }
        })
        .await;
        match outcome {
            Ok(Ok(result)) => {
                let result = self.finalize_result(result, true).await;
                Ok(SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: true,
                    page: None,
                    result: Some(result),
                })
            }
            Ok(Err(page)) => Ok(SessionDoneResult {
                session_id: self.session_id.clone(),
                accepted: false,
                page: Some(page),
                result: None,
            }),
            Err(flow) => {
                let result = self.finalize_flow(flow).await;
                Ok(SessionDoneResult {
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
        let act = Act::Terminal(TerminalAct::GiveUp { status, reason });
        let outcome = crate::batches::knowing(self.known.clone(), async {
            let Some(state) = self.state.as_mut() else {
                return Err(Flow::Agent(AgentError::Invalid("session has no active state".into())));
            };
            self.agent.dispatch(state, &observation, act, self.output_schema.as_deref(), self.until.as_ref()).await
        })
        .await;
        let result = match outcome {
            Ok(Some(result)) => self.finalize_result(result, true).await,
            Ok(None) => {
                self.finalize_flow(Flow::Agent(AgentError::Invalid("give_up did not end the session".into()))).await
            }
            Err(flow) => self.finalize_flow(flow).await,
        };
        Ok(SessionGiveUpResult { session_id: self.session_id.clone(), result })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn ledger(&self) -> &Arc<Ledger> {
        &self.ledger
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal.is_some()
    }

    pub fn terminal_result(&self) -> Option<&RunResult> {
        self.terminal.as_ref()
    }

    async fn finalize_flow(&mut self, flow: Flow) -> RunResult {
        let stopped = crate::batches::knowing(self.known.clone(), async {
            self.agent.stopped(flow, self.state.as_mut(), &self.ledger).await
        })
        .await;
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
}

fn classify_action(
    action: &SessionAction,
    state: &RunState,
    before_history: usize,
    before_notices: usize,
    before_redecided: bool,
    remaining_after: usize,
) -> (SessionActionOutcome, Option<SessionStopReason>) {
    if matches!(action, SessionAction::Screenshot) {
        return (SessionActionOutcome::Screenshot, Some(SessionStopReason::Screenshot));
    }
    if matches!(action, SessionAction::ReadText { .. } | SessionAction::ReadControls { .. }) {
        let queue_dropped = remaining_after > 0 && state.chat.queue.len() < remaining_after;
        let stop = queue_dropped.then_some(SessionStopReason::Refused);
        return (SessionActionOutcome::Read, stop);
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
