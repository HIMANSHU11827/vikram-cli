//! Retry policy, HTTP error / context-overflow classification, and shared HTTP client helpers.

use reqwest::StatusCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use vikram_loop::ProviderError;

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

    /// Computes the backoff delay for zero-based `attempt`, honoring an explicit
    /// server-provided `Retry-After` duration when present.
    pub fn delay_for_attempt(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(ra) = retry_after {
            return ra.min(self.max_delay);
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
        return Duration::try_from_secs_f64(secs_f).ok();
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

/// Classifies an HTTP error response directly into a [`ProviderError`].
pub fn classify_http_error(
    status: StatusCode,
    body: &str,
    retry_after_header: Option<&str>,
) -> ProviderError {
    classify_http_response(status, body, retry_after_header).error
}

/// Classifies a `reqwest` transport failure into a concise offline-friendly
/// [`ProviderError::Network`]. Raw transport details are logged by the caller
/// instead of leaking into the user-facing error.
pub(crate) fn classify_transport_error(err: reqwest::Error) -> ProviderError {
    let detail = if err.is_timeout() {
        "connection timed out"
    } else if err.is_connect() {
        "could not connect to the provider"
    } else if err.is_request() {
        "request to the provider failed"
    } else {
        "connection failed"
    };
    tracing::debug!(error = %err, "provider transport failure");
    ProviderError::Network(detail.to_owned())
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

                let classified =
                    classify_http_response(status, &body, retry_after_header.as_deref());

                if !classified.retryable || attempt >= policy.max_retries {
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
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
            Err(err) => {
                let retryable = err.is_connect() || err.is_timeout();
                let retry_summary = format!("{err}");
                if !retryable || attempt >= policy.max_retries {
                    return Err(classify_transport_error(err));
                }

                let delay = policy.delay_for_attempt(attempt, None);
                tracing::debug!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    error = %retry_summary,
                    "retrying transient transport error"
                );
                attempt += 1;

                if !delay.is_zero() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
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
    fn parse_retry_after_handles_overflow_without_panicking() {
        assert_eq!(parse_retry_after(Some("1e30")), None);
        assert_eq!(parse_retry_after(Some("-1.5")), None);
        assert_eq!(parse_retry_after(Some("NaN")), None);
        assert_eq!(
            parse_retry_after(Some("2.5")),
            Some(Duration::from_secs_f64(2.5))
        );
    }
}
