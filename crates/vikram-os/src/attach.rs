//! Gateway v2 attach client: URL normalization, optional Bearer auth, and health/status probe.

use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Client, StatusCode, Url};
use vikram_kernel::protocol::{DeliveryMode, Op, Submission};

use crate::runtime::{OsError, Result};

/// Environment variable supplying the optional Gateway v2 Bearer token.
pub const GATEWAY_TOKEN_ENV: &str = "VIKRAM_GATEWAY_TOKEN";

/// Default HTTP timeout when probing a Gateway v2 instance for `--attach`.
const ATTACH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Normalized Gateway v2 attach target and optional `Authorization` header value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayAttachTarget {
    pub base_url: String,
    pub status_url: String,
    pub healthz_url: String,
    pub auth_header: Option<String>,
}

/// Result of probing a running Gateway v2 instance via `--attach`.
#[derive(Debug, Clone)]
pub struct GatewayAttachReport {
    pub base_url: String,
    pub endpoint: String,
    pub status_code: u16,
    pub body_json: Option<serde_json::Value>,
}

/// Reads the optional Gateway v2 Bearer token from `VIKRAM_GATEWAY_TOKEN`.
pub fn gateway_token_from_env() -> Option<String> {
    std::env::var(GATEWAY_TOKEN_ENV)
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
}

/// Validates and normalizes a Gateway v2 base URL (no trailing slash).
pub fn normalize_gateway_url(raw_url: &str) -> Result<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(OsError::Config(
            "gateway --attach URL must not be empty".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|err| OsError::Config(format!("invalid --attach URL `{trimmed}`: {err}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(OsError::Config(format!(
                "unsupported --attach URL scheme `{other}` (expected http or https)"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(OsError::Config(format!(
            "invalid --attach URL `{trimmed}`: missing host"
        )));
    }

    Ok(trimmed.trim_end_matches('/').to_owned())
}

/// Constructs a full Gateway v2 endpoint URL from a base URL and relative path.
pub fn build_gateway_attach_url(base_url: &str, path: &str) -> Result<String> {
    let normalized = normalize_gateway_url(base_url)?;
    let suffix = path.trim();
    if suffix.is_empty() || suffix == "/" {
        return Ok(normalized);
    }
    if suffix.starts_with('/') {
        Ok(format!("{normalized}{suffix}"))
    } else {
        Ok(format!("{normalized}/{suffix}"))
    }
}

/// Builds an `Authorization: Bearer <token>` header value when a non-empty token is provided.
pub fn build_gateway_auth_header(token: Option<&str>) -> Result<Option<String>> {
    let Some(trimmed) = token.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let header_value = format!("Bearer {trimmed}");
    HeaderValue::from_str(&header_value).map_err(|err| {
        OsError::Config(format!(
            "invalid {GATEWAY_TOKEN_ENV} value for HTTP Authorization header: {err}"
        ))
    })?;
    Ok(Some(header_value))
}

/// Prepares normalized `/v2/status`, `/healthz`, and optional Bearer auth header for `--attach`.
pub fn prepare_gateway_attach(raw_url: &str, token: Option<&str>) -> Result<GatewayAttachTarget> {
    let base_url = normalize_gateway_url(raw_url)?;
    let status_url = build_gateway_attach_url(&base_url, "/v2/status")?;
    let healthz_url = build_gateway_attach_url(&base_url, "/healthz")?;
    let auth_header = build_gateway_auth_header(token)?;
    Ok(GatewayAttachTarget {
        base_url,
        status_url,
        healthz_url,
        auth_header,
    })
}

async fn send_probe(
    client: &Client,
    url: &str,
    auth_header: Option<&str>,
) -> std::result::Result<(StatusCode, String), reqwest::Error> {
    let mut req = client.get(url);
    if let Some(auth) = auth_header {
        req = req.header(AUTHORIZATION, auth);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    Ok((status, body))
}

/// Probes `/v2/status` (falling back to `/healthz` only on 404) with optional Bearer auth.
pub async fn probe_gateway(target: &GatewayAttachTarget) -> Result<GatewayAttachReport> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::builder()
        .timeout(ATTACH_PROBE_TIMEOUT)
        .build()
        .map_err(|err| OsError::Config(format!("failed to build HTTP client: {err}")))?;

    let (status, body) = send_probe(&client, &target.status_url, target.auth_header.as_deref())
        .await
        .map_err(|err| {
            OsError::Config(format!(
                "failed to reach gateway at `{}`: {err}",
                target.status_url
            ))
        })?;

    let (endpoint, final_status, final_body) = if status == StatusCode::NOT_FOUND {
        let (hz_status, hz_body) =
            send_probe(&client, &target.healthz_url, target.auth_header.as_deref())
                .await
                .map_err(|err| {
                    OsError::Config(format!(
                        "failed to reach gateway at `{}`: {err}",
                        target.healthz_url
                    ))
                })?;
        (target.healthz_url.clone(), hz_status, hz_body)
    } else {
        (target.status_url.clone(), status, body)
    };

    if matches!(
        final_status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(OsError::Config(format!(
            "gateway at `{endpoint}` rejected authentication ({final_status}); \
             set or verify {GATEWAY_TOKEN_ENV}"
        )));
    }

    if !final_status.is_success() {
        return Err(OsError::Config(format!(
            "gateway at `{endpoint}` returned HTTP {final_status}"
        )));
    }

    let body_json = serde_json::from_str::<serde_json::Value>(&final_body).ok();
    Ok(GatewayAttachReport {
        base_url: target.base_url.clone(),
        endpoint,
        status_code: final_status.as_u16(),
        body_json,
    })
}

/// Constructs the Gateway v2 `POST /v2/submit` endpoint URL from a base URL.
pub fn build_gateway_submit_url(base_url: &str) -> String {
    format!("{}/v2/submit", base_url.trim().trim_end_matches('/'))
}

/// Constructs the Gateway v2 `GET /v2/events` SSE endpoint URL from a base URL
/// and an optional `session_id` query filter.
pub fn build_gateway_events_url(base_url: &str, session_id: Option<&str>) -> String {
    let base = format!("{}/v2/events", base_url.trim().trim_end_matches('/'));
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return base;
    };
    if let Ok(mut url) = Url::parse(&base) {
        url.query_pairs_mut().append_pair("session_id", sid);
        url.to_string()
    } else {
        format!("{base}?session_id={sid}")
    }
}

/// Parses a single SSE `data:` line into a JSON value, returning `None` for
/// non-data lines, empty payloads, or non-JSON payloads.
pub fn parse_sse_data_line(line: &str) -> Option<serde_json::Value> {
    let payload = line.trim().strip_prefix("data:")?.trim();
    if payload.is_empty() {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(payload).ok()
}

/// Submits a user text prompt to a running Gateway v2 instance via `POST /v2/submit`.
pub async fn submit_text_to_gateway(
    target: &GatewayAttachTarget,
    session_id: &str,
    text: &str,
) -> Result<serde_json::Value> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::builder()
        .timeout(ATTACH_PROBE_TIMEOUT)
        .build()
        .map_err(|err| OsError::Config(format!("failed to build HTTP client: {err}")))?;

    let url = build_gateway_submit_url(&target.base_url);
    let submission = Submission {
        id: format!("attach-{}", uuid::Uuid::new_v4()),
        session_id: session_id.to_owned(),
        epoch: 0,
        lease: None,
        op: Op::UserPrompt {
            text: text.to_owned(),
            delivery: DeliveryMode::Queue,
        },
    };

    let mut req = client.post(&url).json(&submission);
    if let Some(auth) = target.auth_header.as_deref() {
        req = req.header(AUTHORIZATION, auth);
    }

    let resp = req
        .send()
        .await
        .map_err(|err| OsError::Config(format!("failed to submit to gateway at `{url}`: {err}")))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();

    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(OsError::Config(format!(
            "gateway at `{url}` rejected authentication ({status}); \
             set or verify {GATEWAY_TOKEN_ENV}"
        )));
    }

    if !status.is_success() {
        return Err(OsError::Config(format!(
            "gateway at `{url}` returned HTTP {status}: {body}"
        )));
    }

    serde_json::from_str::<serde_json::Value>(&body).map_err(|err| {
        OsError::Config(format!(
            "gateway at `{url}` returned invalid JSON ({status}): {err}"
        ))
    })
}

/// Attaches to a running Gateway v2 instance, verifies reachability/auth, and prints status.
pub async fn attach_and_report(raw_url: &str) -> Result<()> {
    let token = gateway_token_from_env();
    let target = prepare_gateway_attach(raw_url, token.as_deref())?;
    let report = probe_gateway(&target).await?;
    println!(
        "attached to gateway at {} ({}, HTTP {})",
        report.base_url, report.endpoint, report.status_code
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use vikram_gateway_v2::{GatewayAuth, GatewayServer};
    use vikram_loop::{CompletionRequest, Provider, ProviderError, ProviderStream};

    struct DummyProvider;

    #[async_trait::async_trait]
    impl Provider for DummyProvider {
        async fn stream(
            &self,
            _req: CompletionRequest,
            _cancel: CancellationToken,
        ) -> std::result::Result<ProviderStream, ProviderError> {
            Err(ProviderError::Stream("unused in attach test".to_owned()))
        }
    }

    #[test]
    fn prepare_gateway_attach_normalizes_url_and_builds_bearer_header() {
        let target = prepare_gateway_attach("  http://127.0.0.1:7720///  ", Some("  secret-123  "))
            .expect("valid attach target");
        assert_eq!(target.base_url, "http://127.0.0.1:7720");
        assert_eq!(target.status_url, "http://127.0.0.1:7720/v2/status");
        assert_eq!(target.healthz_url, "http://127.0.0.1:7720/healthz");
        assert_eq!(target.auth_header.as_deref(), Some("Bearer secret-123"));
    }

    #[test]
    fn build_gateway_attach_url_handles_subpath_and_slashes() {
        let url = build_gateway_attach_url("https://gw.example.com/api/", "v2/status")
            .expect("subpath url");
        assert_eq!(url, "https://gw.example.com/api/v2/status");

        let ipv6 = build_gateway_attach_url("http://[::1]:7720/", "/healthz").expect("ipv6 url");
        assert_eq!(ipv6, "http://[::1]:7720/healthz");
    }

    #[test]
    fn normalize_gateway_url_rejects_empty_and_non_http_schemes() {
        assert!(normalize_gateway_url("   ").is_err());
        assert!(normalize_gateway_url("ws://127.0.0.1:7720").is_err());
        assert!(normalize_gateway_url("127.0.0.1:7720").is_err());
    }

    #[test]
    fn build_gateway_auth_header_treats_blank_as_none_and_rejects_newlines() {
        assert_eq!(build_gateway_auth_header(None).unwrap(), None);
        assert_eq!(build_gateway_auth_header(Some("   ")).unwrap(), None);
        assert!(build_gateway_auth_header(Some("bad\ntoken")).is_err());
    }

    #[tokio::test]
    async fn probe_gateway_validates_bearer_auth_against_gateway_v2_status() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).expect("ws dir");
        let data_dir = tmp.path().join("data");

        let app = crate::app::VikramOsApp::open(
            &ws,
            &data_dir,
            std::sync::Arc::new(DummyProvider),
            vikram_sandbox::SandboxProfile::Off,
        )
        .await
        .expect("open app");

        let gw_state = app.gateway_state.clone().with_auth(GatewayAuth {
            bearer_token: Some("attach-test-token".to_owned()),
            allow_unauthenticated_loopback: false,
        });
        let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), gw_state)
            .await
            .expect("bind gateway");
        let base_url = format!("http://{}", handle.local_addr());

        // Missing token -> rejected with auth error.
        let no_auth = prepare_gateway_attach(&base_url, None).unwrap();
        let err = probe_gateway(&no_auth).await.unwrap_err().to_string();
        assert!(err.contains(GATEWAY_TOKEN_ENV), "unexpected error: {err}");

        // Wrong token -> rejected with auth error.
        let bad_auth = prepare_gateway_attach(&base_url, Some("wrong-token")).unwrap();
        let err = probe_gateway(&bad_auth).await.unwrap_err().to_string();
        assert!(err.contains(GATEWAY_TOKEN_ENV), "unexpected error: {err}");

        // Correct token -> /v2/status succeeds.
        let good_auth = prepare_gateway_attach(&base_url, Some("attach-test-token")).unwrap();
        let report = probe_gateway(&good_auth).await.expect("probe succeeds");
        assert_eq!(report.status_code, 200);
        assert_eq!(report.endpoint, format!("{base_url}/v2/status"));
        assert!(report.body_json.is_some());

        handle.shutdown().await;
        app.shutdown().await;
    }

    #[tokio::test]
    async fn probe_gateway_falls_back_to_healthz_on_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.expect("read");
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /v2/status ") {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if req.starts_with("GET /healthz ") {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                } else {
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let target = prepare_gateway_attach(&format!("http://{addr}"), None).unwrap();
        let report = probe_gateway(&target).await.expect("healthz fallback");
        assert_eq!(report.status_code, 200);
        assert_eq!(report.endpoint, format!("http://{addr}/healthz"));
        assert_eq!(report.body_json, Some(serde_json::json!({"ok": true})));

        server.await.expect("server task");
    }

    #[test]
    fn build_gateway_submit_and_events_urls_normalize_slashes_and_session_query() {
        assert_eq!(
            build_gateway_submit_url("http://127.0.0.1:7720///"),
            "http://127.0.0.1:7720/v2/submit"
        );
        assert_eq!(
            build_gateway_events_url("http://127.0.0.1:7720/", None),
            "http://127.0.0.1:7720/v2/events"
        );
        assert_eq!(
            build_gateway_events_url("http://127.0.0.1:7720", Some("   ")),
            "http://127.0.0.1:7720/v2/events"
        );
        assert_eq!(
            build_gateway_events_url("http://127.0.0.1:7720/", Some("ses-123")),
            "http://127.0.0.1:7720/v2/events?session_id=ses-123"
        );
        assert_eq!(
            build_gateway_events_url("http://127.0.0.1:7720", Some("chan:telegram:t-1")),
            "http://127.0.0.1:7720/v2/events?session_id=chan%3Atelegram%3At-1"
        );
    }

    #[test]
    fn parse_sse_data_line_extracts_json_and_ignores_other_lines() {
        assert_eq!(
            parse_sse_data_line("data: {\"type\":\"TurnStarted\",\"seq\":1}"),
            Some(serde_json::json!({"type": "TurnStarted", "seq": 1}))
        );
        assert_eq!(
            parse_sse_data_line("data:{\"ok\":true}\r"),
            Some(serde_json::json!({"ok": true}))
        );
        assert_eq!(parse_sse_data_line("event: message"), None);
        assert_eq!(parse_sse_data_line(": keepalive"), None);
        assert_eq!(parse_sse_data_line(""), None);
        assert_eq!(parse_sse_data_line("data:   "), None);
        assert_eq!(parse_sse_data_line("data: [DONE]"), None);
    }

    #[tokio::test]
    async fn submit_text_to_gateway_posts_submission_and_receives_202() {
        use std::sync::Arc;
        use vikram_gateway_v2::GatewayState;
        use vikram_kernel::EventBus;
        use vikram_kernel::belief::{BeliefSnapshot, SharedBeliefStore};
        use vikram_kernel::capability::CapabilityLease;
        use vikram_kernel::store::KernelStore;
        use vikram_loop::ToolRegistry;

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = KernelStore::open(tmp.path().join("kernel.db"))
            .await
            .expect("open kernel store");
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
        let registry = Arc::new(ToolRegistry::with_builtins());
        let (submit_tx, mut submit_rx) = tokio::sync::mpsc::channel(16);
        let root_lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![tmp.path().to_path_buf()], true, 3);

        let gw_state = GatewayState::new(
            bus,
            belief,
            store,
            registry,
            submit_tx,
            root_lease,
            tmp.path().to_path_buf(),
        )
        .with_auth(GatewayAuth {
            bearer_token: Some("submit-test-token".to_owned()),
            allow_unauthenticated_loopback: false,
        });

        let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), gw_state)
            .await
            .expect("bind gateway");
        let base_url = format!("http://{}", handle.local_addr());

        // Missing auth -> rejected.
        let unauthed = prepare_gateway_attach(&base_url, None).unwrap();
        let err = submit_text_to_gateway(&unauthed, "ses-attach", "hello")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(GATEWAY_TOKEN_ENV), "unexpected error: {err}");

        // Valid auth -> 202 Accepted and submit_rx receives Submission.
        let authed = prepare_gateway_attach(&base_url, Some("submit-test-token")).unwrap();
        let resp = submit_text_to_gateway(&authed, "ses-attach", "hello gateway")
            .await
            .expect("submit succeeds");
        assert_eq!(resp["accepted"], serde_json::json!(true));
        assert_eq!(resp["session_id"], serde_json::json!("ses-attach"));

        let received = submit_rx.recv().await.expect("submission received");
        assert_eq!(received.session_id, "ses-attach");
        assert_eq!(
            received.op,
            Op::UserPrompt {
                text: "hello gateway".to_owned(),
                delivery: DeliveryMode::Queue,
            }
        );

        handle.shutdown().await;
    }
}
