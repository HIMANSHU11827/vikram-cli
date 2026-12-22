//! The model seam.
//!
//! Requests carry [`vikram_contracts::Message`]s with their trust intact, so a provider cannot
//! silently strip provenance. A provider only translates; the kernel still decides whether a tool
//! call may run.

use futures_util::Stream;
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use vikram_contracts::{Block, Message, ToolCall, VikramError};

use crate::config::ThinkingEffort;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// How much reasoning a model is asked to do. [`Self::disabled`] asks for nothing and sends no
/// field at all, so a model that is not told to think behaves exactly as it did before this
/// existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThinkingConfig {
    budget_tokens: u32,
    effort: Option<ThinkingEffort>,
}

impl ThinkingConfig {
    /// What a bare `"thinking": true` means: the documented floor plus room to use it, and small
    /// enough to sit under the 4096-token `max_tokens` a request defaults to.
    pub const DEFAULT_BUDGET_TOKENS: u32 = 2_048;
    /// Anthropic rejects a `budget_tokens` under this.
    pub const MIN_BUDGET_TOKENS: u32 = 1_024;

    pub fn disabled() -> Self {
        Self {
            budget_tokens: 0,
            effort: None,
        }
    }

    /// Asking for reasoning, with the budget the providers that measure it in tokens get.
    pub fn for_budget(tokens: u32) -> Self {
        Self {
            budget_tokens: tokens.max(1),
            effort: None,
        }
    }

    /// The level to ask for, for a provider whose models take a level instead of a budget. A
    /// disabled setting stays disabled: a level alone is not a request to think.
    pub fn with_effort(mut self, effort: ThinkingEffort) -> Self {
        if self.is_enabled() {
            self.effort = Some(effort);
        }
        self
    }

    /// From the operator's file. `thinking` is the switch; a file written when it was the only
    /// field names no budget and gets the default, which is what "enabled" has always meant.
    pub fn from_config(config: &crate::config::Config) -> Self {
        if !config.thinking {
            return Self::disabled();
        }
        Self {
            budget_tokens: config
                .thinking_budget_tokens
                .unwrap_or(Self::DEFAULT_BUDGET_TOKENS)
                .max(1),
            effort: config.thinking_effort,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.budget_tokens > 0
    }

    pub fn budget_tokens(&self) -> u32 {
        self.budget_tokens
    }

    pub fn effort(&self) -> Option<ThinkingEffort> {
        self.effort
    }
}

/// How a model family accepts a request to think. Anthropic changed the shape: `enabled` with a
/// token budget is what earlier families take, 4.6 and later take `adaptive` with an effort level,
/// and 4.7 and later answer a budget body with a 400. A family absent from the table is asked for
/// nothing — the table is the only place this is decided, so no caller guesses from a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingSupport {
    /// `{"type": "enabled", "budget_tokens": n}`.
    Budget,
    /// `{"type": "adaptive"}`, with an effort level when one was chosen.
    Adaptive,
    /// Nothing is sent.
    None,
}

/// Longest family first: an adaptive family is spelled like the broader budget family it grew
/// out of (`claude-sonnet-4-6` before `claude-sonnet-4`), so it must be tested first.
const ANTHROPIC_THINKING_FAMILIES: &[(&str, ThinkingSupport)] = &[
    ("claude-opus-5", ThinkingSupport::Adaptive),
    ("claude-sonnet-5", ThinkingSupport::Adaptive),
    ("claude-haiku-5", ThinkingSupport::Adaptive),
    ("claude-fable", ThinkingSupport::Adaptive),
    ("claude-mythos", ThinkingSupport::Adaptive),
    ("claude-opus-4-7", ThinkingSupport::Adaptive),
    ("claude-sonnet-4-7", ThinkingSupport::Adaptive),
    ("claude-opus-4-6", ThinkingSupport::Adaptive),
    ("claude-sonnet-4-6", ThinkingSupport::Adaptive),
    ("claude-opus-4-5", ThinkingSupport::Budget),
    ("claude-sonnet-4-5", ThinkingSupport::Budget),
    ("claude-haiku-4-5", ThinkingSupport::Budget),
    ("claude-opus-4-1", ThinkingSupport::Budget),
    ("claude-opus-4", ThinkingSupport::Budget),
    ("claude-sonnet-4", ThinkingSupport::Budget),
    ("claude-3-7", ThinkingSupport::Budget),
];

/// Which `thinking` shape this model takes, if any.
pub fn anthropic_thinking_support(model: &str) -> ThinkingSupport {
    let family = family_of(model);
    ANTHROPIC_THINKING_FAMILIES
        .iter()
        .find(|(prefix, _)| family.starts_with(prefix))
        .map(|(_, support)| *support)
        .unwrap_or(ThinkingSupport::None)
}

/// The families whose OpenAI-compatible endpoints accept `reasoning_effort`.
const REASONING_EFFORT_FAMILIES: &[&str] = &["o1", "o3", "o4", "gpt-5"];

/// Whether `reasoning_effort` means anything to this model. A model outside the table gets no
/// level rather than a field the endpoint would reject or ignore.
pub fn accepts_reasoning_effort(model: &str) -> bool {
    let family = family_of(model);
    REASONING_EFFORT_FAMILIES
        .iter()
        .any(|prefix| family.starts_with(prefix))
}

/// A routed name like `openai/o3` is judged by its last segment, and case is a spelling of the
/// same family — the rule `openai::prefers_completion_tokens` already follows.
fn family_of(model: &str) -> String {
    model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase()
}

/// Reasoning is bound to the model that produced it. Anthropic refuses a thinking signature it
/// did not mint — replaying a foreign one is an HTTP 400 — and another model's scratchpad is
/// instruction for no endpoint. A request replayed against a different model therefore carries
/// the conversation and its tool results without the reasoning behind them.
fn without_reasoning(mut request: CompletionRequest) -> CompletionRequest {
    for message in &mut request.messages {
        message
            .blocks
            .retain(|block| !matches!(block, Block::Reasoning { .. }));
    }
    request
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: Option<u32>,
    /// How many leading messages are the host-built context prefix — the stable system blocks the
    /// turn assembles before the transcript. Providers that plan cache breakpoints must only
    /// treat `Trust::Host` blocks inside this span as the stable boundary: a `Role::System`
    /// message living in the transcript (a compaction summary, a worker brief) is host-authored
    /// too, but it sits after per-turn content, so letting it move the breakpoint would pull the
    /// volatile blocks into the cached prefix and lose the cache every step.
    pub prefix_len: usize,
    /// A stable per-conversation routing hint for prompt caching. The OpenAI-compatible
    /// provider sends it as `prompt_cache_key`; providers without an equivalent ignore it.
    /// `None` for one-shot calls (compaction, titling) that share no prefix worth routing.
    pub cache_key: Option<String>,
    /// The reasoning level the orchestrator routed this session to. When present and thinking is
    /// enabled, it overrides the operator's global `thinking_effort` for this request.
    pub effort: Option<String>,
}

impl CompletionRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>, tools: Vec<ToolSpec>) -> Self {
        Self {
            model: model.into(),
            prefix_len: messages.len(),
            messages,
            tools,
            max_output_tokens: None,
            cache_key: None,
            effort: None,
        }
    }
}

/// Why a completion stopped, in provider-neutral terms.
///
/// Each wire names this differently (OpenAI's `finish_reason`, Anthropic's `stop_reason`), and
/// the turn used to recover the fact by matching marker text the providers appended to the
/// answer — a channel that broke whenever the wording drifted. The providers now parse their
/// wire value into this enum once, at stream finish, and [`ProviderEvent::Finished`] carries it
/// typed. The marker notes still exist for the model and the operator (see `anthropic.rs` /
/// `openai.rs`), but they are generated *from* the enum now, not read back for the verdict.
///
/// Absolute: providers that cannot name a reason send `None` on the finish (see
/// [`ProviderEvent::Finished`]), which is what an external/plugin provider behind the
/// [`Provider`] trait gets until it sets the field — the turn keeps its note-marker parsing
/// only as the fallback for exactly that case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The model finished its answer (`stop`, `end_turn`).
    EndTurn,
    /// The output-token limit cut the answer off (`length`, `max_tokens`).
    MaxTokens,
    /// A configured stop sequence ended the answer (`stop_sequence`).
    StopSequence,
    /// The model asked to call a tool (`tool_calls`, `function_call`, `tool_use`).
    ToolUse,
    /// The provider's content filter stopped the answer (`content_filter`).
    ContentFilter,
    /// The model declined to answer (`refusal`).
    Refused,
    /// The provider paused a long-running turn (`pause_turn`); the answer so far is whole as
    /// far as it goes, but it is not a final answer in the provider's own terms.
    Paused,
    /// The provider ended the stream in error (`error`). In-tree providers surface a wire
    /// `error` as a stream failure rather than a finish; this variant exists for a provider
    /// that reports it on the finish instead.
    Error,
    /// A wire value this runtime does not know, kept verbatim so a new provider spelling is
    /// visible (and journaled) rather than silently read as a clean end.
    Other(String),
}

impl StopReason {
    /// OpenAI-compatible `finish_reason` values. Unknown spellings keep their wire text as
    /// [`Self::Other`] so the turn can still fall back to the provider's note text.
    pub fn from_openai_finish_reason(raw: &str) -> Self {
        match raw {
            "stop" => Self::EndTurn,
            "length" => Self::MaxTokens,
            "content_filter" => Self::ContentFilter,
            "tool_calls" | "function_call" => Self::ToolUse,
            "error" => Self::Error,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Anthropic Messages `stop_reason` values. Unknown spellings keep their wire text as
    /// [`Self::Other`] for the same reason as the OpenAI mapping above.
    pub fn from_anthropic_stop_reason(raw: &str) -> Self {
        match raw {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "stop_sequence" => Self::StopSequence,
            "tool_use" => Self::ToolUse,
            "refusal" => Self::Refused,
            "pause_turn" => Self::Paused,
            "error" => Self::Error,
            other => Self::Other(other.to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    /// A thinking/reasoning delta exposed by the provider (only when permitted by the model).
    ThinkingDelta(String),
    /// The provider's signature over the thought streamed so far. Anthropic mints one per thinking
    /// block and refuses a replayed block that lacks it, so it travels as its own event rather
    /// than as answer text, and the transcript keeps it beside the thought.
    ThinkingSignature(String),
    /// A complete tool call, emitted by the provider once its arguments are fully streamed.
    ToolCall(ToolCall),
    /// A tool call the provider assembled but could not parse. The call is still the model's own
    /// request — it belongs in the transcript — but its arguments are unreadable, so the kernel
    /// answers it with a failed result instead of running a tool on a guess or quoting the failure
    /// back as assistant speech. `content` is what the model reads as the result.
    ToolCallRejected {
        call: ToolCall,
        content: String,
    },
    /// The endpoint refused the request and it is being sent again. `status` is the HTTP code that
    /// caused it, or `0` when the connection never got that far. Reported so an interface can say
    /// why the clock is moving: without it, a backoff is indistinguishable from a hung turn.
    Retrying {
        attempt: u32,
        of: u32,
        wait_ms: u64,
        status: u16,
    },
    Finished {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        /// Why the completion stopped, when the provider parsed its wire value into a
        /// [`StopReason`]. In-tree providers always set it at stream finish; `None` means the
        /// provider did not say (an external/plugin [`Provider`] that predates the field), and
        /// the turn then falls back to reading the provider's marker note in the text stream.
        stop_reason: Option<StopReason>,
    },
}

pub type ProviderStream =
    Pin<Box<dyn Stream<Item = std::result::Result<ProviderEvent, VikramError>> + Send>>;

/// What one completion cost, as the endpoint itself reported it. Every field is optional because
/// a number nobody sent is unknown, not zero: a fabricated `0` would read as a measured miss and
/// make every caching claim look falsified.
///
/// The cache figures are three fields rather than one because the wires count differently.
/// Anthropic reports `cache_read_input_tokens` and `cache_creation_input_tokens` beside an
/// `input_tokens` that excludes both; OpenAI reports `cached_tokens` as a *subset* of
/// `prompt_tokens`. [`Self::cache_hit_rate`] absorbs that difference so an operator reads one
/// number instead of two conventions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Prompt tokens billed at the plain input price. On Anthropic this excludes cache reads and
    /// cache writes; on OpenAI it includes the cached prefix.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Anthropic `usage.cache_read_input_tokens`: prefix tokens served from the cache.
    pub cache_read_tokens: Option<u64>,
    /// Anthropic `usage.cache_creation_input_tokens`: prefix tokens written to the cache.
    pub cache_creation_tokens: Option<u64>,
    /// OpenAI `usage.prompt_tokens_details.cached_tokens`.
    pub cached_prompt_tokens: Option<u64>,
}

impl Usage {
    /// Whether the endpoint said anything at all. Distinct from "everything was zero", which is
    /// only knowable when a field carries `Some(0)`.
    pub fn is_reported(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_creation_tokens.is_some()
            || self.cached_prompt_tokens.is_some()
    }

    /// The whole prompt this completion processed, in whichever convention the wire used.
    /// Anthropic's `input_tokens` excludes cache reads and writes, so they are added back; OpenAI's
    /// `prompt_tokens` already contains its cached subset and is returned as-is. This is the
    /// figure context accounting wants — the anchor, the estimator's calibration and the meter all
    /// describe the prompt's size, not the plain-rate slice of it. `None` when the endpoint
    /// reported no input count.
    pub fn prompt_total_tokens(&self) -> Option<u64> {
        let input = self.input_tokens?;
        if self.cache_read_tokens.is_some() || self.cache_creation_tokens.is_some() {
            return Some(
                input
                    + self.cache_read_tokens.unwrap_or(0)
                    + self.cache_creation_tokens.unwrap_or(0),
            );
        }
        Some(input)
    }

    /// The prompt the cache did not answer, in whichever convention filled the fields: OpenAI's
    /// cached count is subtracted from the prompt that contains it, while Anthropic's writes are
    /// added because its `input_tokens` excludes them. `None` when the arithmetic cannot be
    /// supported — a rate computed from a denominator nobody reported would be invented.
    fn uncached_input_tokens(&self) -> Option<u64> {
        let input = self.input_tokens?;
        match self.cached_prompt_tokens {
            // A cached count larger than the prompt it came from is a broken payload, not a hit.
            Some(cached) => input.checked_sub(cached),
            None => Some(input + self.cache_creation_tokens.unwrap_or(0)),
        }
    }

    /// Share of the prompt the cache answered: `cached / (cached + uncached input)`. `None` when
    /// no cache figure was reported, or when there is no prompt to divide by — an empty prompt is
    /// unknown, never a 100% (or 0%) hit rate.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let cached = self.cached_prompt_tokens.or(self.cache_read_tokens)?;
        let total = cached + self.uncached_input_tokens()?;
        (total > 0).then(|| cached as f64 / total as f64)
    }

    /// The record a journal can store as-is. A number the endpoint did not report is `null`
    /// rather than `0`, and the rate is `null` when it cannot be derived, so absence survives
    /// into whatever reads the journal back.
    pub fn status_record(&self) -> Value {
        serde_json::json!({
            "input_tokens": self.input_tokens,
            "cache_read_tokens": self.cache_read_tokens,
            "cache_creation_tokens": self.cache_creation_tokens,
            "cached_prompt_tokens": self.cached_prompt_tokens,
            "cache_hit_rate": self.cache_hit_rate(),
        })
    }
}

/// Where a provider parks the accounting of the completion it just streamed. A `Mutex` rather
/// than separate atomics because the five numbers are one completion's report and must be read
/// as such: a half-updated pair would show a hit rate for a prompt nobody billed.
pub(crate) type UsageSlot = Arc<Mutex<Option<Usage>>>;

pub(crate) fn usage_slot() -> UsageSlot {
    Arc::new(Mutex::new(None))
}

/// Store one completion's report. A provider that reported nothing leaves whatever was there, so
/// the slot never turns "unknown" into a zeroed record.
pub(crate) fn record_usage(slot: &Mutex<Option<Usage>>, usage: Usage) {
    if !usage.is_reported() {
        return;
    }
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(usage);
    }
}

pub(crate) fn read_usage(slot: &Mutex<Option<Usage>>) -> Option<Usage> {
    slot.lock().ok().and_then(|slot| *slot)
}

/// Record the numbers attached to a batch of events, but only when that batch *is* the finish:
/// the report belongs to a completed completion, and a provider that fails mid-stream has not
/// spent a prompt the caller should bill against the cache.
///
/// The closure is what keeps this shared between two providers that accumulate usage in two
/// different structs.
pub(crate) fn record_when_finished(
    slot: &Mutex<Option<Usage>>,
    events: &[ProviderEvent],
    usage: impl FnOnce() -> Usage,
) {
    if events
        .iter()
        .any(|event| matches!(event, ProviderEvent::Finished { .. }))
    {
        record_usage(slot, usage());
    }
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    /// Only from configuration. A provider that does not know must return `None`; inventing a
    /// window would corrupt the context metric.
    fn context_window(&self) -> Option<u64>;
    fn stream(&self, request: CompletionRequest) -> ProviderStream;
    /// The accounting from the last completion this provider finished, when the endpoint reported
    /// one. `None` is "nothing was said" — a provider that does not report usage keeps this
    /// default, so no implementation is forced to invent a number to satisfy the trait.
    ///
    /// One instance keeps one slot, so concurrent turns sharing a provider overwrite each other:
    /// the value is a point sample of the latest completion, not a ledger.
    fn last_usage(&self) -> Option<Usage> {
        None
    }
    /// Downcasting hook for wrappers ([`EndpointChainProvider`] and tests). Providers that do
    /// not need it keep the default `None`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Build the provider `config.provider` names. An unknown kind is an error, not a silent
/// default: a typo in `provider` must fail at startup rather than bill the wrong endpoint.
/// When `config.fallback_model` is set, the result wraps the primary in a [`FallbackProvider`]
/// that retries the same request against that model before any output has been produced.
/// `config.fallback_endpoints` then wraps everything built so far in an
/// [`EndpointChainProvider`]: each configured endpoint is tried, in order, only when the one
/// before it fails *transiently* before producing any output — a refusal (`ProviderRejected`)
/// or a half-written answer ends the turn instead of being replayed elsewhere.
pub fn for_config(config: &crate::config::Config) -> crate::Result<Option<Arc<dyn Provider>>> {
    let Some(primary) = build(config)? else {
        return Ok(None);
    };
    let mut providers = vec![with_model_fallback(primary, config)?];
    for endpoint in &config.fallback_endpoints {
        if let Some(provider) = build(&endpoint_config(config, endpoint))? {
            providers.push(provider);
        }
    }
    if providers.len() == 1 {
        return Ok(providers.pop());
    }
    Ok(Some(Arc::new(EndpointChainProvider::new(providers))))
}

/// The primary plus its same-endpoint `fallback_model`, when one is configured.
fn with_model_fallback(
    primary: Arc<dyn Provider>,
    config: &crate::config::Config,
) -> crate::Result<Arc<dyn Provider>> {
    let fallback_model = config.fallback_model.trim();
    if fallback_model.is_empty() {
        return Ok(primary);
    }
    let mut fallback_config = config.clone();
    fallback_config.model = fallback_model.to_owned();
    match build(&fallback_config)? {
        Some(fallback) => Ok(Arc::new(FallbackProvider::new(primary, fallback))),
        // Same endpoint, key and kind as the primary, so a non-empty fallback model builds;
        // if it somehow did not, the primary still answers rather than failing the boot.
        None => Ok(primary),
    }
}

/// A [`Config`] view of one `fallback_endpoints` entry: empty fields inherit the primary's,
/// so "same gateway, different key" is a one-field entry.
fn endpoint_config(
    config: &crate::config::Config,
    endpoint: &crate::config::FallbackEndpoint,
) -> crate::config::Config {
    let mut merged = config.clone();
    if !endpoint.provider.trim().is_empty() {
        merged.provider = endpoint.provider.clone();
    }
    if !endpoint.base_url.trim().is_empty() {
        merged.base_url = endpoint.base_url.clone();
    }
    merged.model = endpoint.model.clone();
    if !endpoint.api_key_env.trim().is_empty() {
        merged.api_key_env = endpoint.api_key_env.clone();
    }
    if endpoint.context_window.is_some() {
        merged.context_window = endpoint.context_window;
    }
    merged
}

/// Whether `kind` names a backend [`build`] can construct. `""` counts as `openai`, matching
/// the config default; anything else is a typo the CLI should refuse before it reaches disk.
pub fn is_provider_kind(kind: &str) -> bool {
    matches!(kind.trim(), "" | "openai" | "anthropic")
}

fn build(config: &crate::config::Config) -> crate::Result<Option<Arc<dyn Provider>>> {
    match config.provider.trim() {
        "openai" | "" => Ok(crate::openai::OpenAiProvider::from_config(config)?
            .map(|provider| Arc::new(provider) as Arc<dyn Provider>)),
        "anthropic" => Ok(crate::anthropic::AnthropicProvider::from_config(config)?
            .map(|provider| Arc::new(provider) as Arc<dyn Provider>)),
        other => Err(crate::RuntimeError::Config {
            path: crate::config::config_path(),
            reason: format!("unknown provider `{other}`; expected `openai` or `anthropic`"),
        }),
    }
}

/// Two providers on the same endpoint: the fallback is tried only when the primary's stream
/// fails *before yielding any event*. Once output has started, an error propagates — replaying
/// a half-written answer under a different model would corrupt the transcript.
pub struct FallbackProvider {
    primary: Arc<dyn Provider>,
    fallback: Arc<dyn Provider>,
    /// Filled by the stream from whichever provider actually answered. Reading the children
    /// directly would report an earlier turn's cache numbers when the primary failed before its
    /// first token.
    usage: UsageSlot,
}

impl FallbackProvider {
    pub fn new(primary: Arc<dyn Provider>, fallback: Arc<dyn Provider>) -> Self {
        Self {
            primary,
            fallback,
            usage: usage_slot(),
        }
    }
}

impl Provider for FallbackProvider {
    fn name(&self) -> &str {
        self.primary.name()
    }

    fn model(&self) -> &str {
        self.primary.model()
    }

    fn context_window(&self) -> Option<u64> {
        self.primary.context_window()
    }

    fn last_usage(&self) -> Option<Usage> {
        read_usage(&self.usage)
    }

    fn stream(&self, request: CompletionRequest) -> ProviderStream {
        let mut fallback_request = without_reasoning(request.clone());
        fallback_request.model = self.fallback.model().to_owned();
        Box::pin(FallbackStream {
            current: self.primary.stream(request),
            current_provider: Arc::clone(&self.primary),
            pending: Some((self.fallback.clone(), fallback_request)),
            started: false,
            usage: Arc::clone(&self.usage),
        })
    }
}

struct FallbackStream {
    current: ProviderStream,
    /// The provider `current` belongs to, so a finish can be attributed to the right accounting.
    current_provider: Arc<dyn Provider>,
    /// Held until needed: `Provider::stream` spawns the request eagerly, so building the
    /// fallback up front would send it twice.
    pending: Option<(Arc<dyn Provider>, CompletionRequest)>,
    started: bool,
    usage: UsageSlot,
}

impl Stream for FallbackStream {
    type Item = std::result::Result<ProviderEvent, VikramError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.current.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    // A `Retrying` notice is the endpoint asking for time, not output: the
                    // request is still replayable, so it must not close the fallback window.
                    if !matches!(event, ProviderEvent::Retrying { .. }) {
                        self.started = true;
                    }
                    if matches!(event, ProviderEvent::Finished { .. })
                        && let Some(usage) = self.current_provider.last_usage()
                    {
                        record_usage(&self.usage, usage);
                    }
                    return Poll::Ready(Some(Ok(event)));
                }
                Poll::Ready(Some(Err(err))) => {
                    if self.started {
                        return Poll::Ready(Some(Err(err)));
                    }
                    let Some((provider, request)) = self.pending.take() else {
                        return Poll::Ready(Some(Err(err)));
                    };
                    self.current = provider.stream(request);
                    self.current_provider = provider;
                }
                other => return other,
            }
        }
    }
}

/// Ordered failover across *endpoints*: the providers `config.fallback_endpoints` names,
/// behind the primary. Stricter than [`FallbackProvider`] in what may trigger the move —
/// only a [`VikramError::ProviderTransient`] before any output does. A `ProviderRejected`
/// (bad request, refused credentials, spent quota) is the endpoint's final word and is not
/// replayed against a different account; nor is an error once output has started, for the
/// same reason the model fallback refuses: a half-written answer cannot be continued under
/// another endpoint without corrupting the transcript.
pub struct EndpointChainProvider {
    providers: Vec<Arc<dyn Provider>>,
    /// Filled by the stream from the endpoint that answered, not from the first one in the
    /// chain: after a failover the primary's slot still holds whatever it reported last time.
    usage: UsageSlot,
    /// Per-endpoint cool-down deadline after a transient failure before any output.
    cooldowns: Arc<Vec<Mutex<Option<std::time::Instant>>>>,
    cooldown: std::time::Duration,
}

/// How long a failed endpoint is skipped before it is tried again.
pub const ENDPOINT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

impl EndpointChainProvider {
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        debug_assert!(!providers.is_empty());
        let cooldowns = Arc::new(
            (0..providers.len())
                .map(|_| Mutex::new(None))
                .collect::<Vec<_>>(),
        );
        Self {
            providers,
            usage: usage_slot(),
            cooldowns,
            cooldown: ENDPOINT_COOLDOWN,
        }
    }

    /// Override the cool-down applied to an endpoint after a transient failure.
    pub fn with_cooldown(mut self, cooldown: std::time::Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    fn is_cooling(&self, idx: usize) -> bool {
        if self.cooldown.is_zero() {
            return false;
        }
        self.cooldowns
            .get(idx)
            .and_then(|slot| slot.lock().ok())
            .is_some_and(|until| until.is_some_and(|deadline| std::time::Instant::now() < deadline))
    }

    /// Configured order, with cooling endpoints moved to the back unless every endpoint is
    /// cooling, so a turn never fails solely because of cool-downs.
    fn order(&self) -> Vec<usize> {
        let any_ready = (0..self.providers.len()).any(|idx| !self.is_cooling(idx));
        (0..self.providers.len())
            .filter(|idx| !any_ready || !self.is_cooling(*idx))
            .collect()
    }

    /// How many endpoints the chain can try, primary first.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

impl Provider for EndpointChainProvider {
    fn name(&self) -> &str {
        self.providers[0].name()
    }

    fn model(&self) -> &str {
        self.providers[0].model()
    }

    fn context_window(&self) -> Option<u64> {
        self.providers[0].context_window()
    }

    fn last_usage(&self) -> Option<Usage> {
        read_usage(&self.usage)
    }

    fn stream(&self, request: CompletionRequest) -> ProviderStream {
        let order = self.order();
        let first = order[0];
        let mut pending = VecDeque::new();
        for &idx in order.iter().skip(1) {
            let provider = &self.providers[idx];
            // Each endpoint answers with the model it was configured for — the request's own
            // model name belongs to the primary, and so does its reasoning.
            let mut endpoint_request = without_reasoning(request.clone());
            endpoint_request.model = provider.model().to_owned();
            pending.push_back((idx, Arc::clone(provider), endpoint_request));
        }
        let mut first_request = request;
        if first != 0 {
            first_request.model = self.providers[first].model().to_owned();
        }
        Box::pin(EndpointChainStream {
            current: self.providers[first].stream(first_request),
            current_idx: first,
            current_provider: Arc::clone(&self.providers[first]),
            pending,
            started: false,
            usage: Arc::clone(&self.usage),
            cooldowns: Arc::clone(&self.cooldowns),
            cooldown: self.cooldown,
        })
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

struct EndpointChainStream {
    current: ProviderStream,
    current_idx: usize,
    /// The endpoint `current` belongs to, so the cache figures are attributed to the one that
    /// actually answered.
    current_provider: Arc<dyn Provider>,
    /// Held until needed: `Provider::stream` spawns the request eagerly, so building the
    /// fallbacks up front would send every endpoint the same prompt.
    pending: VecDeque<(usize, Arc<dyn Provider>, CompletionRequest)>,
    started: bool,
    usage: UsageSlot,
    cooldowns: Arc<Vec<Mutex<Option<std::time::Instant>>>>,
    cooldown: std::time::Duration,
}

impl Stream for EndpointChainStream {
    type Item = std::result::Result<ProviderEvent, VikramError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.current.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    if !matches!(event, ProviderEvent::Retrying { .. }) {
                        self.started = true;
                    }
                    if matches!(event, ProviderEvent::Finished { .. })
                        && let Some(usage) = self.current_provider.last_usage()
                    {
                        record_usage(&self.usage, usage);
                    }
                    return Poll::Ready(Some(Ok(event)));
                }
                Poll::Ready(Some(Err(err))) => {
                    let transient = matches!(err, VikramError::ProviderTransient(_));
                    if !self.started
                        && transient
                        && let Some(slot) = self.cooldowns.get(self.current_idx)
                        && let Ok(mut until) = slot.lock()
                    {
                        *until = Some(std::time::Instant::now() + self.cooldown);
                    }
                    let Some((idx, provider, request)) = (!self.started && transient)
                        .then(|| self.pending.pop_front())
                        .flatten()
                    else {
                        return Poll::Ready(Some(Err(err)));
                    };
                    self.current = provider.stream(request);
                    self.current_idx = idx;
                    self.current_provider = provider;
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    struct MockProvider {
        model: String,
        events: Vec<std::result::Result<ProviderEvent, VikramError>>,
        seen_model: std::sync::Mutex<Vec<String>>,
        seen_messages: std::sync::Mutex<Vec<Vec<vikram_contracts::Block>>>,
        usage: Option<Usage>,
    }

    impl MockProvider {
        fn new(model: &str, events: Vec<std::result::Result<ProviderEvent, VikramError>>) -> Self {
            Self {
                model: model.to_owned(),
                events,
                seen_model: std::sync::Mutex::new(Vec::new()),
                seen_messages: std::sync::Mutex::new(Vec::new()),
                usage: None,
            }
        }

        /// What this provider claims the endpoint reported for its completion.
        fn with_usage(mut self, usage: Usage) -> Self {
            self.usage = Some(usage);
            self
        }

        /// How many reasoning blocks each request this provider received carried.
        fn reasoning_per_request(&self) -> Vec<usize> {
            self.seen_messages
                .lock()
                .unwrap()
                .iter()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| matches!(block, vikram_contracts::Block::Reasoning { .. }))
                        .count()
                })
                .collect()
        }
    }

    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn context_window(&self) -> Option<u64> {
            None
        }
        fn last_usage(&self) -> Option<Usage> {
            self.usage
        }
        fn stream(&self, request: CompletionRequest) -> ProviderStream {
            if let Ok(mut seen) = self.seen_model.lock() {
                seen.push(request.model.clone());
            }
            if let Ok(mut seen) = self.seen_messages.lock() {
                seen.push(
                    request
                        .messages
                        .iter()
                        .flat_map(|message| message.blocks.iter().cloned())
                        .collect(),
                );
            }
            let events = self.events.clone();
            Box::pin(futures_util::stream::iter(events))
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest::new("primary-model", vec![], vec![])
    }

    fn boom() -> VikramError {
        VikramError::ProviderRejected("endpoint said no".into())
    }

    fn transient() -> VikramError {
        VikramError::ProviderTransient("endpoint is down".into())
    }

    fn reasoning_turn() -> vikram_contracts::Message {
        use vikram_contracts::{Block, Role, Trust};
        vikram_contracts::Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "weighing the options".into(),
                    trust: Trust::Model,
                    signature: None,
                },
                Block::Text {
                    text: "the answer".into(),
                    trust: Trust::Model,
                },
            ],
        }
    }

    #[test]
    fn thinking_capability_is_an_explicit_table_not_a_guess() {
        assert_eq!(
            anthropic_thinking_support("claude-sonnet-4-5"),
            ThinkingSupport::Budget
        );
        assert_eq!(
            anthropic_thinking_support("claude-sonnet-4-5-20250929"),
            ThinkingSupport::Budget,
            "a dated identifier belongs to its family"
        );
        assert_eq!(
            anthropic_thinking_support("anthropic/claude-opus-4-5"),
            ThinkingSupport::Budget,
            "a routed name is judged by its last segment"
        );
        assert_eq!(
            anthropic_thinking_support("claude-sonnet-4-6"),
            ThinkingSupport::Adaptive,
            "4.6 rejects a budget and takes adaptive thinking"
        );
        assert_eq!(
            anthropic_thinking_support("claude-opus-5-5"),
            ThinkingSupport::Adaptive,
            "4.7 and later answer a budget body with a 400"
        );
        assert_eq!(
            anthropic_thinking_support("claude-3-5-sonnet-20241022"),
            ThinkingSupport::None,
            "a model with no thinking must not be asked to think"
        );
        assert_eq!(
            anthropic_thinking_support("claude-2.1"),
            ThinkingSupport::None
        );

        assert!(accepts_reasoning_effort("o3-mini"));
        assert!(accepts_reasoning_effort("openai/gpt-5"));
        assert!(!accepts_reasoning_effort("gpt-4o"));
        assert!(
            !accepts_reasoning_effort("claude-sonnet-4-5"),
            "the Anthropic family takes its own `thinking` shape, not `reasoning_effort`"
        );
    }

    #[test]
    fn a_bare_thinking_switch_means_the_default_budget_and_nothing_means_off() {
        let switched_on = crate::config::Config {
            thinking: true,
            ..Default::default()
        };
        let thinking = ThinkingConfig::from_config(&switched_on);
        assert!(thinking.is_enabled());
        assert_eq!(
            thinking.budget_tokens(),
            ThinkingConfig::DEFAULT_BUDGET_TOKENS
        );
        assert_eq!(thinking.effort(), None);
        assert!(!ThinkingConfig::from_config(&crate::config::Config::default()).is_enabled());
    }

    #[test]
    fn a_reasoning_block_survives_the_journal_payload_round_trip() {
        let message = reasoning_turn();
        let payload = serde_json::json!({"message": message});

        let decoded: vikram_contracts::Message =
            serde_json::from_value(payload["message"].clone()).expect("the journal stores json");

        assert_eq!(
            decoded, message,
            "a session reload reads the message back out of this payload; a thought that does not \
             come back is a thought the transcript lost"
        );
    }

    #[tokio::test]
    async fn a_fallback_model_never_receives_the_primary_models_reasoning() {
        let primary = Arc::new(MockProvider::new("primary-model", vec![Err(transient())]));
        let fallback = Arc::new(MockProvider::new(
            "fallback-model",
            vec![Ok(ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let provider = FallbackProvider::new(primary.clone(), fallback.clone());
        let mut request = request();
        request.messages = vec![reasoning_turn()];
        let _: Vec<_> = provider.stream(request).collect::<Vec<_>>().await;

        assert_eq!(
            primary.reasoning_per_request(),
            vec![1],
            "the model that wrote the thought still reads it back"
        );
        assert_eq!(
            fallback.reasoning_per_request(),
            vec![0],
            "a thinking signature is minted for one model; another endpoint answers it with a 400"
        );
    }

    #[tokio::test]
    async fn a_fallback_endpoint_never_receives_the_primarys_reasoning() {
        let first = Arc::new(MockProvider::new("first-model", vec![Err(transient())]));
        let second = Arc::new(MockProvider::new(
            "second-model",
            vec![Ok(ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let chain = EndpointChainProvider::new(vec![first.clone(), second.clone()]);
        let mut request = request();
        request.messages = vec![reasoning_turn()];
        let _: Vec<_> = chain.stream(request).collect::<Vec<_>>().await;

        assert_eq!(first.reasoning_per_request(), vec![1]);
        assert_eq!(
            second.reasoning_per_request(),
            vec![0],
            "reasoning crosses no endpoint boundary"
        );
    }

    #[tokio::test]
    async fn fallback_takes_over_when_the_primary_fails_before_output() {
        let primary = Arc::new(MockProvider::new("primary-model", vec![Err(boom())]));
        let fallback = Arc::new(MockProvider::new(
            "fallback-model",
            vec![
                Ok(ProviderEvent::TextDelta("hi".into())),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                }),
            ],
        ));
        let provider = FallbackProvider::new(primary.clone(), fallback.clone());
        let events: Vec<ProviderEvent> = provider
            .stream(request())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(provider.model(), "primary-model");
        assert_eq!(
            fallback.seen_model.lock().unwrap().as_slice(),
            &["fallback-model".to_owned()],
            "the fallback request must name the fallback model, not the primary's"
        );
    }

    #[tokio::test]
    async fn fallback_does_not_replay_once_output_started() {
        let primary = Arc::new(MockProvider::new(
            "primary-model",
            vec![Ok(ProviderEvent::TextDelta("partial".into())), Err(boom())],
        ));
        let fallback = Arc::new(MockProvider::new("fallback-model", vec![]));
        let provider = FallbackProvider::new(primary, fallback.clone());
        let mut stream = provider.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::TextDelta(_)))
        ));
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(
            fallback.seen_model.lock().unwrap().is_empty(),
            "a half-written answer must not be replayed under another model"
        );
    }

    #[tokio::test]
    async fn endpoint_chain_falls_back_in_order_on_transient_failures() {
        let first = Arc::new(MockProvider::new("first-model", vec![Err(transient())]));
        let second = Arc::new(MockProvider::new("second-model", vec![Err(transient())]));
        let third = Arc::new(MockProvider::new(
            "third-model",
            vec![
                Ok(ProviderEvent::TextDelta("hi".into())),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: None,
                    output_tokens: None,
                }),
            ],
        ));
        let chain = EndpointChainProvider::new(vec![first.clone(), second.clone(), third.clone()]);
        let events: Vec<ProviderEvent> = chain
            .stream(request())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(chain.model(), "first-model");
        assert_eq!(
            third.seen_model.lock().unwrap().as_slice(),
            &["third-model".to_owned()],
            "the last endpoint answers with its own configured model"
        );
        assert_eq!(second.seen_model.lock().unwrap().len(), 1);
        assert_eq!(first.seen_model.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn endpoint_chain_does_not_fall_back_on_a_rejection() {
        let first = Arc::new(MockProvider::new("first-model", vec![Err(boom())]));
        let second = Arc::new(MockProvider::new(
            "second-model",
            vec![Ok(ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let chain = EndpointChainProvider::new(vec![first, second.clone()]);
        let mut stream = chain.stream(request());
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(
            second.seen_model.lock().unwrap().is_empty(),
            "a refusal is the endpoint's final word; it is not replayed elsewhere"
        );
    }

    #[tokio::test]
    async fn endpoint_chain_skips_a_cooling_endpoint_until_it_expires() {
        let first = Arc::new(MockProvider::new("first-model", vec![Err(transient())]));
        let second = Arc::new(MockProvider::new(
            "second-model",
            vec![Ok(ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let chain = EndpointChainProvider::new(vec![first.clone(), second.clone()])
            .with_cooldown(std::time::Duration::from_millis(40));
        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Finished { .. }))
        ));
        assert_eq!(first.seen_model.lock().unwrap().len(), 1);
        assert_eq!(second.seen_model.lock().unwrap().len(), 1);

        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Finished { .. }))
        ));
        assert_eq!(
            first.seen_model.lock().unwrap().len(),
            1,
            "a cooling endpoint is skipped"
        );
        assert_eq!(second.seen_model.lock().unwrap().len(), 2);

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Finished { .. }))
        ));
        assert_eq!(
            first.seen_model.lock().unwrap().len(),
            2,
            "the endpoint is retried once its cool-down expires"
        );
    }

    #[tokio::test]
    async fn endpoint_chain_does_not_fall_back_once_output_started() {
        let first = Arc::new(MockProvider::new(
            "first-model",
            vec![
                Ok(ProviderEvent::TextDelta("partial".into())),
                Err(transient()),
            ],
        ));
        let second = Arc::new(MockProvider::new("second-model", vec![]));
        let chain = EndpointChainProvider::new(vec![first, second.clone()]);
        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::TextDelta(_)))
        ));
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(second.seen_model.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_retrying_notice_does_not_close_the_fallback_window() {
        let first = Arc::new(MockProvider::new(
            "first-model",
            vec![
                Ok(ProviderEvent::Retrying {
                    attempt: 1,
                    of: 3,
                    wait_ms: 500,
                    status: 503,
                }),
                Err(transient()),
            ],
        ));
        let second = Arc::new(MockProvider::new(
            "second-model",
            vec![Ok(ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let chain = EndpointChainProvider::new(vec![first, second.clone()]);
        let mut stream = chain.stream(request());
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Retrying { .. }))
        ));
        assert!(matches!(
            stream.next().await,
            Some(Ok(ProviderEvent::Finished { .. }))
        ));
        assert_eq!(second.seen_model.lock().unwrap().len(), 1);
    }

    #[test]
    fn endpoint_config_inherits_the_primary_and_overrides_what_is_set() {
        let config = crate::config::Config {
            provider: "anthropic".into(),
            base_url: "https://primary.example.com".into(),
            model: "primary-model".into(),
            api_key_env: "PRIMARY_KEY".into(),
            context_window: Some(100_000),
            ..Default::default()
        };
        let endpoint = crate::config::FallbackEndpoint {
            model: "backup-model".into(),
            api_key_env: "BACKUP_KEY".into(),
            ..Default::default()
        };
        let merged = endpoint_config(&config, &endpoint);
        assert_eq!(merged.provider, "anthropic");
        assert_eq!(merged.base_url, "https://primary.example.com");
        assert_eq!(merged.model, "backup-model");
        assert_eq!(merged.api_key_env, "BACKUP_KEY");
        assert_eq!(merged.context_window, Some(100_000));

        let explicit = crate::config::FallbackEndpoint {
            provider: "openai".into(),
            base_url: "https://relay.example.com".into(),
            model: "relay-model".into(),
            context_window: Some(32_000),
            ..Default::default()
        };
        let merged = endpoint_config(&config, &explicit);
        assert_eq!(merged.provider, "openai");
        assert_eq!(merged.base_url, "https://relay.example.com");
        assert_eq!(merged.model, "relay-model");
        assert_eq!(merged.api_key_env, "PRIMARY_KEY");
        assert_eq!(merged.context_window, Some(32_000));
    }

    #[test]
    fn for_config_skips_fallback_endpoints_without_a_model_or_key() {
        unsafe { std::env::set_var("VIKRAM_PROVIDER_TEST_KEY", "test-key") };
        let config = crate::config::Config {
            model: "primary-model".into(),
            api_key_env: "VIKRAM_PROVIDER_TEST_KEY".into(),
            base_url: "http://127.0.0.1:9".into(),
            fallback_endpoints: vec![
                // No model: skipped rather than guessed at.
                crate::config::FallbackEndpoint::default(),
                // Inherits the primary's key variable, which resolves: this entry is usable
                // and makes the result a two-endpoint chain.
                crate::config::FallbackEndpoint {
                    model: "backup-model".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let provider = for_config(&config)
            .unwrap()
            .expect("a configured model builds");
        assert_eq!(provider.model(), "primary-model");
        let chain = provider
            .as_any()
            .and_then(|any| any.downcast_ref::<EndpointChainProvider>())
            .expect("a usable fallback endpoint makes the result a chain");
        assert_eq!(chain.len(), 2);
        unsafe { std::env::remove_var("VIKRAM_PROVIDER_TEST_KEY") };
    }

    #[test]
    fn for_config_rejects_an_unknown_provider_kind() {
        let config = crate::config::Config {
            provider: "not-a-provider".into(),
            ..Default::default()
        };
        let err = for_config(&config)
            .err()
            .expect("an unknown kind must fail loudly");
        assert!(err.to_string().contains("not-a-provider"));
    }

    #[test]
    fn for_config_returns_none_until_a_model_and_key_exist() {
        let config = crate::config::Config::default();
        assert!(for_config(&config).unwrap().is_none());
    }

    #[test]
    fn for_config_wraps_the_fallback_model_when_one_is_configured() {
        unsafe { std::env::set_var("VIKRAM_PROVIDER_TEST_KEY", "test-key") };
        let config = crate::config::Config {
            model: "primary-model".into(),
            api_key_env: "VIKRAM_PROVIDER_TEST_KEY".into(),
            fallback_model: "fallback-model".into(),
            base_url: "http://127.0.0.1:9".into(),
            ..Default::default()
        };
        let provider = for_config(&config)
            .unwrap()
            .expect("a configured model builds");
        assert_eq!(provider.model(), "primary-model");
        unsafe { std::env::remove_var("VIKRAM_PROVIDER_TEST_KEY") };
    }

    // ---- cache accounting ----------------------------------------------------------------

    /// The same prompt reads as 90% cached on both wires even though they count it differently:
    /// Anthropic's `input_tokens` excludes the cache, OpenAI's `prompt_tokens` contains it.
    #[test]
    fn cache_hit_rate_divides_reads_by_the_whole_prompt_in_either_wire_convention() {
        let anthropic = Usage {
            input_tokens: Some(1_000),
            cache_read_tokens: Some(9_000),
            cache_creation_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(
            anthropic.cache_hit_rate(),
            Some(0.9),
            "reads over reads plus the plain input Anthropic reports separately"
        );

        let openai = Usage {
            input_tokens: Some(10_000),
            cached_prompt_tokens: Some(9_000),
            ..Default::default()
        };
        assert_eq!(
            openai.cache_hit_rate(),
            Some(0.9),
            "cached_tokens is a subset of prompt_tokens, so the cached part is not added twice"
        );
    }

    /// A write is a real prompt the cache did not answer, so a cold first turn reads as a
    /// measured 0% rather than as "unknown" — the difference between "caching is off" and
    /// "caching is on and this prompt was new".
    #[test]
    fn cache_writes_count_as_input_the_cache_did_not_answer() {
        let cold = Usage {
            input_tokens: Some(1_000),
            cache_read_tokens: Some(0),
            cache_creation_tokens: Some(3_000),
            ..Default::default()
        };
        assert_eq!(cold.cache_hit_rate(), Some(0.0));
    }

    #[test]
    fn cache_hit_rate_is_none_when_no_cache_figure_was_reported() {
        let plain = Usage {
            input_tokens: Some(120),
            output_tokens: Some(7),
            ..Default::default()
        };
        assert_eq!(
            plain.cache_hit_rate(),
            None,
            "input without a cache figure is unknown, and 0% would be a fabricated measurement"
        );
        assert_eq!(Usage::default().cache_hit_rate(), None);
    }

    #[test]
    fn cache_hit_rate_is_never_derived_from_a_missing_denominator() {
        let orphan = Usage {
            cache_read_tokens: Some(5_000),
            ..Default::default()
        };
        assert_eq!(
            orphan.cache_hit_rate(),
            None,
            "a cached count with no prompt beside it would become a made-up 100%"
        );
    }

    #[test]
    fn cache_hit_rate_refuses_to_divide_by_an_empty_prompt() {
        let empty = Usage {
            input_tokens: Some(0),
            cache_read_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(empty.cache_hit_rate(), None, "0/0 is unknown, not 100%");

        let fully_cached = Usage {
            input_tokens: Some(0),
            cache_read_tokens: Some(5_000),
            ..Default::default()
        };
        assert_eq!(
            fully_cached.cache_hit_rate(),
            Some(1.0),
            "a prompt served entirely from the cache really is a 100% hit"
        );
    }

    #[test]
    fn the_status_record_keeps_unknown_numbers_null() {
        let usage = Usage {
            input_tokens: Some(900),
            output_tokens: Some(3),
            cache_read_tokens: Some(100),
            ..Default::default()
        };

        let record = usage.status_record();

        assert_eq!(record["input_tokens"], serde_json::json!(900));
        assert_eq!(record["cache_read_tokens"], serde_json::json!(100));
        assert_eq!(record["cache_creation_tokens"], Value::Null);
        assert_eq!(record["cached_prompt_tokens"], Value::Null);
        assert_eq!(record["cache_hit_rate"], serde_json::json!(0.1));
        assert_eq!(
            record["cache_hit_rate"].as_f64(),
            Some(0.1),
            "the journal stores the derived rate, not a number a provider sent"
        );
    }

    #[test]
    fn a_provider_that_reports_no_usage_leaves_the_slot_unknown() {
        let slot = usage_slot();

        record_usage(&slot, Usage::default());

        assert_eq!(
            read_usage(&slot),
            None,
            "a provider with nothing to say must not turn unknown into a zeroed record"
        );
    }

    #[test]
    fn usage_is_recorded_only_when_the_batch_is_the_finish() {
        let slot = usage_slot();
        let reported = Usage {
            input_tokens: Some(10),
            cache_read_tokens: Some(90),
            ..Default::default()
        };

        record_when_finished(&slot, &[ProviderEvent::TextDelta("hi".into())], || {
            Usage::default()
        });
        assert_eq!(
            read_usage(&slot),
            None,
            "a delta is not a completed completion"
        );

        record_when_finished(
            &slot,
            &[ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(10),
                output_tokens: None,
            }],
            || reported,
        );
        assert_eq!(read_usage(&slot), Some(reported));
    }

    #[tokio::test]
    async fn a_fallback_reports_the_usage_of_the_provider_that_answered() {
        let answered = Usage {
            input_tokens: Some(10),
            cache_read_tokens: Some(90),
            ..Default::default()
        };
        let primary = Arc::new(MockProvider::new("primary-model", vec![Err(transient())]));
        let fallback = Arc::new(
            MockProvider::new(
                "fallback-model",
                vec![Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(10),
                    output_tokens: None,
                })],
            )
            .with_usage(answered),
        );
        let provider = FallbackProvider::new(primary.clone(), fallback.clone());
        let _: Vec<_> = provider.stream(request()).collect::<Vec<_>>().await;

        assert_eq!(
            provider.last_usage(),
            Some(answered),
            "the cache figures belong to whoever spent the prompt, not to the primary that failed"
        );
    }

    #[tokio::test]
    async fn an_endpoint_chain_reports_the_usage_of_the_endpoint_that_answered() {
        let answered = Usage {
            input_tokens: Some(4_000),
            cache_read_tokens: Some(1_000),
            ..Default::default()
        };
        let first = Arc::new(MockProvider::new("first-model", vec![Err(transient())]));
        let second = Arc::new(MockProvider::new("second-model", vec![Err(transient())]));
        let third = Arc::new(
            MockProvider::new(
                "third-model",
                vec![Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4_000),
                    output_tokens: None,
                })],
            )
            .with_usage(answered),
        );
        let chain = EndpointChainProvider::new(vec![first, second, third]);
        let _: Vec<_> = chain.stream(request()).collect::<Vec<_>>().await;

        assert_eq!(chain.last_usage(), Some(answered));
    }

    #[tokio::test]
    async fn a_wrapper_reports_no_usage_when_the_endpoint_reported_none() {
        let primary = Arc::new(MockProvider::new(
            "primary-model",
            vec![Ok(ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: None,
            })],
        ));
        let fallback = Arc::new(MockProvider::new("fallback-model", vec![]));
        let provider = FallbackProvider::new(primary, fallback);
        let _: Vec<_> = provider.stream(request()).collect::<Vec<_>>().await;

        assert_eq!(
            provider.last_usage(),
            None,
            "an unreported completion stays unknown through the wrapper"
        );
    }

    async fn serve_once(status: &str, headers: &str, body: &str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let response = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        port
    }

    #[tokio::test]
    async fn endpoint_chain_fails_over_on_429_rate_limit_but_not_401_or_400() {
        let sse_ok = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"backup\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1}}\n\n",
            "data: [DONE]\n\n",
        );

        let port_429 = serve_once(
            "429 Too Many Requests",
            "Content-Type: application/json\r\nRetry-After: 60\r\n",
            r#"{"error":{"message":"slow down"}}"#,
        )
        .await;
        let port_ok = serve_once("200 OK", "Content-Type: text/event-stream\r\n", sse_ok).await;
        let primary_429: Arc<dyn Provider> = Arc::new(crate::openai::OpenAiProvider::new(
            format!("http://127.0.0.1:{port_429}/v1"),
            "primary-m",
            "k",
            None,
        ));
        let backup_ok: Arc<dyn Provider> = Arc::new(crate::openai::OpenAiProvider::new(
            format!("http://127.0.0.1:{port_ok}/v1"),
            "backup-m",
            "k",
            None,
        ));
        let chain = EndpointChainProvider::new(vec![primary_429, backup_ok]);
        let events: Vec<_> = chain.stream(request()).collect::<Vec<_>>().await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(ProviderEvent::TextDelta(t)) if t == "backup")),
            "429 rate limit must fail over to backup endpoint: {events:?}"
        );

        for (status, body) in [
            ("401 Unauthorized", r#"{"error":{"message":"bad key"}}"#),
            (
                "400 Bad Request",
                r#"{"error":{"message":"invalid prompt"}}"#,
            ),
        ] {
            let port_err = serve_once(status, "Content-Type: application/json\r\n", body).await;
            let primary_err: Arc<dyn Provider> = Arc::new(crate::openai::OpenAiProvider::new(
                format!("http://127.0.0.1:{port_err}/v1"),
                "primary-m",
                "k",
                None,
            ));
            let backup_mock = Arc::new(MockProvider::new(
                "backup-m",
                vec![Ok(ProviderEvent::TextDelta("should not run".into()))],
            ));
            let chain = EndpointChainProvider::new(vec![primary_err, backup_mock.clone()]);
            let events: Vec<_> = chain.stream(request()).collect::<Vec<_>>().await;
            assert!(
                matches!(events.last(), Some(Err(VikramError::ProviderRejected(_)))),
                "{status} must fail as ProviderRejected: {events:?}"
            );
            assert!(
                backup_mock.seen_model.lock().unwrap().is_empty(),
                "{status} must not fail over to backup endpoint"
            );
        }
    }
}
