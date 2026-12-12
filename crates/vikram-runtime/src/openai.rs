//! OpenAI-compatible chat completions with SSE streaming.
//!
//! The provider translates only. Provenance survives the translation: model text stays model
//! authored, tool results re-enter as tool messages, and the kernel still gates every call.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use vikram_contracts::{Block, Message, Role, VikramError};

use crate::config::{Config, ThinkingEffort};
use crate::error::Result;
use crate::provider::{
    CompletionRequest, Provider, ProviderEvent, ProviderStream, StopReason, ThinkingConfig, Usage,
    UsageSlot, accepts_reasoning_effort, record_when_finished,
};

pub struct OpenAiProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: String,
    context_window: Option<u64>,
    /// Whether this endpoint may be asked to reason, and at which level.
    thinking: ThinkingConfig,
    /// What the last completed response reported, cached prompt tokens included. Read by the
    /// runtime through [`Provider::last_usage`]; the stream fills it on `Finished`.
    usage: UsageSlot,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The key is deliberately omitted.
        f.debug_struct("OpenAiProvider")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        if config.model.trim().is_empty() {
            return Ok(None);
        }
        // An empty `api_key_env` names no variable: the endpoint is a keyless local server
        // and the provider sends no bearer token. A named-but-unset variable still means
        // "not configured" — the operator has to supply the key.
        let api_key = if config.api_key_env.trim().is_empty() {
            String::new()
        } else {
            let Some(api_key) = config.api_key() else {
                return Ok(None);
            };
            api_key
        };
        Ok(Some(
            Self::new(
                config.base_url.clone(),
                config.model.clone(),
                api_key,
                config.context_window,
            )
            .with_thinking(ThinkingConfig::from_config(config)),
        ))
    }

    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
        context_window: Option<u64>,
    ) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // `.timeout()` bounds the whole request including the body stream. Ten minutes cut off
        // legitimate long answers; the turn's silence watchdog is the real hang guard, so the
        // ceiling only needs to outlast the longest plausible stream.
        let client = match reqwest::Client::builder()
            .use_preconfigured_tls(crate::tls_config())
            .user_agent(format!("vikram/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(1800))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                eprintln!("vikram: http client failed to build ({err}); using a plain client");
                reqwest::Client::new()
            }
        };
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            api_key: api_key.into(),
            context_window,
            thinking: ThinkingConfig::disabled(),
            usage: crate::provider::usage_slot(),
        }
    }

    /// Ask this endpoint to reason, as the operator configured. Kept off `new` so the constructor
    /// every caller and test already uses stays a constructor.
    pub fn with_thinking(mut self, thinking: ThinkingConfig) -> Self {
        self.thinking = thinking;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

/// Where a model listing lives. OpenCode Go's models live one path above its OpenAI-compatible
/// base (`…/inference/go/v1/models`), not under the chat base.
fn models_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if let Some(prefix) = base.strip_suffix("/openai/v1")
        && is_opencode_go(base)
    {
        return format!("{prefix}/v1/models");
    }
    format!("{base}/models")
}

fn is_opencode_go(base_url: &str) -> bool {
    base_url.contains("opencode.ai/inference/go")
}

/// The model identifiers an endpoint offers, from the body of a `GET {base_url}/models` reply.
/// Two shapes are read because the servers speaking this protocol do not agree on the key name:
/// OpenAI-style `{"data": [{"id": …}]}` and llama.cpp/Ollama-style `{"models": [{"name": …}]}`.
/// Anything else yields an empty list, which the caller reports as an unusable reply rather than
/// as an endpoint that offers nothing.
pub fn model_ids(body: &Value) -> Vec<String> {
    let entries = body
        .get("data")
        .or_else(|| body.get("models"))
        .and_then(Value::as_array);
    let Some(entries) = entries else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("id")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The longest server-directed wait a turn will sit through. Beyond this the operator is better off
/// being told to wait than watching a silent clock, so nothing is retried.
pub(crate) const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);

/// How many times one request is put on the wire before the refusal is believed.
pub(crate) const MAX_ATTEMPTS: u32 = 3;

/// Longest single SSE line a provider may stream. The line buffer only drains on `\n`, so a
/// peer that never sends one would grow it without bound; past this the stream is broken, not
/// chatty, and the turn fails instead of eating memory.
pub(crate) const MAX_SSE_LINE_BYTES: usize = 1 << 20;

/// Statuses a model endpoint asks us to try again on, rather than treat as a final refusal. Every
/// 5xx qualifies, because gateways disagree about which of them are permanent (529 overloaded, for
/// one) and a single retry costs less than a wrong failure.
fn retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429) || status.is_server_error()
}

pub(crate) fn classify_http_error(
    status: reqwest::StatusCode,
    body: &str,
    text: String,
) -> VikramError {
    if credit_exhausted(body) {
        return VikramError::ProviderRejected(text);
    }
    if retryable_status(status) {
        VikramError::ProviderTransient(text)
    } else {
        VikramError::ProviderRejected(text)
    }
}

/// Exponential backoff with a ceiling: 0.5s, 1s, 2s, then 4s.
pub(crate) fn backoff(attempt: u32) -> Duration {
    let factor = 2u64.saturating_pow(attempt.saturating_sub(1)).min(8);
    Duration::from_millis(500 * factor)
}

/// `Retry-After` when the server names a delay; capped so a hostile header cannot stall a turn.
/// Both forms of the header are honoured: delta-seconds and an HTTP-date.
pub(crate) fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    let text = value.to_str().ok()?.trim();
    if let Ok(seconds) = text.parse::<u64>() {
        return Some(Duration::from_secs(seconds.min(300)));
    }
    let at = http_date_epoch(text)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(Duration::from_secs(at.saturating_sub(now).min(300)))
}

/// An HTTP-date (IMF-fixdate, RFC 850 or asctime) as seconds since the epoch. `None` when the
/// text is none of the three shapes — a `Retry-After` we cannot read is a header we ignore.
fn http_date_epoch(text: &str) -> Option<u64> {
    // IMF-fixdate and RFC 850 lead with a weekday and a comma; asctime has no comma at all.
    let body = match text.split_once(',') {
        Some((_, rest)) => rest.trim(),
        None => text,
    };
    let tokens: Vec<&str> = body.split_whitespace().collect();
    let (day, month, year, time): (&str, &str, i64, &str) = match tokens.as_slice() {
        // "06 Nov 1994 08:49:37 GMT": five fields, the zone last.
        [day, month, year, time, zone] if zone.eq_ignore_ascii_case("gmt") => {
            (*day, *month, year.parse::<i64>().ok()?, *time)
        }
        // "Sunday, 06-Nov-94 08:49:37 GMT" arrives as "06-Nov-94 08:49:37 GMT". A two-digit
        // year reads as 2000s below 70, matching every real deployment.
        [date, time, ..] if date.contains('-') => {
            let parts: Vec<&str> = date.split('-').collect();
            if parts.len() != 3 {
                return None;
            }
            let y = parts[2].parse::<u64>().ok()?;
            let year = if parts[2].len() <= 2 {
                if y < 70 { 2000 + y } else { 1900 + y }
            } else {
                y
            } as i64;
            (parts[0], parts[1], year, *time)
        }
        // asctime: "Sun Nov  6 08:49:37 1994" — weekday first, bare year last, no zone.
        [weekday, month, day, time, year] if weekday.chars().all(|c| c.is_ascii_alphabetic()) => {
            (*day, *month, year.parse::<i64>().ok()?, *time)
        }
        _ => return None,
    };
    let (hour, minute, second) = parse_hms(time)?;
    let days = days_from_civil(year, month_number(month)?, day.parse::<u64>().ok()?);
    let epoch = days * 86_400 + (hour * 3_600 + minute * 60 + second) as i64;
    u64::try_from(epoch).ok()
}

fn parse_hms(time: &str) -> Option<(u64, u64, u64)> {
    let mut parts = time.split(':');
    let hour = parts.next()?.parse::<u64>().ok()?;
    let minute = parts.next()?.parse::<u64>().ok()?;
    let second = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second))
}

fn month_number(name: &str) -> Option<u64> {
    let lowered = name.to_ascii_lowercase();
    let prefix = lowered.get(..3)?;
    match prefix {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u64, day: u64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp as i64 + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The reset time a rate-limit window carries, in either place providers put it: the
/// `x-ratelimit-reset` header (epoch seconds) or the same key inside the JSON body's metadata.
///
/// OpenRouter, for one, sends only the body form — so a decision that read headers alone would see
/// "no wait named" and retry inside a window that is closed for hours.
fn rate_limit_reset(header: Option<&str>, body: &str) -> Option<u64> {
    if let Some(seconds) = header.and_then(|value| value.trim().parse::<u64>().ok()) {
        return Some(seconds);
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    let headers = parsed
        .get("error")?
        .get("metadata")?
        .get("headers")?
        .as_object()?;
    for (key, value) in headers {
        if !key.eq_ignore_ascii_case("x-ratelimit-reset") {
            continue;
        }
        if let Some(text) = value.as_str() {
            return text.trim().parse::<u64>().ok();
        }
        return value.as_u64();
    }
    None
}

/// A quota that is spent for a *window* rather than for a moment. Retrying inside one is a lie: the
/// cap is counted per day (OpenRouter: 50 free requests), so a few seconds of backoff changes
/// nothing and the operator waits for an answer that cannot come.
fn quota_window_exhausted(body: &str) -> bool {
    let body = body.to_lowercase();
    body.contains("free-models-per-day")
        || body.contains("per-day")
        || (body.contains("x-ratelimit-remaining") && body.contains("\"0\""))
}

/// Whether a 400 is the endpoint refusing one of the optional fields we send —
/// `stream_options`/`include_usage`, `prompt_cache_key` or `parallel_tool_calls`. Strict proxies
/// and newer models reject an unknown field by name; usage reporting, cache routing and asking
/// for parallel calls are niceties, so one resend without the named field fixes the request where
/// a resend of the same body would fail identically. Returns the body key to strip.
fn rejected_optional_field(status: reqwest::StatusCode, body: &str) -> Option<&'static str> {
    if !matches!(status.as_u16(), 400 | 422) {
        return None;
    }
    let body = body.to_lowercase();
    let refuses = body.contains("unrecognized")
        || body.contains("unsupported")
        || body.contains("unknown")
        || body.contains("not supported")
        || body.contains("invalid");
    if !refuses {
        return None;
    }
    if body.contains("stream_options") || body.contains("include_usage") {
        return Some("stream_options");
    }
    if body.contains("prompt_cache_key") || body.contains("cache_key") {
        return Some("prompt_cache_key");
    }
    if body.contains("parallel_tool_calls") {
        return Some("parallel_tool_calls");
    }
    None
}

/// What a refusal deserves: another attempt after a wait, or an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    /// Try once more after this delay.
    After(Duration),
    /// Do not try again; the refusal is already in words.
    Never,
}

/// How long until the window the provider named reopens, if it said.
fn until_reset(reset_epoch_secs: Option<u64>) -> Option<Duration> {
    let reset = reset_epoch_secs?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(Duration::from_secs(reset.saturating_sub(now)))
}

/// Spread retries so parallel turns do not hammer a rate-limited endpoint in lockstep. `backoff`
/// stays a pure function; the wobble is applied where the sleep happens.
pub(crate) fn jittered(delay: Duration) -> Duration {
    let millis = delay.as_millis() as u64;
    let spread = (millis / 5).max(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    let offset = (nanos % (spread * 2 + 1)) as i64 - spread as i64;
    Duration::from_millis((millis as i64 + offset).max(1) as u64)
}

/// Retry, or stop. This is the whole policy in one place so the answer to "why did it try three
/// times" is readable instead of spread through the loop.
pub(crate) fn retry_decision(
    status: reqwest::StatusCode,
    body: &str,
    wait: Option<Duration>,
    attempt: u32,
) -> Retry {
    let max_attempts = MAX_ATTEMPTS;
    if attempt >= max_attempts {
        return Retry::Never;
    }
    if status.as_u16() == 402 || credit_exhausted(body) || quota_window_exhausted(body) {
        return Retry::Never;
    }
    // A bare 422 says "unprocessable" and nothing else. NIM's gateway emits one when a leg behind
    // it refuses a request the model never parsed, and the same turn often succeeds a moment
    // later. One retry is cheap; a 422 that carries a body is a refusal of the request itself, so
    // repeating it would only fail again.
    if status.as_u16() == 422 {
        return if body.trim().is_empty() && attempt < 2 {
            Retry::After(wait.unwrap_or_else(|| backoff(attempt)))
        } else {
            Retry::Never
        };
    }
    if !retryable_status(status) {
        return Retry::Never;
    }
    let delay = wait.unwrap_or_else(|| backoff(attempt));
    // A wait the server asks for that is longer than this turn may sit through is a refusal with a
    // time on it, not a retry.
    if delay > MAX_RETRY_WAIT {
        return Retry::Never;
    }
    Retry::After(jittered(delay))
}

/// Bodies that mean "this account cannot pay for a request", whatever status carries them. OpenAI
/// answers 429 with `insufficient_quota`, others answer 402 or 403.
pub(crate) fn credit_exhausted(body: &str) -> bool {
    let body = body.to_lowercase();
    [
        "insufficient_quota",
        "insufficient quota",
        "quota exceeded",
        "exceeded your current quota",
        "credit balance",
        "out of credit",
        "no credit",
        "billing",
        "payment required",
    ]
    .iter()
    .any(|needle| body.contains(needle))
}

/// Put a refused request into words the operator can act on. The raw provider body is kept, because
/// it is often the only place the request id and the exact reason appear, but it never leads.
fn explain_rejection(status: reqwest::StatusCode, body: &str, endpoint: &str) -> String {
    let detail = match truncate(body, 240) {
        text if text.trim().is_empty() => "(the provider sent no body)".to_owned(),
        text => text,
    };
    if status.as_u16() == 402 || credit_exhausted(body) {
        return format!(
            "the account has no credit left for {endpoint} ({status}). Top up, or switch with \
             `vikram config set model <name>` (and `--base-url` for another provider). \
             Provider said: {detail}"
        );
    }
    match status.as_u16() {
        401 | 403 => format!(
            "credentials refused ({status}) by {endpoint}. Check the key named by `api_key_env` \
             in `vikram config show`. Provider said: {detail}"
        ),
        404 => format!(
            "no endpoint or model at ({status}) {endpoint}. Check `model` and `base_url`. \
             Provider said: {detail}"
        ),
        422 => format!(
            "the provider could not process the request ({status}) at {endpoint}; it either \
             refused a field or its gateway dropped the request before the model saw it. One \
             retry was made. Provider said: {detail}"
        ),
        429 => format!(
            "rate limited ({status}) by {endpoint} after retries. Wait for the window to reset, \
             or switch model. Provider said: {detail}"
        ),
        500..=599 => format!(
            "provider unavailable ({status}) at {endpoint} after retries; this is their side, not \
             the request. Retry in a moment. Provider said: {detail}"
        ),
        _ => format!("{status} from {endpoint}. Provider said: {detail}"),
    }
}

/// `explain_rejection` plus the one fact a spent quota carries: when it comes back. Without it the
/// operator reads "wait for the window to reset" and has no idea whether that is a minute or a day.
fn explain_rejection_with(
    status: reqwest::StatusCode,
    body: &str,
    endpoint: &str,
    reset_epoch_secs: Option<u64>,
) -> String {
    let base = explain_rejection(status, body, endpoint);
    let spent = quota_window_exhausted(body) || credit_exhausted(body);
    if status.as_u16() != 429 || !spent {
        return base;
    }
    match until_reset(reset_epoch_secs) {
        Some(left) if !left.is_zero() => {
            format!("{base} The window reopens in {}.", human_gap(left))
        }
        _ => base,
    }
}

/// A gap in words, the way an operator says it: `3h 12m`, `48s`. No date formatting, so the answer
/// needs no clock arithmetic the reader has to redo.
pub(crate) fn human_gap(gap: Duration) -> String {
    let secs = gap.as_secs();
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// The same for a failure that never reached a status line: the transport broke.
/// The error and everything that caused it, as text. `reqwest`'s own `Display` stops at "error
/// sending request", while the reason (a DNS lookup failure, a refused connect) lives in the chain.
fn error_chain(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

pub(crate) fn explain_transport(err: &reqwest::Error, endpoint: &str, attempts: u32) -> String {
    let text = error_chain(err).to_lowercase();
    if text.contains("dns") || text.contains("lookup address") {
        format!(
            "cannot resolve the host for {endpoint} after {attempts} attempts: DNS is not \
             answering, which is what a dropped network looks like."
        )
    } else if err.is_timeout() {
        format!("{endpoint} did not answer before the timeout, after {attempts} attempts")
    } else if err.is_connect() {
        format!(
            "cannot reach {endpoint}: the connection failed after {attempts} attempts. \
             The network or DNS is down, or the endpoint is wrong."
        )
    } else {
        format!("{endpoint} failed after {attempts} attempts: {err}")
    }
}

/// A transport error worth another attempt. A refusal by DNS or TLS will say the same thing every
/// time, and retrying it only makes the operator wait longer for the same message.
pub(crate) fn retryable_transport(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request()
}

/// Ask the configured endpoint what it serves. Kept separate from the provider object because the
/// listing is a property of the *server*, not of the model currently chosen.
pub async fn list_models(
    base_url: &str,
    api_key: &str,
) -> std::result::Result<Vec<String>, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(crate::tls_config())
        .user_agent(format!("vikram/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|err| err.to_string())?;
    let url = models_url(base_url);
    let mut request = client.get(&url);
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let reply = request
        .send()
        .await
        .map_err(|err| format!("could not reach {url}: {err}"))?;
    let status = reply.status();
    let body: Value = reply
        .json()
        .await
        .map_err(|err| format!("{status} from {url}, and the body was not json: {err}"))?;
    if !status.is_success() {
        return Err(format!("{status} from {url}"));
    }
    let ids = model_ids(&body);
    if ids.is_empty() {
        return Err(format!("{url} returned no model list we can read"));
    }
    Ok(ids)
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        "openai-compat"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    fn last_usage(&self) -> Option<Usage> {
        crate::provider::read_usage(&self.usage)
    }

    fn stream(&self, request: CompletionRequest) -> ProviderStream {
        let (tx, rx) =
            tokio::sync::mpsc::channel::<std::result::Result<ProviderEvent, VikramError>>(64);
        let client = self.client.clone();
        let endpoint = self.endpoint();
        let api_key = self.api_key.clone();
        // OpenCode Go routes by conversation: it refuses clients that do not identify the
        // session. `cache_key` is the stable per-session key the turn already supplies.
        let go_session = is_opencode_go(&self.base_url)
            .then(|| request.cache_key.clone())
            .flatten()
            .or_else(|| {
                is_opencode_go(&self.base_url).then(|| format!("vikram-{}", std::process::id()))
            });
        let mut body = build_request_body(&request, self.thinking);
        let mut stripped_fields: std::collections::BTreeSet<&'static str> =
            std::collections::BTreeSet::new();
        let usage = std::sync::Arc::clone(&self.usage);

        tokio::spawn(async move {
            let mut attempt = 0u32;
            let response = loop {
                attempt += 1;
                let mut outgoing = client.post(&endpoint).json(&body);
                if let Some(session) = go_session.as_deref() {
                    outgoing = outgoing.header("x-opencode-session", session);
                }
                if !api_key.is_empty() {
                    outgoing = outgoing.bearer_auth(&api_key);
                }
                match outgoing.send().await {
                    Ok(response) => {
                        let status = response.status();
                        if status.is_success() {
                            break response;
                        }
                        // The body decides between "wait and retry" and "this account cannot pay":
                        // OpenAI folds quota exhaustion into 429, so the status alone lies.
                        let wait = retry_after(&response);
                        let reset = rate_limit_reset(
                            response
                                .headers()
                                .get("x-ratelimit-reset")
                                .and_then(|value| value.to_str().ok()),
                            "",
                        );
                        let reply = response.text().await.unwrap_or_default();
                        let reset = reset.or_else(|| rate_limit_reset(None, &reply));
                        if let Some(field) = rejected_optional_field(status, &reply)
                            && stripped_fields.insert(field)
                            && let Some(object) = body.as_object_mut()
                        {
                            object.remove(field);
                            continue;
                        }
                        match retry_decision(status, &reply, wait, attempt) {
                            Retry::After(delay) => {
                                // The wait is the provider's, not the model's, and an interface that
                                // does not say so shows a frozen clock and an empty pane.
                                let _ = tx
                                    .send(Ok(ProviderEvent::Retrying {
                                        attempt,
                                        of: MAX_ATTEMPTS,
                                        wait_ms: delay.as_millis() as u64,
                                        status: status.as_u16(),
                                    }))
                                    .await;
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            Retry::Never => {
                                let mut text =
                                    explain_rejection_with(status, &reply, &endpoint, reset);
                                // A server-directed wait past the cap is a refusal with a time on
                                // it; the operator deserves to know how long it asked for.
                                if let Some(wait) = wait.filter(|wait| *wait > MAX_RETRY_WAIT) {
                                    text.push_str(&format!(
                                        " The endpoint asked for a wait of at least {}.",
                                        human_gap(wait)
                                    ));
                                }
                                let _ = tx
                                    .send(Err(classify_http_error(status, &reply, text)))
                                    .await;
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        // A connection that failed before any bytes were sent is safe to retry:
                        // the request never reached the model, so it cannot run twice.
                        if attempt < MAX_ATTEMPTS && retryable_transport(&err) {
                            let delay = jittered(backoff(attempt));
                            let _ = tx
                                .send(Ok(ProviderEvent::Retrying {
                                    attempt,
                                    of: MAX_ATTEMPTS,
                                    wait_ms: delay.as_millis() as u64,
                                    status: 0,
                                }))
                                .await;
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        let text = explain_transport(&err, &endpoint, attempt);
                        let _ = tx.send(Err(VikramError::ProviderTransient(text))).await;
                        return;
                    }
                }
            };

            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            let mut utf8_tail: Vec<u8> = Vec::new();
            let mut pending = stream_state();
            let mut finished = false;

            use futures_util::StreamExt;
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        let _ = tx
                            .send(Err(VikramError::ProviderTransient(format!(
                                "stream interrupted: {err}"
                            ))))
                            .await;
                        return;
                    }
                };
                utf8_tail.extend_from_slice(&chunk);
                // Decode only complete UTF-8: a multi-byte char split across chunks must not
                // become U+FFFD. Incomplete trailing bytes wait for the next chunk.
                match std::str::from_utf8(&utf8_tail) {
                    Ok(text) => {
                        buffer.push_str(text);
                        utf8_tail.clear();
                    }
                    Err(err) if err.error_len().is_none() => {
                        let valid = err.valid_up_to();
                        buffer.push_str(std::str::from_utf8(&utf8_tail[..valid]).unwrap_or(""));
                        utf8_tail.drain(..valid);
                    }
                    Err(_) => {
                        buffer.push_str(&String::from_utf8_lossy(&utf8_tail));
                        utf8_tail.clear();
                    }
                }

                if buffer.len() > MAX_SSE_LINE_BYTES {
                    let _ = tx
                        .send(Err(VikramError::ProviderTransient(format!(
                            "stream line exceeded {MAX_SSE_LINE_BYTES} bytes without a newline"
                        ))))
                        .await;
                    return;
                }
                while let Some(index) = buffer.find('\n') {
                    let line = buffer[..index].trim_end_matches('\r').to_owned();
                    buffer.drain(..=index);
                    if let Some(events) = parse_sse_line(&line, &mut pending) {
                        if let Some(text) = pending.error.take() {
                            let _ = tx.send(Err(VikramError::ProviderRejected(text))).await;
                            return;
                        }
                        record_when_finished(&usage, &events, || pending.usage());
                        if !deliver_events(&tx, events, &mut finished).await {
                            return;
                        }
                    }
                }
            }

            // The last `data:` frame can arrive without its trailing newline; the line loop only
            // fires on '\n', so whatever remains is parsed once here before the stream is flushed.
            if !utf8_tail.is_empty() {
                buffer.push_str(&String::from_utf8_lossy(&utf8_tail));
                utf8_tail.clear();
            }
            if !buffer.trim().is_empty() {
                let line = buffer.trim_end().to_owned();
                buffer.clear();
                if let Some(events) = parse_sse_line(&line, &mut pending) {
                    if let Some(text) = pending.error.take() {
                        let _ = tx.send(Err(VikramError::ProviderRejected(text))).await;
                        return;
                    }
                    record_when_finished(&usage, &events, || pending.usage());
                    if !deliver_events(&tx, events, &mut finished).await {
                        return;
                    }
                }
            }

            if !finished {
                let events = finish_pending(&mut pending);
                record_when_finished(&usage, &events, || pending.usage());
                let mut sent_finish = false;
                for event in events {
                    if matches!(event, ProviderEvent::Finished { .. }) {
                        sent_finish = true;
                    }
                    if tx.send(Ok(event)).await.is_err() {
                        return;
                    }
                }
                if !sent_finish {
                    let _ = tx
                        .send(Ok(ProviderEvent::Finished {
                            input_tokens: None,
                            output_tokens: None,
                            stop_reason: pending.stop_reason.clone(),
                        }))
                        .await;
                }
            }
        });

        Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

/// OpenAI-compatible endpoints restrict function names to `[a-zA-Z0-9_-]`, while VIKRAM registers
/// dotted names — and MCP tools are not guaranteed ASCII at all. Underscore, dash and dot each
/// get a two-character code, and every other illegal character is escaped as `-x<hex>_`, so the
/// mapping is reversible and two different tools can never arrive at the same wire name. A lone
/// `-` never appears in the output except inside these codes, which is what makes `-x` unambiguous.
pub fn wire_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '_' => out.push_str("__"),
            '-' => out.push_str("--"),
            '.' => out.push_str("-_"),
            other if is_endpoint_legal(other) => out.push(other),
            other => {
                out.push_str("-x");
                out.push_str(&format!("{:x}_", other as u32));
            }
        }
    }
    out
}

fn is_endpoint_legal(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')
}

/// The inverse of [`wire_name`]. Characters the encoder never emits pass through untouched, so a
/// provider that echoes a plain dotted name still resolves.
pub fn from_wire_name(wire: &str) -> String {
    let chars: Vec<char> = wire.chars().collect();
    let mut out = String::with_capacity(wire.len());
    let mut i = 0;
    while i < chars.len() {
        let next = chars.get(i + 1).copied();
        match (chars[i], next) {
            ('_', Some('_')) => {
                out.push('_');
                i += 2;
            }
            ('-', Some('-')) => {
                out.push('-');
                i += 2;
            }
            ('-', Some('_')) => {
                out.push('.');
                i += 2;
            }
            ('-', Some('x')) => {
                // `-x<hex>_` is the escape [`wire_name`] emits for a character the endpoint
                // cannot carry. The `_` terminator is required: hex letters are legal name
                // characters, so the escape is only unambiguous with it.
                let mut j = i + 2;
                let mut value: u32 = 0;
                let mut digits = 0usize;
                while j < chars.len() {
                    let Some(digit) = chars[j].to_digit(16) else {
                        break;
                    };
                    value = value.saturating_mul(16).saturating_add(digit);
                    digits += 1;
                    j += 1;
                }
                let decoded = (digits > 0 && chars.get(j) == Some(&'_'))
                    .then(|| char::from_u32(value))
                    .flatten();
                match decoded {
                    Some(ch) => {
                        out.push(ch);
                        i = j + 1;
                    }
                    None => {
                        out.push('-');
                        i += 1;
                    }
                }
            }
            _ => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
    out
}

/// Models that retired `max_tokens` for `max_completion_tokens`: the reasoning family and the
/// gpt-5 line. They — and strict proxies in front of them — answer a `max_tokens` body with a
/// hard 400, while older chat models and local servers still expect `max_tokens`.
fn prefers_completion_tokens(model: &str) -> bool {
    // A routed name like `openai/o3` is judged by its last segment.
    let name = model.rsplit('/').next().unwrap_or(model).to_lowercase();
    ["o1", "o3", "o4", "gpt-5"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// The `reasoning_effort` a request may carry, or `None` when it must carry none: the operator
/// switched thinking off, or the model has no reasoning level to set. A model outside the table
/// gets no field rather than one the endpoint would reject or ignore. An enabled setting with no
/// level chosen sends `medium` — the middle of the documented range — rather than the maximum.
fn reasoning_effort(thinking: ThinkingConfig, model: &str) -> Option<&'static str> {
    if !thinking.is_enabled() || !accepts_reasoning_effort(model) {
        return None;
    }
    Some(thinking.effort().unwrap_or(ThinkingEffort::Medium).as_str())
}

fn build_request_body(request: &CompletionRequest, thinking: ThinkingConfig) -> Value {
    // A routed session level overrides the operator's global choice for this request only.
    let thinking = request
        .effort
        .as_deref()
        .and_then(ThinkingEffort::parse)
        .map_or(thinking, |effort| thinking.with_effort(effort));
    let mut body = json!({
        "model": request.model,
        "messages": map_messages(&request.messages),
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if let Some(max) = request.max_output_tokens {
        if prefers_completion_tokens(&request.model) {
            body["max_completion_tokens"] = json!(max);
        } else {
            body["max_tokens"] = json!(max);
        }
    }
    if let Some(effort) = reasoning_effort(thinking, &request.model) {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(key) = &request.cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": wire_name(&tool.name),
                        "description": tool.description,
                        "parameters": tool.schema,
                    }
                })
            })
            .collect();
        body["tools"] = json!(tools);
        // `CompletionRequest` carries no `tool_choice`, so no request ever forces a single
        // specific function; asking for parallel calls is always safe to add here. An endpoint
        // that rejects the field is handled by the one-time strip in `rejected_optional_field`.
        body["parallel_tool_calls"] = json!(true);
    }
    body
}

pub fn map_messages(messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();
        let mut images: Vec<&vikram_contracts::ImageSource> = Vec::new();

        for block in &message.blocks {
            match block {
                Block::Text { text: body, .. } => text.push_str(body),
                // Reasoning is model-authored scratchpad; do not re-send as instruction text.
                Block::Reasoning { .. } => {}
                Block::Image { source, .. } => images.push(source),
                Block::ToolCall { call } => tool_calls.push(json!({
                    "id": call.id.as_str(),
                    "type": "function",
                    "function": {
                        "name": wire_name(&call.name),
                        "arguments": call.arguments.to_string(),
                    }
                })),
                Block::ToolResult {
                    call, content, ok, ..
                } => tool_results.push(json!({
                    "role": "tool",
                    "tool_call_id": call.as_str(),
                    // Chat-completions has no error flag: the first line carries it so the model
                    // cannot read a failure as ordinary output.
                    "content": if *ok {
                        content.clone()
                    } else {
                        format!("ERROR: {content}")
                    },
                })),
            }
        }

        // A tool result is only ever a `Role::Tool` message (`Message::tool_result` is the sole
        // constructor the kernel uses). Anywhere else it would emit an orphan `role:"tool"`
        // entry the endpoint answers with a 400.
        debug_assert!(
            message.role == Role::Tool || tool_results.is_empty(),
            "a tool result block outside a Role::Tool message orphans it on the wire"
        );
        match message.role {
            Role::Tool => out.extend(tool_results),
            Role::System | Role::User => {
                if message.role == Role::User && !images.is_empty() {
                    // Vision requests carry the OpenAI content-parts array; a plain string is
                    // still the right shape for text-only turns (and for every other role).
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                    for image in images {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {"url": image.wire_url()},
                        }));
                    }
                    out.push(json!({"role": "user", "content": parts}));
                } else {
                    out.push(json!({"role": role_name(message.role), "content": text}));
                }
                out.extend(tool_results);
            }
            Role::Assistant => {
                let mut value = json!({"role": "assistant"});
                if tool_calls.is_empty() {
                    value["content"] = json!(text);
                } else {
                    value["content"] = if text.is_empty() {
                        Value::Null
                    } else {
                        json!(text)
                    };
                    value["tool_calls"] = json!(tool_calls);
                }
                out.push(value);
                out.extend(tool_results);
            }
        }
    }
    out
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

#[derive(Debug, Default, Clone)]
struct ToolAccumulator {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// What the stream has accumulated so far. A usage chunk can arrive before `[DONE]`, so the
/// terminal `Finished` event waits for any tool call still being assembled: a consumer that stops
/// reading at `Finished` must never miss a call.
#[derive(Debug, Default)]
struct StreamState {
    calls: BTreeMap<usize, ToolAccumulator>,
    finish: Option<Usage>,
    /// The most recent full report, kept beside `finish` because `finish` is consumed the moment
    /// the terminal event is emitted while the cache figures still have to reach the provider's
    /// slot. `Usage::default()` until a usage block arrives, so an endpoint that reports nothing
    /// records nothing.
    reported: Usage,
    /// An error the provider reported *inside* a 200 response. OpenAI-compatible endpoints do this
    /// once the headers are out: the failure is in the body, and ignoring it turns a broken request
    /// into an empty answer.
    error: Option<String>,
    /// `finish_reason` from the final choice, parsed into the typed [`StopReason`] the moment
    /// it arrives. `MaxTokens` (`length`) means the answer was cut off at the output-token
    /// limit and must not read as a clean finish; the marker note below is generated from this
    /// enum for the model/operator, and `Finished` carries it for the turn's verdict.
    stop_reason: Option<StopReason>,
    /// Set once the truncation note has been emitted, so `[DONE]` and end-of-stream cannot repeat it.
    truncation_noted: bool,
}

impl StreamState {
    /// Everything the stream knows about this completion's cost, in the provider-neutral shape
    /// the runtime journals.
    fn usage(&self) -> Usage {
        self.reported
    }
}

fn stream_state() -> StreamState {
    StreamState::default()
}

/// Read a provider's own error object into one sentence, keeping the code when it names one.
fn summarize_stream_error(error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let code = error
        .get("code")
        .or_else(|| error.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match (message.is_empty(), code.is_empty()) {
        (false, true) => format!("the provider reported an error mid-stream: {message}"),
        (false, false) => {
            format!("the provider reported an error mid-stream ({code}): {message}")
        }
        _ => format!(
            "the provider reported an error mid-stream: {}",
            truncate(&error.to_string(), 240)
        ),
    }
}

/// Parse one SSE line into zero or more provider events.
fn parse_sse_line(line: &str, state: &mut StreamState) -> Option<Vec<ProviderEvent>> {
    let data = line.strip_prefix("data:")?;
    let data = data.trim();
    if data.is_empty() {
        return None;
    }
    if data == "[DONE]" {
        return Some(finish_pending(state));
    }
    let value: Value = serde_json::from_str(data).ok()?;

    // A frame can carry a failure instead of a delta. Read it before anything else, or the stream
    // ends with a synthetic finish and the turn reports success with no words in it.
    if let Some(error) = value.get("error").filter(|v| !v.is_null()) {
        state.error = Some(summarize_stream_error(error));
        return Some(Vec::new());
    }
    let choices = value.get("choices").and_then(Value::as_array);
    let first_choice = choices.and_then(|choices| choices.first());
    let choices_empty = choices.is_none_or(Vec::is_empty);

    let finish_reason = first_choice
        .and_then(|choice| choice.get("finish_reason"))
        .and_then(Value::as_str);
    if finish_reason == Some("error") {
        state.error = Some(
            "the provider ended the stream with finish_reason `error` and no message".to_owned(),
        );
        return Some(Vec::new());
    }
    if let Some(reason) = finish_reason {
        state.stop_reason = Some(StopReason::from_openai_finish_reason(reason));
    }

    let mut reported_usage: Option<Usage> = None;
    if let Some(usage) = value.get("usage").filter(|v| !v.is_null()) {
        let reported = Usage {
            input_tokens: usage.get("prompt_tokens").and_then(Value::as_u64),
            output_tokens: usage.get("completion_tokens").and_then(Value::as_u64),
            // Absent on every endpoint that does not do implicit caching, and then it stays
            // `None`: a missing `cached_tokens` is not a report of zero cached tokens.
            cached_prompt_tokens: usage
                .get("prompt_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
                .and_then(Value::as_u64),
            // The chat-completions wire has one cached number and no cache writes.
            cache_read_tokens: None,
            cache_creation_tokens: None,
        };
        if reported.is_reported() {
            state.reported = reported;
            state.finish = Some(reported);
            reported_usage = Some(reported);
        }
    }

    let mut events = Vec::new();
    if let Some(delta) = first_choice.and_then(|choice| choice.get("delta")) {
        // Reasoning/thinking deltas (provider-dependent field names).
        for field in ["reasoning_content", "reasoning", "thinking"] {
            if let Some(thought) = delta.get(field).and_then(Value::as_str)
                && !thought.is_empty()
            {
                events.push(ProviderEvent::ThinkingDelta(thought.to_owned()));
            }
        }
        if let Some(content) = delta.get("content").and_then(Value::as_str)
            && !content.is_empty()
        {
            events.push(ProviderEvent::TextDelta(content.to_owned()));
        }

        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (fallback_index, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize)
                    .unwrap_or(fallback_index);
                let entry = state.calls.entry(index).or_default();
                if let Some(id) = call.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    entry.id = Some(id.to_owned());
                }
                if let Some(function) = call.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        entry.name = Some(from_wire_name(name));
                    }
                    if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(arguments);
                    }
                }
            }
        }
    }

    if let Some(reported) = reported_usage
        && (choices_empty || finish_reason.is_some())
        && state.calls.is_empty()
    {
        state.finish = None;
        if let Some(note) = truncation_note(state) {
            events.push(note);
        }
        events.push(ProviderEvent::Finished {
            input_tokens: reported.input_tokens,
            output_tokens: reported.output_tokens,
            stop_reason: state.stop_reason.clone(),
        });
    }

    if events.is_empty() {
        None
    } else {
        Some(events)
    }
}

/// The note a non-clean finish earns, once. Emitted before `Finished` wherever the finish is
/// assembled — the same surfacing the Anthropic provider gives `stop_reason: max_tokens`.
/// Generated from the typed [`StopReason`] (the wording, wire value included, is unchanged);
/// the turn's verdict comes from the enum on `Finished`, and this note is only its fallback
/// channel for providers that set no typed reason. `MaxTokens` means the answer was cut off;
/// `ContentFilter` means the provider withheld it, which would otherwise look like a short,
/// complete answer.
fn truncation_note(state: &mut StreamState) -> Option<ProviderEvent> {
    if state.truncation_noted {
        return None;
    }
    let note = match state.stop_reason {
        Some(StopReason::MaxTokens) => format!(
            "\n{} the model reached its output-token limit (`length`)]",
            crate::turn::TRUNCATION_MARKER
        ),
        Some(StopReason::ContentFilter) => format!(
            "\n{} the provider's content filter stopped it (`content_filter`)]",
            crate::turn::WITHHELD_MARKER
        ),
        _ => return None,
    };
    state.truncation_noted = true;
    Some(ProviderEvent::TextDelta(note))
}

/// What the model reads when its own call could not be read: the tool it asked for, the parser's
/// reason, and the one thing that fixes it. Shared with the Anthropic provider so a malformed call
/// is described the same way whichever wire carried it.
pub(crate) fn unparsable_arguments(name: &str, error: &serde_json::Error) -> String {
    format!(
        "the call to `{name}` was not executed: its arguments were not valid JSON ({error}). \
         Re-issue the call with valid JSON arguments."
    )
}

/// The rejection wording for arguments that parsed as JSON but are not an object: tool arguments
/// are a JSON object on every wire this runtime speaks, so an array, string or number can never
/// be run as a call however valid the JSON itself was.
pub(crate) fn non_object_arguments(name: &str, value: &Value) -> String {
    let kind = match value {
        Value::Array(_) => "a JSON array",
        Value::String(_) => "a JSON string",
        Value::Number(_) => "a JSON number",
        Value::Bool(_) => "a JSON boolean",
        Value::Null => "null",
        Value::Object(_) => "a JSON object",
    };
    format!(
        "the call to `{name}` was not executed: its arguments must be a JSON object, not \
         {kind} ({}). Re-issue the call with arguments as a JSON object.",
        truncate(&value.to_string(), 240)
    )
}

/// An accumulated argument string as a runnable call's arguments, or the rejection text the
/// model reads when it cannot be one. An empty or whitespace-only accumulation is a no-argument
/// call — compat servers emit `""` for those — while malformed JSON and non-object JSON are
/// both rejected, each saying why. Shared with the Anthropic provider so the rule is one rule.
pub(crate) fn tool_arguments_or_rejection(
    name: &str,
    raw: &str,
) -> std::result::Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(value) => Err(non_object_arguments(name, &value)),
        Err(error) => Err(unparsable_arguments(name, &error)),
    }
}

/// Flush what the stream holds: assembled tool calls first, then a `Finished` that was waiting
/// for them.
fn finish_pending(state: &mut StreamState) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    if let Some(note) = truncation_note(state) {
        events.push(note);
    }
    for (_, entry) in std::mem::take(&mut state.calls) {
        let Some(name) = entry.name else { continue };
        let id = entry
            .id
            .map(vikram_contracts::ToolCallId::new)
            .unwrap_or_else(vikram_contracts::ToolCallId::generate);
        let arguments = match tool_arguments_or_rejection(&name, &entry.arguments) {
            Ok(value) => value,
            Err(content) => {
                // The call is real — the model asked for it — but its arguments are unreadable.
                // It is answered as a failed result, never replayed as something the assistant
                // said, and never run on a guess.
                events.push(ProviderEvent::ToolCallRejected {
                    call: vikram_contracts::ToolCall {
                        id,
                        name: name.clone(),
                        arguments: Value::Object(serde_json::Map::new()),
                    },
                    content,
                });
                continue;
            }
        };
        let mut call = vikram_contracts::ToolCall::new(name, arguments);
        call.id = id;
        events.push(ProviderEvent::ToolCall(call));
    }
    if let Some(reported) = state.finish.take() {
        events.push(ProviderEvent::Finished {
            input_tokens: reported.input_tokens,
            output_tokens: reported.output_tokens,
            stop_reason: state.stop_reason.clone(),
        });
    }
    events
}

/// Send parsed events downstream, marking `finished` on the terminal one. `false` means the
/// consumer went away and the task should stop. Shared with the Anthropic provider, whose SSE
/// loop is the same shape.
pub(crate) async fn deliver_events(
    tx: &tokio::sync::mpsc::Sender<std::result::Result<ProviderEvent, VikramError>>,
    events: Vec<ProviderEvent>,
    finished: &mut bool,
) -> bool {
    for event in events {
        if matches!(event, ProviderEvent::Finished { .. }) {
            *finished = true;
        }
        if tx.send(Ok(event)).await.is_err() {
            return false;
        }
    }
    true
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let cut = text
        .char_indices()
        .take_while(|(i, _)| *i < limit)
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    format!("{}…", &text[..cut])
}

impl From<crate::error::RuntimeError> for VikramError {
    fn from(err: crate::error::RuntimeError) -> Self {
        VikramError::ProviderRejected(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolSpec;
    use vikram_contracts::{ToolCall, ToolCallId, Trust};

    /// The body of a request from a provider with thinking switched off — the default for every
    /// test that is not about thinking.
    fn plain_body(request: &CompletionRequest) -> Value {
        build_request_body(request, ThinkingConfig::disabled())
    }

    #[test]
    fn opencode_go_gets_its_own_models_path() {
        assert!(is_opencode_go("https://opencode.ai/inference/go/openai/v1"));
        assert!(!is_opencode_go("https://opencode.ai/inference/openai/v1"));
        assert_eq!(
            models_url("https://opencode.ai/inference/go/openai/v1"),
            "https://opencode.ai/inference/go/v1/models"
        );
        assert_eq!(
            models_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/models"
        );
    }

    #[test]
    fn a_payment_refusal_is_explained_as_no_credit_not_as_raw_json() {
        let status = reqwest::StatusCode::from_u16(402).unwrap();
        let body = r#"{"error":{"message":"payment required","type":"insufficient_quota"}}"#;
        let text = explain_rejection(status, body, "https://api.example/v1");
        assert!(text.contains("no credit left"), "{text}");
        assert!(text.contains("vikram config set model"), "{text}");
        assert!(!text.starts_with("402"), "the status must not lead: {text}");
        // OpenAI reports the same condition as 429 with a quota body.
        let limited = explain_rejection(
            reqwest::StatusCode::from_u16(429).unwrap(),
            r#"{"error":{"code":"insufficient_quota"}}"#,
            "https://api.example/v1",
        );
        assert!(limited.contains("no credit left"), "{limited}");
    }

    #[test]
    fn a_refused_key_names_the_setting_to_look_at() {
        let text = explain_rejection(
            reqwest::StatusCode::from_u16(401).unwrap(),
            "invalid api key",
            "https://api.example/v1",
        );
        assert!(text.contains("api_key_env"), "{text}");
        assert!(text.contains("401"), "{text}");
    }

    #[test]
    fn a_missing_model_names_the_address_and_the_setting() {
        let text = explain_rejection(
            reqwest::StatusCode::from_u16(404).unwrap(),
            "",
            "https://api.example/v1",
        );
        assert!(
            text.contains("model") && text.contains("base_url"),
            "{text}"
        );
    }

    #[test]
    fn a_server_error_is_attributed_to_the_provider_side() {
        let text = explain_rejection(
            reqwest::StatusCode::from_u16(503).unwrap(),
            "upstream busy",
            "https://api.example/v1",
        );
        assert!(text.contains("their side"), "{text}");
    }

    #[test]
    fn a_rate_limit_says_to_wait_and_keeps_the_body_bounded() {
        let long = "x".repeat(4_000);
        let text = explain_rejection(
            reqwest::StatusCode::from_u16(429).unwrap(),
            &long,
            "https://api.example/v1",
        );
        assert!(text.contains("rate limited"), "{text}");
        assert!(
            text.len() < 700,
            "body was not truncated: {} chars",
            text.len()
        );
    }

    #[test]
    fn every_server_error_is_retried_but_a_payment_refusal_is_not() {
        for code in [408, 425, 429, 500, 501, 502, 503, 504, 529] {
            assert!(
                retryable_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} should be retried"
            );
        }
        for code in [200, 400, 401, 402, 403, 404, 422] {
            assert!(
                !retryable_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} must not be retried"
            );
        }
    }

    #[test]
    fn an_error_frame_inside_a_successful_stream_is_captured_not_dropped() {
        let mut state = stream_state();
        let events = parse_sse_line(
            r#"data: {"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            &mut state,
        );
        assert_eq!(events.map(|events| events.len()), Some(0));
        let text = state.error.expect("the failure was captured");
        assert!(text.contains("insufficient_quota"), "{text}");
        assert!(text.contains("exceeded your current quota"), "{text}");
    }

    #[test]
    fn a_finish_reason_of_error_is_not_read_as_a_finished_answer() {
        let mut state = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{},"finish_reason":"error"}]}"#,
            &mut state,
        );
        assert!(state.error.is_some(), "silence must not look like success");
    }

    #[test]
    fn a_length_finish_is_announced_as_truncation_before_finished() {
        let mut state = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}"#,
            &mut state,
        );
        // finish_reason arrives on the closing choice, usage after it, [DONE] last.
        assert!(
            parse_sse_line(
                r#"data: {"choices":[{"delta":{},"finish_reason":"length"}]}"#,
                &mut state,
            )
            .is_none()
        );
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
            &mut state,
        )
        .expect("usage closes the stream");
        assert!(
            matches!(&events[0], ProviderEvent::TextDelta(note) if note.contains("length")),
            "the cut must be named before the finish: {events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::Finished {
                stop_reason: Some(StopReason::MaxTokens),
                ..
            })
        ));
        // [DONE] must not repeat the note.
        assert!(
            parse_sse_line("data: [DONE]", &mut state)
                .expect("done flushes")
                .is_empty()
        );
    }

    #[test]
    fn a_content_filter_finish_is_announced_as_withheld() {
        let mut state = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#,
            &mut state,
        );
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":0}}"#,
            &mut state,
        )
        .expect("usage closes the stream");
        assert!(
            matches!(&events[0], ProviderEvent::TextDelta(note) if note.contains("content_filter")),
            "a withheld answer must be named, not read as a short one: {events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::Finished {
                stop_reason: Some(StopReason::ContentFilter),
                ..
            })
        ));
    }

    #[test]
    fn every_openai_finish_reason_maps_to_a_typed_stop_reason() {
        let cases = [
            ("stop", StopReason::EndTurn),
            ("length", StopReason::MaxTokens),
            ("content_filter", StopReason::ContentFilter),
            ("tool_calls", StopReason::ToolUse),
            ("function_call", StopReason::ToolUse),
            ("error", StopReason::Error),
            (
                "some_future_reason",
                StopReason::Other("some_future_reason".to_owned()),
            ),
        ];
        for (wire, expected) in cases {
            assert_eq!(
                StopReason::from_openai_finish_reason(wire),
                expected,
                "`{wire}` must map to {expected:?}"
            );
        }
    }

    #[test]
    fn a_clean_stop_finish_carries_end_turn_and_no_note() {
        let mut state = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            &mut state,
        );
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#,
            &mut state,
        )
        .expect("usage closes the stream");
        assert_eq!(events.len(), 1, "a clean finish earns no note: {events:?}");
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::Finished {
                stop_reason: Some(StopReason::EndTurn),
                ..
            })
        ));
    }

    #[test]
    fn an_unknown_finish_reason_is_other_and_still_finishes() {
        let mut state = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{},"finish_reason":"some_future_reason"}]}"#,
            &mut state,
        );
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#,
            &mut state,
        )
        .expect("usage closes the stream");
        assert!(
            matches!(
            events.last(),
            Some(ProviderEvent::Finished {
                stop_reason: Some(StopReason::Other(reason)),
                ..
            }) if reason == "some_future_reason"),
            "an unknown spelling stays visible instead of reading as a clean end: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_host_that_cannot_be_resolved_is_named_as_dns() {
        // reqwest panics without a process-wide provider when the rustls-no-provider feature is
        // in play; production installs it in tls_config, so the test has to install it too or it
        // only passes when another test happened to run first.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let endpoint = "http://no-such-host-xyz.invalid/v1/chat/completions";
        let err = reqwest::Client::new()
            .get(endpoint)
            .send()
            .await
            .expect_err("a reserved TLD cannot resolve");
        let text = explain_transport(&err, endpoint, 3);
        assert!(text.contains("DNS"), "the cause must be named: {text}");
        assert!(text.contains(endpoint), "{text}");
    }

    #[test]
    fn backoff_grows_then_stops_growing() {
        assert_eq!(backoff(1), Duration::from_millis(500));
        assert_eq!(backoff(2), Duration::from_millis(1000));
        assert_eq!(backoff(3), Duration::from_millis(2000));
        assert_eq!(backoff(9), Duration::from_millis(4000));
    }

    #[test]
    fn every_http_date_form_of_retry_after_parses_to_the_same_instant() {
        // 1994-11-06 08:49:37 UTC is the RFC 7231 example, in all three legal spellings.
        let expected = 784_111_777u64;
        for text in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(
                http_date_epoch(text),
                Some(expected),
                "{text} must read as the same instant"
            );
        }
    }

    #[test]
    fn an_unreadable_retry_after_is_none_rather_than_a_guess() {
        for text in ["", "soon", "123abc", "32 Nov 1994 99:99:99 GMT"] {
            assert_eq!(http_date_epoch(text), None, "{text}");
        }
    }

    #[test]
    fn a_dotted_function_name_is_escaped_for_endpoints_that_reject_dots() {
        assert_eq!(wire_name("fs.read"), "fs-_read");
        assert_eq!(wire_name("mcp.fs.read"), "mcp-_fs-_read");
        assert!(!wire_name("fs.read").contains('.'));
    }

    #[test]
    fn an_escaped_name_decodes_back_to_the_registered_tool() {
        for name in [
            "fs.read",
            "mcp.fs.read",
            "memory.save",
            "shell_run",
            "team-a.b",
        ] {
            assert_eq!(from_wire_name(&wire_name(name)), name);
        }
    }

    #[test]
    fn names_that_differ_only_by_their_separators_do_not_collide() {
        assert_ne!(wire_name("a.b"), wire_name("a_b"));
        assert_ne!(wire_name("a.b"), wire_name("a-_b"));
        assert_ne!(wire_name("a-b"), wire_name("a-_b"));
    }

    #[test]
    fn the_request_body_sends_only_endpoint_legal_function_names() {
        let request = CompletionRequest::new(
            "m",
            vec![Message::user("hi")],
            vec![ToolSpec {
                name: "fs.read".into(),
                description: "read a file".into(),
                schema: json!({"type": "object"}),
            }],
        );
        let body = plain_body(&request);
        assert_eq!(body["tools"][0]["function"]["name"], "fs-_read");
    }

    #[test]
    fn parallel_tool_calls_is_requested_only_when_tools_are_offered() {
        let request = CompletionRequest::new(
            "m",
            vec![Message::user("hi")],
            vec![ToolSpec {
                name: "fs.read".into(),
                description: "read a file".into(),
                schema: json!({"type": "object"}),
            }],
        );
        let body = plain_body(&request);
        assert_eq!(
            body["parallel_tool_calls"],
            json!(true),
            "no tool_choice can be forced, so parallel calls are always asked for: {body}"
        );

        let request = CompletionRequest::new("m", vec![Message::user("hi")], Vec::new());
        let body = plain_body(&request);
        assert!(
            body.get("parallel_tool_calls").is_none(),
            "without tools there is nothing to parallelise and no field to send: {body}"
        );
    }

    #[test]
    fn an_escaped_tool_call_in_history_keeps_the_same_name_the_model_was_given() {
        let mapped = map_messages(&[Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall {
                call: ToolCall::new("fs.read", json!({"path": "a"})),
            }],
        }]);
        assert_eq!(mapped[0]["tool_calls"][0]["function"]["name"], "fs-_read");
    }

    #[test]
    fn a_streamed_function_name_is_decoded_before_the_kernel_sees_it() {
        let mut pending = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs-_read","arguments":"{}"}}]}}]}"#,
            &mut pending,
        );
        let events = parse_sse_line("data: [DONE]", &mut pending).unwrap();
        match &events[0] {
            ProviderEvent::ToolCall(call) => assert_eq!(call.name, "fs.read"),
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[test]
    fn a_usage_chunk_before_done_cannot_swallow_a_tool_call() {
        let mut pending = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs-_read","arguments":"{}"}}]}}]}"#,
            &mut pending,
        );
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":4}}"#,
            &mut pending,
        )
        .unwrap_or_default();
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, ProviderEvent::Finished { .. })),
            "Finished must wait for the unflushed tool call, got {events:?}"
        );

        let events = parse_sse_line("data: [DONE]", &mut pending).unwrap();
        assert!(
            matches!(events[0], ProviderEvent::ToolCall(_)),
            "got {events:?}"
        );
        assert_eq!(
            events[1],
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(9),
                output_tokens: Some(4)
            }
        );
    }

    #[test]
    fn a_text_delta_is_parsed_from_one_sse_line() {
        let mut pending = stream_state();
        let events = parse_sse_line(
            r#"data: {"choices":[{"delta":{"content":"hel"}}]}"#,
            &mut pending,
        )
        .unwrap();
        assert_eq!(events, vec![ProviderEvent::TextDelta("hel".into())]);
    }

    #[test]
    fn tool_call_fragments_accumulate_across_lines_and_emit_once() {
        let mut pending = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"fs.read","arguments":"{\"pa"}}]}}]}"#,
            &mut pending,
        );
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]}}]}"#,
            &mut pending,
        );
        let events = parse_sse_line("data: [DONE]", &mut pending).unwrap();
        match &events[0] {
            ProviderEvent::ToolCall(call) => {
                assert_eq!(call.name, "fs.read");
                assert_eq!(call.arguments, json!({"path": "a"}));
                assert_eq!(call.id.as_str(), "call_1");
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[test]
    fn images_become_content_parts_only_for_user_turns() {
        let message = Message::user_with_images(
            "describe",
            vec![vikram_contracts::ImageSource::url("https://x/y.png")],
        );
        let mapped = map_messages(&[message]);
        let content = mapped[0]["content"].as_array().expect("content parts");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "describe");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "https://x/y.png");

        let plain = map_messages(&[Message::user("plain")]);
        assert_eq!(plain[0]["content"], "plain");

        let mut system = Message::system("sys");
        system.blocks.push(Block::Image {
            source: vikram_contracts::ImageSource::url("https://x"),
            trust: Trust::External,
        });
        let mapped = map_messages(&[system]);
        assert_eq!(mapped[0]["content"], "sys");
    }

    #[test]
    fn a_failed_tool_result_is_prefixed_so_the_model_can_tell_it_from_output() {
        let ok = ToolCallId::new("call_ok");
        let failed = ToolCallId::new("call_failed");
        let mapped = map_messages(&[
            Message::tool_result(ok, "fn main() {}", true),
            Message::tool_result(failed, "no such file: a.rs", false),
        ]);

        assert_eq!(mapped[0]["content"], json!("fn main() {}"));
        assert_eq!(
            mapped[1]["content"],
            json!("ERROR: no such file: a.rs"),
            "the chat-completions wire has no error flag, so the first line carries it"
        );
    }

    #[test]
    fn usage_produces_a_finished_event_without_inventing_counts() {
        let mut pending = stream_state();
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#,
            &mut pending,
        )
        .unwrap();
        assert_eq!(
            events,
            vec![ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(12),
                output_tokens: Some(3)
            }]
        );
    }

    #[test]
    fn messages_map_tool_calls_and_results_to_the_wire_format() {
        let call = ToolCall::new("fs.read", json!({"path": "a"}));
        let assistant = Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call: call.clone() }],
        };
        let result = Message {
            role: Role::Tool,
            blocks: vec![Block::ToolResult {
                call: call.id.clone(),
                content: "ok".into(),
                trust: Trust::External,
                ok: true,
            }],
        };
        let mapped = map_messages(&[Message::system("s"), Message::user("u"), assistant, result]);
        assert_eq!(mapped[0]["role"], "system");
        assert_eq!(mapped[1]["content"], "u");
        assert_eq!(mapped[2]["content"], Value::Null);
        assert_eq!(mapped[2]["tool_calls"][0]["id"], call.id.as_str());
        assert_eq!(mapped[3]["role"], "tool");
        assert_eq!(mapped[3]["tool_call_id"], call.id.as_str());
    }

    #[test]
    fn a_provider_without_a_key_is_not_constructed() {
        let config = Config {
            model: "m".into(),
            api_key_env: format!("VIKRAM_ABSENT_KEY_{}", std::process::id()),
            ..Config::default()
        };
        assert!(OpenAiProvider::from_config(&config).unwrap().is_none());
    }

    #[test]
    fn a_listing_is_read_from_both_shapes_the_servers_use() {
        let openai = serde_json::json!({"object": "list", "data": [
            {"id": "gpt-5.2", "object": "model"},
            {"id": "qwen3-coder", "object": "model"},
            {"id": "gpt-5.2", "object": "model"}
        ]});
        assert_eq!(
            model_ids(&openai),
            vec!["gpt-5.2".to_owned(), "qwen3-coder".to_owned()],
            "duplicates collapse and the order is stable"
        );

        let local = serde_json::json!({"models": [
            {"name": "llama3.1:8b"},
            {"name": "  "},
            {"name": "qwen2.5-coder:32b"}
        ]});
        assert_eq!(
            model_ids(&local),
            vec!["llama3.1:8b".to_owned(), "qwen2.5-coder:32b".to_owned()],
            "a local server answers under `models[].name`, and a blank name is not a model"
        );

        assert!(
            model_ids(&serde_json::json!({"error": "unauthorized"})).is_empty(),
            "a reply that lists nothing reads as nothing, not as a guessed default"
        );
    }

    #[test]
    fn the_endpoint_is_built_without_a_double_slash() {
        let provider = OpenAiProvider::new("https://x/v1/", "m", "k", None);
        assert_eq!(provider.endpoint(), "https://x/v1/chat/completions");
        assert_eq!(provider.context_window(), None);
    }

    #[test]
    fn invalid_tool_arguments_become_a_failed_call_the_kernel_answers() {
        let mut pending = stream_state();
        pending.calls.insert(
            0,
            ToolAccumulator {
                id: Some("c".into()),
                name: Some("fs.read".into()),
                arguments: "{not json".into(),
            },
        );
        // A usage chunk can precede `[DONE]`; the failure must not swallow the finish that
        // follows it.
        pending.finish = Some(Usage::default());
        let events = finish_pending(&mut pending);
        match events.first() {
            Some(ProviderEvent::ToolCallRejected { call, content }) => {
                assert_eq!(call.id, ToolCallId::new("c"), "{events:?}");
                assert_eq!(call.name, "fs.read");
                assert!(content.contains("fs.read"), "names the tool: {content}");
                assert!(
                    content.contains("line 1 column"),
                    "quotes the parse error: {content}"
                );
                assert!(
                    content.contains("Re-issue"),
                    "tells the model what to do next: {content}"
                );
            }
            other => panic!("a malformed call is never replayed as assistant speech: {other:?}"),
        }
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ProviderEvent::TextDelta(_))),
            "the assistant must not be made to say what the kernel thought: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(ProviderEvent::Finished { .. })),
            "the failure still finishes the stream: {events:?}"
        );
    }

    #[test]
    fn an_empty_arguments_string_is_a_no_argument_call_not_a_rejection() {
        for arguments in ["", "   ", "\t "] {
            let mut pending = stream_state();
            let line = format!(
                "data: {}",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs-_read","arguments":arguments}}]}}]})
            );
            parse_sse_line(&line, &mut pending);
            let events = parse_sse_line("data: [DONE]", &mut pending).unwrap();
            match &events[0] {
                ProviderEvent::ToolCall(call) => {
                    assert_eq!(call.name, "fs.read", "arguments {arguments:?}: {events:?}");
                    assert_eq!(
                        call.arguments,
                        json!({}),
                        "compat servers emit {arguments:?} for a no-arg tool: {events:?}"
                    );
                    assert_eq!(call.id, ToolCallId::new("c1"));
                }
                other => panic!("empty arguments {arguments:?} must not be rejected: {other:?}"),
            }
        }
    }

    #[test]
    fn non_object_arguments_are_rejected_as_not_a_json_object() {
        for arguments in ["[1,2]", "\"text\"", "42", "true", "null"] {
            let mut pending = stream_state();
            let line = format!(
                "data: {}",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs-_read","arguments":arguments}}]}}]})
            );
            parse_sse_line(&line, &mut pending);
            let events = parse_sse_line("data: [DONE]", &mut pending).unwrap();
            match &events[0] {
                ProviderEvent::ToolCallRejected { call, content } => {
                    assert_eq!(call.name, "fs.read", "arguments {arguments}: {events:?}");
                    assert_eq!(call.arguments, json!({}), "{events:?}");
                    assert!(
                        content.contains("arguments must be a JSON object"),
                        "the rejection must say what shape was required: {content}"
                    );
                    assert!(content.contains("fs.read"), "{content}");
                    assert!(content.contains("Re-issue"), "{content}");
                }
                other => panic!("non-object arguments {arguments} must be rejected, got {other:?}"),
            }
        }
    }

    #[test]
    fn tool_call_ids_from_the_provider_are_preserved() {
        let mut pending = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"abc","function":{"name":"fs.list","arguments":"{}"}}]}}]}"#,
            &mut pending,
        );
        let events = parse_sse_line("data: [DONE]", &mut pending).unwrap();
        match &events[0] {
            ProviderEvent::ToolCall(call) => assert_eq!(call.id, ToolCallId::new("abc")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_spent_daily_quota_is_not_retried() {
        // The exact body OpenRouter sends once the free-tier day is gone. Backing off for a second
        // and asking again cannot help: the cap resets on a day boundary.
        let body = r#"{"error":{"message":"Rate limit exceeded: free-models-per-day. Add 10 credits to unlock 1000 free model requests per day","code":429,"metadata":{"headers":{"X-RateLimit-Limit":"50","X-RateLimit-Remaining":"0","X-RateLimit-Reset":"1794355200"}}}}"#;
        assert_eq!(
            retry_decision(reqwest::StatusCode::TOO_MANY_REQUESTS, body, None, 1),
            Retry::Never
        );
        assert!(quota_window_exhausted(body));
    }

    #[test]
    fn a_short_rate_limit_is_retried_after_the_wait_the_server_names() {
        let decision = retry_decision(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"slow down"}}"#,
            Some(Duration::from_secs(2)),
            1,
        );
        let Retry::After(delay) = decision else {
            panic!("a two-second rate limit is worth waiting out: {decision:?}");
        };
        assert!(
            delay >= Duration::from_millis(1600) && delay <= Duration::from_millis(2400),
            "the server's wait is kept, with only a little wobble: {delay:?}"
        );
    }

    #[test]
    fn a_rate_limit_asking_for_longer_than_a_turn_may_wait_is_believed_instead_of_retried() {
        assert_eq!(
            retry_decision(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"message":"slow down"}}"#,
                Some(Duration::from_secs(120)),
                1
            ),
            Retry::Never
        );
    }

    #[test]
    fn server_faults_and_client_faults_are_treated_differently() {
        let transient = retry_decision(reqwest::StatusCode::BAD_GATEWAY, "upstream died", None, 1);
        assert!(matches!(transient, Retry::After(_)), "{transient:?}");
        assert_eq!(
            retry_decision(reqwest::StatusCode::NOT_FOUND, "no such model", None, 1),
            Retry::Never
        );
        assert_eq!(
            retry_decision(reqwest::StatusCode::BAD_REQUEST, "bad body", None, 1),
            Retry::Never
        );
    }

    #[test]
    fn a_bare_422_earns_one_retry_but_a_described_one_does_not() {
        assert_eq!(
            retry_decision(reqwest::StatusCode::UNPROCESSABLE_ENTITY, "", None, 1),
            Retry::After(backoff(1)),
            "an unexplained gateway 422 is worth one resend"
        );
        assert_eq!(
            retry_decision(reqwest::StatusCode::UNPROCESSABLE_ENTITY, "  ", None, 2),
            Retry::Never,
            "one retry means one, not three"
        );
        assert_eq!(
            retry_decision(
                reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                r#"{"detail":"unknown field tools"}"#,
                None,
                1
            ),
            Retry::Never,
            "when the provider says why, repeating the same body cannot help"
        );
    }

    #[test]
    fn a_refusal_with_no_body_says_so_instead_of_ending_at_a_colon() {
        let text = explain_rejection(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "",
            "https://api.example/v1",
        );
        assert!(text.contains("could not process"), "{text}");
        assert!(text.contains("(the provider sent no body)"), "{text}");
        assert!(!text.trim_end().ends_with(':'), "{text}");
    }

    #[test]
    fn the_attempt_budget_is_finite() {
        assert_eq!(
            retry_decision(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                "down",
                None,
                MAX_ATTEMPTS
            ),
            Retry::Never,
            "the last attempt is the last attempt"
        );
    }

    #[test]
    fn the_reset_time_is_read_from_the_body_when_no_header_carries_it() {
        let body = r#"{"error":{"message":"Rate limit exceeded: free-models-per-day","metadata":{"headers":{"X-RateLimit-Remaining":"0","X-RateLimit-Reset":"1794355200"}}}}"#;
        assert_eq!(rate_limit_reset(None, body), Some(1_794_355_200));
        assert_eq!(
            rate_limit_reset(Some(" 1794355200 "), ""),
            Some(1_794_355_200)
        );
        assert_eq!(rate_limit_reset(None, "not json"), None);
    }

    #[test]
    fn a_spent_quota_says_when_it_comes_back() {
        let reset = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs()
            + 3 * 3600
            + 12 * 60;
        let text = explain_rejection_with(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"Rate limit exceeded: free-models-per-day"}}"#,
            "https://openrouter.ai/api/v1",
            Some(reset),
        );
        assert!(
            text.contains("reopens in 3h 1"),
            "the wait has to be a number the operator can act on: {text}"
        );
    }

    #[test]
    fn a_gap_reads_the_way_it_is_spoken() {
        assert_eq!(human_gap(Duration::from_secs(45)), "45s");
        assert_eq!(human_gap(Duration::from_secs(125)), "2m 5s");
        assert_eq!(human_gap(Duration::from_secs(3 * 3600 + 12 * 60)), "3h 12m");
    }

    #[test]
    fn retry_wobble_stays_inside_a_fifth_of_the_delay() {
        let base = Duration::from_secs(2);
        for _ in 0..20 {
            let delay = jittered(base);
            assert!(
                delay >= Duration::from_millis(1600) && delay <= Duration::from_millis(2400),
                "jitter must not turn a two-second wait into {delay:?}"
            );
        }
    }

    #[test]
    fn non_ascii_tool_names_round_trip_through_the_wire_encoding() {
        for name in ["fs.réad", "mcp.工具.读", "my tool", "aéb-c_d.e"] {
            let wire = wire_name(name);
            assert!(
                wire.chars().all(is_endpoint_legal),
                "{name} encoded to {wire}, which still has illegal characters"
            );
            assert_eq!(
                from_wire_name(&wire),
                name,
                "{name} must survive the round trip, got {wire}"
            );
        }
        // The escape is what makes this reversible: the old encoder collapsed every illegal
        // character to `_`, so `fs.réad` and `fs.r_ad` arrived at the same wire name.
        assert_ne!(wire_name("fs.réad"), wire_name("fs.r_ad"));
    }

    #[test]
    fn the_output_cap_field_follows_what_the_model_accepts() {
        let mut request = CompletionRequest::new("o3-mini", vec![Message::user("hi")], Vec::new());
        request.max_output_tokens = Some(1_000);
        let body = plain_body(&request);
        assert_eq!(body["max_completion_tokens"], json!(1_000));
        assert!(body.get("max_tokens").is_none(), "{body}");

        request.model = "gpt-4o".into();
        let body = plain_body(&request);
        assert_eq!(body["max_tokens"], json!(1_000));
        assert!(body.get("max_completion_tokens").is_none(), "{body}");

        request.model = "openai/gpt-5".into();
        let body = plain_body(&request);
        assert_eq!(
            body["max_completion_tokens"],
            json!(1_000),
            "a routed name is judged by its last segment"
        );
    }

    #[test]
    fn a_reasoning_model_is_asked_for_the_configured_effort_and_nobody_else_is() {
        let thinking = ThinkingConfig::for_budget(2_048).with_effort(ThinkingEffort::Low);
        let mut request = CompletionRequest::new("o3-mini", vec![Message::user("hi")], Vec::new());

        let body = build_request_body(&request, thinking);
        assert_eq!(
            body["reasoning_effort"],
            json!("low"),
            "an o-series endpoint takes a level: {body}"
        );

        request.model = "gpt-4o".into();
        let body = build_request_body(&request, thinking);
        assert!(
            body.get("reasoning_effort").is_none(),
            "a model without reasoning must not be handed a level: {body}"
        );
    }

    #[test]
    fn a_routed_session_effort_overrides_the_operator_level() {
        let mut request = CompletionRequest::new("o3-mini", vec![Message::user("hi")], Vec::new());
        request.effort = Some("high".into());
        let body = build_request_body(
            &request,
            ThinkingConfig::for_budget(2_048).with_effort(ThinkingEffort::Low),
        );
        assert_eq!(
            body["reasoning_effort"],
            json!("high"),
            "the orchestrator's routed level wins: {body}"
        );

        // A level does not switch a disabled setting on.
        let body = build_request_body(&request, ThinkingConfig::disabled());
        assert!(body.get("reasoning_effort").is_none(), "{body}");
    }

    #[test]
    fn no_effort_is_sent_when_thinking_is_switched_off() {
        let mut request = CompletionRequest::new("o3-mini", vec![Message::user("hi")], Vec::new());
        let body = build_request_body(&request, ThinkingConfig::disabled());
        assert!(body.get("reasoning_effort").is_none(), "{body}");

        request.model = "gpt-5".into();
        let body = build_request_body(
            &request,
            ThinkingConfig::for_budget(2_048).with_effort(ThinkingEffort::High),
        );
        assert_eq!(
            body["reasoning_effort"],
            json!("high"),
            "a gpt-5 endpoint named without a routing prefix takes a level too: {body}"
        );
    }

    #[test]
    fn an_enabled_setting_without_a_chosen_level_uses_the_documented_default() {
        let request = CompletionRequest::new("o3-mini", vec![Message::user("hi")], Vec::new());
        let body = build_request_body(&request, ThinkingConfig::for_budget(2_048));
        assert_eq!(
            body["reasoning_effort"],
            json!("medium"),
            "a switch with no level means the middle one, not an invented maximum: {body}"
        );
    }

    #[test]
    fn reasoning_is_never_replayed_as_instruction_text() {
        let assistant = Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "the operator wants a number".into(),
                    trust: Trust::Model,
                    signature: Some("anthropic-only-sig".into()),
                },
                Block::Text {
                    text: "42".into(),
                    trust: Trust::Model,
                },
            ],
        };

        let mapped = map_messages(&[assistant]);

        assert_eq!(
            mapped[0]["content"],
            json!("42"),
            "reasoning is model scratchpad, not something a user said: {mapped:?}"
        );
        assert!(
            !mapped[0]["content"]
                .as_str()
                .unwrap_or_default()
                .contains("operator wants a number"),
            "reasoning must not leak into content: {mapped:?}"
        );
        assert!(
            !serde_json::to_string(&mapped)
                .expect("the mapped messages serialize")
                .contains("anthropic-only-sig"),
            "an Anthropic signature means nothing to a chat-completions endpoint and must not leak: \
             {mapped:?}"
        );
    }

    #[test]
    fn a_refusal_naming_an_optional_field_is_the_only_shape_the_downgrade_applies_to() {
        let strict =
            r#"{"error":{"message":"Unrecognized request argument supplied: stream_options"}}"#;
        assert_eq!(
            rejected_optional_field(reqwest::StatusCode::BAD_REQUEST, strict),
            Some("stream_options")
        );
        assert_eq!(
            rejected_optional_field(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"unsupported parameter: include_usage"}}"#
            ),
            Some("stream_options")
        );
        assert_eq!(
            rejected_optional_field(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"Unrecognized request argument supplied: prompt_cache_key"}}"#
            ),
            Some("prompt_cache_key")
        );
        assert_eq!(
            rejected_optional_field(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"Unrecognized request argument supplied: parallel_tool_calls"}}"#
            ),
            Some("parallel_tool_calls")
        );
        assert_eq!(
            rejected_optional_field(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"unsupported parameter: parallel_tool_calls"}}"#
            ),
            Some("parallel_tool_calls")
        );
        // NIM validates some bodies as 422 rather than 400; the named field is just as strippable.
        assert_eq!(
            rejected_optional_field(reqwest::StatusCode::UNPROCESSABLE_ENTITY, strict),
            Some("stream_options")
        );
        // A refusal about anything else, or the same words without naming a field, is not this
        // retry.
        assert_eq!(
            rejected_optional_field(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"messages is required"}}"#
            ),
            None
        );
        assert_eq!(
            rejected_optional_field(reqwest::StatusCode::NOT_FOUND, strict),
            None
        );
    }

    #[test]
    fn a_cache_key_rides_the_body_as_prompt_cache_key() {
        let mut request = CompletionRequest::new("m", vec![Message::user("hi")], Vec::new());
        request.cache_key = Some("ses-1".to_owned());
        let body = plain_body(&request);
        assert_eq!(body["prompt_cache_key"], json!("ses-1"));

        let request = CompletionRequest::new("m", vec![Message::user("hi")], Vec::new());
        let body = plain_body(&request);
        assert!(body.get("prompt_cache_key").is_none());
    }

    // ---- a real socket, on loopback only --------------------------------------------------

    /// The byte index just past the blank line that ends an HTTP request head.
    fn head_end(buffer: &[u8]) -> Option<usize> {
        buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
    }

    /// The `content-length` a request head declares, in bytes.
    fn content_length(head: &[u8]) -> usize {
        String::from_utf8_lossy(head)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0)
    }

    /// One canned reply: a status line, a content type and the body pieces. Every connection gets
    /// the next reply in order, repeating the last — a retried request is a new connection.
    type Canned = (&'static str, &'static str, Vec<String>);

    /// One-shot-per-connection HTTP server on a loopback port that records every full request
    /// (head and body) it is sent. Nothing here leaves the machine.
    async fn loopback_server_replies(
        replies: Vec<Canned>,
    ) -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("loopback address").port();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let replies = std::sync::Arc::new(replies);

        tokio::spawn(async move {
            let mut index = 0usize;
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let (status, content_type, body_pieces) =
                    replies[index.min(replies.len() - 1)].clone();
                index += 1;
                let recorded = tx.clone();
                tokio::spawn(async move {
                    let mut received = Vec::new();
                    let mut chunk = [0u8; 2048];
                    loop {
                        let read = socket.read(&mut chunk).await.expect("read the request");
                        if read == 0 {
                            break;
                        }
                        received.extend_from_slice(&chunk[..read]);
                        if let Some(end) = head_end(&received)
                            && received.len() >= end + content_length(&received[..end])
                        {
                            break;
                        }
                    }
                    let _ = recorded.send(String::from_utf8_lossy(&received).into_owned());

                    let length: usize = body_pieces.iter().map(String::len).sum();
                    let response_head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                    );
                    socket
                        .write_all(response_head.as_bytes())
                        .await
                        .expect("write the response head");
                    for piece in body_pieces {
                        socket
                            .write_all(piece.as_bytes())
                            .await
                            .expect("write a response piece");
                        socket.flush().await.expect("flush");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });

        (port, rx)
    }

    async fn loopback_server(
        status: &'static str,
        body: String,
    ) -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
        loopback_server_replies(vec![(status, "text/event-stream", vec![body])]).await
    }

    /// Drain a provider stream, so an assertion can see the whole answer.
    async fn collect(
        mut stream: ProviderStream,
    ) -> Vec<std::result::Result<ProviderEvent, VikramError>> {
        use futures_util::StreamExt;

        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item);
        }
        events
    }

    fn sse(lines: &[&str]) -> String {
        let mut document = String::new();
        for line in lines {
            document.push_str(line);
            document.push('\n');
        }
        document
    }

    const TEXT_ANSWER: &[&str] = &[
        r#"data: {"choices":[{"delta":{"content":"Hello"}}]}"#,
        "",
        r#"data: {"choices":[{"delta":{"content":" there"}}]}"#,
        "",
        r#"data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
        "",
        "data: [DONE]",
        "",
    ];

    #[tokio::test]
    async fn a_final_sse_line_without_a_newline_is_still_parsed() {
        // The stream ends on `data: [DONE]` with no trailing newline: the line loop never sees
        // it, so the tail drain is the only thing that can close the answer.
        let mut document = sse(&TEXT_ANSWER[..TEXT_ANSWER.len() - 2]);
        document.push_str("data: [DONE]");
        let (port, _recorded) = loopback_server("200 OK", document).await;
        let provider = OpenAiProvider::new(format!("http://127.0.0.1:{port}/v1"), "m", "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            collect(provider.stream(CompletionRequest::new(
                "m",
                vec![Message::user("hi")],
                Vec::new(),
            ))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        assert_eq!(
            events,
            vec![
                Ok(ProviderEvent::TextDelta("Hello".into())),
                Ok(ProviderEvent::TextDelta(" there".into())),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(3),
                    output_tokens: Some(2),
                }),
            ],
            "the unterminated final frame must still deliver its content and finish"
        );
    }

    #[tokio::test]
    async fn a_400_refusing_stream_options_is_resent_once_without_it() {
        let (port, mut recorded) = loopback_server_replies(vec![
            (
                "400 Bad Request",
                "application/json",
                vec![
                    r#"{"error":{"message":"Unrecognized request argument supplied: stream_options"}}"#
                        .to_owned(),
                ],
            ),
            ("200 OK", "text/event-stream", vec![sse(TEXT_ANSWER)]),
        ])
        .await;
        let provider = OpenAiProvider::new(format!("http://127.0.0.1:{port}/v1"), "m", "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            collect(provider.stream(CompletionRequest::new(
                "m",
                vec![Message::user("hi")],
                Vec::new(),
            ))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        assert!(
            events.iter().all(|event| event.is_ok()),
            "the downgrade is silent: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(Ok(ProviderEvent::Finished { .. }))),
            "the resent request still finishes: {events:?}"
        );

        let first = recorded
            .try_recv()
            .expect("the refused request was recorded");
        let second = tokio::time::timeout(Duration::from_secs(5), recorded.recv())
            .await
            .expect("the resend was recorded")
            .expect("a second request arrived");
        assert!(first.contains("stream_options"), "{first}");
        assert!(
            !second.contains("stream_options"),
            "the retry must drop the refused field: {second}"
        );
    }

    #[tokio::test]
    async fn a_400_refusing_parallel_tool_calls_is_resent_once_without_it() {
        let (port, mut recorded) = loopback_server_replies(vec![
            (
                "400 Bad Request",
                "application/json",
                vec![
                    r#"{"error":{"message":"Unrecognized request argument supplied: parallel_tool_calls"}}"#
                        .to_owned(),
                ],
            ),
            ("200 OK", "text/event-stream", vec![sse(TEXT_ANSWER)]),
        ])
        .await;
        let provider = OpenAiProvider::new(format!("http://127.0.0.1:{port}/v1"), "m", "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            collect(provider.stream(CompletionRequest::new(
                "m",
                vec![Message::user("hi")],
                vec![ToolSpec {
                    name: "fs.read".into(),
                    description: "read a file".into(),
                    schema: json!({"type": "object"}),
                }],
            ))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        assert!(
            events.iter().all(|event| event.is_ok()),
            "the downgrade is silent: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(Ok(ProviderEvent::Finished { .. }))),
            "the resent request still finishes: {events:?}"
        );

        let first = recorded
            .try_recv()
            .expect("the refused request was recorded");
        let second = tokio::time::timeout(Duration::from_secs(5), recorded.recv())
            .await
            .expect("the resend was recorded")
            .expect("a second request arrived");
        assert!(first.contains("parallel_tool_calls"), "{first}");
        assert!(
            !second.contains("parallel_tool_calls"),
            "the retry must drop the refused field: {second}"
        );
    }

    #[tokio::test]
    async fn a_retry_after_beyond_the_cap_names_the_wait_the_endpoint_asked_for() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("loopback address").port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.expect("one request");
            let mut buf = vec![0u8; 8192];
            let _ = socket.read(&mut buf).await;
            let body = r#"{"error":{"message":"slow down"}}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        let provider = OpenAiProvider::new(format!("http://127.0.0.1:{port}/v1"), "m", "k", None);

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            collect(provider.stream(CompletionRequest::new(
                "m",
                vec![Message::user("hi")],
                Vec::new(),
            ))),
        )
        .await
        .expect("the loopback server answers inside the timeout");

        match events.last() {
            Some(Err(VikramError::ProviderTransient(text))) => {
                assert!(text.contains("rate limited"), "{text}");
                assert!(
                    text.contains("wait of at least 1m"),
                    "the server's requested wait must be named: {text}"
                );
            }
            other => panic!("expected a transient rate-limit error, got {other:?}"),
        }
    }

    // ---- cache accounting ----------------------------------------------------------------

    /// OpenAI reports the cached prefix inside `prompt_tokens`, so the rate is the cached part
    /// over the whole prompt — no addition, or the cached tokens would be counted twice.
    #[test]
    fn cached_prompt_tokens_reach_the_recorded_usage() {
        let mut pending = stream_state();
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10000,"completion_tokens":40,"prompt_tokens_details":{"cached_tokens":2500}}}"#,
            &mut pending,
        )
        .unwrap_or_default();
        assert_eq!(
            events.last(),
            Some(&ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(10_000),
                output_tokens: Some(40),
            }),
            "the billed counts are unchanged: {events:?}"
        );

        let provider = OpenAiProvider::new("http://127.0.0.1:9/v1", "m", "k", None);
        record_when_finished(&provider.usage, &events, || pending.usage());
        let usage = provider
            .last_usage()
            .expect("the endpoint reported a usage block");

        assert_eq!(usage.cached_prompt_tokens, Some(2_500));
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_creation_tokens, None);
        assert_eq!(usage.cache_hit_rate(), Some(0.25));
    }

    #[test]
    fn a_usage_block_without_cached_tokens_records_none_and_no_hit_rate() {
        let mut pending = stream_state();
        let events = parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#,
            &mut pending,
        )
        .unwrap_or_default();

        let provider = OpenAiProvider::new("http://127.0.0.1:9/v1", "m", "k", None);
        record_when_finished(&provider.usage, &events, || pending.usage());
        let usage = provider.last_usage().expect("a usage block was reported");

        assert_eq!(
            usage.cached_prompt_tokens, None,
            "an endpoint that never said `cached_tokens` did not say zero"
        );
        assert_eq!(
            usage.cache_hit_rate(),
            None,
            "no cache figure means the hit rate is unknown, not 0%"
        );
        assert_eq!(usage.input_tokens, Some(12));
    }

    /// A usage chunk that arrives while a tool call is still being assembled is held until the
    /// call flushes. The cache numbers have to survive that wait, or every tool-calling turn
    /// would journal its cache figures as unknown.
    #[test]
    fn a_deferred_usage_report_still_carries_the_cache_counters() {
        let mut pending = stream_state();
        parse_sse_line(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs-_read","arguments":"{}"}}]}}]}"#,
            &mut pending,
        );
        parse_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":400,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":300}}}"#,
            &mut pending,
        );
        let events = parse_sse_line("data: [DONE]", &mut pending).unwrap_or_default();

        let provider = OpenAiProvider::new("http://127.0.0.1:9/v1", "m", "k", None);
        record_when_finished(&provider.usage, &events, || pending.usage());
        let usage = provider
            .last_usage()
            .expect("the deferred report was flushed");

        assert_eq!(usage.cached_prompt_tokens, Some(300));
        assert_eq!(usage.cache_hit_rate(), Some(0.75));
    }

    #[test]
    fn intermediate_chunk_with_usage_and_delta_does_not_finish_prematurely() {
        let mut pending = stream_state();
        let first = parse_sse_line(
            r#"data: {"choices":[{"delta":{"content":"hello "},"finish_reason":null}],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#,
            &mut pending,
        )
        .expect("delta emits text");
        assert_eq!(first, vec![ProviderEvent::TextDelta("hello ".into())]);

        let second = parse_sse_line(
            r#"data: {"choices":[{"delta":{"content":"world"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#,
            &mut pending,
        )
        .expect("final chunk emits delta then finish");
        assert_eq!(
            second,
            vec![
                ProviderEvent::TextDelta("world".into()),
                ProviderEvent::Finished {
                    stop_reason: Some(StopReason::EndTurn),
                    input_tokens: Some(10),
                    output_tokens: Some(2),
                },
            ]
        );
        assert!(
            parse_sse_line("data: [DONE]", &mut pending)
                .expect("done flushes")
                .is_empty(),
            "done after already-emitted finish must not emit a duplicate Finished"
        );
    }

    #[test]
    fn http_error_classification_separates_transient_failover_from_client_rejection() {
        for status in [408, 429, 500, 502, 503, 529] {
            let err = classify_http_error(
                reqwest::StatusCode::from_u16(status).unwrap(),
                r#"{"error":{"message":"try again"}}"#,
                "msg".into(),
            );
            assert!(
                matches!(err, VikramError::ProviderTransient(_)),
                "{status} must be transient: {err:?}"
            );
        }
        for status in [400, 401, 402, 403, 404, 422] {
            let err = classify_http_error(
                reqwest::StatusCode::from_u16(status).unwrap(),
                r#"{"error":{"message":"bad request"}}"#,
                "msg".into(),
            );
            assert!(
                matches!(err, VikramError::ProviderRejected(_)),
                "{status} must be rejected: {err:?}"
            );
        }
        let quota_429 = classify_http_error(
            reqwest::StatusCode::from_u16(429).unwrap(),
            r#"{"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            "msg".into(),
        );
        assert!(
            matches!(quota_429, VikramError::ProviderRejected(_)),
            "billing 429 must be rejected: {quota_429:?}"
        );
    }
}
