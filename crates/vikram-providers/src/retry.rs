//! Retry policy, HTTP error / context-overflow classification, and shared HTTP client helpers.

use reqwest::StatusCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use vikram_loop::ProviderError;

/// Default attempt budget for `RetryPolicy::resilient`.
pub const DEFAULT_MAX_RETRIES: u32 = 10;
/// Default first backoff delay for `RetryPolicy::resilient`.
pub const BASE_DELAY_MS: u64 = 500;
/// HTTP 529 (overloaded) responses are retried at most this many times.
pub const MAX_OVERLOADED_RETRIES: u32 = 3;
/// Request timeouts are retried at most this many times.
pub const MAX_TIMEOUT_RETRIES: u32 = 3;
/// How far a retry sleep may exceed its requested delay before it counts as an
/// overrun (typically system suspend/resume or heavy process starvation).
pub const SLEEP_OVERRUN_TOLERANCE: Duration = Duration::from_secs(2);

/// True when a sleep that requested `requested` took at least
/// `requested + SLEEP_OVERRUN_TOLERANCE`, signalling that the machine was likely
/// suspended and the retry backoff should restart instead of continuing to grow.
pub fn sleep_overran(elapsed: Duration, requested: Duration) -> bool {
    elapsed > requested.saturating_add(SLEEP_OVERRUN_TOLERANCE)
}

/// Smallest `max_output_tokens` value the reactive overflow shrink will retry with.
pub const MIN_OUTPUT_TOKENS: u32 = 1024;

/// True when a context-overflow error names the requested output-token limit
/// (`max_tokens` / `max_output_tokens` / `max_completion_tokens`), meaning shrinking
/// the completion reservation can make the same request fit.
pub fn is_output_limit_overflow(message: &str) -> bool {
    if !is_context_overflow_message(message) {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    [
        "max_tokens",
        "max_output_tokens",
        "max_completion_tokens",
        "output token",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// True when a provider error looks like a rejection of image content (invalid/corrupt
/// image, unsupported image format, vision not supported by the model, image too large).
/// Such requests can still succeed after stripping the image attachments.
pub fn is_image_rejection_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if !lower.contains("image") {
        return false;
    }
    [
        "invalid",
        "corrupt",
        "unsupported",
        "not support",
        "does not support",
        "could not process",
        "unable to process",
        "too large",
        "exceeds",
        "format",
        "vision",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Halves `current` output tokens (floor [`MIN_OUTPUT_TOKENS`]), or returns `None`
/// when already at the floor.
pub fn shrink_output_tokens(current: u32) -> Option<u32> {
    if current <= MIN_OUTPUT_TOKENS {
        None
    } else {
        Some((current / 2).max(MIN_OUTPUT_TOKENS))
    }
}

/// Upper bound applied to any server-provided `Retry-After`.
pub const RETRY_AFTER_CAP: Duration = Duration::from_secs(15 * 60);
/// Backoff cap for an unreachable-provider schedule.
pub const UNREACHABLE_GAP_MAX: Duration = Duration::from_secs(30);
/// Total wall time an unreachable-provider schedule may span.
pub const UNREACHABLE_WINDOW: Duration = Duration::from_secs(60 * 60);
/// First delay of the unreachable-provider schedule (2s, doubling to 30s).
pub const UNREACHABLE_BASE_DELAY: Duration = Duration::from_secs(2);

/// Provider-failure taxonomy used to decide retry, auth refresh, request repair,
/// or provider quarantine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailoverReason {
    Auth,
    AuthPermanent,
    Billing,
    RateLimit,
    Overloaded,
    ServerError,
    Timeout,
    Transport,
    ContextOverflow,
    PayloadTooLarge,
    ContentPolicy,
    FormatError,
    ModelNotFound,
    Unknown,
}

impl FailoverReason {
    /// Whether the same provider/key can succeed if retried unchanged.
    pub fn same_provider_retry(self) -> bool {
        matches!(
            self,
            Self::RateLimit
                | Self::Overloaded
                | Self::ServerError
                | Self::Timeout
                | Self::Transport
        )
    }

    /// Whether refreshing the credential (OAuth) before retrying can help.
    pub fn auth_refresh(self) -> bool {
        matches!(self, Self::Auth)
    }

    /// Whether resending the same request cannot possibly succeed.
    pub fn resend_cannot_help(self) -> bool {
        matches!(
            self,
            Self::Auth | Self::AuthPermanent | Self::Billing | Self::ContentPolicy
        )
    }

    /// Whether the request body should be repaired before retrying.
    pub fn repair_request(self) -> bool {
        matches!(
            self,
            Self::ContextOverflow | Self::PayloadTooLarge | Self::FormatError
        )
    }

    /// Whether the provider/key looks unusable and should be quarantined for failover.
    pub fn quarantine_provider(self) -> bool {
        matches!(
            self,
            Self::AuthPermanent | Self::Billing | Self::ModelNotFound
        )
    }
}

/// A classified provider failure: taxonomy reason, [`ProviderError`] mapping,
/// retryability and server-supplied retry delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    pub reason: FailoverReason,
    pub error: ProviderError,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
}

/// Exponential-backoff retry configuration for provider HTTP stream setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub jitter: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(30),
            jitter: true,
        }
    }
}

impl RetryPolicy {
    /// Policy that performs no retries.
    pub fn no_retries() -> Self {
        Self {
            max_retries: 0,
            ..Self::default()
        }
    }

    /// Resilient policy: 10 retries starting at 500ms with full bounded jitter.
    pub fn resilient() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            base_delay: Duration::from_millis(BASE_DELAY_MS),
            max_delay: Duration::from_secs(30),
            jitter: true,
        }
    }

    /// Computes the backoff delay for zero-based `attempt`, honoring an explicit
    /// server-provided `Retry-After` duration when present.
    pub fn delay_for_attempt(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(ra) = retry_after {
            return ra.min(self.max_delay).min(RETRY_AFTER_CAP);
        }

        let multiplier = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
        let capped = self
            .base_delay
            .saturating_mul(multiplier)
            .min(self.max_delay);

        if !self.jitter || capped.is_zero() {
            return capped;
        }

        // Full-ish bounded jitter in [50%, 100%] of the capped exponential delay.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mixed = splitmix64(nanos ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let bps = 5_000 + (mixed % 5_001); // 5000..=10000 basis points
        let jittered_nanos = (capped.as_nanos() * u128::from(bps)) / 10_000;
        Duration::from_nanos(u64::try_from(jittered_nanos).unwrap_or(u64::MAX))
            .max(Duration::from_millis(1))
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Result of classifying a non-2xx provider HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpErrorClassification {
    pub error: ProviderError,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
}

/// Parses a numeric `Retry-After` header value (seconds, integer or fractional).
pub fn parse_retry_after(header: Option<&str>) -> Option<Duration> {
    let raw = header?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs_f) = raw.parse::<f64>()
        && secs_f.is_finite()
        && secs_f >= 0.0
    {
        return Some(Duration::from_secs_f64(secs_f));
    }
    None
}

/// Returns true if an error body describes a prompt/context token-limit failure.
pub fn is_context_overflow_message(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "prompt is too long",
        "too many tokens",
        "input is too long",
        "context window",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Returns true if an error body indicates a policy/safety refusal.
pub fn is_policy_refusal_message(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "content_policy",
        "content_filter",
        "content policy",
        "safety",
        "refused",
        "usage policy",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Returns true for HTTP status codes that are inherently transient and retryable.
pub fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}

/// Extracts a concise human-readable message from an OpenAI/Anthropic JSON error body
/// or falls back to the trimmed raw response body.
pub fn extract_error_summary(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(err_obj) = val.get("error")
        && let Some(msg) = err_obj.get("message").and_then(|v| v.as_str())
        && !msg.trim().is_empty()
    {
        return msg.trim().to_owned();
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "empty error response".to_owned()
    } else if trimmed.len() > 512 {
        let mut end = 512;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &trimmed[..end])
    } else {
        trimmed.to_owned()
    }
}

/// Classifies an HTTP status code, body, and optional `Retry-After` header into a
/// [`ProviderError`] plus retryability metadata.
pub fn classify_http_response(
    status: StatusCode,
    body: &str,
    retry_after_header: Option<&str>,
) -> HttpErrorClassification {
    let retry_after = parse_retry_after(retry_after_header);
    let summary = extract_error_summary(body);

    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE
    ) && is_context_overflow_message(body)
    {
        return HttpErrorClassification {
            error: ProviderError::ContextOverflow(format!("HTTP {status}: {summary}")),
            retryable: false,
            retry_after: None,
        };
    }

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return HttpErrorClassification {
            error: ProviderError::ContextOverflow(format!("HTTP {status}: {summary}")),
            retryable: false,
            retry_after: None,
        };
    }

    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return HttpErrorClassification {
            error: ProviderError::Refused(format!("HTTP {status}: {summary}")),
            retryable: false,
            retry_after: None,
        };
    }

    if status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
    {
        return HttpErrorClassification {
            error: ProviderError::Stream(format!("HTTP {status}: {summary}")),
            retryable: true,
            retry_after,
        };
    }

    if is_policy_refusal_message(body) || status.as_u16() == 451 {
        return HttpErrorClassification {
            error: ProviderError::Refused(format!("HTTP {status}: {summary}")),
            retryable: false,
            retry_after: None,
        };
    }

    HttpErrorClassification {
        error: ProviderError::Stream(format!("HTTP {status}: {summary}")),
        retryable: false,
        retry_after: None,
    }
}

fn body_has_any(body: &str, needles: &[&str]) -> bool {
    let lower = body.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

fn reason_from_status(status: StatusCode, body: &str) -> FailoverReason {
    let code = status.as_u16();
    if body_has_any(
        body,
        &[
            "insufficient_quota",
            "exceeded your current quota",
            "billing",
            "credit balance",
            "payment required",
            "spending limit",
        ],
    ) {
        return FailoverReason::Billing;
    }
    if is_context_overflow_message(body) {
        return FailoverReason::ContextOverflow;
    }
    if body_has_any(
        body,
        &[
            "image too large",
            "image_too_large",
            "image exceeds",
            "payload too large",
            "request entity too large",
        ],
    ) {
        return FailoverReason::PayloadTooLarge;
    }
    if is_policy_refusal_message(body)
        || body_has_any(body, &["data policy", "guardrail", "provider policy"])
    {
        return FailoverReason::ContentPolicy;
    }
    if body_has_any(
        body,
        &[
            "model_not_found",
            "model not found",
            "does not exist",
            "unknown model",
        ],
    ) {
        return FailoverReason::ModelNotFound;
    }

    match code {
        401 => FailoverReason::Auth,
        402 => FailoverReason::Billing,
        403 => FailoverReason::AuthPermanent,
        404 => FailoverReason::ModelNotFound,
        408 => FailoverReason::Timeout,
        409 | 422 => FailoverReason::FormatError,
        413 => FailoverReason::PayloadTooLarge,
        429 => FailoverReason::RateLimit,
        451 => FailoverReason::ContentPolicy,
        529 => FailoverReason::Overloaded,
        500..=599 => FailoverReason::ServerError,
        400 => FailoverReason::FormatError,
        _ => FailoverReason::Unknown,
    }
}

/// Classifies a provider failure into a [`FailoverReason`] with retry metadata.
pub fn classify_failover(
    status: StatusCode,
    body: &str,
    retry_after_header: Option<&str>,
) -> ClassifiedError {
    let retry_after = parse_retry_after(retry_after_header);
    let summary = extract_error_summary(body);
    let reason = reason_from_status(status, body);

    if reason == FailoverReason::ContextOverflow {
        return ClassifiedError {
            reason,
            error: ProviderError::ContextOverflow(format!("HTTP {status}: {summary}")),
            retryable: false,
            retry_after: None,
        };
    }
    if matches!(
        reason,
        FailoverReason::Auth
            | FailoverReason::AuthPermanent
            | FailoverReason::Billing
            | FailoverReason::ContentPolicy
    ) {
        return ClassifiedError {
            reason,
            error: ProviderError::Refused(format!("HTTP {status}: {summary}")),
            retryable: false,
            retry_after: None,
        };
    }

    ClassifiedError {
        reason,
        error: ProviderError::Stream(format!("HTTP {status}: {summary}")),
        retryable: reason.same_provider_retry(),
        retry_after: retry_after.map(|ra| ra.min(RETRY_AFTER_CAP)),
    }
}

/// Delay for attempt `attempt` of the unreachable-provider schedule: 2s doubling to 30s.
pub fn unreachable_delay(attempt: u32) -> Duration {
    let multiplier = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
    UNREACHABLE_BASE_DELAY
        .saturating_mul(multiplier)
        .min(UNREACHABLE_GAP_MAX)
}

/// Classifies an HTTP error response directly into a [`ProviderError`].
pub fn classify_http_error(
    status: StatusCode,
    body: &str,
    retry_after_header: Option<&str>,
) -> ProviderError {
    classify_http_response(status, body, retry_after_header).error
}

/// Builds a `reqwest::Client` preconfigured with `rustls` + `webpki-roots` so
/// TLS works cleanly under the workspace's `rustls-no-provider` feature.
pub(crate) fn build_http_client() -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(1800))
        .build()
        .unwrap_or_else(|err| {
            tracing::warn!(
                "failed to build configured reqwest client ({err}); falling back to default client"
            );
            reqwest::Client::new()
        })
}

/// Sends an HTTP POST request using `build_request`, retrying transient failures and
/// `429`/`5xx` responses according to `policy` while honoring `cancel` immediately via `tokio::select!`.
pub(crate) async fn send_with_retry<F>(
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    mut build_request: F,
) -> Result<reqwest::Response, ProviderError>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt = 0u32;
    let mut overloaded_attempts = 0u32;
    let mut timeout_attempts = 0u32;
    let unreachable_started = std::time::Instant::now();

    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }

        let send_fut = build_request().send();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            res = send_fut => res,
        };

        match response {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp) => {
                let status = resp.status();
                let retry_after_header = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);

                let body_fut = resp.text();
                let body = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    text = body_fut => text.unwrap_or_default(),
                };

                let classified = classify_failover(status, &body, retry_after_header.as_deref());

                let capped_out = match classified.reason {
                    FailoverReason::Overloaded => {
                        overloaded_attempts += 1;
                        overloaded_attempts > MAX_OVERLOADED_RETRIES
                    }
                    FailoverReason::Timeout => {
                        timeout_attempts += 1;
                        timeout_attempts > MAX_TIMEOUT_RETRIES
                    }
                    _ => false,
                };

                if !classified.retryable || attempt >= policy.max_retries || capped_out {
                    return Err(classified.error);
                }

                let delay = policy.delay_for_attempt(attempt, classified.retry_after);
                tracing::debug!(
                    %status,
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    "retrying transient provider HTTP failure"
                );
                attempt += 1;

                if !delay.is_zero() {
                    let sleep_started = tokio::time::Instant::now();
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    if sleep_overran(sleep_started.elapsed(), delay) {
                        tracing::warn!(
                            requested_ms = delay.as_millis() as u64,
                            "retry sleep overran (system sleep?); restarting backoff"
                        );
                        attempt = 0;
                        overloaded_attempts = 0;
                        timeout_attempts = 0;
                    }
                }
            }
            Err(err) => {
                if err.is_timeout() {
                    timeout_attempts += 1;
                }
                let retryable = err.is_connect() || err.is_timeout();
                let msg = format!("HTTP transport error: {err}");
                let window_exhausted =
                    err.is_connect() && unreachable_started.elapsed() >= UNREACHABLE_WINDOW;
                let capped_out = err.is_timeout() && timeout_attempts > MAX_TIMEOUT_RETRIES;
                if !retryable || attempt >= policy.max_retries || window_exhausted || capped_out {
                    return Err(ProviderError::Stream(msg));
                }

                let delay = if err.is_connect() && policy.max_retries > MAX_TIMEOUT_RETRIES {
                    unreachable_delay(attempt)
                } else {
                    policy.delay_for_attempt(attempt, None)
                };
                tracing::debug!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    error = %err,
                    "retrying transient transport error"
                );
                attempt += 1;

                if !delay.is_zero() {
                    let sleep_started = tokio::time::Instant::now();
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    if sleep_overran(sleep_started.elapsed(), delay) {
                        tracing::warn!(
                            requested_ms = delay.as_millis() as u64,
                            "retry sleep overran (system sleep?); restarting backoff"
                        );
                        attempt = 0;
                        overloaded_attempts = 0;
                        timeout_attempts = 0;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failover_reasons_cover_http_statuses_and_bodies() {
        let cases = [
            (
                StatusCode::UNAUTHORIZED,
                "invalid api key",
                FailoverReason::Auth,
            ),
            (
                StatusCode::FORBIDDEN,
                "forbidden",
                FailoverReason::AuthPermanent,
            ),
            (StatusCode::PAYMENT_REQUIRED, "", FailoverReason::Billing),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "slow down",
                FailoverReason::RateLimit,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "You exceeded your current quota: insufficient_quota",
                FailoverReason::Billing,
            ),
            (
                StatusCode::from_u16(529).unwrap(),
                "overloaded",
                FailoverReason::Overloaded,
            ),
            (
                StatusCode::BAD_GATEWAY,
                "bad gateway",
                FailoverReason::ServerError,
            ),
            (StatusCode::REQUEST_TIMEOUT, "", FailoverReason::Timeout),
            (
                StatusCode::BAD_REQUEST,
                "maximum context length exceeded",
                FailoverReason::ContextOverflow,
            ),
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "image too large",
                FailoverReason::PayloadTooLarge,
            ),
            (
                StatusCode::BAD_REQUEST,
                "blocked by content_policy",
                FailoverReason::ContentPolicy,
            ),
            (
                StatusCode::NOT_FOUND,
                r#"{"error":{"code":"model_not_found"}}"#,
                FailoverReason::ModelNotFound,
            ),
        ];
        for (status, body, want) in cases {
            assert_eq!(
                classify_failover(status, body, None).reason,
                want,
                "{status} {body}"
            );
        }
    }

    #[test]
    fn retry_decisions_follow_reason() {
        assert!(FailoverReason::RateLimit.same_provider_retry());
        assert!(FailoverReason::Overloaded.same_provider_retry());
        assert!(FailoverReason::Transport.same_provider_retry());
        assert!(FailoverReason::Auth.auth_refresh());
        assert!(FailoverReason::Billing.quarantine_provider());
        assert!(FailoverReason::ModelNotFound.quarantine_provider());
        assert!(FailoverReason::ContentPolicy.resend_cannot_help());
        assert!(FailoverReason::ContextOverflow.repair_request());
        assert!(!FailoverReason::FormatError.same_provider_retry());
    }

    #[test]
    fn quota_429_is_not_retried_while_rate_limit_429_is() {
        let quota = classify_failover(StatusCode::TOO_MANY_REQUESTS, "insufficient_quota", None);
        assert!(!quota.retryable);
        assert!(matches!(quota.error, ProviderError::Refused(_)));

        let limit = classify_failover(StatusCode::TOO_MANY_REQUESTS, "slow down", Some("3"));
        assert!(limit.retryable);
        assert_eq!(limit.retry_after, Some(Duration::from_secs(3)));
    }

    #[test]
    fn retry_after_is_capped_at_fifteen_minutes() {
        let policy = RetryPolicy::resilient();
        let classified =
            classify_failover(StatusCode::TOO_MANY_REQUESTS, "slow down", Some("86400"));
        assert_eq!(classified.retry_after, Some(RETRY_AFTER_CAP));
        assert_eq!(
            policy.delay_for_attempt(0, Some(Duration::from_secs(86400))),
            RETRY_AFTER_CAP.min(policy.max_delay)
        );
        let huge = RetryPolicy {
            max_delay: Duration::from_secs(86400),
            ..RetryPolicy::resilient()
        };
        assert_eq!(
            huge.delay_for_attempt(0, Some(Duration::from_secs(86400))),
            RETRY_AFTER_CAP
        );
    }

    #[test]
    fn unreachable_schedule_doubles_from_two_seconds_to_thirty() {
        let delays: Vec<u64> = (0..6)
            .map(|attempt| unreachable_delay(attempt).as_secs())
            .collect();
        assert_eq!(delays, vec![2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn resilient_policy_uses_named_defaults() {
        let policy = RetryPolicy::resilient();
        assert_eq!(policy.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(policy.base_delay, Duration::from_millis(BASE_DELAY_MS));
        assert!(policy.jitter);
    }
    #[test]
    fn sleep_overrun_detects_suspend_sized_gaps_only() {
        let requested = Duration::from_secs(1);
        assert!(!sleep_overran(Duration::from_secs(1), requested));
        assert!(!sleep_overran(Duration::from_secs(3), requested));
        assert!(sleep_overran(Duration::from_millis(3100), requested));
        assert!(sleep_overran(Duration::from_secs(600), requested));
        assert!(!sleep_overran(Duration::ZERO, Duration::ZERO));
    }
    #[test]
    fn output_limit_overflow_detection_and_shrink() {
        assert!(is_output_limit_overflow(
            "HTTP 400: max_tokens: 8192 > max context window; prompt is too long"
        ));
        assert!(is_output_limit_overflow(
            "context_length_exceeded: max_output_tokens must be <= 4096"
        ));
        assert!(!is_output_limit_overflow(
            "prompt is too long: 250000 tokens"
        ));
        assert!(!is_output_limit_overflow("max_tokens exceeded rate limit"));

        assert_eq!(shrink_output_tokens(8192), Some(4096));
        assert_eq!(shrink_output_tokens(2049), Some(1024));
        assert_eq!(shrink_output_tokens(1024), None);
        assert_eq!(shrink_output_tokens(500), None);
    }
    #[test]
    fn image_rejection_detection() {
        assert!(is_image_rejection_message(
            "HTTP 400: invalid image format in message 2"
        ));
        assert!(is_image_rejection_message(
            "image exceeds 5 MB maximum: image_too_large"
        ));
        assert!(is_image_rejection_message(
            "this model does not support image input"
        ));
        assert!(!is_image_rejection_message(
            "HTTP 400: invalid tool call id"
        ));
        assert!(!is_image_rejection_message("rate limit exceeded"));
    }
}
