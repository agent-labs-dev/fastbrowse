//! Settings from the environment and `.env`, and the default Jev and LLM clients
//! built from them.
//!
//! Jev: OPENROUTER_API_KEY is primary, one key for Jev and the LLM; otherwise TYPESAFE_API_KEY selects direct TypeSafe,
//! and AI_GATEWAY_API_KEY (Vercel AI Gateway) is primary when neither other key is set. FASTBROWSE_DECISION_SOURCE picks
//! a source explicitly: openrouter, typesafe, gateway, telnyx, ollama, custom, openai, aimlapi or perplexity. OpenRouter
//! and direct use the gateway as backup; the gateway uses OpenRouter when configured, otherwise direct; the rest have no
//! backup. telnyx, openai, aimlapi and perplexity read TELNYX_API_KEY, OPENAI_API_KEY, AIMLAPI_API_KEY and
//! PERPLEXITY_API_KEY; ollama and custom read FASTBROWSE_DECISION_API_KEY, which is optional.
//! FASTBROWSE_DECISION_BASE_URL points any source at a proxy or another host serving the same API, and custom requires
//! it. FASTBROWSE_DECISION_MODEL pins the model of any source but the gateway, and ollama and custom require it. A
//! custom endpoint or model disables automatic failover.
//!
//! LLM: OPENROUTER_API_KEY; when it is absent, AI_GATEWAY_API_KEY serves the same models through the Vercel AI
//! Gateway's OpenAI-compatible chat completions, and when both are set the gateway takes over a run whose OpenRouter
//! key is refused. FASTBROWSE_LLM_BASE_URL points the LLM at any other OpenAI-compatible
//! chat completions endpoint (for example a local vLLM server) instead, and FASTBROWSE_LLM_API_KEY supplies its bearer
//! token when it has one; that endpoint never receives the OpenRouter or gateway key. FASTBROWSE_LLM_STRICT and
//! FASTBROWSE_LLM_EXTRA_BODY shape requests to that endpoint and to the FASTBROWSE_LLM_PROVIDER presets, never to the
//! OpenRouter or gateway routes; Anthropic's Messages API takes only the extra body. FASTBROWSE_LLM_MODEL sets the model for every
//! purpose, and FASTBROWSE_LLM_REASONING sets the reasoning effort: none, low, medium or high.
//!
//! FASTBROWSE_LLM_PROVIDER names the LLM provider outright instead: openrouter, gateway, openai, anthropic, gemini,
//! groq, together, mistral, deepseek, xai, fireworks, azure, ollama, lmstudio, vllm or custom. Each reads its own key
//! variable and sends it to its own host only; [`crate::providers`] holds what each one takes. openrouter with
//! FASTBROWSE_LLM_BASE_URL speaks OpenRouter's API to a proxy at that address, with FASTBROWSE_LLM_API_KEY.
//!
//! Cloud browser: BROWSER_USE_API_KEY. FASTBROWSE_CHROME names the Chrome binary; FASTBROWSE_HEADED=1 shows its window
//! and FASTBROWSE_PROFILE keeps its profile between runs. A real environment variable beats `.env`.
//!
//! [`Settings::from_sources`] reads names without regard to case, prefixes every field but the provider keys with
//! `FASTBROWSE_`, and validates in lax mode.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fastbrowse_core::decision::{DecisionClient, JEV_MODEL, OpenRouterDecisionCatalog};
use fastbrowse_core::llm::LLMClient;
use fastbrowse_core::models::{CloudRegion, LLMPurpose, LocalChrome};
use fastbrowse_core::py::lax::bool_of;
use fastbrowse_core::safety::{Redactor, mask_address};
use serde_json::{Map, Value};

use crate::anthropic::AnthropicLLM;
use crate::failover::{FailoverDecisionClient, FailoverLLMClient};
use crate::http::Http;
use crate::llm_decisions::LLMDecisionClient;
use crate::openai_compatible::{
    LLMOptions, OpenAICompatibleLLM, ReasoningEffort, ReasoningField, Wire, gateway_provider_routing,
    openrouter_provider_routing, reserved_clashes,
};
use crate::openai_decisions::{OPENAI_DECISIONS_MODEL, OPENAI_URL, OpenAIDecisionsClient};
pub use crate::providers::LLMProvider;
use crate::providers::{Endpoint, KeySource, Preset};
use crate::system_one::{
    AIMLAPI_MODEL, AIMLAPI_URL, DECISIONS_PATH, OLLAMA_URL, OPENROUTER_MODEL, OPENROUTER_URL, PERPLEXITY_MODEL,
    PERPLEXITY_URL, SystemOneClient, TELNYX_MODEL, TELNYX_URL, TYPESAFE_URL,
};
use crate::validation::Sourced;
use crate::vercel::{GATEWAY_URL, VercelGatewayJevClient};

/// The default LLM is GPT-6 Luna, the one model every LLM purpose uses, because a second model is a second set of
/// failure modes to explain. On 8 tasks where the text model matters (build bc2940d9, Browser Use Cloud) it passed
/// 18 of 22 runs as DeepSeek V4.1 Flash 1017 did, at a 5.30s median passing run against 5.95s and $0.0023 of LLM
/// spend per run against $0.0041. Jev is the decision model and is separate (crates/fastbrowse-core/src/decision.rs).
/// FASTBROWSE_LLM_MODEL overrides every purpose.
pub const DEFAULT_LLM: &str = "openai/gpt-6-luna";

/// Through OpenRouter or the gateway, a model with a known best effort gets it unless FASTBROWSE_LLM_REASONING says
/// otherwise; any other model gets no reasoning field and keeps its provider's default.
///
/// GPT-6 Luna runs at `low`, the effort its measurement as the default used: a run is judged on speed first, and a
/// higher effort spends time and reasoning tokens on reads and composes that `low` already passed.
/// Gemini 3.8 Flash rejects disabled reasoning but accepts less of it: `low` took read 2.4s to 2.1s.
/// DeepSeek answers with reasoning off: with it on, a greedy reasoning trace can repeat the same lines until the
/// model's own output maximum, and one read spent 131,072 reasoning tokens, 312 seconds and $0.16 restating one
/// paragraph, and returned no answer.
fn default_reasoning(model: &str) -> Option<ReasoningEffort> {
    if model.starts_with("deepseek/") {
        Some(ReasoningEffort::None)
    } else if model == DEFAULT_LLM || model == "google/gemini-3.8-flash" {
        Some(ReasoningEffort::Low)
    } else {
        None
    }
}

pub const LLM_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
pub const LLM_GATEWAY_URL: &str = "https://ai-gateway.vercel.sh/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DecisionSource {
    OpenRouter,
    TypeSafe,
    Gateway,
    /// Telnyx's own decision models over the System One API.
    Telnyx,
    /// A local Ollama serving a decision model over the System One API.
    Ollama,
    /// Any other System One host, at FASTBROWSE_DECISION_BASE_URL.
    Custom,
    /// OpenAI's Decisions API.
    OpenAI,
    /// AIMLAPI, reselling Jev, Liquid's d1 and OpenAI's gpt-6-luna.
    Aimlapi,
    /// Perplexity's pplx-decider models.
    Perplexity,
    /// The run's own LLM, so a run needs one model and no Jev key.
    Llm,
}

impl DecisionSource {
    pub const ALL: [DecisionSource; 10] = [
        DecisionSource::OpenRouter,
        DecisionSource::TypeSafe,
        DecisionSource::Gateway,
        DecisionSource::Telnyx,
        DecisionSource::Ollama,
        DecisionSource::Custom,
        DecisionSource::OpenAI,
        DecisionSource::Aimlapi,
        DecisionSource::Perplexity,
        DecisionSource::Llm,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            DecisionSource::OpenRouter => "openrouter",
            DecisionSource::TypeSafe => "typesafe",
            DecisionSource::Gateway => "gateway",
            DecisionSource::Telnyx => "telnyx",
            DecisionSource::Ollama => "ollama",
            DecisionSource::Custom => "custom",
            DecisionSource::OpenAI => "openai",
            DecisionSource::Aimlapi => "aimlapi",
            DecisionSource::Perplexity => "perplexity",
            DecisionSource::Llm => "llm",
        }
    }

    /// The sources that serve Jev, so any one can stand in for another in an outage.
    pub const JEV: [DecisionSource; 3] =
        [DecisionSource::OpenRouter, DecisionSource::TypeSafe, DecisionSource::Gateway];

    fn serves_jev(self) -> bool {
        DecisionSource::JEV.contains(&self)
    }

    pub fn parse(value: &str) -> Option<DecisionSource> {
        DecisionSource::ALL.into_iter().find(|source| source.as_str() == value)
    }
}

impl std::fmt::Display for DecisionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A missing key or an invalid setting in the environment, reported without a traceback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigurationError(pub String);

impl std::fmt::Display for ConfigurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigurationError {}

/// A key. Never printed: a settings dump in a log must not carry it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// `bool(SecretStr(...))`: an empty key, as a blank `KEY=` in `.env` leaves, counts as unset.
    pub fn is_set(&self) -> bool {
        !self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() { "Secret('')" } else { "Secret('**********')" })
    }
}

fn set(key: &Option<Secret>) -> bool {
    key.as_ref().is_some_and(Secret::is_set)
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub typesafe_api_key: Option<Secret>,
    pub ai_gateway_api_key: Option<Secret>,
    pub openrouter_api_key: Option<Secret>,
    pub browser_use_api_key: Option<Secret>,
    /// FASTBROWSE_CLOUD_REGION: default Browser Use Cloud region (`us` or `eu`).
    pub cloud_region: Option<CloudRegion>,
    /// Bearer token for `fastbrowse-mcp --transport http`.
    pub mcp_token: Option<Secret>,
    pub decision_source: Option<DecisionSource>,
    pub decision_base_url: Option<String>,
    pub decision_model: Option<String>,
    /// Bearer token for the `ollama` and `custom` sources. Optional: a local server usually takes none.
    pub decision_api_key: Option<Secret>,
    pub telnyx_api_key: Option<Secret>,
    pub openai_api_key: Option<Secret>,
    pub aimlapi_api_key: Option<Secret>,
    pub perplexity_api_key: Option<Secret>,
    /// FASTBROWSE_LLM_PROVIDER: the LLM provider named outright rather than inferred from which keys are set.
    pub llm_provider: Option<LLMProvider>,
    /// The key from the variable FASTBROWSE_LLM_PROVIDER's preset reads, such as OPENAI_API_KEY.
    pub llm_provider_api_key: Option<Secret>,
    pub llm_model: Option<String>,
    /// A custom OpenAI-compatible chat completions endpoint. When set, the LLM stops going to OpenRouter and the
    /// Vercel AI Gateway and every purpose talks to this host instead.
    pub llm_base_url: Option<String>,
    /// Bearer token for FASTBROWSE_LLM_BASE_URL. Optional: an empty value sends requests without an Authorization
    /// header.
    pub llm_api_key: Option<Secret>,
    /// Send strict structured output. Some local vLLM builds mangle the output under strict mode.
    pub llm_strict: bool,
    /// Whether FASTBROWSE_LLM_STRICT was given: a preset's own default holds until it is.
    pub llm_strict_set: bool,
    /// Extra JSON object merged into every request body to the custom endpoint or a FASTBROWSE_LLM_PROVIDER preset,
    /// never to the OpenRouter or gateway routes. An invalid value stops the run.
    pub llm_extra_body: Option<String>,
    /// FASTBROWSE_LLM_REASONING; unset, each model gets its own default.
    pub llm_reasoning: Option<ReasoningEffort>,
    pub chrome: Option<String>,
    pub headed: bool,
    pub profile: Option<PathBuf>,
}

/// Every field as derived but these: a key prints as `Secret`; an endpoint's and the Chrome command's userinfo is
/// masked, since a base address written `https://user:pass@host/v1` carries the provider's credentials; and the extra
/// body prints its keys with every value withheld. Taken apart without `..`, so
/// a field added later does not compile until it is printed here.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Settings {
            typesafe_api_key,
            ai_gateway_api_key,
            openrouter_api_key,
            browser_use_api_key,
            cloud_region,
            mcp_token,
            decision_source,
            decision_base_url,
            decision_model,
            decision_api_key,
            telnyx_api_key,
            openai_api_key,
            aimlapi_api_key,
            perplexity_api_key,
            llm_provider,
            llm_provider_api_key,
            llm_model,
            llm_base_url,
            llm_api_key,
            llm_strict,
            llm_strict_set,
            llm_extra_body,
            llm_reasoning,
            chrome,
            headed,
            profile,
        } = self;
        f.debug_struct("Settings")
            .field("typesafe_api_key", typesafe_api_key)
            .field("ai_gateway_api_key", ai_gateway_api_key)
            .field("openrouter_api_key", openrouter_api_key)
            .field("browser_use_api_key", browser_use_api_key)
            .field("cloud_region", cloud_region)
            .field("mcp_token", mcp_token)
            .field("decision_source", decision_source)
            .field("decision_base_url", &decision_base_url.as_deref().map(mask_address))
            .field("decision_model", decision_model)
            .field("decision_api_key", decision_api_key)
            .field("telnyx_api_key", telnyx_api_key)
            .field("openai_api_key", openai_api_key)
            .field("aimlapi_api_key", aimlapi_api_key)
            .field("perplexity_api_key", perplexity_api_key)
            .field("llm_provider", llm_provider)
            .field("llm_provider_api_key", llm_provider_api_key)
            .field("llm_model", llm_model)
            .field("llm_base_url", &llm_base_url.as_deref().map(mask_address))
            .field("llm_api_key", llm_api_key)
            .field("llm_strict", llm_strict)
            .field("llm_strict_set", llm_strict_set)
            .field("llm_extra_body", &llm_extra_body.as_deref().map(withheld_body))
            .field("llm_reasoning", llm_reasoning)
            .field("chrome", &chrome.as_deref().map(mask_address))
            .field("headed", headed)
            .field("profile", profile)
            .finish()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            typesafe_api_key: None,
            ai_gateway_api_key: None,
            openrouter_api_key: None,
            browser_use_api_key: None,
            cloud_region: None,
            mcp_token: None,
            decision_source: None,
            decision_base_url: None,
            decision_model: None,
            decision_api_key: None,
            telnyx_api_key: None,
            openai_api_key: None,
            aimlapi_api_key: None,
            perplexity_api_key: None,
            llm_provider: None,
            llm_provider_api_key: None,
            llm_model: None,
            llm_base_url: None,
            llm_api_key: None,
            llm_strict: true,
            llm_strict_set: false,
            llm_extra_body: None,
            llm_reasoning: None,
            chrome: None,
            headed: false,
            profile: None,
        }
    }
}

/// Each setting's name as pydantic validates it, in declaration order, and the variable it is read from.
pub const FIELDS: [(&str, &str); 24] = [
    ("TYPESAFE_API_KEY", "typesafe_api_key"),
    ("AI_GATEWAY_API_KEY", "ai_gateway_api_key"),
    ("OPENROUTER_API_KEY", "openrouter_api_key"),
    ("BROWSER_USE_API_KEY", "browser_use_api_key"),
    ("cloud_region", "fastbrowse_cloud_region"),
    ("mcp_token", "fastbrowse_mcp_token"),
    ("decision_source", "fastbrowse_decision_source"),
    ("decision_base_url", "fastbrowse_decision_base_url"),
    ("decision_model", "fastbrowse_decision_model"),
    ("decision_api_key", "fastbrowse_decision_api_key"),
    ("TELNYX_API_KEY", "telnyx_api_key"),
    ("OPENAI_API_KEY", "openai_api_key"),
    ("AIMLAPI_API_KEY", "aimlapi_api_key"),
    ("PERPLEXITY_API_KEY", "perplexity_api_key"),
    ("llm_provider", "fastbrowse_llm_provider"),
    ("llm_model", "fastbrowse_llm_model"),
    ("llm_base_url", "fastbrowse_llm_base_url"),
    ("llm_api_key", "fastbrowse_llm_api_key"),
    ("llm_strict", "fastbrowse_llm_strict"),
    ("llm_extra_body", "fastbrowse_llm_extra_body"),
    ("llm_reasoning", "fastbrowse_llm_reasoning"),
    ("chrome", "fastbrowse_chrome"),
    ("headed", "fastbrowse_headed"),
    ("profile", "fastbrowse_profile"),
];

/// The `.env` file in the working directory, which the settings and the hosted API's key and address are read from
/// beneath the process environment.
pub fn dotenv() -> Option<String> {
    std::fs::read_to_string(Path::new(".env")).ok()
}

/// `KEY=value` lines as python-dotenv reads them: `export` allowed, quotes stripped (escapes read inside double
/// quotes), and an unquoted value cut at a ` #` comment.
pub fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let Some((key, raw)) = line.split_once('=') else { continue };
        let key = key.trim().to_string();
        let raw = raw.trim_start();
        let value = if let Some(rest) = raw.strip_prefix('\'') {
            rest.split_once('\'').map_or(rest, |(value, _)| value).replace("\\'", "'")
        } else if let Some(rest) = raw.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = rest.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => match chars.next() {
                        Some('n') => value.push('\n'),
                        Some('t') => value.push('\t'),
                        Some('r') => value.push('\r'),
                        Some(other) => value.push(other),
                        None => value.push('\\'),
                    },
                    c => value.push(c),
                }
            }
            value
        } else {
            let cut = raw.char_indices().find(|(i, c)| *c == '#' && raw[..*i].ends_with(char::is_whitespace));
            raw[..cut.map_or(raw.len(), |(i, _)| i)].trim_end().to_string()
        };
        pairs.push((key, value));
    }
    pairs
}

/// The settings an address's credentials may be written in: the endpoints a client connects to.
const BASE_ADDRESSES: [&str; 2] = ["decision_base_url", "llm_base_url"];

impl Settings {
    /// `load_settings()`: the process environment over `.env` in the working directory.
    pub fn load() -> Result<Settings, ConfigurationError> {
        let env: Vec<(String, String)> = std::env::vars().collect();
        Settings::from_sources(&env, dotenv().as_deref())
    }

    /// Settings from environment variables over the text of a `.env` file. A variable is matched to its setting
    /// without regard to case, as pydantic-settings matches it.
    pub fn from_sources<K: AsRef<str>, V: AsRef<str>>(
        env: &[(K, V)],
        dotenv: Option<&str>,
    ) -> Result<Settings, ConfigurationError> {
        let mut values: HashMap<String, String> = HashMap::new();
        for (key, value) in dotenv.map(parse_dotenv).unwrap_or_default() {
            values.insert(key.to_lowercase(), value);
        }
        for (key, value) in env {
            values.insert(key.as_ref().to_lowercase(), value.as_ref().to_string());
        }
        let mut settings = Settings::default();
        let mut invalid = Vec::new();
        for (name, variable) in FIELDS {
            let Some(value) = values.get(&variable.to_lowercase()) else {
                continue;
            };
            if settings.assign(name, value).is_err() {
                invalid.push(name);
            }
        }
        // Only the variable the named provider reads: a key for any other provider stays out of the settings.
        if let Some(KeySource::Variable(variable)) = settings.llm_provider.map(|provider| provider.preset().key) {
            settings.llm_provider_api_key = values.get(&variable.to_lowercase()).map(Secret::new);
        }
        if !invalid.is_empty() {
            // Name the setting, never echo the input: the field may be a key.
            return Err(ConfigurationError(format!("invalid settings: {}", invalid.join(", "))));
        }
        settings.validate_credentials(&mut Redactor::default())?;
        Ok(settings)
    }

    /// Every setting that is text rather than a key, by name, the extra body as the JSON it parses to: what a run
    /// learns credentials from. Taken apart without `..`, so a field added later does not compile until it is sorted
    /// here as text or not.
    pub fn text(&self) -> Vec<(&'static str, Value)> {
        let Settings {
            typesafe_api_key: _,
            ai_gateway_api_key: _,
            openrouter_api_key: _,
            browser_use_api_key: _,
            cloud_region: _,
            mcp_token: _,
            decision_source: _,
            decision_base_url,
            decision_model,
            decision_api_key: _,
            telnyx_api_key: _,
            openai_api_key: _,
            aimlapi_api_key: _,
            perplexity_api_key: _,
            llm_provider: _,
            llm_provider_api_key: _,
            llm_model,
            llm_base_url,
            llm_api_key: _,
            llm_strict: _,
            llm_strict_set: _,
            llm_extra_body,
            llm_reasoning: _,
            chrome,
            headed: _,
            profile,
        } = self;
        let extra_body = llm_extra_body
            .as_ref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::from(raw.as_str())));
        [
            ("decision_base_url", decision_base_url.clone().map(Value::from)),
            ("decision_model", decision_model.clone().map(Value::from)),
            ("llm_model", llm_model.clone().map(Value::from)),
            ("llm_base_url", llm_base_url.clone().map(Value::from)),
            ("llm_extra_body", extra_body),
            ("chrome", chrome.clone().map(Value::from)),
            ("profile", profile.as_ref().map(|path| Value::from(path.to_string_lossy().into_owned()))),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
        .collect()
    }

    /// Learn every text setting before checking any of them. Models, request body fields and paths can repeat
    /// a credential learned from another setting or from the caller's task.
    pub fn validate_credentials(&self, redactor: &mut Redactor) -> Result<(), ConfigurationError> {
        let text = self.text();
        for (_, value) in &text {
            redactor.register_tree(value);
        }
        let held: Vec<&str> = text
            .into_iter()
            .filter(|(name, value)| !BASE_ADDRESSES.contains(name) && redactor.reveals_value(value))
            .map(|(name, _)| name)
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        Err(ConfigurationError(format!("settings hold credentials: {}", held.join(", "))))
    }

    fn assign(&mut self, name: &str, value: &str) -> Result<(), ()> {
        let text = || Some(value.to_string());
        let secret = || Some(Secret::new(value));
        match name {
            "TYPESAFE_API_KEY" => self.typesafe_api_key = secret(),
            "AI_GATEWAY_API_KEY" => self.ai_gateway_api_key = secret(),
            "OPENROUTER_API_KEY" => self.openrouter_api_key = secret(),
            "BROWSER_USE_API_KEY" => self.browser_use_api_key = secret(),
            "cloud_region" => {
                self.cloud_region = Some(CloudRegion::parse(&value.trim().to_ascii_lowercase()).ok_or(())?);
            }
            "mcp_token" => self.mcp_token = secret(),
            "decision_source" => self.decision_source = Some(DecisionSource::parse(value).ok_or(())?),
            "decision_base_url" => self.decision_base_url = text(),
            "decision_model" => self.decision_model = text(),
            "decision_api_key" => self.decision_api_key = secret(),
            "TELNYX_API_KEY" => self.telnyx_api_key = secret(),
            "OPENAI_API_KEY" => self.openai_api_key = secret(),
            "AIMLAPI_API_KEY" => self.aimlapi_api_key = secret(),
            "PERPLEXITY_API_KEY" => self.perplexity_api_key = secret(),
            "llm_provider" => self.llm_provider = Some(LLMProvider::parse(value).ok_or(())?),
            "llm_model" => self.llm_model = text(),
            "llm_base_url" => self.llm_base_url = text(),
            "llm_api_key" => self.llm_api_key = secret(),
            "llm_strict" => {
                self.llm_strict = bool_of(&Value::String(value.into())).map_err(|_| ())?;
                self.llm_strict_set = true;
            }
            "llm_extra_body" => self.llm_extra_body = text(),
            "llm_reasoning" => self.llm_reasoning = Some(ReasoningEffort::parse(value).ok_or(())?),
            "chrome" => self.chrome = text(),
            "headed" => self.headed = bool_of(&Value::String(value.into())).map_err(|_| ())?,
            "profile" => self.profile = Some(PathBuf::from(value)),
            _ => {}
        }
        Ok(())
    }

    /// The model every LLM purpose runs on: FASTBROWSE_LLM_MODEL, else the default LLM.
    fn model(&self) -> String {
        self.llm_model.clone().filter(|model| !model.is_empty()).unwrap_or_else(|| DEFAULT_LLM.to_string())
    }

    pub fn models(&self) -> HashMap<LLMPurpose, String> {
        LLMPurpose::ALL.iter().map(|purpose| (*purpose, self.model())).collect()
    }

    /// The model the LLM answers decisions on, for the record of a `FASTBROWSE_DECISION_SOURCE=llm` evaluation.
    fn decision_llm_model(&self) -> String {
        let models = match self.llm_source() {
            LLMProvider::OpenRouter | LLMProvider::Gateway => Ok(self.models()),
            provider => self.preset_models(&provider.preset()),
        };
        models.ok().and_then(|mut models| models.remove(&LLMPurpose::Decision)).unwrap_or_else(|| self.model())
    }

    pub fn local_chrome(&self) -> LocalChrome {
        LocalChrome { binary: self.chrome.clone(), headed: self.headed, profile: self.profile.clone() }
    }

    /// The Jev provider a run starts on, and the one it fails over to when that one's retries run out.
    pub fn decision_route(&self) -> (DecisionSource, Option<DecisionSource>) {
        let source = self.decision_source.unwrap_or(if set(&self.openrouter_api_key) {
            DecisionSource::OpenRouter
        } else if set(&self.typesafe_api_key) {
            DecisionSource::TypeSafe
        } else {
            DecisionSource::Gateway
        });
        // A proxy may be a routing boundary, and the gateway cannot honour a direct-API model pin.
        if !source.serves_jev()
            || self.decision_base_url.as_ref().is_some_and(|url| !url.is_empty())
            || self.decision_model.is_some()
        {
            return (source, None);
        }
        let backup = match source {
            DecisionSource::OpenRouter | DecisionSource::TypeSafe => {
                set(&self.ai_gateway_api_key).then_some(DecisionSource::Gateway)
            }
            DecisionSource::Gateway if set(&self.openrouter_api_key) => Some(DecisionSource::OpenRouter),
            DecisionSource::Gateway => set(&self.typesafe_api_key).then_some(DecisionSource::TypeSafe),
            _ => None,
        };
        (source, backup)
    }

    /// Which providers a run will call, for the first line of a log: an outage reads differently with no backup.
    pub fn providers(&self) -> String {
        let (source, backup) = self.decision_route();
        let failover = match backup {
            Some(backup) => format!("backup {backup}"),
            None => "no backup: an outage past its retries ends the run".to_string(),
        };
        let llm = self.llm_source();
        let models = match llm {
            LLMProvider::OpenRouter | LLMProvider::Gateway => Ok(self.models()),
            _ => self.preset_models(&llm.preset()),
        };
        let models = match models {
            Ok(models) => models.into_values().collect::<BTreeSet<String>>().into_iter().collect::<Vec<_>>().join(", "),
            Err(_) => "model unset".to_string(),
        };
        format!("Jev {source} ({failover}); LLM {models} via {}", llm.label())
    }

    /// Where the LLM goes: the provider FASTBROWSE_LLM_PROVIDER names; otherwise a custom endpoint when
    /// FASTBROWSE_LLM_BASE_URL is set, else OpenRouter when keyed, otherwise the gateway, which serves the same models.
    pub fn llm_source(&self) -> LLMProvider {
        if let Some(provider) = self.llm_provider {
            return provider;
        }
        if self.llm_base_url().is_some() {
            return LLMProvider::Custom;
        }
        if set(&self.openrouter_api_key) { LLMProvider::OpenRouter } else { LLMProvider::Gateway }
    }

    /// An empty FASTBROWSE_LLM_BASE_URL= left in a `.env` is unset, not a request to an empty address.
    fn llm_base_url(&self) -> Option<&str> {
        self.llm_base_url.as_deref().map(str::trim).filter(|url| !url.is_empty())
    }

    pub fn decision(&self, http: &Http) -> Result<Box<dyn DecisionClient>, ConfigurationError> {
        self.validate_client_credentials(http)?;
        self.decision_from_catalog(http, None)
    }

    /// Resolve an explicit OpenRouter model pin before the caller fits a request. The pinned default and proxy
    /// endpoints use the checked-in profiles, as does configuration preflight.
    pub async fn resolve_decision(&self, http: &Http) -> Result<Box<dyn DecisionClient>, ConfigurationError> {
        self.validate_client_credentials(http)?;
        let is_openrouter = self.decision_route().0 == DecisionSource::OpenRouter;
        let has_pin = self.decision_model.as_ref().is_some_and(|model| !model.is_empty());
        let public_route = self
            .decision_base_url
            .as_deref()
            .is_none_or(|url| url.is_empty() || url.trim_end_matches('/') == OPENROUTER_URL);
        let catalog = if is_openrouter && has_pin && public_route && set(&self.openrouter_api_key) {
            let url = format!("{OPENROUTER_URL}/v1/models?output_modalities=decisions");
            http.get(&url, &[], 2.0)
                .await
                .ok()
                .filter(|response| response.is_success())
                .and_then(|response| serde_json::from_slice::<OpenRouterDecisionCatalog>(&response.body).ok())
        } else {
            None
        };
        self.decision_from_catalog(http, catalog.as_ref())
    }

    fn decision_from_catalog(
        &self,
        http: &Http,
        catalog: Option<&OpenRouterDecisionCatalog>,
    ) -> Result<Box<dyn DecisionClient>, ConfigurationError> {
        self.jev(http, catalog)
    }

    fn jev(
        &self,
        http: &Http,
        catalog: Option<&OpenRouterDecisionCatalog>,
    ) -> Result<Box<dyn DecisionClient>, ConfigurationError> {
        let (source, backup_source) = self.decision_route();
        let primary = self.decision_client(source, http, catalog)?;
        let Some(backup_source) = backup_source else { return Ok(primary) };
        Ok(Box::new(FailoverDecisionClient::new(
            primary,
            self.decision_client(backup_source, http, None)?,
            http.clone(),
        )))
    }

    fn decision_client(
        &self,
        source: DecisionSource,
        http: &Http,
        catalog: Option<&OpenRouterDecisionCatalog>,
    ) -> Result<Box<dyn DecisionClient>, ConfigurationError> {
        let client = self.source_client(source, http, catalog)?;
        Ok(Box::new(Sourced { client, source: source.as_str() }))
    }

    fn source_client(
        &self,
        source: DecisionSource,
        http: &Http,
        catalog: Option<&OpenRouterDecisionCatalog>,
    ) -> Result<Box<dyn DecisionClient>, ConfigurationError> {
        let base_url = |default: &'static str| match &self.decision_base_url {
            Some(url) if !url.is_empty() => url.clone(),
            _ => default.to_string(),
        };
        let model = |default: &'static str| match &self.decision_model {
            Some(model) if !model.is_empty() => model.clone(),
            _ => default.to_string(),
        };
        let key = |key: &Option<Secret>, message: &str| match key {
            Some(key) if key.is_set() => Ok(key.expose().to_string()),
            _ => Err(ConfigurationError(message.to_string())),
        };
        Ok(match source {
            DecisionSource::OpenRouter => {
                let model = model(OPENROUTER_MODEL);
                let client = SystemOneClient::new(
                    key(&self.openrouter_api_key, "set OPENROUTER_API_KEY for Jev via OpenRouter")?,
                    http.clone(),
                    &base_url(OPENROUTER_URL),
                    &model,
                );
                // Our pinned default uses OpenRouter's legacy unqualified Jev ID.
                let listed = if model == OPENROUTER_MODEL { "typesafe/jev-1.16" } else { &model };
                Box::new(match catalog.and_then(|catalog| catalog.resolve(listed)) {
                    Some((concrete, profile)) => client.openrouter_with_model(profile, concrete),
                    None => client.openrouter(),
                })
            }
            DecisionSource::TypeSafe => Box::new(
                SystemOneClient::new(
                    key(&self.typesafe_api_key, "set TYPESAFE_API_KEY for Jev via the direct API")?,
                    http.clone(),
                    &base_url(TYPESAFE_URL),
                    &model(JEV_MODEL),
                )
                .typesafe(),
            ),
            DecisionSource::Gateway => Box::new(VercelGatewayJevClient::new(
                key(
                    &self.ai_gateway_api_key,
                    "set OPENROUTER_API_KEY for Jev, or AI_GATEWAY_API_KEY for the gateway, or TYPESAFE_API_KEY",
                )?,
                http.clone(),
                &base_url(GATEWAY_URL),
            )),
            DecisionSource::Telnyx => Box::new(SystemOneClient::new(
                key(&self.telnyx_api_key, "set TELNYX_API_KEY for decisions via Telnyx")?,
                http.clone(),
                &base_url(TELNYX_URL),
                &model(TELNYX_MODEL),
            )),
            DecisionSource::OpenAI => Box::new(OpenAIDecisionsClient::new(
                key(&self.openai_api_key, "set OPENAI_API_KEY for decisions via OpenAI")?,
                http.clone(),
                &base_url(OPENAI_URL),
                &model(OPENAI_DECISIONS_MODEL),
            )),
            DecisionSource::Aimlapi => {
                let key = key(&self.aimlapi_api_key, "set AIMLAPI_API_KEY for decisions via AIMLAPI")?;
                let model = model(AIMLAPI_MODEL);
                // AIMLAPI takes gpt-6-luna in OpenAI's own shape and every other model in System One's.
                if model.rsplit('/').next() == Some(OPENAI_DECISIONS_MODEL) {
                    Box::new(OpenAIDecisionsClient::new(key, http.clone(), &base_url(AIMLAPI_URL), &model).unpriced())
                } else {
                    let client = SystemOneClient::new(key, http.clone(), &base_url(AIMLAPI_URL), &model);
                    // AIMLAPI lists every typesafe/ model at Jev's long context.
                    let client = if model.starts_with("typesafe/") { client.long_context() } else { client };
                    Box::new(client.at(DECISIONS_PATH).unpriced())
                }
            }
            DecisionSource::Perplexity => Box::new(
                SystemOneClient::new(
                    key(&self.perplexity_api_key, "set PERPLEXITY_API_KEY for decisions via Perplexity")?,
                    http.clone(),
                    &base_url(PERPLEXITY_URL),
                    &model(PERPLEXITY_MODEL),
                )
                .at(DECISIONS_PATH),
            ),
            // The LLM's own route and key: a decision setting would name a second model, which this source does not
            // have, so one given is refused rather than ignored.
            DecisionSource::Llm => {
                if self.decision_base_url.as_deref().is_some_and(|url| !url.trim().is_empty())
                    || self.decision_model.as_deref().is_some_and(|model| !model.trim().is_empty())
                {
                    return Err(ConfigurationError(
                        "the llm decision source asks the LLM: set FASTBROWSE_LLM_MODEL and FASTBROWSE_LLM_BASE_URL, \
                         not FASTBROWSE_DECISION_MODEL or FASTBROWSE_DECISION_BASE_URL"
                            .into(),
                    ));
                }
                Box::new(LLMDecisionClient::new(Arc::from(self.llm(http)?), self.decision_llm_model()))
            }
            // Only this source's own key: a TypeSafe, OpenRouter or gateway key must never reach another host.
            DecisionSource::Ollama | DecisionSource::Custom => {
                let base_url = match (source, &self.decision_base_url) {
                    (_, Some(url)) if !url.is_empty() => url.clone(),
                    (DecisionSource::Ollama, _) => OLLAMA_URL.to_string(),
                    _ => {
                        return Err(ConfigurationError(
                            "set FASTBROWSE_DECISION_BASE_URL to the System One host for the custom source".into(),
                        ));
                    }
                };
                let Some(model) = self.decision_model.as_deref().map(str::trim).filter(|model| !model.is_empty())
                else {
                    return Err(ConfigurationError(format!(
                        "set FASTBROWSE_DECISION_MODEL to the decision model the {source} source serves"
                    )));
                };
                let key = self.decision_api_key.as_ref().map(|key| key.expose().trim().to_string()).unwrap_or_default();
                Box::new(SystemOneClient::new(key, http.clone(), &base_url, model))
            }
        })
    }

    /// The extra request body, parsed. A malformed value is a configuration error, not a retry.
    fn extra_body(&self) -> Result<Map<String, Value>, ConfigurationError> {
        let Some(raw) = self.llm_extra_body.as_ref().filter(|raw| !raw.is_empty()) else { return Ok(Map::new()) };
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|_| ConfigurationError("FASTBROWSE_LLM_EXTRA_BODY is not valid JSON".into()))?;
        let Value::Object(parsed) = parsed else {
            return Err(ConfigurationError("FASTBROWSE_LLM_EXTRA_BODY must be a JSON object".into()));
        };
        let clashes = reserved_clashes(&parsed);
        if !clashes.is_empty() {
            return Err(ConfigurationError(format!(
                "FASTBROWSE_LLM_EXTRA_BODY cannot set {}: fastbrowse sets those fields itself",
                clashes.join(", ")
            )));
        }
        Ok(parsed)
    }

    /// Per-purpose models for a preset, falling back only on the preset's own defaults.
    ///
    /// The OpenRouter default is an id another provider would not serve, which surfaces as a 404 on the first plan
    /// rather than as the setting that is missing; a blank `FASTBROWSE_LLM_MODEL=` in a `.env` is unset too.
    fn preset_models(&self, preset: &Preset) -> Result<HashMap<LLMPurpose, String>, ConfigurationError> {
        LLMPurpose::ALL
            .iter()
            .map(|purpose| {
                self.llm_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .or_else(|| preset.models.map(|default| default(*purpose)))
                    .map(|model| (*purpose, model.to_string()))
                    .ok_or_else(|| {
                        ConfigurationError(match preset.provider {
                            LLMProvider::Custom => {
                                "set FASTBROWSE_LLM_MODEL to the model FASTBROWSE_LLM_BASE_URL serves".into()
                            }
                            provider => format!("set FASTBROWSE_LLM_MODEL to a model {} serves", provider.label()),
                        })
                    })
            })
            .collect()
    }

    /// The address a preset's requests go to. A provider's key is sent to that provider's host alone, so a hosted
    /// preset refuses another address rather than carry its key there.
    fn preset_url(&self, preset: &Preset) -> Result<String, ConfigurationError> {
        let provider = preset.provider;
        match (preset.endpoint, self.llm_base_url()) {
            (Endpoint::Hosted(url), None) => Ok(url.to_string()),
            (Endpoint::Hosted(_), Some(_)) => Err(ConfigurationError(format!(
                "FASTBROWSE_LLM_BASE_URL cannot be used with FASTBROWSE_LLM_PROVIDER={provider}, whose key goes to its \
                 own host only; use FASTBROWSE_LLM_PROVIDER=custom for another endpoint"
            ))),
            (Endpoint::Resource(suffixes), Some(url)) => {
                let parsed = url::Url::parse(url).ok();
                let host = parsed.as_ref().filter(|url| url.scheme() == "https").and_then(url::Url::host_str);
                match host {
                    Some(host) if suffixes.iter().any(|suffix| host.ends_with(suffix)) => Ok(url.to_string()),
                    _ => Err(ConfigurationError(format!(
                        "FASTBROWSE_LLM_BASE_URL must be an https address on {} for FASTBROWSE_LLM_PROVIDER={provider}",
                        suffixes.join(" or ")
                    ))),
                }
            }
            (Endpoint::Resource(suffixes), None) => Err(ConfigurationError(format!(
                "set FASTBROWSE_LLM_BASE_URL to your resource's /openai/v1 address on {} for \
                 FASTBROWSE_LLM_PROVIDER={provider}",
                suffixes.join(" or ")
            ))),
            (Endpoint::Local(_) | Endpoint::Custom, Some(url)) => Ok(url.to_string()),
            (Endpoint::Local(url), None) => Ok(url.to_string()),
            (Endpoint::Custom, None) => {
                Err(ConfigurationError("set FASTBROWSE_LLM_BASE_URL for FASTBROWSE_LLM_PROVIDER=custom".into()))
            }
        }
    }

    fn preset_llm(&self, preset: Preset, http: &Http) -> Result<Box<dyn LLMClient>, ConfigurationError> {
        let provider = preset.provider;
        let base_url = self.preset_url(&preset)?;
        let key = match preset.key {
            // Only this provider's own key: an OpenRouter or gateway key must never reach another host.
            KeySource::Local => {
                self.llm_api_key.as_ref().map(|key| key.expose().trim().to_string()).unwrap_or_default()
            }
            KeySource::Variable(variable) => match &self.llm_provider_api_key {
                Some(key) if !key.expose().trim().is_empty() => key.expose().trim().to_string(),
                _ => {
                    return Err(ConfigurationError(format!("set {variable} for FASTBROWSE_LLM_PROVIDER={provider}")));
                }
            },
        };
        if preset.wire == Wire::AnthropicMessages {
            let models = self.preset_models(&preset)?;
            return AnthropicLLM::new(key, http.clone(), &base_url, models, self.llm_reasoning, self.extra_body()?)
                .map(|llm| Box::new(llm) as Box<dyn LLMClient>)
                .map_err(ConfigurationError);
        }
        // The effort goes only where it was asked for: a strict server answers HTTP 400 to a field it does not know,
        // and each provider's own default is a better guess than OpenRouter's for its models.
        if self.llm_reasoning.is_some() && preset.reasoning.is_none() {
            return Err(ConfigurationError(format!(
                "{} takes no reasoning effort through its OpenAI-compatible API; unset FASTBROWSE_LLM_REASONING",
                provider.label()
            )));
        }
        let options = LLMOptions {
            reasoning_effort: self.llm_reasoning,
            reasoning_default: None,
            reasoning_field: preset.reasoning.unwrap_or(ReasoningField::OpenRouter),
            provider_routing: None,
            strict: if self.llm_strict_set { self.llm_strict } else { preset.strict },
            output_format: preset.output_format,
            auth_header: preset.auth_header,
            // A provider reached directly caches without a mark, and a strict one refuses a field it does not know.
            cache_breakpoints: false,
            extra_body: self.extra_body()?,
            provider: preset.provider,
            wire: preset.wire,
            responses_for_openai: false,
        };
        OpenAICompatibleLLM::new(key, http.clone(), &base_url, self.preset_models(&preset)?, options)
            .map(|llm| Box::new(llm) as Box<dyn LLMClient>)
            .map_err(ConfigurationError)
    }

    fn validate_client_credentials(&self, http: &Http) -> Result<(), ConfigurationError> {
        match http.trace.redactor() {
            Some(redactor) => {
                self.validate_credentials(&mut redactor.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
            }
            None => self.validate_credentials(&mut Redactor::default()),
        }
    }

    /// Resolve the configured LLM, or `Ok(None)` when no LLM provider, base URL, or API key was configured.
    ///
    /// A malformed explicit LLM configuration still returns `Err`, so an external session only falls back to
    /// `ExternalLlm` when LLM settings are genuinely absent.
    pub fn optional_llm(&self, http: &Http) -> Result<Option<Box<dyn LLMClient>>, ConfigurationError> {
        self.validate_client_credentials(http)?;
        let absent = self.llm_provider.is_none()
            && self.llm_base_url().is_none()
            && !set(&self.llm_api_key)
            && !set(&self.openrouter_api_key)
            && !set(&self.ai_gateway_api_key);
        if absent {
            return Ok(None);
        }
        self.llm(http).map(Some)
    }

    pub fn llm(&self, http: &Http) -> Result<Box<dyn LLMClient>, ConfigurationError> {
        self.validate_client_credentials(http)?;
        let source = self.llm_source();
        if source == LLMProvider::Gateway && self.llm_provider.is_some() && self.llm_base_url().is_some() {
            return Err(ConfigurationError(
                "FASTBROWSE_LLM_BASE_URL cannot be used with FASTBROWSE_LLM_PROVIDER=gateway, whose key goes to its own \
                 host only; use FASTBROWSE_LLM_PROVIDER=custom for another endpoint"
                    .into(),
            ));
        }
        if let (LLMProvider::OpenRouter, Some(base_url)) = (source, self.llm_base_url()) {
            // A proxy in front of OpenRouter is spoken to as OpenRouter is, routing and the Responses wire for OpenAI's
            // models included, so a run through it makes the requests a direct run makes. It gets
            // FASTBROWSE_LLM_API_KEY, never OPENROUTER_API_KEY, which goes to OpenRouter alone.
            let key = self.llm_api_key.as_ref().map(|key| key.expose().trim()).unwrap_or_default();
            return self.routed_llm(source, key, base_url, openrouter_provider_routing(), http);
        }
        let (key, base_url, routing) = match source {
            LLMProvider::OpenRouter => match &self.openrouter_api_key {
                Some(key) if key.is_set() => (key.expose(), LLM_OPENROUTER_URL, openrouter_provider_routing()),
                _ => return Err(ConfigurationError("set OPENROUTER_API_KEY or AI_GATEWAY_API_KEY for the LLM".into())),
            },
            LLMProvider::Gateway => match &self.ai_gateway_api_key {
                Some(key) if key.is_set() => (key.expose(), LLM_GATEWAY_URL, gateway_provider_routing()),
                _ => return Err(ConfigurationError("set AI_GATEWAY_API_KEY or OPENROUTER_API_KEY for the LLM".into())),
            },
            provider => return self.preset_llm(provider.preset(), http),
        };
        let primary = self.routed_llm(source, key, base_url, routing, http)?;
        // Chosen only because its key is set, OpenRouter falls back to a gateway key set beside it.
        let gateway = self.ai_gateway_api_key.as_ref().filter(|key| key.is_set());
        match (source, self.llm_provider, gateway) {
            (LLMProvider::OpenRouter, None, Some(gateway)) => Ok(Box::new(FailoverLLMClient::new(
                primary,
                self.routed_llm(
                    LLMProvider::Gateway,
                    gateway.expose(),
                    LLM_GATEWAY_URL,
                    gateway_provider_routing(),
                    http,
                )?,
                http.clone(),
            ))),
            _ => Ok(primary),
        }
    }

    fn routed_llm(
        &self,
        provider: LLMProvider,
        key: &str,
        base_url: &str,
        routing: Value,
        http: &Http,
    ) -> Result<Box<dyn LLMClient>, ConfigurationError> {
        let options = LLMOptions {
            reasoning_effort: self.llm_reasoning,
            reasoning_default: default_reasoning(&self.model()),
            provider_routing: Some(routing),
            provider,
            // The gateway's chat completions endpoint is the one it documents, so only OpenRouter's OpenAI models move.
            responses_for_openai: provider == LLMProvider::OpenRouter,
            ..LLMOptions::default()
        };
        OpenAICompatibleLLM::new(key, http.clone(), base_url, self.models(), options)
            .map(|llm| Box::new(llm) as Box<dyn LLMClient>)
            .map_err(ConfigurationError)
    }

    pub fn browser_key(&self) -> Result<&str, ConfigurationError> {
        match &self.browser_use_api_key {
            Some(key) if key.is_set() => Ok(key.expose()),
            _ => Err(ConfigurationError("set BROWSER_USE_API_KEY for a cloud browser".into())),
        }
    }
}

/// The extra body as `Debug` prints it: its keys, each value withheld, since it may hold a provider's own token that
/// nothing structural tells from any other value (#1381). A body that is not JSON prints as withheld whole.
fn withheld_body(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(mut body) => {
            crate::http::withhold(&mut body);
            body.to_string()
        }
        Err(_) => "<withheld>".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every setting is read with an address's credentials in it, and each one either refuses it or holds it where
    /// nothing prints it (a key, a masked base address). A model name or the extra body took it into every model
    /// request, and a path into errors and results (#1381).
    #[test]
    fn test_no_setting_takes_an_address_credential_where_it_is_shown() {
        for (name, variable) in FIELDS {
            let loaded = Settings::from_sources(&[(variable, "https://ops:s3t-pw@h.test/")], None);
            match loaded {
                Ok(settings) => assert!(!format!("{settings:?}").contains("s3t-pw"), "{name}"),
                Err(error) => assert!(!error.to_string().contains("s3t-pw"), "{name}: {error}"),
            }
        }
        for extra in [
            r#"{"metadata": "https://ops:s3t-pw@h.test/"}"#,
            r#"{"https://ops:s3t-pw@h.test/": "x"}"#,
            r#"{"metadata": "https:\/\/ops:s3t-pw@h.test\/"}"#,
        ] {
            let error = Settings::from_sources(&[("FASTBROWSE_LLM_EXTRA_BODY", extra)], None).unwrap_err();
            assert!(error.to_string().contains("llm_extra_body") && !error.to_string().contains("s3t-pw"), "{error}");
            // Settings built in code are checked where the body is read, before any request is written.
            let settings = Settings { llm_extra_body: Some(extra.into()), ..Settings::default() };
            let error = settings.llm(&Http::hyper()).err().expect("credential refused").to_string();
            assert!(error.contains("credentials") && !error.contains("s3t-pw"), "{error}");
        }
        let based = Settings::from_sources(&[("FASTBROWSE_LLM_BASE_URL", "https://ops:s3t-pw@h.test/v1")], None);
        assert!(based.is_ok(), "a base address may carry its provider's credentials");
    }

    /// The extra body may hold a provider's own token, which nothing structural tells from any other value, and a
    /// Chrome command may name a proxy with its password; `Debug` printed both as given (#1381).
    #[test]
    fn test_settings_print_the_extra_body_withheld_and_chrome_masked() {
        let settings = Settings {
            llm_extra_body: Some(r#"{"routing": {"token": "xb-t0ken"}}"#.into()),
            chrome: Some("chrome --proxy-server=http://ops:chr-pw@proxy.test:8080".into()),
            ..Settings::default()
        };
        let printed = format!("{settings:?}");
        assert!(!printed.contains("xb-t0ken") && !printed.contains("chr-pw"), "{printed}");
        assert!(printed.contains("routing") && printed.contains("proxy.test"), "{printed}");
    }
}
