// Generated from protocol/schema.json, which crates/fastbrowse-core/src/protocol.rs writes.
// Do not edit: change the types there, then run `npm run generate:sdk`.

export type ArtifactKind = 'download' | 'screenshot' | 'capture';
/**
 * How a run reached the browser it drove.
 */
export type BrowserVia = 'cloud' | 'launched' | 'attached' | 'extension';
export type BrowserWarningOperation =
  | 'screencast_start'
  | 'screencast_stop'
  | 'screencast_frame_ack'
  | 'paint_keeper_attach'
  | 'popup_setup_close'
  | 'popup_setup_release'
  | 'frame_callback_shutdown'
  | 'live_frame_delivery'
  | 'download_capture';
export type BrowserWarningFailure =
  | 'browser_error'
  | 'context_lost'
  | 'browser_unavailable'
  | 'screenshots_unavailable'
  | 'navigation_timeout'
  | 'site_unreachable'
  | 'browser_unresponsive'
  | 'page_unresponsive'
  | 'origin_not_allowed'
  | 'script_error'
  | 'timeout'
  | 'callback_exception'
  | 'payload_decode'
  | 'capture_failed'
  | 'cancelled';
/**
 * A refusal the browser words the same way every time, so it can be named without repeating its text.
 */
export type BrowserWarningReason = 'not_attached';
export type Operation =
  | 'click'
  | 'hover'
  | 'drag'
  | 'fill'
  | 'press'
  | 'blur'
  | 'select'
  | 'enter'
  | 'escape'
  | 'scroll'
  | 'scroll_up'
  | 'back'
  | 'switch_tab'
  | 'upload'
  | 'dialog'
  | 'wait'
  | 'read'
  | 'done'
  | 'navigate';
/**
 * Who chose a step: the model (llm) or a rule in code. A run never writes jev.
 */
export type Decider = 'llm' | 'jev' | 'code';
export type StepOutcome = 'executed' | 'covered' | 'stale' | 'failed' | 'refused';
/**
 * A closed reason for a failed browser step; ``note`` remains diagnostic text.
 */
export type StepFailure =
  | 'missing_target'
  | 'target_gone'
  | 'unauthorized_origin'
  | 'navigation_failed'
  | 'dialog_interrupted'
  | 'browser_error';
export type FactReader = 'code' | 'llm_image' | 'llm_quote';
/**
 * Who refused a step the run did not take: a rule in code, or the person the client asked.
 */
export type Refuser = 'code' | 'person';
export type CostComponent = 'jev' | 'llm' | 'browser' | 'proxy';
export type CostBasis = 'metered' | 'estimated' | 'bounded' | 'unsettled' | 'unknown';
export type LLMPurpose =
  'compose' | 'image_read' | 'fill' | 'dates' | 'unobtainable' | 'groups' | 'action' | 'decision';
export type JevPurpose = 'action' | 'authorization' | 'verify' | 'tally_need';
/**
 * The Browser Use Cloud region a cloud browser runs in.
 */
export type CloudRegion = 'us' | 'eu';
/**
 * Every code an error reply can carry: the JSON-RPC standard ones, then this protocol's own.
 */
export type ErrorCode = -32700 | -32600 | -32601 | -32602 | -32603 | -32001 | -32002 | -32003 | -32004;
export type RequestId = number | string;
/**
 * Why no image of the page leaves the run from now on.
 */
export type ImagesHeldReason = 'address_credential' | 'secret_typed' | 'start_secret';
export type JsonValue = unknown;
/**
 * What the server sends without being asked.
 */
export type ServerMethod = 'run/authorize' | 'run/event' | 'run/frame' | 'run/until' | 'secrets/resolve';
export type Status = 'complete' | 'needs_login' | 'blocked' | 'needs_input' | 'budget_exceeded' | 'cancelled' | 'error';
/**
 * What a sign-in or bot wall asks of the person who has to get the run past it.
 */
export type WallKind = 'password' | 'one_time_code' | 'sign_in' | 'bot_check';
export interface Artifact {
  kind: ArtifactKind;
  name: string;
  mime_type: string;
  size_bytes: number;
  sha256: string;
  /**
   * Reference returned by the caller's `ArtifactSink`; fastbrowse never keeps bytes past the run.
   */
  uri: string;
}
export interface Authorization {
  /**
   * Allow submit/pay/delete/send style actions without pausing for confirmation.
   */
  irreversible_actions?: boolean;
}
/**
 * Sent once, when the browser is open and before the first step.
 */
export interface BrowserEvent {
  type: 'browser';
  /**
   * Where a cloud browser can be watched live; None for local Chrome.
   */
  live_url: string | null;
  /**
   * The cloud browser's id, for a caller that may have to stop it out of band. None when the run did not
   * start a browser of its own (local Chrome, or one handed over through `cdp_url`).
   */
  browser_id: string | null;
}
/**
 * The browser a run drove.
 */
export interface BrowserUsed {
  via: BrowserVia;
  /**
   * The profile it ran in, when one was named: a local profile directory, a cloud profile, or the label of a
   * browser connected through the extension.
   */
  profile: string | null;
  /**
   * The browser's product and version, when known, such as `Chrome 150.0.7400.2`.
   */
  browser: string | null;
}
/**
 * A browser warning with only a closed operation, failure and reason; it contains no page or transport text.
 */
export interface BrowserWarningEvent {
  type: 'browser_warning';
  operation: BrowserWarningOperation;
  failure: BrowserWarningFailure;
  /**
   * None when the browser gave no refusal fastbrowse can name.
   */
  reason: BrowserWarningReason | null;
}
export interface BudgetStop {
  resource: 'steps' | 'dollars' | 'seconds' | 'jev_calls' | 'llm_calls' | 'context';
  limit: number;
}
/**
 * What a cancelled run did before it stopped: the `data` of its `cancelled` error.
 *
 * A cancelled run proved nothing, so this has no status and no answer. It holds what the caller is owed
 * whatever the run became: the steps it reported, every charge known when it stopped, an unpriced one as an
 * `unknown` line, and the videos finished before its browser closed. A step cut off before its event was sent
 * was never reported, so it is not among the steps.
 */
export interface CancellationReceipt {
  steps: StepResult[];
  cost: CostBreakdown;
  recordings: string[];
  browser: BrowserUsed | null;
}
export interface StepResult {
  index: number;
  operation: Operation;
  decided_by: Decider;
  outcome: StepOutcome;
  failure: StepFailure | null;
  url: string;
  /**
   * Human-readable label of the chosen element; never contains a secret value.
   */
  target: string | null;
  confidence: number | null;
  note: string | null;
  /**
   * Facts added to the notes by this step, with resolved secrets redacted.
   */
  facts: StepFact[];
  /**
   * Whether the page's fingerprint changed; None for steps that do not act (read).
   */
  page_changed: boolean | null;
  duration_ms: number;
  /**
   * The controls the driver was shown for this step's action, when `Config.step_choices` asked for them.
   */
  choices?: StepChoice[];
  /**
   * Who refused the step, on a `refused` outcome: code's gate, or the person a client with `authorize` was
   * asked.
   */
  refused_by?: Refuser | null;
  /**
   * The `steer_id` of every steer the driver read at the turn before this step, on the first step recorded after
   * that turn. A steer whose id appears on no step was not read before the run ended, or was read by the turn that
   * ended it, before any step: the run's end is the signal.
   */
  steer_ids?: string[];
}
export interface StepFact {
  text: string;
  /**
   * None for a count, total or winner derived from other facts rather than read from the page.
   */
  quote: string | null;
  url: string | null;
  reader: FactReader;
  deep_link: string | null;
}
export interface StepChoice {
  id: string;
  role: string;
  /**
   * The label as the driver read it, with resolved secrets masked.
   */
  label: string;
  /**
   * The card or row that tells this control from its twins, as the driver read it, with resolved secrets masked.
   */
  context: string | null;
  operations: Operation[];
  /**
   * Whether the driver acted on this control: the target, and for a drag the destination too.
   */
  chosen: boolean;
}
export interface CostBreakdown {
  lines: CostLine[];
}
export interface CostLine {
  component: CostComponent;
  basis: CostBasis;
  dollars: number | null;
  purpose: LLMPurpose | null;
  decision_purpose?: JevPurpose | null;
  input_tokens: number;
  output_tokens: number;
  /**
   * Wall time of the call, retries included, or the time a metered browser was held. None when unknown.
   */
  seconds: number | null;
  /**
   * Physical provider requests represented by this line; absent on historical receipts.
   */
  physical_requests?: number | null;
  /**
   * Images the call sent as Jev assets; absent for a call that sent none, and on historical receipts.
   */
  images?: number | null;
  /**
   * Input tokens read from the provider's prompt cache; absent when it reports none, and on old receipts.
   */
  cache_read_tokens?: number | null;
  /**
   * Input tokens written to the provider's prompt cache; absent when it reports none, and on old receipts.
   */
  cache_write_tokens?: number | null;
  /**
   * The model that served the call, as the provider reported it; absent on historical receipts.
   */
  model?: string | null;
}
export interface Citation {
  /**
   * The number used by this fact's links in the answer, stable within a run.
   */
  id: number;
  text: string;
  url: string;
  quote: string;
  deep_link: string;
}
export interface Error {
  code: ErrorCode;
  message: string;
  data?: CancellationReceipt | null;
}
export interface ErrorResponse {
  jsonrpc: '2.0';
  id: RequestId | null;
  error: Error;
}
export interface Evidence {
  source_id: string;
  url: string;
  frame_id: string | null;
  captured_at: string;
  capture_sha256: string;
  start: number;
  end: number;
  quote: string;
  /**
   * The quote covers an entire downloaded text file, apart from surrounding whitespace.
   */
  complete_source: boolean;
  control_context: SourceControl | null;
  /**
   * False for typed DOM observations whose quote is not literal rendered page text.
   */
  rendered_text: boolean;
  /**
   * The headings the quote sits under on the page: which record a bare "£10.69" is the price of.
   */
  heading_path: string[];
  /**
   * The `uri` of the `capture` artifact holding the page text `start` and `end` index into, if one was kept.
   */
  capture_artifact?: string | null;
  /**
   * The links inside the quote and where each leads, which its text alone does not say.
   */
  links?: Link[];
}
export interface SourceControl {
  role: string;
  label: string;
  context: string | null;
}
export interface Link {
  text: string;
  start: number;
  end: number;
  href: string;
}
/**
 * Sent when the run starts holding its images back, at most once for each reason: the holds that last to the end
 * of the run (an address credential, a secret typed) and the start's secret, which lasts only until a reading of
 * the page shows it gone. The transient hold while an observation shows a resolved secret sends nothing. While a
 * hold lasts a model is shown no screenshot, and a client is sent no frame, step frame or recording.
 */
export interface ImagesHeldEvent {
  type: 'images_held';
  reason: ImagesHeldReason;
}
/**
 * The client's side of the handshake.
 *
 * Unknown fields are allowed here and nowhere else: a client on a later protocol may send some, and it has to
 * get the server's version back to report the mismatch, which a refusal of its params would hide.
 */
export interface InitializeParams {
  protocol_version: number;
}
export interface InitializeResult {
  protocol_version: number;
  fastbrowse_version: string;
}
export interface Limits {
  /**
   * Actions the run takes: each the driver chooses, a read or a refused done included, and each step code
   * takes for it. None sets no step limit, which removes the only default bound.
   */
  max_steps?: number | null;
  /**
   * Logical Jev evaluations. A retried request adds cost but not a call.
   */
  max_jev_calls?: number | null;
  max_llm_calls?: number | null;
  /**
   * Bounds Jev and LLM spend and, on a cloud browser the run starts, the browser and proxy cost its service has
   * metered so far. Metering trails the traffic, so a page heavy with media can pass the limit before the run stops.
   */
  max_dollars?: number | null;
  /**
   * Stops active work at the time budget. Returning also waits for owned request and browser cleanup.
   */
  max_seconds?: number | null;
}
export interface LocalChrome {
  /**
   * A name or path that replaces discovery of the Chrome binary.
   */
  binary?: string | null;
  /**
   * Show the window, to watch a run.
   */
  headed?: boolean;
  /**
   * A profile directory kept between runs, so a site signed into there stays signed in. Without one,
   * every run starts from a fresh profile that is deleted afterwards.
   */
  profile?: string | null;
}
export interface NoParams {}
/**
 * A message from the server that takes no reply. It has no `id` member at all, which is what marks it.
 */
export interface Notification {
  jsonrpc: '2.0';
  method: ServerMethod;
  params: unknown;
}
/**
 * A method's params. An unknown field is refused, so a misspelled option is never dropped in silence.
 */
export interface Params {}
/**
 * A call in either direction. One without an id is a notification and gets no reply.
 */
export interface Request {
  jsonrpc: '2.0';
  id: RequestId | null;
  method: string;
  params:
    | {
        [k: string]: unknown;
      }
    | unknown[]
    | null;
}
export interface Response {
  jsonrpc: '2.0';
  id: RequestId;
  result: unknown;
}
/**
 * An `Attachment` as it travels: JSON has no bytes, so the content is base64.
 */
export interface RunAttachment {
  name: string;
  mime_type: string;
  content: string;
}
/**
 * The params of `run/authorize`: an irreversible step the run holds for the person. The reply is a boolean:
 * true lets the step go ahead and false declines it for good. An error or any other reply is no answer: the step is
 * refused once, and the driver picks another step. Sent only to a run that set `authorize`.
 */
export interface RunAuthorizeParams {
  run_id: string;
  operation: Operation;
  target: string;
  reason: string;
  irreversible: number | null;
  requested: number | null;
}
/**
 * Which run to stop. One that is not active, because it finished or never was, is left as it is.
 *
 * The reply says only that the request was read. The run's own reply is what says it was cancelled: the
 * `cancelled` error, written after its browser has closed.
 */
export interface RunCancelParams {
  run_id: string;
}
/**
 * The params of `run/event`: one thing a run did, written before that run's reply.
 */
export interface RunEvent {
  run_id: string;
  event: StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent;
}
export interface StepEvent {
  type: 'step';
  step: StepResult;
  /**
   * A PNG of the page this step acted on, when `Config.step_frames` asked for one. None when it did not,
   * and also when a resolved secret was showing as page text or the run knew an address credential: pixels
   * cannot be masked the way text is, and a page can paint its address where no text check sees it.
   */
  frame: string | null;
}
/**
 * The params of `run/frame`: the active tab as it looked a moment ago. Sent only to a run that set `frames`.
 */
export interface RunFrame {
  run_id: string;
  frame: string;
}
/**
 * One run: the run's arguments, and what the server needs to talk to the client about it.
 *
 * The reply is the `RunResult`. No API key is among the fields: model and browser keys come from the
 * environment the server inherited.
 */
export interface RunParams {
  run_id: string;
  secrets?: SecretRef[];
  frames?: boolean;
  until?: boolean;
  authorize?: boolean;
  task: string;
  start?: string | null;
  context?: string | null;
  inputs?: {
    [k: string]: string;
  } | null;
  attachments?: RunAttachment[];
  limits?: Limits | null;
  authorization?: Authorization | null;
  output_schema?: {
    [k: string]: unknown;
  } | null;
  downloads?: string | null;
  record?: string | null;
  cursor?: boolean | null;
  local?: boolean;
  launch?: boolean;
  chrome?: LocalChrome | null;
  cloud_profile?: string | null;
  cdp_url?: string | null;
  cdp_port?: number | null;
  attach?: boolean;
  target_match?: string | null;
  foreground?: boolean;
  proxy_country?: string | null;
  viewport?: [number, number] | null;
  cloud_extensions?: string[];
  cloud_timeout_minutes?: number | null;
  cloud_region?: CloudRegion | null;
  cloud_allow_resizing?: boolean;
  cloud_network_policy_id?: string | null;
  cloud_solve_captchas?: boolean | null;
  cloud_pdf_renderer_enabled?: boolean | null;
  cloud_no_proxy?: boolean;
  cloud_metadata?: {
    [k: string]: string;
  } | null;
  allowed_origins?: string[] | null;
  fetch?: boolean;
  browser?: boolean;
  extension?: boolean;
  extension_browser?: string | null;
}
export interface SecretRef {
  name: string;
  /**
   * Origins (scheme://host[:port]) the value may be typed into; models only ever see `name`.
   */
  origins: string[];
}
export interface RunResult {
  status: Status;
  budget: BudgetStop | null;
  answer: string | null;
  data: unknown;
  evidence: Evidence[];
  steps: StepResult[];
  cost: CostBreakdown;
  artifacts: Artifact[];
  citations: Citation[];
  error: string | null;
  /**
   * What ended the run short of `complete`: an error's type and cause, or a stop's rule, never content.
   */
  failure_kind: string | null;
  /**
   * Where the browser was last observed; what a caller checks when the task was to arrive somewhere.
   */
  final_url: string | null;
  /**
   * The videos this run finished writing, captioned then plain; empty when it recorded nothing or encoding failed.
   */
  recordings: string[];
  /**
   * The sign-in or bot wall a `needs_login` or `blocked` run stopped at, when the page showed one.
   */
  wall: Wall | null;
  /**
   * The browser the run drove, and how it reached it; none when it read every page over HTTP.
   */
  browser: BrowserUsed | null;
  /**
   * An `error` run ended on an outage of a site, a model or a browser provider and changed nothing on any site, so
   * the same run later may pass. Running again after a post that went through posts twice, so a run that changed
   * something is never retryable.
   */
  retryable: boolean;
}
/**
 * The wall a `needs_login` or `blocked` run stopped at, typed so a caller can route it without parsing `error`.
 */
export interface Wall {
  kind: WallKind;
  /**
   * The origin of the page that showed the wall.
   */
  origin: string;
  /**
   * The visible labels of the fields it asked for, redacted as the error is.
   */
  fields: string[];
  /**
   * When the run stopped at it, in UTC epoch milliseconds.
   */
  seen_at_ms: number;
}
/**
 * The person's words for a running run. The driver reads them at its next turn, as the person's instruction,
 * and the first step recorded after that turn lists `steer_id` in its `steer_ids`. A steer whose id appears on no
 * step was not read before the run ended, or was read by the turn that ended it: the run's end is the signal.
 *
 * The reply says only that the request was read. A run that is not active is refused.
 */
export interface RunSteerParams {
  run_id: string;
  /**
   * Chosen by the client; the first step recorded after the turn that read `text` lists it in `steer_ids`.
   */
  steer_id: string;
  text: string;
}
/**
 * The params of `run/until`: the address a run ended on. The reply is a boolean, and false keeps the run
 * from `complete`.
 */
export interface RunUntilParams {
  run_id: string;
  url: string;
}
/**
 * The params of `secrets/resolve`: one value the run is about to type. The reply is the value, or null.
 */
export interface SecretsResolveParams {
  run_id: string;
  name: string;
  origin: string;
}
/**
 * A call from the server that the client answers, with a `Response` or an `ErrorResponse` carrying its id.
 *
 * The ids are the server's own and count up from one. A client's ids may be the same numbers: a reply is
 * told from a request by having no `method`, so the two never meet.
 */
export interface ServerRequest {
  jsonrpc: '2.0';
  id: number;
  method: ServerMethod;
  params: unknown;
}
export const ErrorCode = {
  PARSE_ERROR: -32700,
  INVALID_REQUEST: -32600,
  METHOD_NOT_FOUND: -32601,
  INVALID_PARAMS: -32602,
  INTERNAL_ERROR: -32603,
  BUSY: -32001,
  CANCELLED: -32002,
  CONFIGURATION: -32003,
  UNSUPPORTED_SCHEMA: -32004,
} as const;
export const Method = {
  INITIALIZE: 'initialize',
  RUN: 'run',
  RUN_CANCEL: 'run/cancel',
  RUN_STEER: 'run/steer',
  SHUTDOWN: 'shutdown',
} as const;
export const PROTOCOL_VERSION = 11;
export const ServerMethod = {
  RUN_AUTHORIZE: 'run/authorize',
  RUN_EVENT: 'run/event',
  RUN_FRAME: 'run/frame',
  RUN_UNTIL: 'run/until',
  SECRETS_RESOLVE: 'secrets/resolve',
} as const;
