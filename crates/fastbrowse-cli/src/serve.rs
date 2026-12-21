//! Serve runs to another process over JSON-RPC on stdio.
//!
//! ```text
//! fastbrowse serve --stdio
//! ```
//!
//! The fourth entry point, beside the CLI, the MCP server and `run_task`. It is what the language SDKs start and
//! talk to. The messages are in `fastbrowse_core::protocol`.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use fastbrowse_clients::environment::{ConfigurationError, Settings};
use fastbrowse_core::BoxFuture;
use fastbrowse_core::models::{
    Approval, Approver, AuthorizeRequest, Event, EventHandler, FailureKind, FrameHandler, Image, RunResult, SecretRef,
    SecretResolver, Steer, SteerInbox, UntilCheck,
};
use fastbrowse_core::protocol::{
    CancellationReceipt, Error, ErrorCode, ErrorResponse, InitializeParams, InitializeResult, JsonRpc, Method,
    NoParams, Notification, PROTOCOL_VERSION, Request, RequestId, Response, RunAuthorizeParams, RunCancelParams,
    RunEvent, RunFrame, RunParams, RunSteerParams, RunUntilParams, SecretsResolveParams, ServerMethod, ServerRequest,
    SessionActParams, SessionCloseParams, SessionCloseResult, SessionDoneParams, SessionGiveUpParams,
    SessionOpenParams,
};
use fastbrowse_core::py::dump::Dump;
use fastbrowse_core::py::text::repr;
use fastbrowse_core::py::{base64, sha256_hex};
use fastbrowse_core::safety::Redactor;
use fastbrowse_core::schema::{Schema, Ty};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::log;
use crate::options;
use crate::runner::{Cancel, Host, RunError, RunTask, Runner, SessionHandle};

/// Lines in and lines out. `receive` returns one line, or None once the input has ended. `send` writes one whole
/// line before it returns, so lines go out in the order they were sent and never interleave.
pub trait Transport: Send + Sync + 'static {
    fn receive(&self) -> BoxFuture<'_, Option<Vec<u8>>>;

    fn send(&self, line: &[u8]);
}

/// The process's own stdin and stdout, as lines of any length.
///
/// A thread doing blocking reads hands each line over as it ends: a `run` carrying attachments is one line of tens of
/// megabytes, and its pieces are joined once, when its end comes. Nothing else in this process writes to stdout; a
/// program it starts (Chrome, ffmpeg) is given stderr in its place.
pub struct StdioTransport {
    lines: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

impl StdioTransport {
    pub fn start() -> StdioTransport {
        StdioTransport::reading(std::io::stdin())
    }

    pub fn reading(mut input: impl Read + Send + 'static) -> StdioTransport {
        let (sender, lines) = mpsc::unbounded_channel();
        // Detached, because after `shutdown` it is still blocked on input that may never come.
        std::thread::spawn(move || {
            let mut pending: Vec<u8> = Vec::new();
            let mut chunk = vec![0u8; 1 << 16];
            loop {
                let read = match input.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let mut rest = &chunk[..read];
                while let Some(end) = rest.iter().position(|b| *b == b'\n') {
                    pending.extend_from_slice(&rest[..end]);
                    if sender.send(std::mem::take(&mut pending)).is_err() {
                        return;
                    }
                    rest = &rest[end + 1..];
                }
                pending.extend_from_slice(rest);
            }
            if !pending.is_empty() {
                let _ = sender.send(pending);
            }
        });
        StdioTransport { lines: tokio::sync::Mutex::new(lines) }
    }
}

impl Transport for StdioTransport {
    fn receive(&self) -> BoxFuture<'_, Option<Vec<u8>>> {
        Box::pin(async move { self.lines.lock().await.recv().await })
    }

    fn send(&self, line: &[u8]) {
        let mut stdout = std::io::stdout().lock();
        // A client that closed its end gets nothing more; the input ending is what stops the server.
        let _ = stdout.write_all(line).and_then(|()| stdout.flush());
    }
}

/// A request that gets an error reply, raised wherever the reason is found.
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    pub code: ErrorCode,
    pub message: String,
    /// The receipt of a cancelled run, which its `cancelled` error carries as `data`.
    pub data: Option<Box<CancellationReceipt>>,
}

/// A refusal of `message`, masked for address userinfo. A refusal quotes what it refused (a method's name, a value
/// serde could not read, an unknown key), and it comes before any run has learnt the caller's credentials, so the
/// mask is the stateless structural one (#1381).
pub fn refused(code: ErrorCode, message: impl Into<String>) -> Refused {
    Refused { code, message: fastbrowse_core::safety::mask_userinfo(&message.into()), data: None }
}

impl Refused {
    /// The reply's `error` member.
    pub fn error(self) -> Error {
        Error { code: self.code, message: self.message, data: self.data.map(|data| *data) }
    }
}

impl From<ConfigurationError> for Refused {
    fn from(error: ConfigurationError) -> Refused {
        refused(ErrorCode::Configuration, error.0)
    }
}

/// The client failed one of the server's requests: an error reply, or a result of the wrong shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientError {
    pub method: ServerMethod,
    pub message: String,
    /// The code of the client's error reply. None when the client replied with a result that could not be used.
    pub code: Option<i64>,
}

impl FailureKind for ClientError {
    /// The callback and the client's error code, never its message: the client wrote that, and it can carry anything.
    fn failure_kind(&self) -> String {
        match self.code {
            Some(code) => format!("Callback/{}/error/{code}", self.method),
            None => format!("Callback/{}/unusable-reply", self.method),
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.method, self.message)
    }
}

/// One of the server's requests that the client has not answered yet.
struct Question {
    method: ServerMethod,
    answer: oneshot::Sender<Result<Value, ClientError>>,
    /// What to say when the client answers with an error, in place of the message it sent.
    failure: Option<String>,
}

pub type SettingsSource = Arc<dyn Fn() -> Result<Settings, ConfigurationError> + Send + Sync>;

#[derive(Clone)]
struct ActiveSession {
    id: String,
    context: RunContext,
    handle: Arc<tokio::sync::Mutex<Option<Box<dyn SessionHandle>>>>,
    in_flight: bool,
}

enum Active {
    Run(String),
    Session(ActiveSession),
}

impl Active {
    fn id(&self) -> &str {
        match self {
            Active::Run(id) => id,
            Active::Session(session) => &session.id,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Active::Run(_) => "run",
            Active::Session(_) => "session",
        }
    }
}

/// Maximum cached close results kept for idempotent `session/close` calls on a long-lived server.
const MAX_CLOSED_SESSIONS: usize = 16;

#[derive(Default)]
struct State {
    closing: bool,
    // One active run or session at a time: a caller that wants more starts more processes.
    active: Option<Active>,
    running: Option<Cancel>,
    /// Where `run/steer` text goes: the active run reads it at its driver's next turn.
    steering: Option<mpsc::UnboundedSender<Steer>>,
    /// Bounded cache of close replies so `session/close` is idempotent without unbounded growth.
    closed_sessions: HashMap<String, SessionCloseResult>,
    closed_order: VecDeque<String>,
    answering: Vec<JoinHandle<()>>,
    last_request_id: i64,
    pending: HashMap<i64, Question>,
}

struct Inner {
    transport: Arc<dyn Transport>,
    runner: Arc<dyn Runner>,
    settings: SettingsSource,
    protocol_version: i64,
    state: Mutex<State>,
    /// Every string the client has sent on this connection, learnt as it arrives (`receive`), and counted among the
    /// process's live redactors so a log line is masked by it too.
    learnt: Arc<Mutex<Redactor>>,
}

#[derive(Clone)]
pub struct Server(Arc<Inner>);

/// A run's own callbacks share this: the first callback the client fails ends the run with that failure.
#[derive(Clone)]
struct RunContext {
    server: Server,
    run_id: String,
    cancel: Cancel,
    failure: Arc<Mutex<Option<ClientError>>>,
}

impl Server {
    pub fn new(transport: Arc<dyn Transport>, runner: Arc<dyn Runner>, settings: SettingsSource) -> Server {
        Server::with_protocol(transport, runner, settings, PROTOCOL_VERSION)
    }

    /// A server that says it speaks another protocol version, for a client's test of a mismatch.
    pub fn with_protocol(
        transport: Arc<dyn Transport>,
        runner: Arc<dyn Runner>,
        settings: SettingsSource,
        protocol_version: i64,
    ) -> Server {
        let learnt = Arc::new(Mutex::new(Redactor::default()));
        fastbrowse_core::safety::live(&learnt);
        Server(Arc::new(Inner { transport, runner, settings, protocol_version, state: Mutex::default(), learnt }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Answer requests until the client is done, and return the process's exit code.
    ///
    /// The client is done when it says `shutdown` or when the input ends. A parent that was killed says nothing, and
    /// its end of the pipe closing is the only notice there is.
    pub async fn serve(&self) -> i32 {
        while !self.state().closing {
            let Some(line) = self.0.transport.receive().await else { break };
            self.receive(&line).await;
        }
        // A run or session outlives the loop that started it. Stopping it closes its browser, and the process stays
        // until that is done and the run is answered.
        self.cancel_run();
        let answering = std::mem::take(&mut self.state().answering);
        for task in answering {
            let _ = task.await;
        }
        let leftover = {
            let mut state = self.state();
            match state.active.take() {
                Some(Active::Session(session)) => {
                    state.running = None;
                    state.steering = None;
                    Some(session.handle)
                }
                other => {
                    state.active = other;
                    None
                }
            }
        };
        if let Some(handle) = leftover {
            let mut guard = handle.lock().await;
            if let Some(mut session) = guard.take() {
                let _ = session.close().await;
            }
        }
        0
    }

    async fn receive(&self, line: &[u8]) {
        // A line that is not JSON has no strings to learn from, so its refusal quotes nothing of it.
        let Ok(payload) = serde_json::from_slice::<Value>(line) else {
            let error = Error { code: ErrorCode::ParseError, message: "the line is not JSON".into(), data: None };
            return self.write(&ErrorResponse { jsonrpc: JsonRpc, id: None, error }).await;
        };
        // Learnt before anything is settled, said or logged, whatever the message is, and kept for the connection's
        // life: a reply to a callback carried text the server learnt nothing from, and an error reply's message
        // reached the run's result unmasked (`https://u:reply-pw@h.test/` in a `run/until` error).
        self.lock_learnt().register_tree(&payload);
        if let Value::Object(map) = &payload
            && !map.contains_key("method")
            && (map.contains_key("result") || map.contains_key("error"))
        {
            return self.settle(map);
        }
        let id = id_of(&payload);
        // An id is echoed whole to be matched, so one that is itself an address with a credential cannot be answered
        // by it. Asked of the id alone: a short password learnt elsewhere in the request (`1`) is in many an
        // ordinary id (`req-1`), and the envelope, the id included, is never masked (`write`).
        if let Some(RequestId::Str(given)) = &id
            && fastbrowse_core::safety::learnt(&json!(given)).holds_credentials()
        {
            let message = "the request id is an address with a credential; choose an id that is not";
            let error = Error { code: ErrorCode::InvalidRequest, message: message.into(), data: None };
            return self.write(&ErrorResponse { jsonrpc: JsonRpc, id: None, error }).await;
        }
        let request: Request = match serde_json::from_value(payload.clone()) {
            Ok(request) => request,
            Err(error) => {
                let error = refused(ErrorCode::InvalidRequest, self.mask(&error.to_string())).error();
                return self.write(&ErrorResponse { jsonrpc: JsonRpc, id, error }).await;
            }
        };
        let id = request.id;
        let params = match payload.get("params") {
            None | Some(Value::Null) => json!({}),
            Some(params) => params.clone(),
        };
        let Some(known) = Method::parse(&request.method) else {
            let refusal = refused(ErrorCode::MethodNotFound, format!("unknown method {}", repr(&request.method)));
            return self.refuse(id.as_ref(), refusal).await;
        };
        if params.is_array() {
            let message = format!("{}: params: name them; no method takes them by position", known.as_str());
            return self.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
        }
        let checked = match known {
            Method::Initialize => read::<InitializeParams>(known, params.clone()).map(drop),
            Method::Shutdown => read::<NoParams>(known, params.clone()).map(drop),
            Method::RunCancel
            | Method::RunSteer
            | Method::Run
            | Method::SessionOpen
            | Method::SessionAct
            | Method::SessionDone
            | Method::SessionGiveUp
            | Method::SessionClose => Ok(()),
        };
        if let Err(refusal) = checked {
            return self.refuse(id.as_ref(), refusal).await;
        }
        match known {
            Method::Initialize => {
                let result = InitializeResult {
                    protocol_version: self.0.protocol_version,
                    fastbrowse_version: env!("CARGO_PKG_VERSION").to_string(),
                };
                self.respond(id.as_ref(), result.dump()).await;
            }
            Method::Shutdown => {
                self.state().closing = true;
                self.respond(id.as_ref(), Value::Null).await;
            }
            Method::RunCancel => match read::<RunCancelParams>(known, params) {
                Ok(cancel) => {
                    let idle_session = {
                        let state = self.state();
                        match state.active.as_ref() {
                            Some(Active::Run(id)) if id == &cancel.run_id => {
                                drop(state);
                                self.cancel_run();
                                None
                            }
                            Some(Active::Session(session)) if session.id == cancel.run_id => {
                                let idle = (!session.in_flight).then(|| session.clone());
                                drop(state);
                                self.cancel_run();
                                idle
                            }
                            _ => None,
                        }
                    };
                    // Cancelling a session while it is idle between turns still tears down its browser and releases the
                    // server instead of leaving an orphaned session behind.
                    if let Some(active) = idle_session {
                        let server = self.clone();
                        let session_id = active.id.clone();
                        self.poll_or_spawn(Box::pin(async move {
                            let mut guard = active.handle.lock().await;
                            if let Some(mut session) = guard.take() {
                                let close = session.close().await;
                                server.finish_session(&session_id, Some(close));
                            } else {
                                server.finish_session(&session_id, None);
                            }
                            drop(guard);
                        }))
                        .await;
                    }
                    self.respond(id.as_ref(), Value::Null).await;
                }
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::RunSteer => match read::<RunSteerParams>(known, params) {
                Ok(steer) => self.steer_run(id, steer).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::Run => match read::<RunParams>(known, params) {
                Ok(params) => self.start_run(id, params).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::SessionOpen => match read::<SessionOpenParams>(known, params) {
                Ok(params) => self.open_session(id, params).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::SessionAct => match read::<SessionActParams>(known, params) {
                Ok(params) => self.session_act(id, params).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::SessionDone => match read::<SessionDoneParams>(known, params) {
                Ok(params) => self.session_done(id, params).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::SessionGiveUp => match read::<SessionGiveUpParams>(known, params) {
                Ok(params) => self.session_give_up(id, params).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
            Method::SessionClose => match read::<SessionCloseParams>(known, params) {
                Ok(params) => self.session_close(id, params).await,
                Err(refusal) => self.refuse(id.as_ref(), refusal).await,
            },
        }
    }

    async fn respond(&self, id: Option<&RequestId>, result: Value) {
        if let Some(id) = id {
            self.write(&Response { jsonrpc: JsonRpc, id: id.clone(), result }).await;
        }
    }

    async fn respond_typed<T: Schema + Serialize>(&self, id: Option<&RequestId>, result: &T, session_id: Option<&str>) {
        if let Some(id) = id {
            self.write_typed(
                &Response { jsonrpc: JsonRpc, id: id.clone(), result: result.dump() },
                &T::ty(),
                session_id,
            )
            .await;
        }
    }

    fn lock_learnt(&self) -> std::sync::MutexGuard<'_, Redactor> {
        self.0.learnt.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mask(&self, text: &str) -> String {
        self.lock_learnt().mask(text)
    }

    /// Refuse a request, its message masked by everything the client has sent.
    async fn refuse(&self, id: Option<&RequestId>, mut refusal: Refused) {
        refusal.message = self.mask(&refusal.message);
        // Named in the log as well as the reply, since a notification that was refused has no reply.
        log::warning(&format!("serve: {}", refusal.message));
        if let Some(id) = id {
            self.write(&ErrorResponse { jsonrpc: JsonRpc, id: Some(id.clone()), error: refusal.error() }).await;
        }
    }

    /// Start a run, and answer it from a task of its own so the server keeps reading while it goes on.
    ///
    /// Everything up to the run's first wait happens here, before the next line is read: a
    /// `run/cancel` or the end of input on the next line finds the run under way.
    async fn start_run(&self, id: Option<RequestId>, params: RunParams) {
        if holds_credential(&params) {
            let message = "run_id holds a credential; choose an id that holds none";
            return self.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
        }
        let cancel = Cancel::default();
        let (steering, inbox) = mpsc::unbounded_channel();
        let busy = {
            let mut state = self.state();
            match &state.active {
                Some(active) => Some(format!(
                    "{} {} is still active, and a server runs one at a time",
                    active.label(),
                    repr(active.id())
                )),
                None => {
                    state.active = Some(Active::Run(params.run_id.clone()));
                    state.running = Some(cancel.clone());
                    state.steering = Some(steering);
                    None
                }
            }
        };
        if let Some(message) = busy {
            return self.refuse(id.as_ref(), refused(ErrorCode::Busy, message)).await;
        }
        let context = RunContext {
            server: self.clone(),
            run_id: params.run_id.clone(),
            cancel: cancel.clone(),
            failure: Arc::default(),
        };
        let run_id = params.run_id.clone();
        let arguments = match self.arguments(params, &context, inbox) {
            Ok(arguments) => arguments,
            Err(refusal) => {
                self.finish_run();
                return self.refuse(id.as_ref(), refusal).await;
            }
        };
        let server = self.clone();
        let mut running: BoxFuture<'static, ()> = Box::pin(async move {
            let (task, host) = arguments;
            let outcome = server.0.runner.run(task, host).await;
            server.finish_run();
            let failure = context.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            match reply(outcome, failure, &run_id) {
                Ok(result) => server.respond(id.as_ref(), result.dump()).await,
                Err(refusal) => server.refuse(id.as_ref(), refusal).await,
            }
        });
        // One poll here, the rest from a task: the run gets as far as its first wait before the next line is read.
        if std::future::poll_fn(|context| std::task::Poll::Ready(running.as_mut().poll(context))).await.is_pending() {
            let task = tokio::spawn(running);
            self.state().answering.push(task);
        }
    }

    fn finish_run(&self) {
        let mut state = self.state();
        state.active = None;
        state.running = None;
        state.steering = None;
    }

    fn finish_session(&self, session_id: &str, cached: Option<SessionCloseResult>) {
        let mut state = self.state();
        if let Some(close) = cached
            && state.closed_sessions.insert(session_id.to_string(), close).is_none()
        {
            state.closed_order.push_back(session_id.to_string());
            while state.closed_order.len() > MAX_CLOSED_SESSIONS {
                if let Some(oldest) = state.closed_order.pop_front() {
                    state.closed_sessions.remove(&oldest);
                }
            }
        }
        if state.active.as_ref().map(Active::id) == Some(session_id) {
            state.active = None;
            state.running = None;
            state.steering = None;
        }
    }

    fn finish_session_step(&self, session_id: &str) {
        let mut state = self.state();
        if let Some(Active::Session(session)) = state.active.as_mut()
            && session.id == session_id
        {
            session.in_flight = false;
        }
    }

    async fn poll_or_spawn(&self, mut work: BoxFuture<'static, ()>) {
        self.state().answering.retain(|task| !task.is_finished());
        if std::future::poll_fn(|context| std::task::Poll::Ready(work.as_mut().poll(context))).await.is_pending() {
            let task = tokio::spawn(work);
            self.state().answering.push(task);
        }
    }

    async fn open_session(&self, id: Option<RequestId>, params: SessionOpenParams) {
        if holds_session_credential(&params) {
            let message = "session_id holds a credential; choose an id that holds none";
            return self.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
        }
        let cancel = Cancel::default();
        let (steering, inbox) = mpsc::unbounded_channel();
        let context = RunContext {
            server: self.clone(),
            run_id: params.session_id.clone(),
            cancel: cancel.clone(),
            failure: Arc::default(),
        };
        let handle: Arc<tokio::sync::Mutex<Option<Box<dyn SessionHandle>>>> = Arc::default();
        let busy = {
            let mut state = self.state();
            match &state.active {
                Some(active) => Some(format!(
                    "{} {} is still active, and a server runs one at a time",
                    active.label(),
                    repr(active.id())
                )),
                None => {
                    state.closed_sessions.remove(&params.session_id);
                    state.closed_order.retain(|existing| existing != &params.session_id);
                    state.active = Some(Active::Session(ActiveSession {
                        id: params.session_id.clone(),
                        context: context.clone(),
                        handle: handle.clone(),
                        in_flight: true,
                    }));
                    state.running = Some(cancel.clone());
                    state.steering = Some(steering);
                    None
                }
            }
        };
        if let Some(message) = busy {
            return self.refuse(id.as_ref(), refused(ErrorCode::Busy, message)).await;
        }
        let session_id = params.session_id.clone();
        let arguments = match self.session_arguments(params, &context, inbox) {
            Ok(arguments) => arguments,
            Err(refusal) => {
                self.finish_session(&session_id, None);
                return self.refuse(id.as_ref(), refusal).await;
            }
        };
        // Acquire the handle lock before spawning so a concurrent `session/close` cannot race past an opening
        // session and clear `active` or return an empty close result before teardown completes.
        let mut guard = handle.clone().lock_owned().await;
        let server = self.clone();
        let running: BoxFuture<'static, ()> = Box::pin(async move {
            let (task, host) = arguments;
            let outcome = server.0.runner.open_session(session_id.clone(), task, host).await;
            let failure = context.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            match outcome {
                Ok((mut session, mut reply)) => {
                    if let Some(result) = reply.terminal_result.as_mut() {
                        attach_final_frame(result);
                        let cached = SessionCloseResult {
                            session_id: session_id.clone(),
                            result: Some(result.clone()),
                            receipt: None,
                        };
                        server.finish_session(&session_id, Some(cached));
                        drop(guard);
                        server.respond_typed(id.as_ref(), &reply, Some(&session_id)).await;
                    } else if context.cancel.is_tripped() {
                        // Cancelled just after open returned: tear down cleanly and cache the receipt for `close`.
                        let close = session.close().await;
                        let receipt = close.receipt.clone();
                        server.finish_session(&session_id, Some(close));
                        drop(guard);
                        let error = RunError::Cancelled(receipt.unwrap_or_default());
                        server.refuse(id.as_ref(), session_error_refusal(error, failure, &session_id)).await;
                    } else {
                        *guard = Some(session);
                        server.finish_session_step(&session_id);
                        drop(guard);
                        server.respond_typed(id.as_ref(), &reply, Some(&session_id)).await;
                    }
                }
                Err(error) => {
                    let cached = matches!(error, RunError::Cancelled(_)).then(|| SessionCloseResult {
                        session_id: session_id.clone(),
                        result: None,
                        receipt: error.receipt().cloned(),
                    });
                    server.finish_session(&session_id, cached);
                    drop(guard);
                    server.refuse(id.as_ref(), session_error_refusal(error, failure, &session_id)).await;
                }
            }
        });
        self.poll_or_spawn(running).await;
    }

    fn take_active_session(&self, method: Method, session_id: &str) -> Result<ActiveSession, Refused> {
        let mut state = self.state();
        match state.active.as_mut() {
            Some(Active::Session(session)) if session.id == session_id => {
                if session.in_flight {
                    return Err(refused(
                        ErrorCode::Busy,
                        format!("{}: session {} already has a request in flight", method.as_str(), repr(session_id)),
                    ));
                }
                session.in_flight = true;
                Ok(session.clone())
            }
            _ => Err(refused(
                ErrorCode::InvalidParams,
                format!("{}: session {} is not active", method.as_str(), repr(session_id)),
            )),
        }
    }

    async fn session_act(&self, id: Option<RequestId>, params: SessionActParams) {
        if params.actions.is_empty() {
            return self
                .refuse(id.as_ref(), refused(ErrorCode::InvalidParams, "session/act: actions must not be empty"))
                .await;
        }
        let active = match self.take_active_session(Method::SessionAct, &params.session_id) {
            Ok(active) => active,
            Err(refusal) => return self.refuse(id.as_ref(), refusal).await,
        };
        let session_id = params.session_id;
        let actions = params.actions;
        let server = self.clone();
        let running: BoxFuture<'static, ()> = Box::pin(async move {
            let mut guard = active.handle.lock().await;
            let Some(session) = guard.as_mut() else {
                server.finish_session(&session_id, None);
                drop(guard);
                let message = format!("session/act: session {} is not active", repr(&session_id));
                return server.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
            };
            let outcome = session.act(actions).await;
            let failure = active.context.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            match outcome {
                Ok(mut reply) => {
                    if let Some(result) = reply.terminal_result.as_mut() {
                        attach_final_frame(result);
                        let cached = SessionCloseResult {
                            session_id: session_id.clone(),
                            result: Some(result.clone()),
                            receipt: None,
                        };
                        *guard = None;
                        // Publish cached close BEFORE dropping `guard` so concurrent `session/close` always finds it.
                        server.finish_session(&session_id, Some(cached));
                        drop(guard);
                    } else {
                        server.finish_session_step(&session_id);
                        drop(guard);
                    }
                    server.respond_typed(id.as_ref(), &reply, Some(&session_id)).await;
                }
                Err(error) => {
                    if matches!(error, RunError::Cancelled(_)) {
                        let receipt = error.receipt().cloned();
                        let cached = SessionCloseResult { session_id: session_id.clone(), result: None, receipt };
                        *guard = None;
                        server.finish_session(&session_id, Some(cached));
                        drop(guard);
                    } else {
                        server.finish_session_step(&session_id);
                        drop(guard);
                    }
                    server.refuse(id.as_ref(), session_error_refusal(error, failure, &session_id)).await;
                }
            }
        });
        self.poll_or_spawn(running).await;
    }

    async fn session_done(&self, id: Option<RequestId>, params: SessionDoneParams) {
        let active = match self.take_active_session(Method::SessionDone, &params.session_id) {
            Ok(active) => active,
            Err(refusal) => return self.refuse(id.as_ref(), refusal).await,
        };
        let session_id = params.session_id;
        let server = self.clone();
        let running: BoxFuture<'static, ()> = Box::pin(async move {
            let mut guard = active.handle.lock().await;
            let Some(session) = guard.as_mut() else {
                server.finish_session(&session_id, None);
                drop(guard);
                let message = format!("session/done: session {} is not active", repr(&session_id));
                return server.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
            };
            let outcome = session.done(params.answer, params.numbered, params.data, params.cites).await;
            let failure = active.context.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            match outcome {
                Ok(mut reply) => {
                    if let Some(result) = reply.result.as_mut() {
                        attach_final_frame(result);
                        let cached = SessionCloseResult {
                            session_id: session_id.clone(),
                            result: Some(result.clone()),
                            receipt: None,
                        };
                        *guard = None;
                        server.finish_session(&session_id, Some(cached));
                        drop(guard);
                    } else {
                        server.finish_session_step(&session_id);
                        drop(guard);
                    }
                    server.respond_typed(id.as_ref(), &reply, Some(&session_id)).await;
                }
                Err(error) => {
                    if matches!(error, RunError::Cancelled(_)) {
                        let receipt = error.receipt().cloned();
                        let cached = SessionCloseResult { session_id: session_id.clone(), result: None, receipt };
                        *guard = None;
                        server.finish_session(&session_id, Some(cached));
                        drop(guard);
                    } else {
                        server.finish_session_step(&session_id);
                        drop(guard);
                    }
                    server.refuse(id.as_ref(), session_error_refusal(error, failure, &session_id)).await;
                }
            }
        });
        self.poll_or_spawn(running).await;
    }

    async fn session_give_up(&self, id: Option<RequestId>, params: SessionGiveUpParams) {
        let active = match self.take_active_session(Method::SessionGiveUp, &params.session_id) {
            Ok(active) => active,
            Err(refusal) => return self.refuse(id.as_ref(), refusal).await,
        };
        let session_id = params.session_id;
        let server = self.clone();
        let running: BoxFuture<'static, ()> = Box::pin(async move {
            let mut guard = active.handle.lock().await;
            let Some(session) = guard.as_mut() else {
                server.finish_session(&session_id, None);
                drop(guard);
                let message = format!("session/give_up: session {} is not active", repr(&session_id));
                return server.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
            };
            let outcome = session.give_up(params.status, params.reason).await;
            let failure = active.context.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            match outcome {
                Ok(mut reply) => {
                    attach_final_frame(&mut reply.result);
                    let cached = SessionCloseResult {
                        session_id: session_id.clone(),
                        result: Some(reply.result.clone()),
                        receipt: None,
                    };
                    *guard = None;
                    server.finish_session(&session_id, Some(cached));
                    drop(guard);
                    server.respond_typed(id.as_ref(), &reply, Some(&session_id)).await;
                }
                Err(error) => {
                    if matches!(error, RunError::Cancelled(_)) {
                        let receipt = error.receipt().cloned();
                        let cached = SessionCloseResult { session_id: session_id.clone(), result: None, receipt };
                        *guard = None;
                        server.finish_session(&session_id, Some(cached));
                        drop(guard);
                    } else {
                        // Keep live session active on non-cancelled error so browser/recording are not leaked.
                        server.finish_session_step(&session_id);
                        drop(guard);
                    }
                    server.refuse(id.as_ref(), session_error_refusal(error, failure, &session_id)).await;
                }
            }
        });
        self.poll_or_spawn(running).await;
    }

    async fn session_close(&self, id: Option<RequestId>, params: SessionCloseParams) {
        let session_id = params.session_id;
        let (cached, active) = {
            let state = self.state();
            if let Some(cached) = state.closed_sessions.get(&session_id).cloned() {
                (Some(cached), None)
            } else if let Some(Active::Session(session)) = state.active.as_ref()
                && session.id == session_id
            {
                (None, Some(session.clone()))
            } else {
                (None, None)
            }
        };
        if let Some(cached) = cached {
            return self.respond_typed(id.as_ref(), &cached, Some(&session_id)).await;
        }
        let Some(active) = active else {
            let message = format!("session/close: session {} is not active", repr(&session_id));
            return self.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
        };
        active.context.cancel.trip();
        let server = self.clone();
        let running: BoxFuture<'static, ()> = Box::pin(async move {
            let mut guard = active.handle.lock().await;
            let reply = if let Some(mut session) = guard.take() {
                let close = session.close().await;
                server.finish_session(&session_id, Some(close.clone()));
                drop(guard);
                close
            } else {
                let cached = server.state().closed_sessions.get(&session_id).cloned();
                server.finish_session(&session_id, None);
                drop(guard);
                cached.unwrap_or(SessionCloseResult {
                    session_id: session_id.clone(),
                    result: None,
                    receipt: Some(CancellationReceipt::default()),
                })
            };
            server.respond_typed(id.as_ref(), &reply, Some(&session_id)).await;
        });
        self.poll_or_spawn(running).await;
    }

    /// Hand the person's text to the run it is for. A run that is not active has no driver to read it, and a client
    /// that was told it was read would wait for a `steer_id` that never comes.
    async fn steer_run(&self, id: Option<RequestId>, steer: RunSteerParams) {
        let sent = {
            let state = self.state();
            match (&state.active, &state.steering) {
                (Some(active), Some(steering)) if active.id() == steer.run_id => {
                    steering.send(Steer { steer_id: steer.steer_id, text: steer.text }).is_ok()
                }
                _ => false,
            }
        };
        if sent {
            return self.respond(id.as_ref(), Value::Null).await;
        }
        let message = format!("run/steer: run {} is not active", repr(&steer.run_id));
        self.refuse(id.as_ref(), refused(ErrorCode::InvalidParams, message)).await;
    }

    fn cancel_run(&self) {
        // Once per run. A second stop would land in the run while it is closing the browser.
        let running = self.state().running.take();
        if let Some(cancel) = running {
            cancel.trip();
        }
    }

    fn callbacks(&self, context: &RunContext, steer: mpsc::UnboundedReceiver<Steer>) -> Callbacks {
        let (events, frames, checks, secrets) = (context.clone(), context.clone(), context.clone(), context.clone());
        let approvals = context.clone();
        Callbacks {
            cancel: context.cancel.clone(),
            on_event: Arc::new(move |event: Event| {
                let context = events.clone();
                Box::pin(async move {
                    // The run waits for this before it goes on, which puts the events on the wire in order and ahead
                    // of the reply.
                    let params = RunEvent { run_id: context.run_id.clone(), event };
                    context.server.notify(ServerMethod::RunEvent, params.dump()).await;
                })
            }),
            on_frame: Some(Arc::new(move |frame: Vec<u8>| {
                let context = frames.clone();
                Box::pin(async move {
                    let params = RunFrame { run_id: context.run_id.clone(), frame: Image(frame) };
                    context.server.notify(ServerMethod::RunFrame, params.dump()).await;
                })
            })),
            until: Some(Arc::new(move |url: String| {
                let context = checks.clone();
                Box::pin(async move {
                    let question = RunUntilParams { run_id: context.run_id.clone(), url };
                    let answer = context.ask(ServerMethod::RunUntil, question.dump(), None).await;
                    match answer.map(|answer| answer.and_then(strict_bool)) {
                        Some(Ok(passed)) => passed,
                        Some(Err(failure)) => context.fail(failure),
                        None => false,
                    }
                })
            })),
            approve: Some(Arc::new(move |request: AuthorizeRequest| {
                let context = approvals.clone();
                Box::pin(async move {
                    let question = RunAuthorizeParams {
                        run_id: context.run_id.clone(),
                        operation: request.operation,
                        target: request.target,
                        reason: request.reason,
                        irreversible: request.irreversible,
                        requested: request.requested,
                    };
                    // A client that fails the question or cannot be reached does not end the run: the driver can pick
                    // around a step the person did not answer. Only a true lets the step go ahead.
                    match context.ask(ServerMethod::RunAuthorize, question.dump(), None).await {
                        Some(Ok(Value::Bool(true))) => Approval::Approved,
                        Some(Ok(Value::Bool(false))) => Approval::Declined,
                        // A run stopped while it waited ends as cancelled: no refusal is recorded for a question
                        // nobody was left to answer, so this never returns and the run's cancel guard ends it.
                        None if context.cancel.is_tripped() => std::future::pending().await,
                        _ => Approval::Unanswered,
                    }
                })
            })),
            steer: Some(Arc::new(Mutex::new(steer))),
            resolve: Some(Arc::new(move |name: String, origin: String| {
                let context = secrets.clone();
                Box::pin(async move {
                    let failure = secret_failure(&name);
                    let question = SecretsResolveParams { run_id: context.run_id.clone(), name, origin };
                    match context.ask(ServerMethod::SecretsResolve, question.dump(), Some(failure)).await? {
                        Ok(answer) => secret_value(answer).unwrap_or_else(|failure| context.fail(failure)),
                        Err(failure) => context.fail(failure),
                    }
                })
            })),
        }
    }

    /// The callbacks a run of this server reaches its client through, and the run's arguments with them.
    fn arguments(
        &self,
        params: RunParams,
        context: &RunContext,
        steer: mpsc::UnboundedReceiver<Steer>,
    ) -> Result<(RunTask, Host), Refused> {
        let callbacks = self.callbacks(context, steer);
        arguments(params, &self.0.settings, callbacks)
    }

    fn session_arguments(
        &self,
        params: SessionOpenParams,
        context: &RunContext,
        steer: mpsc::UnboundedReceiver<Steer>,
    ) -> Result<(RunTask, Host), Refused> {
        let callbacks = self.callbacks(context, steer);
        session_arguments(params, &self.0.settings, callbacks)
    }

    async fn notify(&self, method: ServerMethod, params: Value) {
        self.write(&Notification { jsonrpc: JsonRpc, method, params }).await;
    }

    /// Hand a reply from the client to the request that is waiting for it.
    ///
    /// Nothing of the reply is logged, and nothing is written back: its result may be a secret's value, and JSON-RPC
    /// has no answer to an answer.
    fn settle(&self, reply: &serde_json::Map<String, Value>) {
        // The server's own ids are integers, so no other id answers anything.
        let Some(id) = reply.get("id").and_then(|id| fastbrowse_core::py::lax::strict_int_of(id).ok()) else {
            return;
        };
        let error = match reply.get("error") {
            None | Some(Value::Null) => None,
            // A reply that falls short of `protocol.Error` still has to end the run waiting on it, so a member of the
            // wrong type is read as absent and anything that is not an object as an error with no members.
            Some(Value::Object(error)) => Some((
                error.get("code").and_then(|code| fastbrowse_core::py::lax::strict_int_of(code).ok()),
                error.get("message").and_then(Value::as_str).map(str::to_string),
            )),
            Some(_) => Some((None, None)),
        };
        // A run that was stopped while its question was out leaves the answer with nobody to take it.
        let Some(question) = self.state().pending.remove(&id) else { return };
        let answer = match error {
            None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
            Some((code, message)) => Err(ClientError {
                method: question.method,
                message: question.failure.or(message).unwrap_or_else(|| "the client replied with an error".to_string()),
                code,
            }),
        };
        let _ = question.answer.send(answer);
    }

    /// Write `message`, the text in it that can quote the client masked by everything the client has sent: a result,
    /// an error's message and data, and a run's events. The envelope is the protocol's (`mask_members`). A question
    /// to the client is not
    /// masked either: it names the secret, origin or address the client must answer about. A frame is an image,
    /// whose bytes masking would corrupt; the run holds its frames while it knows a credential.
    async fn write(&self, message: &impl Serialize) {
        let mut message = message.dump();
        let event = message.get("method").and_then(Value::as_str) == Some(ServerMethod::RunEvent.as_str());
        let quoting: &[&[&str]] = &[&["result"], &["error", "message"], &["error", "data"], &["params", "event"]];
        // A run's id is echoed to be matched, like a request's, so only an event's own fields are masked.
        self.lock_learnt().mask_members(&mut message, if event { quoting } else { &quoting[..3] });
        self.send_json(message).await;
    }

    /// Write a typed response whose `result` is masked according to its schema `ty`, keeping enum tags, binary images
    /// (such as `SessionPage.screenshot`), and validated `session_id` intact even when an earlier message carried a
    /// short credential.
    async fn write_typed(&self, message: &impl Serialize, ty: &Ty, session_id: Option<&str>) {
        let mut message = message.dump();
        if let Some(result) = message.get_mut("result") {
            let learnt = self.lock_learnt();
            learnt.mask_typed(ty, result);
            if let Some(sid) = session_id
                && let Some(obj) = result.as_object_mut()
                && obj.contains_key("session_id")
            {
                obj.insert("session_id".into(), Value::String(sid.to_string()));
            }
        }
        self.send_json(message).await;
    }

    async fn send_json(&self, message: Value) {
        let mut line =
            fastbrowse_core::py::json::write(&message, fastbrowse_core::py::json::Style::PYDANTIC).into_bytes();
        line.push(b'\n');
        self.0.transport.send(&line);
        // Yield after each write so the run's other tasks can make progress.
        tokio::task::yield_now().await;
    }
}

/// A `run` request as the run and what hosts it, or the reason it cannot become a run.
///
/// What the environment can get wrong is found here, before a browser opens: the run reads its model keys only when
/// it builds the clients, and a missing Chrome would surface as a failed run. The checks hold for a stand-in runner
/// too, so every entry point refuses the same requests whatever runs them.
pub fn arguments(
    params: RunParams,
    settings: &SettingsSource,
    callbacks: Callbacks,
) -> Result<(RunTask, Host), Refused> {
    let RunParams { secrets, frames, until, authorize, run: mut task, .. } = params;
    let settings = settings()?;
    if !task.fetch {
        let local = task.chrome.clone().unwrap_or_default();
        task.chrome = Some(options::chrome(&settings, local.headed, local.profile.as_deref(), local.binary.as_deref()));
    }
    fastbrowse_run::check(&task, !secrets.is_empty()).map_err(|error| match error {
        RunError::UnsupportedSchema(message) => refused(ErrorCode::UnsupportedSchema, message),
        RunError::Configuration(message) => refused(ErrorCode::Configuration, message),
        other => refused(ErrorCode::InvalidParams, other.to_string()),
    })?;
    let browser_api_key = options::environment(&task, &settings)?;
    let host = Host {
        browser_api_key,
        settings: Some(settings),
        secrets: match callbacks.resolve {
            Some(resolve) if !secrets.is_empty() => Some(Arc::new(ClientSecrets { refs: secrets, resolve }) as _),
            _ => None,
        },
        cancel: callbacks.cancel,
        on_event: Some(callbacks.on_event),
        // A run with no frame handler starts no screencast, so a client that reads no frames pays for none.
        on_frame: callbacks.on_frame.filter(|_| frames),
        until: callbacks.until.filter(|_| until),
        approve: callbacks.approve.filter(|_| authorize),
        steer: callbacks.steer,
        ..Host::default()
    };
    Ok((task, host))
}

/// A `session/open` request as the run task and host, checking decision keys and allowing absent LLM keys.
pub fn session_arguments(
    params: SessionOpenParams,
    settings: &SettingsSource,
    callbacks: Callbacks,
) -> Result<(RunTask, Host), Refused> {
    let SessionOpenParams { secrets, frames, until, authorize, run: mut task, .. } = params;
    let settings = settings()?;
    if !task.fetch {
        let local = task.chrome.clone().unwrap_or_default();
        task.chrome = Some(options::chrome(&settings, local.headed, local.profile.as_deref(), local.binary.as_deref()));
    }
    fastbrowse_run::check(&task, !secrets.is_empty()).map_err(|error| match error {
        RunError::UnsupportedSchema(message) => refused(ErrorCode::UnsupportedSchema, message),
        RunError::Configuration(message) => refused(ErrorCode::Configuration, message),
        other => refused(ErrorCode::InvalidParams, other.to_string()),
    })?;
    let browser_api_key = options::session_environment(&task, &settings)?;
    let host = Host {
        browser_api_key,
        settings: Some(settings),
        secrets: match callbacks.resolve {
            Some(resolve) if !secrets.is_empty() => Some(Arc::new(ClientSecrets { refs: secrets, resolve }) as _),
            _ => None,
        },
        cancel: callbacks.cancel,
        on_event: Some(callbacks.on_event),
        on_frame: callbacks.on_frame.filter(|_| frames),
        until: callbacks.until.filter(|_| until),
        approve: callbacks.approve.filter(|_| authorize),
        steer: callbacks.steer,
        ..Host::default()
    };
    Ok((task, host))
}

/// What a run's callbacks reach, wherever the client is: over the wire for `serve`, in this process for the bindings.
pub struct Callbacks {
    pub cancel: Cancel,
    pub on_event: EventHandler,
    /// Used only by a run whose params set `frames`.
    pub on_frame: Option<FrameHandler>,
    /// Used only by a run whose params set `until`.
    pub until: Option<UntilCheck>,
    /// Used only by a run whose params set `authorize`.
    pub approve: Option<Approver>,
    /// Where the person's text for the run arrives.
    pub steer: Option<SteerInbox>,
    /// Asked for a secret's value once the origin rule has let the question through.
    pub resolve: Option<Resolve>,
}

/// `(name, origin)` to the value the client holds, or None.
pub type Resolve = Arc<dyn Fn(String, String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// A method's params as its model, or the refusal that names the method, the field at fault and the fault.
/// Whether the run's id holds an address's credentials, or a credential written anywhere else in the request. The id
/// goes back as written in every message about the run (`run/event`, `run/frame`, `run/until`, `secrets/resolve`, the
/// reply) and in the server's log, and masked, no client could match those to its run, so the run is refused instead
/// (#1381).
fn holds_credential(params: &RunParams) -> bool {
    let mut redactor = fastbrowse_core::safety::Redactor::default();
    if let Ok(run) = serde_json::to_value(&params.run) {
        redactor.register_tree(&run);
    }
    params
        .secrets
        .iter()
        .filter_map(|secret| serde_json::to_value(secret).ok())
        .for_each(|secret| redactor.register_tree(&secret));
    let run_id = Value::from(params.run_id.as_str());
    redactor.register_tree(&run_id);
    redactor.holds_typed(&fastbrowse_core::schema::Ty::Str, &run_id)
}

fn holds_session_credential(params: &SessionOpenParams) -> bool {
    let mut redactor = fastbrowse_core::safety::Redactor::default();
    if let Ok(run) = serde_json::to_value(&params.run) {
        redactor.register_tree(&run);
    }
    params
        .secrets
        .iter()
        .filter_map(|secret| serde_json::to_value(secret).ok())
        .for_each(|secret| redactor.register_tree(&secret));
    let session_id = Value::from(params.session_id.as_str());
    redactor.register_tree(&session_id);
    redactor.holds_typed(&fastbrowse_core::schema::Ty::Str, &session_id)
}

fn attach_final_frame(result: &mut RunResult) {
    if let Some(frame) = result.final_frame.as_ref() {
        let sha256 = sha256_hex(frame);
        if !result.artifacts.iter().any(|artifact| {
            artifact.kind == fastbrowse_core::models::ArtifactKind::Screenshot && artifact.sha256 == sha256
        }) {
            result.artifacts.push(fastbrowse_core::models::Artifact {
                kind: fastbrowse_core::models::ArtifactKind::Screenshot,
                name: "screenshot.png".into(),
                mime_type: "image/png".into(),
                size_bytes: frame.len() as i64,
                sha256,
                uri: format!("data:image/png;base64,{}", base64::encode(frame)),
            });
        }
    }
}

fn session_error_refusal(error: RunError, failure: Option<ClientError>, session_id: &str) -> Refused {
    match error {
        RunError::AfterSpending { error, receipt } => {
            let mut refusal = session_error_refusal(*error, failure, session_id);
            refusal.data = Some(Box::new(receipt));
            refusal
        }
        RunError::Configuration(message) => refused(ErrorCode::Configuration, message),
        RunError::UnsupportedSchema(message) => refused(ErrorCode::UnsupportedSchema, message),
        RunError::Cancelled(receipt) => match failure {
            Some(failure) => {
                Refused { data: Some(Box::new(receipt)), ..refused(ErrorCode::InternalError, failure.to_string()) }
            }
            None => {
                let why = receipt
                    .reason
                    .as_deref()
                    .map_or_else(|| format!("session {} was cancelled", repr(session_id)), str::to_owned);
                Refused { data: Some(Box::new(receipt)), ..refused(ErrorCode::Cancelled, why) }
            }
        },
        RunError::Invalid(message) | RunError::Recording(message) => refused(ErrorCode::InvalidParams, message),
    }
}

pub fn read<T: DeserializeOwned>(method: Method, params: Value) -> Result<T, Refused> {
    serde_path_to_error::deserialize(params).map_err(|error| {
        let message = match error.path().to_string() {
            path if path == "." => error.into_inner().to_string(),
            path => format!("{path}: {}", error.into_inner()),
        };
        refused(ErrorCode::InvalidParams, format!("{}: {message}", method.as_str()))
    })
}

/// How a run's outcome is answered. `failure` is the first callback the client failed, which stopped the run.
pub fn reply(
    outcome: Result<RunResult, RunError>,
    failure: Option<ClientError>,
    run_id: &str,
) -> Result<RunResult, Refused> {
    match outcome {
        Ok(mut result) => {
            if let Some(frame) = result.final_frame.as_ref() {
                let sha256 = sha256_hex(frame);
                if !result.artifacts.iter().any(|artifact| {
                    artifact.kind == fastbrowse_core::models::ArtifactKind::Screenshot && artifact.sha256 == sha256
                }) {
                    result.artifacts.push(fastbrowse_core::models::Artifact {
                        kind: fastbrowse_core::models::ArtifactKind::Screenshot,
                        name: "screenshot.png".into(),
                        mime_type: "image/png".into(),
                        size_bytes: frame.len() as i64,
                        sha256,
                        uri: format!("data:image/png;base64,{}", base64::encode(frame)),
                    });
                }
            }
            Ok(result)
        }
        Err(RunError::AfterSpending { error, receipt }) => match reply(Err(*error), failure, run_id) {
            Ok(mut result) => {
                result.steps = receipt.steps;
                result.cost = receipt.cost;
                result.recordings = receipt.recordings;
                Ok(result)
            }
            Err(mut error) => {
                error.data = Some(Box::new(receipt));
                Err(error)
            }
        },
        Err(RunError::Configuration(message)) => Err(refused(ErrorCode::Configuration, message)),
        // A callback's failure stopped the run, and the reply says what the client failed, with what the run did and
        // spent before then.
        Err(RunError::Cancelled(receipt)) => match failure {
            Some(failure) => Ok(options::cancelled_result(failure.failure_kind(), failure.to_string(), receipt)),
            None => {
                let why = receipt
                    .reason
                    .as_deref()
                    .map_or_else(|| format!("run {} was cancelled", repr(run_id)), str::to_owned);
                Err(Refused { data: Some(Box::new(receipt)), ..refused(ErrorCode::Cancelled, why) })
            }
        },
        Err(RunError::UnsupportedSchema(message)) => Err(refused(ErrorCode::UnsupportedSchema, message)),
        Err(error @ (RunError::Invalid(_) | RunError::Recording(_))) => {
            log::error(&format!("serve: run {} failed: {error}", repr(run_id)));
            Ok(options::error_result(error.failure_kind(), error.to_string()))
        }
    }
}

impl RunContext {
    /// Ask the client, and wait for its answer as long as it takes, or until the run is stopped (None).
    ///
    /// There is no timeout here. What is waiting is a run, and its `max_seconds` already bounds it.
    async fn ask(
        &self,
        method: ServerMethod,
        params: Value,
        failure: Option<String>,
    ) -> Option<Result<Value, ClientError>> {
        let (sender, answer) = oneshot::channel();
        let id = {
            let mut state = self.server.state();
            state.last_request_id += 1;
            let id = state.last_request_id;
            state.pending.insert(id, Question { method, answer: sender, failure });
            id
        };
        self.server.write(&ServerRequest { jsonrpc: JsonRpc, id, method, params }).await;
        let outcome = self.cancel.guard(answer).await;
        self.server.state().pending.remove(&id);
        match outcome {
            Ok(Ok(answer)) => Some(answer),
            _ => None,
        }
    }

    /// End the run on a callback the client failed: the failure is kept for the reply, and the run is stopped.
    fn fail<T: Default>(&self, failure: ClientError) -> T {
        self.failure.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_or_insert(failure);
        self.cancel.trip();
        T::default()
    }
}

/// The client's answer to `run/until`, named by what was expected and never by what came.
fn strict_bool(value: Value) -> Result<bool, ClientError> {
    value.as_bool().ok_or_else(|| ClientError {
        method: ServerMethod::RunUntil,
        message: "the result cannot be used: expected true or false".into(),
        code: None,
    })
}

/// What a failed `secrets/resolve` says in place of the client's message. A client's own account of why it has no
/// value may quote the value, and the run's result is read by people and models the value is kept from.
pub fn secret_failure(name: &str) -> String {
    format!("the client could not resolve the secret {}", repr(name))
}

/// The client's answer to `secrets/resolve`: a string, or null for none.
pub fn secret_value(answer: Value) -> Result<Option<String>, ClientError> {
    match answer {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value)),
        _ => Err(ClientError {
            method: ServerMethod::SecretsResolve,
            message: "the result cannot be used: expected a string or null".into(),
            code: None,
        }),
    }
}

/// A run's `SecretResolver` for values the client holds. Each one is asked for as it is typed, and none is kept. The
/// run applies each ref's origin rule before it asks.
struct ClientSecrets {
    refs: Vec<SecretRef>,
    resolve: Resolve,
}

impl SecretResolver for ClientSecrets {
    fn available(&self) -> Vec<SecretRef> {
        self.refs.clone()
    }

    fn resolve<'a>(&'a self, name: &'a str, origin: &'a str) -> BoxFuture<'a, Option<String>> {
        (self.resolve)(name.to_string(), origin.to_string())
    }
}

/// The id to answer a request that could not be read as one, when it at least had a usable id.
fn id_of(payload: &Value) -> Option<RequestId> {
    match payload.get("id")? {
        Value::String(id) => Some(RequestId::Str(id.clone())),
        id => id.as_i64().map(RequestId::Int),
    }
}

/// The settings a run is checked against: the environment, then `.env`.
pub fn load_settings() -> SettingsSource {
    Arc::new(Settings::load)
}
