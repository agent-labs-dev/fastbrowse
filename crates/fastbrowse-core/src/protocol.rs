//! The messages `fastbrowse serve` exchanges with its client, and the version
//! of that exchange.
//!
//! JSON-RPC 2.0, one message per line, each written as `model_dump_json()` writes it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::models::{
    Authorization, BrowserUsed, CloudRegion, CostBreakdown, Event, Image, Limits, LocalChrome, Operation, RunResult,
    SecretRef, StepResult,
};
use crate::py::{base64, lax};
use crate::schema::{Field, Mode, ModelTy, Schema, Ty, definitions};

/// Changes only when the wire format does, so it is not the package version: a release that leaves the messages alone
/// leaves this alone, and an SDK can tell a binary it cannot talk to from one that is merely newer.
pub const PROTOCOL_VERSION: i64 = 12;

/// `StrictInt | StrictStr`. Strict, because JSON-RPC echoes the id back and a `true` read as 1 would answer a request
/// nobody sent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestId {
    Int(i64),
    Str(String),
}

impl Serialize for RequestId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RequestId::Int(id) => serializer.serialize_i64(*id),
            RequestId::Str(id) => serializer.serialize_str(id),
        }
    }
}

impl<'de> Deserialize<'de> for RequestId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::String(id) => Ok(RequestId::Str(id)),
            value => lax::strict_int_of(&value).map(RequestId::Int).map_err(serde::de::Error::custom),
        }
    }
}

str_enum! {
    /// What a client can ask of the server.
    doc: "What a client can ask of the server.";
    pub enum Method {
        Initialize = "initialize",
        Run = "run",
        RunCancel = "run/cancel",
        RunSteer = "run/steer",
        SessionOpen = "session/open",
        SessionAct = "session/act",
        SessionDone = "session/done",
        SessionGiveUp = "session/give_up",
        SessionClose = "session/close",
        Shutdown = "shutdown",
    }
}

str_enum! {
    /// What the server sends without being asked.
    doc: "What the server sends without being asked.";
    pub enum ServerMethod {
        RunAuthorize = "run/authorize",
        RunEvent = "run/event",
        RunFrame = "run/frame",
        RunUntil = "run/until",
        SecretsResolve = "secrets/resolve",
    }
}

/// Every code an error reply can carry: the JSON-RPC standard ones, then this protocol's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
    // JSON-RPC reserves -32000 to -32099 for the server's own errors.
    Busy,
    Cancelled,
    Configuration,
    UnsupportedSchema,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 9] = [
        ErrorCode::ParseError,
        ErrorCode::InvalidRequest,
        ErrorCode::MethodNotFound,
        ErrorCode::InvalidParams,
        ErrorCode::InternalError,
        ErrorCode::Busy,
        ErrorCode::Cancelled,
        ErrorCode::Configuration,
        ErrorCode::UnsupportedSchema,
    ];

    pub fn code(self) -> i64 {
        match self {
            ErrorCode::ParseError => -32700,
            ErrorCode::InvalidRequest => -32600,
            ErrorCode::MethodNotFound => -32601,
            ErrorCode::InvalidParams => -32602,
            ErrorCode::InternalError => -32603,
            ErrorCode::Busy => -32001,
            ErrorCode::Cancelled => -32002,
            ErrorCode::Configuration => -32003,
            ErrorCode::UnsupportedSchema => -32004,
        }
    }

    pub fn from_code(code: i64) -> Option<ErrorCode> {
        ErrorCode::ALL.into_iter().find(|c| c.code() == code)
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.code())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let code = lax::int(d)?;
        ErrorCode::from_code(code).ok_or_else(|| serde::de::Error::custom(format!("{code} is not a known error code")))
    }
}

literal_tag!(JsonRpc = "2.0");

/// `dict[str, Any] | list[Any] | None`. JSON-RPC also allows params by position. No method here takes them, and
/// accepting the shape lets the refusal be "invalid params" for that method instead of "invalid request".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Params {
    Named(serde_json::Map<String, Value>),
    Positional(Vec<Value>),
}

/// A call in either direction. One without an id is a notification and gets no reply. Unknown members are ignored.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub jsonrpc: JsonRpc,
    #[serde(default)]
    pub id: Option<RequestId>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Params>,
}

/// Learnt from and masked, as every door reads a message: its id, method and params are the caller's, and a derived
/// `Debug` printed an address's credential in any of them whole (#1381).
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::safety::debug_masked("Request", self, f)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub jsonrpc: JsonRpc,
    pub id: RequestId,
    /// `Any`, required. A missing member is refused like any other missing field.
    pub result: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    /// What a cancelled run had done, on the `cancelled` error only; absent from every other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<CancellationReceipt>,
}

/// What a cancelled run did before it stopped: the `data` of its `cancelled` error.
///
/// A cancelled run proved nothing, so this has no status and no answer. It holds what the caller is owed whatever the
/// run became: the steps it reported, every charge known when it stopped, an unpriced one as an `unknown` line, and
/// the videos finished before its browser closed. A step cut off before its event was sent was never reported, so it
/// is not among the steps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CancellationReceipt {
    /// Redacted as the step events were.
    pub steps: Vec<StepResult>,
    pub cost: CostBreakdown,
    pub recordings: Vec<PathBuf>,
    /// The browser the run drove when it stopped, and how it reached it; none when it had not reached one.
    #[serde(default)]
    pub browser: Option<Box<BrowserUsed>>,
    /// Why the run was stopped, when whoever stopped it said: the extension names the button or tab. The error's text
    /// carries it, so it stays off the wire.
    #[serde(skip)]
    pub reason: Option<Box<str>>,
}

impl CancellationReceipt {
    /// The text a stopped run's error reads.
    pub fn why(&self) -> &str {
        self.reason.as_deref().unwrap_or("the run was cancelled")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    #[serde(default)]
    pub jsonrpc: JsonRpc,
    /// Null when the request could not be read far enough to learn its id.
    #[serde(deserialize_with = "lax::nullable")]
    pub id: Option<RequestId>,
    pub error: Error,
}

/// The params of `initialize` and `shutdown`: none, and an unknown one refused.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoParams {}

/// The client's side of the handshake.
///
/// Unknown fields are allowed here and nowhere else: a client on a later protocol may send some, and it has to get
/// the server's version back to report the mismatch, which a refusal of its params would hide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    #[serde(deserialize_with = "lax::strict_int")]
    pub protocol_version: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeResult {
    #[serde(deserialize_with = "lax::int")]
    pub protocol_version: i64,
    pub fastbrowse_version: String,
}

/// Bytes that travel as base64: read with `b64decode`'s leniency, written in the standard alphabet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Base64Bytes(pub Vec<u8>);

impl Serialize for Base64Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Base64Bytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        base64::decode(&text)
            .map(Base64Bytes)
            .map_err(|error| serde::de::Error::custom(format!("Base64 decoding error: '{error}'")))
    }
}

/// An `Attachment` as it travels: JSON has no bytes, so the content is base64.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunAttachment {
    pub name: String,
    pub mime_type: String,
    pub content: Base64Bytes,
}

fn run_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if id.is_empty() {
        return Err(serde::de::Error::custom("run_id must not be empty"));
    }
    Ok(id)
}

/// One run's arguments: what the CLI's flags, a `run` request, the MCP `browse` tool and the Python and Node `run_task`
/// all describe. The caller's own objects (its callbacks, its model clients, a browser key) are not among them.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunTask {
    pub task: String,
    #[serde(default)]
    pub start: Option<String>,
    /// Background the run may use and never reads as the task, such as where the request came from.
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub inputs: Option<IndexMap<String, String>>,
    #[serde(default)]
    pub attachments: Vec<RunAttachment>,
    #[serde(default)]
    pub limits: Option<Limits>,
    #[serde(default)]
    pub authorization: Option<Authorization>,
    /// The shape of `RunResult.data`, as JSON Schema draft 2020-12 with an object at its root.
    #[serde(default)]
    pub output_schema: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub downloads: Option<PathBuf>,
    #[serde(default)]
    pub record: Option<PathBuf>,
    /// Draw the agent's cursor inside the page, so whoever watches the browser, its live view or a recording sees where
    /// each action lands. Unset draws it wherever the page can be seen, true in every run, false never. The model
    /// never sees it.
    #[serde(default, deserialize_with = "lax::opt_boolean")]
    pub cursor: Option<bool>,
    /// A browser on this machine instead of a Browser Use Cloud browser: the user's own Chrome through the fastbrowse
    /// extension, or a Chrome the run starts when `launch`, a headed window or a kept profile asks for one.
    #[serde(default)]
    pub local: bool,
    /// Start a separate local Chrome instead of driving the user's own through the extension. Implies `local`.
    #[serde(default)]
    pub launch: bool,
    /// Which local Chrome, and how. A headed window or a kept profile implies `launch`.
    #[serde(default)]
    pub chrome: Option<LocalChrome>,
    #[serde(default)]
    pub cloud_profile: Option<String>,
    #[serde(default)]
    pub cdp_url: Option<String>,
    #[serde(default)]
    pub cdp_port: Option<u16>,
    #[serde(default)]
    pub attach: bool,
    #[serde(default)]
    pub target_match: Option<String>,
    /// Bring the run's tab and its browser window to the front, to watch it.
    #[serde(default)]
    pub foreground: bool,
    /// The two-letter country a cloud browser browses from; the United States when none is given.
    #[serde(default)]
    pub proxy_country: Option<String>,
    #[serde(default)]
    pub viewport: Option<(u32, u32)>,
    #[serde(default)]
    pub cloud_extensions: Vec<String>,
    /// How long a cloud browser may live; 60 minutes when none is given.
    #[serde(default)]
    pub cloud_timeout_minutes: Option<u32>,
    /// The Browser Use Cloud region a cloud browser runs in (`us` or `eu`).
    #[serde(default)]
    pub cloud_region: Option<CloudRegion>,
    /// Let the cloud live viewer resize the remote viewport; off by default to preserve stealth dimensions.
    #[serde(default)]
    pub cloud_allow_resizing: bool,
    /// Optional Browser Use Cloud network policy UUID to attach to the cloud browser.
    #[serde(default)]
    pub cloud_network_policy_id: Option<String>,
    /// Whether Browser Use Cloud solves CAPTCHAs automatically; true when none is given.
    #[serde(default, deserialize_with = "lax::opt_boolean")]
    pub cloud_solve_captchas: Option<bool>,
    /// Whether Browser Use Cloud's built-in PDF renderer is enabled; true when none is given.
    #[serde(default, deserialize_with = "lax::opt_boolean")]
    pub cloud_pdf_renderer_enabled: Option<bool>,
    /// Disable the Browser Use Cloud proxy (direct connection, serializing `proxyCountryCode: null`).
    #[serde(default)]
    pub cloud_no_proxy: bool,
    /// Optional key-value metadata labels attached to the Browser Use Cloud browser (at most 10 entries).
    #[serde(default)]
    pub cloud_metadata: Option<BTreeMap<String, String>>,
    /// The only origins the run may open, each exact.
    #[serde(default)]
    pub allowed_origins: Option<Vec<String>>,
    /// Read every page over HTTP and start no browser.
    #[serde(default)]
    pub fetch: bool,
    /// Start a browser from the first step, rather than reading over HTTP until the task needs one.
    #[serde(default)]
    pub browser: bool,
    /// Drive the user's own browser through the fastbrowse extension, in a tab group of the run's own.
    #[serde(default)]
    pub extension: bool,
    /// Which browser the extension is connected in, by the label its popup shows, when there is more than one. Implies
    /// `extension`.
    #[serde(default)]
    pub extension_browser: Option<String>,
}

/// A task's start and DevTools endpoint can carry credentials, so it prints masked (`debug_masked`).
impl std::fmt::Debug for RunTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::safety::debug_masked("RunTask", self, f)
    }
}

impl RunTask {
    /// Whether the run drives the user's browser through the fastbrowse extension: named with `extension`, or a
    /// `local` run that asked for no Chrome of its own (#1005).
    pub fn wants_extension(&self) -> bool {
        self.extension || self.extension_browser.is_some() || self.local_means_extension()
    }

    /// Whether `local` alone reaches the user's own browser. A signed-out Chrome cannot do a signed-in task, so a
    /// separate one starts only when `launch`, a binary, a headed window or a kept profile asks for it, and a browserless
    /// or attached run keeps its own meaning.
    pub fn local_means_extension(&self) -> bool {
        let launched = self.launch
            || self
                .chrome
                .as_ref()
                .is_some_and(|chrome| chrome.headed || chrome.profile.is_some() || chrome.binary.is_some());
        self.local && !launched && !self.fetch && self.cdp_url.is_none() && self.cdp_port.is_none()
    }
}

/// One run: the run's arguments, and what the server needs to talk to the client about it.
///
/// The reply is the `RunResult`. No API key is among the fields: model and browser keys come from the environment
/// the server inherited.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunParams {
    /// Chosen by the client, and carried by every message the server sends about this run.
    pub run_id: String,
    /// The secrets the client holds, by name and origin. A value is asked for with `secrets/resolve`.
    pub secrets: Vec<SecretRef>,
    /// Send the active tab as `run/frame` notifications while the run goes on. Off, the page is never filmed.
    pub frames: bool,
    /// Whether the client holds a check of its own. The check stays there: the server asks it with `run/until`.
    pub until: bool,
    /// Whether the client can answer for the person: a held irreversible step is asked with `run/authorize` instead of
    /// stopping the run.
    pub authorize: bool,
    #[serde(flatten)]
    pub run: RunTask,
}

/// The fields of `RunParams` that are about the exchange rather than the run.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(deserialize_with = "run_id")]
    run_id: String,
    #[serde(default)]
    secrets: Vec<SecretRef>,
    #[serde(default)]
    frames: bool,
    #[serde(default)]
    until: bool,
    #[serde(default)]
    authorize: bool,
}

/// `value` read as `T`, its error naming the field at fault, since the caller's own path ends at this map.
fn located<T: serde::de::DeserializeOwned, E: serde::de::Error>(value: Value) -> Result<T, E> {
    serde_path_to_error::deserialize(value).map_err(|error| match error.path().to_string() {
        path if path == "." => E::custom(error.into_inner()),
        path => E::custom(format!("{path}: {}", error.into_inner())),
    })
}

impl<'de> Deserialize<'de> for RunParams {
    /// Split by hand, since a flattened struct accepts any field: a misspelled option must be refused, not dropped.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut run = serde_json::Map::<String, Value>::deserialize(d)?;
        let envelope: serde_json::Map<String, Value> = ["run_id", "secrets", "frames", "until", "authorize"]
            .into_iter()
            .filter_map(|key| run.remove(key).map(|value| (key.to_string(), value)))
            .collect();
        let envelope: Envelope = located(Value::Object(envelope))?;
        let run: RunTask = located(Value::Object(run))?;
        Ok(RunParams {
            run_id: envelope.run_id,
            secrets: envelope.secrets,
            frames: envelope.frames,
            until: envelope.until,
            authorize: envelope.authorize,
            run,
        })
    }
}

/// Which run to stop. One that is not active, because it finished or never was, is left as it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCancelParams {
    pub run_id: String,
}

/// The person's words for a running run. The driver reads them at its next turn, as the person's instruction, and the
/// first step recorded after that turn carries `steer_id` in its `steer_ids`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSteerParams {
    pub run_id: String,
    /// Chosen by the client; the first step recorded after the turn that read `text` lists it in `steer_ids`.
    pub steer_id: String,
    pub text: String,
}

fn session_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if id.is_empty() {
        return Err(serde::de::Error::custom("session_id must not be empty"));
    }
    Ok(id)
}

/// One non-terminal browser action an internal or external driver asks fastbrowse to execute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum SessionAction {
    Click {
        id: String,
    },
    Type {
        id: String,
        text: String,
    },
    Edit {
        id: String,
        old: String,
        new: String,
    },
    TypeSecret {
        id: String,
        name: String,
    },
    Select {
        id: String,
        option: String,
    },
    Key {
        id: String,
        key: String,
    },
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        down: bool,
    },
    Goto {
        url: String,
    },
    Drag {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
    Upload {
        id: String,
        file: String,
    },
    Hover {
        id: String,
    },
    SwitchTab {
        tab: String,
    },
    Back,
    ReadText {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<String>,
        from: u64,
        lines: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        find: Option<String>,
    },
    ReadControls {
        from: u64,
        count: u64,
    },
    Close,
    Screenshot,
    Wait {
        seconds: f64,
    },
    Dialog,
}

str_enum! {
    /// Why an externally driven action batch stopped.
    doc: "Why an externally driven action batch stopped.";
    pub enum SessionStopReason {
        Completed = "completed",
        PageChanged = "page_changed",
        Refused = "refused",
        Screenshot = "screenshot",
        Terminal = "terminal",
    }
}

str_enum! {
    /// What happened to one action in a `session/act` batch.
    doc: "What happened to one action in a `session/act` batch.";
    pub enum SessionActionOutcome {
        Executed = "executed",
        Refused = "refused",
        Failed = "failed",
        Redrawn = "redrawn",
        Read = "read",
        Screenshot = "screenshot",
    }
}

/// One action from a `session/act` request that ran, paired with its input index and outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRanAction {
    pub index: usize,
    pub action: SessionAction,
    pub outcome: SessionActionOutcome,
}

/// The masked page state returned to an external driver after opening, acting, or a refused `done`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionPage {
    pub url: String,
    pub title: String,
    pub rendered: String,
    pub notices: Vec<String>,
    pub screenshot: Option<Image>,
    pub step: usize,
}

str_enum! {
    /// Why an external driver gives up on a session short of `done`.
    doc: "Why an external driver gives up on a session short of `done`.";
    pub enum SessionGiveUpStatus {
        NeedsLogin = "needs_login",
        NeedsInput = "needs_input",
        BotCheck = "bot_check",
        Refused = "refused",
        SiteFailed = "site_failed",
    }
}

/// The passages one top-level field of `data` came from, quoted verbatim from shown pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDataCite {
    pub field: String,
    pub quotes: Vec<String>,
}

/// One claim supplied by an external driver at `session/done`, citing verbatim page quotes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionClaim {
    pub text: String,
    pub quotes: Vec<String>,
    #[serde(default)]
    pub pages: Vec<String>,
    #[serde(default)]
    pub tally: Option<Value>,
    #[serde(default)]
    pub within: Option<Value>,
}

/// The params of `session/open`: the task, browser options, and server callbacks for an externally driven session.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionOpenParams {
    pub session_id: String,
    pub secrets: Vec<SecretRef>,
    pub frames: bool,
    pub until: bool,
    pub authorize: bool,
    #[serde(flatten)]
    pub run: RunTask,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionEnvelope {
    #[serde(deserialize_with = "session_id")]
    session_id: String,
    #[serde(default)]
    secrets: Vec<SecretRef>,
    #[serde(default)]
    frames: bool,
    #[serde(default)]
    until: bool,
    #[serde(default)]
    authorize: bool,
}

impl<'de> Deserialize<'de> for SessionOpenParams {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut run = serde_json::Map::<String, Value>::deserialize(d)?;
        let envelope: serde_json::Map<String, Value> = ["session_id", "secrets", "frames", "until", "authorize"]
            .into_iter()
            .filter_map(|key| run.remove(key).map(|value| (key.to_string(), value)))
            .collect();
        let envelope: SessionEnvelope = located(Value::Object(envelope))?;
        let run: RunTask = located(Value::Object(run))?;
        Ok(SessionOpenParams {
            session_id: envelope.session_id,
            secrets: envelope.secrets,
            frames: envelope.frames,
            until: envelope.until,
            authorize: envelope.authorize,
            run,
        })
    }
}

/// The reply of `session/open`: the initial masked page and any immediate terminal result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionOpenResult {
    pub session_id: String,
    pub page: SessionPage,
    pub terminal_result: Option<RunResult>,
}

/// The params of `session/act`: one or more browser actions to execute in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionActParams {
    #[serde(deserialize_with = "session_id")]
    pub session_id: String,
    pub actions: Vec<SessionAction>,
}

/// The reply of `session/act`: which actions ran, why the batch stopped, and the resulting page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionActResult {
    pub session_id: String,
    pub stop_reason: SessionStopReason,
    pub stopped_at: Option<usize>,
    pub ran: Vec<SessionRanAction>,
    pub page: SessionPage,
    pub terminal_result: Option<RunResult>,
}

/// The params of `session/done`: an external driver's proposed completion with cited claims and optional data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDoneParams {
    #[serde(deserialize_with = "session_id")]
    pub session_id: String,
    #[serde(default)]
    pub answer: Vec<SessionClaim>,
    #[serde(default)]
    pub numbered: bool,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub cites: Vec<SessionDataCite>,
}

/// The reply of `session/done`: either an accepted terminal `RunResult`, or a refusal with notices to act on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDoneResult {
    pub session_id: String,
    pub accepted: bool,
    pub page: Option<SessionPage>,
    pub result: Option<RunResult>,
}

/// The params of `session/give_up`: end the session with a non-complete status and reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionGiveUpParams {
    #[serde(deserialize_with = "session_id")]
    pub session_id: String,
    pub status: SessionGiveUpStatus,
    pub reason: String,
}

/// The reply of `session/give_up`: the terminal `RunResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionGiveUpResult {
    pub session_id: String,
    pub result: RunResult,
}

/// The params of `session/close`: tear down the session and release its browser and recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCloseParams {
    #[serde(deserialize_with = "session_id")]
    pub session_id: String,
}

/// The reply of `session/close`: the final `RunResult` if the session reached one, else a `CancellationReceipt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCloseResult {
    pub session_id: String,
    pub result: Option<RunResult>,
    pub receipt: Option<CancellationReceipt>,
}

/// The params of `run/event`: one thing a run did, written before that run's reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEvent {
    pub run_id: String,
    pub event: Event,
}

/// The params of `run/frame`: the active tab as it looked a moment ago. Sent only to a run that set `frames`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunFrame {
    pub run_id: String,
    /// One JPEG.
    pub frame: Image,
}

/// A message from the server that takes no reply. It has no `id` member at all, which is what marks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    #[serde(default)]
    pub jsonrpc: JsonRpc,
    pub method: ServerMethod,
    pub params: Value,
}

/// A call from the server that the client answers, with a `Response` or an `ErrorResponse` carrying its id.
///
/// The ids are the server's own and count up from one. A reply is told from a request by having no `method`, so a
/// client's ids may be the same numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerRequest {
    #[serde(default)]
    pub jsonrpc: JsonRpc,
    #[serde(deserialize_with = "lax::int")]
    pub id: i64,
    pub method: ServerMethod,
    pub params: Value,
}

/// The params of `secrets/resolve`: one value the run is about to type. The reply is the value, or null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretsResolveParams {
    pub run_id: String,
    pub name: String,
    /// Where it will be typed. The server has already checked it against the origins the ref declared.
    pub origin: String,
}

/// The params of `run/until`: the address a run ended on. The reply is a boolean, and false keeps the run from
/// `complete`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunUntilParams {
    pub run_id: String,
    pub url: String,
}

/// The params of `run/authorize`: an irreversible step the run holds for the person. The reply is a boolean: true lets
/// the step go ahead and false declines it for good. An error or any other reply is no answer: the step is refused
/// once, and the driver picks another step. Sent only to a run that set `authorize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunAuthorizeParams {
    pub run_id: String,
    pub operation: Operation,
    /// The control's label, as the run redacts what it shows a model.
    pub target: String,
    /// Why the run holds it, in the words the driver is told.
    pub reason: String,
    /// Jev's probability that the step cannot be undone.
    pub irreversible: Option<f64>,
    /// Jev's probability that the task asks for the step.
    pub requested: Option<f64>,
}

/// A model of this module that ignores a field it does not know. Its fields have no descriptions: Python's protocol
/// models never read attribute docstrings, as `Frozen` does.
fn message(name: &str, doc: Option<&str>, fields: Vec<Field>) -> ModelTy {
    let model = ModelTy { name: name.into(), module: "fastbrowse.protocol", doc: None, forbid_extra: false, fields };
    match doc {
        Some(doc) => model.doc(doc),
        None => model,
    }
}

/// A method's params, which refuse a field they do not know.
fn params(name: &str, doc: Option<&str>, fields: Vec<Field>) -> ModelTy {
    ModelTy { forbid_extra: true, ..message(name, doc, fields) }
}

fn jsonrpc() -> Field {
    Field::default("jsonrpc", JsonRpc::ty(), "2.0")
}

impl Schema for RequestId {
    fn ty() -> Ty {
        Ty::Alias("RequestId", Box::new(Ty::Union(vec![Ty::Int, Ty::Str])))
    }
}

impl Schema for ErrorCode {
    fn ty() -> Ty {
        Ty::Enum(std::sync::Arc::new(crate::schema::EnumTy {
            name: "ErrorCode",
            doc: Some("Every code an error reply can carry: the JSON-RPC standard ones, then this protocol's own."),
            values: ErrorCode::ALL.iter().map(|code| code.code().into()).collect(),
        }))
    }
}

impl Schema for Request {
    fn ty() -> Ty {
        let positional = Ty::Union(vec![Ty::map(Ty::Any), Ty::list(Ty::Any)]);
        message(
            "Request",
            Some("A call in either direction. One without an id is a notification and gets no reply."),
            vec![
                jsonrpc(),
                Field::default("id", Ty::optional(RequestId::ty()), Value::Null),
                Field::required("method", Ty::Str),
                Field::default("params", Ty::optional(positional), Value::Null),
            ],
        )
        .ty()
    }
}

impl Schema for Response {
    fn ty() -> Ty {
        message(
            "Response",
            None,
            vec![jsonrpc(), Field::required("id", RequestId::ty()), Field::required("result", Ty::Any)],
        )
        .ty()
    }
}

impl Schema for Error {
    fn ty() -> Ty {
        message(
            "Error",
            None,
            vec![
                Field::required("code", ErrorCode::ty()),
                Field::required("message", Ty::Str),
                Field::default("data", Ty::optional(CancellationReceipt::ty()), Value::Null).omitted_when_empty(),
            ],
        )
        .ty()
    }
}

impl Schema for CancellationReceipt {
    fn ty() -> Ty {
        message(
            "CancellationReceipt",
            Some(
                "What a cancelled run did before it stopped: the `data` of its `cancelled` error.\n\nA cancelled run proved nothing, so this has no status and no answer. It holds what the caller is owed\nwhatever the run became: the steps it reported, every charge known when it stopped, an unpriced one as an\n`unknown` line, and the videos finished before its browser closed. A step cut off before its event was sent\nwas never reported, so it is not among the steps.",
            ),
            vec![
                Field::required("steps", Ty::list(StepResult::ty())),
                Field::required("cost", CostBreakdown::ty()),
                Field::required("recordings", Ty::list(Ty::Path)),
                Field::default("browser", Ty::optional(BrowserUsed::ty()), Value::Null),
            ],
        )
        .ty()
    }
}

impl Schema for ErrorResponse {
    fn ty() -> Ty {
        message(
            "ErrorResponse",
            None,
            vec![
                jsonrpc(),
                Field::required("id", Ty::optional(RequestId::ty())),
                Field::required("error", Error::ty()),
            ],
        )
        .ty()
    }
}

impl Schema for NoParams {
    fn ty() -> Ty {
        params("NoParams", None, vec![]).ty()
    }
}

impl Schema for InitializeParams {
    fn ty() -> Ty {
        message(
            "InitializeParams",
            Some(
                "The client's side of the handshake.\n\nUnknown fields are allowed here and nowhere else: a client on a later protocol may send some, and it has to\nget the server's version back to report the mismatch, which a refusal of its params would hide.",
            ),
            vec![Field::required("protocol_version", Ty::Int)],
        )
        .ty()
    }
}

impl Schema for InitializeResult {
    fn ty() -> Ty {
        message(
            "InitializeResult",
            None,
            vec![Field::required("protocol_version", Ty::Int), Field::required("fastbrowse_version", Ty::Str)],
        )
        .ty()
    }
}

impl Schema for RunAttachment {
    fn ty() -> Ty {
        params(
            "RunAttachment",
            Some("An `Attachment` as it travels: JSON has no bytes, so the content is base64."),
            vec![
                Field::required("name", Ty::Str),
                Field::required("mime_type", Ty::Str),
                Field::required("content", Ty::Base64),
            ],
        )
        .ty()
    }
}

/// `RunTask`'s fields, which `RunParams` carries beside its own.
/// `RunTask`'s fields as its schema describes them, for code that reads every one of them by its type.
pub fn run_task_fields() -> Vec<Field> {
    let text = || Ty::optional(Ty::Str);
    let path = || Ty::optional(Ty::Path);
    let none = || Value::Null;
    let empty = || Value::Array(vec![]);
    let count = |maximum: u32| Ty::Int.constrained("minimum", 0).constrained("maximum", maximum);
    vec![
        Field::required("task", Ty::Str),
        Field::default("start", text(), none()),
        Field::default("context", text(), none()),
        Field::default("inputs", Ty::optional(Ty::map(Ty::Str)), none()),
        Field::default("attachments", Ty::list(RunAttachment::ty()), empty()),
        Field::default("limits", Ty::optional(Limits::ty()), none()),
        Field::default("authorization", Ty::optional(Authorization::ty()), none()),
        Field::default("output_schema", Ty::optional(Ty::map(Ty::Any)), none()),
        Field::default("downloads", path(), none()),
        Field::default("record", path(), none()),
        Field::default("cursor", Ty::optional(Ty::Bool), none()),
        Field::default("local", Ty::Bool, false),
        Field::default("launch", Ty::Bool, false),
        Field::default("chrome", Ty::optional(LocalChrome::ty()), none()),
        Field::default("cloud_profile", text(), none()),
        Field::default("cdp_url", text(), none()),
        Field::default("cdp_port", Ty::optional(count(u16::MAX.into())), none()),
        Field::default("attach", Ty::Bool, false),
        Field::default("target_match", text(), none()),
        Field::default("foreground", Ty::Bool, false),
        Field::default("proxy_country", text(), none()),
        Field::default("viewport", Ty::optional(Ty::Tuple(vec![count(u32::MAX), count(u32::MAX)])), none()),
        Field::default("cloud_extensions", Ty::list(Ty::Str), empty()),
        Field::default("cloud_timeout_minutes", Ty::optional(count(u32::MAX)), none()),
        Field::default("cloud_region", Ty::optional(CloudRegion::ty()), none()),
        Field::default("cloud_allow_resizing", Ty::Bool, false),
        Field::default("cloud_network_policy_id", text(), none()),
        Field::default("cloud_solve_captchas", Ty::optional(Ty::Bool), none()),
        Field::default("cloud_pdf_renderer_enabled", Ty::optional(Ty::Bool), none()),
        Field::default("cloud_no_proxy", Ty::Bool, false),
        Field::default("cloud_metadata", Ty::optional(Ty::map(Ty::Str)), none()),
        Field::default("allowed_origins", Ty::optional(Ty::list(Ty::Str)), none()),
        Field::default("fetch", Ty::Bool, false),
        Field::default("browser", Ty::Bool, false),
        Field::default("extension", Ty::Bool, false),
        Field::default("extension_browser", text(), none()),
    ]
}

impl Schema for RunParams {
    fn ty() -> Ty {
        let mut fields = vec![
            Field::required("run_id", Ty::Str.constrained("minLength", 1)),
            Field::default("secrets", Ty::list(SecretRef::ty()), Value::Array(vec![])),
            Field::default("frames", Ty::Bool, false),
            Field::default("until", Ty::Bool, false),
            Field::default("authorize", Ty::Bool, false),
        ];
        fields.extend(run_task_fields());
        params(
            "RunParams",
            Some(
                "One run: the run's arguments, and what the server needs to talk to the client about it.\n\nThe reply is the `RunResult`. No API key is among the fields: model and browser keys come from the\nenvironment the server inherited.",
            ),
            fields,
        )
        .ty()
    }
}

impl Schema for RunCancelParams {
    fn ty() -> Ty {
        params(
            "RunCancelParams",
            Some(
                "Which run to stop. One that is not active, because it finished or never was, is left as it is.\n\nThe reply says only that the request was read. The run's own reply is what says it was cancelled: the\n`cancelled` error, written after its browser has closed.",
            ),
            vec![Field::required("run_id", Ty::Str)],
        )
        .ty()
    }
}

impl Schema for RunSteerParams {
    fn ty() -> Ty {
        params(
            "RunSteerParams",
            Some(
                "The person's words for a running run. The driver reads them at its next turn, as the person's instruction,\nand the first step recorded after that turn lists `steer_id` in its `steer_ids`. A steer whose id appears on no\nstep was not read before the run ended, or was read by the turn that ended it: the run's end is the signal.\n\nThe reply says only that the request was read. A run that is not active is refused.",
            ),
            vec![
                Field::required("run_id", Ty::Str),
                Field::required("steer_id", Ty::Str).doc(
                    "Chosen by the client; the first step recorded after the turn that read `text` lists it in `steer_ids`.",
                ),
                Field::required("text", Ty::Str),
            ],
        )
        .ty()
    }
}

impl Schema for SessionAction {
    fn ty() -> Ty {
        let action = |name: &str, tool: &str, mut extra: Vec<Field>| {
            let mut fields = vec![Field::required("tool", Ty::literal(tool))];
            fields.append(&mut extra);
            params(name, None, fields).ty()
        };
        let uint = || Ty::Int.ge(0);
        Ty::Alias(
            "SessionAction",
            Box::new(Ty::Union(vec![
                action("ClickAction", "click", vec![Field::required("id", Ty::Str)]),
                action("TypeAction", "type", vec![Field::required("id", Ty::Str), Field::required("text", Ty::Str)]),
                action(
                    "EditAction",
                    "edit",
                    vec![
                        Field::required("id", Ty::Str),
                        Field::required("old", Ty::Str),
                        Field::required("new", Ty::Str),
                    ],
                ),
                action(
                    "TypeSecretAction",
                    "type_secret",
                    vec![Field::required("id", Ty::Str), Field::required("name", Ty::Str)],
                ),
                action(
                    "SelectAction",
                    "select",
                    vec![Field::required("id", Ty::Str), Field::required("option", Ty::Str)],
                ),
                action("KeyAction", "key", vec![Field::required("id", Ty::Str), Field::required("key", Ty::Str)]),
                action(
                    "ScrollAction",
                    "scroll",
                    vec![Field::default("id", Ty::optional(Ty::Str), Value::Null), Field::required("down", Ty::Bool)],
                ),
                action("GotoAction", "goto", vec![Field::required("url", Ty::Str)]),
                action(
                    "DragAction",
                    "drag",
                    vec![Field::required("id", Ty::Str), Field::default("to", Ty::optional(Ty::Str), Value::Null)],
                ),
                action(
                    "UploadAction",
                    "upload",
                    vec![Field::required("id", Ty::Str), Field::required("file", Ty::Str)],
                ),
                action("HoverAction", "hover", vec![Field::required("id", Ty::Str)]),
                action("SwitchTabAction", "switch_tab", vec![Field::required("tab", Ty::Str)]),
                action("BackAction", "back", vec![]),
                action(
                    "ReadTextAction",
                    "read_text",
                    vec![
                        Field::default("page", Ty::optional(Ty::Str), Value::Null),
                        Field::required("from", uint()),
                        Field::required("lines", uint()),
                        Field::default("find", Ty::optional(Ty::Str), Value::Null),
                    ],
                ),
                action(
                    "ReadControlsAction",
                    "read_controls",
                    vec![Field::required("from", uint()), Field::required("count", uint())],
                ),
                action("CloseAction", "close", vec![]),
                action("ScreenshotAction", "screenshot", vec![]),
                action("WaitAction", "wait", vec![Field::required("seconds", Ty::Float)]),
                action("DialogAction", "dialog", vec![]),
            ])),
        )
    }
}

impl Schema for SessionRanAction {
    fn ty() -> Ty {
        message(
            "SessionRanAction",
            Some("One action from a `session/act` request that ran, paired with its input index and outcome."),
            vec![
                Field::required("index", Ty::Int.ge(0)),
                Field::required("action", SessionAction::ty()),
                Field::required("outcome", SessionActionOutcome::ty()),
            ],
        )
        .ty()
    }
}

impl Schema for SessionPage {
    fn ty() -> Ty {
        message(
            "SessionPage",
            Some("The masked page state returned to an external driver after opening, acting, or a refused `done`."),
            vec![
                Field::required("url", Ty::Str),
                Field::required("title", Ty::Str),
                Field::required("rendered", Ty::Str),
                Field::required("notices", Ty::list(Ty::Str)),
                Field::required("screenshot", Ty::optional(Ty::Image)),
                Field::required("step", Ty::Int.ge(0)),
            ],
        )
        .ty()
    }
}

impl Schema for SessionDataCite {
    fn ty() -> Ty {
        params(
            "SessionDataCite",
            Some("The passages one top-level field of `data` came from, quoted verbatim from shown pages."),
            vec![Field::required("field", Ty::Str), Field::required("quotes", Ty::list(Ty::Str))],
        )
        .ty()
    }
}

impl Schema for SessionClaim {
    fn ty() -> Ty {
        params(
            "SessionClaim",
            Some("One claim supplied by an external driver at `session/done`, citing verbatim page quotes."),
            vec![
                Field::required("text", Ty::Str),
                Field::required("quotes", Ty::list(Ty::Str)),
                Field::default("pages", Ty::list(Ty::Str), Value::Array(vec![])),
                Field::default("tally", Ty::optional(Ty::JsonValue), Value::Null),
                Field::default("within", Ty::optional(Ty::JsonValue), Value::Null),
            ],
        )
        .ty()
    }
}

impl Schema for SessionOpenParams {
    fn ty() -> Ty {
        let mut fields = vec![
            Field::required("session_id", Ty::Str.constrained("minLength", 1)),
            Field::default("secrets", Ty::list(SecretRef::ty()), Value::Array(vec![])),
            Field::default("frames", Ty::Bool, false),
            Field::default("until", Ty::Bool, false),
            Field::default("authorize", Ty::Bool, false),
        ];
        fields.extend(run_task_fields());
        params(
            "SessionOpenParams",
            Some("Open an externally driven browser session and return the initial masked page."),
            fields,
        )
        .ty()
    }
}

impl Schema for SessionOpenResult {
    fn ty() -> Ty {
        message(
            "SessionOpenResult",
            Some("The reply of `session/open`: the initial masked page and any immediate terminal result."),
            vec![
                Field::required("session_id", Ty::Str),
                Field::required("page", SessionPage::ty()),
                Field::required("terminal_result", Ty::optional(RunResult::ty())),
            ],
        )
        .ty()
    }
}

impl Schema for SessionActParams {
    fn ty() -> Ty {
        params(
            "SessionActParams",
            Some("Execute one or more browser actions in an open session."),
            vec![
                Field::required("session_id", Ty::Str.constrained("minLength", 1)),
                Field::required("actions", Ty::list(SessionAction::ty()).constrained("minItems", 1)),
            ],
        )
        .ty()
    }
}

impl Schema for SessionActResult {
    fn ty() -> Ty {
        message(
            "SessionActResult",
            Some("The reply of `session/act`: which actions ran, why the batch stopped, and the resulting page."),
            vec![
                Field::required("session_id", Ty::Str),
                Field::required("stop_reason", SessionStopReason::ty()),
                Field::required("stopped_at", Ty::optional(Ty::Int.ge(0))),
                Field::required("ran", Ty::list(SessionRanAction::ty())),
                Field::required("page", SessionPage::ty()),
                Field::required("terminal_result", Ty::optional(RunResult::ty())),
            ],
        )
        .ty()
    }
}

impl Schema for SessionDoneParams {
    fn ty() -> Ty {
        params(
            "SessionDoneParams",
            Some("Propose completion of an open session with cited claims and optional structured data."),
            vec![
                Field::required("session_id", Ty::Str.constrained("minLength", 1)),
                Field::default("answer", Ty::list(SessionClaim::ty()), Value::Array(vec![])),
                Field::default("numbered", Ty::Bool, false),
                Field::default("data", Ty::optional(Ty::JsonValue), Value::Null),
                Field::default("cites", Ty::list(SessionDataCite::ty()), Value::Array(vec![])),
            ],
        )
        .ty()
    }
}

impl Schema for SessionDoneResult {
    fn ty() -> Ty {
        message(
            "SessionDoneResult",
            Some("The reply of `session/done`: either an accepted terminal `RunResult`, or a refusal with notices."),
            vec![
                Field::required("session_id", Ty::Str),
                Field::required("accepted", Ty::Bool),
                Field::required("page", Ty::optional(SessionPage::ty())),
                Field::required("result", Ty::optional(RunResult::ty())),
            ],
        )
        .ty()
    }
}

impl Schema for SessionGiveUpParams {
    fn ty() -> Ty {
        params(
            "SessionGiveUpParams",
            Some("End an open session with a non-complete status and reason."),
            vec![
                Field::required("session_id", Ty::Str.constrained("minLength", 1)),
                Field::required("status", SessionGiveUpStatus::ty()),
                Field::required("reason", Ty::Str),
            ],
        )
        .ty()
    }
}

impl Schema for SessionGiveUpResult {
    fn ty() -> Ty {
        message(
            "SessionGiveUpResult",
            Some("The reply of `session/give_up`: the terminal `RunResult`."),
            vec![Field::required("session_id", Ty::Str), Field::required("result", RunResult::ty())],
        )
        .ty()
    }
}

impl Schema for SessionCloseParams {
    fn ty() -> Ty {
        params(
            "SessionCloseParams",
            Some("Close an open session and release its browser and recording."),
            vec![Field::required("session_id", Ty::Str.constrained("minLength", 1))],
        )
        .ty()
    }
}

impl Schema for SessionCloseResult {
    fn ty() -> Ty {
        message(
            "SessionCloseResult",
            Some("The reply of `session/close`: the final `RunResult` or a `CancellationReceipt`."),
            vec![
                Field::required("session_id", Ty::Str),
                Field::required("result", Ty::optional(RunResult::ty())),
                Field::required("receipt", Ty::optional(CancellationReceipt::ty())),
            ],
        )
        .ty()
    }
}

impl Schema for RunEvent {
    fn ty() -> Ty {
        message(
            "RunEvent",
            Some("The params of `run/event`: one thing a run did, written before that run's reply."),
            vec![Field::required("run_id", Ty::Str), Field::required("event", Event::ty())],
        )
        .ty()
    }
}

impl Schema for RunFrame {
    fn ty() -> Ty {
        message(
            "RunFrame",
            Some(
                "The params of `run/frame`: the active tab as it looked a moment ago. Sent only to a run that set `frames`.",
            ),
            vec![Field::required("run_id", Ty::Str), Field::required("frame", Ty::Image)],
        )
        .ty()
    }
}

impl Schema for Notification {
    fn ty() -> Ty {
        message(
            "Notification",
            Some(
                "A message from the server that takes no reply. It has no `id` member at all, which is what marks it.",
            ),
            vec![jsonrpc(), Field::required("method", ServerMethod::ty()), Field::required("params", Ty::Any)],
        )
        .ty()
    }
}

impl Schema for ServerRequest {
    fn ty() -> Ty {
        message(
            "ServerRequest",
            Some(
                "A call from the server that the client answers, with a `Response` or an `ErrorResponse` carrying its id.\n\nThe ids are the server's own and count up from one. A client's ids may be the same numbers: a reply is\ntold from a request by having no `method`, so the two never meet.",
            ),
            vec![
                jsonrpc(),
                Field::required("id", Ty::Int),
                Field::required("method", ServerMethod::ty()),
                Field::required("params", Ty::Any),
            ],
        )
        .ty()
    }
}

impl Schema for SecretsResolveParams {
    fn ty() -> Ty {
        message(
            "SecretsResolveParams",
            Some(
                "The params of `secrets/resolve`: one value the run is about to type. The reply is the value, or null.",
            ),
            vec![
                Field::required("run_id", Ty::Str),
                Field::required("name", Ty::Str),
                Field::required("origin", Ty::Str),
            ],
        )
        .ty()
    }
}

impl Schema for RunUntilParams {
    fn ty() -> Ty {
        message(
            "RunUntilParams",
            Some(
                "The params of `run/until`: the address a run ended on. The reply is a boolean, and false keeps the run\nfrom `complete`.",
            ),
            vec![Field::required("run_id", Ty::Str), Field::required("url", Ty::Str)],
        )
        .ty()
    }
}

impl Schema for RunAuthorizeParams {
    fn ty() -> Ty {
        message(
            "RunAuthorizeParams",
            Some(
                "The params of `run/authorize`: an irreversible step the run holds for the person. The reply is a boolean:\ntrue lets the step go ahead and false declines it for good. An error or any other reply is no answer: the step is\nrefused once, and the driver picks another step. Sent only to a run that set `authorize`.",
            ),
            vec![
                Field::required("run_id", Ty::Str),
                Field::required("operation", Operation::ty()),
                Field::required("target", Ty::Str),
                Field::required("reason", Ty::Str),
                Field::required("irreversible", Ty::optional(Ty::Float)),
                Field::required("requested", Ty::optional(Ty::Float)),
            ],
        )
        .ty()
    }
}

/// `SCREAMING_SNAKE` of a variant's Rust name, the name the member had in Python.
fn member_name(variant: impl std::fmt::Debug) -> String {
    let mut name = String::new();
    for (index, letter) in format!("{variant:?}").chars().enumerate() {
        if letter.is_uppercase() && index > 0 {
            name.push('_');
        }
        name.push(letter.to_ascii_uppercase());
    }
    name
}

/// Every message on the wire as JSON Schema, one definition each under `$defs`, and beside them under `constants`
/// the values a client has to hold the same as the server: the protocol version, the error codes and the method
/// names. `constants` is no part of JSON Schema. Each client's types are generated from this document, which is
/// committed as `protocol/schema.json`.
///
/// Params are what the server reads, so a field with a default may be left out of them. Everything else is what it
/// writes, where every field is there.
pub fn schema() -> Value {
    let read = |ty: Ty| (ty, Mode::Validation);
    let written = |ty: Ty| (ty, Mode::Serialization);
    let mut document = definitions(&[
        read(params(
            "Params",
            Some("A method's params. An unknown field is refused, so a misspelled option is never dropped in silence."),
            vec![],
        )
        .ty()),
        read(NoParams::ty()),
        read(RunAttachment::ty()),
        read(RunParams::ty()),
        read(RunCancelParams::ty()),
        read(RunSteerParams::ty()),
        read(SessionOpenParams::ty()),
        read(SessionActParams::ty()),
        read(SessionDoneParams::ty()),
        read(SessionGiveUpParams::ty()),
        read(SessionCloseParams::ty()),
        written(Request::ty()),
        written(Response::ty()),
        written(Error::ty()),
        written(CancellationReceipt::ty()),
        written(ErrorResponse::ty()),
        written(InitializeParams::ty()),
        written(InitializeResult::ty()),
        written(SessionOpenResult::ty()),
        written(SessionActResult::ty()),
        written(SessionDoneResult::ty()),
        written(SessionGiveUpResult::ty()),
        written(SessionCloseResult::ty()),
        written(RunEvent::ty()),
        written(RunFrame::ty()),
        written(Notification::ty()),
        written(ServerRequest::ty()),
        written(SecretsResolveParams::ty()),
        written(RunUntilParams::ty()),
        written(RunAuthorizeParams::ty()),
        written(RunResult::ty()),
    ]);
    let members = |pairs: Vec<(String, Value)>| Value::Object(pairs.into_iter().collect());
    document["constants"] = serde_json::json!({
        "ErrorCode": members(ErrorCode::ALL.iter().map(|code| (member_name(code), code.code().into())).collect()),
        "Method": members(Method::ALL.iter().map(|method| (member_name(method), method.as_str().into())).collect()),
        "PROTOCOL_VERSION": PROTOCOL_VERSION,
        "ServerMethod": members(ServerMethod::ALL.iter().map(|method| (member_name(method), method.as_str().into())).collect()),
    });
    document
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A task printed for a log shows no credential its addresses carry: `Debug` was derived and printed them raw.
    #[test]
    fn test_a_task_and_a_browser_connection_print_their_addresses_masked() {
        let task = RunTask {
            task: "Read it".into(),
            start: Some("https://ops:Pr1nt9w@shop.test/".into()),
            cdp_url: Some("wss://ops:Cdp9w@browser.test/devtools".into()),
            ..RunTask::default()
        };
        let printed = format!("{task:?}");
        assert!(printed.contains("shop.test") && !printed.contains("9w"), "{printed}");
        let connection: crate::models::BrowserConnection =
            serde_json::from_value(serde_json::json!({"cdp_url": "wss://ops:Cdp9w@browser.test/", "remote": false}))
                .unwrap();
        assert!(!format!("{connection:?}").contains("9w"));
    }

    /// Masked after serializing, a password holding a quote, a tab or a newline was written escaped (`pa\"ss`), the
    /// escape ended the address, and the password printed whole; an input's name is printed masked as its value is.
    #[test]
    fn test_a_task_and_a_connection_print_masked_whatever_their_password_holds() {
        for password in ["Pa\"ss9w", "Pa\tss9w", "Pa\nss9w"] {
            let address = format!("https://ops:{password}@shop.test/");
            let task = RunTask {
                task: "Read it".into(),
                start: Some(address.clone()),
                inputs: Some(IndexMap::from([(address.clone(), address.clone())])),
                ..RunTask::default()
            };
            let printed = format!("{task:?}");
            assert!(printed.contains("shop.test") && !printed.contains("ss9w"), "{password:?}: {printed}");
            let connection =
                crate::models::BrowserConnection::new(format!("wss://ops:{password}@browser.test/"), false);
            let printed = format!("{connection:?}");
            assert!(printed.contains("browser.test") && !printed.contains("ss9w"), "{password:?}: {printed}");
        }
    }
    use crate::py::dump::Dump;
    use serde_json::json;

    /// A request printed for a log was derived `Debug`, so an address in its id, method or params printed whole, a
    /// password holding a quote included (#1381).
    #[test]
    fn test_a_request_prints_every_address_it_holds_masked() {
        let request: Request = serde_json::from_value(json!({
            "id": "https://ops:1d-pw@h.test/",
            "method": "https://admin:m3th\"t4il@h.test/",
            "params": {"start": "https://ops:p4r-pw@h.test/"},
        }))
        .unwrap();
        let printed = format!("{request:?}");
        assert!(printed.contains("h.test"), "{printed}");
        for password in ["1d-pw", "m3th", "t4il", "p4r-pw"] {
            assert!(!printed.contains(password), "{password}: {printed}");
        }
    }

    #[test]
    fn a_request_id_is_an_int_or_a_string_and_nothing_else() {
        assert!(serde_json::from_value::<Request>(json!({"id": true, "method": "x"})).is_err());
        assert!(serde_json::from_value::<Request>(json!({"id": 1.0, "method": "x"})).is_err());
        let request: Request = serde_json::from_value(json!({"id": "a", "method": "x", "params": [1]})).unwrap();
        assert_eq!(request.dump_json(), r#"{"jsonrpc":"2.0","id":"a","method":"x","params":[1]}"#);
        let notification: Request = serde_json::from_value(json!({"method": "x", "extra": 1})).unwrap();
        assert_eq!(notification.dump_json(), r#"{"jsonrpc":"2.0","id":null,"method":"x","params":null}"#);
    }

    #[test]
    fn an_error_reply_writes_its_code_as_a_number() {
        let reply = ErrorResponse {
            jsonrpc: JsonRpc,
            id: None,
            error: Error { code: ErrorCode::ParseError, message: "bad".into(), data: None },
        };
        assert_eq!(reply.dump_json(), r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"bad"}}"#);
    }

    #[test]
    fn only_a_cancelled_error_carries_a_receipt() {
        let receipt = CancellationReceipt {
            cost: CostBreakdown {
                lines: vec![crate::models::CostLine::new(
                    crate::models::CostComponent::Jev,
                    crate::models::CostBasis::Unknown,
                    None,
                )],
            },
            ..CancellationReceipt::default()
        };
        let error = Error { code: ErrorCode::Cancelled, message: "stopped".into(), data: Some(receipt.clone()) };
        let written = serde_json::to_value(&error).unwrap();
        assert_eq!(written["data"]["steps"], json!([]));
        assert_eq!(written["data"]["recordings"], json!([]));
        // An unpriced charge stays unpriced on the wire: no dollars are made up for it.
        assert_eq!(written["data"]["cost"]["lines"][0]["basis"], "unknown");
        assert_eq!(written["data"]["cost"]["lines"][0]["dollars"], Value::Null);
        assert_eq!(serde_json::from_value::<Error>(written).unwrap(), error);
        // A client on this protocol that reads no data, and one that is sent none, see the reply as before.
        let read: Error = serde_json::from_value(json!({"code": -32002, "message": "stopped"})).unwrap();
        assert_eq!(read.data, None);
    }

    #[test]
    fn run_params_refuse_what_they_do_not_name() {
        let unknown = serde_json::from_value::<RunParams>(json!({"run_id": "r", "task": "t", "tsak": 1}));
        assert!(unknown.unwrap_err().to_string().contains("unknown field `tsak`"));
        assert!(serde_json::from_value::<RunParams>(json!({"run_id": "", "task": "t"})).is_err());
        assert!(serde_json::from_value::<RunParams>(json!({"run_id": "r", "task": "t", "cdp_port": 70000})).is_err());
        let params: RunParams = serde_json::from_value(json!({"run_id": "r", "task": "t", "frames": true, "attachments": [{"name": "a", "mime_type": "text/plain", "content": "aGVs bG8="}], "viewport": [1280, 720]}))
            .unwrap();
        assert!(params.frames);
        assert_eq!(params.run.attachments[0].content.0, b"hello");
        assert_eq!(params.run.viewport, Some((1280, 720)));
        let written = serde_json::to_value(&params).unwrap();
        assert_eq!(serde_json::from_value::<RunParams>(written).unwrap(), params);
        let refused =
            serde_json::from_value::<RunAttachment>(json!({"name": "a", "mime_type": "m", "content": "aGVsbG8"}));
        assert!(refused.unwrap_err().to_string().contains("Base64 decoding error: 'Incorrect padding'"));
    }
}
