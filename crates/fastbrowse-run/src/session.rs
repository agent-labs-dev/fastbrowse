//! Externally driven browser session lifecycle: open a browser (or HTTP fetch page), run turn-by-turn actions
//! through [`AgentSession`], and guarantee browser, recording, and cost teardown on terminal end, cancel, or close.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fastbrowse_agent::agent::{Agent, AgentSession, RunOptions};
use fastbrowse_browser::adapters::browser_use_cloud::BrowserUseCloudBrowser;
use fastbrowse_browser::page::CdpPage;
use fastbrowse_browser::recording::Recording;
use fastbrowse_browser::session::{BrowserSession, SessionOptions, check_browser_access};
use fastbrowse_clients::environment::Settings;
use fastbrowse_clients::http::Http;
use fastbrowse_core::llm::{ExternalLlm, LLMClient};
use fastbrowse_core::models::{
    BrowserConnection, BrowserEvent, BrowserUsed, BrowserWarningEvent, CostLine, Event, FailureKind, ImagesHeldEvent,
    ImagesHeldReason, LocalChrome, RunResult, Status,
};
use fastbrowse_core::page::Page;
use fastbrowse_core::protocol::{
    CancellationReceipt, RunTask, SessionActResult, SessionAction, SessionClaim, SessionCloseResult, SessionDataCite,
    SessionDoneResult, SessionGiveUpResult, SessionGiveUpStatus, SessionOpenResult, SessionPage,
};
use fastbrowse_core::safety::Redactor;
use fastbrowse_core::schema::Schema;
use fastbrowse_core::telemetry::{BudgetExceeded, Ledger};
use serde_json::{Map, Value, json};

use crate::{
    Cancel, Checked, Filming, Host, Owned, Refused, RunError, Scratch, Told, WarningTask, admit, attachments, browser,
    browser_used, cancelled, captioned, card, check_cloud_metadata, check_cloud_viewport, checked, finish,
    forget_files, is_loopback, learn_credentials, noting, on_cloud, redacted, redacted_error, redacted_receipt,
    redacting, refused, sink, stop_then, unfinished_start,
};

#[derive(Clone)]
struct StoppedResources {
    browser_used: Option<BrowserUsed>,
    browser_cost: Vec<CostLine>,
    recordings: Vec<PathBuf>,
}

struct SessionResources {
    browser_session: Option<BrowserSession>,
    owned: Option<Owned>,
    metering_task: Option<tokio::task::JoinHandle<()>>,
    recording: Filming,
    warning_task: Option<WarningTask>,
    warning_stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    stopped: Option<StoppedResources>,
}

impl SessionResources {
    async fn stop(&mut self, task: &RunTask, chrome: &LocalChrome) -> StoppedResources {
        if let Some(stopped) = &self.stopped {
            return stopped.clone();
        }
        if let Some(metering) = self.metering_task.take() {
            metering.abort();
        }
        let footage = match self.recording.lock().await.take() {
            Some(filming) => Some(filming.stop().await),
            None => None,
        };
        if let Some(session) = self.browser_session.take() {
            let _ = session.close().await;
        }
        if let Some(stop) = self.warning_stop_tx.take() {
            let _ = stop.send(());
        }
        if let Some(warning) = self.warning_task.take() {
            warning.finish().await;
        }
        let used = self.owned.as_ref().map(|owned| browser_used(owned, task, chrome));
        let mut browser_cost = Vec::new();
        let encoding = async move {
            match footage {
                Some(footage) => footage.encode().await,
                None => Vec::new(),
            }
        };
        let recordings = stop_then(self.owned.take(), &mut browser_cost, encoding).await;
        let stopped = StoppedResources { browser_used: used, browser_cost, recordings };
        self.stopped = Some(stopped.clone());
        stopped
    }
}

/// An open browser session driven turn by turn by an external caller.
///
/// The session owns its [`AgentSession`], [`BrowserSession`], owned browser process or cloud session, continuous
/// cloud metering task, lifetime budget watcher, recording, and warning task. Terminal outcomes (`done` accepted,
/// `give_up`, budget stop — including while idle between client turns — fatal error, or cancellation) release the
/// browser and recording immediately and cache the redacted outcome so [`Session::close`] is idempotent.
pub struct Session {
    session_id: String,
    agent: Option<AgentSession>,
    task: RunTask,
    chrome: LocalChrome,
    attach: bool,
    cancel: Cancel,
    redactor: Arc<Mutex<Redactor>>,
    http: Http,
    told: Told,
    ledger: Arc<Ledger>,
    resources: Arc<tokio::sync::Mutex<SessionResources>>,
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    idle_budget_stop: Arc<Mutex<Option<Option<BudgetExceeded>>>>,
    budget_task: Option<tokio::task::JoinHandle<()>>,
    _scratch: Scratch,
    closed: Option<SessionCloseResult>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Trip cancellation and stop background tasks on drop; callers such as `serve` still await `close()`
        // explicitly so owned browsers and recordings finish cleanly.
        self.cancel.trip();
        if let Some(task) = self.budget_task.take() {
            task.abort();
        }
        if let Ok(mut resources) = self.resources.try_lock()
            && let Some(task) = resources.metering_task.take()
        {
            task.abort();
        }
    }
}

impl Session {
    /// Open an externally driven browser session and return the session handle plus the initial masked page.
    ///
    /// External sessions open a real browser from the first step unless `task.fetch` is explicitly set (which runs
    /// browserless, link-only HTTP reads with the same option restrictions as `run_task`). When no LLM is configured
    /// and `host.llm` is `None`, [`ExternalLlm`] stands in so Jev-only sessions work without an action LLM key.
    pub async fn open(
        session_id: String,
        task: RunTask,
        mut host: Host,
    ) -> Result<(Session, SessionOpenResult), RunError> {
        let redactor: Arc<Mutex<Redactor>> = Arc::default();
        fastbrowse_core::safety::live(&redactor);
        let secrets = host.secrets.as_ref().map(|secrets| secrets.available()).unwrap_or_default();
        let admitted = admit(&redactor, &task, &secrets);
        if let Err(refusal) = admitted {
            return Err(redacted_error(refusal, &redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner)));
        }
        redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner).keep(&session_id);
        if let Some(secrets) = &host.secrets {
            redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner).declare_held(secrets.as_ref());
        }
        host.on_event = host.on_event.take().map(|on_event| redacting(on_event, redactor.clone()));
        let outcome = Box::pin(open_unboxed(session_id, task, host, redactor.clone())).await;
        match outcome {
            Ok((session, reply)) => {
                let reply = redact_open(reply, &redactor)?;
                Ok((session, reply))
            }
            Err(error) => {
                Err(redacted_error(error, &redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner)))
            }
        }
    }

    /// Execute one or more browser actions in order through fastbrowse's gates and return the resulting page state.
    pub async fn act(&mut self, actions: Vec<SessionAction>) -> Result<SessionActResult, RunError> {
        let _turn = self.turn_lock.clone().lock_owned().await;
        if self.closed.is_some() {
            return Err(RunError::Invalid("session is already closed".into()));
        }
        if let Some(stop) = self.take_idle_budget_stop() {
            let redacted = self.finalize_idle_budget_stop(stop).await?;
            return redact_act(
                SessionActResult {
                    session_id: self.session_id.clone(),
                    stop_reason: fastbrowse_core::protocol::SessionStopReason::Terminal,
                    stopped_at: None,
                    ran: Vec::new(),
                    page: SessionPage::default(),
                    terminal_result: Some(redacted),
                },
                &self.redactor,
            );
        }
        self.learn_in(&json!(actions));
        let Some(agent) = self.agent.as_mut() else {
            return Err(RunError::Invalid("session is already closed".into()));
        };
        let guarded = self.cancel.guard(Box::pin(agent.act(actions))).await;
        let mut reply = match guarded {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => {
                let err = RunError::Invalid(error.to_string());
                return Err(self.redact_error(err));
            }
            Err(_) => {
                let receipt = self.teardown_cancelled().await;
                self.closed = Some(SessionCloseResult {
                    session_id: self.session_id.clone(),
                    result: None,
                    receipt: Some(receipt.clone()),
                });
                return Err(self.redact_error(RunError::Cancelled(receipt)));
            }
        };
        if let Some(result) = reply.terminal_result.take() {
            let finalized = self.teardown_terminal(result).await?;
            let redacted = redact_run_result(finalized, &self.redactor)?;
            self.closed = Some(SessionCloseResult {
                session_id: self.session_id.clone(),
                result: Some(redacted.clone()),
                receipt: None,
            });
            reply.terminal_result = Some(redacted);
        }
        redact_act(reply, &self.redactor)
    }

    /// Propose completion with cited claims and optional structured data.
    pub async fn done(
        &mut self,
        answer: Vec<SessionClaim>,
        numbered: bool,
        data: Option<Value>,
        cites: Vec<SessionDataCite>,
    ) -> Result<SessionDoneResult, RunError> {
        let _turn = self.turn_lock.clone().lock_owned().await;
        if self.closed.is_some() {
            return Err(RunError::Invalid("session is already closed".into()));
        }
        if let Some(stop) = self.take_idle_budget_stop() {
            let redacted = self.finalize_idle_budget_stop(stop).await?;
            return redact_done(
                SessionDoneResult {
                    session_id: self.session_id.clone(),
                    accepted: false,
                    page: None,
                    result: Some(redacted),
                },
                &self.redactor,
            );
        }
        self.learn_in(&json!({ "answer": answer, "data": data, "cites": cites }));
        let Some(agent) = self.agent.as_mut() else {
            return Err(RunError::Invalid("session is already closed".into()));
        };
        let guarded = self.cancel.guard(Box::pin(agent.done(answer, numbered, data, cites))).await;
        let mut reply = match guarded {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => return Err(self.redact_error(RunError::Invalid(error.to_string()))),
            Err(_) => {
                let receipt = self.teardown_cancelled().await;
                self.closed = Some(SessionCloseResult {
                    session_id: self.session_id.clone(),
                    result: None,
                    receipt: Some(receipt.clone()),
                });
                return Err(self.redact_error(RunError::Cancelled(receipt)));
            }
        };
        if let Some(result) = reply.result.take() {
            let finalized = self.teardown_terminal(result).await?;
            let redacted = redact_run_result(finalized, &self.redactor)?;
            self.closed = Some(SessionCloseResult {
                session_id: self.session_id.clone(),
                result: Some(redacted.clone()),
                receipt: None,
            });
            reply.result = Some(redacted);
        }
        redact_done(reply, &self.redactor)
    }

    /// End the session with a non-complete status and reason.
    pub async fn give_up(
        &mut self,
        status: SessionGiveUpStatus,
        reason: String,
    ) -> Result<SessionGiveUpResult, RunError> {
        let _turn = self.turn_lock.clone().lock_owned().await;
        if self.closed.is_some() {
            return Err(RunError::Invalid("session is already closed".into()));
        }
        if let Some(stop) = self.take_idle_budget_stop() {
            let redacted = self.finalize_idle_budget_stop(stop).await?;
            return redact_give_up(
                SessionGiveUpResult { session_id: self.session_id.clone(), result: redacted },
                &self.redactor,
            );
        }
        self.learn_in(&json!(reason));
        let Some(agent) = self.agent.as_mut() else {
            return Err(RunError::Invalid("session is already closed".into()));
        };
        let guarded = self.cancel.guard(Box::pin(agent.give_up(status, reason))).await;
        let mut reply = match guarded {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => return Err(self.redact_error(RunError::Invalid(error.to_string()))),
            Err(_) => {
                let receipt = self.teardown_cancelled().await;
                self.closed = Some(SessionCloseResult {
                    session_id: self.session_id.clone(),
                    result: None,
                    receipt: Some(receipt.clone()),
                });
                return Err(self.redact_error(RunError::Cancelled(receipt)));
            }
        };
        let finalized = self.teardown_terminal(reply.result).await?;
        let redacted = redact_run_result(finalized, &self.redactor)?;
        self.closed = Some(SessionCloseResult {
            session_id: self.session_id.clone(),
            result: Some(redacted.clone()),
            receipt: None,
        });
        reply.result = redacted;
        redact_give_up(reply, &self.redactor)
    }

    /// Idempotently close the session, release its browser and recording, and return its redacted final result or
    /// cancellation receipt.
    pub async fn close(&mut self) -> SessionCloseResult {
        let _turn = self.turn_lock.clone().lock_owned().await;
        if let Some(cached) = &self.closed {
            return cached.clone();
        }
        if let Some(stop) = self.take_idle_budget_stop()
            && let Ok(redacted) = self.finalize_idle_budget_stop(stop).await
        {
            return SessionCloseResult { session_id: self.session_id.clone(), result: Some(redacted), receipt: None };
        }
        self.cancel.trip();
        let receipt = self.teardown_cancelled().await;
        let reply = SessionCloseResult { session_id: self.session_id.clone(), result: None, receipt: Some(receipt) };
        self.closed = Some(reply.clone());
        reply
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    fn learn_in(&self, value: &Value) {
        self.redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner).register_tree(value);
    }

    fn redact_error(&self, error: RunError) -> RunError {
        redacted_error(error, &self.redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    fn take_idle_budget_stop(&self) -> Option<Option<BudgetExceeded>> {
        self.idle_budget_stop.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    async fn finalize_idle_budget_stop(&mut self, stop: Option<BudgetExceeded>) -> Result<RunResult, RunError> {
        let Some(agent) = self.agent.as_mut() else {
            return Err(RunError::Invalid("session is already closed".into()));
        };
        let result = agent
            .finalize_budget_stop(stop)
            .await
            .map_err(|error| self.redact_error(RunError::Invalid(error.to_string())))?;
        let finalized = self.teardown_terminal(result).await?;
        let redacted = redact_run_result(finalized, &self.redactor)?;
        self.closed = Some(SessionCloseResult {
            session_id: self.session_id.clone(),
            result: Some(redacted.clone()),
            receipt: None,
        });
        Ok(redacted)
    }

    async fn teardown_terminal(&mut self, result: RunResult) -> Result<RunResult, RunError> {
        if !self.attach && !result.status.waits_on_person() {
            let recording = {
                let resources = self.resources.lock().await;
                resources.stopped.is_none().then(|| resources.recording.clone())
            };
            if let Some(recording) = recording
                && let Some(filming) = recording.lock().await.as_mut()
            {
                let _ = filming.show_result(&redacted(&self.http.trace, &self.task.task), &card(&result)).await;
            }
        }
        let StoppedResources { browser_used, browser_cost, recordings } = self.stop_resources().await;
        let mut result = finish(result, None, &self.told, Vec::new(), browser_cost, recordings)?;
        result.browser = browser_used;
        if self.task.downloads.is_none() {
            forget_files(&mut result);
        }
        Ok(result)
    }

    async fn teardown_cancelled(&mut self) -> CancellationReceipt {
        let StoppedResources { browser_used, browser_cost, recordings } = self.stop_resources().await;
        let mut lines = self.ledger.breakdown().lines;
        lines.extend(browser_cost);
        let receipt = match cancelled(&self.told, lines, recordings, browser_used, self.cancel.reason()) {
            RunError::Cancelled(receipt) => receipt,
            _ => CancellationReceipt::default(),
        };
        let redactor = self.redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        redacted_receipt(receipt, &redactor)
    }

    async fn stop_resources(&mut self) -> StoppedResources {
        if let Some(task) = self.budget_task.take() {
            task.abort();
        }
        self.resources.lock().await.stop(&self.task, &self.chrome).await
    }
}

fn spawn_idle_budget_watcher(
    deadline: Option<std::time::Instant>,
    ledger: Arc<Ledger>,
    resources: Arc<tokio::sync::Mutex<SessionResources>>,
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    idle_budget_stop: Arc<Mutex<Option<Option<BudgetExceeded>>>>,
    task: RunTask,
    chrome: LocalChrome,
) -> Option<tokio::task::JoinHandle<()>> {
    if deadline.is_none() && ledger.limits.max_dollars.is_none() {
        return None;
    }
    Some(tokio::spawn(async move {
        let clock = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending().await,
            }
        };
        let stop = tokio::select! {
            () = clock => None,
            reached = ledger.browser_reached() => Some(reached),
        };
        // Serialize with in-flight turns: if a turn was running it handles the same trigger through `run_scoped` and
        // marks `resources.stopped`, so this watcher only tears down resources when the session is idle between turns.
        let _turn = turn_lock.lock().await;
        let mut res = resources.lock().await;
        if res.stopped.is_some() {
            return;
        }
        res.stop(&task, &chrome).await;
        *idle_budget_stop.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop);
    }))
}

fn spawn_cloud_metering(
    owned: Option<&Owned>,
    ledger: &Arc<Ledger>,
    trace: &fastbrowse_core::telemetry::Trace,
) -> Option<tokio::task::JoinHandle<()>> {
    let Owned::Cloud(remote) = owned.filter(|_| ledger.limits.max_dollars.is_some())? else {
        return None;
    };
    let (held, trace) = (ledger.clone(), trace.clone());
    let remaining = ledger
        .limits
        .max_seconds
        .map(|limit| limit - ledger.started().map_or(0.0, |started| started.elapsed().as_secs_f64()));
    let metering = remote.metering(remaining, move |dollars| {
        held.meter_browser(dollars);
        trace.event("browser_metered", || Map::from_iter([("dollars".into(), Value::from(dollars))]));
    });
    Some(tokio::spawn(async move {
        let never = metering.await;
        match never {}
    }))
}

async fn open_unboxed(
    session_id: String,
    mut task: RunTask,
    mut host: Host,
    redactor: Arc<Mutex<Redactor>>,
) -> Result<(Session, SessionOpenResult), RunError> {
    let secrets = host.secrets.as_ref().is_some_and(|secrets| !secrets.available().is_empty());
    let Checked { schema, origins } = checked(&task, secrets, &|field| field.sdk_name().to_string(), &mut Vec::new())?;
    if host.open_browser.is_some() && task.viewport.is_some() {
        return Err(RunError::Invalid("viewport cannot be applied to a browser handed through open_browser".into()));
    }
    if task.fetch && host.browser_api_key.is_some() {
        return Err(RunError::Invalid("fetch starts no browser, so it cannot be combined with browser_api_key".into()));
    }
    // External sessions default to starting a real browser unless the caller explicitly asked for browserless `fetch`.
    if !task.fetch {
        task.browser = true;
    }
    let settings = match host.settings.take() {
        Some(settings) => settings,
        None => Settings::load()?,
    };
    let http = host.http.take().unwrap_or_else(Http::hyper);
    let trace = http.trace.clone().redacting(redactor.clone());
    let http = http.with_trace(trace);
    learn_credentials(&redactor, &settings);
    settings.validate_credentials(&mut redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner))?;
    check_cloud_metadata(&task, &redactor)?;
    let (warning_task, warning_tx, warning_stop_tx) = host
        .on_event
        .clone()
        .map(|on_event| {
            let (task, warning_tx, stop_tx) = WarningTask::start(on_event);
            (task, warning_tx, stop_tx)
        })
        .map_or((None, None, None), |(task, tx, stop)| (Some(task), Some(tx), Some(stop)));
    if host.jev.is_none() && host.llm.is_none() {
        http.trace.event("route", || Map::from_iter([("providers".into(), Value::from(settings.providers()))]));
    }
    let jev = match host.jev.take() {
        Some(jev) => jev,
        None => Arc::from(settings.resolve_decision(&http).await?),
    };
    let profile = jev.profile();
    if !profile.validated() {
        http.trace.event("decision_unvalidated", Map::new);
    }
    let config = profile.fit(host.config.clone());
    let llm: Arc<dyn LLMClient> = match host.llm.take() {
        Some(llm) => llm,
        None => match settings.optional_llm(&http)? {
            Some(llm) => Arc::from(llm),
            None => Arc::new(ExternalLlm),
        },
    };
    let chrome = task.chrome.clone().unwrap_or_else(|| settings.local_chrome());
    check_cloud_viewport(&task, &host, &chrome)?;
    let default_region = settings.cloud_region;
    let told: Told = Arc::default();
    let ledger = Arc::new(Ledger::new(task.limits.clone().unwrap_or_default()));
    let scratch = Scratch::new().map_err(|error| RunError::Invalid(error.to_string()))?;
    let recording: Filming = Arc::default();
    let mut browser_session: Option<BrowserSession> = None;
    let mut owned: Option<Owned> = None;
    let mut metering_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut starting: Option<BrowserUseCloudBrowser> = None;
    let mut attach = false;
    let mut recording_failed: Option<String> = None;

    if !task.fetch
        && host.browser_api_key.is_none()
        && host.open_browser.is_none()
        && task.chrome.is_none()
        && on_cloud(&task, &chrome)
    {
        host.browser_api_key = Some(settings.browser_key()?.to_string());
    }

    let setup =
        async {
            check_browser_access(host.check_access.as_ref()).await?;
            let page: Arc<dyn Page> = if task.fetch {
                Arc::new(
                    crate::fetch::FetchedPage::new(http.clone(), origins.clone(), host.check_access.clone())
                        .without_browser(),
                )
            } else {
                let consent = async {
                    config.refuse_cookie_banners
                        && fastbrowse_agent::start::answers_consent_itself(
                            &*jev,
                            &redacted(&http.trace, &task.task),
                            &ledger,
                        )
                        .await
                        .unwrap_or(false)
                };
                let (connection, answers_consent) = if task.wants_extension() {
                    let (connection, started) =
                        browser(&task, &host, &chrome, default_region, &http, &mut starting).await?;
                    owned = Some(started);
                    (connection, consent.await)
                } else {
                    let (started, answers_consent) =
                        tokio::join!(browser(&task, &host, &chrome, default_region, &http, &mut starting), consent);
                    let (connection, started) = started?;
                    owned = Some(started);
                    (connection, answers_consent)
                };
                // Start continuous cloud metering once the browser exists so idle time and short turns are both metered.
                metering_task = spawn_cloud_metering(owned.as_ref(), &ledger, &http.trace);
                let connection = BrowserConnection { allowed_origins: origins.clone(), ..connection };
                attach = connection.attach;
                let images_held = redactor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .holds_images_from(task.start.as_deref());
                if let Some(on_event) = &host.on_event {
                    let event = BrowserEvent {
                        kind: Default::default(),
                        live_url: connection.live_url.clone().filter(|_| !images_held),
                        browser_id: connection.browser_id.clone(),
                    };
                    on_event(Event::Browser(event)).await;
                }
                let opened = BrowserSession::new(
                    connection,
                    sink(task.downloads.as_deref(), &scratch)?,
                    SessionOptions {
                        max_download_bytes: config.max_download_bytes as usize,
                        refuse_cookie_banners: config.refuse_cookie_banners && !answers_consent,
                        has_attachments: !task.attachments.is_empty(),
                        on_frame: host.on_frame.clone(),
                        on_warning: host.on_event.as_ref().map(|_| {
                            let warning_tx = warning_tx.as_ref().expect("warning task has sender").clone();
                            Arc::new(move |warning| {
                                let _ = warning_tx.send(warning);
                            }) as Arc<dyn Fn(BrowserWarningEvent) + Send + Sync>
                        }),
                        check_access: host.check_access.clone(),
                        viewport: matches!(owned.as_ref(), Some(Owned::Local(_))).then_some(task.viewport).flatten(),
                        on_stop: {
                            let cancel = host.cancel.clone();
                            Some(Arc::new(move |reason: &str| cancel.trip_because(reason)))
                        },
                        trace: http.trace.clone(),
                    },
                );
                browser_session = Some(opened.clone());
                if redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner).holds_credentials() {
                    opened.hold_images();
                } else if images_held {
                    opened.set_frames_withheld(true);
                    if let Some(on_event) = &host.on_event {
                        let held = ImagesHeldEvent { kind: Default::default(), reason: ImagesHeldReason::StartSecret };
                        on_event(Event::ImagesHeld(held)).await;
                    }
                }
                opened.open().await?;
                let watched = matches!(owned.as_ref(), Some(Owned::Extension(_)))
                    || opened.connection().live_url.is_some()
                    || host.on_frame.is_some()
                    || task.record.is_some()
                    || (is_loopback(&opened.connection().cdp_url)
                        && (task.cdp_url.is_some() || task.cdp_port.is_some() || chrome.headed));
                let mut cdp = CdpPage::new(opened.clone(), config.clone());
                if task.cursor.unwrap_or(watched) {
                    cdp = cdp.with_cursor();
                }
                if let Some(path) = &task.record {
                    match Recording::start(opened.clone(), path).await {
                        Ok(started) => *recording.lock().await = Some(started),
                        Err(error) => {
                            recording_failed = Some(error.0.clone());
                            return Err(refused("Recording/start", &error.0));
                        }
                    }
                }
                Arc::new(cdp)
            };
            let agent = Agent::new(page, jev.clone(), llm.clone())
                .with_redactor(http.trace.redactor().unwrap_or_default())
                .with_config(config.clone())
                .with_secrets(host.secrets.clone())
                .with_person(host.approve.clone(), host.steer.clone())
                .with_trace(http.trace.clone())
                .with_events(Some(noting(captioned(host.on_event.clone(), &recording), &told)))
                .with_page_ready(host.page_ready.clone());
            let run = RunOptions {
                start: task.start.clone(),
                context: task.context.clone(),
                inputs: task.inputs.clone().unwrap_or_default(),
                attachments: attachments(&task),
                output_schema: schema.clone(),
                limits: None,
                ledger: Some(ledger.clone()),
                authorization: task.authorization.clone(),
                until: host.until.clone(),
                resume: None,
            };
            let opened = AgentSession::open(agent, session_id.clone(), &task.task, run).await.map_err(|error| {
                Refused { kind: Some(error.failure_kind()), message: error.to_string(), unavailable: false }
            })?;
            Ok::<_, Refused>(opened)
        };

    let outcome = host.cancel.guard(Box::pin(setup)).await.ok();
    match outcome {
        Some(Ok((agent, mut reply))) => {
            let deadline = agent.deadline();
            let resources = Arc::new(tokio::sync::Mutex::new(SessionResources {
                browser_session,
                owned,
                metering_task,
                recording,
                warning_task,
                warning_stop_tx,
                stopped: None,
            }));
            let turn_lock: Arc<tokio::sync::Mutex<()>> = Arc::default();
            let idle_budget_stop: Arc<Mutex<Option<Option<BudgetExceeded>>>> = Arc::default();
            let budget_task = reply
                .terminal_result
                .is_none()
                .then(|| {
                    spawn_idle_budget_watcher(
                        deadline,
                        ledger.clone(),
                        resources.clone(),
                        turn_lock.clone(),
                        idle_budget_stop.clone(),
                        task.clone(),
                        chrome.clone(),
                    )
                })
                .flatten();
            let mut session = Session {
                session_id: session_id.clone(),
                agent: Some(agent),
                task,
                chrome,
                attach,
                cancel: host.cancel,
                redactor: redactor.clone(),
                http,
                told,
                ledger,
                resources,
                turn_lock,
                idle_budget_stop,
                budget_task,
                _scratch: scratch,
                closed: None,
            };
            if let Some(result) = reply.terminal_result.take() {
                let finalized = session.teardown_terminal(result).await?;
                let redacted = redact_run_result(finalized, &redactor)?;
                session.closed = Some(SessionCloseResult { session_id, result: Some(redacted.clone()), receipt: None });
                reply.terminal_result = Some(redacted);
            }
            Ok((session, reply))
        }
        other => {
            if let Some(task) = metering_task.take() {
                task.abort();
            }
            let mut browser_cost = Vec::new();
            if let Some(remote) = starting.take() {
                browser_cost.extend(unfinished_start(remote, other.is_none()));
            }
            let footage = match recording.lock().await.take() {
                Some(filming) => Some(filming.stop().await),
                None => None,
            };
            let artifacts = browser_session.as_ref().map(BrowserSession::artifacts).unwrap_or_default();
            if let Some(session) = browser_session.take() {
                let _ = session.close().await;
            }
            if let Some(stop) = warning_stop_tx {
                let _ = stop.send(());
            }
            if let Some(task) = warning_task {
                task.finish().await;
            }
            let used = owned.as_ref().map(|owned| browser_used(owned, &task, &chrome));
            let encoding = async move {
                match footage {
                    Some(footage) => footage.encode().await,
                    None => Vec::new(),
                }
            };
            let recordings = stop_then(owned.take(), &mut browser_cost, encoding).await;
            if let Some(message) = recording_failed {
                let mut lines = ledger.breakdown().lines;
                lines.extend(browser_cost);
                return Err(RunError::Recording(message).after(&told, lines, recordings));
            }
            match other {
                None => {
                    let mut lines = ledger.breakdown().lines;
                    lines.extend(browser_cost);
                    Err(cancelled(&told, lines, recordings, used, host.cancel.reason()))
                }
                Some(Err(refusal)) => {
                    // Preserve retryability and failure classification on browser startup outages, matching `run_task`.
                    let mut cost = ledger.breakdown();
                    cost.lines.extend(browser_cost);
                    let mut result = RunResult {
                        browser: used,
                        retryable: refusal.unavailable,
                        status: Status::Error,
                        budget: None,
                        answer: None,
                        data: Value::Null,
                        evidence: Vec::new(),
                        steps: Vec::new(),
                        cost,
                        artifacts,
                        citations: Vec::new(),
                        error: Some(refusal.message),
                        failure_kind: refusal.kind,
                        final_url: None,
                        final_frame: None,
                        recordings,
                        wall: None,
                    };
                    if task.downloads.is_none() {
                        forget_files(&mut result);
                    }
                    let redacted = redact_run_result(result, &redactor)?;
                    let closed = SessionCloseResult {
                        session_id: session_id.clone(),
                        result: Some(redacted.clone()),
                        receipt: None,
                    };
                    let resources = Arc::new(tokio::sync::Mutex::new(SessionResources {
                        browser_session: None,
                        owned: None,
                        metering_task: None,
                        recording,
                        warning_task: None,
                        warning_stop_tx: None,
                        stopped: Some(StoppedResources {
                            browser_used: None,
                            browser_cost: Vec::new(),
                            recordings: Vec::new(),
                        }),
                    }));
                    let session = Session {
                        session_id: session_id.clone(),
                        agent: None,
                        task,
                        chrome,
                        attach,
                        cancel: host.cancel,
                        redactor,
                        http,
                        told,
                        ledger,
                        resources,
                        turn_lock: Arc::default(),
                        idle_budget_stop: Arc::default(),
                        budget_task: None,
                        _scratch: scratch,
                        closed: Some(closed),
                    };
                    let reply =
                        SessionOpenResult { session_id, page: SessionPage::default(), terminal_result: Some(redacted) };
                    Ok((session, reply))
                }
                Some(Ok(_)) => unreachable!(),
            }
        }
    }
}

/// Redact a `RunResult` while preserving `final_frame`, which is skipped by serde (`exited` does the same).
fn redact_run_result(mut result: RunResult, redactor: &Mutex<Redactor>) -> Result<RunResult, RunError> {
    let frame = result.final_frame.take();
    let redactor = redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut redacted = redactor
        .redacted(&result)
        .ok_or_else(|| RunError::Invalid("the session result could not be redacted, so it was withheld".into()))?;
    redacted.final_frame = frame;
    Ok(redacted)
}

fn redact_wire<T>(value: T, redactor: &Mutex<Redactor>) -> Result<T, RunError>
where
    T: serde::Serialize + serde::de::DeserializeOwned + Schema,
{
    let redactor = redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    redactor
        .redacted(&value)
        .ok_or_else(|| RunError::Invalid("the session reply could not be redacted, so it was withheld".into()))
}

fn redact_open(mut reply: SessionOpenResult, redactor: &Mutex<Redactor>) -> Result<SessionOpenResult, RunError> {
    let frame = reply.terminal_result.as_mut().and_then(|r| r.final_frame.take());
    let mut redacted = redact_wire(reply, redactor)?;
    if let Some(r) = redacted.terminal_result.as_mut() {
        r.final_frame = frame;
    }
    Ok(redacted)
}

fn redact_act(mut reply: SessionActResult, redactor: &Mutex<Redactor>) -> Result<SessionActResult, RunError> {
    let frame = reply.terminal_result.as_mut().and_then(|r| r.final_frame.take());
    let mut redacted = redact_wire(reply, redactor)?;
    if let Some(r) = redacted.terminal_result.as_mut() {
        r.final_frame = frame;
    }
    Ok(redacted)
}

fn redact_done(mut reply: SessionDoneResult, redactor: &Mutex<Redactor>) -> Result<SessionDoneResult, RunError> {
    let frame = reply.result.as_mut().and_then(|r| r.final_frame.take());
    let mut redacted = redact_wire(reply, redactor)?;
    if let Some(r) = redacted.result.as_mut() {
        r.final_frame = frame;
    }
    Ok(redacted)
}

fn redact_give_up(mut reply: SessionGiveUpResult, redactor: &Mutex<Redactor>) -> Result<SessionGiveUpResult, RunError> {
    let frame = reply.result.final_frame.take();
    let mut redacted = redact_wire(reply, redactor)?;
    redacted.result.final_frame = frame;
    Ok(redacted)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use fastbrowse_core::models::Limits;

    use super::*;

    #[tokio::test]
    async fn idle_budget_watcher_stops_resources_on_browser_dollar_limit_and_deadline() {
        // 1. Cloud browser metering crossing max_dollars stops resources while idle between turns.
        let ledger = Arc::new(Ledger::new(Limits { max_dollars: Some(0.05), ..Limits::default() }));
        let resources = Arc::new(tokio::sync::Mutex::new(SessionResources {
            browser_session: None,
            owned: None,
            metering_task: None,
            recording: Arc::default(),
            warning_task: None,
            warning_stop_tx: None,
            stopped: None,
        }));
        let turn_lock: Arc<tokio::sync::Mutex<()>> = Arc::default();
        let idle_stop: Arc<Mutex<Option<Option<BudgetExceeded>>>> = Arc::default();
        let watcher = spawn_idle_budget_watcher(
            None,
            ledger.clone(),
            resources.clone(),
            turn_lock,
            idle_stop.clone(),
            RunTask::default(),
            LocalChrome::default(),
        )
        .expect("max_dollars spawns watcher");
        ledger.meter_browser(0.10);
        watcher.await.unwrap();
        assert!(resources.lock().await.stopped.is_some());
        assert!(idle_stop.lock().unwrap().as_ref().is_some_and(Option::is_some));

        // 2. max_seconds deadline stops resources while idle without requiring another turn.
        let ledger = Arc::new(Ledger::new(Limits { max_seconds: Some(0.02), ..Limits::default() }));
        let resources = Arc::new(tokio::sync::Mutex::new(SessionResources {
            browser_session: None,
            owned: None,
            metering_task: None,
            recording: Arc::default(),
            warning_task: None,
            warning_stop_tx: None,
            stopped: None,
        }));
        let turn_lock: Arc<tokio::sync::Mutex<()>> = Arc::default();
        let idle_stop: Arc<Mutex<Option<Option<BudgetExceeded>>>> = Arc::default();
        let watcher = spawn_idle_budget_watcher(
            Some(Instant::now() + Duration::from_millis(20)),
            ledger,
            resources.clone(),
            turn_lock,
            idle_stop.clone(),
            RunTask::default(),
            LocalChrome::default(),
        )
        .expect("deadline spawns watcher");
        watcher.await.unwrap();
        assert!(resources.lock().await.stopped.is_some());
        assert!(idle_stop.lock().unwrap().as_ref().is_some_and(Option::is_none));
    }
}
