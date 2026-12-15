//! Fail-closed cryptographic webhook verification and platform-to-channel
//! normalization adapters for Telegram, Slack, Discord, and generic HMAC webhooks.

use crate::channels::{ChannelKind, InboundMessage};
use http::{HeaderMap, header};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use vikram_kernel::now_ms;

const SHA256_BLOCK_BYTES: usize = 64;
const SLACK_REPLAY_WINDOW_SECS: u64 = 300;

/// Computes RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k0 = [0u8; SHA256_BLOCK_BYTES];
    if key.len() > SHA256_BLOCK_BYTES {
        let hashed = Sha256::digest(key);
        k0[..32].copy_from_slice(&hashed);
    } else {
        k0[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0u8; SHA256_BLOCK_BYTES];
    let mut opad = [0u8; SHA256_BLOCK_BYTES];
    for i in 0..SHA256_BLOCK_BYTES {
        ipad[i] = k0[i] ^ 0x36;
        opad[i] = k0[i] ^ 0x5c;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Computes lowercase hex-encoded RFC 2104 HMAC-SHA256.
pub fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    let digest = hmac_sha256(key, data);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Constant-time byte-slice equality check without early return on mismatch.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = u8::from(a.len() != b.len());
    for i in 0..max_len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

/// Platform webhook verification secrets loaded from environment or explicit config.
#[derive(Debug, Clone, Default)]
pub struct WebhookSecrets {
    pub telegram_secret_token: Option<String>,
    pub slack_signing_secret: Option<String>,
    pub discord_bearer_token: Option<String>,
    pub generic_hmac_secret: Option<String>,
}

impl WebhookSecrets {
    /// Loads non-empty webhook secrets from `VIKRAM_*` environment variables.
    pub fn from_env() -> Self {
        Self {
            telegram_secret_token: non_empty_env("VIKRAM_TELEGRAM_WEBHOOK_SECRET"),
            slack_signing_secret: non_empty_env("VIKRAM_SLACK_SIGNING_SECRET"),
            discord_bearer_token: non_empty_env("VIKRAM_DISCORD_WEBHOOK_TOKEN"),
            generic_hmac_secret: non_empty_env("VIKRAM_WEBHOOK_HMAC_SECRET"),
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Result of fail-closed inbound webhook verification and payload normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundWebhookOutcome {
    /// Handshake challenge payload to return immediately as `200 OK` JSON.
    Challenge(Value),
    /// Verified inbound message normalized for `ChannelRouter`.
    Route(InboundMessage),
    /// Authenticated but non-actionable event (e.g. bot self-message or status update).
    Ignored,
    /// Missing, unconfigured, expired, or invalid cryptographic authentication (`401`).
    Unauthorized(&'static str),
    /// Authenticated request whose JSON payload is malformed or missing required fields (`400`).
    BadRequest(String),
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn value_as_id_string(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        (!s.is_empty()).then(|| s.to_owned())
    } else if let Some(n) = val.as_i64() {
        Some(n.to_string())
    } else {
        val.as_u64().map(|n| n.to_string())
    }
}

/// Verifies a Telegram webhook request (`X-Telegram-Bot-Api-Secret-Token`) and extracts
/// `message` or `edited_message` updates into an `InboundMessage`.
pub fn verify_telegram_webhook(
    headers: &HeaderMap,
    raw_body: &[u8],
    secrets: &WebhookSecrets,
) -> InboundWebhookOutcome {
    let Some(expected) = secrets
        .telegram_secret_token
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return InboundWebhookOutcome::Unauthorized("telegram webhook secret not configured");
    };

    let Some(provided) = header_str(headers, "x-telegram-bot-api-secret-token") else {
        return InboundWebhookOutcome::Unauthorized("missing telegram secret token header");
    };
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return InboundWebhookOutcome::Unauthorized("invalid telegram secret token");
    }

    let payload: Value = match serde_json::from_slice(raw_body) {
        Ok(v) => v,
        Err(err) => return InboundWebhookOutcome::BadRequest(format!("invalid json body: {err}")),
    };

    let Some(msg_obj) = payload
        .get("message")
        .or_else(|| payload.get("edited_message"))
    else {
        return InboundWebhookOutcome::Ignored;
    };

    let Some(text) = msg_obj
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return InboundWebhookOutcome::Ignored;
    };

    let Some(chat_id) = msg_obj
        .get("chat")
        .and_then(|c| c.get("id"))
        .and_then(value_as_id_string)
    else {
        return InboundWebhookOutcome::BadRequest("missing telegram chat.id".to_owned());
    };

    let sender_id = msg_obj
        .get("from")
        .and_then(|from| {
            from.get("username")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| from.get("id").and_then(value_as_id_string))
        })
        .unwrap_or_else(|| chat_id.clone());

    let ts_ms = msg_obj
        .get("date")
        .and_then(|v| v.as_u64())
        .map(|secs| secs.saturating_mul(1000))
        .unwrap_or_else(now_ms);

    InboundWebhookOutcome::Route(InboundMessage {
        channel: ChannelKind::Telegram,
        sender_id,
        thread_id: chat_id,
        text: text.to_owned(),
        ts_ms,
    })
}

/// Verifies a Slack Events API request (`X-Slack-Request-Timestamp` within ±300s +
/// `X-Slack-Signature: v0=<hex>`) and handles `url_verification` or `event_callback`.
pub fn verify_slack_webhook(
    headers: &HeaderMap,
    raw_body: &[u8],
    secrets: &WebhookSecrets,
    now_secs: u64,
) -> InboundWebhookOutcome {
    let Some(secret) = secrets
        .slack_signing_secret
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return InboundWebhookOutcome::Unauthorized("slack signing secret not configured");
    };

    let Some(ts_raw) = header_str(headers, "x-slack-request-timestamp") else {
        return InboundWebhookOutcome::Unauthorized("missing slack request timestamp");
    };
    let Ok(ts) = ts_raw.trim().parse::<u64>() else {
        return InboundWebhookOutcome::Unauthorized("invalid slack request timestamp");
    };
    if now_secs.abs_diff(ts) > SLACK_REPLAY_WINDOW_SECS {
        return InboundWebhookOutcome::Unauthorized(
            "slack request timestamp outside replay window",
        );
    }

    let Some(sig_raw) = header_str(headers, "x-slack-signature") else {
        return InboundWebhookOutcome::Unauthorized("missing slack signature");
    };
    let Some(provided_hex) = sig_raw.strip_prefix("v0=") else {
        return InboundWebhookOutcome::Unauthorized("malformed slack signature");
    };

    let mut base = Vec::with_capacity(3 + ts_raw.len() + 1 + raw_body.len());
    base.extend_from_slice(b"v0:");
    base.extend_from_slice(ts_raw.as_bytes());
    base.push(b':');
    base.extend_from_slice(raw_body);

    let expected_hex = hmac_sha256_hex(secret.as_bytes(), &base);
    let provided_lower = provided_hex.to_ascii_lowercase();
    if !constant_time_eq(provided_lower.as_bytes(), expected_hex.as_bytes()) {
        return InboundWebhookOutcome::Unauthorized("invalid slack signature");
    }

    let payload: Value = match serde_json::from_slice(raw_body) {
        Ok(v) => v,
        Err(err) => return InboundWebhookOutcome::BadRequest(format!("invalid json body: {err}")),
    };

    match payload.get("type").and_then(|v| v.as_str()) {
        Some("url_verification") => {
            let Some(challenge) = payload.get("challenge").filter(|v| !v.is_null()).cloned() else {
                return InboundWebhookOutcome::BadRequest(
                    "missing slack url_verification challenge".to_owned(),
                );
            };
            InboundWebhookOutcome::Challenge(json!({ "challenge": challenge }))
        }
        Some("event_callback") => {
            let Some(event) = payload.get("event") else {
                return InboundWebhookOutcome::BadRequest("missing slack event".to_owned());
            };
            if event.get("bot_id").is_some_and(|v| !v.is_null())
                || event.get("subtype").and_then(|v| v.as_str()) == Some("bot_message")
            {
                return InboundWebhookOutcome::Ignored;
            }
            let event_type = event.get("type").and_then(|v| v.as_str());
            if !matches!(event_type, Some("message" | "app_mention")) {
                return InboundWebhookOutcome::Ignored;
            }
            let Some(text) = event
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            else {
                return InboundWebhookOutcome::Ignored;
            };
            let Some(channel_id) = event
                .get("channel")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return InboundWebhookOutcome::BadRequest("missing slack event.channel".to_owned());
            };
            let Some(user) = event
                .get("user")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return InboundWebhookOutcome::BadRequest("missing slack event.user".to_owned());
            };

            InboundWebhookOutcome::Route(InboundMessage {
                channel: ChannelKind::Slack,
                sender_id: user.to_owned(),
                thread_id: channel_id.to_owned(),
                text: text.to_owned(),
                ts_ms: now_ms(),
            })
        }
        _ => InboundWebhookOutcome::Ignored,
    }
}

/// Verifies a Discord webhook/interaction request (`Authorization: Bearer <token>` or
/// `X-Discord-Secret`) and handles PING (`type == 1`) or message/interaction routing.
pub fn verify_discord_webhook(
    headers: &HeaderMap,
    raw_body: &[u8],
    secrets: &WebhookSecrets,
) -> InboundWebhookOutcome {
    let Some(expected) = secrets
        .discord_bearer_token
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return InboundWebhookOutcome::Unauthorized("discord webhook token not configured");
    };

    let bearer_token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            (raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("bearer ")).then(|| &raw[7..])
        });
    let secret_header = header_str(headers, "x-discord-secret");

    let authorized = bearer_token
        .or(secret_header)
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()));
    if !authorized {
        return InboundWebhookOutcome::Unauthorized("invalid discord webhook token");
    }

    let payload: Value = match serde_json::from_slice(raw_body) {
        Ok(v) => v,
        Err(err) => return InboundWebhookOutcome::BadRequest(format!("invalid json body: {err}")),
    };

    if payload.get("type").and_then(|v| v.as_u64()) == Some(1) {
        return InboundWebhookOutcome::Challenge(json!({ "type": 1 }));
    }

    let is_bot = payload
        .pointer("/author/bot")
        .or_else(|| payload.pointer("/member/user/bot"))
        .or_else(|| payload.pointer("/user/bot"))
        .and_then(|v| v.as_bool())
        == Some(true);
    if is_bot {
        return InboundWebhookOutcome::Ignored;
    }

    let extracted_text = payload
        .pointer("/data/options/0/value")
        .and_then(value_as_text)
        .or_else(|| {
            payload
                .pointer("/data/content")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .or_else(|| {
            payload
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        });

    let Some(text) = extracted_text else {
        return InboundWebhookOutcome::BadRequest(
            "missing discord message content or interaction option value".to_owned(),
        );
    };
    if text.trim().is_empty() {
        return InboundWebhookOutcome::Ignored;
    }

    let channel_id = payload
        .get("channel_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            payload
                .pointer("/channel/id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            payload
                .get("guild_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("default")
        .to_owned();

    let sender_id = [
        "/member/user/username",
        "/member/user/id",
        "/user/username",
        "/user/id",
        "/author/username",
        "/author/id",
    ]
    .into_iter()
    .find_map(|ptr| payload.pointer(ptr).and_then(value_as_id_string))
    .unwrap_or_else(|| "discord-user".to_owned());

    InboundWebhookOutcome::Route(InboundMessage {
        channel: ChannelKind::Discord,
        sender_id,
        thread_id: channel_id,
        text,
        ts_ms: now_ms(),
    })
}

fn value_as_text(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        Some(s.to_owned())
    } else if let Some(n) = val.as_i64() {
        Some(n.to_string())
    } else if let Some(u) = val.as_u64() {
        Some(u.to_string())
    } else if let Some(f) = val.as_f64() {
        Some(f.to_string())
    } else {
        val.as_bool().map(|b| b.to_string())
    }
}

#[derive(Debug, Deserialize)]
struct GenericWebhookPayload {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    sender_id: Option<String>,
    #[serde(default)]
    sender: Option<String>,
    text: String,
    #[serde(default)]
    peer_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    ts_ms: Option<u64>,
}

/// Verifies a generic HMAC-SHA256 webhook (`X-Vikram-Signature: sha256=<hex>`) and
/// parses `{ channel, sender_id / sender, text, peer_id? }` into an `InboundMessage`.
pub fn verify_generic_webhook(
    headers: &HeaderMap,
    raw_body: &[u8],
    secrets: &WebhookSecrets,
) -> InboundWebhookOutcome {
    let Some(secret) = secrets
        .generic_hmac_secret
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return InboundWebhookOutcome::Unauthorized("generic webhook hmac secret not configured");
    };

    let Some(sig_raw) = header_str(headers, "x-vikram-signature") else {
        return InboundWebhookOutcome::Unauthorized("missing X-Vikram-Signature header");
    };
    let Some(provided_hex) = sig_raw
        .strip_prefix("sha256=")
        .or_else(|| sig_raw.strip_prefix("SHA256="))
    else {
        return InboundWebhookOutcome::Unauthorized("malformed X-Vikram-Signature header");
    };

    let expected_hex = hmac_sha256_hex(secret.as_bytes(), raw_body);
    let provided_lower = provided_hex.to_ascii_lowercase();
    if !constant_time_eq(provided_lower.as_bytes(), expected_hex.as_bytes()) {
        return InboundWebhookOutcome::Unauthorized("invalid X-Vikram-Signature");
    }

    let payload: GenericWebhookPayload = match serde_json::from_slice(raw_body) {
        Ok(v) => v,
        Err(err) => return InboundWebhookOutcome::BadRequest(format!("invalid json body: {err}")),
    };

    if payload.text.trim().is_empty() {
        return InboundWebhookOutcome::BadRequest(
            "inbound message text cannot be empty".to_owned(),
        );
    }

    let Some(sender_id) = payload
        .sender_id
        .or(payload.sender)
        .filter(|s| !s.trim().is_empty())
    else {
        return InboundWebhookOutcome::BadRequest("missing sender_id or sender".to_owned());
    };

    let channel = parse_channel_kind(payload.channel.as_deref());
    let thread_id = payload
        .thread_id
        .or(payload.peer_id)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "default".to_owned());

    InboundWebhookOutcome::Route(InboundMessage {
        channel,
        sender_id,
        thread_id,
        text: payload.text,
        ts_ms: payload.ts_ms.unwrap_or_else(now_ms),
    })
}

fn parse_channel_kind(raw: Option<&str>) -> ChannelKind {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("webhook") => ChannelKind::Webhook,
        Some("telegram") => ChannelKind::Telegram,
        Some("discord") => ChannelKind::Discord,
        Some("slack") => ChannelKind::Slack,
        Some("matrix") => ChannelKind::Matrix,
        Some("whatsapp") => ChannelKind::WhatsApp,
        Some(other) => ChannelKind::Custom(other.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn rfc4231_hmac_sha256_test_vectors() {
        // RFC 4231 Test Case 1
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // RFC 4231 Test Case 2
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6 (key > 64-byte block size)
        assert_eq!(
            hmac_sha256_hex(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn constant_time_eq_checks_content_and_length() {
        assert!(constant_time_eq(b"secret-123", b"secret-123"));
        assert!(!constant_time_eq(b"secret-123", b"secret-124"));
        assert!(!constant_time_eq(b"secret-123", b"secret-1234"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn telegram_secret_token_and_update_parsing() {
        let body = br#"{"message":{"chat":{"id":98765},"from":{"id":42,"username":"alice"},"date":1700000000,"text":"ping vikram"}}"#;
        let secrets = WebhookSecrets {
            telegram_secret_token: Some("tg-secret".to_owned()),
            ..Default::default()
        };

        // Missing header fails closed
        let empty_headers = HeaderMap::new();
        assert!(matches!(
            verify_telegram_webhook(&empty_headers, body, &secrets),
            InboundWebhookOutcome::Unauthorized(_)
        ));

        // Unconfigured secret fails closed
        assert!(matches!(
            verify_telegram_webhook(&empty_headers, body, &WebhookSecrets::default()),
            InboundWebhookOutcome::Unauthorized(_)
        ));

        // Wrong secret fails
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(
            "X-Telegram-Bot-Api-Secret-Token",
            HeaderValue::from_static("wrong"),
        );
        assert!(matches!(
            verify_telegram_webhook(&bad_headers, body, &secrets),
            InboundWebhookOutcome::Unauthorized(_)
        ));

        // Valid secret routes message
        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(
            "X-Telegram-Bot-Api-Secret-Token",
            HeaderValue::from_static("tg-secret"),
        );
        let outcome = verify_telegram_webhook(&ok_headers, body, &secrets);
        assert_eq!(
            outcome,
            InboundWebhookOutcome::Route(InboundMessage {
                channel: ChannelKind::Telegram,
                sender_id: "alice".to_owned(),
                thread_id: "98765".to_owned(),
                text: "ping vikram".to_owned(),
                ts_ms: 1_700_000_000_000,
            })
        );
    }

    #[test]
    fn slack_replay_rejection_and_echo_loop_ignore() {
        let secrets = WebhookSecrets {
            slack_signing_secret: Some("slack-secret".to_owned()),
            ..Default::default()
        };
        let now_secs = 1_700_000_500u64;

        let bot_event = br#"{"type":"event_callback","event":{"type":"message","bot_id":"B123","channel":"C1","text":"echo"}}"#;
        let stale_ts = (now_secs - 301).to_string();
        let stale_sig = format!(
            "v0={}",
            hmac_sha256_hex(
                b"slack-secret",
                format!("v0:{stale_ts}:{}", std::str::from_utf8(bot_event).unwrap()).as_bytes(),
            )
        );
        let mut stale_headers = HeaderMap::new();
        stale_headers.insert(
            "X-Slack-Request-Timestamp",
            HeaderValue::from_str(&stale_ts).unwrap(),
        );
        stale_headers.insert(
            "X-Slack-Signature",
            HeaderValue::from_str(&stale_sig).unwrap(),
        );
        assert!(matches!(
            verify_slack_webhook(&stale_headers, bot_event, &secrets, now_secs),
            InboundWebhookOutcome::Unauthorized(_)
        ));

        // Fresh timestamp with bot_id is ignored cleanly to prevent echo loops
        let fresh_ts = (now_secs - 10).to_string();
        let fresh_sig = format!(
            "v0={}",
            hmac_sha256_hex(
                b"slack-secret",
                format!("v0:{fresh_ts}:{}", std::str::from_utf8(bot_event).unwrap()).as_bytes(),
            )
        );
        let mut fresh_headers = HeaderMap::new();
        fresh_headers.insert(
            "X-Slack-Request-Timestamp",
            HeaderValue::from_str(&fresh_ts).unwrap(),
        );
        fresh_headers.insert(
            "X-Slack-Signature",
            HeaderValue::from_str(&fresh_sig).unwrap(),
        );
        assert_eq!(
            verify_slack_webhook(&fresh_headers, bot_event, &secrets, now_secs),
            InboundWebhookOutcome::Ignored
        );
    }

    #[test]
    fn discord_ping_challenge_and_auth() {
        let secrets = WebhookSecrets {
            discord_bearer_token: Some("disc-token".to_owned()),
            ..Default::default()
        };
        let ping_body = br#"{"type":1}"#;

        assert!(matches!(
            verify_discord_webhook(&HeaderMap::new(), ping_body, &secrets),
            InboundWebhookOutcome::Unauthorized(_)
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer disc-token"),
        );
        assert_eq!(
            verify_discord_webhook(&headers, ping_body, &secrets),
            InboundWebhookOutcome::Challenge(json!({ "type": 1 }))
        );
    }
}
