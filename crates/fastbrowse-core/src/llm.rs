//! The contract for the injected LLM, structured generation for a named purpose.
//!
//! Python's `generate` is generic over the pydantic model it fills. A generic method would keep the trait from
//! being a `dyn` object, which a failover between providers needs, so the trait takes the response model as a
//! [`ResponseSchema`] and returns its validated JSON, and [`LLMClientExt::generate`] puts the type back.

use std::future::Future;
use std::marker::PhantomData;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::BoxFuture;
use crate::models::{Bytes, CostLine, FailureKind, LLMPurpose, MaybeUnavailable};
use crate::schema::{Schema, Ty, json_schema};
use crate::telemetry::{BudgetExceeded, Ledger};

literal_enum! {
    pub enum Role {
        System = "system",
        User = "user",
        Assistant = "assistant",
    }
}

/// A message's text, with the parts code wrote itself kept apart from everything else.
///
/// The run's boundary masks a resolved secret out of every message (`Redactor::mask_text`), and a one-character
/// secret blanked every such character out of the rules the model is told, `done was refused` among them (#1623).
/// Code-written text is the same whatever the secret is, so it shows nothing of it, and the boundary leaves it be.
/// Only `rule` and `number` write such text, and `rule` takes a literal, so no page, task, model or caller text can
/// be marked as code's. The code-written ranges are private and every method keeps them true to the text, so a
/// rewrite, a cut or a re-redaction carries them along instead of leaving offsets stale. What a message holds
/// without a claim, a deserialised one included, is plain and masked whole.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Text {
    content: String,
    /// Byte ranges of `content` code wrote: ascending, apart, each on character boundaries.
    written: Vec<(usize, usize)>,
}

impl Text {
    pub fn plain(content: impl Into<String>) -> Text {
        Text { content: content.into(), written: Vec::new() }
    }
    /// Words code wrote. A literal, so nothing read at run time can reach here.
    pub fn rule(mut self, text: &'static str) -> Text {
        self.push_rule(text);
        self
    }
    /// A count code computed.
    pub fn number(mut self, count: usize) -> Text {
        self.push_written(&count.to_string());
        self
    }
    /// Text from a page, the task, a model or a caller, after what is here.
    pub fn quoting(mut self, text: &str) -> Text {
        self.push_plain(text);
        self
    }
    /// `other` after this text, each part keeping what it was.
    pub fn then(mut self, other: &Text) -> Text {
        self.push(other);
        self
    }
    pub fn push_rule(&mut self, text: &'static str) {
        self.push_written(text);
    }
    fn push_written(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let start = self.content.len();
        match self.written.last_mut() {
            Some(last) if last.1 == start => last.1 += text.len(),
            _ => self.written.push((start, start + text.len())),
        }
        self.content.push_str(text);
    }
    /// Text from a page, the task, a model or a caller.
    pub fn push_plain(&mut self, text: &str) {
        self.content.push_str(text);
    }
    /// `other` after this text, each part keeping what it was.
    pub fn push(&mut self, other: &Text) {
        let shift = self.content.len();
        for (start, end) in &other.written {
            match self.written.last_mut() {
                Some(last) if last.1 == start + shift => last.1 = end + shift,
                _ => self.written.push((start + shift, end + shift)),
            }
        }
        self.content.push_str(&other.content);
    }
    pub fn as_str(&self) -> &str {
        &self.content
    }
    /// This text with `rewrite` applied to each plain stretch, so redacting it changes no code-written word.
    pub fn map_plain(&self, mut rewrite: impl FnMut(&str) -> String) -> Text {
        let mut out = Text::default();
        let mut at = 0;
        for &(start, end) in &self.written {
            out.content.push_str(&rewrite(&self.content[at..start]));
            out.push_written(&self.content[start..end]);
            at = end;
        }
        out.content.push_str(&rewrite(&self.content[at..]));
        out
    }
    /// The text before byte `at` and the text from it, each keeping its code-written words. An `at` past the end or
    /// inside a character is not a place this text can be cut: the whole of it comes back as plain text, which is
    /// masked whole, not as ranges that no longer hold.
    pub fn split_at(&self, at: usize) -> (Text, Text) {
        if !self.content.is_char_boundary(at) {
            return (Text::default(), Text::plain(self.content.clone()));
        }
        let within = |from: usize, to: usize| -> Vec<(usize, usize)> {
            self.written
                .iter()
                .filter(|(start, end)| *start < to && from < *end)
                .map(|(start, end)| ((*start).max(from) - from, (*end).min(to) - from))
                .collect()
        };
        (
            Text { content: self.content[..at].to_string(), written: within(0, at) },
            Text { content: self.content[at..].to_string(), written: within(at, self.content.len()) },
        )
    }
    pub(crate) fn written(&self) -> &[(usize, usize)] {
        &self.written
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.content)
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.content == *other
    }
}

impl std::ops::Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        &self.content
    }
}

impl From<String> for Text {
    fn from(content: String) -> Text {
        Text::plain(content)
    }
}

impl From<&str> for Text {
    fn from(content: &str) -> Text {
        Text::plain(content)
    }
}

// On the wire a text is its string, and one read back is plain: the request never carried a claim.
impl Serialize for Text {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.content)
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Text, D::Error> {
        String::deserialize(deserializer).map(Text::plain)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: Role,
    pub content: Text,
    /// JPEG or PNG bytes; clients that cannot see images must fail with `LLMError`, never drop them silently.
    #[serde(default)]
    pub images: Vec<Bytes>,
    /// Marks the end of a prompt prefix later calls repeat, so a provider that caches only at marked points (Bedrock,
    /// Anthropic) can cache it. A provider that caches on its own ignores the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_through: bool,
}

impl Message {
    pub fn new(role: Role, content: impl Into<Text>) -> Message {
        Message { role, content: content.into(), images: Vec::new(), cache_through: false }
    }
    /// This message, marked as the end of a prefix to cache.
    pub fn cached(self) -> Message {
        Message { cache_through: true, ..self }
    }
    pub fn system(content: impl Into<Text>) -> Message {
        Message::new(Role::System, content)
    }
    pub fn user(content: impl Into<Text>) -> Message {
        Message::new(Role::User, content)
    }
}

/// How a provider turns an image's pixels into input tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ImageRule {
    /// `hundredths` of a token for each square of `side` pixels the image covers. The sizes a provider shrinks an image
    /// to first are left out, which only ever counts more.
    Squares { side: u64, hundredths: u64 },
    /// `base` and then `tile` for each 512-pixel tile, once the image is shrunk to fit 2048 by 2048 and then to 768 on
    /// its shorter side.
    Tiles { base: u64, tile: u64 },
}

impl ImageRule {
    /// Claude models (platform.claude.com, vision, "Resolution and token cost").
    const ANTHROPIC: ImageRule = ImageRule::Squares { side: 28, hundredths: 100 };

    /// The rule OpenAI documents for each of its vision models at `auto` detail, which a request naming none gets
    /// (developers.openai.com, images and vision, "Calculating costs").
    const OPENAI: [(&[&str], ImageRule); 9] = [
        (
            &[
                "gpt-6-astra",
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
                "gpt-5.5",
                "gpt-5.4",
                "gpt-5.4-mini",
                "gpt-5.4-nano",
                "gpt-5.2",
                "gpt-5-mini",
            ],
            ImageRule::Squares { side: 32, hundredths: 120 },
        ),
        (&["gpt-5-nano"], ImageRule::Squares { side: 32, hundredths: 150 }),
        (&["gpt-4.1-mini"], ImageRule::Squares { side: 32, hundredths: 162 }),
        (&["o4-mini"], ImageRule::Squares { side: 32, hundredths: 172 }),
        (&["gpt-4.1-nano"], ImageRule::Squares { side: 32, hundredths: 246 }),
        (&["gpt-5.1", "gpt-5"], ImageRule::Tiles { base: 70, tile: 140 }),
        (&["o1", "o1-pro", "o3"], ImageRule::Tiles { base: 75, tile: 150 }),
        (&["gpt-4o", "gpt-4.1"], ImageRule::Tiles { base: 85, tile: 170 }),
        (&["gpt-4o-mini"], ImageRule::Tiles { base: 2833, tile: 5667 }),
    ];

    /// The rule documented for `model`, named as a provider or a gateway names it (`openai/gpt-5.2`, a dated
    /// `gpt-5.2-2025-12-11`, a `:variant`). A model no rule names has none: its family's could be another.
    fn of(model: &str) -> Option<ImageRule> {
        let name = model.rsplit('/').next().unwrap_or(model);
        let name = name.split(':').next().unwrap_or(name);
        if name.starts_with("claude-") {
            return Some(ImageRule::ANTHROPIC);
        }
        let undated = name.split_at_checked(name.len().saturating_sub(11)).map_or(name, |(head, date)| {
            let dated = date.bytes().enumerate().all(|(at, byte)| match at {
                0 | 5 | 8 => byte == b'-',
                _ => byte.is_ascii_digit(),
            });
            if dated && !head.is_empty() { head } else { name }
        });
        ImageRule::OPENAI.iter().find(|(models, _)| models.contains(&undated)).map(|(_, rule)| *rule)
    }

    fn tokens(self, width: u64, height: u64) -> u64 {
        match self {
            ImageRule::Squares { side, hundredths } => {
                (width.div_ceil(side) * height.div_ceil(side) * hundredths).div_ceil(100)
            }
            ImageRule::Tiles { base, tile } => {
                let (short, long) = (width.min(height), width.max(height));
                // Each shrink is rounded up to a whole pixel, so a side never counts a tile short.
                let (short, long) = if long > 2048 { ((short * 2048).div_ceil(long), 2048) } else { (short, long) };
                let (short, long) = if short > 768 { (768, (long * 768).div_ceil(short)) } else { (short, long) };
                base + tile * short.div_ceil(512) * long.div_ceil(512)
            }
        }
    }
}

/// The most input tokens any documented rule bills for an image `width` by `height` pixels: what an image is counted at
/// when the model's own rule is not known. Counted at its base64 length instead, a screenshot weighed millions of
/// tokens and ended a run with a 1.05M-token context `budget_exceeded` (#1767).
pub fn image_tokens(width: u64, height: u64) -> u64 {
    let rules = ImageRule::OPENAI.iter().map(|(_, rule)| *rule).chain([ImageRule::ANTHROPIC]);
    rules.map(|rule| rule.tokens(width, height)).max().unwrap_or(0)
}

/// The most input tokens `model` is billed for an image `width` by `height` pixels: by the rule its provider documents,
/// else `image_tokens`. Counted by one rule for every model, a square of 1024 pixels was reserved 1,369 tokens where
/// gpt-4o-mini bills 25,501.
pub fn image_tokens_of(model: &str, width: u64, height: u64) -> u64 {
    ImageRule::of(model).map_or_else(|| image_tokens(width, height), |rule| rule.tokens(width, height))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Generation<T> {
    pub data: T,
    pub cost: CostLine,
}

/// What kind of failure a model call met, named without anything it carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultClass {
    /// The provider answered this HTTP status.
    Http(u16),
    /// No answer came: a connection, timeout or proxy failure.
    Transport,
    /// The answer did not match the schema it was asked for.
    Schema,
    /// The answer was cut off before its JSON ended.
    Truncated,
    /// The provider's content filter stopped the answer.
    Filtered,
    /// The answer held no completion the client could read.
    Envelope,
    /// The request could not be made as asked: no model for the purpose, an image type or schema the wire cannot
    /// carry, or a context window that cannot hold the request.
    Request,
    /// An embedder's own client failed and said no more.
    Client,
}

impl std::fmt::Display for FaultClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FaultClass::Http(status) => write!(f, "http-{status}"),
            FaultClass::Transport => f.write_str("transport"),
            FaultClass::Schema => f.write_str("schema"),
            FaultClass::Truncated => f.write_str("truncated"),
            FaultClass::Filtered => f.write_str("filtered"),
            FaultClass::Envelope => f.write_str("envelope"),
            FaultClass::Request => f.write_str("request"),
            FaultClass::Client => f.write_str("client"),
        }
    }
}

/// A failed model call: its message, and the provider, purpose and class of the failure, which hold no content.
///
/// The hosted worker logs only `RunResult::failure_kind`, never the message, which can quote a response; a failure
/// named only `Llm.Failed` said neither which provider failed nor how (#1372). The class is set where the error is
/// made, the provider and purpose by the client that made the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub message: String,
    pub class: FaultClass,
    /// The provider `FASTBROWSE_LLM_PROVIDER` names, as `LLMProvider::as_str` spells it.
    pub provider: Option<String>,
    pub purpose: Option<LLMPurpose>,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Fault {
    pub fn new(class: FaultClass, message: impl Into<String>) -> Fault {
        Fault { message: message.into(), class, provider: None, purpose: None }
    }

    /// `provider/purpose/class`, with `unknown` for a part no one set.
    pub fn cause(&self) -> String {
        let purpose = self.purpose.map(|purpose| purpose.as_str().to_owned());
        let provider = self.provider.as_deref().unwrap_or("unknown");
        format!("{provider}/{}/{}", purpose.as_deref().unwrap_or("unknown"), self.class)
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LLMError {
    /// The model failed to return data matching the schema, or the transport failed.
    #[error("{}", .0.message)]
    Failed(Fault),
    /// A retryable HTTP status or a transport failure outlasted the provider's retry budget.
    #[error("{}", .0.message)]
    RetriesExhausted(Fault),
    /// The provider refused the key (HTTP 401 or 403), which no retry on that provider can change.
    #[error("{}", .0.message)]
    Rejected(Fault),
    /// The provider refused this request as sent (an HTTP 4xx status other than a refused key or a retryable one), such
    /// as a moderation flag on its prompt: sending it again changes nothing, but a request with other content can pass.
    #[error("{}", .0.message)]
    Refused(Fault),
    /// The client's reservation, or the receipt it recorded, broke a limit.
    #[error(transparent)]
    Budget(#[from] BudgetExceeded),
    /// The page redrew under the decision that would have sent this request, so it was not sent.
    #[error("the page redrew, so the decision it was for is discarded")]
    Superseded,
    /// An external session has no configured LLM for calls that require one (composition, image reading, drawn drag).
    #[error("no LLM is configured for this session")]
    Unconfigured,
}

impl LLMError {
    pub fn failed(class: FaultClass, message: impl Into<String>) -> LLMError {
        LLMError::Failed(Fault::new(class, message))
    }

    /// An answer that did not match its schema, the error every `ResponseSchema::validate_json` failure becomes.
    pub fn schema(message: impl Into<String>) -> LLMError {
        LLMError::failed(FaultClass::Schema, message)
    }

    /// The fault this error carries, if it is one a model call met.
    pub fn fault(&self) -> Option<&Fault> {
        match self {
            LLMError::Failed(fault)
            | LLMError::RetriesExhausted(fault)
            | LLMError::Rejected(fault)
            | LLMError::Refused(fault) => Some(fault),
            LLMError::Budget(_) | LLMError::Superseded | LLMError::Unconfigured => None,
        }
    }

    /// The error with the provider and purpose of the call it came from, where the maker did not set them.
    pub fn from_call(mut self, provider: &str, purpose: LLMPurpose) -> LLMError {
        if let LLMError::Failed(fault)
        | LLMError::RetriesExhausted(fault)
        | LLMError::Rejected(fault)
        | LLMError::Refused(fault) = &mut self
        {
            fault.provider.get_or_insert_with(|| provider.to_owned());
            fault.purpose.get_or_insert(purpose);
        }
        self
    }
}

impl FailureKind for LLMError {
    fn failure_kind(&self) -> String {
        match self {
            LLMError::Failed(fault) => format!("Failed/{}", fault.cause()),
            LLMError::RetriesExhausted(fault) => format!("RetriesExhausted/{}", fault.cause()),
            LLMError::Rejected(fault) => format!("Rejected/{}", fault.cause()),
            LLMError::Refused(fault) => format!("Refused/{}", fault.cause()),
            LLMError::Budget(exceeded) => exceeded.failure_kind(),
            LLMError::Superseded => "Superseded".into(),
            LLMError::Unconfigured => "Unconfigured".into(),
        }
    }
}

impl MaybeUnavailable for LLMError {
    fn is_unavailable(&self) -> bool {
        matches!(self, LLMError::RetriesExhausted(_))
    }
}

/// The response model a request asks for: its name and schema on the wire, and the validation its answer must pass.
pub trait ResponseSchema: Send + Sync {
    /// `schema.__name__`, the `json_schema.name` of the request.
    fn name(&self) -> String;

    /// `schema.model_json_schema()`.
    fn json_schema(&self) -> Value;

    /// `schema.model_validate_json(text)`, as the model's `model_dump(mode="json")`.
    fn validate_json(&self, text: &str) -> Result<Value, String>;
}

/// A Rust type as a response model.
pub struct Typed<T>(PhantomData<fn() -> T>);

impl<T> Default for Typed<T> {
    fn default() -> Self {
        Typed(PhantomData)
    }
}

impl<T: Schema + DeserializeOwned + Serialize> ResponseSchema for Typed<T> {
    fn name(&self) -> String {
        match T::ty() {
            Ty::Model(model) => model.name.clone(),
            _ => std::any::type_name::<T>().to_string(),
        }
    }

    fn json_schema(&self) -> Value {
        json_schema(&T::ty())
    }

    fn validate_json(&self, text: &str) -> Result<Value, String> {
        crate::validation::typed_json::<T>(text)
    }
}

pub trait LLMClient: Send + Sync {
    /// Return `schema`-validated data. `purpose` lets callers route models and attribute cost.
    ///
    /// The client reserves against `ledger` once per HTTP request it makes, because only it knows how many a repair or
    /// a re-ask costs; a caller that reserved instead would undercount them. A dropped future must stop owned
    /// requests and record their settled or unknown charges before it is gone, so no paid request outlives its cost
    /// result.
    fn generate_value<'a>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        schema: &'a dyn ResponseSchema,
        ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>>;

    /// The tokens a prompt may hold for the model that answers `purpose`: its context window less the output it
    /// reserves, where its provider lists them. A prompt is fitted to it; with none known, a prompt goes whole and the
    /// provider is the one to refuse it.
    fn context_tokens(&self, _purpose: LLMPurpose) -> BoxFuture<'_, Option<i64>> {
        Box::pin(async { None })
    }

    /// The most input tokens the model that answers `purpose` is billed for an image of this many pixels; a client that
    /// does not know its model counts the dearest rule documented.
    fn image_tokens(&self, _purpose: LLMPurpose, width: u64, height: u64) -> u64 {
        image_tokens(width, height)
    }
}

/// Stand-in client for an externally driven session with no configured LLM: every model call returns
/// [`LLMError::Unconfigured`] without spending budget or touching the network.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExternalLlm;

impl LLMClient for ExternalLlm {
    fn generate_value<'a>(
        &'a self,
        _purpose: LLMPurpose,
        _messages: &'a [Message],
        _schema: &'a dyn ResponseSchema,
        _ledger: Option<&'a Ledger>,
    ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
        Box::pin(async { Err(LLMError::Unconfigured) })
    }
}

/// `generate` with the response type named, as Python's generic method has it.
pub trait LLMClientExt: LLMClient {
    fn generate<'a, T>(
        &'a self,
        purpose: LLMPurpose,
        messages: &'a [Message],
        ledger: Option<&'a Ledger>,
    ) -> impl Future<Output = Result<Generation<T>, LLMError>> + Send + 'a
    where
        T: Schema + DeserializeOwned + Serialize + Send + 'a,
        Self: Sized,
    {
        async move {
            let schema = Typed::<T>::default();
            let generated = self.generate_value(purpose, messages, &schema, ledger).await?;
            let data = serde_json::from_value(generated.data).map_err(|e| {
                LLMError::Failed(Fault { purpose: Some(purpose), ..Fault::new(FaultClass::Schema, e.to_string()) })
            })?;
            Ok(Generation { data, cost: generated.cost })
        }
    }
}

impl<C: LLMClient + ?Sized> LLMClientExt for C {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::py::dump::Dump;

    /// A screenshot is billed by its pixels, as the model's provider documents (#1767).
    #[test]
    fn an_image_is_counted_at_the_tokens_its_model_bills_for_its_pixels() {
        // 56 by 33 squares of 28 pixels.
        assert_eq!(image_tokens_of("anthropic/claude-sonnet-5-5", 1568, 922), 1848);
        // 49 by 29 squares of 32 pixels, times 1.2.
        for model in ["gpt-5.6-luna", "openai/gpt-5.2-2025-12-11", "openai/gpt-5.4:nitro"] {
            assert_eq!(image_tokens_of(model, 1568, 922), 1706, "{model}");
        }
        // Shrunk to 1307 by 768: 3 by 2 tiles. A 2800-pixel square shrinks to 2048 and then 768: 2 by 2.
        assert_eq!(image_tokens_of("gpt-4o", 1568, 922), 85 + 6 * 170);
        assert_eq!(image_tokens_of("gpt-5.1", 2800, 2800), 70 + 4 * 140);
        assert_eq!(image_tokens_of("openai/gpt-4o-mini", 1024, 1024), 25_501);
        assert_eq!(image_tokens_of("gpt-4o", 10, 3200), 85 + 4 * 170);
    }

    /// A model no rule names is counted at the dearest, not at the rule of a name it starts with.
    #[test]
    fn an_image_for_a_model_with_no_documented_rule_is_counted_at_the_dearest() {
        for model in ["gpt-5.3-codex", "gpt-4o-mini-audio", "google/gemini-3-pro", ""] {
            assert_eq!(image_tokens_of(model, 1024, 1024), image_tokens(1024, 1024), "{model}");
        }
        assert_eq!(image_tokens(1024, 1024), 25_501);
        // Past the size tiles are shrunk to, the squares of the dearest rule count more.
        assert_eq!(image_tokens(8192, 8192), 161_219);
    }

    /// A client that hands back data without validating it against the schema it was given.
    struct Unvalidated;

    impl LLMClient for Unvalidated {
        fn generate_value<'a>(
            &'a self,
            _purpose: LLMPurpose,
            _messages: &'a [Message],
            _schema: &'a dyn ResponseSchema,
            _ledger: Option<&'a Ledger>,
        ) -> BoxFuture<'a, Result<Generation<Value>, LLMError>> {
            let cost = CostLine::new(crate::models::CostComponent::Llm, crate::models::CostBasis::Metered, Some(0.0));
            Box::pin(async move { Ok(Generation { data: serde_json::json!({}), cost }) })
        }
    }

    #[test]
    fn data_that_is_not_the_type_asked_for_names_the_purpose_and_no_provider() {
        // A client validates its answer against this schema, so only one that skipped it reaches here: no provider
        // answered wrong, and none is named.
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let generated = runtime.block_on(Unvalidated.generate::<crate::models::Link>(LLMPurpose::Compose, &[], None));
        let Err(LLMError::Failed(fault)) = generated else { panic!("expected a failed generation") };
        assert_eq!(fault.cause(), "unknown/compose/schema");
    }

    #[test]
    fn a_message_dumps_as_pydantic_does() {
        assert_eq!(Message::user("hi").dump_json(), r#"{"role":"user","content":"hi","images":[]}"#);
    }
}

#[cfg(test)]
mod text_tests {
    use super::*;

    /// Cutting, rewriting and joining keep each word with the side that wrote it, so a stale offset cannot exempt
    /// plain text from masking.
    #[test]
    fn test_a_text_keeps_what_code_wrote_through_a_cut_a_rewrite_and_a_join() {
        let mut text = Text::plain("é page ").rule("rule ");
        text.push_plain("más");
        text.push(&Text::default().rule("end").number(2));
        assert_eq!(text.as_str(), "é page rule másend2");
        assert_eq!(text.written(), &[(8, 13), (17, 21)]);

        // A rewrite that changes lengths moves the ranges with it and never touches code's words.
        let long = text.map_plain(|plain| plain.replace(['a', 'á'], "[secret:x]"));
        assert_eq!(long.as_str(), "é p[secret:x]ge rule m[secret:x]send2");
        assert!(long.written().iter().all(|(start, end)| matches!(&long[*start..*end], "rule " | "end2")));

        // A cut inside a multibyte character is refused as a cut: the whole text comes back plain.
        let (head, tail) = text.split_at(1);
        assert_eq!((head.as_str(), tail.as_str()), ("", "é page rule másend2"));
        assert!(tail.written().is_empty());
        let (head, tail) = text.split_at(10);
        assert_eq!((head.as_str(), tail.as_str()), ("é page ru", "le másend2"));
        assert_eq!(head.written(), &[(8, 10)]);
        assert_eq!(tail.written(), &[(0, 3), (7, 11)]);
    }

    #[test]
    fn test_a_deserialised_message_is_plain_text() {
        let message: Message = serde_json::from_str(r#"{"role":"user","content":"hello"}"#).unwrap();
        assert!(message.content.written().is_empty());
        assert_eq!(serde_json::to_value(&message).unwrap()["content"], "hello");
    }
}
