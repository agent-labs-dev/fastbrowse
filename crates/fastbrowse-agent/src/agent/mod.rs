//! The run loop: the driver's conversation names each action, what to read and when the task is done. Code owns the
//! safety gates (irreversible actions, sign-in walls, bot checks, authorization, secrets), the step and dollar budgets
//! and the check that the answer is what was read, each fact with its citations.
//!
//! Every Jev request built here is a pure function of its inputs, since a run is replayed from recorded model traffic
//! keyed on a hash of the request body.

mod acting;
mod covered;
mod driver;
mod driving;
mod finishing;
pub mod helpers;
mod masking;
mod notice;
mod paging;
mod reading;
mod render;
mod seeing;
pub mod session;
pub(crate) mod state;
mod superseding;

pub use session::AgentSession;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use fastbrowse_clients::validation::{Lines, jev_spend};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::citations::text_fragment;
use fastbrowse_core::config::Config;
use fastbrowse_core::decision::DecisionClient;
use fastbrowse_core::llm::{LLMClient, LLMError};
use fastbrowse_core::models::{
    Approver, Artifact, Attachment, Authorization, BudgetResource, BudgetStop, Citation, CostBreakdown, CostLine,
    EventHandler, Evidence, FailureKind, LLMPurpose, Limits, MaybeUnavailable, Operation, RunResult, SecretResolver,
    Status, SteerInbox, StepFact, StepOutcome, UntilCheck, Wall, WallKind,
};
use fastbrowse_core::page::{BrowserError, Control, Observation, Page};
use fastbrowse_core::safety::{CredentialField, Redactor, credential_field, origin_of, secret_allowed, wall_kind};
use fastbrowse_core::telemetry::{Ledger, Trace};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use finishing::{outcome_notes, states_nothing};
use state::{Flow, RunState, Stop};

use crate::error::AgentError;
use crate::memory::{Fact, Notes};
use crate::policy::HistoryEntry;
use crate::retrieval::{ComposedAnswer, cited_quote, compose_answer, draft_answer, marked_partial, partial_answer};
use fastbrowse_core::output_schema::OutputModel;

/// A fresh observation can wait three seconds for loading, and a background capture needs time to activate.
const ENDING_FRAME_SECONDS: f64 = 6.0;

/// The page fact Jev is given once a run holds an address credential and takes no image of the page
/// (`Agent::images_withheld`): a rule that overrides what Jev is shown is stated to it.
pub(super) const IMAGES_WITHHELD: &str = "No screenshot of any page is shown for the rest of this run: the run was given an address with credentials, and a page can show its address in pixels that cannot be masked. Judge from the page's text.";
/// Longer than deciding takes: a watch ends with the work it watches, and this only bounds a stuck one.
const REDRAW_WATCH_SECONDS: f64 = 10.0;

/// What one run is asked to do, beyond its task.
#[derive(Default)]
pub struct RunOptions {
    pub start: Option<String>,
    /// What the caller knows about the task, shown to Jev as background and never as part of the task.
    pub context: Option<String>,
    pub inputs: IndexMap<String, String>,
    pub attachments: Vec<Attachment>,
    pub output_schema: Option<Arc<OutputModel>>,
    pub limits: Option<Limits>,
    /// A ledger the caller reads after the run. It carries its own limits, so `limits` is not read beside it.
    pub ledger: Option<Arc<Ledger>>,
    pub authorization: Option<Authorization>,
    pub until: Option<UntilCheck>,
    /// The run a page without a browser ended, which this one carries on from where it stopped.
    pub resume: Option<Resume>,
}

/// A run that ended on a page without a browser: what it knew, and where it stood.
pub struct Resume {
    // A browser handoff moves this state across nested futures; keep its fields off their poll stacks.
    state: Box<RunState>,
    url: Option<String>,
}

/// What the agent learns about the page as it goes, kept apart from the run so the page and the models can be asked
/// side by side.
#[derive(Default)]
struct Seen {
    secret_on_screen: bool,
    /// A secret has been typed this run: no step or final frame is taken after it, whatever a reading shows.
    secret_typed: bool,
    raw: Option<Observation>,
    /// The last observation `observe` returned, which the finish judges again only if the page changed since.
    observed: Option<Observation>,
    artifact_start: usize,
    /// How many downloads the page had listed when the run began: a page kept across runs still lists an earlier one's.
    download_start: usize,
    /// The masked text of each capture a read took facts from, by digest, for the captures a result cites.
    read_captures: HashMap<String, String>,
    screenshot_artifacts: Vec<Artifact>,
    screenshot_attempts: HashSet<String>,
    /// The ended run, kept for a browser to carry on from.
    resume: Option<Resume>,
}

/// Told once the run's first page is open: see [`Agent::with_page_ready`].
pub type PageReady = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

pub struct Agent {
    page: Arc<dyn Page>,
    jev: Arc<dyn DecisionClient>,
    llm: Arc<dyn LLMClient>,
    /// The clients as given, for `with_redactor` to wrap again around another redactor.
    clients: (Arc<dyn DecisionClient>, Arc<dyn LLMClient>),
    config: Config,
    secrets: Option<Arc<dyn SecretResolver>>,
    /// The person the run can ask about a held irreversible step, and the text they send it as it goes.
    approve: Option<Approver>,
    steer: Option<SteerInbox>,
    on_event: Option<EventHandler>,
    page_ready: Option<PageReady>,
    trace: Trace,
    /// The run's secrets, shared with its trace.
    redactor: Arc<Mutex<Redactor>>,
    seen: Mutex<Seen>,
}

impl Agent {
    pub fn new(page: Arc<dyn Page>, jev: Arc<dyn DecisionClient>, llm: Arc<dyn LLMClient>) -> Agent {
        let config = jev.profile().fit(None);
        let redactor: Arc<Mutex<Redactor>> = Arc::default();
        Agent {
            page,
            jev: superseding::decisions(&jev, &redactor),
            llm: superseding::generations(&llm, &redactor),
            clients: (jev, llm),
            config,
            secrets: None,
            approve: None,
            steer: None,
            on_event: None,
            page_ready: None,
            trace: Trace::disabled().redacting(Arc::clone(&redactor)),
            redactor,
            seen: Mutex::new(Seen::default()),
        }
    }

    /// Run with `config`, its limits brought within the decision model's.
    pub fn with_config(mut self, config: Config) -> Agent {
        self.config = self.jev.profile().fit(Some(config));
        self
    }

    pub fn with_secrets(mut self, secrets: Option<Arc<dyn SecretResolver>>) -> Agent {
        self.secrets = secrets;
        self
    }

    /// Lets a person in on the run: asked about an irreversible step the gate holds, and heard through `steer`.
    pub fn with_person(mut self, approve: Option<Approver>, steer: Option<SteerInbox>) -> Agent {
        self.approve = approve;
        self.steer = steer;
        self
    }

    pub fn with_events(mut self, on_event: Option<EventHandler>) -> Agent {
        self.on_event = on_event;
        self
    }

    /// `page_ready` is called once the opening page is open, before the first decision.
    pub fn with_page_ready(mut self, page_ready: Option<PageReady>) -> Agent {
        self.page_ready = page_ready;
        self
    }

    /// Keep the run's secrets in `redactor`, so a trace the run's clients write through is redacted too.
    pub fn with_redactor(mut self, redactor: Arc<Mutex<Redactor>>) -> Agent {
        self.trace = self.trace.redacting(Arc::clone(&redactor));
        self.jev = superseding::decisions(&self.clients.0, &redactor);
        self.llm = superseding::generations(&self.clients.1, &redactor);
        self.redactor = redactor;
        self
    }

    pub fn with_trace(mut self, trace: Trace) -> Agent {
        self.trace = trace.redacting(Arc::clone(&self.redactor));
        self
    }

    /// The run just ended, for one with a browser to carry on from. Only a run that reached a page has one.
    pub fn resume(&self) -> Option<Resume> {
        self.seen().resume.take()
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn redactor(&self) -> MutexGuard<'_, Redactor> {
        self.redactor.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn redact(&self, value: &str) -> String {
        self.redactor().redact(value)
    }

    fn mask(&self, value: &str) -> String {
        self.redactor().mask(value)
    }

    /// The address the caller wrote in the task, an input or the context that `address`, as the driver copied it, is
    /// exactly: credentials masked, or as a `[secret:NAME]` marker. The model reads those addresses only masked, so a
    /// page the task named behind a password could not be opened (#1381). Only a whole address maps back, and only
    /// goto uses it: a credential is a secret, and reaches a page only through navigation to the address the caller
    /// wrote, never as text typed into a field on whatever origin, nor inside an address the driver built around it.
    fn written_address(&self, state: &RunState, address: &str) -> Option<String> {
        // Both sides are read as the browser reads an address, so a slash the driver added or dropped does not matter;
        // the whole address still has to match, never a prefix, a suffix or another host.
        let normal = |address: &str| url::Url::parse(address).map_or_else(|_| address.to_string(), String::from);
        let address = normal(address);
        let mut matches: Vec<String> = std::iter::once(state.raw_task.as_str())
            .chain(state.raw_context.as_deref())
            .flat_map(fastbrowse_core::navigation::written_addresses)
            .filter(|written| {
                [self.redact(written), self.mask(written)].iter().any(|shown| normal(shown) == address)
                    && normal(written) != address
            })
            .collect();
        // One address written twice, in any spelling the browser reads alike, is one address; the first written is kept.
        matches.sort_by_key(|written| normal(written));
        matches.dedup_by_key(|written| normal(written));
        // Two addresses that show the same (one host and user, equal password lengths) cannot be told apart: neither
        // is chosen, and the address stays masked.
        match matches.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    /// The address a `goto` on the page at `base` asks for: read as a link there is, and as the caller wrote it
    /// when the driver copied a masked one.
    fn linked(&self, state: &RunState, base: &str, address: &str) -> String {
        let address = self.written_address(state, address).unwrap_or_else(|| address.to_string());
        url::Url::parse(base).and_then(|base| base.join(&address)).map(String::from).unwrap_or(address)
    }

    // A task scoped to "the whole site" loses its referent after navigation unless its starting address stays
    // with it. It is stated as what happened, not as an instruction: worded "Start at <url>." it read as one more
    // step no action had taken, and Jev chose DONE over typing a sign-in code it had just read. Mask at the call
    // boundary: a secret may have been resolved since the run began.
    fn model_task(&self, state: &RunState) -> String {
        let task = self.mask(&state.raw_task);
        match state.caller_start.as_deref() {
            Some(start) => format!("The browser opened {} for this task. {task}", self.mask(start)),
            None => task,
        }
    }

    // What the caller asked, without where the run opened. The authorization gate and the done check judge this: the
    // start is not a step the caller authorized or one any action shows, and beside it a form posting to /list/delete
    // under "Tidy it up" scored 0.49 to 0.59 as irreversible, where the task alone scored 0.56 to 0.65.
    fn caller_task(&self, state: &RunState) -> String {
        self.mask(&state.raw_task)
    }

    /// Register the credentials of every address in `texts` (`Redactor::register_address`: a text that is one address
    /// is parsed as the browser parses it, and every address in prose is found by scanning), and from the first,
    /// hold every image of the page to the end of the run, screenshots, step frames, live frames and the recording
    /// alike (`Agent::image`, `PageLike::hold_images`): Chrome drops the userinfo from `location.href` but
    /// keeps it in `document.URL`, so a page can draw its own address, credentials and all, where no reading of its
    /// text looks, and a page can echo it after the reading that last found it clean.
    fn learn_credentials<'a>(&self, texts: impl IntoIterator<Item = &'a str>) {
        let texts: Vec<Value> = texts.into_iter().map(Value::from).collect();
        self.learn_credentials_in(&Value::Array(texts));
    }

    /// `learn_credentials` for every string in `given`, map keys included (`Redactor::register_tree`).
    fn learn_credentials_in(&self, given: &Value) {
        let mut redactor = self.redactor();
        redactor.register_tree(given);
        let held = redactor.holds_credentials();
        drop(redactor);
        if held {
            self.page.hold_images();
        }
    }

    /// The caller's background, masked as the task is.
    fn model_context(&self, state: &RunState) -> Option<String> {
        state.raw_context.as_deref().map(|context| self.mask(context))
    }

    fn reveals_text(&self, value: &str) -> bool {
        self.redactor().reveals(value)
    }

    fn raw(&self) -> Option<Observation> {
        self.seen().raw.clone()
    }

    fn observed(&self) -> Option<Observation> {
        self.seen().observed.clone()
    }

    fn event(&self, event: &str, fields: impl FnOnce() -> Map<String, Value>) {
        self.trace.event(event, fields);
    }

    /// Pursue `task`.
    pub async fn run(&self, task: &str, mut options: RunOptions) -> Result<RunResult, AgentError> {
        let ledger = match options.ledger.take() {
            Some(ledger) => ledger,
            None => Arc::new(Ledger::new(options.limits.take().unwrap_or_default())),
        };
        let began = Instant::now();
        ledger.set_started(Some(began));
        {
            let mut seen = self.seen();
            seen.artifact_start = self.page.artifacts().len();
            seen.download_start = self.page.downloads().len();
            seen.screenshot_artifacts.clear();
            seen.screenshot_attempts.clear();
        }
        // The ledger checks `max_seconds` between operations; only a deadline around the awaits bounds a browser or
        // provider call that never returns.
        let deadline = ledger.limits.max_seconds.map(|seconds| began + Duration::from_secs_f64(seconds));
        let mut slot: Option<RunState> = None;
        let mut requested_frame = false;
        let mut changed: Option<String> = None;
        let resume = options.resume.take();
        self.admit(task, &options, resume.as_ref().map(|resume| &*resume.state))?;
        let spending = jev_spend(Lines::Ledger(ledger.clone()), Some(ledger.clone()), async {
            let running = Box::pin(async {
                let body = Box::pin(self.body(task, &options, resume, &ledger, &mut slot));
                match body.await {
                    Ok(result) => (result, true, false),
                    Err(Flow::Browser(BrowserError::NeedsBrowser(message))) => {
                        // The browser's message can name the address it could not open, credentials and all.
                        (blocked_without_browser(self.redact(&message)), false, true)
                    }
                    Err(flow) => (self.stopped(flow, slot.as_mut(), &ledger).await, false, false),
                }
            });
            // Reporting can await providers too, so the same deadline must cover the stop path. A cloud browser's
            // reading that reaches the dollar limit ends the run as the clock does: checked only between actions, a
            // long step or an approval held for a person let the browser bill on past the limit.
            let clock = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending().await,
                }
            };
            let outcome = tokio::select! {
                ended = running => Ok(ended),
                () = clock => Err(None),
                reached = ledger.browser_reached() => Err(Some(reached)),
            };
            let ended = match outcome {
                Ok(ended) => ended,
                Err(None) => {
                    let limit = ledger.stated().max_seconds.unwrap_or_default();
                    let notes = slot.as_ref().map(|state| state.notes.clone()).unwrap_or_default();
                    let mut result = self.partial_result(
                        &notes,
                        slot.as_ref(),
                        &ledger,
                        Status::BudgetExceeded,
                        Some(time_limit(limit)),
                        Some(BudgetStop { resource: BudgetResource::Seconds, limit }),
                    );
                    result.failure_kind = Some(BROWSING_TIME.into());
                    (result, false, false)
                }
                Err(Some(reached)) => {
                    let notes = slot.as_ref().map(|state| state.notes.clone()).unwrap_or_default();
                    let mut result = self.partial_result(
                        &notes,
                        slot.as_ref(),
                        &ledger,
                        Status::BudgetExceeded,
                        Some(reached.to_string()),
                        Some(reached.budget.clone()),
                    );
                    result.failure_kind = Some(reached.failure_kind());
                    (result, false, false)
                }
            };
            requested_frame = slot.as_ref().is_some_and(|state| state.output_intent.attaches_screenshot());
            changed = slot.as_ref().and_then(|state| finishing::changed_fields(&state.history));
            if let Some(state) = slot.take() {
                let url = self.page.browser_address().or_else(|| self.raw().map(|page| page.url));
                self.seen().resume = Some(Resume { state: Box::new(state), url });
            }
            ended
        });
        // A question the run already asked beside the same state is answered from what Jev said then.
        let scoped = crate::batches::knowing(Default::default(), spending);
        let (mut result, mut loop_returned, needs_browser) = self.trace.phase("run", scoped).await;
        let screenshot_artifacts = std::mem::take(&mut self.seen().screenshot_artifacts);
        let result = if needs_browser {
            // A run that needs a browser reports what the ledger spent and nothing else: no budget check and no ending
            // frame.
            result.artifacts.extend(screenshot_artifacts);
            result.cost = ledger.breakdown();
            result
        } else {
            self.keep_captures(&mut result).await;
            if over_spend(&mut result, &ledger) {
                loop_returned = false;
            }
            if result.status.waits_on_person() {
                self.page.hand_over_tab();
            }
            result.cost = ledger.breakdown();
            if loop_returned { result } else { self.ending_frame(result, requested_frame).await }
        };
        Ok(self.with_changes(result, changed))
    }

    /// `result` with what its run sent and the fields it changed named first in its answer when the run ended without
    /// finishing (#939, #1317), and the step held for confirmation after them: a caller shown only the changed fields
    /// could not tell which step was waiting or how to let the run take it (#1413). Every result leaves the run here,
    /// once its status is final, so no path that builds one can drop them.
    fn with_changes(&self, mut result: RunResult, changed: Option<String>) -> RunResult {
        // A step held for the caller's confirmation ends `needs_input` with a `Confirm/` kind: its error names the step.
        let held = result
            .error
            .clone()
            .filter(|_| result.failure_kind.as_deref().is_some_and(|kind| kind.starts_with("Confirm/")));
        let changed = match (changed, held) {
            (Some(changed), Some(held)) => Some(format!("{changed}\n{held}")),
            (changed, held) => changed.or(held),
        };
        if result.status != Status::Complete
            && let Some(changed) = changed
        {
            let changed = self.redact(&changed);
            result.answer = Some(match result.answer.take() {
                Some(answer) => format!("{changed}\n\n{answer}"),
                None => changed,
            });
        }
        // Spend checks and final screenshots can change an earlier result's status.
        self.event("run_finished", || {
            Map::from_iter([
                ("status".into(), json!(result.status)),
                ("error_present".into(), result.error.is_some().into()),
                ("budget_resource".into(), json!(result.budget.as_ref().map(|budget| budget.resource))),
                ("wall_kind".into(), json!(result.wall.as_ref().map(|wall| wall.kind))),
                ("steps".into(), result.steps.len().into()),
                ("artifacts".into(), result.artifacts.len().into()),
                ("final_frame".into(), result.final_frame.is_some().into()),
            ])
        });
        result
    }

    /// Keeps each page capture the result's evidence quotes as a `capture` artifact, so a citation can be checked
    /// against the text it was read from, and names that artifact on the evidence.
    async fn keep_captures(&self, result: &mut RunResult) {
        let mut kept: HashMap<String, Option<String>> = HashMap::new();
        for index in 0..result.evidence.len() {
            let digest = result.evidence[index].capture_sha256.clone();
            if !kept.contains_key(&digest) {
                let artifact = self.keep_capture(&digest).await;
                kept.insert(digest.clone(), artifact.as_ref().map(|artifact| artifact.uri.clone()));
                result.artifacts.extend(artifact);
            }
            result.evidence[index].capture_artifact = kept[&digest].clone();
        }
    }

    /// The artifact a read capture is kept as, if the run read it and the page has somewhere to keep it.
    async fn keep_capture(&self, digest: &str) -> Option<Artifact> {
        let text = self.seen().read_captures.get(digest).cloned()?;
        match self.page.keep_capture(&format!("capture-{digest}.txt"), &text).await {
            Ok(artifact) => artifact,
            Err(error) => {
                self.event("capture_not_kept", || Map::from_iter([("error".into(), error.to_string().into())]));
                None
            }
        }
    }

    async fn tell_page_ready(&self) {
        if let Some(page_ready) = &self.page_ready {
            page_ready().await;
        }
    }

    /// Refuse a caller's output schema (its `caller_text`) that holds a secret or an address's credential, by what the run knows now.
    ///
    /// The schema reaches the provider as the caller wrote it: masking a description, an enum value or a property name
    /// would change what the schema means, and `cites.field` repeats each name. A resolver can reveal a value after
    /// admission (`type_secret`), so the request that carries the schema asks again.
    pub(super) fn refuse_secret_schema(&self, schema: &Value) -> Result<(), AgentError> {
        if self.redactor().holds_typed(&fastbrowse_core::schema::Ty::JsonValue, schema) {
            return Err(AgentError::Invalid(
                "output_schema holds a secret or an address's credential; a schema is sent to the model as written, so only task, start, context, inputs and cdp_url may carry one".into(),
            ));
        }
        Ok(())
    }

    /// Learn what the caller handed the run, and refuse a run whose output schema holds a credential.
    ///
    /// Registered before anything is asked or traced, from everything the caller handed the run: the runner does the
    /// same before it builds the browser, and an embedder calling the agent directly reaches only this. A run resumed
    /// in another agent is shown its first run's start, task and context. Names count as much as values: an input
    /// named with an address reached Jev as a question key (#1381).
    fn admit(&self, task: &str, options: &RunOptions, carried: Option<&RunState>) -> Result<(), AgentError> {
        // A secret the resolver holds as it is is masked from here, before anything types it: only the runner
        // declared one, and a token an embedder driving the agent directly put in the start reached Jev (#1381).
        if let Some(secrets) = &self.secrets {
            self.redactor().declare_held(secrets.as_ref());
        }
        let secrets: Vec<String> =
            self.secrets.iter().flat_map(|secrets| secrets.available()).map(|secret| secret.name).collect();
        // The whole schema the models are shown, descriptions and all: a field's description is written into the
        // question that asks for it, and learnt by its key alone, one reached Jev unmasked (#1381).
        let schema = options.output_schema.as_ref().map(|schema| schema.json_schema());
        let caller_text = options.output_schema.as_ref().map(|schema| schema.caller_text());
        self.learn_credentials_in(&json!({
            "task": task,
            "start": options.start,
            "context": options.context,
            "inputs": options.inputs,
            "attachments": options.attachments.iter().map(|attachment| [&attachment.name, &attachment.mime_type]).collect::<Vec<_>>(),
            "output_schema": schema,
            "secrets": secrets,
            "carried": carried.map(|state| [state.caller_start.as_deref(), Some(state.raw_task.as_str()), state.raw_context.as_deref()]),
        }));
        if let Some(text) = &caller_text {
            self.refuse_secret_schema(text)?;
        }
        Ok(())
    }

    /// The run up to its loop's result: the opening page, the run state, then the loop.
    async fn body(
        &self,
        task: &str,
        options: &RunOptions,
        resume: Option<Resume>,
        ledger: &Arc<Ledger>,
        slot: &mut Option<RunState>,
    ) -> Result<RunResult, Flow> {
        // The start page's first paint can draw a declared secret its address carries before any reading can say
        // whether it shows, so frames are held from the open, as the runner holds them; an embedder driving the agent
        // directly reaches only this (#1381).
        if options.start.as_deref().is_some_and(|start| self.redactor().holds_images_from(Some(start))) {
            self.page.withhold_frames(true);
        }
        let prepared = match resume {
            Some(Resume { state, url: Some(url) }) => {
                self.trace.phase("open", self.page.navigate(&url, None)).await?;
                self.tell_page_ready().await;
                let state = slot.insert((*state).carried_on(ledger.clone()));
                return Box::pin(self.run_loop(state, options.output_schema.as_deref(), options.until.as_ref())).await;
            }
            Some(Resume { state, url: None }) => Some(Box::new((*state).carried_on(ledger.clone()))),
            None => None,
        };
        let start = options.start.as_deref();
        let mut opening = prepared.as_ref().and_then(|state| state.started_url.clone());
        // `start=None` leaves the browser where it is: a caller stepping a run on from a page it opened itself wants
        // that, and a caller with a goal and no page leaves the driver a blank page and the goto tool.
        let open = async {
            if opening.is_none() {
                opening = start.map(String::from);
            }
            if let Some(opening) = opening.as_ref() {
                self.trace.phase("open", self.page.navigate(opening, None)).await?;
            }
            Ok::<_, Flow>(())
        };
        // The composer's context window is looked up from the provider's listing and kept by the client. Asked only
        // when the answer is written, the lookup held every run's last step for 0.5 to 2.7 s; asked now, it is known
        // by then, and the run never waits on it here.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let llm = self.llm.clone();
            runtime.spawn(async move { llm.context_tokens(fastbrowse_core::models::LLMPurpose::Compose).await });
        }
        let prepare = async {
            if let Some(state) = prepared {
                return Ok::<_, Flow>(state);
            }
            // Masked as the task every step is shown is: a task that writes the start address out carried its
            // credentials to the task judgments.
            let given = self.mask(&state::with_inputs(task, &options.inputs));
            let judgments = self.task_judgments(&given, &self.mask(task), ledger).await?;
            let mut state = RunState::new(
                task.to_string(),
                options.inputs.clone(),
                options.attachments.clone(),
                options.authorization.clone().unwrap_or_default(),
                ledger.clone(),
            );
            state.dates = judgments.dates;
            state.output_answers = judgments.output;
            state.prohibits = judgments.prohibits;
            state.raw_context = options.context.clone();
            state.caller_start = start.map(String::from);
            Ok(Box::new(state))
        };
        let (opened, prepared) = tokio::join!(open, prepare);
        let prepared = prepared.map(|mut state| {
            state.started_url = opening;
            state
        });
        // HTTP can need a browser before any capture exists. Keep task judgments for that handoff, without
        // treating other opening failures as a run that reached its first page.
        if let Err(flow) = opened {
            match prepared {
                Ok(mut state) if matches!(&flow, Flow::Browser(BrowserError::NeedsBrowser(_))) => {
                    // The browser opens where the read reached: asking for the start again repeats a request the
                    // server answered, and a single-use sign-in link refuses the second one (#1599).
                    if let Some(reached) = self.page.browser_address() {
                        state.started_url = Some(reached);
                    }
                    self.seen().resume = Some(Resume { state, url: None });
                }
                Ok(_) | Err(_) => {}
            }
            return Err(flow);
        }
        let state = slot.insert(*prepared?);
        self.tell_page_ready().await;
        if let Some(opening) = state.started_url.clone() {
            let landed = self.page.address().await?;
            self.learn_credentials([landed.as_str()]);
            state.opened = Some(HistoryEntry {
                effect: Some(format!("went to {landed}")),
                ..HistoryEntry::new(Some(Operation::Navigate), Some(&opening), StepOutcome::Executed, true)
            });
            state.start_landing_url = Some(landed);
        }
        // Only an answer already held: asking one would add a call to the run, and done asks it anyway. The opening is
        // recorded first: a run handed to a browser here is resumed with the state as it stands, and the page it opened
        // is what its checks are shown.
        if self.page.over_http() && state.output_answers.is_some() {
            self.intent_the_page_can_serve(state).await?;
        }
        Box::pin(self.run_loop(state, options.output_schema.as_deref(), options.until.as_ref())).await
    }

    /// The result of a run a step stopped: the error the loop raised, as the status it means.
    async fn stopped(&self, flow: Flow, mut state: Option<&mut RunState>, ledger: &Ledger) -> RunResult {
        // A limit reached while a done was judged leaves what it read in the notes.
        if let Some(state) = state.as_deref_mut() {
            state.forget_failed_replies();
        }
        // Browser and other agent errors name their kind where `failed` reports them; a stop names its rule.
        let kind = match &flow {
            Flow::Stop(stop) => Some(stop.rule.clone()),
            Flow::Agent(error) => Some(error.failure_kind()),
            Flow::Browser(_) | Flow::Unsure(_) => None,
        };
        let outage = matches!(&flow, Flow::Stop(stop) if stop.retryable);
        let changed = changed_steps(state.as_deref());
        let mut result = self.stopped_result(flow, state, ledger).await;
        if result.failure_kind.is_none() {
            result.failure_kind = kind;
        }
        if outage {
            result.retryable = changed.is_empty();
            if !changed.is_empty() {
                let error = result.error.take().unwrap_or_default();
                result.error = Some(self.redact(&changed_site_warning(&error, &changed)));
            }
        }
        result
    }

    async fn stopped_result(&self, flow: Flow, state: Option<&mut RunState>, ledger: &Ledger) -> RunResult {
        let (flow, exhausted) = match flow {
            Flow::Agent(AgentError::Budget(error)) => (
                Flow::Stop(state::Stop::new(Status::BudgetExceeded, error.failure_kind(), error.to_string())),
                Some(error.budget),
            ),
            flow => (flow, None),
        };
        if let Flow::Stop(stop) = &flow
            && let Some(state) = state
        {
            // A stop's message can quote the page, such as a field's label, and a page can echo a typed secret there;
            // redacting at each raise missed one, so every stop is redacted here before the caller sees it.
            let error = stop.error.as_deref().map(|error| self.redact(error));
            // Loop clock stops have no typed budget error; other limits retain their original resource.
            let budget = exhausted.or_else(|| {
                (stop.status == Status::BudgetExceeded).then(|| BudgetStop {
                    resource: BudgetResource::Seconds,
                    limit: ledger.stated().max_seconds.unwrap_or_default(),
                })
            });
            // Every stop answers with what it read, whatever its status: a run the driver ended on a site error
            // returned only the fields it changed, though it had read the fare the task asked for (#1800). What it read
            // is every page it was shown, not only what a done quoted, so the pages no note came from are read whole.
            self.replay_sources(state);
            if !state.notes.evidence().is_empty() {
                // What was read is still cited evidence; a caller told only its status has to browse again for it.
                let notes = if state.compose { state.notes_to_compose() } else { state.notes.clone() };
                if let Some(partial) = self.composed_partial(state, &notes, ledger).await {
                    let mut result = self.answered(&partial, &notes, Some(state), ledger, stop.status, error, budget);
                    result.wall = self.wall(stop);
                    return result;
                }
                // A task that only carries something out reports what it read after its last step, as at done, and
                // whether it is one is asked only when that would leave out an answer read before such a step. Asking
                // can fail on a spent budget, and the notes then answer as they stand.
                if state.output_intent == state::OutputIntent::Unknown
                    && outcome_notes(state).supporting().len() < state.notes.supporting().len()
                {
                    let _ = self.output_intent(state).await;
                }
                let mut result = self.partial_result(&notes, Some(state), ledger, stop.status, error, budget);
                result.wall = self.wall(stop);
                return result;
            }
            let wall = self.wall(stop);
            let outcome = Outcome { error, wall, budget, ..Outcome::default() };
            return self.result(Some(state), ledger, stop.status, outcome);
        }
        let state = state.map(|state| &*state);
        let notes = || state.map(|state| state.notes.clone()).unwrap_or_default();
        match flow {
            Flow::Stop(stop) => {
                let error = stop.error.as_deref().map(|error| self.redact(error));
                let wall = self.wall(&stop);
                self.result(
                    state,
                    ledger,
                    stop.status,
                    Outcome { error, wall, budget: exhausted, ..Outcome::default() },
                )
            }
            // A decision request's documented input limit is a budget like steps and dollars: what was read so far still
            // answers in part.
            Flow::Agent(AgentError::NotesTooLarge(message) | AgentError::ObservationTooLarge(message)) => {
                let message = self.redact(&message);
                let budget = Some(BudgetStop {
                    resource: BudgetResource::Context,
                    limit: self.config.tokens.state_plus_all_questions as f64,
                });
                self.partial_result(&notes(), state, ledger, Status::BudgetExceeded, Some(message), budget)
            }
            Flow::Browser(error) => {
                let unavailable = error.is_unavailable()
                    || matches!(error, BrowserError::PageUnresponsive(_))
                    || (state.is_none()
                        && matches!(error, BrowserError::NavigationTimeout(_) | BrowserError::SiteUnreachable(_)));
                let kind = error.failure_kind();
                self.failed(kind, error.to_string(), unavailable, false, state, ledger).await
            }
            Flow::Agent(error) => {
                let unavailable = error.is_unavailable();
                // The provider refused the action prompt as sent, such as a moderation flag on the page text it had
                // built up (#1737): another request, the composer's, can still write up what the run read.
                let refused_action = matches!(
                    &error,
                    AgentError::Llm(LLMError::Refused(fault)) if fault.purpose == Some(LLMPurpose::Action)
                );
                self.failed(error.failure_kind(), error.to_string(), unavailable, refused_action, state, ledger).await
            }
            Flow::Unsure(unsure) => self.failed("Unsure".into(), unsure.reason, false, false, state, ledger).await,
        }
    }

    /// A composing run's partial answer from `notes`, or none when the composer fails or writes no claim. A stop keeps
    /// its own status: what was read is returned as a partial answer, and only the driver's passing done completes a run.
    async fn composed_partial(&self, state: &RunState, notes: &Notes, ledger: &Ledger) -> Option<ComposedAnswer> {
        if !state.compose {
            return None;
        }
        // Records listed one after another answer no count: a list read to its end came back as a dump of it.
        let reporting = ledger.for_answer();
        let steps = state.executed_steps();
        let task = self.model_task(state);
        let screenshot = self.screenshot(state.output_intent);
        let composed = compose_answer(&*self.jev, &*self.llm, &task, notes, Some(&reporting), true, screenshot, &steps)
            .await
            .ok()?;
        (!composed.claims.is_empty()).then(|| marked_partial(composed))
    }

    /// `refused_action`: the provider refused the action prompt as sent, so a composing run writes up what it read.
    /// Every other failure answers from the notes as they stand.
    async fn failed(
        &self,
        kind: String,
        message: String,
        unavailable: bool,
        refused_action: bool,
        state: Option<&RunState>,
        ledger: &Ledger,
    ) -> RunResult {
        let failure_kind = kind.clone();
        self.event("run_failed", || Map::from_iter([("kind".into(), kind.into())]));
        let mut message = self.redact(&message);
        let changed = changed_steps(state);
        let retryable = unavailable && changed.is_empty();
        if unavailable && !changed.is_empty() {
            message = changed_site_warning(&message, &changed);
        }
        let notes = state.map(|state| state.notes.clone()).unwrap_or_default();
        let composed = match state {
            Some(state) if refused_action && !state.notes.evidence().is_empty() => {
                let notes = state.notes_to_compose();
                self.composed_partial(state, &notes, ledger).await.map(|partial| (partial, notes))
            }
            _ => None,
        };
        let mut result = match composed {
            Some((partial, notes)) => {
                self.answered(&partial, &notes, state, ledger, Status::Error, Some(message), None)
            }
            None => self.partial_result(&notes, state, ledger, Status::Error, Some(message), None),
        };
        result.failure_kind = Some(failure_kind);
        result.retryable = retryable;
        result
    }

    async fn ending_frame(&self, mut result: RunResult, requested: bool) -> RunResult {
        if !(self.config.step_frames || requested) {
            return result;
        }
        // A blocked or failed run still needs its ending page, checked for secrets at capture time.
        result.final_frame =
            match tokio::time::timeout(Duration::from_secs_f64(ENDING_FRAME_SECONDS), self.frame()).await {
                Ok(Ok(frame)) => frame,
                _ => None,
            };
        if requested && result.final_frame.is_none() && result.status == Status::Complete {
            let (code, message) = if self.images_withheld() {
                (
                    "FinalFrame/withheld",
                    "The requested final screenshot was not taken: the run was given an address with credentials, and no image of a page leaves such a run.",
                )
            } else {
                ("FinalFrame/uncaptured", "The requested final screenshot could not be captured.")
            };
            result.end_as(Status::Error, code.into(), message.into());
        }
        result
    }

    /// A run that could not finish still returns the claims it read, each with its evidence.
    fn partial_result(
        &self,
        notes: &Notes,
        state: Option<&RunState>,
        ledger: &Ledger,
        status: Status,
        error: Option<String>,
        budget: Option<BudgetStop>,
    ) -> RunResult {
        // A run stuck on a form after choosing Germany cited "United Kingdom", the combo box's value as its
        // first read saw it, before the choice: a task that only carries something out answers, stopped or not, with
        // what it read after its last step that changes the site (#989).
        let outcome = state.filter(|state| state.output_intent == state::OutputIntent::CarriedOut).map(outcome_notes);
        let notes = outcome.as_ref().unwrap_or(notes);
        // A composing run that lost its browser came back with its answering facts unmarked, read as the whole answer to
        // a task it never finished; every stopped run's draft says it is partial (#962).
        match partial_answer(notes) {
            Some(answer) => self.answered(&answer, notes, state, ledger, status, error, budget),
            None => self.result(state, ledger, status, Outcome { error, budget, ..Outcome::default() }),
        }
    }

    /// `partial` as the result of a run that ended as `status`, with the evidence it cites.
    #[allow(clippy::too_many_arguments)]
    fn answered(
        &self,
        partial: &ComposedAnswer,
        notes: &Notes,
        state: Option<&RunState>,
        ledger: &Ledger,
        status: Status,
        error: Option<String>,
        budget: Option<BudgetStop>,
    ) -> RunResult {
        let cited =
            notes.expand_evidence_ids(partial.claims.iter().flat_map(|c| c.evidence_ids.iter().map(String::as_str)));
        let (answer, citations) = self.public_answer(partial);
        let evidence = notes.evidence().into_iter().filter(|(key, _)| cited.contains(key)).map(|(_, e)| e).collect();
        self.result(
            state,
            ledger,
            status,
            Outcome { answer: Some(answer), citations, evidence, error, budget, ..Outcome::default() },
        )
    }

    fn result(&self, state: Option<&RunState>, ledger: &Ledger, status: Status, outcome: Outcome) -> RunResult {
        let observed = {
            let seen = self.seen();
            seen.raw.clone().or_else(|| seen.observed.clone())
        };
        let start = self.seen().artifact_start;
        let artifacts = self.page.artifacts();
        let screenshots = self.seen().screenshot_artifacts.clone();
        // A file saved again is the same stored file, listed once, whatever type the site served it as that time.
        let mut stored = HashSet::new();
        let mut artifacts: Vec<_> = artifacts.into_iter().skip(start).chain(screenshots).collect();
        artifacts.retain(|artifact| stored.insert((artifact.uri.clone(), artifact.sha256.clone())));
        RunResult {
            browser: None,
            retryable: false,
            status,
            budget: outcome.budget,
            answer: outcome.answer,
            data: outcome.data,
            evidence: finishing::one_citation_per_quote(
                outcome.evidence,
                &state.map(|state| state.notes.clone()).unwrap_or_default(),
            ),
            steps: state.map(|state| state.steps.clone()).unwrap_or_default(),
            cost: ledger.breakdown(),
            artifacts,
            citations: outcome.citations,
            error: outcome.error,
            failure_kind: None,
            final_url: match (state, observed) {
                (Some(_), Some(observed)) => Some(self.redact(&observed.url)),
                _ => None,
            },
            final_frame: None,
            recordings: Vec::new(),
            wall: outcome.wall,
        }
    }

    /// The wall a stop ended at, read from the page the run last observed, so every way a run reaches needs_login
    /// (a field it cannot fill, a page that offers only sign-in, a stuck run standing on a wall, an HTTP 401) names
    /// the same thing. A caller routes on the kind: a one-time code it can fetch, a password only the user has.
    fn wall(&self, stop: &state::Stop) -> Option<Wall> {
        let kind = match (stop.status, stop.wall) {
            (Status::NeedsLogin, hint) | (Status::Blocked, hint @ Some(_)) => hint,
            _ => return None,
        };
        let (raw, observed) = {
            let seen = self.seen();
            (seen.raw.clone(), seen.observed.clone())
        };
        let page = observed.as_ref().or(raw.as_ref());
        let origin = page.map_or_else(String::new, |page| self.redact(&origin_of(&page.url)));
        let mut credentials: Vec<CredentialField> = Vec::new();
        let mut fields: Vec<String> = Vec::new();
        if kind != Some(WallKind::BotCheck)
            && let Some(raw) = &raw
        {
            // Which fields ask for credentials is read from the raw page, whose flags masking cannot have changed;
            // their labels from what models saw, as the error quotes them.
            for control in &raw.controls {
                let Some(field) = credential_field(control) else { continue };
                credentials.push(field);
                let shown = observed.as_ref().and_then(|o| o.controls.iter().find(|c| c.id == control.id));
                let label = shown.map_or(&control.label, |c| &c.label);
                if !label.is_empty() {
                    fields.push(self.redact(label));
                }
            }
        }
        // A page offering nothing to act on cannot be signed into (#635): a refusal that leaves no way in is a bot or
        // access check, and naming it `sign_in` sends a caller to a password that cannot pass it.
        let kind = match kind {
            Some(kind) => kind,
            None if raw.as_ref().is_some_and(|raw| !raw.controls.iter().any(Control::actionable)) => WallKind::BotCheck,
            None => wall_kind(&credentials),
        };
        Some(Wall { kind, origin, fields, seen_at_ms: now_ms() })
    }

    fn public_fact(&self, fact: &Fact, notes: &Notes) -> StepFact {
        let text = self.redact(&fact.text);
        let Some(evidence) = &fact.evidence else {
            return StepFact { text, quote: None, url: None, reader: fact.reader, deep_link: None };
        };
        let (quote, deep_link) = cited_quote(evidence, notes, |value| self.redact(value));
        StepFact {
            text,
            quote: Some(quote),
            url: Some(self.redact(&evidence.url)),
            reader: fact.reader,
            deep_link: Some(deep_link),
        }
    }

    /// The answer and its citations with secrets redacted, links included.
    ///
    /// A link percent-encodes its quote, where redacting the text cannot see a secret, so each link is rebuilt from the
    /// redacted address and quote, and only the prose between links is redacted as text.
    fn public_answer(&self, composed: &ComposedAnswer) -> (String, Vec<Citation>) {
        let mut citations = Vec::new();
        let mut links: IndexMap<String, String> = IndexMap::new();
        for citation in &composed.citations {
            let (url, quote) = (self.redact(&citation.url), self.redact(&citation.quote));
            let deep_link = if citation.deep_link == citation.url {
                url.clone()
            } else {
                text_fragment(&url, &quote).unwrap_or_else(|_| url.clone())
            };
            links.insert(citation.deep_link.clone(), deep_link.clone());
            citations.push(Citation { text: self.redact(&citation.text), url, quote, deep_link, ..citation.clone() });
        }
        // Every link destination in one pass. Replacing one link at a time rewrote the start of any longer link sharing
        // its prefix, which then no longer matched and kept its percent-encoded secret.
        // Split keeps each destination at an odd index, between the prose around it.
        let answer: String = helpers::split_answer_links(&composed.linked_answer)
            .into_iter()
            .enumerate()
            .map(|(n, piece)| {
                if n % 2 == 1 {
                    format!("](<{}>)", links.get(piece).cloned().unwrap_or_else(|| piece.to_string()))
                } else {
                    self.redact(piece)
                }
            })
            .collect();
        (answer, citations)
    }

    /// The notes the run would answer with now. A task that only carries something out answers with what it read
    /// after its last step that changes the site: a map's start page read before its pin was pressed stood as the
    /// answer "Map", and the step after the right pin's click, told the task was answered, pressed the map again.
    fn answer_notes(state: &RunState) -> std::borrow::Cow<'_, Notes> {
        if state.output_intent == state::OutputIntent::CarriedOut {
            std::borrow::Cow::Owned(outcome_notes(state))
        } else {
            std::borrow::Cow::Borrowed(&state.notes)
        }
    }

    fn decision_notes(&self, state: &RunState) -> String {
        // Retained evidence can contain a requested value that the selected answer leaves out.
        let selected = (!state.compose)
            .then(|| draft_answer(&Self::answer_notes(state)))
            .flatten()
            .map(|answer| self.public_answer(&answer).0);
        fastbrowse_core::py::json::dumps(&json!({
            "selected_answer": selected,
            "composition_pending": state.compose,
            "retained_notes": state.notes.render_for_navigation(),
        }))
    }

    /// Stored secrets this origin may receive. With any, a sign-in wall is a step to take, not a stop.
    fn secret_names(&self, origin: &str) -> Vec<String> {
        let Some(secrets) = &self.secrets else { return Vec::new() };
        secrets
            .available()
            .into_iter()
            .filter(|secret| secret_allowed(secret, origin))
            .map(|secret| secret.name)
            .collect()
    }
}

/// The parts of a `RunResult` a run's ending fills in.
#[derive(Default)]
struct Outcome {
    answer: Option<String>,
    data: Value,
    evidence: Vec<Evidence>,
    citations: Vec<Citation>,
    error: Option<String>,
    budget: Option<BudgetStop>,
    wall: Option<Wall>,
}

/// The time a run that composes its answer keeps back from its limit to write it: composing waits on one LLM call.
fn compose_reserve(limit: f64) -> f64 {
    (limit * 0.1).min(60.0)
}

/// The share of a spend limit a run that composes its answer keeps back to write it. The answer is one more model
/// request, and a cap already reached refuses it, which left such a run with raw facts (#1214). The share is
/// proportional and uncapped, unlike the clock's: the request carries the notes, which grow with what the run spent
/// reading, so what it costs scales with the limit rather than staying one call's price. A tenth is room for that
/// request and for the turn that was under way when the check last ran, which no per-call estimate can bound because
/// the clients price a call only once it has returned. It is of the allowance this ledger enforces.
pub(super) fn compose_dollars(limit: f64) -> f64 {
    limit * 0.1
}

/// Whether a run that composes its answer may keep browsing, or has spent all of its limit but the share held back.
pub(super) fn browsing_spend(state: &RunState) -> Result<(), fastbrowse_core::telemetry::BudgetExceeded> {
    match state.ledger.limits.max_dollars.filter(|_| state.compose) {
        Some(limit) => state.ledger.check_spend(compose_dollars(limit)),
        None => Ok(()),
    }
}

/// When the run must stop browsing: its time limit, less the time a run that composes its answer keeps back to write
/// it. None for a run with no time limit.
pub(super) fn browsing_deadline(ledger: &Ledger, compose: bool) -> Option<tokio::time::Instant> {
    let limit = ledger.limits.max_seconds?;
    let browsing = if compose { limit - compose_reserve(limit) } else { limit };
    let left = (browsing - ledger.started()?.elapsed().as_secs_f64()).max(0.0);
    Some(tokio::time::Instant::now() + Duration::from_secs_f64(left))
}

/// A run that composes its answer has browsed for as long as it can and still write it within its time limit.
pub(super) fn out_of_browsing_time(state: &RunState) -> Option<Stop> {
    if !state.compose {
        return None;
    }
    let deadline = browsing_deadline(&state.ledger, true)?;
    let stated = state.ledger.stated().max_seconds.or(state.ledger.limits.max_seconds)?;
    (deadline <= tokio::time::Instant::now())
        .then(|| Stop::new(Status::BudgetExceeded, BROWSING_TIME, time_limit(stated)))
}

/// The kind of a stop the run's clock made, named as a ledger's `BudgetExceeded` on seconds names its own.
const BROWSING_TIME: &str = "Budget/seconds";

/// Whether the run's ledger is over a spend limit once the run is over, ending `result` on that limit if so.
fn over_spend(result: &mut RunResult, ledger: &Ledger) -> bool {
    let Err(error) = ledger.check_spend(0.0) else { return false };
    // A run that already failed keeps its error: a refused Jev key's unpriced line reported the run as over a spend
    // limit instead of naming the key.
    if result.status != Status::Error
        && result.budget.as_ref().is_none_or(|budget| budget.resource != BudgetResource::Seconds)
    {
        result.end_as(Status::BudgetExceeded, error.failure_kind(), error.to_string());
        result.budget = Some(error.budget);
    }
    true
}

fn time_limit(limit: f64) -> String {
    format!("time limit {}s reached", fastbrowse_core::py::json::float_str(limit))
}

/// A run's cost lines, for a result built outside the loop.
pub fn breakdown(lines: Vec<CostLine>) -> CostBreakdown {
    CostBreakdown { lines }
}

/// The steps a run took that may have changed a site. `retryable` tells a caller the same run may pass later, which is
/// safe only while this is empty: running it again after a post that went through posts twice.
fn changed_steps(state: Option<&RunState>) -> Vec<String> {
    state
        .into_iter()
        .flat_map(|state| &state.history)
        .filter(|entry| entry.changed_site())
        .map(|entry| {
            let operation = entry.operation.map_or("", |operation| operation.as_str());
            entry.target.as_deref().map_or_else(|| operation.to_string(), |target| format!("{operation} {target}"))
        })
        .collect()
}

/// `message` for an outage that came after `changed`, which a caller checks before running the task again.
fn changed_site_warning(message: &str, changed: &[String]) -> String {
    format!(
        "{message}. This came after steps that may have changed the site ({}), so check the site before running the task again.",
        changed.join("; ")
    )
}

/// A run whose page has no browser behind it reached a step only a browser can take. The document was never the
/// problem and a second attempt cannot help, so it ends `blocked` with the reason, carrying nothing it read.
fn blocked_without_browser(message: String) -> RunResult {
    RunResult {
        browser: None,
        retryable: false,
        status: Status::Blocked,
        budget: None,
        answer: None,
        data: Value::Null,
        evidence: Vec::new(),
        steps: Vec::new(),
        cost: CostBreakdown { lines: Vec::new() },
        artifacts: Vec::new(),
        citations: Vec::new(),
        error: Some(message),
        failure_kind: Some("NeedsBrowser".into()),
        final_url: None,
        final_frame: None,
        recordings: Vec::new(),
        wall: None,
    }
}

fn now_ms() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}
