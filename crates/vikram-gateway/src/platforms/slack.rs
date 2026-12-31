//! Slack adapter — the Slack Web API (`auth.test`, `chat.postMessage`, `chat.update`,
//! `chat.delete`, `conversations.info`, `reactions.add`, `reactions.remove`, the native streaming
//! `chat.startStream` / `chat.appendStream` / `chat.stopStream` trio).
//!
//! Port of hermes-agent `plugins/platforms/slack/adapter.py`: bot authentication, chunked posting,
//! markdown → mrkdwn normalization, edit/delete, thread replies, channel metadata, outbound media
//! uploads, outbound reactions, native draft streaming, signed Events API webhook parsing and
//! Socket Mode inbound event delivery.
//!
//! Outbound Block Kit *payloads* are in scope: [`PlatformAdapter::send_card`] posts a caller-built
//! `blocks` array with `chat.postMessage`, exactly the argument pair `_post_interactive_blocks`
//! sends (adapter.py:4910-4921), deriving a `text` fallback from the card when the caller gave none.
//!
//! **Inbound transport:** configure Socket Mode with [`SlackAdapter::with_app_token`] (the host
//! resolves `SLACK_APP_TOKEN`, including `$VIKRAM_HOME/.env`). [`PlatformAdapter::connect`] then
//! authenticates with `auth.test`, obtains a fresh websocket URL from `apps.connections.open`
//! using that app-level token, dials it through [`crate::socket::WsSocket`], and
//! [`SlackAdapter::next_event`] delivers normalized [`MessageEvent`]s after acknowledging every
//! Socket Mode envelope. Without an app token the adapter stays in signed Events API webhook mode:
//! [`SlackAdapter::parse_webhook`], [`SlackAdapter::verify_webhook`] and
//! [`SlackAdapter::webhook_challenge`] are unchanged.
//!
//! Wire facts this module encodes:
//!
//! - Slack answers **HTTP 200 even for failures**; the truth is the `ok` field of the JSON
//!   envelope, so every call is judged by `ok` first and only then by the status code.
//! - `retry_after` arrives as a `Retry-After` header, which the transport already parses into
//!   [`HttpResponse::retry_after`].
//! - `text` is mrkdwn, so standard markdown is rewritten by [`markdown_to_slack`] first.
//! - Socket Mode envelopes are acknowledged by `envelope_id`; a redelivery after reconnect is
//!   deduplicated per workspace and event timestamp for an hour (matching Hermes' default), and
//!   the bot's own messages are ignored so the loop cannot answer itself.
//!
//! Outbound media follows Slack's **external upload** flow —
//! `files.getUploadURLExternal` → `POST` to the returned URL → `files.completeUploadExternal` —
//! which is what hermes' `files_upload_v2` call is (adapter.py:2931-2933, 6627-6632) and what the
//! slack-sdk helper implements internally (`files_upload_v2`,
//! slack_sdk/web/async_client.py:4637-4698). The upload POST is the one call in this module judged
//! by its **status code**, not by an `ok` envelope: Slack answers it with a plain-text receipt
//! such as `OK - 12`.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::event::MessageEvent;
use crate::helpers::{codepoint_len, sanitize_part_token, truncate_message};
use crate::media_fetch::{MediaFetchLimits, fetch_media_bytes};
use crate::platform::{
    ChatInfo, MediaKind, MediaSource, OutboundMedia, PlatformAdapter, SendResult,
};
use crate::socket::{SharedLineSocket, SocketError, WsSocket};
use crate::transport::{HttpRequest, HttpResponse, SharedTransport};

/// Base URL of the Slack Web API.
pub const SLACK_API_BASE: &str = "https://slack.com/api";

/// Largest file one upload may carry: 20 MiB.
///
/// hermes states the same ceiling while triaging files ("Slack's bot upload cap is 20 MB",
/// adapter.py:4832-4833); its outbound path has no check of its own and lets Slack reject
/// oversized uploads with `file_upload_size_restricted`. The port refuses locally instead, so an
/// oversized payload never reaches the wire (and never pays for a `files.getUploadURLExternal`
/// round trip that is then thrown away).
pub const SLACK_MAX_UPLOAD_BYTES: usize = 20 * 1024 * 1024;

/// Character budget for one `chat.postMessage` / `chat.update` call.
///
/// Slack accepts roughly 40,000 characters; hermes splits at 39,000 (`MAX_MESSAGE_LENGTH`,
/// adapter.py:1004) to keep a margin. Over-cap edits edit the first chunk and post the remaining
/// chunks as continuation messages instead of silently truncating the text.
pub const SLACK_MAX_MESSAGE_LENGTH: usize = 39_000;

/// Default Socket Mode redelivery dedup window (Hermes `_slack_dedup_ttl_seconds`, 3600 s).
pub const SLACK_DEDUP_TTL_SECONDS: u64 = 3600;

/// Maximum number of Socket Mode delivery keys retained for deduplication.
const SLACK_DEDUP_CAPACITY: usize = 4096;

/// Idle wait before [`SlackAdapter::next_event`] yields `Ok(None)` while a socket is quiet.
const SLACK_SOCKET_IDLE_POLL: Duration = Duration::from_millis(250);

/// First reconnect delay after a lost Socket Mode connection.
const SLACK_SOCKET_RECONNECT_BASE: Duration = Duration::from_secs(1);

/// Ceiling for the exponential Socket Mode reconnect backoff.
const SLACK_SOCKET_RECONNECT_MAX: Duration = Duration::from_secs(30);

/// Opens a Socket Mode websocket URL. Production uses [`WsSocket`]; tests inject a scripted
/// [`SharedLineSocket`].
pub type SlackSocketConnector =
    Arc<dyn Fn(&str) -> Result<SharedLineSocket, SocketError> + Send + Sync>;

/// Actionable refusal when Socket Mode is requested without a usable app-level token.
///
/// `None` means Socket Mode was not requested (webhook mode). `Some("")`/whitespace means the
/// caller configured Socket Mode but the token is missing; a non-empty token is accepted here
/// (token validity is proved by `apps.connections.open` / `auth.test`).
pub fn slack_socket_mode_refusal(app_token: Option<&str>) -> Option<&'static str> {
    app_token.filter(|token| token.trim().is_empty()).map(|_| {
        "SLACK_APP_TOKEN is configured for Slack Socket Mode but is empty. Set an app-level \
             token (xapp-… with the connections:write scope) or unset SLACK_APP_TOKEN and use the \
             signed Events API webhook."
    })
}

/// The bot identity returned by `auth.test`, used to ignore the bot's own Socket Mode messages.
#[derive(Debug, Default)]
struct SlackBotIdentity {
    user_id: Option<String>,
    bot_id: Option<String>,
}

/// Mutable Socket Mode connection bookkeeping.
struct SlackSocketRuntime {
    socket: Option<SharedLineSocket>,
    next_reconnect_at: Option<Instant>,
    reconnect_attempt: u32,
    hello_seen: bool,
    stopped: bool,
    pending: VecDeque<MessageEvent>,
    seen: HashMap<String, Instant>,
    identity: SlackBotIdentity,
    app_id: Option<String>,
}

impl Default for SlackSocketRuntime {
    fn default() -> Self {
        Self {
            socket: None,
            next_reconnect_at: None,
            reconnect_attempt: 0,
            hello_seen: false,
            stopped: false,
            pending: VecDeque::new(),
            seen: HashMap::new(),
            identity: SlackBotIdentity::default(),
            app_id: None,
        }
    }
}

impl SlackSocketRuntime {
    /// Remember a Socket Mode delivery key. Returns `false` when `key` was already seen inside
    /// `ttl`, suppressing Slack's at-least-once redelivery after a reconnect.
    fn mark_seen(&mut self, key: String, now: Instant, ttl: Duration) -> bool {
        self.seen
            .retain(|_, seen_at| now.saturating_duration_since(*seen_at) < ttl);
        if self.seen.contains_key(&key) {
            return false;
        }
        while self.seen.len() >= SLACK_DEDUP_CAPACITY {
            let Some(oldest) = self
                .seen
                .iter()
                .min_by_key(|(_, seen_at)| **seen_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.seen.remove(&oldest);
        }
        self.seen.insert(key, now);
        true
    }
}

/// Outcome of processing one Socket Mode websocket text frame.
enum SocketFrameOutcome {
    /// Frame handled (hello, warning, ack-only, duplicate or ignored); keep reading.
    Continue,
    /// Slack asked for a connection refresh; the old socket was dropped and reconnect is due.
    RefreshRequested,
    /// A non-refresh disconnect frame ended the connection.
    Disconnected(String),
}

/// Slack Web API adapter: bot token in, mrkdwn messages out, optional Socket Mode inbound.
pub struct SlackAdapter {
    transport: SharedTransport,
    bot_token: String,
    signing_secret: Option<String>,
    api_base: String,
    /// Open native streams keyed by `(channel, draft_id)`; see [`NativeStream`] and
    /// [`PlatformAdapter::send_draft`]. hermes keeps the same registry per thread key
    /// (`_active_streams`, adapter.py:1129-1133); this port keys it by the identity
    /// [`PlatformAdapter::send_draft`] can actually express.
    streams: Mutex<HashMap<(String, u64), NativeStream>>,
    /// Sticky "Slack refuses the native stream here" latch (`_native_stream_unsupported`,
    /// adapter.py:1136): set by the first error code in [`NATIVE_STREAM_UNSUPPORTED_MARKERS`] and
    /// never cleared, so later frames fail fast instead of paying a doomed round trip each time.
    native_stream_unsupported: AtomicBool,
    /// App-level token (`xapp-…`). `Some` enables Socket Mode; `None` keeps webhook mode.
    app_token: Option<String>,
    socket_connector: SlackSocketConnector,
    socket_state: tokio::sync::Mutex<SlackSocketRuntime>,
    dedup_ttl: Duration,
    reconnect_base: Duration,
    reconnect_max: Duration,
    socket_poll_interval: Duration,
}

/// One open native Slack stream: where it posts and how much text it already shows.
///
/// Mirrors the per-stream dict the reference keeps in `_active_streams` (`ts`, `sent`, adapter.py:
/// 2573-2575): `chat.appendStream` is append-only, so the next frame appends the delta past `sent`.
#[derive(Debug, Clone)]
struct NativeStream {
    /// `ts` of the streamed message, the handle every append addresses.
    ts: String,
    /// The full accumulated text the stream has been sent so far.
    sent: String,
}

impl SlackAdapter {
    /// Build an adapter over `transport` authenticating with `bot_token` (an `xoxb-…` bot token).
    pub fn new(transport: SharedTransport, bot_token: impl Into<String>) -> Self {
        Self {
            transport,
            bot_token: bot_token.into(),
            signing_secret: None,
            api_base: SLACK_API_BASE.to_string(),
            streams: Mutex::new(HashMap::new()),
            native_stream_unsupported: AtomicBool::new(false),
            app_token: None,
            socket_connector: Arc::new(|url| WsSocket::connect(url).map(WsSocket::into_shared)),
            socket_state: tokio::sync::Mutex::new(SlackSocketRuntime::default()),
            dedup_ttl: Duration::from_secs(SLACK_DEDUP_TTL_SECONDS),
            reconnect_base: SLACK_SOCKET_RECONNECT_BASE,
            reconnect_max: SLACK_SOCKET_RECONNECT_MAX,
            socket_poll_interval: SLACK_SOCKET_IDLE_POLL,
        }
    }

    /// Point the adapter at a mirror or a local test double.
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    /// Enable Events API signature verification with this app's signing secret.
    pub fn with_signing_secret(mut self, secret: impl Into<String>) -> Self {
        self.signing_secret = Some(secret.into());
        self
    }

    /// Enable Slack Socket Mode with an app-level token (`xapp-…`, `connections:write`).
    ///
    /// Passing an empty string keeps Socket Mode selected but makes [`PlatformAdapter::connect`]
    /// refuse with an actionable diagnostic instead of silently falling back to webhook mode.
    pub fn with_app_token(mut self, app_token: impl Into<String>) -> Self {
        self.app_token = Some(app_token.into().trim().to_string());
        self
    }

    /// Replace the websocket dialer used by Socket Mode (tests inject a scripted socket).
    pub fn with_socket_connector(mut self, connector: SlackSocketConnector) -> Self {
        self.socket_connector = connector;
        self
    }

    /// Override the Socket Mode redelivery dedup window (defaults to one hour).
    pub fn with_dedup_ttl(mut self, ttl: Duration) -> Self {
        self.dedup_ttl = ttl;
        self
    }

    /// Override the Socket Mode reconnect backoff base and ceiling.
    pub fn with_reconnect_backoff(mut self, base: Duration, max: Duration) -> Self {
        self.reconnect_base = base;
        self.reconnect_max = max.max(base);
        self
    }

    /// Override how long `next_event` waits for a socket frame before yielding `Ok(None)`.
    pub fn with_socket_poll_interval(mut self, interval: Duration) -> Self {
        self.socket_poll_interval = interval.max(Duration::from_millis(1));
        self
    }

    /// Whether this adapter was configured for Socket Mode.
    pub fn is_socket_mode(&self) -> bool {
        self.app_token.is_some()
    }

    /// Exponential reconnect delay for a 0-based failed-attempt count.
    pub fn socket_reconnect_delay(&self, attempt: u32) -> Duration {
        let mut delay = self.reconnect_base;
        for _ in 0..attempt {
            if delay >= self.reconnect_max {
                return self.reconnect_max;
            }
            delay = delay.saturating_mul(2).min(self.reconnect_max);
        }
        delay.min(self.reconnect_max)
    }

    /// Slack's `url_verification` handshake, if this body is one.
    pub fn webhook_challenge(&self, body: &str) -> Option<String> {
        let value: Value = serde_json::from_str(body).ok()?;
        if value.get("type").and_then(Value::as_str) != Some("url_verification") {
            return None;
        }
        value
            .get("challenge")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// `X-Slack-Signature` = `v0=` + HMAC-SHA256(signing_secret, `v0:{timestamp}:{body}`).
    /// Slack's scheme includes a ±5-minute timestamp tolerance precisely to bound replay — a
    /// captured (body, timestamp, signature) triple must not verify forever.
    pub fn verify_webhook(&self, body: &[u8], timestamp: &str, signature: &str) -> bool {
        let Some(secret) = self.signing_secret.as_deref() else {
            return false;
        };
        let Ok(ts) = timestamp.parse::<i64>() else {
            return false;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if (now - ts).abs() > 300 {
            return false;
        }
        let mut base = Vec::with_capacity(body.len() + timestamp.len() + 4);
        base.extend_from_slice(b"v0:");
        base.extend_from_slice(timestamp.as_bytes());
        base.push(b':');
        base.extend_from_slice(body);
        let expected = format!("v0={}", hmac_sha256_hex(secret.as_bytes(), &base));
        constant_time_eq(expected.as_bytes(), signature.as_bytes())
    }

    /// Parse an Events API `event_callback` into messages.
    ///
    /// Accepts `message` and `app_mention` events, unwraps `message_changed` edits, keeps the
    /// conversational subtypes hermes admits (`file_share`, `thread_broadcast`, `me_message`,
    /// `bot_message`, `document_mention`), and recovers text from Block Kit blocks, legacy
    /// attachments and file shares when the flat `text` field is empty. Bot posts are **not**
    /// dropped here: `source.is_bot` is preserved so central authorization can apply
    /// `SLACK_ALLOW_BOTS` consistently. Message ids come from the message's own `ts` (the nested
    /// message's `ts` for edits), so an `app_mention` and its paired `message` share an id and an
    /// edit keeps the original message id.
    pub fn parse_webhook(&self, body: &str) -> Result<Vec<MessageEvent>, String> {
        let root: Value =
            serde_json::from_str(body).map_err(|err| format!("invalid json: {err}"))?;
        self.parse_event_callback(&root)
    }

    /// Parse an already-decoded Events API `event_callback` payload (shared by webhook and
    /// Socket Mode `events_api` envelopes).
    fn parse_event_callback(&self, root: &Value) -> Result<Vec<MessageEvent>, String> {
        if root.get("type").and_then(Value::as_str) != Some("event_callback") {
            return Ok(Vec::new());
        }
        let Some(raw_event) = root.get("event") else {
            return Ok(Vec::new());
        };
        let event_type = raw_event.get("type").and_then(Value::as_str).unwrap_or("");
        if !matches!(event_type, "message" | "app_mention") {
            return Ok(Vec::new());
        }

        let mut changed_event_ts: Option<String> = None;
        let mut event = raw_event.clone();
        if event_type == "message"
            && event.get("subtype").and_then(Value::as_str) == Some("message_changed")
        {
            let Some(nested) = event
                .get("message")
                .filter(|value| value.is_object())
                .cloned()
            else {
                return Ok(Vec::new());
            };
            let outer = event;
            let mut normalized = nested;
            if let Some(object) = normalized.as_object_mut() {
                for key in ["channel", "channel_type", "team", "team_id"] {
                    let missing = object
                        .get(key)
                        .is_none_or(|value| value.is_null() || value.as_str() == Some(""));
                    if missing && let Some(value) = outer.get(key) {
                        object.insert(key.to_string(), value.clone());
                    }
                }
            }
            let original_ts = non_empty_str(normalized.get("ts")).map(str::to_owned);
            let edited_ts = normalized
                .get("edited")
                .and_then(|edited| non_empty_str(edited.get("ts")))
                .map(str::to_owned);
            let outer_event_ts = non_empty_str(outer.get("event_ts")).map(str::to_owned);
            let outer_ts = non_empty_str(outer.get("ts")).map(str::to_owned);
            changed_event_ts = outer_event_ts
                .or(edited_ts)
                .or_else(|| outer_ts.filter(|ts| Some(ts) != original_ts.as_ref()))
                .or_else(|| non_empty_str(root.get("event_ts")).map(str::to_owned));
            event = normalized;
        }

        let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("");
        if !matches!(
            subtype,
            "" | "file_share"
                | "thread_broadcast"
                | "me_message"
                | "bot_message"
                | "document_mention"
        ) {
            return Ok(Vec::new());
        }
        let Some(channel) = non_empty_str(event.get("channel")) else {
            return Ok(Vec::new());
        };
        let text = extract_slack_event_text(&event);
        if text.is_empty() {
            return Ok(Vec::new());
        }

        let chat_type = if channel.starts_with('D')
            || event.get("channel_type").and_then(Value::as_str) == Some("im")
        {
            "dm"
        } else {
            "group"
        };
        let platform = crate::event::Platform::new("slack").expect("valid platform");
        let mut source = crate::event::SessionSource::new(platform, channel);
        source.chat_type = chat_type.to_string();
        source.user_id = non_empty_str(event.get("user")).map(str::to_owned);
        source.user_name = non_empty_str(event.get("username"))
            .map(str::to_owned)
            .or_else(|| source.user_id.clone());
        let message_id = non_empty_str(event.get("ts"))
            .or_else(|| non_empty_str(event.get("client_msg_id")))
            .or_else(|| changed_event_ts.as_deref())
            .or_else(|| non_empty_str(root.get("event_id")))
            .map(str::to_owned);
        source.message_id = message_id.clone();
        let thread_ts = non_empty_str(event.get("thread_ts")).map(str::to_owned);
        source.thread_id = thread_ts.clone();
        source.is_bot = event_declares_bot_sender(&event);

        let mut message = crate::event::MessageEvent::new(text, source);
        message.user_id = message.source.user_id.clone();
        message.user_name = message.source.user_name.clone();
        message.message_id = message_id;
        message.reply_to_message_id =
            thread_ts.filter(|thread| message.message_id.as_deref() != Some(thread.as_str()));
        message.edit_revision = changed_event_ts;
        message.raw_message = Some(event);
        Ok(vec![message])
    }

    /// Open one fresh Socket Mode connection: `apps.connections.open` with the app-level token,
    /// validate the returned websocket URL, then dial it through the injected connector.
    async fn open_socket(&self) -> Result<SharedLineSocket, String> {
        let app_token = self
            .app_token
            .as_deref()
            .ok_or_else(|| "slack socket mode requires an app-level token".to_string())?;
        if let Some(reason) = slack_socket_mode_refusal(Some(app_token)) {
            return Err(reason.to_string());
        }
        let request =
            HttpRequest::post(self.api_url("apps.connections.open")).bearer(app_token.trim());
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|err| format!("slack apps.connections.open transport error: {err}"))?;
        let body = interpret(&response).map_err(|failure| failure.message)?;
        let url = body
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| "slack apps.connections.open response carried no url".to_string())?;
        validate_slack_socket_url(url)?;
        (self.socket_connector)(url).map_err(|err| format!("slack websocket connect failed: {err}"))
    }

    /// Wait for the next Socket Mode event.
    ///
    /// Every envelope is acknowledged before its payload is parsed or delivered. Lost sockets
    /// reconnect through the injected [`SlackSocketConnector`] on an exponential backoff, and
    /// redelivered events are deduplicated per workspace and event timestamp for
    /// [`SLACK_DEDUP_TTL_SECONDS`] (configurable with [`Self::with_dedup_ttl`]). The bot's own
    /// posts are skipped so replies cannot trigger themselves.
    pub async fn next_event(&self) -> Result<Option<MessageEvent>, String> {
        if self.app_token.is_none() {
            return Err(
                "slack adapter is configured for Events API webhook mode, not Socket Mode"
                    .to_string(),
            );
        }
        loop {
            let mut state = self.socket_state.lock().await;
            if state.stopped {
                return Ok(None);
            }
            if let Some(event) = state.pending.pop_front() {
                return Ok(Some(event));
            }
            if state.socket.is_none() {
                if let Some(at) = state.next_reconnect_at {
                    let now = Instant::now();
                    if now < at {
                        let remaining = at.saturating_duration_since(now);
                        if remaining > self.socket_poll_interval {
                            let wait = self.socket_poll_interval;
                            drop(state);
                            tokio::time::sleep(wait).await;
                            return Ok(None);
                        }
                        drop(state);
                        tokio::time::sleep(remaining.max(Duration::from_millis(1))).await;
                        continue;
                    }
                    state.next_reconnect_at = None;
                }
                match self.open_socket().await {
                    Ok(socket) => {
                        state.socket = Some(socket);
                        state.hello_seen = false;
                    }
                    Err(err) => {
                        self.schedule_reconnect(&mut state);
                        return Err(format!("slack socket mode connect failed: {err}"));
                    }
                }
            }
            let socket = state.socket.clone().expect("socket opened above");
            let wait = self.socket_poll_interval.max(Duration::from_millis(1));
            match tokio::time::timeout(wait, socket.next_line()).await {
                Err(_) => return Ok(None),
                Ok(Ok(Some(line))) => {
                    let outcome = match self.process_socket_frame(&mut state, &socket, &line).await
                    {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            state.socket = None;
                            state.hello_seen = false;
                            self.schedule_reconnect(&mut state);
                            return Err(err);
                        }
                    };
                    match outcome {
                        SocketFrameOutcome::Continue => {
                            if let Some(event) = state.pending.pop_front() {
                                return Ok(Some(event));
                            }
                            continue;
                        }
                        SocketFrameOutcome::RefreshRequested => {
                            state.socket = None;
                            state.hello_seen = false;
                            state.reconnect_attempt = 0;
                            state.next_reconnect_at = Some(Instant::now());
                            continue;
                        }
                        SocketFrameOutcome::Disconnected(reason) => {
                            state.socket = None;
                            state.hello_seen = false;
                            if reason == "link_disabled" {
                                state.stopped = true;
                                return Err("slack socket mode disabled by Slack (link_disabled)"
                                    .to_string());
                            }
                            self.schedule_reconnect(&mut state);
                            return Err(format!("slack socket mode disconnected: {reason}"));
                        }
                    }
                }
                Ok(Ok(None)) => {
                    let code = socket.close_code();
                    state.socket = None;
                    state.hello_seen = false;
                    self.schedule_reconnect(&mut state);
                    return Err(match code {
                        Some(code) => format!("slack socket mode closed (code {code})"),
                        None => "slack socket mode closed".to_string(),
                    });
                }
                Ok(Err(err)) => {
                    state.socket = None;
                    state.hello_seen = false;
                    self.schedule_reconnect(&mut state);
                    return Err(format!("slack socket mode read failed: {err}"));
                }
            }
        }
    }

    /// Re-dial the Socket Mode connection immediately, bypassing any pending backoff. Used by a
    /// host wrapper's `GatewayPlatform::reconnect`; the identity from the last `connect` is kept.
    pub async fn reconnect(&self) -> Result<(), String> {
        if self.app_token.is_none() {
            return Err(
                "slack adapter is configured for Events API webhook mode, not Socket Mode"
                    .to_string(),
            );
        }
        if let Some(reason) = slack_socket_mode_refusal(self.app_token.as_deref()) {
            return Err(reason.to_string());
        }
        {
            let mut state = self.socket_state.lock().await;
            state.socket = None;
            state.hello_seen = false;
            state.next_reconnect_at = None;
            state.stopped = false;
        }
        let socket = self.open_socket().await?;
        let mut state = self.socket_state.lock().await;
        if state.stopped {
            return Err("slack socket mode was stopped while reconnecting".to_string());
        }
        state.socket = Some(socket);
        state.reconnect_attempt = 0;
        Ok(())
    }

    /// Stop the Socket Mode loop and drop the websocket. No-op in webhook mode.
    pub async fn close_socket(&self) {
        let mut state = self.socket_state.lock().await;
        state.stopped = true;
        state.socket = None;
        state.next_reconnect_at = None;
        state.hello_seen = false;
        state.pending.clear();
    }

    fn schedule_reconnect(&self, state: &mut SlackSocketRuntime) {
        let delay = self.socket_reconnect_delay(state.reconnect_attempt);
        state.reconnect_attempt = state.reconnect_attempt.saturating_add(1);
        state.next_reconnect_at = Some(Instant::now() + delay);
    }

    async fn process_socket_frame(
        &self,
        state: &mut SlackSocketRuntime,
        socket: &SharedLineSocket,
        line: &str,
    ) -> Result<SocketFrameOutcome, String> {
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => return Ok(SocketFrameOutcome::Continue),
        };
        let frame_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        match frame_type {
            "hello" => {
                state.hello_seen = true;
                state.reconnect_attempt = 0;
                state.next_reconnect_at = None;
                if let Some(app_id) = value
                    .get("connection_info")
                    .and_then(|info| info.get("app_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|app_id| !app_id.is_empty())
                {
                    state.app_id = Some(app_id.to_string());
                }
                return Ok(SocketFrameOutcome::Continue);
            }
            "disconnect" => {
                let reason = value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Ok(match reason {
                    "warning" => {
                        eprintln!("[gateway:slack] socket mode warning: connection refresh soon");
                        SocketFrameOutcome::Continue
                    }
                    "refresh_requested" => SocketFrameOutcome::RefreshRequested,
                    other => SocketFrameOutcome::Disconnected(other.to_string()),
                });
            }
            _ => {}
        }
        // Only envelope frames carry an envelope_id; ack every one, including types this adapter
        // does not translate (interactive / slash_commands / unhandled Events API events), so
        // Slack does not retry them or disable Event Subscriptions for an unacked stream.
        let Some(envelope_id) = non_empty_str(value.get("envelope_id")).map(str::to_owned) else {
            return Ok(SocketFrameOutcome::Continue);
        };
        let ack_line = serde_json::to_string(&json!({ "envelope_id": envelope_id }))
            .map_err(|err| format!("slack socket mode ack encode failed: {err}"))?;
        socket
            .send_line(&ack_line)
            .await
            .map_err(|err| format!("slack socket mode ack failed: {err}"))?;
        if frame_type == "events_api"
            && let Some(payload) = value.get("payload").filter(|payload| payload.is_object())
        {
            self.handle_events_payload(state, payload);
        }
        Ok(SocketFrameOutcome::Continue)
    }

    fn handle_events_payload(&self, state: &mut SlackSocketRuntime, payload: &Value) {
        if let Some(key) = slack_socket_dedup_key(payload)
            && !state.mark_seen(key, Instant::now(), self.dedup_ttl)
        {
            return;
        }
        let team_id = slack_event_team_id(payload);
        let events = match self.parse_event_callback(payload) {
            Ok(events) => events,
            Err(err) => {
                eprintln!("[gateway:slack] socket event parse failed: {err}");
                return;
            }
        };
        for mut event in events {
            if self.is_self_event(&event, state) {
                continue;
            }
            if let Some(team_id) = team_id.as_deref() {
                if event.source.scope_id.is_none() {
                    event.source.scope_id = Some(team_id.to_string());
                }
                if event.source.guild_id.is_none() {
                    event.source.guild_id = Some(team_id.to_string());
                }
            }
            state.pending.push_back(event);
        }
    }

    fn is_self_event(&self, event: &MessageEvent, state: &SlackSocketRuntime) -> bool {
        let Some(raw) = event.raw_message.as_ref() else {
            return false;
        };
        let event_user = non_empty_str(raw.get("user"));
        let event_bot = non_empty_str(raw.get("bot_id"));
        if let (Some(own), Some(user)) = (state.identity.user_id.as_deref(), event_user)
            && own == user
        {
            return true;
        }
        if let (Some(own), Some(bot)) = (state.identity.bot_id.as_deref(), event_bot)
            && own == bot
        {
            return true;
        }
        let event_app = non_empty_str(raw.get("app_id"));
        if let (Some(own), Some(app)) = (state.app_id.as_deref(), event_app)
            && own == app
            && event_declares_bot_sender(raw)
        {
            return true;
        }
        false
    }

    /// Absolute URL of one Web API method (`chat.postMessage`, `auth.test`, …).
    fn api_url(&self, method: &str) -> String {
        format!("{}/{method}", self.api_base)
    }

    /// POST `method` with a JSON body and unwrap Slack's `{"ok": …}` envelope.
    async fn post_api(&self, method: &str, payload: &Value) -> Result<Value, ApiFailure> {
        let request = HttpRequest::json(self.api_url(method), payload).bearer(&self.bot_token);
        self.api_call(request).await
    }

    /// Execute one request and interpret it as a Slack Web API reply.
    async fn api_call(&self, request: HttpRequest) -> Result<Value, ApiFailure> {
        match self.transport.execute(request).await {
            Ok(response) => interpret(&response),
            // No HTTP status at all: connection reset, timeout, DNS. Worth another attempt.
            Err(err) => Err(
                ApiFailure::new(format!("slack transport error: {err}"), "transient")
                    .retryable(None),
            ),
        }
    }

    /// [`api_call`](Self::api_call) for the file endpoints, whose error codes are classified by
    /// [`upload_error_kind`] rather than by the text lane's table.
    async fn upload_api_call(&self, request: HttpRequest) -> Result<Value, ApiFailure> {
        match self.transport.execute(request).await {
            Ok(response) => interpret_with(&response, upload_error_kind),
            Err(err) => Err(
                ApiFailure::new(format!("slack transport error: {err}"), "transient")
                    .retryable(None),
            ),
        }
    }

    /// [`api_call`](Self::api_call) for the card lane, judged by [`interpret_card`] so a Block Kit
    /// payload Slack could not parse is reported as `bad_format` rather than as a transient fault.
    async fn card_api_call(&self, request: HttpRequest) -> Result<Value, ApiFailure> {
        match self.transport.execute(request).await {
            Ok(response) => interpret_card(&response),
            // No HTTP status at all: connection reset, timeout, DNS. Worth another attempt.
            Err(err) => Err(ApiFailure::new(
                format!("slack card transport error: {err}"),
                "transient",
            )
            .retryable(None)),
        }
    }

    /// `chat.postMessage` one already-chunked body; returns the message `ts` and the raw reply.
    async fn post_chunk(
        &self,
        chat_id: &str,
        chunk: &str,
        thread_ts: Option<&str>,
    ) -> Result<(String, Value), ApiFailure> {
        let mut payload = json!({
            "channel": chat_id,
            "text": chunk,
            "mrkdwn": true,
        });
        if let Some(thread_ts) = thread_ts
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("thread_ts".to_string(), json!(thread_ts));
        }
        let body = self.post_api("chat.postMessage", &payload).await?;
        match message_ts(&body) {
            Some(ts) => Ok((ts, body)),
            None => Err(ApiFailure::new(
                "slack chat.postMessage reply carried no message ts",
                "unknown",
            )),
        }
    }

    /// Upload step 1: `files.getUploadURLExternal` for `length` bytes filed under `filename`.
    ///
    /// The method's content type is `application/x-www-form-urlencoded` with `filename` and
    /// `length` as the required arguments, so the body is form-encoded rather than JSON — exactly
    /// what hermes' `files_upload_v2` asks the SDK for (`channel=…, filename=…, initial_comment=…,
    /// thread_ts=…`, adapter.py:2931-2933 / 6627-6632) and what the SDK turns into
    /// `files.getUploadURLExternal(filename=…, length=…)` (slack-sdk async_client.py:4700-4721),
    /// `length` being the byte count of the payload (internal_utils.py:377).
    ///
    /// Returns `(upload_url, file_id)`. A reply without either is a failure, never a quiet
    /// success: the next two steps cannot run without them.
    async fn request_upload_url(
        &self,
        filename: &str,
        length: usize,
    ) -> Result<(String, String), ApiFailure> {
        let fields = [
            ("filename", filename.to_string()),
            ("length", length.to_string()),
        ];
        let request = HttpRequest::form(self.api_url("files.getUploadURLExternal"), &fields)
            .bearer(&self.bot_token);
        let body = self.upload_api_call(request).await?;
        let upload_url = body
            .get("upload_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                ApiFailure::new(
                    "slack files.getUploadURLExternal reply carried no upload_url",
                    "unknown",
                )
            })?;
        let file_id = body
            .get("file_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                ApiFailure::new(
                    "slack files.getUploadURLExternal reply carried no file_id",
                    "unknown",
                )
            })?;
        Ok((upload_url.to_string(), file_id.to_string()))
    }

    /// Upload step 2: `POST` the bytes to the pre-signed `upload_url`, as `multipart/form-data`.
    ///
    /// Slack accepts the file here either as raw bytes or as a multipart form
    /// (`files.getUploadURLExternal` usage notes: "Files can be sent as raw bytes or can be
    /// multipart form encoded … Slack will return HTTP 200 if the upload is successful"), and the
    /// multipart framing is what the documented `curl -F filename=@text.txt [-F file=@…]` form
    /// sends. No `Authorization` header rides along: the URL is already signed, the docs' step-2
    /// example sends none, and slack-sdk uploads with `headers={}` (internal_utils.py:407) — the
    /// bot token must never be handed to a host that a response body named.
    async fn upload_bytes(
        &self,
        upload_url: &str,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<(), ApiFailure> {
        let boundary = multipart_boundary();
        let body = encode_upload_multipart(&boundary, filename, mime, bytes);
        let request = HttpRequest::post(upload_url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);
        match self.transport.execute(request).await {
            Ok(response) => interpret_upload(&response),
            // No HTTP status at all: connection reset, timeout, DNS. Worth another attempt.
            Err(err) => Err(ApiFailure::new(
                format!("slack file upload transport error: {err}"),
                "transient",
            )
            .retryable(None)),
        }
    }

    /// Upload step 3: `files.completeUploadExternal`, which is what actually shares the file.
    ///
    /// Field names mirror the reference call one for one — `channel` (adapter.py:2932 / 6628) is
    /// `channel_id`, `initial_comment` carries the caption (adapter.py:2932 / 6629, blank when
    /// there is none) and `thread_ts` threads the share inside a reply (adapter.py:2933 / 6630-6631)
    /// — plus the `files` array of `{id, title}` the SDK builds (async_client.py:4687-4698), whose
    /// `title` is the filename when the caller gave none (internal_utils.py:359-372).
    /// `initial_comment` and `thread_ts` are only sent when they have a value, so a bare upload
    /// posts the same fields the reference does (Slack treats an empty string as absent).
    async fn complete_upload(
        &self,
        file_id: &str,
        filename: &str,
        chat_id: &str,
        caption: Option<&str>,
        thread_ts: Option<&str>,
    ) -> Result<Value, ApiFailure> {
        let files = json!([{ "id": file_id, "title": filename }]).to_string();
        let mut fields: Vec<(&str, String)> = Vec::with_capacity(4);
        fields.push(("files", files));
        fields.push(("channel_id", chat_id.to_string()));
        if let Some(caption) = caption {
            fields.push(("initial_comment", caption.to_string()));
        }
        if let Some(thread_ts) = thread_ts {
            fields.push(("thread_ts", thread_ts.to_string()));
        }
        let request = HttpRequest::form(self.api_url("files.completeUploadExternal"), &fields)
            .bearer(&self.bot_token);
        self.upload_api_call(request).await
    }

    /// Hermes' text fallback for failed URL media (`BasePlatformAdapter.send_image`): post the
    /// caption and URL in the same thread so the link is not lost.
    async fn send_url_text_fallback(
        &self,
        chat_id: &str,
        caption: Option<&str>,
        url: &str,
        reply_to: Option<&str>,
    ) -> SendResult {
        let caption = caption.map(str::trim).filter(|caption| !caption.is_empty());
        let content = match caption {
            Some(caption) => format!("{caption}\n{url}"),
            None => url.to_string(),
        };
        self.send(chat_id, &content, reply_to, None).await
    }

    /// A failed upload step for URL media falls back to link text, as hermes' `send_image` wraps
    /// download and upload in one try block; held-bytes media keeps its typed failure.
    async fn upload_failure_or_url_fallback(
        &self,
        failure: ApiFailure,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        match &media.source {
            MediaSource::Url(url) => {
                self.send_url_text_fallback(chat_id, media.caption.as_deref(), url, reply_to)
                    .await
            }
            MediaSource::Bytes(_) => failure.into_send_result(),
        }
    }

    /// One `reactions.add` / `reactions.remove` call: true only when Slack accepted it.
    ///
    /// hermes funnels both directions through `_react` (adapter.py:3238-3260), which calls
    /// `reactions_add` / `reactions_remove` with exactly `channel`, `timestamp` and `name` and turns
    /// any exception — `already_reacted`, `no_reaction`, `missing_scope`, a rate limit — into
    /// `False` (it only debug-logs). The port keeps those three arguments and the same truth rule,
    /// but asks [`post_api`](Self::post_api) (so `ok: false` with HTTP 200 is a failure too) and
    /// refuses blank input before any request is made.
    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str, method: &str) -> bool {
        let Some(name) = slack_reaction_name(emoji) else {
            return false;
        };
        let channel = chat_id.trim();
        let timestamp = message_id.trim();
        if channel.is_empty() || timestamp.is_empty() {
            return false;
        }
        let payload = json!({
            "channel": channel,
            "timestamp": timestamp,
            "name": name,
        });
        self.post_api(method, &payload).await.is_ok()
    }

    /// The stream registry. Poison-tolerant: a panic in another thread must not turn every later
    /// frame into a panic of its own.
    fn lock_streams(&self) -> std::sync::MutexGuard<'_, HashMap<(String, u64), NativeStream>> {
        self.streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `chat.startStream` — the first frame of a stream (`_start_stream`, adapter.py:2552-2577).
    ///
    /// The reference sends `channel`, the `thread_ts` every stream must anchor to, the optional
    /// `recipient_user_id`/`recipient_team_id` that channels need, and `markdown_text` when the
    /// frame has text. All three of the extras come from the call's `metadata`, which
    /// [`PlatformAdapter::send_draft`] is not handed, so the frame carries `channel` and, when
    /// there is text, `markdown_text`.
    ///
    /// Returns the message `ts`. An `ok: true` envelope without a `ts` cannot be appended to and is
    /// therefore a failure, never a quiet success (the reference raises the same way).
    async fn start_stream_frame(
        &self,
        chat_id: &str,
        markdown_text: Option<&str>,
    ) -> Result<String, ApiFailure> {
        let mut payload = json!({ "channel": chat_id });
        if let Some(text) = markdown_text
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("markdown_text".to_string(), json!(text));
        }
        let body = self.post_api("chat.startStream", &payload).await?;
        match non_empty_str(body.get("ts")) {
            Some(ts) => Ok(ts.to_string()),
            None => Err(ApiFailure::new(
                "slack chat.startStream reply carried no ts",
                "unknown",
            )),
        }
    }

    /// `chat.appendStream` — one delta onto an open stream (`adapter.py:2519`).
    async fn append_stream_frame(
        &self,
        chat_id: &str,
        ts: &str,
        markdown_text: &str,
    ) -> Result<(), ApiFailure> {
        let payload = json!({
            "channel": chat_id,
            "ts": ts,
            "markdown_text": markdown_text,
        });
        self.post_api("chat.appendStream", &payload)
            .await
            .map(|_| ())
    }

    /// Best-effort `chat.stopStream` for a stream the caller has given up on (`_seal_stream`,
    /// adapter.py:2631-2647): the reply is dropped, because the stream is already dead — the point
    /// is only that Slack stops drawing a live-typing indicator on it.
    async fn seal_stream(&self, chat_id: &str, ts: &str) -> Result<(), ApiFailure> {
        let payload = json!({ "channel": chat_id, "ts": ts });
        self.post_api("chat.stopStream", &payload).await.map(|_| ())
    }

    /// Turn one native-stream failure into a [`SendResult`], latching the unsupported state when
    /// Slack says the app cannot stream at all (`adapter.py:2537-2550`).
    ///
    /// A feature-gate answer — `missing_scope`, `not_allowed`, `unknown_method`, … — is not worth
    /// retrying: it is reported as `forbidden` and remembered, so
    /// [`supports_draft_streaming`](PlatformAdapter::supports_draft_streaming) turns false and the
    /// consumer falls back to its edit-based preview. Every other failure keeps the taxonomy
    /// [`ApiFailure::into_send_result`] applies (rate limits, transient, …).
    fn stream_failure(&self, failure: ApiFailure) -> SendResult {
        let marker = NATIVE_STREAM_UNSUPPORTED_MARKERS
            .iter()
            .find(|marker| failure.message.contains(**marker))
            .copied();
        match marker {
            Some(marker) => {
                self.native_stream_unsupported
                    .store(true, Ordering::Relaxed);
                SendResult::failed(
                    format!(
                        "{} (native streaming unavailable: {marker}; the edit-based preview takes \
                         over)",
                        failure.message
                    ),
                    Some("forbidden"),
                )
            }
            None => failure.into_send_result(),
        }
    }
}

/// A Socket Mode URL from `apps.connections.open` must be an absolute `ws://` (test doubles) or
/// `wss://` (Slack production) URL. The URL carries a short-lived ticket, so it is never echoed in
/// an error message.
fn validate_slack_socket_url(url: &str) -> Result<(), String> {
    if url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("slack apps.connections.open returned an invalid websocket url".to_string());
    }
    let authority = url
        .strip_prefix("wss://")
        .or_else(|| url.strip_prefix("ws://"))
        .ok_or_else(|| "slack apps.connections.open returned a non-websocket url".to_string())?;
    let host = authority.split('/').next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') {
        return Err(
            "slack apps.connections.open returned a websocket url without a host".to_string(),
        );
    }
    Ok(())
}

/// Resolve the workspace team id for a Socket Mode `event_callback`, following Hermes' ordering:
/// `authorizations[0].team_id`, envelope `team_id`, event `team_id`/`team`, envelope `team`.
fn slack_event_team_id(payload: &Value) -> Option<String> {
    fn object_team(value: &Value) -> Option<String> {
        for key in ["team_id", "team"] {
            match value.get(key) {
                Some(Value::String(team)) => {
                    let team = team.trim();
                    if !team.is_empty() {
                        return Some(team.to_string());
                    }
                }
                Some(Value::Object(map)) => {
                    if let Some(id) = non_empty_str(map.get("id")) {
                        return Some(id.to_string());
                    }
                }
                _ => {}
            }
        }
        None
    }

    if let Some(authorizations) = payload.get("authorizations").and_then(Value::as_array) {
        for authorization in authorizations {
            if let Some(team_id) = non_empty_str(authorization.get("team_id")) {
                return Some(team_id.to_string());
            }
        }
    }
    if let Some(team_id) = non_empty_str(payload.get("team_id")) {
        return Some(team_id.to_string());
    }
    if let Some(event) = payload.get("event")
        && let Some(team_id) = object_team(event)
    {
        return Some(team_id);
    }
    object_team(payload)
}

/// Dedup timestamp for a `message_changed` edit: the edit's own event timestamp, so a new edit is
/// not suppressed by the original message's ts but a replay of the same edit is.
fn slack_changed_event_ts(event: &Value) -> Option<String> {
    let nested = event.get("message")?;
    let original_ts = non_empty_str(nested.get("ts")).map(str::to_owned);
    let edited_ts = nested
        .get("edited")
        .and_then(|edited| non_empty_str(edited.get("ts")))
        .map(str::to_owned);
    let outer_event_ts = non_empty_str(event.get("event_ts")).map(str::to_owned);
    let outer_ts = non_empty_str(event.get("ts")).map(str::to_owned);
    outer_event_ts
        .or(edited_ts)
        .or_else(|| outer_ts.filter(|ts| Some(ts) != original_ts.as_ref()))
        .or_else(|| original_ts.map(|ts| format!("{ts}:changed")))
}

/// Workspace-scoped delivery key for Socket Mode deduplication. Slack ts values are only unique
/// per workspace; `app_mention` and `message` for the same post share a ts and one must win.
fn slack_socket_dedup_key(payload: &Value) -> Option<String> {
    if payload.get("type").and_then(Value::as_str) != Some("event_callback") {
        return None;
    }
    let event = payload.get("event")?;
    let event_ts = if event.get("subtype").and_then(Value::as_str) == Some("message_changed") {
        slack_changed_event_ts(event)?
    } else {
        non_empty_str(event.get("ts")).map(str::to_owned)?
    };
    let team_id = slack_event_team_id(payload).unwrap_or_default();
    Some(format!("{team_id}:{event_ts}"))
}

#[async_trait]
impl PlatformAdapter for SlackAdapter {
    /// `auth.test`: authenticated = the token is accepted by the workspace.
    ///
    /// When an app-level token was configured with [`SlackAdapter::with_app_token`], this also
    /// opens the Socket Mode connection (`apps.connections.open`, then the websocket); without one
    /// the adapter remains in signed Events API webhook mode. An empty app token is refused before
    /// any network call.
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        if let Some(reason) = slack_socket_mode_refusal(self.app_token.as_deref()) {
            eprintln!("[gateway:slack] connect refused: {reason}");
            return false;
        }
        let request = HttpRequest::post(self.api_url("auth.test")).bearer(&self.bot_token);
        let body = match self.api_call(request).await {
            Ok(body) => body,
            Err(_) => return false,
        };
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        let identity = SlackBotIdentity {
            user_id: non_empty_str(body.get("user_id")).map(str::to_owned),
            bot_id: non_empty_str(body.get("bot_id")).map(str::to_owned),
        };
        let socket_mode = self.app_token.is_some();
        {
            let mut state = self.socket_state.lock().await;
            state.identity = identity;
            if !socket_mode {
                return true;
            }
            state.socket = None;
            state.stopped = false;
            state.hello_seen = false;
            state.next_reconnect_at = None;
            state.reconnect_attempt = 0;
            state.pending.clear();
            state.app_id = None;
        }
        match self.open_socket().await {
            Ok(socket) => {
                let mut state = self.socket_state.lock().await;
                state.socket = Some(socket);
                true
            }
            Err(err) => {
                eprintln!("[gateway:slack] socket mode connect failed: {err}");
                false
            }
        }
    }

    /// Drop the Socket Mode socket and stop the reconnect loop. No-op in webhook mode.
    async fn disconnect(&mut self) {
        self.close_socket().await;
    }

    /// Convert to mrkdwn, chunk to the 39,000-character budget and post every chunk in order.
    ///
    /// `reply_to` is a `thread_ts`; when present every chunk is posted in that thread (Hermes puts
    /// `thread_ts` on every `_post_chunks` request). `metadata["skip_chunks"] = N` resumes a split
    /// send after the first N chunks already landed: those chunks are skipped (no duplicate text,
    /// no thread anchor invented when `reply_to` is absent). A failure after some chunks of this
    /// attempt landed returns a successful partial result carrying `partial_overflow`
    /// (`delivered_chunks` is cumulative, including skipped chunks), the delivered ids in
    /// `continuation_message_ids`, and the last delivered id as `message_id`, so the delivery
    /// ledger retries only the undelivered tail.
    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<Value>,
    ) -> SendResult {
        if content.trim().is_empty() {
            // Slack rejects blank posts with `no_text`; failing here saves a round trip.
            return SendResult::failed("slack message content is empty", Some("bad_format"));
        }
        let formatted = markdown_to_slack(content);
        let chunks = truncate_message(&formatted, SLACK_MAX_MESSAGE_LENGTH, codepoint_len);
        let total = chunks.len();
        if total == 0 {
            return SendResult::failed("slack message produced no chunks", Some("bad_format"));
        }
        let skip = metadata
            .as_ref()
            .and_then(|meta| meta.get("skip_chunks"))
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(0)
            .min(total);
        let thread_ts = reply_to.filter(|ts| !ts.is_empty());

        let mut sent: Vec<String> = Vec::with_capacity(total - skip);
        for chunk in &chunks[skip..] {
            match self.post_chunk(chat_id, chunk, thread_ts).await {
                Ok((ts, _body)) => sent.push(ts),
                Err(failure) => {
                    if sent.is_empty() {
                        return failure.into_send_result();
                    }
                    let delivered = (skip + sent.len()) as u32;
                    let last = sent.last().cloned().expect("sent is non-empty");
                    return SendResult::ok_split(last, sent)
                        .with_partial_overflow(delivered, total as u32);
                }
            }
        }
        if sent.is_empty() {
            // skip_chunks covered every chunk: the prior attempt already delivered the message.
            return SendResult {
                success: true,
                message_id: None,
                error: None,
                raw_response: None,
                retryable: false,
                retry_after: None,
                continuation_message_ids: Vec::new(),
                error_kind: None,
            };
        }
        match sent.last() {
            Some(last) => SendResult::ok_split(last.clone(), sent),
            // Unreachable for non-empty content, but never report a phantom success.
            None => SendResult::failed("slack message produced no chunks", Some("bad_format")),
        }
    }

    /// `chat.update` the first chunk and post any over-cap remainder as continuation messages in
    /// the same thread (anchored to `message_id`), instead of silently truncating the text.
    ///
    /// A single-chunk edit reports the original `message_id`. A split edit reports the last
    /// continuation id as `message_id` (so later edits target the newest chunk) and the posted
    /// continuation ids in `continuation_message_ids`, matching the Hermes overflow-edit contract.
    /// If a continuation post fails after the edited head and earlier continuations landed, the
    /// failure carries real ids and a `partial_overflow` raw payload (`delivered_chunks`,
    /// `total_chunks`, `last_message_id`, `continuation_message_ids`) rather than losing them.
    async fn edit_message(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        _finalize: bool,
    ) -> SendResult {
        let formatted = markdown_to_slack(content);
        let chunks = truncate_message(&formatted, SLACK_MAX_MESSAGE_LENGTH, codepoint_len);
        let first_chunk = chunks.first().cloned().unwrap_or_default();
        let payload = json!({
            "channel": chat_id,
            "ts": message_id,
            "text": first_chunk,
        });
        if let Err(failure) = self.post_api("chat.update", &payload).await {
            return failure.into_send_result();
        }
        if chunks.len() <= 1 {
            return SendResult::ok(message_id);
        }
        let total = chunks.len() as u32;
        let mut continuation_ids: Vec<String> = Vec::with_capacity(chunks.len() - 1);
        let mut last_id = message_id.to_string();
        for chunk in &chunks[1..] {
            match self.post_chunk(chat_id, chunk, Some(message_id)).await {
                Ok((ts, _body)) => {
                    continuation_ids.push(ts.clone());
                    last_id = ts;
                }
                Err(failure) => {
                    let delivered = (1 + continuation_ids.len()) as u32;
                    let raw = json!({
                        "partial_overflow": true,
                        "delivered_chunks": delivered,
                        "total_chunks": total,
                        "last_message_id": last_id,
                        "continuation_message_ids": continuation_ids.clone(),
                    });
                    let mut result = failure.into_send_result();
                    result.message_id = Some(last_id);
                    result.continuation_message_ids = continuation_ids;
                    result.raw_response = Some(raw);
                    return result;
                }
            }
        }
        let last = continuation_ids
            .last()
            .cloned()
            .unwrap_or_else(|| message_id.to_string());
        SendResult::ok_split(last, continuation_ids)
    }

    /// `chat.delete`, best effort: the result is ignored (hermes logs it at debug level only).
    async fn delete_message(&self, chat_id: &str, message_id: &str) {
        let payload = json!({
            "channel": chat_id,
            "ts": message_id,
        });
        let _ = self.post_api("chat.delete", &payload).await;
    }

    /// Media uploads are implemented: one file per call through Slack's external upload flow.
    fn supports_media(&self) -> bool {
        true
    }

    /// Reactions are implemented through `reactions.add` / `reactions.remove`.
    fn supports_reactions(&self) -> bool {
        true
    }

    /// Rich cards are implemented: a Block Kit payload rides on `chat.postMessage`'s `blocks`
    /// argument (`_post_interactive_blocks`, adapter.py:4910-4921).
    fn supports_cards(&self) -> bool {
        true
    }

    /// Add an emoji reaction to `message_id` (a message `ts`) with `reactions.add`.
    ///
    /// The body is the reference's `_react(remove=False)` call — `channel`, `timestamp`, `name`
    /// (adapter.py:3246-3247) — with the name normalized by [`slack_reaction_name`] first, since a
    /// caller may hand over `:eyes:`, a glyph or an alias. A reaction Slack refuses
    /// (`already_reacted`, `missing_scope`, `invalid_name`, …) is reported as `false`: Slack answers
    /// HTTP 200 for those, so the `ok` field is what decides.
    async fn add_reaction(&self, chat_id: &str, message_id: &str, emoji: &str) -> bool {
        self.react(chat_id, message_id, emoji, "reactions.add")
            .await
    }

    /// Remove a reaction this bot added, with `reactions.remove` (same three arguments as the add).
    ///
    /// Slack's `no_reaction` ("this bot never reacted that way") and `missing_scope` failures surface
    /// as `false` for the same reason as on the add path: the call is judged by the envelope, never
    /// by the HTTP status alone.
    async fn remove_reaction(&self, chat_id: &str, message_id: &str, emoji: &str) -> bool {
        self.react(chat_id, message_id, emoji, "reactions.remove")
            .await
    }

    /// Upload one file through Slack's three-step external upload flow.
    ///
    /// The reference is hermes' `files_upload_v2` call — `channel=chat_id, file/content=…,
    /// filename=…, initial_comment=caption or "", thread_ts=thread_ts` (adapter.py:2931-2933 and
    /// the standalone sender at adapter.py:6627-6632) — which is the SDK wrapper around:
    ///
    /// 1. `POST https://slack.com/api/files.getUploadURLExternal` (`filename`, `length`) →
    ///    `{ok, upload_url, file_id}` (slack-sdk async_client.py:4700-4721);
    /// 2. `POST <upload_url>` with the bytes (async_client.py:4670-4686; the SDK posts raw bytes,
    ///    Slack also accepts `multipart/form-data`, which is what this adapter frames);
    /// 3. `POST https://slack.com/api/files.completeUploadExternal` with
    ///    `files=[{id,title}]`, `channel_id`, `initial_comment`, `thread_ts`
    ///    (async_client.py:4687-4698).
    ///
    /// Every step is fatal for the ones after it: a failed upload-URL request stops before any
    /// byte is sent, a failed upload stops before completion (Slack discards an upload that is
    /// never completed — `files.completeUploadExternal` "can only be called once"), and only a
    /// completed upload reports success, under the id described by [`completed_upload_id`].
    ///
    /// `caption` is the upload's `initial_comment`, mrkdwn-normalized the way the reference
    /// normalizes a standalone caption (adapter.py:6770); `reply_to` is the `thread_ts` the
    /// reference threads the share with (adapter.py:6630-6631).
    ///
    /// [`MediaSource::Url`] downloads the remote bytes through [`fetch_media_bytes`] — the same
    /// scheme, SSRF, redirect and byte-cap guard inbound attachments use, capped at
    /// [`SLACK_MAX_UPLOAD_BYTES`] — before entering the upload flow, mirroring hermes'
    /// `send_image` (`adapter.py:3400-3435`), which downloads a remote image and uploads it under
    /// `image.png` (the default [`media_filename`] for [`MediaKind::Image`]). A refused or failed
    /// download, or a failed upload step, degrades to the reference's text fallback: posting the
    /// caption and URL through [`Self::send`] in the same thread so the link is not lost.
    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        let fetched;
        let bytes: &[u8] = match &media.source {
            MediaSource::Bytes(bytes) => bytes.as_slice(),
            MediaSource::Url(url) => {
                let limits = MediaFetchLimits {
                    max_bytes: SLACK_MAX_UPLOAD_BYTES,
                    ..MediaFetchLimits::default()
                };
                match fetch_media_bytes(self.transport.as_ref(), url, &limits).await {
                    Ok(bytes) => {
                        fetched = bytes;
                        &fetched
                    }
                    Err(_) => {
                        return self
                            .send_url_text_fallback(
                                chat_id,
                                media.caption.as_deref(),
                                url,
                                reply_to,
                            )
                            .await;
                    }
                }
            }
        };
        if bytes.is_empty() {
            // `files.getUploadURLExternal` rejects a `length` of 0 with `missing_argument`.
            return SendResult::failed(
                "slack media upload: refusing to upload empty bytes",
                Some("bad_format"),
            );
        }
        if bytes.len() > SLACK_MAX_UPLOAD_BYTES {
            return SendResult::failed(
                format!(
                    "slack media upload: {} bytes exceeds the {} byte per-file upload cap",
                    bytes.len(),
                    SLACK_MAX_UPLOAD_BYTES
                ),
                Some("too_long"),
            );
        }

        let filename = media_filename(media);
        let mime = media_mime(media);
        let caption = media
            .caption
            .as_deref()
            .map(str::trim)
            .filter(|caption| !caption.is_empty())
            .map(markdown_to_slack)
            .map(|caption| caption.trim().to_string())
            .filter(|caption| !caption.is_empty());
        let thread_ts = reply_to.filter(|ts| !ts.is_empty());

        let (upload_url, file_id) = match self.request_upload_url(&filename, bytes.len()).await {
            Ok(located) => located,
            Err(failure) => {
                return self
                    .upload_failure_or_url_fallback(failure, chat_id, media, reply_to)
                    .await;
            }
        };
        if let Err(failure) = self
            .upload_bytes(&upload_url, &filename, &mime, bytes)
            .await
        {
            return self
                .upload_failure_or_url_fallback(failure, chat_id, media, reply_to)
                .await;
        }
        let completion = match self
            .complete_upload(&file_id, &filename, chat_id, caption.as_deref(), thread_ts)
            .await
        {
            Ok(body) => body,
            Err(failure) => {
                return self
                    .upload_failure_or_url_fallback(failure, chat_id, media, reply_to)
                    .await;
            }
        };
        SendResult::ok(completed_upload_id(&completion, &file_id))
    }

    /// Post a Block Kit card with `chat.postMessage`.
    ///
    /// `card` is either the `blocks` array itself or the object form
    /// `{"blocks": [...], "text": "…"}` — the pair `chat.postMessage` itself takes. The body is
    /// exactly the reference's card post: `channel`, `text` and `blocks`
    /// (`_post_interactive_blocks`, adapter.py:4914-4916), where `text` is the
    /// notification/accessibility fallback (`_post_chunks`, adapter.py:2287-2300: "``text`` stays
    /// the notification/accessibility fallback"). When the caller supplied no `text` it is derived
    /// from the card's own text objects by [`card_fallback_text`], so a notification is never
    /// blank; a card carrying no text at all (dividers, images, inputs only) posts without `text`,
    /// because Slack accepts a blocks-only message and placeholder copy would be invented words.
    ///
    /// Refused locally, with no request: a blank channel id, a `card` that is neither a blocks
    /// array nor an object with a `blocks` array, an empty blocks list, a block that is not an
    /// object with a `type` (Slack answers `invalid_blocks` for one of those and drops the WHOLE
    /// message — the reason `sanitize_blocks` exists, block_kit.py:574-596), and more than
    /// [`SLACK_MAX_BLOCKS`] blocks.
    ///
    /// Two things the reference does are not done here, both because of what this method is handed:
    /// the `thread_ts` a card is threaded with comes from metadata (`_post_interactive_blocks`,
    /// adapter.py:4917-4919), and this trait passes none; and the text objects are not clamped to
    /// Slack's 3000/150-character caps (`sanitize_blocks`, block_kit.py:582-593) — a caller-sized
    /// card is posted as given, and Slack's own `invalid_blocks` answer is reported as `bad_format`.
    ///
    /// Success is only the `ts` Slack returned, with the raw envelope in
    /// [`SendResult::raw_response`] the way `send` reports it (adapter.py:2269). `ok: false` on
    /// HTTP 200, a 4xx (400 `invalid_blocks` included), a 5xx or a transport error is a typed
    /// failure via [`card_error_kind`] / [`interpret_card`] — never a claimed delivery.
    async fn send_card(&self, chat_id: &str, card: &Value) -> SendResult {
        let channel = chat_id.trim();
        if channel.is_empty() {
            return SendResult::failed("slack send card: channel id is empty", Some("bad_format"));
        }
        let payload = match card_payload(card) {
            Ok(payload) => payload,
            Err(reason) => {
                return SendResult::failed(
                    format!("slack send card: {reason}"),
                    Some("bad_format"),
                );
            }
        };
        if payload.blocks.is_empty() {
            return SendResult::failed(
                "slack send card: the card carries no blocks",
                Some("bad_format"),
            );
        }
        if payload.blocks.len() > SLACK_MAX_BLOCKS {
            return SendResult::failed(
                format!(
                    "slack send card: {} blocks exceeds Slack's {} block per-message cap",
                    payload.blocks.len(),
                    SLACK_MAX_BLOCKS
                ),
                Some("too_long"),
            );
        }
        for (index, block) in payload.blocks.iter().enumerate() {
            if block_type(block).is_none() {
                return SendResult::failed(
                    format!("slack send card: block {index} is not an object carrying a `type`"),
                    Some("bad_format"),
                );
            }
        }

        let text = payload
            .text
            .map(str::to_string)
            .unwrap_or_else(|| card_fallback_text(payload.blocks));
        let mut body = json!({ "channel": channel, "blocks": payload.blocks });
        if !text.is_empty()
            && let Some(object) = body.as_object_mut()
        {
            object.insert("text".to_string(), json!(text));
        }
        let request =
            HttpRequest::json(self.api_url("chat.postMessage"), &body).bearer(&self.bot_token);
        match self.card_api_call(request).await {
            Ok(reply) => match message_ts(&reply) {
                Some(ts) => {
                    let mut result = SendResult::ok(ts);
                    result.raw_response = Some(reply);
                    result
                }
                None => SendResult::failed(
                    "slack chat.postMessage reply carried no message ts",
                    Some("unknown"),
                ),
            },
            Err(failure) => failure.into_send_result(),
        }
    }

    /// Slack streams a message natively through `chat.startStream` / `chat.appendStream`, so the
    /// native preview is advertised while the workspace accepts it.
    ///
    /// hermes answers false in two cases (`supports_draft_streaming`, adapter.py:2466-2475): a
    /// previous native attempt told it the app cannot stream (`_native_stream_unsupported`), or a
    /// link-preview behaviour is configured, because `chat.*Stream` carries no
    /// `unfurl_links`/`unfurl_media` controls. This port has no unfurl configuration surface, so
    /// only the first condition can apply: the flag is true until Slack refuses — and then it stays
    /// false, so the consumer never pays a doomed round trip twice.
    fn supports_draft_streaming(&self) -> bool {
        !self.native_stream_unsupported.load(Ordering::Relaxed)
    }

    /// Stream one frame through Slack's native streaming API — `chat.startStream` for the first
    /// frame of a `(channel, draft_id)` stream, `chat.appendStream` for every later one.
    ///
    /// Port of hermes `send_draft` (adapter.py:2483-2550) with its `_start_stream`
    /// (adapter.py:2552-2577) and `_seal_stream` (adapter.py:2631-2647):
    ///
    /// - `content` is the full accumulated text, as the reference documents ("``content`` is the
    ///   full accumulated text"). The first frame posts it; a later frame appends only the delta
    ///   past what the stream already shows, because `chat.appendStream` is append-only. A frame
    ///   identical to the sent text costs no request and reports the stream's `ts`
    ///   (adapter.py:2509-2510).
    /// - The consumer's trailing cursor glyph is stripped first ([`strip_stream_cursor`]), so a
    ///   glyph that marked "still streaming" does not survive into the finished message.
    /// - Stream state is per `(channel, draft_id)`: two drafts in one channel never append into each
    ///   other's message, and a new `draft_id` opens a new stream instead of reusing the previous
    ///   one. hermes keys by `(team, channel, thread_ts)` (`_stream_key`, adapter.py:2590-2600)
    ///   because its gateway stamps a `thread_id` on every frame; this trait hands `send_draft` no
    ///   metadata, so the identity the caller *can* express — the channel plus the draft being
    ///   animated — is the key.
    /// - Omitted against the reference, because no metadata reaches this method:
    ///   `chat.startStream`'s `thread_ts` anchor and its `recipient_user_id`/`recipient_team_id`
    ///   channel-recipient fields (`_start_stream`, adapter.py:2556-2568). A workspace that
    ///   requires them answers with an error, which surfaces as a typed failure below — never as a
    ///   claimed delivery.
    /// - A frame that rewrote the already-streamed prefix cannot be appended to: the stream is
    ///   sealed with `chat.stopStream` and the frame fails, so the consumer falls back to the
    ///   edit-based preview (adapter.py:2511-2516).
    /// - `message_not_in_streaming_state` — Slack sealed the message server-side — reopens a fresh
    ///   stream seeded with the still-unsent tail, keeping the full text as the new high-water mark
    ///   (adapter.py:2518-2535).
    /// - An error naming one of [`NATIVE_STREAM_UNSUPPORTED_MARKERS`] latches the unsupported state
    ///   exactly as the reference does (adapter.py:2540-2547): this and later frames fail without
    ///   another request, and [`supports_draft_streaming`](Self::supports_draft_streaming) turns
    ///   false. Any other failure keeps the send taxonomy (rate limits stay retryable, …).
    /// - Blank content or a blank channel is refused before any request, and every failure drops
    ///   the recorded stream so the next frame opens a fresh one instead of appending into a state
    ///   Slack no longer holds (adapter.py:2537-2538).
    async fn send_draft(&self, chat_id: &str, draft_id: u64, content: &str) -> SendResult {
        let chat_id = chat_id.trim();
        if chat_id.is_empty() {
            return SendResult::failed("slack send draft: channel id is empty", Some("bad_format"));
        }
        if content.trim().is_empty() {
            return SendResult::failed("slack send draft: content is empty", Some("bad_format"));
        }
        if self.native_stream_unsupported.load(Ordering::Relaxed) {
            return SendResult::failed(
                "slack native streaming is unsupported on this app; use the edit-based preview",
                Some("forbidden"),
            );
        }
        let text = strip_stream_cursor(content);
        if text.is_empty() {
            // The frame was nothing but a cursor glyph: there is no text to stream.
            return SendResult::failed(
                "slack send draft: frame carried no text once the cursor glyph was stripped",
                Some("bad_format"),
            );
        }
        let key = (chat_id.to_string(), draft_id);
        let Some(stream) = self.lock_streams().get(&key).cloned() else {
            return match self.start_stream_frame(chat_id, Some(&text)).await {
                Ok(ts) => {
                    {
                        let mut streams = self.lock_streams();
                        // Bound the map: a caller-supplied draft_id that never seals would
                        // otherwise grow it forever. Clearing only splits a stream in two.
                        const MAX_STREAMS: usize = 1024;
                        if streams.len() >= MAX_STREAMS && !streams.contains_key(&key) {
                            streams.clear();
                        }
                        streams.insert(
                            key,
                            NativeStream {
                                ts: ts.clone(),
                                sent: text,
                            },
                        );
                    }
                    SendResult::ok(ts)
                }
                Err(failure) => self.stream_failure(failure),
            };
        };
        if text == stream.sent {
            // Nothing new to append; the stream already shows this frame.
            return SendResult::ok(stream.ts);
        }
        if !text.starts_with(&stream.sent) {
            // The frame rewrote the prefix: an append-only stream cannot show that. Seal it so it
            // does not hang, forget it, and fail the frame so the consumer edits instead.
            self.lock_streams().remove(&key);
            let _ = self.seal_stream(chat_id, &stream.ts).await;
            return SendResult::failed(
                "slack send draft: frame rewrote the already-streamed text",
                Some("bad_format"),
            );
        }
        let delta = &text[stream.sent.len()..];
        match self.append_stream_frame(chat_id, &stream.ts, delta).await {
            Ok(()) => {
                self.lock_streams().insert(
                    key,
                    NativeStream {
                        ts: stream.ts.clone(),
                        sent: text,
                    },
                );
                SendResult::ok(stream.ts)
            }
            Err(failure) if failure.message.contains("message_not_in_streaming_state") => {
                // Slack sealed the message server-side. Reopen a fresh stream holding only the
                // unsent tail; `sent` keeps the full text so later deltas still diff correctly.
                match self.start_stream_frame(chat_id, Some(delta)).await {
                    Ok(ts) => {
                        self.lock_streams().insert(
                            key,
                            NativeStream {
                                ts: ts.clone(),
                                sent: text,
                            },
                        );
                        SendResult::ok(ts)
                    }
                    Err(failure) => {
                        self.lock_streams().remove(&key);
                        self.stream_failure(failure)
                    }
                }
            }
            Err(failure) => {
                self.lock_streams().remove(&key);
                self.stream_failure(failure)
            }
        }
    }

    /// `conversations.info`: `#name` plus the chat kind, falling back to `chat_id`/`channel`.
    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        let fallback = ChatInfo {
            name: chat_id.to_string(),
            chat_type: "channel".to_string(),
        };
        let url = format!(
            "{}/conversations.info?channel={}",
            self.api_base,
            encode_query_value(chat_id)
        );
        let request = HttpRequest::get(url).bearer(&self.bot_token);
        let body = match self.api_call(request).await {
            Ok(body) => body,
            Err(_) => return fallback,
        };
        let channel = match body.get("channel") {
            Some(channel) if channel.is_object() => channel,
            _ => return fallback,
        };
        let chat_type = if flag(channel, "is_im") {
            "dm"
        } else if flag(channel, "is_mpim") {
            "group"
        } else {
            "channel"
        };
        let name = match channel.get("name").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => format!("#{name}"),
            _ => chat_id.to_string(),
        };
        ChatInfo {
            name,
            chat_type: chat_type.to_string(),
        }
    }

    /// Slack mrkdwn renders fenced code blocks.
    fn supports_code_blocks(&self) -> bool {
        true
    }

    /// `send` chunks natively at [`SLACK_MAX_MESSAGE_LENGTH`], so the router must not truncate.
    fn splits_long_messages(&self) -> bool {
        true
    }

    fn max_message_length(&self) -> usize {
        SLACK_MAX_MESSAGE_LENGTH
    }

    /// The Slack Web API has no typing endpoint (typing lives in the Socket Mode RTM stream).
    async fn send_typing(&self, _chat_id: &str, _metadata: Option<Value>) {}
}

// ----- Outbound media: naming, multipart framing, receipts -----

/// Default filename and MIME type for a [`MediaKind`] with no caller-supplied values.
///
/// The reference always receives a real path and derives both from it (`filename=
/// os.path.basename(media_path)`, adapter.py:6628 / 2954); a Rust caller may hold bytes with
/// neither, so the kind supplies a plausible pair. Slack reads the type from the filename
/// extension as well as the part header, so the two stay consistent.
fn default_media_attachment(kind: MediaKind) -> (&'static str, &'static str) {
    match kind {
        MediaKind::Image => ("image.png", "image/png"),
        MediaKind::Video => ("video.mp4", "video/mp4"),
        MediaKind::Audio => ("audio.mp3", "audio/mpeg"),
        MediaKind::Document => ("attachment.bin", "application/octet-stream"),
    }
}

/// Filename sent as `files.getUploadURLExternal`'s `filename` and as the upload part's filename.
fn media_filename(media: &OutboundMedia) -> String {
    let (default_name, _) = default_media_attachment(media.kind);
    media
        .filename
        .as_deref()
        .map(sanitize_part_token)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| default_name.to_string())
}

/// MIME type of the upload part. Slack sniffs the bytes too, so a caller value is only used when
/// it actually looks like a type (`type/subtype`).
fn media_mime(media: &OutboundMedia) -> String {
    let (_, default_mime) = default_media_attachment(media.kind);
    media
        .mime
        .as_deref()
        .map(sanitize_part_token)
        .filter(|mime| mime.contains('/'))
        .unwrap_or_else(|| default_mime.to_string())
}

/// A fresh `multipart/form-data` boundary for one upload.
///
/// The delimiter must not occur inside the file, so it mixes the clock with a process counter
/// rather than being a constant. The clock read cannot fail a send: an unavailable or pre-epoch
/// system clock contributes a zero nonce and the counter still makes the token unique.
fn multipart_boundary() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    format!("----VIKRAMSlackUpload{nanos:016x}{seq:08x}")
}

/// `multipart/form-data` body for the upload POST: one `file` part carrying the bytes.
///
/// Slack's documented shape for this step is `-F <field>=@"<path>"` (or raw bytes); slack-sdk
/// names the part `file` for the external-upload lane, and `Content-Disposition` keeps the
/// filename so the file lands under the name `files.getUploadURLExternal` reserved.
fn encode_upload_multipart(boundary: &str, filename: &str, mime: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Judge the response to the pre-signed upload POST.
///
/// This is the one call in the module without an `ok` envelope: Slack answers it with HTTP 200 and
/// a plain-text receipt (`OK - 12`) and says to "check the HTTP status code to verify the file's
/// successful upload"; slack-sdk likewise only compares `status != 200`
/// (async_client.py:4678-4685). Two HTTP-200 bodies are still failures, because neither means the
/// bytes landed:
///
/// - a JSON envelope with `ok: false` (a proxy or an edge error answering in Slack's own shape),
///   reported with its error code and the 429 `Retry-After` rule;
/// - an HTML document, the login/captive-proxy page hermes diagnoses as a scope or auth problem
///   (adapter.py:1457-1460).
fn interpret_upload(response: &HttpResponse) -> Result<(), ApiFailure> {
    if !response.ok() {
        let body = response.json().unwrap_or(Value::Null);
        return Err(http_failure(response, &body));
    }
    if response.body.trim().starts_with('<') {
        return Err(ApiFailure::new(
            "slack file upload returned an HTML page instead of an upload receipt (usually a \
             scope, auth or proxy problem)",
            "forbidden",
        ));
    }
    if let Ok(body) = response.json()
        && body.get("ok").and_then(Value::as_bool) == Some(false)
    {
        let code = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        let failure = ApiFailure::new(
            format!("slack file upload error: {code}"),
            upload_error_kind(code),
        );
        return Err(if code == "ratelimited" {
            failure.retryable(response.retry_after)
        } else {
            failure
        });
    }
    Ok(())
}

/// Slack's upload-specific `error` codes → [`crate::platform::SEND_ERROR_KINDS`].
///
/// The text lane keeps [`error_kind`] untouched; this table only refines what the file endpoints
/// (all of these reach the caller through `files_upload_v2` in hermes) mean for a delivery ledger:
/// "this team forbids uploads" is not worth retrying, "the file id is gone" is not found.
fn upload_error_kind(code: &str) -> &'static str {
    if matches!(
        code,
        "file_upload_size_restricted" | "snippet_too_large" | "alt_txt_too_large"
    ) {
        return "too_long";
    }
    if matches!(
        code,
        "access_denied"
            | "no_permission"
            | "not_allowed_token_type"
            | "missing_scope"
            | "file_uploads_disabled"
            | "file_uploads_except_images_disabled"
            | "file_type_not_allowed"
            | "posting_to_channel_denied"
            | "user_is_external_guest"
            | "restricted_action"
            | "not_authed"
            | "invalid_auth"
            | "token_revoked"
            | "account_inactive"
    ) {
        return "forbidden";
    }
    match code {
        "file_not_found" | "channel_not_found" | "invalid_channel" => "not_found",
        "ratelimited" => "rate_limited",
        other => error_kind(other),
    }
}

/// The id a completed upload is reported under: the shared message `ts` when Slack returned one,
/// else the file id.
///
/// hermes reads the id out of the upload reply in this order (adapter.py:6636-6650):
/// `file.shares.*.<channel>[0].ts` → `file.timestamp` → `ts`. The completion envelope carries the
/// file under `files[0]` (`files.completeUploadExternal` response), while share paths answer with a
/// single `file`, so both shapes are walked. When none of the three carries an id the file's own
/// `id` is reported instead of a null message id: the upload *did* complete, and a ledger entry
/// with no id at all would lose the only handle the file has. Never invents an id Slack did not
/// return — the last resort is the id `files.getUploadURLExternal` handed out for this upload.
fn completed_upload_id(body: &Value, file_id: &str) -> String {
    let file = body
        .get("file")
        .filter(|file| file.is_object())
        .or_else(|| {
            body.get("files")
                .and_then(Value::as_array)
                .and_then(|files| files.first())
        });
    if let Some(ts) = file.and_then(share_ts) {
        return ts;
    }
    if let Some(ts) = file.and_then(timestamp_field) {
        return ts;
    }
    if let Some(ts) = non_empty_str(body.get("ts")) {
        return ts.to_string();
    }
    if let Some(id) = file.and_then(|file| non_empty_str(file.get("id"))) {
        return id.to_string();
    }
    file_id.to_string()
}

/// First `shares.<bucket>.<channel>[0].ts` in a file object (the shared message's timestamp).
fn share_ts(file: &Value) -> Option<String> {
    let shares = file.get("shares")?.as_object()?;
    for bucket in shares.values() {
        let Some(channels) = bucket.as_object() else {
            continue;
        };
        for entries in channels.values() {
            let Some(shared) = entries.as_array().and_then(|list| list.first()) else {
                continue;
            };
            if let Some(ts) = non_empty_str(shared.get("ts")) {
                return Some(ts.to_string());
            }
        }
    }
    None
}

/// `file.timestamp`, which a file object carries as a number in the documented payload shape and
/// as a string in some SDK generations.
fn timestamp_field(file: &Value) -> Option<String> {
    match file.get("timestamp") {
        Some(Value::Number(number)) => Some(number.to_string()),
        other => non_empty_str(other).map(str::to_string),
    }
}

/// `value` when it is a non-empty JSON string.
fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Whether a Slack event declares a bot/app sender (`_event_declares_bot_sender`, adapter.py:
/// 2843-2857): `bot_id`, `bot_profile`, `subtype=bot_message`, `user_profile.is_bot`, or an
/// app-originated event (`app_id` without a human `client_msg_id`).
fn event_declares_bot_sender(event: &Value) -> bool {
    if non_empty_str(event.get("bot_id")).is_some()
        || event
            .get("bot_profile")
            .is_some_and(|value| !value.is_null())
        || event.get("subtype").and_then(Value::as_str) == Some("bot_message")
        || event.get("is_bot").and_then(Value::as_bool) == Some(true)
        || event
            .get("user_profile")
            .and_then(|profile| profile.get("is_bot"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        return true;
    }
    non_empty_str(event.get("app_id")).is_some() && event.get("client_msg_id").is_none()
}

/// Text for a Slack message event: its flat `text` when present, otherwise text recovered from
/// Block Kit `blocks`, legacy `attachments`, or `files` (file shares).
fn extract_slack_event_text(event: &Value) -> String {
    if let Some(text) = non_empty_str(event.get("text")) {
        return text.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(blocks) = event.get("blocks") {
        let text = extract_slack_blocks_text(blocks);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    if let Some(attachments) = event.get("attachments") {
        let text = extract_slack_attachments_text(attachments);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    if let Some(files) = event.get("files") {
        let text = extract_slack_files_text(files);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    parts.join("\n").trim().to_string()
}

/// Readable text from a Block Kit `blocks` array (`rich_text` sections/quotes/lists/code, `section`,
/// `header`, `context`, and tabular blocks), mirroring hermes' `_extract_text_from_slack_blocks`.
fn extract_slack_blocks_text(blocks: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    collect_slack_blocks(blocks, &mut lines);
    lines
        .into_iter()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn push_slack_line(lines: &mut Vec<String>, text: impl AsRef<str>) {
    let text = text.as_ref().trim();
    if !text.is_empty() {
        lines.push(text.to_string());
    }
}

fn collect_slack_blocks(blocks: &Value, lines: &mut Vec<String>) {
    if let Some(items) = blocks.as_array() {
        for item in items {
            collect_slack_blocks(item, lines);
        }
        return;
    }
    let Some(object) = blocks.as_object() else {
        return;
    };
    let block_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    match block_type {
        "rich_text" => {
            if let Some(elements) = object.get("elements") {
                collect_slack_rich_elements(elements, lines, 0, "");
            }
        }
        "section" | "header" => {
            if let Some(text) = text_object_text(object.get("text")) {
                push_slack_line(lines, text);
            }
            if let Some(fields) = object.get("fields").and_then(Value::as_array) {
                for field in fields {
                    if let Some(text) = text_object_text(Some(field)) {
                        push_slack_line(lines, text);
                    }
                }
            }
        }
        "context" => {
            if let Some(elements) = object.get("elements").and_then(Value::as_array) {
                for element in elements {
                    if let Some(text) = text_object_text(Some(element)) {
                        push_slack_line(lines, text);
                    } else {
                        push_slack_line(lines, render_slack_inline_element(element));
                    }
                }
            }
        }
        "table" => collect_slack_table_rows(object.get("rows"), lines),
        _ => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                push_slack_line(lines, text);
            }
            if let Some(elements) = object.get("elements") {
                collect_slack_rich_elements(elements, lines, 0, "");
            }
        }
    }
}

fn collect_slack_rich_elements(
    elements: &Value,
    lines: &mut Vec<String>,
    quote_depth: usize,
    bullet: &str,
) {
    if let Some(items) = elements.as_array() {
        for item in items {
            collect_slack_rich_elements(item, lines, quote_depth, bullet);
        }
        return;
    }
    let Some(object) = elements.as_object() else {
        return;
    };
    let element_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    match element_type {
        "rich_text_section" => {
            let rendered = object
                .get("elements")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(render_slack_inline_element)
                        .collect::<String>()
                })
                .unwrap_or_default();
            let prefix = format!("{}{}", ">".repeat(quote_depth), bullet);
            let line = if prefix.is_empty() {
                rendered
            } else if quote_depth > 0 {
                format!("{prefix} {rendered}")
            } else {
                format!("{prefix}{rendered}")
            };
            push_slack_line(lines, line);
        }
        "rich_text_quote" => {
            if let Some(inner) = object.get("elements") {
                collect_slack_rich_elements(inner, lines, quote_depth + 1, bullet);
            }
        }
        "rich_text_list" => {
            let style = object.get("style").and_then(Value::as_str).unwrap_or("");
            if let Some(items) = object.get("elements").and_then(Value::as_array) {
                for (index, item) in items.iter().enumerate() {
                    let item_bullet = if style == "bullet" {
                        "• ".to_string()
                    } else {
                        format!("{}. ", index + 1)
                    };
                    let mut item_lines = Vec::new();
                    collect_slack_rich_elements(item, &mut item_lines, quote_depth, &item_bullet);
                    lines.extend(item_lines);
                }
            }
        }
        "rich_text_preformatted" => {
            let rendered = object
                .get("elements")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|child| {
                            if child.get("type").and_then(Value::as_str)
                                == Some("rich_text_section")
                            {
                                child
                                    .get("elements")
                                    .and_then(Value::as_array)
                                    .map(|parts| {
                                        parts
                                            .iter()
                                            .map(render_slack_inline_element)
                                            .collect::<String>()
                                    })
                                    .unwrap_or_default()
                            } else {
                                render_slack_inline_element(child)
                            }
                        })
                        .filter(|line| !line.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if !rendered.trim().is_empty() {
                push_slack_line(lines, format!("```\n{rendered}\n```"));
            }
        }
        _ => {
            let rendered = render_slack_inline_element(elements);
            push_slack_line(lines, rendered);
        }
    }
}

fn render_slack_inline_element(element: &Value) -> String {
    let Some(object) = element.as_object() else {
        return String::new();
    };
    let element_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    let string_field = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
    };
    match element_type {
        "text" => string_field("text").to_string(),
        "user" => {
            let id = string_field("user_id");
            if id.is_empty() {
                String::new()
            } else {
                format!("<@{id}>")
            }
        }
        "channel" => {
            let id = string_field("channel_id");
            if id.is_empty() {
                String::new()
            } else {
                format!("<#{id}>")
            }
        }
        "usergroup" => {
            let id = string_field("usergroup_id");
            if id.is_empty() {
                String::new()
            } else {
                format!("<!subteam^{id}>")
            }
        }
        "team" => {
            let id = string_field("team_id");
            if id.is_empty() {
                String::new()
            } else {
                format!("<!team^{id}>")
            }
        }
        "broadcast" => {
            let range = string_field("range");
            format!("<!{}>", if range.is_empty() { "here" } else { range })
        }
        "emoji" => {
            let name = string_field("name");
            if name.is_empty() {
                String::new()
            } else {
                format!(":{name}:")
            }
        }
        "date" => string_field("fallback").to_string(),
        "color" => string_field("value").to_string(),
        "link" => {
            let url = string_field("url");
            let label = string_field("text");
            if !label.is_empty() && !url.is_empty() && label != url {
                format!("{label} ({url})")
            } else if !url.is_empty() {
                url.to_string()
            } else {
                label.to_string()
            }
        }
        _ => {
            let text = string_field("text");
            if !text.is_empty() {
                text.to_string()
            } else {
                let fallback = string_field("fallback");
                if !fallback.is_empty() {
                    fallback.to_string()
                } else {
                    string_field("url").to_string()
                }
            }
        }
    }
}

fn collect_slack_table_rows(rows: Option<&Value>, lines: &mut Vec<String>) {
    let Some(rows) = rows.and_then(Value::as_array) else {
        return;
    };
    for row in rows {
        let Some(cells) = row.as_array() else {
            continue;
        };
        let rendered = cells
            .iter()
            .map(collect_slack_cell_text)
            .collect::<Vec<_>>()
            .join(" | ");
        let rendered = rendered.trim_matches(|ch: char| ch == '|' || ch.is_whitespace());
        if !rendered.is_empty() {
            push_slack_line(lines, rendered);
        }
    }
}

fn collect_slack_cell_text(cell: &Value) -> String {
    fn walk(node: &Value, parts: &mut Vec<String>) {
        match node {
            Value::Array(items) => {
                for item in items {
                    walk(item, parts);
                }
            }
            Value::Object(object) => {
                if let Some(text) = object.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    parts.push(text.to_string());
                }
                for child in object.values() {
                    walk(child, parts);
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    walk(cell, &mut parts);
    parts.join(" ").trim().to_string()
}

/// Text from legacy Slack `attachments` (pretext/title/text/fields/blocks/fallback), skipping
/// permalink echoes of our own message (`is_msg_unfurl`).
fn extract_slack_attachments_text(attachments: &Value) -> String {
    let Some(items) = attachments.as_array() else {
        return String::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for attachment in items {
        let Some(object) = attachment.as_object() else {
            continue;
        };
        if object.get("is_msg_unfurl").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let before = lines.len();
        for key in ["pretext", "title", "text"] {
            if let Some(text) = non_empty_str(object.get(key)) {
                push_slack_line(&mut lines, text);
            }
        }
        if let Some(fields) = object.get("fields").and_then(Value::as_array) {
            for field in fields {
                for key in ["title", "value"] {
                    if let Some(text) = non_empty_str(field.get(key)) {
                        push_slack_line(&mut lines, text);
                    }
                }
            }
        }
        if let Some(blocks) = object.get("blocks") {
            let text = extract_slack_blocks_text(blocks);
            if !text.is_empty() {
                push_slack_line(&mut lines, text);
            }
        }
        if lines.len() == before
            && let Some(fallback) = non_empty_str(object.get("fallback"))
        {
            push_slack_line(&mut lines, fallback);
        }
    }
    lines.join("\n")
}

/// Text placeholder for file shares when the message carries no flat `text`: names each file (and
/// optional type/comment) so the event is not dropped as empty.
fn extract_slack_files_text(files: &Value) -> String {
    let Some(items) = files.as_array() else {
        return String::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for file in items {
        let Some(object) = file.as_object() else {
            continue;
        };
        let title = non_empty_str(object.get("title"));
        let name = non_empty_str(object.get("name"));
        let fallback = non_empty_str(object.get("id"));
        let Some(label) = title.or(name).or(fallback) else {
            continue;
        };
        let mut line = format!("[file] {label}");
        if let Some(name) = name
            && Some(name) != title
        {
            line.push_str(&format!(" ({name})"));
        }
        if let Some(kind) = non_empty_str(object.get("pretty_type"))
            .or_else(|| non_empty_str(object.get("filetype")))
            .or_else(|| non_empty_str(object.get("mimetype")))
        {
            line.push_str(&format!(" ({kind})"));
        }
        lines.push(line);
        if let Some(comment) = non_empty_str(object.get("initial_comment")) {
            lines.push(comment.to_string());
        }
    }
    lines.join("\n")
}

// ----- Rich cards: Block Kit payloads -----

/// Slack's hard cap on the blocks in one message (`MAX_BLOCKS`, block_kit.py:35; `sanitize_blocks`
/// clamps to it at block_kit.py:657). A longer payload is answered with `invalid_blocks`.
pub const SLACK_MAX_BLOCKS: usize = 50;

/// A caller's card, split into the two values `chat.postMessage` takes: the blocks, and the
/// caller's own `text` fallback when it sent the object form.
struct CardPayload<'a> {
    blocks: &'a [Value],
    text: Option<&'a str>,
}

/// Split a `card` argument into blocks plus an optional caller-supplied `text`.
///
/// Two shapes are accepted, matching how Slack spells the pair on `chat.postMessage`
/// (`channel`, `text`, `blocks` — adapter.py:4914-4916):
///
/// - the bare blocks array, `[{"type": "header", …}, …]`;
/// - the object form, `{"blocks": [...], "text": "…"}` — `text` is optional, and blank or
///   non-string values are treated as absent so they cannot become an empty notification.
///
/// Anything else (a string, a number, an object with no `blocks` array) is not a payload Slack can
/// render, so it is refused with the reason and no request at all.
fn card_payload(card: &Value) -> Result<CardPayload<'_>, String> {
    match card {
        Value::Array(blocks) => Ok(CardPayload { blocks, text: None }),
        Value::Object(object) => {
            let Some(blocks) = object.get("blocks").and_then(Value::as_array) else {
                return Err(
                    "a card object must carry a `blocks` array (Block Kit blocks, optionally \
                     alongside a `text` fallback)"
                        .to_string(),
                );
            };
            let text = object
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty());
            Ok(CardPayload { blocks, text })
        }
        other => Err(format!(
            "a card must be a Block Kit blocks array or an object with a `blocks` array, got {}",
            json_type_name(other)
        )),
    }
}

/// The `type` of one block, when it is a non-empty string.
///
/// This is the one structural field every Block Kit block has, and the one `sanitize_blocks` checks
/// before it keeps a block at all (`if not isinstance(block, dict) or not block.get("type"):
/// continue`, block_kit.py:601-603). Slack answers a block without it with `invalid_blocks`, which
/// fails the whole message (block_kit.py:577-580), so the caller is told instead.
fn block_type(block: &Value) -> Option<&str> {
    block
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|block_type| !block_type.is_empty())
}

/// The `text` of one Block Kit text object (`{"type": "plain_text", "text": "…"}`), trimmed.
fn text_object_text(text_object: Option<&Value>) -> Option<&str> {
    text_object
        .and_then(|object| object.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// A plain-text notification fallback derived from the card itself.
///
/// Every Block Kit payload should ship a `text` fallback: Slack uses it for the notification
/// preview, for screen readers and for old clients (block_kit.py:20-22), and the reference always
/// has the rendered mrkdwn string to hand over as "the notification/accessibility fallback"
/// (adapter.py:2289-2298). A card reaches this adapter without one, so the visible text objects
/// inside the blocks are read back out, in reading order:
///
/// - `block.text.text` — the text object a `header` or `section` block carries;
/// - `block.fields[*].text` — a `section`'s field columns;
/// - `block.elements[*].text` — a `context`'s elements.
///
/// Lines are joined with newlines and clamped to [`SLACK_MAX_MESSAGE_LENGTH`] (the same budget
/// `send` splits at), so one huge section cannot bloat the notification. An empty result means the
/// card carries no text at all — dividers, images or input elements only — and the caller posts the
/// blocks without a `text` field rather than inventing copy.
fn card_fallback_text(blocks: &[Value]) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for block in blocks {
        if let Some(text) = text_object_text(block.get("text")) {
            lines.push(text);
        }
        for key in ["fields", "elements"] {
            let Some(items) = block.get(key).and_then(Value::as_array) else {
                continue;
            };
            for item in items {
                if let Some(text) = text_object_text(Some(item)) {
                    lines.push(text);
                }
            }
        }
    }
    let joined = lines.join("\n");
    truncate_message(joined.trim(), SLACK_MAX_MESSAGE_LENGTH, codepoint_len)
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// The JSON type of `value`, so a refusal says what arrived instead of only what was wanted.
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Slack's card-payload error codes → [`crate::platform::SEND_ERROR_KINDS`].
///
/// A card Slack cannot parse is a payload problem the caller owns and can fix, so the Block Kit
/// validation codes are `bad_format`; `invalid_blocks` is exactly the failure `sanitize_blocks`
/// exists to prevent, because it fails the WHOLE call rather than one block (block_kit.py:577-580).
/// Every other code keeps the text lane's table ([`error_kind`]).
fn card_error_kind(code: &str) -> &'static str {
    match code {
        "invalid_blocks"
        | "invalid_blocks_format"
        | "invalid_arguments"
        | "invalid_arg_name"
        | "invalid_array_arg"
        | "invalid_form_data"
        | "too_many_blocks"
        | "no_text" => "bad_format",
        other => error_kind(other),
    }
}

/// [`interpret`] for the card lane: the `ok` envelope decides, as everywhere else, and a bare HTTP
/// 400 — Slack's answer to a payload it could not parse — is `bad_format` rather than the
/// `transient` the generic status table picks for a 4xx it does not otherwise know (re-sending the
/// same malformed card cannot help).
fn interpret_card(response: &HttpResponse) -> Result<Value, ApiFailure> {
    match interpret_with(response, card_error_kind) {
        Err(mut failure) if response.status == 400 => {
            failure.kind = "bad_format";
            failure.retryable = false;
            failure.retry_after = None;
            Err(failure)
        }
        other => other,
    }
}

// ----- Native draft streaming: cursor glyphs and feature-gate markers -----

/// The trailing glyphs the stream consumer draws as a cursor (`_STREAM_CURSOR_GLYPHS`,
/// adapter.py:2461), read as the reference spells them: `U+2589` (▉), `U+258D` (▍), `U+258C` (▌)
/// and `U+2026` (…).
const STREAM_CURSOR_GLYPHS: [&str; 4] = ["\u{2589}", "\u{258d}", "\u{258c}", "\u{2026}"];

/// Slack error codes that mean this app/workspace cannot use the native stream at all
/// (`_NATIVE_STREAM_UNSUPPORTED_MARKERS`, adapter.py:2462-2464; the reference selects the
/// edit-based transport after the first one).
const NATIVE_STREAM_UNSUPPORTED_MARKERS: [&str; 8] = [
    "not_allowed",
    "missing_scope",
    "feature_not_enabled",
    "invalid_method",
    "unknown_method",
    "method_deprecated",
    "not_authed",
    "streaming_not_allowed",
];

/// The frame without the consumer's trailing cursor glyph (`_strip_stream_cursor`,
/// adapter.py:2477-2481).
///
/// The stream APIs are append-only, so a cursor glyph sent once would stay in the finished message
/// forever: it is stripped, and the whitespace it left behind with it. Only a glyph that is the
/// last non-whitespace character is removed; text that merely contains one travels untouched. When
/// no glyph trails the frame the original string is returned unchanged, exactly as the reference
/// does (it returns `text`, not the stripped copy, in that arm).
fn strip_stream_cursor(text: &str) -> String {
    let stripped = text.trim_end();
    match STREAM_CURSOR_GLYPHS
        .iter()
        .find(|glyph| stripped.ends_with(**glyph))
    {
        Some(glyph) => stripped[..stripped.len() - glyph.len()]
            .trim_end()
            .to_string(),
        None => text.to_string(),
    }
}

// ----- Reactions: emoji-name normalization -----

/// Aliases the reference folds onto a single glyph, read back into Slack's canonical name.
///
/// hermes' `_REACTION_EMOJI_MAP` (adapter.py:3842-3845) maps *names* to glyphs for inbound
/// reactions; two of its entries are two spellings of one glyph (`"thumbsup": "👍", "+1": "👍"`,
/// `"thumbsdown"`/`"-1"`, `"white_check_mark"`/`"heavy_check_mark"`). Outbound, the bot has to name
/// the emoji Slack's API knows, so the table below is that equivalency read backwards: every member
/// of a pair canonicalizes to the name the reference itself uses when it reacts (`white_check_mark`,
/// `x`, `eyes` — adapter.py:3297 / 3284). Names outside the table are not touched.
const SLACK_CANONICAL_EMOJI: &[(&str, &str)] = &[
    ("thumbsup", "thumbsup"),
    ("+1", "thumbsup"),
    ("thumbsdown", "thumbsdown"),
    ("-1", "thumbsdown"),
    ("white_check_mark", "white_check_mark"),
    ("heavy_check_mark", "white_check_mark"),
    ("x", "x"),
    ("no_entry", "no_entry"),
    ("warning", "warning"),
    ("rotating_light", "rotating_light"),
    ("eyes", "eyes"),
    ("rocket", "rocket"),
    ("tada", "tada"),
    ("fire", "fire"),
    ("wave", "wave"),
];

/// The glyph each canonical name renders as, so a caller may pass `👍` where a name is expected.
///
/// This is hermes' `_REACTION_EMOJI_MAP` with duplicates collapsed onto the canonical name; the
/// glyphs are stored without the `U+FE0F` variation selector so either spelling matches
/// ([`glyph_name`] strips it from the input).
const SLACK_EMOJI_GLYPHS: &[(&str, &str)] = &[
    ("thumbsup", "\u{1f44d}"),
    ("thumbsdown", "\u{1f44e}"),
    ("white_check_mark", "\u{2705}"),
    ("x", "\u{274c}"),
    ("no_entry", "\u{26d4}"),
    ("warning", "\u{26a0}"),
    ("rotating_light", "\u{1f6a8}"),
    ("eyes", "\u{1f440}"),
    ("rocket", "\u{1f680}"),
    ("tada", "\u{1f389}"),
    ("fire", "\u{1f525}"),
    ("wave", "\u{1f44b}"),
];

/// The `name` value `reactions.add` / `reactions.remove` should send for a caller's emoji.
///
/// The reference passes its own constant names straight through (`"eyes"`,
/// `"white_check_mark"` — adapter.py:3284 / 3297) and strips colons wherever it compares a name it
/// read back from Slack (adapter.py:3887 / 3975, `adapter_reactions_context.py:35`). This port
/// accepts all three shapes a caller may plausibly hold, in this order:
///
/// 1. a glyph (`👍`, with or without `U+FE0F`) becomes its name — the reference's map read
///    backwards;
/// 2. surrounding colons are stripped (`:eyes:` → `eyes`) and the result is trimmed;
/// 3. an alias collapses to Slack's canonical name ([`SLACK_CANONICAL_EMOJI`]): `+1` → `thumbsup`,
///    `heavy_check_mark` → `white_check_mark`. A skin-tone suffix (`thumbsup::skin-tone-2`) keeps
///    its base name as written — the suffix is part of the name Slack matches, not an alias.
///
/// `None` means "send nothing": blank input, colons only, or a name carrying a character Slack's
/// name grammar has no room for (the reference's own character class for a name is word characters
/// plus `+`, `'`, `-` and the `:` that separates a skin tone —
/// `adapter_reactions_context.py:21`).
pub fn slack_reaction_name(emoji: &str) -> Option<String> {
    let trimmed = emoji.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(name) = glyph_name(trimmed) {
        return Some(name.to_string());
    }
    let name = trimmed.trim_matches(':').trim();
    if name.is_empty() {
        return None;
    }
    let spells_a_name = name
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '+' | '-' | '_' | '\'' | ':'));
    if !spells_a_name {
        return None;
    }
    Some(canonical_emoji_name(name).to_string())
}

/// Slack's canonical name for a glyph (`👍` → `thumbsup`), ignoring a trailing `U+FE0F`.
fn glyph_name(glyph: &str) -> Option<&'static str> {
    let bare = glyph.trim_end_matches('\u{fe0f}');
    SLACK_EMOJI_GLYPHS
        .iter()
        .find(|(_, candidate)| *candidate == bare)
        .map(|(name, _)| *name)
}

/// Slack's canonical name for a name or alias (`+1` → `thumbsup`), else `name` unchanged.
fn canonical_emoji_name(name: &str) -> &str {
    // A skin-tone suffix is a matched part of the name, not an alias of one.
    if name.contains(':') {
        return name;
    }
    let lowered = name.to_ascii_lowercase();
    SLACK_CANONICAL_EMOJI
        .iter()
        .find(|(alias, _)| *alias == lowered)
        .map(|(_, canonical)| *canonical)
        .unwrap_or(name)
}

// ----- Slack Web API reply interpretation -----

/// One failed Web API call, before it becomes a [`SendResult`].
///
/// Kept separate so failures stay small on the stack and the mapping to the send taxonomy lives
/// in exactly one place ([`ApiFailure::into_send_result`]).
struct ApiFailure {
    message: String,
    kind: &'static str,
    retryable: bool,
    retry_after: Option<f64>,
}

impl ApiFailure {
    fn new(message: impl Into<String>, kind: &'static str) -> Self {
        Self {
            message: message.into(),
            kind,
            retryable: false,
            retry_after: None,
        }
    }

    fn retryable(mut self, retry_after: Option<f64>) -> Self {
        self.retryable = true;
        self.retry_after = retry_after;
        self
    }

    fn into_send_result(self) -> SendResult {
        let result = SendResult::failed(self.message, Some(self.kind));
        if self.retryable {
            result.retryable(self.retry_after)
        } else {
            result
        }
    }
}

/// Judge a Slack reply: transport-level status first, then the `ok` field of the envelope.
fn interpret(response: &HttpResponse) -> Result<Value, ApiFailure> {
    interpret_with(response, error_kind)
}

/// [`interpret`] with a caller-supplied error-code table.
///
/// The file endpoints answer with codes the text lane never sees (`file_not_found`,
/// `file_uploads_disabled`, …), so they classify through [`upload_error_kind`] instead of
/// [`error_kind`]; everything else about the envelope is judged identically.
fn interpret_with(
    response: &HttpResponse,
    kinds: fn(&str) -> &'static str,
) -> Result<Value, ApiFailure> {
    let body = match response.json() {
        Ok(body) => body,
        Err(err) => {
            return Err(ApiFailure::new(
                format!("slack reply was not json: {err}"),
                "unknown",
            ));
        }
    };
    if !response.ok() {
        return Err(http_failure(response, &body));
    }
    if body.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(body);
    }
    let code = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown_error");
    let failure = ApiFailure::new(format!("slack api error: {code}"), kinds(code));
    if code == "ratelimited" {
        return Err(failure.retryable(response.retry_after));
    }
    Err(failure)
}

/// Map a non-2xx status to the send taxonomy. hermes never sees these as statuses (the SDK raises
/// on them); the classification mirrors how the bot should react.
fn http_failure(response: &HttpResponse, body: &Value) -> ApiFailure {
    let detail = body
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("http {}", response.status));
    let message = format!("slack api error: {detail}");
    match response.status {
        429 => ApiFailure::new(message, "rate_limited").retryable(response.retry_after),
        401 | 403 => ApiFailure::new(message, "forbidden"),
        404 => ApiFailure::new(message, "not_found"),
        _ => ApiFailure::new(message, "transient").retryable(response.retry_after),
    }
}

/// Slack's `error` codes → [`crate::platform::SEND_ERROR_KINDS`].
fn error_kind(code: &str) -> &'static str {
    match code {
        "ratelimited" => "rate_limited",
        "channel_not_found" => "not_found",
        "not_in_channel" | "is_archived" | "not_authed" | "invalid_auth" | "token_revoked" => {
            "forbidden"
        }
        "msg_too_long" => "too_long",
        _ => "unknown",
    }
}

/// `ts` of a posted message: top-level on `chat.postMessage`, nested under `message` on updates.
fn message_ts(body: &Value) -> Option<String> {
    body.get("ts")
        .and_then(Value::as_str)
        .or_else(|| body.get("message")?.get("ts")?.as_str())
        .map(str::to_string)
}

/// Is `field` present and `true`? (Slack sends `false` for the kinds it does not apply.)
fn flag(object: &Value, field: &str) -> bool {
    object.get(field).and_then(Value::as_bool) == Some(true)
}

/// Percent-encode one query-string value (channel ids are usually alphanumeric, but never assume).
fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

// ----- Markdown → mrkdwn -----

/// Convert standard Markdown to Slack mrkdwn.
///
/// `**bold**` becomes `*bold*`, `__italic__` and `*italic*` become `_italic_`, `[label](url)`
/// becomes `<url|label>` and an ATX heading (`# heading`) becomes `*heading*`. Fenced code blocks
/// are carried through verbatim — conversion never rewrites code.
pub fn markdown_to_slack(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut stash = Stash::default();
    // Order matters: protect code, then headings (which swallow their own emphasis), then links,
    // then emphasis from strongest to weakest so `**` is gone before single `*` runs.
    let protected = protect_fences(text, &mut stash);
    let mut out = convert_headings(&protected, &mut stash);
    out = convert_links(&out, &mut stash);
    out = convert_emphasis(&out, "**", "*", "*", &mut stash);
    out = convert_emphasis(&out, "__", "_", "_", &mut stash);
    out = convert_emphasis(&out, "*", "_", "_", &mut stash);
    stash.restore(&out)
}

/// Converted spans hidden behind `\u{0}SL<n>\u{0}` keys so later passes cannot touch them.
#[derive(Default)]
struct Stash {
    items: Vec<String>,
}

impl Stash {
    /// Hide `value` and return the placeholder that stands in for it.
    fn store(&mut self, value: String) -> String {
        let key = format!("\u{0}SL{}\u{0}", self.items.len());
        self.items.push(value);
        key
    }

    /// Replace every placeholder in `text` with the span it hides.
    fn restore(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find('\u{0}') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            if let Some(tail) = after.strip_prefix("SL")
                && let Some((index, consumed)) = parse_placeholder_tail(tail)
            {
                match self.items.get(index) {
                    Some(value) => out.push_str(value),
                    None => out.push('\u{0}'),
                }
                rest = &tail[consumed..];
                continue;
            }
            out.push('\u{0}');
            rest = after;
        }
        out.push_str(rest);
        out
    }
}

/// `SL<digits>\u{0}` tail → `(index, bytes consumed from the front of the tail)`.
fn parse_placeholder_tail(tail: &str) -> Option<(usize, usize)> {
    let digits = tail.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || !tail[digits..].starts_with('\u{0}') {
        return None;
    }
    let index = tail[..digits].parse::<usize>().ok()?;
    Some((index, digits + 1))
}

/// Move every fenced code block behind a placeholder, terminator included.
fn protect_fences(text: &str, stash: &mut Stash) -> String {
    let mut out = String::with_capacity(text.len());
    let mut block = String::new();
    let mut open: Option<(char, usize)> = None;
    for line in text.split_inclusive('\n') {
        let (body, _) = split_line_terminator(line);
        match open {
            Some((marker, run)) => {
                block.push_str(line);
                if is_fence_close(body, marker, run) {
                    out.push_str(&stash.store(std::mem::take(&mut block)));
                    open = None;
                }
            }
            None => match fence_open(body) {
                Some(fence) => {
                    open = Some(fence);
                    block.push_str(line);
                }
                None => out.push_str(line),
            },
        }
    }
    // An unterminated fence is not a code block; leave it exactly as it came in.
    out.push_str(&block);
    out
}

/// Split a line into its content and its `\r?\n` terminator (`""` on the last line).
fn split_line_terminator(line: &str) -> (&str, &str) {
    let content = line.trim_end_matches(&['\n', '\r'][..]);
    (content, &line[content.len()..])
}

/// A fence opener: at least three backticks or tildes, leading whitespace ignored.
fn fence_open(line: &str) -> Option<(char, usize)> {
    let body = line.trim_start();
    let marker = body.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let run = body.chars().take_while(|ch| *ch == marker).count();
    if run < 3 {
        return None;
    }
    // CommonMark forbids a backtick in a backtick fence's info string.
    if marker == '`' && body[run..].contains('`') {
        return None;
    }
    Some((marker, run))
}

/// Is `line` the closing fence of a block opened with `marker` repeated `run` times?
fn is_fence_close(line: &str, marker: char, run: usize) -> bool {
    let body = line.trim_start();
    let closing = body.chars().take_while(|ch| *ch == marker).count();
    closing >= run && body.chars().skip(closing).all(char::is_whitespace)
}

/// Rewrite ATX heading lines (`# Title`) as bold, since mrkdwn has no heading level.
fn convert_headings(text: &str, stash: &mut Stash) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (content, terminator) = split_line_terminator(line);
        match heading_content(content) {
            Some(heading) => {
                // A heading already renders bold; drop the inner ** so it does not double up.
                let heading = format!("*{}*", heading.replace("**", ""));
                out.push_str(&stash.store(heading));
                out.push_str(terminator);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Content of an ATX heading line (`#`…`######` followed by a space), or `None`.
fn heading_content(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|ch| *ch == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = line.get(hashes..)?.strip_prefix(' ')?;
    let heading = rest.trim();
    if heading.is_empty() {
        None
    } else {
        Some(heading)
    }
}

/// Rewrite `[label](url)` as mrkdwn `<url|label>`.
fn convert_links(text: &str, stash: &mut Stash) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    while pos < text.len() {
        let Some(rel) = text[pos..].find('[') else {
            break;
        };
        let start = pos + rel;
        // `![alt](url)` is an image reference, not a link.
        let is_image = text[..start].ends_with('!');
        let label_start = start + 1;
        let Some(label_rel) = text[label_start..].find(']') else {
            break;
        };
        let label_end = label_start + label_rel;
        let url_start = label_end + 1;
        let target = text[url_start..].strip_prefix('(').and_then(|inner| {
            inner
                .find(')')
                .map(|close| (url_start + 1, url_start + 1 + close))
        });
        if let Some((url_from, url_to)) = target {
            let label = &text[label_start..label_end];
            let url = text[url_from..url_to].trim();
            let usable = !is_image
                && !label.is_empty()
                && !url.is_empty()
                && !label.contains('\n')
                && !url.contains('\n');
            if usable {
                out.push_str(&text[pos..start]);
                out.push_str(&stash.store(format!("<{url}|{label}>")));
                pos = url_to + 1;
                continue;
            }
        }
        out.push_str(&text[pos..=label_end]);
        pos = label_end + 1;
    }
    out.push_str(&text[pos..]);
    out
}

/// Wrap every `delim…delim` span in `open`…`close`, hiding the result behind a placeholder.
///
/// A span only counts when its content is non-empty, stays on one line and has a non-whitespace
/// character touching each delimiter — the same rule hermes uses so `a * b * c` survives.
fn convert_emphasis(text: &str, delim: &str, open: &str, close: &str, stash: &mut Stash) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    while pos < text.len() {
        let Some(rel) = text[pos..].find(delim) else {
            break;
        };
        let start = pos + rel;
        let content_start = start + delim.len();
        let Some(content_rel) = text[content_start..].find(delim) else {
            break;
        };
        let content_end = content_start + content_rel;
        let inner = &text[content_start..content_end];
        out.push_str(&text[pos..start]);
        if is_emphasizable(inner) {
            out.push_str(&stash.store(format!("{open}{inner}{close}")));
            pos = content_end + delim.len();
        } else {
            out.push_str(&text[start..content_start]);
            pos = content_start;
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// Non-empty, single-line content with non-whitespace at both ends.
fn is_emphasizable(inner: &str) -> bool {
    let mut chars = inner.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let last = inner.chars().next_back().unwrap_or(first);
    !first.is_whitespace() && !last.is_whitespace() && !inner.contains('\n')
}

/// HMAC-SHA-256, hex encoded. Slack signs `v0:{timestamp}:{body}` with its signing secret.
fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&crate::pairing::sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; 64];
    let mut outer_pad = [0x5cu8; 64];
    for i in 0..64 {
        inner_pad[i] ^= block[i];
        outer_pad[i] ^= block[i];
    }
    let mut inner = inner_pad.to_vec();
    inner.extend_from_slice(message);
    let inner_hash = crate::pairing::sha256::digest(&inner);
    let mut outer = outer_pad.to_vec();
    outer.extend_from_slice(&inner_hash);
    crate::pairing::sha256::digest(&outer)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{LineSocket, SocketError};
    use crate::transport::{HttpMethod, Transport, TransportError};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicU16;
    use std::sync::{Arc, Mutex};

    /// A transport that records every request and replays canned replies in order.
    #[derive(Default)]
    struct MockTransport {
        requests: Mutex<Vec<HttpRequest>>,
        replies: Mutex<Vec<HttpResponse>>,
        byte_requests: Mutex<Vec<(HttpRequest, usize)>>,
        byte_replies: Mutex<Vec<Result<Vec<u8>, TransportError>>>,
    }

    impl MockTransport {
        fn recorded(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }

        fn byte_requests(&self) -> Vec<(HttpRequest, usize)> {
            self.byte_requests
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request);
            }
            let reply = match self.replies.lock() {
                Ok(mut replies) if !replies.is_empty() => replies.remove(0),
                _ => slack_ok(json!({ "ok": true, "ts": "1500000000.000100" })),
            };
            Ok(reply)
        }

        async fn execute_bytes(
            &self,
            request: HttpRequest,
            max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            if let Ok(mut requests) = self.byte_requests.lock() {
                requests.push((request, max_bytes));
            }
            match self.byte_replies.lock() {
                Ok(mut replies) if !replies.is_empty() => replies.remove(0),
                _ => Err(TransportError::Request("unexpected byte fetch".into())),
            }
        }
    }

    /// A 200 reply with a JSON body.
    fn slack_ok(body: Value) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: body.to_string(),
            retry_after: None,
        }
    }

    /// A 200 reply carrying Slack's failure envelope (`{"ok": false, "error": …}`).
    fn slack_error(code: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: json!({ "ok": false, "error": code }).to_string(),
            retry_after: None,
        }
    }

    /// `(adapter, mock)` with the adapter wired to the recording transport.
    fn adapter_with(replies: Vec<HttpResponse>) -> (SlackAdapter, Arc<MockTransport>) {
        adapter_with_bytes(replies, Vec::new())
    }

    /// [`adapter_with`] plus canned raw-byte fetch replies for `MediaSource::Url` downloads.
    fn adapter_with_bytes(
        replies: Vec<HttpResponse>,
        byte_replies: Vec<Result<Vec<u8>, TransportError>>,
    ) -> (SlackAdapter, Arc<MockTransport>) {
        let mock = Arc::new(MockTransport {
            requests: Mutex::new(Vec::new()),
            replies: Mutex::new(replies),
            byte_requests: Mutex::new(Vec::new()),
            byte_replies: Mutex::new(byte_replies),
        });
        (SlackAdapter::new(mock.clone(), "xoxb-test"), mock)
    }

    /// The JSON body of a recorded request (`Null` when it has none or is not JSON).
    fn body_of(request: &HttpRequest) -> Value {
        match request.body.as_deref().map(serde_json::from_slice::<Value>) {
            Some(Ok(value)) => value,
            _ => Value::Null,
        }
    }

    fn has_bearer(request: &HttpRequest, token: &str) -> bool {
        request
            .headers
            .iter()
            .any(|(name, value)| name == "Authorization" && value == &format!("Bearer {token}"))
    }

    /// A reply with an explicit status and a raw (non-envelope) body, e.g. the upload receipt.
    fn slack_text(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            body: body.to_string(),
            retry_after: None,
        }
    }

    /// `files.getUploadURLExternal` success: the pre-signed URL plus the file id it reserved.
    fn upload_url_reply(url: &str, file_id: &str) -> HttpResponse {
        slack_ok(json!({ "ok": true, "upload_url": url, "file_id": file_id }))
    }

    /// `files.completeUploadExternal` success carrying the shared message `ts` for `channel`.
    fn completion_reply(file_id: &str, title: &str, channel: &str, ts: &str) -> HttpResponse {
        slack_ok(json!({
            "ok": true,
            "files": [{
                "id": file_id,
                "title": title,
                "shares": { "public": { channel: [{ "ts": ts }] } }
            }]
        }))
    }

    /// `Content-Type` of a recorded request (`""` when absent).
    fn content_type(request: &HttpRequest) -> &str {
        request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    }

    /// Multipart boundary advertised by a recorded request (`""` when it is not multipart).
    fn boundary_of(request: &HttpRequest) -> String {
        content_type(request)
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap_or_default()
            .to_string()
    }

    /// Decode a recorded `application/x-www-form-urlencoded` body into ordered `(name, value)` pairs.
    fn form_pairs(request: &HttpRequest) -> Vec<(String, String)> {
        let Some(body) = request.body.as_deref() else {
            return Vec::new();
        };
        String::from_utf8_lossy(body)
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| match pair.split_once('=') {
                Some((name, value)) => (percent_decode(name), percent_decode(value)),
                None => (percent_decode(pair), String::new()),
            })
            .collect()
    }

    /// Percent-decode one form component (`%XX` and `+`), leaving malformed escapes as they are.
    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or_default();
                    match u8::from_str_radix(hex, 16) {
                        Ok(byte) => {
                            out.push(byte);
                            index += 3;
                        }
                        Err(_) => {
                            out.push(bytes[index]);
                            index += 1;
                        }
                    }
                }
                b'+' => {
                    out.push(b' ');
                    index += 1;
                }
                other => {
                    out.push(other);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).to_string()
    }

    /// Bytes-backed media with no filename, MIME type or caption.
    fn bytes_media(kind: MediaKind, bytes: &[u8]) -> OutboundMedia {
        OutboundMedia::new(kind, MediaSource::Bytes(bytes.to_vec()))
    }

    #[tokio::test]
    async fn connect_true_only_when_auth_test_says_ok() {
        let (mut adapter, mock) = adapter_with(vec![slack_ok(json!({
            "ok": true,
            "team": "acme",
            "user": "vikram",
            "bot_id": "B1"
        }))]);
        assert!(adapter.connect(false).await);

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].url, "https://slack.com/api/auth.test");
        assert!(has_bearer(&requests[0], "xoxb-test"));
    }

    #[tokio::test]
    async fn connect_is_false_when_auth_test_fails() {
        let (mut adapter, _mock) = adapter_with(vec![slack_error("invalid_auth")]);
        assert!(!adapter.connect(false).await);

        let (mut adapter, _mock) = adapter_with(vec![slack_ok(json!({ "ok": false }))]);
        assert!(!adapter.connect(true).await);
    }

    #[tokio::test]
    async fn post_message_request_shape() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({ "ok": true, "ts": "1.1" }))]);
        let result = adapter.send("C123", "hello **world**", None, None).await;

        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("1.1"));
        assert!(result.error_kind.is_none());

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].url, "https://slack.com/api/chat.postMessage");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        assert_eq!(
            requests[0]
                .headers
                .iter()
                .find(|(name, _)| name == "Content-Type")
                .map(|(_, value)| value.as_str()),
            Some("application/json")
        );

        let body = body_of(&requests[0]);
        assert_eq!(body["channel"], "C123");
        assert_eq!(body["text"], "hello *world*");
        assert_eq!(body["mrkdwn"], true);
        assert!(
            body.get("thread_ts").is_none(),
            "a top-level send must not open a thread: {body}"
        );
    }

    #[tokio::test]
    async fn reply_to_becomes_thread_ts() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({ "ok": true, "ts": "1.2" }))]);
        let result = adapter
            .send("C123", "in thread", Some("1500000000.000100"), None)
            .await;

        assert!(result.success);
        assert_eq!(
            body_of(&mock.recorded()[0])["thread_ts"],
            "1500000000.000100"
        );
    }

    #[tokio::test]
    async fn slack_message_budget_matches_hermes() {
        assert_eq!(SLACK_MAX_MESSAGE_LENGTH, 39_000);
        let (adapter, _mock) = adapter_with(Vec::new());
        assert_eq!(adapter.max_message_length(), 39_000);
        assert!(adapter.splits_long_messages());
    }

    #[tokio::test]
    async fn long_content_is_chunked_at_the_budget() {
        let content = "a".repeat(SLACK_MAX_MESSAGE_LENGTH * 2 + 1);
        let replies = (1..=3)
            .map(|index| slack_ok(json!({ "ok": true, "ts": format!("ts{index}") })))
            .collect();
        let (adapter, mock) = adapter_with(replies);
        let result = adapter.send("C123", &content, None, None).await;

        assert!(result.success, "{result:?}");
        let requests = mock.recorded();
        assert_eq!(
            requests.len(),
            3,
            "over two budgets must split into 3 chunks"
        );
        let mut total = 0usize;
        for request in &requests {
            let body = body_of(request);
            let text = body["text"].as_str().unwrap_or_default();
            assert!(
                text.chars().count() <= SLACK_MAX_MESSAGE_LENGTH,
                "chunk exceeded the budget: {} chars",
                text.chars().count()
            );
            total += text.chars().count();
        }
        assert_eq!(
            total,
            content.chars().count(),
            "chunking must not lose content"
        );
        assert_eq!(result.message_id.as_deref(), Some("ts3"));
        assert_eq!(result.continuation_message_ids, vec!["ts1", "ts2", "ts3"]);
    }

    #[tokio::test]
    async fn skip_chunks_sends_only_the_tail_and_keeps_threads() {
        let (adapter, mock) = adapter_with(vec![
            slack_ok(json!({ "ok": true, "ts": "ts2" })),
            slack_ok(json!({ "ok": true, "ts": "ts3" })),
        ]);
        let content = "a".repeat(SLACK_MAX_MESSAGE_LENGTH * 2 + 1);
        let result = adapter
            .send(
                "C123",
                &content,
                Some("thread-root"),
                Some(json!({ "skip_chunks": 1 })),
            )
            .await;
        assert!(result.success, "{result:?}");
        assert!(result.partial_overflow().is_none());
        assert_eq!(result.message_id.as_deref(), Some("ts3"));
        assert_eq!(result.continuation_message_ids, vec!["ts2", "ts3"]);
        let requests = mock.recorded();
        assert_eq!(
            requests.len(),
            2,
            "the first delivered chunk must not resend"
        );
        assert_eq!(
            body_of(&requests[0])["text"]
                .as_str()
                .unwrap_or("")
                .chars()
                .count(),
            SLACK_MAX_MESSAGE_LENGTH
        );
        assert_eq!(body_of(&requests[1])["text"].as_str(), Some("a"));
        for request in &requests {
            assert_eq!(body_of(request)["thread_ts"], "thread-root");
        }
    }

    #[tokio::test]
    async fn skip_chunks_past_the_end_is_a_noop_success() {
        let (adapter, mock) = adapter_with(Vec::new());
        let content = "short";
        let result = adapter
            .send("C123", content, None, Some(json!({ "skip_chunks": 4 })))
            .await;
        assert!(result.success);
        assert!(result.message_id.is_none());
        assert!(mock.recorded().is_empty());
    }

    #[tokio::test]
    async fn partial_failure_after_first_chunk_reports_delivery_ledger_state() {
        let (adapter, mock) = adapter_with(vec![
            slack_ok(json!({ "ok": true, "ts": "ts1" })),
            slack_error("ratelimited"),
        ]);
        let content = "a".repeat(SLACK_MAX_MESSAGE_LENGTH * 2 + 1);
        let result = adapter.send("C123", &content, None, None).await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("ts1"));
        assert_eq!(result.continuation_message_ids, vec!["ts1"]);
        assert_eq!(result.partial_overflow(), Some((1, 3)));
        assert_eq!(mock.recorded().len(), 2);
    }

    #[tokio::test]
    async fn partial_failure_after_skip_counts_cumulative_delivery() {
        let (adapter, mock) = adapter_with(vec![
            slack_ok(json!({ "ok": true, "ts": "ts2" })),
            slack_error("channel_not_found"),
        ]);
        let content = "a".repeat(SLACK_MAX_MESSAGE_LENGTH * 2 + 1);
        let result = adapter
            .send("C123", &content, None, Some(json!({ "skip_chunks": 1 })))
            .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("ts2"));
        assert_eq!(result.continuation_message_ids, vec!["ts2"]);
        assert_eq!(result.partial_overflow(), Some((2, 3)));
        assert_eq!(mock.recorded().len(), 2);
    }

    #[tokio::test]
    async fn failure_before_any_chunk_is_a_bare_failure() {
        let (adapter, mock) = adapter_with(vec![slack_error("not_in_channel")]);
        let result = adapter.send("C123", &"a".repeat(50), None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert_eq!(mock.recorded().len(), 1);
    }

    #[tokio::test]
    async fn ratelimited_is_retryable_with_retry_after() {
        let reply = HttpResponse {
            status: 200,
            body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
            retry_after: Some(3.0),
        };
        let (adapter, _mock) = adapter_with(vec![reply]);
        let result = adapter.send("C123", "hello", None, None).await;

        assert!(!result.success);
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(3.0));
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("ratelimited")
        );
    }

    #[tokio::test]
    async fn channel_not_found_maps_to_not_found() {
        let (adapter, _mock) = adapter_with(vec![slack_error("channel_not_found")]);
        let result = adapter.send("C404", "hello", None, None).await;

        assert!(!result.success);
        assert!(!result.retryable);
        assert_eq!(result.error_kind.as_deref(), Some("not_found"));
        assert!(result.message_id.is_none());
    }

    #[tokio::test]
    async fn slack_error_codes_map_to_the_send_taxonomy() {
        assert_eq!(error_kind("ratelimited"), "rate_limited");
        assert_eq!(error_kind("channel_not_found"), "not_found");
        assert_eq!(error_kind("not_in_channel"), "forbidden");
        assert_eq!(error_kind("is_archived"), "forbidden");
        assert_eq!(error_kind("not_authed"), "forbidden");
        assert_eq!(error_kind("invalid_auth"), "forbidden");
        assert_eq!(error_kind("token_revoked"), "forbidden");
        assert_eq!(error_kind("msg_too_long"), "too_long");
        assert_eq!(error_kind("something_else"), "unknown");
    }

    #[tokio::test]
    async fn empty_content_is_rejected_without_a_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        let result = adapter.send("C123", "   \n\t ", None, None).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            mock.recorded().is_empty(),
            "an empty message must not hit the wire"
        );
    }

    #[test]
    fn markdown_emphasis_conversions() {
        assert_eq!(markdown_to_slack("**bold**"), "*bold*");
        assert_eq!(markdown_to_slack("*italic*"), "_italic_");
        assert_eq!(markdown_to_slack("__italic__"), "_italic_");
        assert_eq!(
            markdown_to_slack("**bold** then *italic* then __also italic__"),
            "*bold* then _italic_ then _also italic_"
        );
        // Whitespace touching a delimiter means it is not emphasis.
        assert_eq!(markdown_to_slack("a * b * c"), "a * b * c");
        assert_eq!(markdown_to_slack("2*3*4"), "2_3_4");
    }

    #[test]
    fn markdown_links_and_headings() {
        assert_eq!(
            markdown_to_slack("[docs](https://example.com/a)"),
            "<https://example.com/a|docs>"
        );
        assert_eq!(
            markdown_to_slack("see [a](http://x.y) now"),
            "see <http://x.y|a> now"
        );
        assert_eq!(markdown_to_slack("# Title"), "*Title*");
        assert_eq!(markdown_to_slack("### **Bold** title"), "*Bold title*");
        assert_eq!(
            markdown_to_slack("# Head\nbody **strong**"),
            "*Head*\nbody *strong*"
        );
        // Not headings: too many hashes, or no space after them.
        assert_eq!(markdown_to_slack("####### nope"), "####### nope");
        assert_eq!(markdown_to_slack("#nope"), "#nope");
        // An image reference is not a link.
        assert_eq!(
            markdown_to_slack("![alt](http://x/y.png)"),
            "![alt](http://x/y.png)"
        );
    }

    #[test]
    fn markdown_leaves_fenced_code_untouched() {
        let fenced = "```\n**not bold** *not italic*\n# not a heading\n```";
        assert_eq!(markdown_to_slack(fenced), fenced);

        let mixed = "before **x**\n```rust\nlet a = **b**;\n```\nafter *y*";
        assert_eq!(
            markdown_to_slack(mixed),
            "before *x*\n```rust\nlet a = **b**;\n```\nafter _y_"
        );

        // An unterminated fence is not a code block, so it is ordinary text.
        assert_eq!(
            markdown_to_slack("```\nunclosed **x**"),
            "```\nunclosed *x*"
        );
    }

    #[tokio::test]
    async fn edit_message_posts_chat_update() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({ "ok": true, "ts": "1.5" }))]);
        let result = adapter
            .edit_message("C123", "1.5", "now **final**", true)
            .await;

        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("1.5"));

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "https://slack.com/api/chat.update");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        let body = body_of(&requests[0]);
        assert_eq!(body["channel"], "C123");
        assert_eq!(body["ts"], "1.5");
        assert_eq!(body["text"], "now *final*");
    }

    #[tokio::test]
    async fn edit_message_maps_api_failures() {
        let (adapter, _mock) = adapter_with(vec![slack_error("msg_too_long")]);
        let result = adapter.edit_message("C123", "1.5", "x", false).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("too_long"));
    }

    #[tokio::test]
    async fn over_cap_edit_updates_first_chunk_and_posts_continuations() {
        let (adapter, mock) = adapter_with(vec![
            slack_ok(json!({ "ok": true, "ts": "1.5" })),
            slack_ok(json!({ "ok": true, "ts": "cont1" })),
            slack_ok(json!({ "ok": true, "ts": "cont2" })),
        ]);
        let content = "a".repeat(SLACK_MAX_MESSAGE_LENGTH * 2 + 1);
        let result = adapter.edit_message("C123", "1.5", &content, true).await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("cont2"));
        assert_eq!(result.continuation_message_ids, vec!["cont1", "cont2"]);

        let requests = mock.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].url, "https://slack.com/api/chat.update");
        assert_eq!(body_of(&requests[0])["ts"], "1.5");
        assert_eq!(
            body_of(&requests[0])["text"]
                .as_str()
                .unwrap_or("")
                .chars()
                .count(),
            SLACK_MAX_MESSAGE_LENGTH
        );
        let cont1 = body_of(&requests[1]);
        assert_eq!(requests[1].url, "https://slack.com/api/chat.postMessage");
        assert_eq!(cont1["channel"], "C123");
        assert_eq!(cont1["thread_ts"], "1.5");
        assert_eq!(
            cont1["text"].as_str().unwrap_or("").chars().count(),
            SLACK_MAX_MESSAGE_LENGTH
        );
        let cont2 = body_of(&requests[2]);
        assert_eq!(requests[2].url, "https://slack.com/api/chat.postMessage");
        assert_eq!(cont2["channel"], "C123");
        assert_eq!(cont2["thread_ts"], "1.5");
        assert_eq!(cont2["text"], "a");
    }

    #[tokio::test]
    async fn over_cap_edit_continuation_failure_reports_structured_partial() {
        let (adapter, mock) = adapter_with(vec![
            slack_ok(json!({ "ok": true, "ts": "1.5" })),
            slack_ok(json!({ "ok": true, "ts": "cont1" })),
            slack_error("channel_not_found"),
        ]);
        let content = "a".repeat(SLACK_MAX_MESSAGE_LENGTH * 2 + 1);
        let result = adapter.edit_message("C123", "1.5", &content, false).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("not_found"));
        assert_eq!(result.message_id.as_deref(), Some("cont1"));
        assert_eq!(result.continuation_message_ids, vec!["cont1"]);
        assert_eq!(result.partial_overflow(), Some((2, 3)));
        let raw = result.raw_response.as_ref().expect("partial raw payload");
        assert_eq!(raw["last_message_id"], "cont1");
        assert_eq!(raw["continuation_message_ids"], json!(["cont1"]));
        assert_eq!(mock.recorded().len(), 3);
    }

    #[tokio::test]
    async fn delete_message_ignores_the_result() {
        let (adapter, mock) = adapter_with(vec![slack_error("message_not_found")]);
        adapter.delete_message("C123", "1.9").await;

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "https://slack.com/api/chat.delete");
        let body = body_of(&requests[0]);
        assert_eq!(body["channel"], "C123");
        assert_eq!(body["ts"], "1.9");
    }

    #[tokio::test]
    async fn conversations_info_maps_a_dm() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({
            "ok": true,
            "channel": { "id": "D123", "is_im": true, "user": "U1" }
        }))]);
        let info = adapter.get_chat_info("D123").await;

        assert_eq!(info.chat_type, "dm");
        assert_eq!(info.name, "D123");

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert_eq!(
            requests[0].url,
            "https://slack.com/api/conversations.info?channel=D123"
        );
        assert!(has_bearer(&requests[0], "xoxb-test"));
    }

    #[tokio::test]
    async fn conversations_info_maps_a_channel_and_a_group_dm() {
        let (adapter, _mock) = adapter_with(vec![slack_ok(json!({
            "ok": true,
            "channel": { "id": "C1", "name": "general" }
        }))]);
        let info = adapter.get_chat_info("C1").await;
        assert_eq!(info.name, "#general");
        assert_eq!(info.chat_type, "channel");

        let (adapter, _mock) = adapter_with(vec![slack_ok(json!({
            "ok": true,
            "channel": { "id": "G1", "name": "mpdm-a--b-1", "is_mpim": true }
        }))]);
        let info = adapter.get_chat_info("G1").await;
        assert_eq!(info.chat_type, "group");
        assert_eq!(info.name, "#mpdm-a--b-1");
    }

    #[tokio::test]
    async fn conversations_info_falls_back_on_failure() {
        let (adapter, _mock) = adapter_with(vec![slack_error("channel_not_found")]);
        let info = adapter.get_chat_info("C404").await;
        assert_eq!(info.name, "C404");
        assert_eq!(info.chat_type, "channel");
    }

    #[tokio::test]
    async fn conversations_info_uses_the_configured_api_base() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({
            "ok": true,
            "channel": { "id": "C1", "name": "general" }
        }))]);
        let adapter = adapter.with_api_base("https://slack-mirror.internal/api");
        let info = adapter.get_chat_info("C1").await;
        assert_eq!(info.name, "#general");
        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://slack-mirror.internal/api/conversations.info?channel=C1"
        );
        assert!(has_bearer(&requests[0], "xoxb-test"));
    }

    #[test]
    fn socket_mode_app_token_is_refused_with_actionable_message() {
        assert!(slack_socket_mode_refusal(None).is_none());
        assert!(slack_socket_mode_refusal(Some("xapp-1-abc")).is_none());
        let reason = slack_socket_mode_refusal(Some("   ")).expect("empty token refusal");
        assert!(reason.contains("SLACK_APP_TOKEN"));
        assert!(reason.contains("Events API"));
        assert!(reason.contains("Socket Mode"));
    }

    // ----- Socket Mode: scripted websocket + mocked HTTP -----

    enum ScriptStep {
        Line(Value),
        Close(u16),
    }

    struct ScriptedSocket {
        steps: Mutex<VecDeque<ScriptStep>>,
        sent: Mutex<Vec<Value>>,
        close_code: AtomicU16,
    }

    impl ScriptedSocket {
        fn new(steps: Vec<ScriptStep>) -> Arc<Self> {
            Arc::new(Self {
                steps: Mutex::new(steps.into()),
                sent: Mutex::new(Vec::new()),
                close_code: AtomicU16::new(0),
            })
        }

        fn sent(&self) -> Vec<Value> {
            self.sent
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl LineSocket for ScriptedSocket {
        async fn send_line(&self, line: &str) -> Result<(), SocketError> {
            let value: Value =
                serde_json::from_str(line).map_err(|err| SocketError::Io(err.to_string()))?;
            if let Ok(mut sent) = self.sent.lock() {
                sent.push(value);
            }
            Ok(())
        }

        async fn next_line(&self) -> Result<Option<String>, SocketError> {
            let step = match self.steps.lock() {
                Ok(mut steps) => steps.pop_front(),
                Err(_) => None,
            };
            match step {
                Some(ScriptStep::Line(value)) => Ok(Some(value.to_string())),
                Some(ScriptStep::Close(code)) => {
                    self.close_code.store(code, Ordering::Relaxed);
                    Ok(None)
                }
                None => std::future::pending::<Result<Option<String>, SocketError>>().await,
            }
        }

        fn close_code(&self) -> Option<u16> {
            let code = self.close_code.load(Ordering::Relaxed);
            (code != 0).then_some(code)
        }
    }

    fn socket_mode_connector(
        sockets: Vec<Arc<ScriptedSocket>>,
    ) -> (SlackSocketConnector, Arc<Mutex<Vec<String>>>) {
        let queue = Arc::new(Mutex::new(VecDeque::from(sockets)));
        let dialed = Arc::new(Mutex::new(Vec::new()));
        let dialed_clone = Arc::clone(&dialed);
        let connector: SlackSocketConnector = Arc::new(move |url: &str| {
            if let Ok(mut dialed) = dialed_clone.lock() {
                dialed.push(url.to_string());
            }
            queue
                .lock()
                .ok()
                .and_then(|mut queue| queue.pop_front())
                .map(|socket| socket as SharedLineSocket)
                .ok_or_else(|| SocketError::Io("no scripted socket left".into()))
        });
        (connector, dialed)
    }

    fn auth_ok(user_id: &str, bot_id: &str) -> HttpResponse {
        slack_ok(json!({
            "ok": true,
            "user_id": user_id,
            "bot_id": bot_id,
        }))
    }

    fn connections_open_ok(url: &str) -> HttpResponse {
        slack_ok(json!({ "ok": true, "url": url }))
    }

    fn socket_adapter(
        sockets: Vec<Arc<ScriptedSocket>>,
        replies: Vec<HttpResponse>,
    ) -> (SlackAdapter, Arc<MockTransport>, Arc<Mutex<Vec<String>>>) {
        let (adapter, mock) = adapter_with(replies);
        let (connector, dialed) = socket_mode_connector(sockets);
        let adapter = adapter
            .with_app_token("xapp-test")
            .with_socket_connector(connector)
            .with_socket_poll_interval(Duration::from_millis(5))
            .with_reconnect_backoff(Duration::from_millis(1), Duration::from_millis(4));
        (adapter, mock, dialed)
    }

    fn hello_frame() -> Value {
        json!({
            "type": "hello",
            "connection_info": { "app_id": "A_TEST" },
            "num_connections": 1,
            "debug_info": { "host": "standin", "approximate_connection_time": 3600 }
        })
    }

    fn message_event(channel: &str, user: &str, text: &str, ts: &str) -> Value {
        json!({
            "type": "message",
            "channel": channel,
            "channel_type": if channel.starts_with('D') { "im" } else { "channel" },
            "user": user,
            "text": text,
            "ts": ts,
            "event_ts": ts,
            "client_msg_id": format!("client-{ts}")
        })
    }

    fn event_envelope(envelope_id: &str, team_id: &str, event: Value) -> Value {
        json!({
            "envelope_id": envelope_id,
            "type": "events_api",
            "accepts_response_payload": false,
            "payload": {
                "type": "event_callback",
                "team_id": team_id,
                "event_id": format!("Ev-{envelope_id}"),
                "authorizations": [{ "team_id": team_id, "user_id": "U_BOT", "is_bot": true }],
                "event": event
            }
        })
    }

    fn step_line(value: Value) -> ScriptStep {
        ScriptStep::Line(value)
    }

    #[tokio::test]
    async fn socket_mode_with_empty_app_token_refuses_without_any_network_call() {
        let (adapter, mock) = adapter_with(Vec::new());
        let mut adapter = adapter.with_app_token("   ");
        assert!(!adapter.connect(false).await);
        assert!(mock.recorded().is_empty());
    }

    #[tokio::test]
    async fn socket_mode_next_event_refuses_in_webhook_mode() {
        let (adapter, _mock) = adapter_with(Vec::new());
        let err = adapter
            .next_event()
            .await
            .expect_err("webhook mode has no socket");
        assert!(err.contains("webhook mode"));
    }

    #[tokio::test]
    async fn webhook_mode_connect_never_dials_the_socket_connector() {
        let (adapter, mock) = adapter_with(vec![auth_ok("U_BOT", "B_BOT")]);
        let dialed = Arc::new(Mutex::new(0usize));
        let dialed_clone = Arc::clone(&dialed);
        let connector: SlackSocketConnector = Arc::new(move |_| {
            *dialed_clone.lock().unwrap() += 1;
            Err(SocketError::Io("must not dial".into()))
        });
        let mut adapter = adapter.with_socket_connector(connector);
        assert!(adapter.connect(false).await);
        assert_eq!(*dialed.lock().unwrap(), 0);
        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "https://slack.com/api/auth.test");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        let body = json!({
            "type": "event_callback",
            "event": message_event("C1", "U1", "webhook still works", "10.1")
        })
        .to_string();
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "webhook still works");
    }

    #[tokio::test]
    async fn socket_mode_connect_opens_url_with_app_token_and_dials_it() {
        let ws_url = "wss://wss-primary.slack.com/link/?ticket=secret-ticket";
        let socket = ScriptedSocket::new(vec![step_line(hello_frame())]);
        let (mut adapter, mock, dialed) = socket_adapter(
            vec![Arc::clone(&socket)],
            vec![auth_ok("U_BOT", "B_BOT"), connections_open_ok(ws_url)],
        );
        assert!(adapter.connect(false).await);
        assert_eq!(*dialed.lock().unwrap(), vec![ws_url.to_string()]);
        let requests = mock.recorded();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url, "https://slack.com/api/auth.test");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        assert_eq!(requests[1].method, HttpMethod::Post);
        assert_eq!(
            requests[1].url,
            "https://slack.com/api/apps.connections.open"
        );
        assert!(has_bearer(&requests[1], "xapp-test"));
        assert!(adapter.is_socket_mode());
        // hello is processed by next_event; no event arrives before the scripted timeout.
        assert!(adapter.next_event().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn socket_mode_open_failures_do_not_dial_a_socket() {
        let (mut adapter, mock, dialed) = socket_adapter(
            Vec::new(),
            vec![auth_ok("U_BOT", "B_BOT"), slack_error("invalid_auth")],
        );
        assert!(!adapter.connect(false).await);
        assert!(dialed.lock().unwrap().is_empty());
        assert_eq!(mock.recorded().len(), 2);

        let (mut adapter, _mock, dialed) = socket_adapter(
            Vec::new(),
            vec![
                auth_ok("U_BOT", "B_BOT"),
                slack_ok(json!({ "ok": true })), // no url
            ],
        );
        assert!(!adapter.connect(false).await);
        assert!(dialed.lock().unwrap().is_empty());

        let (mut adapter, _mock, dialed) = socket_adapter(
            Vec::new(),
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("https://example.com/not-a-websocket"),
            ],
        );
        assert!(!adapter.connect(false).await);
        assert!(dialed.lock().unwrap().is_empty());
    }

    #[test]
    fn socket_url_validation_accepts_ws_and_wss_only() {
        assert!(validate_slack_socket_url("wss://wss-primary.slack.com/link/?ticket=x").is_ok());
        assert!(validate_slack_socket_url("ws://127.0.0.1:1234/ws").is_ok());
        assert!(validate_slack_socket_url("https://slack.com/ws").is_err());
        assert!(validate_slack_socket_url("ws:///missing-host").is_err());
        assert!(validate_slack_socket_url("ws://host/ws with space").is_err());
    }

    #[tokio::test]
    async fn socket_mode_acks_envelope_then_delivers_parsed_event() {
        let envelope = event_envelope(
            "env-1",
            "T123",
            message_event("C1", "U1", "hello socket", "100.1"),
        );
        let socket = ScriptedSocket::new(vec![step_line(hello_frame()), step_line(envelope)]);
        let (mut adapter, _mock, _dialed) = socket_adapter(
            vec![Arc::clone(&socket)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        let event = adapter
            .next_event()
            .await
            .expect("read socket")
            .expect("one event");
        assert_eq!(event.text, "hello socket");
        assert_eq!(event.source.chat_id, "C1");
        assert_eq!(event.source.platform.as_str(), "slack");
        assert_eq!(event.source.scope_id.as_deref(), Some("T123"));
        assert_eq!(event.message_id.as_deref(), Some("100.1"));
        assert_eq!(socket.sent(), vec![json!({ "envelope_id": "env-1" })]);
    }

    #[tokio::test]
    async fn socket_mode_acks_unhandled_envelopes_too() {
        let message = event_envelope(
            "env-msg",
            "T123",
            message_event("C1", "U1", "after unhandled", "300.1"),
        );
        let socket = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(json!({
                "envelope_id": "env-interactive",
                "type": "interactive",
                "payload": { "type": "block_actions" }
            })),
            step_line(json!({
                "envelope_id": "env-slash",
                "type": "slash_commands",
                "payload": { "command": "/help" }
            })),
            step_line(event_envelope(
                "env-user-change",
                "T123",
                json!({ "type": "user_change", "user": { "id": "U1" } }),
            )),
            step_line(message),
        ]);
        let (mut adapter, _mock, _dialed) = socket_adapter(
            vec![Arc::clone(&socket)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        let event = adapter
            .next_event()
            .await
            .expect("read socket")
            .expect("message event");
        assert_eq!(event.text, "after unhandled");
        assert_eq!(
            socket.sent(),
            vec![
                json!({ "envelope_id": "env-interactive" }),
                json!({ "envelope_id": "env-slash" }),
                json!({ "envelope_id": "env-user-change" }),
                json!({ "envelope_id": "env-msg" }),
            ]
        );
    }

    #[tokio::test]
    async fn socket_mode_dedups_workspace_ts_redelivery_and_mention_pair() {
        let mut mention = message_event("C1", "U1", "<@U_BOT> hi", "200.1");
        mention["type"] = json!("app_mention");
        mention["client_msg_id"] = json!(null);
        let socket = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(event_envelope("env-mention", "T1", mention)),
            // Same workspace + same ts: Slack's paired message event / redelivery.
            step_line(event_envelope(
                "env-msg",
                "T1",
                message_event("C1", "U1", "paired", "200.1"),
            )),
            step_line(event_envelope(
                "env-retry",
                "T1",
                message_event("C1", "U1", "redelivered", "200.1"),
            )),
            // Different workspace with the same ts must not be suppressed.
            step_line(event_envelope(
                "env-other-team",
                "T2",
                message_event("C2", "U2", "other workspace", "200.1"),
            )),
        ]);
        let (mut adapter, _mock, _dialed) = socket_adapter(
            vec![Arc::clone(&socket)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        let first = adapter.next_event().await.unwrap().expect("first event");
        assert_eq!(first.text, "<@U_BOT> hi");
        assert_eq!(first.source.scope_id.as_deref(), Some("T1"));
        let second = adapter.next_event().await.unwrap().expect("second event");
        assert_eq!(second.text, "other workspace");
        assert_eq!(second.source.scope_id.as_deref(), Some("T2"));
        assert!(adapter.next_event().await.unwrap().is_none());
        assert_eq!(
            socket.sent(),
            vec![
                json!({ "envelope_id": "env-mention" }),
                json!({ "envelope_id": "env-msg" }),
                json!({ "envelope_id": "env-retry" }),
                json!({ "envelope_id": "env-other-team" }),
            ]
        );
    }

    #[tokio::test]
    async fn socket_mode_skips_self_messages_but_keeps_other_bots_for_auth() {
        let mut own = message_event("C1", "U_BOT", "own echo", "400.1");
        own["bot_id"] = json!("B_BOT");
        let mut other_bot = message_event("C1", "U_OTHER", "peer bot", "400.2");
        other_bot["bot_id"] = json!("B_OTHER");
        other_bot["subtype"] = json!("bot_message");
        other_bot["client_msg_id"] = json!(null);
        other_bot["username"] = json!("peer");
        let socket = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(event_envelope("env-own", "T1", own)),
            step_line(event_envelope("env-other", "T1", other_bot)),
        ]);
        let (mut adapter, _mock, _dialed) = socket_adapter(
            vec![Arc::clone(&socket)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        let event = adapter.next_event().await.unwrap().expect("peer bot event");
        assert_eq!(event.text, "peer bot");
        assert!(event.source.is_bot);
        assert_eq!(socket.sent().len(), 2);
    }

    #[tokio::test]
    async fn socket_mode_schedules_backoff_after_close_and_reconnects() {
        let first_message = event_envelope(
            "env-first",
            "T1",
            message_event("C1", "U1", "never delivered before close", "500.1"),
        );
        let second_message = event_envelope(
            "env-second",
            "T1",
            message_event("C1", "U1", "after reconnect", "500.2"),
        );
        let socket1 = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(first_message),
            ScriptStep::Close(1001),
        ]);
        let socket2 =
            ScriptedSocket::new(vec![step_line(hello_frame()), step_line(second_message)]);
        let (mut adapter, mock, dialed) = socket_adapter(
            vec![Arc::clone(&socket1), Arc::clone(&socket2)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws-1"),
                connections_open_ok("ws://127.0.0.1:9999/ws-2"),
            ],
        );
        assert_eq!(adapter.socket_reconnect_delay(0), Duration::from_millis(1));
        assert_eq!(adapter.socket_reconnect_delay(1), Duration::from_millis(2));
        assert_eq!(adapter.socket_reconnect_delay(2), Duration::from_millis(4));
        assert_eq!(adapter.socket_reconnect_delay(99), Duration::from_millis(4));
        assert!(adapter.connect(false).await);
        // Deliver the first event, then the next read hits the close frame.
        let first = adapter.next_event().await.unwrap().expect("first event");
        assert_eq!(first.text, "never delivered before close");
        let err = adapter
            .next_event()
            .await
            .expect_err("close should surface an error");
        assert!(err.contains("closed") || err.contains("code"));
        assert_eq!(dialed.lock().unwrap().len(), 1);
        // The reconnect delay is 1 ms; wait past it, then next_event redials and delivers.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let second = adapter.next_event().await.unwrap().expect("second event");
        assert_eq!(second.text, "after reconnect");
        assert_eq!(
            *dialed.lock().unwrap(),
            vec![
                "ws://127.0.0.1:9999/ws-1".to_string(),
                "ws://127.0.0.1:9999/ws-2".to_string()
            ]
        );
        assert_eq!(mock.recorded().len(), 3);
        assert_eq!(socket2.sent(), vec![json!({ "envelope_id": "env-second" })]);
    }

    #[tokio::test]
    async fn socket_mode_warning_continues_and_refresh_redials() {
        let warning_socket = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(json!({
                "type": "disconnect",
                "reason": "warning",
                "debug_info": { "host": "wss-111.slack.com" }
            })),
            step_line(event_envelope(
                "env-after-warning",
                "T1",
                message_event("C1", "U1", "after warning", "600.1"),
            )),
        ]);
        let (mut adapter, _mock, dialed) = socket_adapter(
            vec![Arc::clone(&warning_socket)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.text, "after warning");
        assert_eq!(dialed.lock().unwrap().len(), 1);

        let refresh_socket = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(json!({
                "type": "disconnect",
                "reason": "refresh_requested",
                "debug_info": { "host": "wss-111.slack.com" }
            })),
        ]);
        let refreshed_socket = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(event_envelope(
                "env-refreshed",
                "T1",
                message_event("C1", "U1", "after refresh", "600.2"),
            )),
        ]);
        let (mut adapter, _mock, dialed) = socket_adapter(
            vec![refresh_socket, Arc::clone(&refreshed_socket)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws-refresh-1"),
                connections_open_ok("ws://127.0.0.1:9999/ws-refresh-2"),
            ],
        );
        assert!(adapter.connect(false).await);
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.text, "after refresh");
        assert_eq!(dialed.lock().unwrap().len(), 2);
        assert_eq!(
            refreshed_socket.sent(),
            vec![json!({ "envelope_id": "env-refreshed" })]
        );
    }

    #[tokio::test]
    async fn socket_mode_link_disabled_stops_reconnecting_and_disconnect_tears_down() {
        let disabled = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(json!({ "type": "disconnect", "reason": "link_disabled" })),
        ]);
        let (mut adapter, _mock, dialed) = socket_adapter(
            vec![disabled],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        let err = adapter
            .next_event()
            .await
            .expect_err("link_disabled must fail");
        assert!(err.contains("link_disabled"));
        assert!(adapter.next_event().await.unwrap().is_none());
        assert_eq!(dialed.lock().unwrap().len(), 1);

        let socket = ScriptedSocket::new(vec![step_line(hello_frame())]);
        let (mut adapter, _mock, dialed) = socket_adapter(
            vec![socket],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws"),
            ],
        );
        assert!(adapter.connect(false).await);
        adapter.disconnect().await;
        assert!(adapter.next_event().await.unwrap().is_none());
        assert_eq!(dialed.lock().unwrap().len(), 1);
    }

    #[test]
    fn dedup_ttl_outlasts_the_slack_reconnect_redelivery_window() {
        assert!(SLACK_DEDUP_TTL_SECONDS >= 1800);
    }

    #[tokio::test]
    async fn socket_mode_explicit_reconnect_redials_immediately() {
        let first = ScriptedSocket::new(vec![step_line(hello_frame())]);
        let second = ScriptedSocket::new(vec![
            step_line(hello_frame()),
            step_line(event_envelope(
                "env-reconnected",
                "T1",
                message_event("C1", "U1", "redialed", "700.1"),
            )),
        ]);
        let (mut adapter, _mock, dialed) = socket_adapter(
            vec![first, Arc::clone(&second)],
            vec![
                auth_ok("U_BOT", "B_BOT"),
                connections_open_ok("ws://127.0.0.1:9999/ws-1"),
                connections_open_ok("ws://127.0.0.1:9999/ws-2"),
            ],
        );
        assert!(adapter.connect(false).await);
        adapter.reconnect().await.expect("reconnect succeeds");
        assert_eq!(dialed.lock().unwrap().len(), 2);
        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.text, "redialed");
        assert_eq!(
            second.sent(),
            vec![json!({ "envelope_id": "env-reconnected" })]
        );
    }

    #[tokio::test]
    async fn send_typing_is_a_noop() {
        let (adapter, mock) = adapter_with(Vec::new());
        adapter.send_typing("C123", None).await;
        assert!(mock.recorded().is_empty());
    }

    // ----- reactions: reactions.add / reactions.remove -----

    #[test]
    fn slack_supports_reactions() {
        let (adapter, mock) = adapter_with(Vec::new());
        assert!(adapter.supports_reactions());
        assert!(
            mock.recorded().is_empty(),
            "the flag is a capability, not a call"
        );
    }

    #[tokio::test]
    async fn add_reaction_posts_reactions_add_with_the_reference_arguments() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({ "ok": true }))]);
        assert!(
            adapter
                .add_reaction("C123", "1500000000.000100", ":white_check_mark:")
                .await
        );

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].url, "https://slack.com/api/reactions.add");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        let body = body_of(&requests[0]);
        assert_eq!(body["channel"], "C123");
        assert_eq!(body["timestamp"], "1500000000.000100");
        assert_eq!(body["name"], "white_check_mark");
        assert_eq!(
            body.as_object().map(|object| object.len()),
            Some(3),
            "the reference sends exactly channel/timestamp/name: {body}"
        );
    }

    #[tokio::test]
    async fn remove_reaction_posts_reactions_remove() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({ "ok": true }))]);
        assert!(
            adapter
                .remove_reaction("C123", "1500000000.000100", "+1")
                .await
        );

        let requests = mock.recorded();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].url, "https://slack.com/api/reactions.remove");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        let body = body_of(&requests[0]);
        assert_eq!(body["channel"], "C123");
        assert_eq!(body["timestamp"], "1500000000.000100");
        assert_eq!(body["name"], "thumbsup");
    }

    #[tokio::test]
    async fn reaction_failures_are_false_and_never_a_silent_success() {
        // Slack answers HTTP 200 with `ok: false` for every reaction failure it knows.
        for reply in [
            slack_error("already_reacted"),
            slack_error("missing_scope"),
            slack_ok(json!({ "ok": false })),
            HttpResponse {
                status: 200,
                body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
                retry_after: Some(2.0),
            },
            slack_text(500, "upstream error"),
        ] {
            let (adapter, mock) = adapter_with(vec![reply]);
            assert!(!adapter.add_reaction("C123", "1.1", "eyes").await);
            assert_eq!(mock.recorded().len(), 1);
        }

        let (adapter, mock) = adapter_with(vec![slack_error("no_reaction")]);
        assert!(!adapter.remove_reaction("C123", "1.1", "eyes").await);
        assert_eq!(mock.recorded().len(), 1);
    }

    #[tokio::test]
    async fn blank_reaction_inputs_make_no_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        for (chat_id, message_id, emoji) in [
            ("", "1.1", "eyes"),
            ("   ", "1.1", "eyes"),
            ("C123", "", "eyes"),
            ("C123", " \t", "eyes"),
            ("C123", "1.1", ""),
            ("C123", "1.1", "   "),
            ("C123", "1.1", "::"),
        ] {
            assert!(
                !adapter.add_reaction(chat_id, message_id, emoji).await,
                "add {chat_id:?}/{message_id:?}/{emoji:?}"
            );
            assert!(
                !adapter.remove_reaction(chat_id, message_id, emoji).await,
                "remove {chat_id:?}/{message_id:?}/{emoji:?}"
            );
        }
        assert!(
            mock.recorded().is_empty(),
            "blank input must not hit the wire"
        );
    }

    #[test]
    fn reaction_names_are_normalized_like_the_reference() {
        // Names the reference itself sends travel unchanged.
        assert_eq!(slack_reaction_name("eyes").as_deref(), Some("eyes"));
        assert_eq!(
            slack_reaction_name("white_check_mark").as_deref(),
            Some("white_check_mark")
        );
        assert_eq!(slack_reaction_name("x").as_deref(), Some("x"));
        // Colons are stripped, as everywhere the reference reads a name back from Slack.
        assert_eq!(slack_reaction_name(" :eyes: ").as_deref(), Some("eyes"));
        assert_eq!(slack_reaction_name("::Eyes::").as_deref(), Some("eyes"));
        // Aliases collapse onto the canonical name of the glyph they share.
        assert_eq!(slack_reaction_name("+1").as_deref(), Some("thumbsup"));
        assert_eq!(
            slack_reaction_name(":thumbsup:").as_deref(),
            Some("thumbsup")
        );
        assert_eq!(slack_reaction_name("-1").as_deref(), Some("thumbsdown"));
        assert_eq!(
            slack_reaction_name("heavy_check_mark").as_deref(),
            Some("white_check_mark")
        );
        // A pasted glyph becomes its name too, with or without the variation selector.
        assert_eq!(
            slack_reaction_name("\u{1f44d}").as_deref(),
            Some("thumbsup")
        );
        assert_eq!(
            slack_reaction_name("\u{26a0}\u{fe0f}").as_deref(),
            Some("warning")
        );
        assert_eq!(
            slack_reaction_name("\u{2705}").as_deref(),
            Some("white_check_mark")
        );
        // A skin-tone suffix is part of the name Slack matches, not an alias.
        assert_eq!(
            slack_reaction_name("thumbsup::skin-tone-2").as_deref(),
            Some("thumbsup::skin-tone-2")
        );
        // A workspace custom emoji is not in the reference table, so it travels as written.
        assert_eq!(
            slack_reaction_name("party_parrot").as_deref(),
            Some("party_parrot")
        );
        // Nothing usable: blank, colons only, or a name Slack's grammar cannot carry.
        assert_eq!(slack_reaction_name(""), None);
        assert_eq!(slack_reaction_name("   "), None);
        assert_eq!(slack_reaction_name("::"), None);
        assert_eq!(slack_reaction_name("eyes eyes"), None);
        assert_eq!(slack_reaction_name("eyes\n").as_deref(), Some("eyes"));
    }

    // ----- outbound media: Slack's three-step external upload -----

    /// A transport that records requests and always fails at the connection level.
    #[derive(Default)]
    struct BrokenTransport {
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl BrokenTransport {
        fn recorded(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl Transport for BrokenTransport {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request);
            }
            Err(TransportError::Request("connection reset by peer".into()))
        }
    }

    #[test]
    fn slack_supports_media() {
        let (adapter, _mock) = adapter_with(Vec::new());
        assert!(adapter.supports_media());
    }

    /// The whole transcript: upload URL → multipart POST → completion, with the fields the
    /// reference sends (`channel_id`, `initial_comment`, `thread_ts`, `files[{id,title}]`).
    #[tokio::test]
    async fn media_bytes_run_the_three_step_external_upload() {
        let (adapter, mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F0UPLOAD1"),
            slack_text(200, "OK - 5"),
            completion_reply("F0UPLOAD1", "note.txt", "C123", "1500000000.000200"),
        ]);
        let media = bytes_media(MediaKind::Document, b"hello")
            .with_filename("note.txt")
            .with_mime("text/plain")
            .with_caption("**bold** caption");

        let result = adapter
            .send_media("C123", &media, Some("1500000000.000100"))
            .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("1500000000.000200"));
        assert!(result.error_kind.is_none());
        assert!(result.continuation_message_ids.is_empty());

        let requests = mock.recorded();
        assert_eq!(requests.len(), 3, "three steps, three requests");

        // Step 1: files.getUploadURLExternal, form-encoded filename + byte length.
        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(
            requests[0].url,
            "https://slack.com/api/files.getUploadURLExternal"
        );
        assert!(has_bearer(&requests[0], "xoxb-test"));
        assert_eq!(
            content_type(&requests[0]),
            "application/x-www-form-urlencoded"
        );
        assert_eq!(
            form_pairs(&requests[0]),
            vec![
                ("filename".to_string(), "note.txt".to_string()),
                ("length".to_string(), "5".to_string()),
            ]
        );

        // Step 2: multipart POST to the returned URL; the pre-signed hop carries no token.
        assert_eq!(requests[1].method, HttpMethod::Post);
        assert_eq!(requests[1].url, "https://files.slack.com/upload/v1/abc123");
        assert!(
            !requests[1]
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization")),
            "the upload URL is already signed; the bot token must not ride along"
        );
        let boundary = boundary_of(&requests[1]);
        assert!(
            !boundary.is_empty(),
            "the upload must be multipart/form-data"
        );
        assert_eq!(
            content_type(&requests[1]),
            format!("multipart/form-data; boundary={boundary}")
        );
        let body =
            String::from_utf8_lossy(requests[1].body.as_deref().unwrap_or_default()).to_string();
        assert!(body.starts_with(&format!("--{boundary}\r\n")), "{body}");
        assert!(
            body.contains(
                "Content-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n"
            ),
            "{body}"
        );
        assert!(
            body.contains("Content-Type: text/plain\r\n\r\nhello\r\n"),
            "{body}"
        );
        assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");

        // Step 3: files.completeUploadExternal shares the file, with caption and thread.
        assert_eq!(requests[2].method, HttpMethod::Post);
        assert_eq!(
            requests[2].url,
            "https://slack.com/api/files.completeUploadExternal"
        );
        assert!(has_bearer(&requests[2], "xoxb-test"));
        assert_eq!(
            content_type(&requests[2]),
            "application/x-www-form-urlencoded"
        );
        assert_eq!(
            form_pairs(&requests[2]),
            vec![
                (
                    "files".to_string(),
                    json!([{ "id": "F0UPLOAD1", "title": "note.txt" }]).to_string()
                ),
                ("channel_id".to_string(), "C123".to_string()),
                ("initial_comment".to_string(), "*bold* caption".to_string()),
                ("thread_ts".to_string(), "1500000000.000100".to_string()),
            ]
        );
    }

    /// No caption and no `reply_to`: the completion body keeps the two required fields only.
    #[tokio::test]
    async fn media_without_caption_or_thread_omits_those_fields() {
        let (adapter, mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            slack_text(200, "OK - 5"),
            slack_ok(json!({ "ok": true, "files": [{ "id": "F1" }] })),
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(result.success, "{result:?}");
        // No shares/timestamp: the file id is the only handle Slack returned.
        assert_eq!(result.message_id.as_deref(), Some("F1"));

        let requests = mock.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            form_pairs(&requests[2]),
            vec![
                (
                    "files".to_string(),
                    json!([{ "id": "F1", "title": "attachment.bin" }]).to_string()
                ),
                ("channel_id".to_string(), "C123".to_string()),
            ]
        );
    }

    #[test]
    fn media_names_are_sanitized_and_defaulted() {
        assert_eq!(
            default_media_attachment(MediaKind::Image),
            ("image.png", "image/png")
        );
        assert_eq!(
            default_media_attachment(MediaKind::Video),
            ("video.mp4", "video/mp4")
        );
        assert_eq!(
            default_media_attachment(MediaKind::Audio),
            ("audio.mp3", "audio/mpeg")
        );
        assert_eq!(
            default_media_attachment(MediaKind::Document),
            ("attachment.bin", "application/octet-stream")
        );

        let bare = bytes_media(MediaKind::Image, b"png");
        assert_eq!(media_filename(&bare), "image.png");
        assert_eq!(media_mime(&bare), "image/png");

        // A CRLF in a filename would inject a part header; a MIME without `/` is not a type.
        let hostile = bytes_media(MediaKind::Document, b"x")
            .with_filename("bad\r\nname\".txt")
            .with_mime("not-a-mime");
        assert_eq!(media_filename(&hostile), "badname.txt");
        assert_eq!(media_mime(&hostile), "application/octet-stream");
    }

    #[tokio::test]
    async fn media_upload_url_ok_false_stops_before_the_upload() {
        let (adapter, mock) = adapter_with(vec![slack_error("invalid_auth")]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert!(!result.retryable);
        assert!(result.message_id.is_none());
        assert_eq!(
            mock.recorded().len(),
            1,
            "a failed upload-URL request must stop the flow"
        );
    }

    #[tokio::test]
    async fn media_upload_url_reply_without_fields_is_a_failure() {
        let (adapter, mock) = adapter_with(vec![slack_ok(json!({ "ok": true, "file_id": "F1" }))]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("unknown"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("no upload_url"),
            "{result:?}"
        );
        assert_eq!(mock.recorded().len(), 1);

        let (adapter, mock) = adapter_with(vec![slack_ok(json!({
            "ok": true,
            "upload_url": "https://files.slack.com/upload/v1/abc123"
        }))]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("no file_id"),
            "{result:?}"
        );
        assert_eq!(mock.recorded().len(), 1);
    }

    #[tokio::test]
    async fn media_upload_failure_stops_before_completion() {
        let (adapter, mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            slack_text(500, "upstream error"),
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(!result.success);
        assert!(result.retryable, "a 5xx upload is worth another attempt");
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.error.as_deref().unwrap_or_default().contains("500"));

        let requests = mock.recorded();
        assert_eq!(
            requests.len(),
            2,
            "completion must not run after a failed upload"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.url.ends_with("files.completeUploadExternal")),
            "an incomplete upload must never be completed"
        );
    }

    #[tokio::test]
    async fn media_upload_429_is_retryable_with_retry_after() {
        let (adapter, _mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            HttpResponse {
                status: 429,
                body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
                retry_after: Some(7.0),
            },
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(!result.success);
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(7.0));
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
    }

    #[tokio::test]
    async fn media_upload_forbidden_not_found_and_server_errors_are_typed() {
        for (status, kind, retryable) in [
            (403, "forbidden", false),
            (404, "not_found", false),
            (503, "transient", true),
        ] {
            let (adapter, mock) = adapter_with(vec![
                upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
                slack_text(status, "nope"),
            ]);
            let result = adapter
                .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
                .await;

            assert!(!result.success, "{status} must not report success");
            assert_eq!(result.error_kind.as_deref(), Some(kind), "{status}");
            assert_eq!(result.retryable, retryable, "{status}");
            assert_eq!(mock.recorded().len(), 2);
        }
    }

    #[tokio::test]
    async fn media_upload_rejects_a_json_error_on_http_200() {
        let (adapter, _mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            HttpResponse {
                status: 200,
                body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
                retry_after: Some(2.5),
            },
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert_eq!(result.retry_after, Some(2.5));

        let (adapter, _mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            slack_text(200, r#"{"ok":false,"error":"file_upload_size_restricted"}"#),
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("too_long"));
        assert!(!result.retryable);
    }

    #[tokio::test]
    async fn media_upload_rejects_an_html_login_page() {
        let (adapter, _mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            slack_text(200, "<html><body>sign in</body></html>"),
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("HTML page"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn media_completion_failure_is_surfaced() {
        let (adapter, mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            slack_text(200, "OK - 5"),
            slack_error("channel_not_found"),
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("not_found"));
        assert!(result.message_id.is_none());
        assert_eq!(mock.recorded().len(), 3);

        // File-endpoint error codes the text lane never sees are classified for uploads only.
        let (adapter, _mock) = adapter_with(vec![
            upload_url_reply("https://files.slack.com/upload/v1/abc123", "F1"),
            slack_text(200, "OK - 5"),
            slack_error("file_uploads_disabled"),
        ]);
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
    }

    #[tokio::test]
    async fn media_transport_error_is_retryable() {
        let transport = Arc::new(BrokenTransport::default());
        let adapter = SlackAdapter::new(transport.clone(), "xoxb-test");
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b"hello"), None)
            .await;

        assert!(!result.success);
        assert!(result.retryable);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("transport error"),
            "{result:?}"
        );
        assert_eq!(transport.recorded().len(), 1);
    }

    #[tokio::test]
    async fn media_empty_bytes_are_refused_without_a_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        let result = adapter
            .send_media("C123", &bytes_media(MediaKind::Document, b""), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("empty")
        );
        assert!(
            mock.recorded().is_empty(),
            "an empty upload must not hit the wire"
        );
    }

    #[tokio::test]
    async fn media_url_fetches_then_runs_the_three_step_upload() {
        let payload = b"\x89PNG\r\n\x1a\nfake-png-bytes".to_vec();
        let url = "https://cdn.example.test/pic.png";
        let (adapter, mock) = adapter_with_bytes(
            vec![
                upload_url_reply("https://files.slack.com/upload/v1/abc123", "F0URL1"),
                slack_text(200, &format!("OK - {}", payload.len())),
                completion_reply("F0URL1", "image.png", "C123", "1500000000.000200"),
            ],
            vec![Ok(payload.clone())],
        );
        let media = OutboundMedia::image_url(url).with_caption("**bold** caption");

        let result = adapter
            .send_media("C123", &media, Some("1500000000.000100"))
            .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("1500000000.000200"));
        assert!(result.error_kind.is_none());

        let byte_requests = mock.byte_requests();
        assert_eq!(byte_requests.len(), 1, "one guarded byte fetch");
        let (fetch, max_bytes) = &byte_requests[0];
        assert_eq!(fetch.method, HttpMethod::Get);
        assert_eq!(fetch.url, url);
        assert_eq!(*max_bytes, SLACK_MAX_UPLOAD_BYTES);
        assert!(
            !fetch
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization")),
            "the external media GET must not carry the Slack bot token: {:?}",
            fetch.headers
        );

        let requests = mock.recorded();
        assert_eq!(requests.len(), 3, "three Slack API steps after the fetch");
        assert_eq!(
            requests[0].url,
            "https://slack.com/api/files.getUploadURLExternal"
        );
        assert!(has_bearer(&requests[0], "xoxb-test"));
        assert_eq!(
            form_pairs(&requests[0]),
            vec![
                ("filename".to_string(), "image.png".to_string()),
                ("length".to_string(), payload.len().to_string()),
            ]
        );

        assert_eq!(requests[1].url, "https://files.slack.com/upload/v1/abc123");
        let boundary = boundary_of(&requests[1]);
        let upload_body = requests[1].body.as_deref().unwrap_or_default();
        assert!(
            upload_body
                .windows(payload.len())
                .any(|window| window == payload.as_slice()),
            "the downloaded bytes must reach the upload verbatim"
        );
        let upload_text = String::from_utf8_lossy(upload_body);
        assert!(
            upload_text.contains(
                "Content-Disposition: form-data; name=\"file\"; filename=\"image.png\"\r\n"
            ),
            "{upload_text}"
        );
        assert!(
            upload_text.contains("Content-Type: image/png\r\n\r\n"),
            "a bare image URL uploads as image/png: {upload_text}"
        );
        assert!(
            upload_text.ends_with(&format!("--{boundary}--\r\n")),
            "{upload_text}"
        );

        assert_eq!(
            requests[2].url,
            "https://slack.com/api/files.completeUploadExternal"
        );
        assert_eq!(
            form_pairs(&requests[2]),
            vec![
                (
                    "files".to_string(),
                    json!([{ "id": "F0URL1", "title": "image.png" }]).to_string()
                ),
                ("channel_id".to_string(), "C123".to_string()),
                ("initial_comment".to_string(), "*bold* caption".to_string()),
                ("thread_ts".to_string(), "1500000000.000100".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn media_url_refuses_untrusted_targets_and_falls_back_to_link_text() {
        for url in [
            "http://127.0.0.1/a.png",
            "http://localhost/a.png",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.5/internal.png",
            "file:///etc/passwd",
        ] {
            let (adapter, mock) = adapter_with(vec![slack_ok(
                json!({ "ok": true, "ts": "1500000000.000500" }),
            )]);
            let media = OutboundMedia::image_url(url).with_caption("see this");
            let result = adapter
                .send_media("C123", &media, Some("1500000000.000100"))
                .await;

            assert!(result.success, "{url}: {result:?}");
            assert_eq!(result.message_id.as_deref(), Some("1500000000.000500"));
            assert!(
                mock.byte_requests().is_empty(),
                "{url} must be refused before any fetch"
            );
            let requests = mock.recorded();
            assert_eq!(requests.len(), 1, "{url}: only the text fallback posts");
            assert_eq!(requests[0].url, "https://slack.com/api/chat.postMessage");
            let body = body_of(&requests[0]);
            assert_eq!(body["text"], format!("see this\n{url}"));
            assert_eq!(body["thread_ts"], "1500000000.000100");
        }
    }

    #[tokio::test]
    async fn media_url_download_failure_or_empty_or_oversize_falls_back_to_link_text() {
        for byte_reply in [
            Err(TransportError::Request("404 not found".into())),
            Err(TransportError::TooLarge(SLACK_MAX_UPLOAD_BYTES)),
            Ok(Vec::new()),
        ] {
            let url = "https://cdn.example.test/missing.png";
            let (adapter, mock) = adapter_with_bytes(
                vec![slack_ok(json!({ "ok": true, "ts": "1500000000.000600" }))],
                vec![byte_reply],
            );
            let media = OutboundMedia::image_url(url);
            let result = adapter.send_media("C123", &media, None).await;

            assert!(result.success, "{result:?}");
            assert_eq!(result.message_id.as_deref(), Some("1500000000.000600"));
            assert_eq!(mock.byte_requests().len(), 1);
            let requests = mock.recorded();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url, "https://slack.com/api/chat.postMessage");
            let body = body_of(&requests[0]);
            assert_eq!(
                body["text"], url,
                "without a caption the fallback is the bare URL"
            );
            assert!(body.get("thread_ts").is_none());
        }
    }

    #[tokio::test]
    async fn media_url_upload_failure_falls_back_to_link_text() {
        let payload = b"remote-image-bytes".to_vec();
        let url = "https://cdn.example.test/pic.png";

        // Failure at files.getUploadURLExternal.
        let (adapter, mock) = adapter_with_bytes(
            vec![
                slack_error("file_uploads_disabled"),
                slack_ok(json!({ "ok": true, "ts": "1500000000.000700" })),
            ],
            vec![Ok(payload.clone())],
        );
        let media = OutboundMedia::image_url(url).with_caption("remote pic");
        let result = adapter
            .send_media("C123", &media, Some("1500000000.000100"))
            .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("1500000000.000700"));
        assert_eq!(mock.byte_requests().len(), 1);
        let requests = mock.recorded();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].url,
            "https://slack.com/api/files.getUploadURLExternal"
        );
        assert_eq!(requests[1].url, "https://slack.com/api/chat.postMessage");
        let fallback = body_of(&requests[1]);
        assert_eq!(fallback["text"], format!("remote pic\n{url}"));
        assert_eq!(fallback["thread_ts"], "1500000000.000100");

        // Failure at the multipart upload POST.
        let (adapter, mock) = adapter_with_bytes(
            vec![
                upload_url_reply("https://files.slack.com/upload/v1/abc123", "F2"),
                slack_text(500, "upstream error"),
                slack_ok(json!({ "ok": true, "ts": "1500000000.000800" })),
            ],
            vec![Ok(payload)],
        );
        let media = OutboundMedia::image_url(url);
        let result = adapter.send_media("C123", &media, None).await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.message_id.as_deref(), Some("1500000000.000800"));
        assert_eq!(mock.byte_requests().len(), 1);
        let requests = mock.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].url, "https://slack.com/api/chat.postMessage");
        assert_eq!(body_of(&requests[2])["text"], url);
    }

    #[tokio::test]
    async fn media_url_honours_explicit_filename_and_mime() {
        let payload = b"webp-bytes".to_vec();
        let url = "https://cdn.example.test/pic.png";
        let (adapter, mock) = adapter_with_bytes(
            vec![
                upload_url_reply("https://files.slack.com/upload/v1/xyz789", "F3"),
                slack_text(200, &format!("OK - {}", payload.len())),
                completion_reply("F3", "chart.webp", "C123", "1500000000.000900"),
            ],
            vec![Ok(payload)],
        );
        let media = OutboundMedia::image_url(url)
            .with_filename("chart.webp")
            .with_mime("image/webp");

        let result = adapter.send_media("C123", &media, None).await;
        assert!(result.success, "{result:?}");

        let requests = mock.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            form_pairs(&requests[0]),
            vec![
                ("filename".to_string(), "chart.webp".to_string()),
                ("length".to_string(), "10".to_string()),
            ]
        );
        let upload_text = String::from_utf8_lossy(requests[1].body.as_deref().unwrap_or_default());
        assert!(
            upload_text.contains("filename=\"chart.webp\"\r\n"),
            "{upload_text}"
        );
        assert!(
            upload_text.contains("Content-Type: image/webp\r\n\r\n"),
            "{upload_text}"
        );
        assert_eq!(
            form_pairs(&requests[2])[0],
            (
                "files".to_string(),
                json!([{ "id": "F3", "title": "chart.webp" }]).to_string()
            )
        );
    }

    #[tokio::test]
    async fn media_over_the_size_cap_is_refused_without_a_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        let oversized = bytes_media(MediaKind::Video, &vec![0u8; SLACK_MAX_UPLOAD_BYTES + 1]);
        let result = adapter.send_media("C123", &oversized, None).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("too_long"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("per-file upload cap")
        );
        assert!(mock.recorded().is_empty());
    }

    #[test]
    fn completed_upload_id_follows_the_reference_preference_order() {
        let shared = json!({
            "ok": true,
            "files": [{
                "id": "F1",
                "timestamp": 1_700_000_000,
                "shares": { "public": { "C1": [{ "ts": "1.2" }] } }
            }]
        });
        assert_eq!(completed_upload_id(&shared, "F9"), "1.2");

        let timestamped =
            json!({ "ok": true, "files": [{ "id": "F1", "timestamp": 1_700_000_000 }] });
        assert_eq!(completed_upload_id(&timestamped, "F9"), "1700000000");

        let top_level_ts = json!({ "ok": true, "ts": "5.6" });
        assert_eq!(completed_upload_id(&top_level_ts, "F9"), "5.6");

        let bare = json!({ "ok": true, "files": [{ "id": "F1", "title": "a.txt" }] });
        assert_eq!(completed_upload_id(&bare, "F9"), "F1");

        let single_file = json!({
            "ok": true,
            "file": { "id": "F2", "shares": { "private": { "D1": [{ "ts": "3.4" }] } } }
        });
        assert_eq!(completed_upload_id(&single_file, "F2"), "3.4");

        let empty = json!({ "ok": true });
        assert_eq!(completed_upload_id(&empty, "F9"), "F9");
    }

    #[test]
    fn upload_error_codes_map_to_the_send_taxonomy() {
        assert_eq!(upload_error_kind("file_upload_size_restricted"), "too_long");
        assert_eq!(upload_error_kind("snippet_too_large"), "too_long");
        assert_eq!(upload_error_kind("file_uploads_disabled"), "forbidden");
        assert_eq!(upload_error_kind("missing_scope"), "forbidden");
        assert_eq!(upload_error_kind("file_not_found"), "not_found");
        assert_eq!(upload_error_kind("invalid_channel"), "not_found");
        assert_eq!(upload_error_kind("ratelimited"), "rate_limited");
        assert_eq!(upload_error_kind("something_else"), "unknown");
        // The text lane keeps its own table: an upload-only code stays unclassified there.
        assert_eq!(error_kind("file_uploads_disabled"), "unknown");
    }

    // ----- native draft streaming (chat.startStream / chat.appendStream) -----------------------

    /// `chat.startStream` success: the envelope carries the streamed message `ts`.
    fn stream_started(ts: &str) -> HttpResponse {
        slack_ok(json!({ "ok": true, "ts": ts }))
    }

    /// `chat.appendStream` / `chat.stopStream` success: a bare `ok: true`.
    fn stream_accepted() -> HttpResponse {
        slack_ok(json!({ "ok": true }))
    }

    #[test]
    fn slack_advertises_native_draft_streaming() {
        let (adapter, mock) = adapter_with(Vec::new());
        assert!(adapter.supports_draft_streaming());
        assert!(
            mock.recorded().is_empty(),
            "the capability flag is a flag, not a call"
        );
    }

    #[tokio::test]
    async fn first_draft_frame_starts_a_stream_and_later_frames_append_the_delta() {
        let (adapter, mock) =
            adapter_with(vec![stream_started("1500000000.000300"), stream_accepted()]);

        // First frame: chat.startStream, with the consumer's cursor glyph stripped.
        let first = adapter.send_draft("C123", 1, "Hello **world** ▍").await;
        assert!(first.success, "{first:?}");
        assert_eq!(first.message_id.as_deref(), Some("1500000000.000300"));

        // Later frame: only the delta past the streamed text is appended.
        let second = adapter
            .send_draft("C123", 1, "Hello **world** and more")
            .await;
        assert!(second.success, "{second:?}");
        assert_eq!(second.message_id.as_deref(), Some("1500000000.000300"));

        // A frame identical to the streamed text costs no request at all.
        let third = adapter
            .send_draft("C123", 1, "Hello **world** and more")
            .await;
        assert!(third.success, "{third:?}");
        assert_eq!(third.message_id.as_deref(), Some("1500000000.000300"));

        let requests = mock.recorded();
        assert_eq!(
            requests.len(),
            2,
            "the repeated frame must not hit the wire: {requests:?}"
        );

        assert_eq!(requests[0].method, HttpMethod::Post);
        assert_eq!(requests[0].url, "https://slack.com/api/chat.startStream");
        assert!(has_bearer(&requests[0], "xoxb-test"));
        let started = body_of(&requests[0]);
        assert_eq!(started["channel"], "C123");
        assert_eq!(
            started["markdown_text"], "Hello **world**",
            "the cursor glyph must be stripped before it reaches Slack: {started}"
        );
        assert!(
            started.get("thread_ts").is_none(),
            "send_draft is handed no metadata, so no thread anchor is invented: {started}"
        );

        assert_eq!(requests[1].method, HttpMethod::Post);
        assert_eq!(requests[1].url, "https://slack.com/api/chat.appendStream");
        assert!(has_bearer(&requests[1], "xoxb-test"));
        let appended = body_of(&requests[1]);
        assert_eq!(appended["channel"], "C123");
        assert_eq!(
            appended["ts"], "1500000000.000300",
            "the append must address the started message"
        );
        assert_eq!(
            appended["markdown_text"], " and more",
            "chat.appendStream is append-only, so only the delta may travel: {appended}"
        );
    }

    #[tokio::test]
    async fn draft_stream_state_is_isolated_per_channel_and_draft() {
        let (adapter, mock) = adapter_with(vec![
            stream_started("ts.chat1.draft1"),
            stream_started("ts.chat2.draft1"),
            stream_started("ts.chat1.draft2"),
            stream_accepted(),
        ]);

        assert!(adapter.send_draft("C1", 1, "alpha").await.success);
        // A different channel is a different stream.
        assert!(adapter.send_draft("C2", 1, "beta").await.success);
        // A different draft in the first channel opens its own stream instead of reusing C1/1's.
        assert!(adapter.send_draft("C1", 2, "gamma").await.success);
        // Back to the first draft: it appends into its own message, not the newest stream.
        let appended = adapter.send_draft("C1", 1, "alpha delta").await;
        assert!(appended.success, "{appended:?}");
        assert_eq!(appended.message_id.as_deref(), Some("ts.chat1.draft1"));

        let requests = mock.recorded();
        assert_eq!(requests.len(), 4);
        let urls: Vec<&str> = requests
            .iter()
            .map(|request| request.url.as_str())
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://slack.com/api/chat.startStream",
                "https://slack.com/api/chat.startStream",
                "https://slack.com/api/chat.startStream",
                "https://slack.com/api/chat.appendStream",
            ]
        );
        assert_eq!(body_of(&requests[0])["channel"], "C1");
        assert_eq!(body_of(&requests[1])["channel"], "C2");
        assert_eq!(body_of(&requests[2])["channel"], "C1");
        assert_eq!(
            body_of(&requests[3])["ts"],
            "ts.chat1.draft1",
            "the append must land in draft 1's stream"
        );
        assert_eq!(body_of(&requests[3])["markdown_text"], " delta");
    }

    #[test]
    fn the_stream_cursor_glyph_is_stripped_before_the_wire() {
        for glyph in STREAM_CURSOR_GLYPHS {
            assert_eq!(strip_stream_cursor(&format!("working{glyph}")), "working");
            assert_eq!(
                strip_stream_cursor(&format!("working {glyph}  ")),
                "working"
            );
            assert_eq!(
                strip_stream_cursor(glyph),
                "",
                "a frame that is only a cursor carries no text"
            );
        }
        // Only a *trailing* glyph is a cursor: text that carries one keeps it.
        assert_eq!(strip_stream_cursor("a ▍ b"), "a ▍ b");
        assert_eq!(strip_stream_cursor("plain"), "plain");
        assert_eq!(strip_stream_cursor(""), "");
        // An unterminated frame keeps its own trailing whitespace, as the reference returns `text`.
        assert_eq!(strip_stream_cursor("still going  "), "still going  ");
    }

    #[tokio::test]
    async fn a_cursor_only_frame_is_refused_without_a_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        let result = adapter.send_draft("C123", 1, " ▍ ").await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(mock.recorded().is_empty());
    }

    #[tokio::test]
    async fn an_unsupported_marker_latches_the_native_stream_off() {
        for code in [
            "unknown_method",
            "missing_scope",
            "not_allowed",
            "feature_not_enabled",
            "method_deprecated",
            "streaming_not_allowed",
            "not_authed",
            "invalid_method",
        ] {
            let (adapter, mock) = adapter_with(vec![slack_error(code)]);
            assert!(adapter.supports_draft_streaming(), "{code}");

            let result = adapter.send_draft("C123", 1, "hello").await;
            assert!(!result.success, "{code}");
            assert_eq!(
                result.error_kind.as_deref(),
                Some("forbidden"),
                "{code}: a capability the app lacks is not retryable"
            );
            assert!(!result.retryable, "{code}");
            assert!(
                result.error.as_deref().unwrap_or_default().contains(code),
                "{code}: {result:?}"
            );

            // The state is remembered, exactly as the reference's `_native_stream_unsupported`.
            assert!(!adapter.supports_draft_streaming(), "{code}");
            let again = adapter.send_draft("C123", 1, "hello again").await;
            assert!(!again.success, "{code}");
            assert_eq!(again.error_kind.as_deref(), Some("forbidden"), "{code}");
            assert_eq!(
                mock.recorded().len(),
                1,
                "{code}: only the first frame may reach the wire"
            );
        }
    }

    #[tokio::test]
    async fn draft_failures_keep_the_send_taxonomy() {
        let (adapter, _mock) = adapter_with(vec![slack_error("channel_not_found")]);
        let result = adapter.send_draft("C404", 1, "hello").await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("not_found"));

        let (adapter, _mock) = adapter_with(vec![HttpResponse {
            status: 200,
            body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
            retry_after: Some(5.0),
        }]);
        let result = adapter.send_draft("C123", 1, "hello").await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(5.0));

        let (adapter, _mock) = adapter_with(vec![slack_text(
            500,
            r#"{"ok":false,"error":"fatal_error"}"#,
        )]);
        let result = adapter.send_draft("C123", 1, "hello").await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);

        // A stream without a `ts` cannot be appended to, so `ok: true` alone is not a success.
        let (adapter, _mock) = adapter_with(vec![slack_ok(json!({ "ok": true }))]);
        let result = adapter.send_draft("C123", 1, "hello").await;
        assert!(
            !result.success,
            "a streamed message without a ts must not report success"
        );
        assert!(result.message_id.is_none());
        assert_eq!(result.error_kind.as_deref(), Some("unknown"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("no ts"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_rewritten_prefix_seals_the_stream_and_fails_the_frame() {
        let (adapter, mock) = adapter_with(vec![
            stream_started("ts.sealed"),
            stream_accepted(),
            stream_started("ts.fresh"),
        ]);
        assert!(adapter.send_draft("C123", 1, "Hello").await.success);

        let rewritten = adapter.send_draft("C123", 1, "Goodbye").await;
        assert!(
            !rewritten.success,
            "an append-only stream cannot be rewritten in place"
        );
        assert_eq!(rewritten.error_kind.as_deref(), Some("bad_format"));
        assert!(
            rewritten
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("rewrote"),
            "{rewritten:?}"
        );

        let requests = mock.recorded();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].url, "https://slack.com/api/chat.stopStream");
        assert_eq!(body_of(&requests[1])["channel"], "C123");
        assert_eq!(
            body_of(&requests[1])["ts"],
            "ts.sealed",
            "the sealed stream is the one that was open"
        );

        // The dead stream is forgotten, so the next frame opens a fresh one.
        let fresh = adapter.send_draft("C123", 1, "Hello again").await;
        assert!(fresh.success, "{fresh:?}");
        assert_eq!(fresh.message_id.as_deref(), Some("ts.fresh"));
        let requests = mock.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].url, "https://slack.com/api/chat.startStream");
    }

    #[tokio::test]
    async fn a_server_sealed_stream_is_reopened_with_only_the_unsent_tail() {
        let (adapter, mock) = adapter_with(vec![
            stream_started("ts.first"),
            slack_error("message_not_in_streaming_state"),
            stream_started("ts.second"),
            stream_accepted(),
        ]);
        assert!(adapter.send_draft("C123", 7, "Hello").await.success);

        let reopened = adapter.send_draft("C123", 7, "Hello world").await;
        assert!(reopened.success, "{reopened:?}");
        assert_eq!(reopened.message_id.as_deref(), Some("ts.second"));

        let requests = mock.recorded();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].url, "https://slack.com/api/chat.appendStream");
        assert_eq!(body_of(&requests[1])["markdown_text"], " world");
        assert_eq!(requests[2].url, "https://slack.com/api/chat.startStream");
        assert_eq!(body_of(&requests[2])["channel"], "C123");
        assert_eq!(
            body_of(&requests[2])["markdown_text"],
            " world",
            "the reopened stream is seeded with only the text past the sealed message"
        );

        // The full text stays the high-water mark, so the next delta still diffs correctly.
        let extended = adapter.send_draft("C123", 7, "Hello world!").await;
        assert!(extended.success, "{extended:?}");
        assert_eq!(extended.message_id.as_deref(), Some("ts.second"));
        let requests = mock.recorded();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[3].url, "https://slack.com/api/chat.appendStream");
        assert_eq!(body_of(&requests[3])["ts"], "ts.second");
        assert_eq!(body_of(&requests[3])["markdown_text"], "!");
    }

    #[tokio::test]
    async fn blank_draft_inputs_are_refused_without_a_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        for (chat_id, content) in [
            ("", "hello"),
            ("   ", "hello"),
            ("C123", ""),
            ("C123", " \n\t "),
        ] {
            let result = adapter.send_draft(chat_id, 1, content).await;
            assert!(!result.success, "{chat_id:?}/{content:?}");
            assert_eq!(
                result.error_kind.as_deref(),
                Some("bad_format"),
                "{chat_id:?}/{content:?}"
            );
            assert!(result.message_id.is_none());
        }
        assert!(
            mock.recorded().is_empty(),
            "a blank draft must not hit the wire"
        );
    }

    // ----- rich cards (Block Kit) -------------------------------------------------------------

    /// A transport with no network at all: every call is a connection failure.
    struct DownTransport;

    #[async_trait]
    impl Transport for DownTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request("connection reset".to_string()))
        }
    }

    /// `chat.postMessage` success for a posted message `ts`.
    fn posted(ts: &str) -> HttpResponse {
        slack_ok(json!({ "ok": true, "channel": "C123", "ts": ts }))
    }

    /// The one request a card send must produce.
    fn the_card_request(mock: &Arc<MockTransport>) -> HttpRequest {
        let requests = mock.recorded();
        assert_eq!(requests.len(), 1, "a card is one chat.postMessage call");
        requests[0].clone()
    }

    #[tokio::test]
    async fn supports_cards_is_true_without_a_request() {
        let (adapter, mock) = adapter_with(Vec::new());
        assert!(adapter.supports_cards());
        assert!(
            mock.recorded().is_empty(),
            "a capability flag must not hit the wire"
        );
    }

    #[tokio::test]
    async fn card_blocks_are_posted_with_a_text_fallback_derived_from_them() {
        let (adapter, mock) = adapter_with(vec![posted("1700000000.000200")]);
        let card = json!([
            {
                "type": "header",
                "text": { "type": "plain_text", "text": "Deploy finished" }
            },
            {
                "type": "section",
                "text": { "type": "mrkdwn", "text": "All tests green" },
                "fields": [
                    { "type": "mrkdwn", "text": "*branch:* main" },
                    { "type": "mrkdwn", "text": "*commit:* abc123" }
                ]
            },
            {
                "type": "context",
                "elements": [{ "type": "mrkdwn", "text": "vikram · 12s" }]
            }
        ]);
        let result = adapter.send_card("C123", &card).await;

        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.message_id.as_deref(), Some("1700000000.000200"));
        assert!(result.error.is_none());
        assert_eq!(result.error_kind, None);
        assert!(!result.retryable);
        // The raw envelope rides along, the way `send` reports the last post.
        assert_eq!(
            result
                .raw_response
                .as_ref()
                .and_then(|raw| raw.get("ok"))
                .and_then(Value::as_bool),
            Some(true)
        );

        let request = the_card_request(&mock);
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.url, "https://slack.com/api/chat.postMessage");
        assert!(has_bearer(&request, "xoxb-test"));
        let body = body_of(&request);
        assert_eq!(body["channel"], "C123");
        // The payload is passed through unchanged: the caller's blocks are what Slack receives.
        assert_eq!(body["blocks"], card);
        // No `text` was supplied, so it is derived from the card's own text objects in reading
        // order (header, section text, section fields, context elements).
        assert_eq!(
            body["text"],
            "Deploy finished\nAll tests green\n*branch:* main\n*commit:* abc123\nvikram · 12s"
        );
        // A card is not threaded: `send_card` is handed no reply target.
        assert!(body.get("thread_ts").is_none(), "{body}");
    }

    #[tokio::test]
    async fn the_object_form_carries_the_callers_own_text_fallback() {
        let (adapter, mock) = adapter_with(vec![posted("1700000000.000300")]);
        let card = json!({
            "text": "Heads up: build 42 is live",
            "blocks": [{
                "type": "section",
                "text": { "type": "mrkdwn", "text": "The body Slack renders" }
            }]
        });
        let result = adapter.send_card("C123", &card).await;

        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.message_id.as_deref(), Some("1700000000.000300"));
        let body = body_of(&the_card_request(&mock));
        assert_eq!(body["channel"], "C123");
        // The caller's `text` wins over anything derived, and the wrapper is not posted as a block.
        assert_eq!(body["text"], "Heads up: build 42 is live");
        assert_eq!(body["blocks"], card["blocks"]);
        assert_eq!(body["blocks"].as_array().map(Vec::len), Some(1));
        assert!(
            body.get("mrkdwn").is_none(),
            "the card lane sends exactly channel/text/blocks: {body}"
        );
    }

    #[tokio::test]
    async fn a_blank_object_text_is_ignored_and_the_fallback_is_derived() {
        let (adapter, mock) = adapter_with(vec![posted("1700000000.000310")]);
        let card = json!({
            "text": "   ",
            "blocks": [{
                "type": "section",
                "text": { "type": "mrkdwn", "text": "Derived instead" }
            }]
        });
        let result = adapter.send_card("C123", &card).await;

        assert!(result.success, "{:?}", result.error);
        assert_eq!(body_of(&the_card_request(&mock))["text"], "Derived instead");
    }

    #[tokio::test]
    async fn a_card_with_no_text_at_all_posts_without_a_blank_fallback() {
        let (adapter, mock) = adapter_with(vec![posted("1700000000.000400")]);
        let card = json!([
            { "type": "divider" },
            { "type": "image", "image_url": "https://example.test/a.png", "alt_text": "chart" }
        ]);
        let result = adapter.send_card("C123", &card).await;

        assert!(result.success, "{:?}", result.error);
        let body = body_of(&the_card_request(&mock));
        assert_eq!(body["blocks"], card);
        // Nothing readable to derive: no empty `text` is sent (Slack accepts a blocks-only post),
        // and no placeholder copy is invented for the notification.
        assert!(body.get("text").is_none(), "{body}");
    }

    #[tokio::test]
    async fn an_oversized_derived_fallback_is_clamped_to_the_message_budget() {
        let (adapter, mock) = adapter_with(vec![posted("1700000000.000500")]);
        let card = json!([{
            "type": "section",
            "text": { "type": "mrkdwn", "text": "x".repeat(SLACK_MAX_MESSAGE_LENGTH * 2) }
        }]);
        let result = adapter.send_card("C123", &card).await;

        assert!(result.success, "{:?}", result.error);
        let body = body_of(&the_card_request(&mock));
        let text = body["text"].as_str().unwrap_or_default();
        assert_eq!(text.chars().count(), SLACK_MAX_MESSAGE_LENGTH);
        // Only the fallback is clamped: the blocks themselves are posted as given.
        assert_eq!(
            body["blocks"][0]["text"]["text"].as_str().map(str::len),
            Some(SLACK_MAX_MESSAGE_LENGTH * 2)
        );
    }

    #[tokio::test]
    async fn invalid_cards_are_refused_with_zero_requests() {
        let (adapter, mock) = adapter_with(Vec::new());
        let cases: Vec<(&str, Value)> = vec![
            ("a bare string", json!("{\"type\":\"section\"}")),
            ("a bare number", json!(42)),
            ("null", Value::Null),
            (
                "an object without blocks",
                json!({ "text": "no blocks here" }),
            ),
            (
                "an object with non-array blocks",
                json!({ "blocks": "nope" }),
            ),
            ("an empty blocks array", json!([])),
            (
                "a block without a type",
                json!([{ "type": "divider" }, { "text": { "text": "typeless" } }]),
            ),
            ("a block that is not an object", json!(["section"])),
        ];
        for (label, card) in cases {
            let result = adapter.send_card("C123", &card).await;
            assert!(!result.success, "{label} must not report success");
            assert_eq!(
                result.error_kind.as_deref(),
                Some("bad_format"),
                "{label}: {:?}",
                result.error
            );
            assert!(result.message_id.is_none(), "{label}");
            assert!(!result.retryable, "{label}");
            assert!(
                result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .starts_with("slack send card:"),
                "{label}: {:?}",
                result.error
            );
        }
        assert!(
            mock.recorded().is_empty(),
            "an invalid card must never reach the wire"
        );

        // The refusals name what was wrong, not just that something was.
        let string_card = adapter.send_card("C123", &json!("nope")).await;
        assert!(
            string_card
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("got a string"),
            "{:?}",
            string_card.error
        );
        let typeless = adapter
            .send_card("C123", &json!([{ "type": "divider" }, { "text": {} }]))
            .await;
        assert!(
            typeless
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("block 1"),
            "{:?}",
            typeless.error
        );

        // A blank channel is refused before the card is even inspected.
        let blank_channel = adapter
            .send_card("  ", &json!([{ "type": "divider" }]))
            .await;
        assert!(!blank_channel.success);
        assert_eq!(blank_channel.error_kind.as_deref(), Some("bad_format"));
        assert!(mock.recorded().is_empty());
    }

    #[tokio::test]
    async fn more_blocks_than_slack_accepts_are_refused_locally() {
        let (adapter, mock) = adapter_with(Vec::new());
        let blocks: Vec<Value> = (0..=SLACK_MAX_BLOCKS)
            .map(|idx| json!({ "type": "divider", "block_id": format!("b{idx}") }))
            .collect();
        let result = adapter.send_card("C123", &Value::Array(blocks)).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("too_long"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains(&SLACK_MAX_BLOCKS.to_string()),
            "{:?}",
            result.error
        );
        assert!(mock.recorded().is_empty(), "no request may be made");
    }

    #[tokio::test]
    async fn a_card_failure_envelope_is_a_typed_failure() {
        // Slack answers HTTP 200 with `ok: false`; the envelope decides.
        let (adapter, mock) = adapter_with(vec![slack_error("invalid_blocks")]);
        let result = adapter
            .send_card("C123", &json!([{ "type": "section" }]))
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(!result.retryable);
        assert!(result.message_id.is_none());
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("invalid_blocks"),
            "{:?}",
            result.error
        );
        assert_eq!(mock.recorded().len(), 1);

        // A permission error keeps the text lane's classification.
        let (adapter, _mock) = adapter_with(vec![slack_error("channel_not_found")]);
        let result = adapter
            .send_card("C404", &json!([{ "type": "divider" }]))
            .await;
        assert_eq!(result.error_kind.as_deref(), Some("not_found"));

        // `ratelimited` on a 200 carries the `Retry-After` through, retryable.
        let (adapter, _mock) = adapter_with(vec![HttpResponse {
            status: 200,
            body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
            retry_after: Some(4.0),
        }]);
        let result = adapter
            .send_card("C123", &json!([{ "type": "divider" }]))
            .await;
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(4.0));
    }

    #[tokio::test]
    async fn a_card_that_slack_accepts_without_a_ts_is_not_a_delivery() {
        let (adapter, _mock) = adapter_with(vec![slack_ok(json!({ "ok": true }))]);
        let result = adapter
            .send_card("C123", &json!([{ "type": "divider" }]))
            .await;

        assert!(
            !result.success,
            "an ok envelope with no ts delivered nothing"
        );
        assert_eq!(result.error_kind.as_deref(), Some("unknown"));
        assert!(result.message_id.is_none());
        assert_eq!(
            result.error.as_deref(),
            Some("slack chat.postMessage reply carried no message ts")
        );
    }

    #[tokio::test]
    async fn card_status_failures_map_onto_the_send_taxonomy() {
        // (status, body, expected kind, retryable)
        let cases = [
            (
                400,
                json!({ "ok": false, "error": "invalid_blocks" }),
                "bad_format",
                false,
            ),
            (
                400,
                json!({ "ok": false, "error": "invalid_arguments" }),
                "bad_format",
                false,
            ),
            (
                403,
                json!({ "ok": false, "error": "not_in_channel" }),
                "forbidden",
                false,
            ),
            (
                404,
                json!({ "ok": false, "error": "channel_not_found" }),
                "not_found",
                false,
            ),
            (
                500,
                json!({ "ok": false, "error": "internal_error" }),
                "transient",
                true,
            ),
            (
                503,
                json!({ "error": "service_unavailable" }),
                "transient",
                true,
            ),
        ];
        for (status, payload, kind, retryable) in cases {
            let (adapter, mock) = adapter_with(vec![slack_text(status, &payload.to_string())]);
            let result = adapter
                .send_card("C123", &json!([{ "type": "divider" }]))
                .await;
            assert!(!result.success, "HTTP {status} must not report success");
            assert_eq!(
                result.error_kind.as_deref(),
                Some(kind),
                "HTTP {status} {payload}"
            );
            assert_eq!(result.retryable, retryable, "HTTP {status} {payload}");
            assert_eq!(mock.recorded().len(), 1, "HTTP {status} {payload}");
        }

        // A 429 is retryable and keeps the server's Retry-After.
        let (adapter, _mock) = adapter_with(vec![HttpResponse {
            status: 429,
            body: json!({ "ok": false, "error": "ratelimited" }).to_string(),
            retry_after: Some(9.0),
        }]);
        let result = adapter
            .send_card("C123", &json!([{ "type": "divider" }]))
            .await;
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(9.0));

        // A reply that is not JSON at all cannot be read as a delivery.
        let (adapter, _mock) = adapter_with(vec![slack_text(200, "<html>proxy</html>")]);
        let result = adapter
            .send_card("C123", &json!([{ "type": "divider" }]))
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("unknown"));
    }

    #[tokio::test]
    async fn a_card_transport_error_is_transient_and_retryable() {
        let adapter = SlackAdapter::new(Arc::new(DownTransport) as SharedTransport, "xoxb-test");
        let result = adapter
            .send_card("C123", &json!([{ "type": "divider" }]))
            .await;

        assert!(
            !result.success,
            "a request that never landed is no delivery"
        );
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(result.message_id.is_none());
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("connection reset"),
            "{:?}",
            result.error
        );
    }
}

#[cfg(test)]
mod webhook_tests {
    use super::*;
    use crate::transport::{HttpResponse, Transport, TransportError};
    use async_trait::async_trait;
    use std::sync::Arc;

    struct NoTransport;

    #[async_trait]
    impl Transport for NoTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request("unused".into()))
        }
    }

    fn adapter() -> SlackAdapter {
        SlackAdapter::new(Arc::new(NoTransport) as SharedTransport, "xoxb-test")
            .with_signing_secret("secret")
    }

    #[test]
    fn hmac_matches_the_rfc4231_vector() {
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn signatures_verify_and_tampering_fails() {
        let adapter = adapter();
        let body = br#"{"type":"event_callback"}"#;
        // The freshness window rejects stale timestamps, so sign with the current time.
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let signature = format!(
            "v0={}",
            hmac_sha256_hex(
                b"secret",
                format!("v0:{timestamp}:{{\"type\":\"event_callback\"}}").as_bytes()
            )
        );
        assert!(adapter.verify_webhook(body, &timestamp, &signature));
        assert!(!adapter.verify_webhook(
            br#"{"type":"event_callback","x":1}"#,
            &timestamp,
            &signature
        ));
        assert!(!adapter.verify_webhook(body, "1700000001", &signature));

        let unsigned = SlackAdapter::new(Arc::new(NoTransport) as SharedTransport, "x");
        assert!(!unsigned.verify_webhook(body, &timestamp, &signature));
    }

    #[test]
    fn the_url_verification_challenge_is_answered() {
        let adapter = adapter();
        assert_eq!(
            adapter.webhook_challenge(r#"{"type":"url_verification","challenge":"abc"}"#),
            Some("abc".to_string())
        );
        assert_eq!(
            adapter.webhook_challenge(r#"{"type":"event_callback"}"#),
            None
        );
        assert_eq!(adapter.webhook_challenge("not json"), None);
    }

    #[test]
    fn events_become_messages_and_bots_preserve_is_bot() {
        let adapter = adapter();
        let body = json!({
            "type": "event_callback",
            "event": {
                "type": "message",
                "channel": "C123",
                "user": "U1",
                "text": "hello slack",
                "ts": "1700000000.0001",
                "thread_ts": "1699999999.0001"
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "hello slack");
        assert_eq!(events[0].source.chat_type, "group");
        assert_eq!(events[0].source.chat_id, "C123");
        assert_eq!(events[0].user_id.as_deref(), Some("U1"));
        assert!(!events[0].source.is_bot);
        assert_eq!(
            events[0].message_id.as_deref(),
            Some("1700000000.0001"),
            "message id is the message ts"
        );
        assert_eq!(
            events[0].reply_to_message_id.as_deref(),
            Some("1699999999.0001")
        );

        let dm = json!({"type":"event_callback","event":{"type":"message","channel":"D1","user":"U2","text":"dm","ts":"1"}}).to_string();
        assert_eq!(
            adapter.parse_webhook(&dm).unwrap()[0].source.chat_type,
            "dm"
        );

        let bot = json!({"type":"event_callback","event":{"type":"message","channel":"C1","user":"U3","text":"beep","ts":"2","bot_id":"B1"}}).to_string();
        let bot_events = adapter.parse_webhook(&bot).unwrap();
        assert_eq!(bot_events.len(), 1, "bot posts are left to central auth");
        assert!(bot_events[0].source.is_bot);
        assert_eq!(bot_events[0].message_id.as_deref(), Some("2"));

        let bot_profile = json!({"type":"event_callback","event":{"type":"message","channel":"C1","user":"U4","text":"profile bot","ts":"3","bot_profile":{"name":"helper"}}}).to_string();
        assert!(
            adapter.parse_webhook(&bot_profile).unwrap()[0]
                .source
                .is_bot
        );
        let bot_message = json!({"type":"event_callback","event":{"type":"message","subtype":"bot_message","channel":"C1","text":"subtype bot","ts":"4","bot_id":"B2"}}).to_string();
        let events = adapter.parse_webhook(&bot_message).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].source.is_bot);
        let profile_flag = json!({"type":"event_callback","event":{"type":"message","channel":"C1","user":"U5","text":"flag","ts":"5","user_profile":{"is_bot":true}}}).to_string();
        assert!(
            adapter.parse_webhook(&profile_flag).unwrap()[0]
                .source
                .is_bot
        );
        let app_post = json!({"type":"event_callback","event":{"type":"message","channel":"C1","user":"U6","text":"app","ts":"6","app_id":"A1"}}).to_string();
        assert!(adapter.parse_webhook(&app_post).unwrap()[0].source.is_bot);
        let human_app = json!({"type":"event_callback","event":{"type":"message","channel":"C1","user":"U7","text":"human","ts":"7","app_id":"A1","client_msg_id":"c1"}}).to_string();
        assert!(!adapter.parse_webhook(&human_app).unwrap()[0].source.is_bot);

        let edit = json!({"type":"event_callback","event":{"type":"message","subtype":"message_changed","channel":"C1","text":"x"}}).to_string();
        assert!(adapter.parse_webhook(&edit).unwrap().is_empty());
        let blank = json!({"type":"event_callback","event":{"type":"message","channel":"C1","user":"U","text":"  "}}).to_string();
        assert!(adapter.parse_webhook(&blank).unwrap().is_empty());
        assert!(
            adapter
                .parse_webhook(r#"{"type":"app_rate_limited"}"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn app_mention_and_conversational_subtypes_are_parsed() {
        let adapter = adapter();
        let mention = json!({
            "type": "event_callback",
            "event": {
                "type": "app_mention",
                "channel": "C1",
                "user": "U1",
                "text": "<@UBOT> hello",
                "ts": "100.1"
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&mention).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "<@UBOT> hello");
        assert_eq!(events[0].message_id.as_deref(), Some("100.1"));
        assert_eq!(events[0].source.message_id.as_deref(), Some("100.1"));

        for subtype in [
            "file_share",
            "thread_broadcast",
            "me_message",
            "document_mention",
        ] {
            let body = json!({
                "type": "event_callback",
                "event": {
                    "type": "message",
                    "subtype": subtype,
                    "channel": "C1",
                    "user": "U1",
                    "text": "hello",
                    "ts": "101.1"
                }
            })
            .to_string();
            let events = adapter.parse_webhook(&body).unwrap();
            assert_eq!(events.len(), 1, "subtype {subtype} must be accepted");
            assert_eq!(events[0].text, "hello");
        }
        for subtype in ["channel_join", "channel_leave", "topic_change"] {
            let body = json!({
                "type": "event_callback",
                "event": {
                    "type": "message",
                    "subtype": subtype,
                    "channel": "C1",
                    "user": "U1",
                    "text": "ignored",
                    "ts": "102.1"
                }
            })
            .to_string();
            assert!(
                adapter.parse_webhook(&body).unwrap().is_empty(),
                "subtype {subtype} must be dropped"
            );
        }
    }

    #[test]
    fn message_changed_unwraps_nested_message_and_keeps_stable_id() {
        let adapter = adapter();
        let body = json!({
            "type": "event_callback",
            "event_id": "Ev1",
            "event_ts": "200.9",
            "event": {
                "type": "message",
                "subtype": "message_changed",
                "channel": "C9",
                "ts": "200.9",
                "message": {
                    "type": "message",
                    "user": "U9",
                    "text": "edited text",
                    "ts": "150.5",
                    "thread_ts": "140.1",
                    "edited": { "ts": "200.8" }
                }
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "edited text");
        assert_eq!(events[0].source.chat_id, "C9");
        assert_eq!(events[0].source.chat_type, "group");
        assert_eq!(events[0].user_id.as_deref(), Some("U9"));
        assert_eq!(
            events[0].message_id.as_deref(),
            Some("150.5"),
            "edits keep the nested message's stable ts"
        );
        assert_eq!(events[0].reply_to_message_id.as_deref(), Some("140.1"));
        assert_eq!(events[0].edit_revision.as_deref(), Some("200.8"));
        let raw = events[0].raw_message.as_ref().expect("normalized event");
        assert_eq!(raw["text"], "edited text");
        assert_eq!(raw["channel"], "C9");
    }

    #[test]
    fn empty_text_falls_back_to_blocks_attachments_and_files() {
        let adapter = adapter();
        let blocks = json!({
            "type": "event_callback",
            "event": {
                "type": "message",
                "channel": "C1",
                "user": "U1",
                "ts": "300.1",
                "text": "",
                "blocks": [
                    {"type": "rich_text", "elements": [
                        {"type": "rich_text_section", "elements": [
                            {"type": "text", "text": "block-only text"},
                            {"type": "user", "user_id": "U2"}
                        ]}
                    ]}
                ]
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&blocks).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].text.contains("block-only text"));
        assert!(events[0].text.contains("<@U2>"));

        let section_blocks = json!({
            "type": "event_callback",
            "event": {
                "type": "message",
                "channel": "C1",
                "user": "U1",
                "ts": "300.2",
                "blocks": [
                    {"type": "header", "text": {"type": "plain_text", "text": "Header title"}},
                    {"type": "section", "text": {"type": "mrkdwn", "text": "Section body"}}
                ]
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&section_blocks).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].text.contains("Header title"));
        assert!(events[0].text.contains("Section body"));

        let attachment = json!({
            "type": "event_callback",
            "event": {
                "type": "message",
                "channel": "C1",
                "user": "U1",
                "ts": "301.1",
                "attachments": [
                    {"title": "Deploy status", "text": "all green", "fallback": "ignored"},
                    {"fallback": "fallback only"}
                ]
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&attachment).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].text.contains("Deploy status"));
        assert!(events[0].text.contains("all green"));
        assert!(events[0].text.contains("fallback only"));

        let file_share = json!({
            "type": "event_callback",
            "event": {
                "type": "message",
                "subtype": "file_share",
                "channel": "C1",
                "user": "U1",
                "ts": "302.1",
                "files": [{"name": "report.pdf", "title": "Quarterly report", "pretty_type": "PDF"}]
            }
        })
        .to_string();
        let events = adapter.parse_webhook(&file_share).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].text.contains("Quarterly report"));
        assert!(events[0].text.contains("PDF"));
    }
}
