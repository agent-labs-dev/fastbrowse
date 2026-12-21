// What a caller passes to `run`, and the `run` request it becomes. Options are camelCase, and the wire keeps the
// protocol's snake_case names.

import { type OutputSchema, wireSchema } from './output.ts';
import type {
  Authorization,
  BrowserEvent,
  BrowserWarningEvent,
  CloudRegion,
  ImagesHeldEvent,
  Limits,
  LocalChrome,
  RunAuthorizeParams,
  RunParams,
  SecretRef,
  SessionOpenParams,
  StepEvent,
} from './protocol.ts';

import type { Steering } from './steering.ts';

/** A step the run holds for the person: what it would do, and why it is held. */
export type AuthorizeRequest = Omit<RunAuthorizeParams, 'run_id'>;

type Camel<Name extends string> = Name extends `${infer Head}_${infer Tail}`
  ? `${Head}${Capitalize<Camel<Tail>>}`
  : Name;

/** A wire model with its field names in camelCase, so its fields follow the wire model without a second list. */
export type CamelKeys<Model> = { [Name in keyof Model as Camel<Name & string>]: Model[Name] };

/** Which browser a run drives. Given to `Fastbrowse.start`, these are the defaults of every run it makes. */
export interface BrowserOptions {
  /** A browser on this machine instead of a Browser Use Cloud browser: your own Chrome through the fastbrowse extension, unless `launch` asks for a separate one. */
  local?: boolean;
  /** Start a separate local Chrome instead of driving your own through the extension. Implies `local`. */
  launch?: boolean;
  /** Which local Chrome, and how. A headed window or a kept profile implies `launch`. */
  chrome?: CamelKeys<LocalChrome>;
  cloudProfile?: string;
  /** The DevTools WebSocket URL of a browser that is already running. The run neither starts nor stops it. */
  cdpUrl?: string;
  /** The DevTools port of a browser that is already running on this machine. */
  cdpPort?: number;
  /** Drive a window that is already open in the browser `cdpUrl` or `cdpPort` names, and open no tab. */
  attach?: boolean;
  /** Part of the URL or title of the window to attach to. */
  targetMatch?: string;
  /** Bring the run's tab and its browser window to the front, to watch it. A visible window otherwise stays in the background. */
  foreground?: boolean;
  /** The two-letter country a cloud browser browses from. */
  proxyCountry?: string;
  viewport?: [width: number, height: number];
  /** Up to three IDs of ready extensions on the Browser Use Cloud account, loaded into a cloud browser. */
  cloudExtensions?: string[];
  /** How long a cloud browser may live, in minutes: 60 when none is given, and the service allows 1 to 240. */
  cloudTimeoutMinutes?: number;
  /** The Browser Use Cloud region a cloud browser runs in (`us` or `eu`). */
  cloudRegion?: CloudRegion;
  /** Let the cloud live viewer resize the remote viewport; false by default to preserve stealth dimensions. */
  cloudAllowResizing?: boolean;
  /** Optional Browser Use Cloud network policy UUID to attach to the cloud browser. */
  cloudNetworkPolicyId?: string;
  /** Whether Browser Use Cloud solves CAPTCHAs automatically; true when none is given. */
  cloudSolveCaptchas?: boolean;
  /** Whether Browser Use Cloud's built-in PDF renderer is enabled; true when none is given. */
  cloudPdfRendererEnabled?: boolean;
  /** Disable the Browser Use Cloud proxy for a direct connection; cannot be combined with `proxyCountry`. */
  cloudNoProxy?: boolean;
  /** Optional key-value metadata labels attached to the cloud browser (at most 10 entries). */
  cloudMetadata?: Record<string, string>;
}

export interface Attachment {
  name: string;
  mimeType: string;
  content: Uint8Array;
}

/** The secrets a run may type. The server and the models see the refs, and the values stay with `resolve`. */
export interface Secrets {
  refs: SecretRef[];
  /**
   * The value of the secret `name`, about to be typed on `origin`, or nothing when there is none. Called each
   * time a value is typed and never for an origin the ref does not cover, so a one-time code is computed
   * when it is needed. If it throws, the run ends with status `error`, and what it threw is left out of the
   * result.
   */
  resolve: (name: string, origin: string) => MaybePromise<string | null | undefined>;
}

type MaybePromise<Value> = Value | Promise<Value>;

/**
 * Each option as one run may give it. Null takes the default `Fastbrowse.start` was given out of that run:
 * a default `cdpPort` has to go before the run can ask for `local`, and leaving the option out keeps it.
 */
export type PerRun<Options> = { [Name in keyof Options]?: Options[Name] | null };

export interface RunOptions extends PerRun<BrowserOptions> {
  /** The address to start on. Without one, the first address is proposed from the task. */
  start?: string;
  /** Background the run may use but never treats as the task, such as where the request came from. */
  context?: string;
  inputs?: Record<string, string>;
  /** Files the run may upload. */
  attachments?: Attachment[];
  limits?: CamelKeys<Limits>;
  authorization?: CamelKeys<Authorization>;
  /**
   * The shape of the data to read: a Zod, ArkType or other Standard Schema that can write itself as JSON
   * Schema, or a JSON Schema object. The first also validates what comes back, and types `output`.
   */
  output?: OutputSchema;
  /** A directory that keeps the files the run downloads. */
  downloads?: string;
  /** Where to write a video of the run. The server needs ffmpeg for it. */
  record?: string;
  /** The agent's cursor, drawn inside the page so a watcher or recording sees each action land: unset draws it wherever the page can be seen, true in every run, false never. The model never sees it. */
  cursor?: boolean;
  /**
   * The only `http(s)://host[:port]` origins whose documents the run may open, read and control, each exact. A
   * navigation, redirect, frame or popup elsewhere is refused before it is sent. It scopes documents, not the
   * network, and a scoped run sends no frames and cannot `record`. Without it the run is unscoped.
   */
  allowedOrigins?: string[];
  /** Read every page over HTTP and start no browser, for a task that only reads. */
  fetch?: boolean;
  /** Start a browser from the first step, rather than reading over HTTP until the task needs one. */
  browser?: boolean;
  /**
   * Run in the user's own Chrome, signed in as they are, through the fastbrowse extension
   * (`fastbrowse extension install`). With no browser connected the run ends `error`, with `retryable` true, before any spend.
   */
  extension?: boolean;
  /** Which browser the extension is connected in, by the label its popup shows. Implies `extension`. */
  extensionBrowser?: string;
  secrets?: Secrets;
  /** Called with the address the run ended on. Anything but true keeps the run from `complete`. */
  until?: (url: string) => MaybePromise<boolean>;
  /**
   * Called with an irreversible step the run holds because the task did not ask for it, to ask the person.
   * True lets the step go ahead. False refuses it once as the person's decline, remembered for that step, and the run
   * picks another step. A throw or a reply that is not a boolean is no answer: the step is refused once, by the run's
   * own gate, with the reason that the person did not answer, and may be asked about again. Without it a held step
   * ends the run as `needs_input`.
   */
  approve?: (request: AuthorizeRequest) => MaybePromise<boolean>;
  /** Where the person's text for this run is sent while it goes on; see `Steering`. Its ids come back on steps' `steer_ids`. */
  steering?: Steering;
  /**
   * Called with the browser event, step events, and typed browser warnings. Warning codes contain no page
   * content or transport error text. Like any callback here, one that throws or rejects ends the run with
   * status `error`.
   */
  onEvent?: (event: StepEvent | BrowserEvent | BrowserWarningEvent | ImagesHeldEvent) => void;
  /** Called with JPEG frames of the active tab while the run goes on. Without it the page is never filmed. */
  onFrame?: (frame: Uint8Array) => void;
  /**
   * Stops the run when it aborts. `run` then rejects with `AbortError`, after the run's browser has closed.
   * A signal that has already aborted starts no run.
   */
  signal?: AbortSignal;
}

type Sparse<Fields> = { [Name in keyof Fields]?: Fields[Name] | null | undefined };

/** The fields that were given. A default must survive a per-run option that is there but undefined. */
function given<Fields>(fields: Sparse<Fields>): Sparse<Fields> {
  return Object.fromEntries(Object.entries(fields).filter(([, value]) => value !== undefined)) as Sparse<Fields>;
}

/** The fields that hold a value. A null is dropped here, after it has replaced the default it was given to clear. */
function held<Fields>(fields: Sparse<Fields>): Partial<Fields> {
  return Object.fromEntries(Object.entries(given(fields)).filter(([, value]) => value !== null)) as Partial<Fields>;
}

function snakeKeys<Model>(fields: CamelKeys<Model>): Model {
  return Object.fromEntries(
    Object.entries(fields).map(([name, value]) => [
      name.replace(/[A-Z]/g, letter => `_${letter.toLowerCase()}`),
      value,
    ]),
  ) as Model;
}

/** The fields of a `run` request that say which browser, with a null wherever the caller gave one. */
function browserFields(options: PerRun<BrowserOptions>): Sparse<RunParams> {
  return given<RunParams>({
    local: options.local,
    launch: options.launch,
    chrome: options.chrome && snakeKeys<LocalChrome>(options.chrome),
    cloud_profile: options.cloudProfile,
    cdp_url: options.cdpUrl,
    cdp_port: options.cdpPort,
    attach: options.attach,
    target_match: options.targetMatch,
    foreground: options.foreground,
    proxy_country: options.proxyCountry,
    viewport: options.viewport,
    cloud_extensions: options.cloudExtensions,
    cloud_timeout_minutes: options.cloudTimeoutMinutes,
    cloud_region: options.cloudRegion,
    cloud_allow_resizing: options.cloudAllowResizing,
    cloud_network_policy_id: options.cloudNetworkPolicyId,
    cloud_solve_captchas: options.cloudSolveCaptchas,
    cloud_pdf_renderer_enabled: options.cloudPdfRendererEnabled,
    cloud_no_proxy: options.cloudNoProxy,
    cloud_metadata: options.cloudMetadata,
  });
}

/** The browser every run of an instance uses, as the fields of a `run` request. */
export function browserParams(options: BrowserOptions): Partial<RunParams> {
  return held<RunParams>(browserFields(options));
}

/** The `run` request for a task: the defaults from `start`, then this run's own options over them. */
export function runParams(runId: string, task: string, defaults: Partial<RunParams>, options: RunOptions): RunParams {
  return {
    ...sharedParams(defaults, options),
    run_id: runId,
    task,
  };
}

/** The `session/open` request for an externally driven session: same options as `run`, keyed by `session_id`. */
export function sessionOpenParams(
  sessionId: string,
  task: string,
  defaults: Partial<RunParams>,
  options: RunOptions,
): SessionOpenParams {
  return {
    ...sharedParams(defaults, options),
    session_id: sessionId,
    task,
  };
}

function sharedParams(defaults: Partial<RunParams>, options: RunOptions): Omit<RunParams, 'run_id' | 'task'> {
  return {
    ...held<RunParams>({ ...defaults, ...browserFields(options) }),
    ...held<RunParams>({
      start: options.start,
      context: options.context,
      inputs: options.inputs,
      attachments: options.attachments?.map(attachment => ({
        name: attachment.name,
        mime_type: attachment.mimeType,
        content: Buffer.from(attachment.content).toString('base64'),
      })),
      limits: options.limits && snakeKeys<Limits>(options.limits),
      authorization: options.authorization && snakeKeys<Authorization>(options.authorization),
      output_schema: options.output && wireSchema(options.output),
      downloads: options.downloads,
      record: options.record,
      cursor: options.cursor,
      allowed_origins: options.allowedOrigins,
      fetch: options.fetch,
      browser: options.browser,
      extension: options.extension,
      extension_browser: options.extensionBrowser,
      secrets: options.secrets?.refs,
      // The wire carries whether a callback is held, and the callback stays here.
      frames: options.onFrame && true,
      until: options.until && true,
      authorize: options.approve && true,
    }),
  };
}
