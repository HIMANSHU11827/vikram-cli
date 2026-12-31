//! DingTalk OpenAPI calls used by the Stream-Mode adapter.
//!
//! This is the HTTP-only half of the Hermes DingTalk reference (`adapter.py`) that runs over
//! DingTalk's OpenAPI origin (`https://api.dingtalk.com`, overridable through
//! `DINGTALK_OPENAPI_ENDPOINT`, `utils.py:8-10`):
//!
//! - App access token: `POST /v1.0/oauth2/accessToken` with `{"appKey", "appSecret"}` and a
//!   5-minute safety margin before `expireIn` (`stream.py:201-230`).
//! - AI Card create / deliver / streaming update (`adapter.py:595-660`,
//!   `card_replier.py:97-128`, `alibabacloud_dingtalk.card_1_0`):
//!   `POST /v1.0/card/instances`, `POST /v1.0/card/instances/deliver`, and
//!   `PUT /v1.0/card/streaming`.
//! - Text emotions (`adapter.py:672-685`, `alibabacloud_dingtalk.robot_1_0`):
//!   `POST /v1.0/robot/emotion/reply` and `POST /v1.0/robot/emotion/recall`.
//! - Message file download URL (`adapter.py:690-718`):
//!   `POST /v1.0/robot/messageFiles/download`.
//!
//! Every authenticated call carries `x-acs-dingtalk-access-token` (`card_replier.py:47-55`),
//! JSON bodies, a bounded request deadline, and a classified failure. Secrets, bearer tokens and
//! `access_token=` query values are redacted from every error string.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Credential;
use crate::event::MessageEvent;
use crate::platform::SendResult;
use crate::transport::{HttpMethod, HttpRequest, SharedTransport};

/// Default OpenAPI origin (`utils.py:8-10`).
pub const OPENAPI_BASE: &str = "https://api.dingtalk.com";

/// `POST /v1.0/oauth2/accessToken` (`stream.py:217`).
pub const OPENAPI_TOKEN_PATH: &str = "/v1.0/oauth2/accessToken";
/// `POST /v1.0/card/instances` (`card_1_0/client.py`, `CreateCard`).
pub const CARD_CREATE_PATH: &str = "/v1.0/card/instances";
/// `POST /v1.0/card/instances/deliver` (`card_1_0/client.py`, `DeliverCard`).
pub const CARD_DELIVER_PATH: &str = "/v1.0/card/instances/deliver";
/// `PUT /v1.0/card/streaming` (`card_1_0/client.py`, `StreamingUpdate`).
pub const CARD_STREAMING_PATH: &str = "/v1.0/card/streaming";
/// `POST /v1.0/robot/emotion/reply` (`robot_1_0/client.py`, `RobotReplyEmotion`).
pub const EMOTION_REPLY_PATH: &str = "/v1.0/robot/emotion/reply";
/// `POST /v1.0/robot/emotion/recall` (`robot_1_0/client.py`, `RobotRecallEmotion`).
pub const EMOTION_RECALL_PATH: &str = "/v1.0/robot/emotion/recall";
/// `POST /v1.0/robot/messageFiles/download` (`robot_1_0/client.py`).
pub const MESSAGE_FILE_DOWNLOAD_PATH: &str = "/v1.0/robot/messageFiles/download";

/// Card callback topic (`card_callback.py:5`, `handlers.py:14`).
pub const CARD_CALLBACK_TOPIC: &str = "/v1.0/card/instances/callback";

/// `stream.py:229`: the token cache keeps five minutes in reserve.
pub const TOKEN_SAFETY_MARGIN_SECS: i64 = 300;

/// `adapter.py:64`: cards and webhook markdown are capped at 20000 characters.
pub const MAX_CARD_CONTENT_CHARS: usize = 20_000;

/// Per-request OpenAPI deadline. The reference's webhook send uses 15 s (`adapter.py:536`);
/// keeping OpenAPI calls on the same bounded deadline prevents a stalled token/card request from
/// pinning the gateway turn.
pub const OPENAPI_REQUEST_TIMEOUT_SECS: u64 = 15;

/// Default emotional-state labels (`_i18n.py:19-20`).
pub const EMOTION_THINKING: &str = "🤔Thinking";
/// See [`EMOTION_THINKING`].
pub const EMOTION_DONE: &str = "🥳Done";

/// `_EMOTION_ID` / `_EMOTION_BG` (`adapter.py:135-136`).
pub const EMOTION_ID: &str = "2659900";
/// See [`EMOTION_ID`].
pub const EMOTION_BG: &str = "im_bg_1";
/// `emotionType=2` for a text emotion (`adapter.py:681`).
pub const EMOTION_TYPE_TEXT: i64 = 2;

/// One cached app access token plus the instant it stops being usable.
#[derive(Debug, Clone)]
struct CachedAccessToken {
    value: String,
    expires_at: Instant,
}

/// Read `DINGTALK_OPENAPI_ENDPOINT`; an empty value falls back to [`OPENAPI_BASE`]
/// (`utils.py:8-10`).
pub fn openapi_base_from_env() -> String {
    match std::env::var("DINGTALK_OPENAPI_ENDPOINT") {
        Ok(value) if !value.trim().is_empty() => value.trim().trim_end_matches('/').to_string(),
        _ => OPENAPI_BASE.to_string(),
    }
}

/// A typed failure from one OpenAPI call.
///
/// The variants carry a redacted, bounded message, and [`Self::error_kind`] maps to the gateway's
/// [`crate::platform::SEND_ERROR_KINDS`] taxonomy so callers never substring-match provider text.
#[derive(Debug, Clone, PartialEq)]
pub enum DingTalkOpenApiError {
    /// The call was refused locally before any request was sent (`bad_format`).
    InvalidRequest(String),
    /// The transport failed before an HTTP response arrived (`transient`, retryable).
    Transport(String),
    /// The request exceeded the configured deadline (`transient`, retryable).
    Timeout(Duration),
    /// A 2xx response could not be parsed or was missing required data (`unknown`).
    UnexpectedResponse(String),
    /// The OpenAPI answered an error status or an explicit `success: false` envelope.
    Api {
        status: u16,
        code: Option<String>,
        message: String,
        retry_after: Option<f64>,
    },
}

impl DingTalkOpenApiError {
    /// The `SendResult::error_kind` for this failure.
    pub fn error_kind(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "bad_format",
            Self::Transport(_) | Self::Timeout(_) => "transient",
            Self::UnexpectedResponse(_) => "unknown",
            Self::Api { status, code, .. } => {
                if token_invalid(*status, code.as_deref()) {
                    "forbidden"
                } else if *status == 429 || code.as_deref().is_some_and(is_rate_limit_code) {
                    "rate_limited"
                } else if *status == 404 || code.as_deref().is_some_and(is_not_found_code) {
                    "not_found"
                } else {
                    match *status {
                        400..=499 => {
                            if matches!(status, 401 | 403) {
                                "forbidden"
                            } else {
                                "bad_format"
                            }
                        }
                        500..=599 => "transient",
                        _ => "unknown",
                    }
                }
            }
        }
    }

    /// Whether retrying the call can succeed.
    pub fn retryable(&self) -> bool {
        matches!(self.error_kind(), "rate_limited" | "transient")
    }

    /// Server-requested retry delay, when one came back.
    pub fn retry_after(&self) -> Option<f64> {
        match self {
            Self::Api { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Scrub one extra credential (the active access token) from every text field.
    fn scrub(mut self, secret: &str) -> Self {
        let secret = secret.trim();
        if secret.is_empty() {
            return self;
        }
        let scrub = |text: String| text.replace(secret, "***");
        match &mut self {
            Self::InvalidRequest(message)
            | Self::Transport(message)
            | Self::UnexpectedResponse(message) => *message = scrub(message.clone()),
            Self::Timeout(_) => {}
            Self::Api { code, message, .. } => {
                if let Some(code) = code {
                    *code = scrub(code.clone());
                }
                *message = scrub(message.clone());
            }
        }
        self
    }

    /// Convert to the shared send-result contract.
    pub fn into_send_result(self) -> SendResult {
        let kind = self.error_kind();
        let retryable = self.retryable();
        let retry_after = self.retry_after();
        let mut result = SendResult::failed(self.to_string(), Some(kind));
        if retryable {
            result = result.retryable(retry_after);
        }
        result
    }
}

impl std::fmt::Display for DingTalkOpenApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(f, "{message}"),
            Self::Transport(message) => write!(f, "dingtalk openapi transport error: {message}"),
            Self::Timeout(timeout) => write!(
                f,
                "dingtalk openapi request timed out after {}s",
                timeout.as_secs()
            ),
            Self::UnexpectedResponse(message) => {
                write!(f, "dingtalk openapi response was not usable: {message}")
            }
            Self::Api { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DingTalkOpenApiError {}

fn is_rate_limit_code(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    lower.contains("throttl")
        || lower.contains("frequen")
        || lower.contains("ratelimit")
        || lower.contains("rate_limit")
        || lower.contains("qps")
        || lower.contains("limit")
}

fn is_not_found_code(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    lower.contains("notfound") || lower.contains("not_found") || lower.contains("notexist")
}

/// Authentication/token failures reset the cached token (`stream.py:197`). Keep the match narrow
/// so ordinary permission 403s do not cause a pointless token refresh.
fn token_invalid(status: u16, code: Option<&str>) -> bool {
    if status == 401 {
        return true;
    }
    let Some(code) = code else {
        return false;
    };
    let lower = code.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("authentication")
        || lower.contains("invalidappkey")
        || lower.contains("invalidappsecret")
        || lower.contains("unauthorized")
}

/// An OpenAPI client over the shared [`Transport`](crate::transport::Transport).
///
/// Holds the app credential and a single token cache; no mutex is held across an `await`.
pub struct DingTalkOpenApi {
    transport: SharedTransport,
    credential: Credential,
    api_base: String,
    robot_code: String,
    timeout: Duration,
    token: Arc<Mutex<Option<CachedAccessToken>>>,
}

impl DingTalkOpenApi {
    /// A client for `credential` over `transport`, using `DINGTALK_OPENAPI_ENDPOINT` (or
    /// [`OPENAPI_BASE`]) and `robot_code = client_id` (`adapter.py:232`).
    pub fn new(transport: SharedTransport, credential: Credential) -> Self {
        let robot_code = credential.client_id.trim().to_string();
        Self {
            transport,
            credential,
            api_base: openapi_base_from_env(),
            robot_code,
            timeout: Duration::from_secs(OPENAPI_REQUEST_TIMEOUT_SECS),
            token: Arc::new(Mutex::new(None)),
        }
    }

    /// Point the client at a mirror or test double; a trailing `/` is dropped.
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        let base = base.into();
        let base = base.trim().trim_end_matches('/');
        if !base.is_empty() {
            self.api_base = base.to_string();
        }
        self
    }

    /// Set the robot code used by card delivery and emotions. An empty value falls back to the
    /// app's `client_id`, matching `extra.get("robot_code") or self._client_id` (`adapter.py:232`).
    pub fn with_robot_code(mut self, robot_code: impl Into<String>) -> Self {
        let robot_code = robot_code.into();
        let trimmed = robot_code.trim();
        if !trimmed.is_empty() {
            self.robot_code = trimmed.to_string();
        }
        self
    }

    /// Override the per-request deadline (tests or a host with a tighter timeout).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.timeout = timeout;
        }
        self
    }

    /// In-place variant of [`Self::with_api_base`] for builders that only hold `&mut self`.
    pub fn set_api_base(&mut self, base: impl Into<String>) {
        let base = base.into();
        let base = base.trim().trim_end_matches('/');
        if !base.is_empty() {
            self.api_base = base.to_string();
        }
    }

    /// In-place variant of [`Self::with_robot_code`].
    pub fn set_robot_code(&mut self, robot_code: impl Into<String>) {
        let robot_code = robot_code.into();
        let trimmed = robot_code.trim();
        if !trimmed.is_empty() {
            self.robot_code = trimmed.to_string();
        }
    }

    /// In-place variant of [`Self::with_timeout`].
    pub fn set_timeout(&mut self, timeout: Duration) {
        if !timeout.is_zero() {
            self.timeout = timeout;
        }
    }

    /// The configured OpenAPI origin.
    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    /// The configured robot code.
    pub fn robot_code(&self) -> &str {
        &self.robot_code
    }

    fn token_slot(&self) -> MutexGuard<'_, Option<CachedAccessToken>> {
        self.token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn live_cached_token(&self) -> Option<String> {
        let slot = self.token_slot();
        let cached = slot.as_ref()?;
        (Instant::now() < cached.expires_at).then(|| cached.value.clone())
    }

    /// Drop the cached token; the next call fetches a fresh one (`stream.py:197`).
    pub fn invalidate_access_token(&self) {
        *self.token_slot() = None;
    }

    /// Aliases the reference SDK name (`stream.py:197`).
    pub fn reset_access_token(&self) {
        self.invalidate_access_token();
    }

    /// The cached token when it has not crossed its safety margin (read-only helper).
    pub fn cached_access_token(&self) -> Option<String> {
        self.live_cached_token()
    }

    /// The current access token, fetching and caching one when needed (`stream.py:201-230`).
    pub async fn access_token(&self) -> Result<String, DingTalkOpenApiError> {
        if let Some(token) = self.live_cached_token() {
            return Ok(token);
        }
        self.fetch_access_token().await
    }

    /// `POST /v1.0/oauth2/accessToken` (`stream.py:217-230`).
    pub async fn fetch_access_token(&self) -> Result<String, DingTalkOpenApiError> {
        if self.credential.client_id.trim().is_empty()
            || self.credential.client_secret.trim().is_empty()
        {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk openapi needs both client_id and client_secret".to_string(),
            ));
        }
        let url = format!("{}{}", self.api_base, OPENAPI_TOKEN_PATH);
        let payload = json!({
            "appKey": self.credential.client_id,
            "appSecret": self.credential.client_secret,
        });
        let request = HttpRequest::json(url, &payload).header("Accept", "application/json");
        let response = self.execute(request).await?;
        let parsed = parse_body(&response.body);
        if fails(&response, &parsed) {
            return Err(self.api_error(
                "access token",
                response.status,
                response.retry_after,
                &parsed,
            ));
        }
        let parsed = parsed.ok_or_else(|| {
            DingTalkOpenApiError::UnexpectedResponse(
                "dingtalk access token response was not json".to_string(),
            )
        })?;
        let token = parsed
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                DingTalkOpenApiError::UnexpectedResponse(
                    "dingtalk access token response carried no accessToken".to_string(),
                )
            })?
            .to_string();
        let expire_in = parsed
            .get("expireIn")
            .and_then(value_to_i64)
            .ok_or_else(|| {
                DingTalkOpenApiError::UnexpectedResponse(
                    "dingtalk access token response carried no expireIn".to_string(),
                )
            })?;
        // `expireTime = now + expireIn - 300` (`stream.py:229`). A non-positive remaining TTL is
        // simply not cached, so the next call fetches again.
        let ttl_secs = expire_in.saturating_sub(TOKEN_SAFETY_MARGIN_SECS);
        if ttl_secs > 0
            && let Some(expires_at) =
                Instant::now().checked_add(Duration::from_secs(ttl_secs as u64))
        {
            *self.token_slot() = Some(CachedAccessToken {
                value: token.clone(),
                expires_at,
            });
        }
        Ok(token)
    }

    async fn execute(
        &self,
        request: HttpRequest,
    ) -> Result<crate::transport::HttpResponse, DingTalkOpenApiError> {
        match tokio::time::timeout(self.timeout, self.transport.execute(request)).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(err)) => Err(DingTalkOpenApiError::Transport(
                self.redact(&err.to_string()),
            )),
            Err(_) => Err(DingTalkOpenApiError::Timeout(self.timeout)),
        }
    }

    fn redact(&self, text: &str) -> String {
        redact_sensitive(text, &self.credential.client_secret)
    }

    fn api_error(
        &self,
        operation: &str,
        status: u16,
        retry_after: Option<f64>,
        parsed: &Option<Value>,
    ) -> DingTalkOpenApiError {
        let body = parsed.as_ref();
        let code = body
            .and_then(|value| {
                value
                    .get("code")
                    .or_else(|| value.get("errorCode"))
                    .and_then(value_to_string)
            })
            .filter(|code| !code.is_empty());
        let raw_message = body
            .and_then(|value| {
                ["message", "errmsg", "errorMsg", "error"]
                    .iter()
                    .find_map(|key| value.get(*key).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("HTTP {status}"));
        let raw_message = truncate_chars(&raw_message, 200);
        let message = match code.as_deref() {
            Some(code) => format!(
                "dingtalk {operation} error {} (HTTP {status}): {raw_message}",
                self.redact(code)
            ),
            None => format!(
                "dingtalk {operation} HTTP {status}: {}",
                self.redact(&raw_message)
            ),
        };
        DingTalkOpenApiError::Api {
            status,
            code: code.map(|code| self.redact(&code)),
            message: self.redact(&message),
            retry_after,
        }
    }

    async fn authorized_json(
        &self,
        operation: &str,
        method: HttpMethod,
        path: &str,
        body: &Value,
    ) -> Result<Option<Value>, DingTalkOpenApiError> {
        let token = self.access_token().await?;
        self.authorized_json_with_token(operation, &token, method, path, body)
            .await
    }

    async fn authorized_json_with_token(
        &self,
        operation: &str,
        token: &str,
        method: HttpMethod,
        path: &str,
        body: &Value,
    ) -> Result<Option<Value>, DingTalkOpenApiError> {
        let url = format!("{}{}", self.api_base, path);
        let mut request = match method {
            HttpMethod::Post => HttpRequest::json(url, body),
            HttpMethod::Put => HttpRequest::put_json(url, body),
            HttpMethod::Patch => HttpRequest::patch_json(url, body),
            HttpMethod::Get => HttpRequest::get(url),
            HttpMethod::Delete => HttpRequest::delete(url),
        };
        // `card_replier.get_request_header` (`card_replier.py:47-55`).
        request = request
            .header("Accept", "*/*")
            .header("x-acs-dingtalk-access-token", token);
        let response = self.execute(request).await?;
        let parsed = parse_body(&response.body);
        if fails(&response, &parsed) {
            let Some(parsed_ref) = parsed.as_ref() else {
                return Err(self
                    .api_error(operation, response.status, response.retry_after, &parsed)
                    .scrub(token));
            };
            if token_invalid(response.status, error_code(parsed_ref).as_deref()) {
                self.invalidate_access_token();
            }
            return Err(self
                .api_error(operation, response.status, response.retry_after, &parsed)
                .scrub(token));
        }
        if parsed.is_none() && !response.body.trim().is_empty() {
            return Err(DingTalkOpenApiError::UnexpectedResponse(format!(
                "dingtalk {operation} response was not json: {}",
                self.redact(&truncate_chars(&response.body, 200))
            )));
        }
        Ok(parsed)
    }

    /// Create one AI Card instance (`adapter.py:595-609`, `CreateCard`).
    pub async fn create_card(
        &self,
        card_template_id: &str,
        out_track_id: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        let token = self.access_token().await?;
        self.create_card_with_token(&token, card_template_id, out_track_id)
            .await
    }

    async fn create_card_with_token(
        &self,
        token: &str,
        card_template_id: &str,
        out_track_id: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        let template = card_template_id.trim();
        let track = out_track_id.trim();
        if template.is_empty() || track.is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk AI Card needs a card template id and out track id".to_string(),
            ));
        }
        // Exact `_create_and_stream_card` request (`adapter.py:604-609`).
        let body = json!({
            "cardTemplateId": template,
            "outTrackId": track,
            "cardData": { "cardParamMap": { "content": "" } },
            "callbackType": "STREAM",
            "imGroupOpenSpaceModel": { "supportForward": true },
            "imRobotOpenSpaceModel": { "supportForward": true },
        });
        self.authorized_json_with_token(
            "create card",
            token,
            HttpMethod::Post,
            CARD_CREATE_PATH,
            &body,
        )
        .await?;
        Ok(())
    }

    /// Deliver an AI Card to a chat (`adapter.py:610-619`, `DeliverCard`).
    ///
    /// A group callback uses `dtv1.card//IM_GROUP.{conversation_id}` with `robotCode`; a DM uses
    /// `dtv1.card//IM_ROBOT.{sender_staff_id}` with `spaceType: "IM_ROBOT"` and is refused when no
    /// `sender_staff_id` is available (`adapter.py:615-626`).
    pub async fn deliver_card(
        &self,
        out_track_id: &str,
        conversation_id: &str,
        conversation_type: &str,
        sender_staff_id: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        let token = self.access_token().await?;
        self.deliver_card_with_token(
            &token,
            out_track_id,
            conversation_id,
            conversation_type,
            sender_staff_id,
        )
        .await
    }

    async fn deliver_card_with_token(
        &self,
        token: &str,
        out_track_id: &str,
        conversation_id: &str,
        conversation_type: &str,
        sender_staff_id: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        let track = out_track_id.trim();
        if track.is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk card delivery needs an out track id".to_string(),
            ));
        }
        let mut body = json!({
            "outTrackId": track,
            "userIdType": 1,
        });
        if conversation_type == "2" {
            let conversation = conversation_id.trim();
            if conversation.is_empty() {
                return Err(DingTalkOpenApiError::InvalidRequest(
                    "dingtalk group AI Card delivery needs a conversation id".to_string(),
                ));
            }
            if self.robot_code.trim().is_empty() {
                return Err(DingTalkOpenApiError::InvalidRequest(
                    "dingtalk group AI Card delivery needs a robot code".to_string(),
                ));
            }
            body["openSpaceId"] = json!(format!("dtv1.card//IM_GROUP.{conversation}"));
            body["imGroupOpenDeliverModel"] = json!({ "robotCode": self.robot_code });
        } else {
            let staff = sender_staff_id.trim();
            if staff.is_empty() {
                return Err(DingTalkOpenApiError::InvalidRequest(
                    "AI Card skipped: missing sender_staff_id for DM".to_string(),
                ));
            }
            body["openSpaceId"] = json!(format!("dtv1.card//IM_ROBOT.{staff}"));
            body["imRobotOpenDeliverModel"] = json!({ "spaceType": "IM_ROBOT" });
        }
        self.authorized_json_with_token(
            "deliver card",
            token,
            HttpMethod::Post,
            CARD_DELIVER_PATH,
            &body,
        )
        .await?;
        Ok(())
    }

    /// Stream or finalize card content (`adapter.py:654-660`, `StreamingUpdate`).
    ///
    /// A fresh UUID is generated for every update, `content` is capped at
    /// [`MAX_CARD_CONTENT_CHARS`] characters, and `key` is always `"content"`.
    pub async fn streaming_update(
        &self,
        out_track_id: &str,
        content: &str,
        finalize: bool,
    ) -> Result<(), DingTalkOpenApiError> {
        let token = self.access_token().await?;
        self.streaming_update_with_token(&token, out_track_id, content, finalize)
            .await
    }

    async fn streaming_update_with_token(
        &self,
        token: &str,
        out_track_id: &str,
        content: &str,
        finalize: bool,
    ) -> Result<(), DingTalkOpenApiError> {
        let track = out_track_id.trim();
        if track.is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk card streaming update needs an out track id".to_string(),
            ));
        }
        let body = json!({
            "outTrackId": track,
            "guid": new_uuid_v4(),
            "key": "content",
            "content": truncate_chars(content, MAX_CARD_CONTENT_CHARS),
            "isFull": true,
            "isFinalize": finalize,
            "isError": false,
        });
        self.authorized_json_with_token(
            "card streaming update",
            token,
            HttpMethod::Put,
            CARD_STREAMING_PATH,
            &body,
        )
        .await?;
        Ok(())
    }

    /// Create, deliver and stream one AI Card while reusing a single access token
    /// (`adapter.py:595-660`).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_and_stream_card(
        &self,
        card_template_id: &str,
        out_track_id: &str,
        conversation_id: &str,
        conversation_type: &str,
        sender_staff_id: &str,
        content: &str,
        finalize: bool,
    ) -> Result<(), DingTalkOpenApiError> {
        let token = self.access_token().await?;
        self.create_card_with_token(&token, card_template_id, out_track_id)
            .await?;
        self.deliver_card_with_token(
            &token,
            out_track_id,
            conversation_id,
            conversation_type,
            sender_staff_id,
        )
        .await?;
        self.streaming_update_with_token(&token, out_track_id, content, finalize)
            .await
    }

    /// Add or recall a text emotion (`adapter.py:672-685`, `RobotReplyEmotion` /
    /// `RobotRecallEmotion`).
    pub async fn send_emotion(
        &self,
        open_msg_id: &str,
        open_conversation_id: &str,
        emotion_name: &str,
        recall: bool,
    ) -> Result<(), DingTalkOpenApiError> {
        if open_msg_id.trim().is_empty() || open_conversation_id.trim().is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk emotion needs open_msg_id and open_conversation_id".to_string(),
            ));
        }
        if self.robot_code.trim().is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk emotion needs a robot code".to_string(),
            ));
        }
        let emoji = emotion_name.trim();
        if emoji.is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk emotion needs an emotion name".to_string(),
            ));
        }
        let token = self.access_token().await?;
        // Exact `_send_emotion` body (`adapter.py:679-684`).
        let body = json!({
            "robotCode": self.robot_code,
            "openMsgId": open_msg_id.trim(),
            "openConversationId": open_conversation_id.trim(),
            "emotionType": EMOTION_TYPE_TEXT,
            "emotionName": emoji,
            "textEmotion": {
                "emotionId": EMOTION_ID,
                "emotionName": emoji,
                "text": emoji,
                "backgroundId": EMOTION_BG,
            },
        });
        let (path, operation) = if recall {
            (EMOTION_RECALL_PATH, "emotion recall")
        } else {
            (EMOTION_REPLY_PATH, "emotion reply")
        };
        self.authorized_json_with_token(operation, token.as_str(), HttpMethod::Post, path, &body)
            .await?;
        Ok(())
    }

    /// Convenience wrapper for a reply emotion (`recall = false`).
    pub async fn reply_emotion(
        &self,
        open_msg_id: &str,
        open_conversation_id: &str,
        emotion_name: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        self.send_emotion(open_msg_id, open_conversation_id, emotion_name, false)
            .await
    }

    /// Convenience wrapper for a recall emotion (`recall = true`).
    pub async fn recall_emotion(
        &self,
        open_msg_id: &str,
        open_conversation_id: &str,
        emotion_name: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        self.send_emotion(open_msg_id, open_conversation_id, emotion_name, true)
            .await
    }

    /// `POST /v1.0/robot/emotion/reply` for the `PlatformAdapter::add_reaction` contract.
    pub async fn add_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        self.send_emotion(message_id, conversation_id, emoji, false)
            .await
    }

    /// `POST /v1.0/robot/emotion/recall` for the `PlatformAdapter::remove_reaction` contract.
    pub async fn remove_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        self.send_emotion(message_id, conversation_id, emoji, true)
            .await
    }

    /// Resolve a message's `downloadCode` to a URL (`adapter.py:690-718`).
    pub async fn message_file_download_url(
        &self,
        download_code: &str,
        robot_code: Option<&str>,
    ) -> Result<String, DingTalkOpenApiError> {
        let code = download_code.trim();
        if code.is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk file download needs a download code".to_string(),
            ));
        }
        let robot = robot_code
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .unwrap_or(self.robot_code.as_str());
        let body = json!({ "downloadCode": code, "robotCode": robot });
        let parsed = self
            .authorized_json(
                "message file download",
                HttpMethod::Post,
                MESSAGE_FILE_DOWNLOAD_PATH,
                &body,
            )
            .await?
            .unwrap_or(Value::Null);
        parsed
            .get("downloadUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                DingTalkOpenApiError::UnexpectedResponse(
                    "dingtalk message file download response carried no downloadUrl".to_string(),
                )
            })
    }
}

fn parse_body(body: &str) -> Option<Value> {
    if body.trim().is_empty() {
        return None;
    }
    serde_json::from_str(body).ok()
}

/// Whether the response is an error. A 2xx with an explicit `success: false`, `result: false`, or
/// an error `code` (without `success: true`) is treated as a failure, so a mirror cannot turn an
/// API-level rejection into a delivered message.
fn fails(response: &crate::transport::HttpResponse, parsed: &Option<Value>) -> bool {
    if !response.ok() {
        return true;
    }
    let Some(parsed) = parsed else {
        return !response.body.trim().is_empty();
    };
    let success = parsed.get("success").and_then(Value::as_bool);
    let result_false = parsed.get("result").and_then(Value::as_bool) == Some(false);
    let has_code = parsed
        .get("code")
        .or_else(|| parsed.get("errorCode"))
        .and_then(value_to_string)
        .is_some_and(|code| !code.is_empty());
    success == Some(false) || result_false || (success != Some(true) && has_code)
}

fn error_code(parsed: &Value) -> Option<String> {
    parsed
        .get("code")
        .or_else(|| parsed.get("errorCode"))
        .and_then(value_to_string)
        .filter(|code| !code.is_empty())
}

fn value_to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|value| value as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect()
    }
}

/// `_redact_access_token` (`adapter.py:898-903`) plus an exact-secret scrub.
pub fn redact_sensitive(text: &str, secret: &str) -> String {
    static ACCESS_TOKEN_RE: OnceLock<regex::Regex> = OnceLock::new();
    static JSON_TOKEN_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = ACCESS_TOKEN_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(access_token)\s*=\s*[^&#\s,;]+").expect("valid token regex")
    });
    let mut out = re.replace_all(text, "${1}=***").into_owned();
    let json_re = JSON_TOKEN_RE.get_or_init(|| {
        regex::Regex::new(r#"(?i)("accessToken"\s*:\s*")[^"]+"#).expect("valid token regex")
    });
    out = json_re.replace_all(&out, "${1}***").into_owned();
    let secret = secret.trim();
    if !secret.is_empty() {
        out = out.replace(secret, "***");
    }
    out
}

/// A fresh RFC 4122 version-4 UUID (`uuid.uuid4()` in `adapter.py:655`), without adding a crate
/// dependency.
pub fn new_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // getrandom failing is vanishingly rare; mix time and a counter so a guid is still unique.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let mut state = nanos as u64 ^ 0x9e37_79b9_7f4a_7c15;
        for chunk in bytes.chunks_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes()[..chunk.len()]);
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// A fresh card `outTrackId`: `f"hermes_{uuid.uuid4().hex[:12]}"` (`adapter.py:603`).
pub fn new_card_out_track_id() -> String {
    let mut bytes = [0u8; 6];
    if getrandom::fill(&mut bytes).is_err() {
        let uuid = new_uuid_v4();
        return format!(
            "hermes_{}",
            uuid.chars()
                .filter(|ch| ch.is_ascii_hexdigit())
                .take(12)
                .collect::<String>()
        );
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("hermes_{hex}")
}

// ---------------------------------------------------------------------------------------------
// Card callbacks.
// ---------------------------------------------------------------------------------------------

/// One parsed `/v1.0/card/instances/callback` payload (`card_callback.py:8-40`).
///
/// `extension` and `content` arrive as JSON **strings** on the wire (`CardCallbackMessage.from_dict`
/// calls `json.loads` on both), so they are stored parsed here. Missing fields default exactly as
/// the reference dataclass does: `{}` for the two JSON objects and `"actionCallback"` for `type`.
#[derive(Debug, Clone, PartialEq)]
pub struct CardCallback {
    /// Parsed `extension` object (default `{}`).
    pub extension: Value,
    /// `corpId` (default `""`).
    pub corp_id: String,
    /// `type` (reference default `"actionCallback"`).
    pub callback_type: String,
    /// `userId` (default `""`).
    pub user_id: String,
    /// `outTrackId` — the card instance the user acted on (`card_callback.py:34`).
    pub out_track_id: String,
    /// Parsed card action `content` (default `{}`).
    pub content: Value,
}

impl CardCallback {
    /// Parse a callback body (`CardCallbackMessage.from_dict`, `card_callback.py:22-36`).
    pub fn from_dict(body: &Value) -> Result<Self, DingTalkOpenApiError> {
        let Some(object) = body.as_object() else {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "dingtalk card callback body must be a json object".to_string(),
            ));
        };
        let parse_json_string = |field: &str| -> Result<Value, DingTalkOpenApiError> {
            match object.get(field) {
                None => Ok(json!({})),
                Some(Value::String(raw)) => serde_json::from_str(raw).map_err(|err| {
                    DingTalkOpenApiError::InvalidRequest(format!(
                        "dingtalk card callback {field} was not valid json: {err}"
                    ))
                }),
                Some(_) => Err(DingTalkOpenApiError::InvalidRequest(format!(
                    "dingtalk card callback {field} must be a json-encoded string"
                ))),
            }
        };
        let extension = parse_json_string("extension")?;
        let content = parse_json_string("content")?;
        let string_field = |key: &str| {
            object
                .get(key)
                .and_then(value_to_string)
                .unwrap_or_default()
        };
        let callback_type = object
            .get("type")
            .and_then(value_to_string)
            .filter(|kind| !kind.is_empty())
            .unwrap_or_else(|| "actionCallback".to_string());
        Ok(Self {
            extension,
            corp_id: string_field("corpId"),
            callback_type,
            user_id: string_field("userId"),
            out_track_id: string_field("outTrackId"),
            content,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Stateful AI Card / reaction lifecycle (the `DingTalkAdapter` card bookkeeping, adapter.py).
// ---------------------------------------------------------------------------------------------

/// The per-chat inbound message context the reference keeps in `_message_contexts`
/// (`adapter.py:235,494`), reduced to the fields card delivery and emotions read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DingTalkMessageContext {
    /// `msgId` — used as the emotion `openMsgId` and as the reply target id.
    pub message_id: String,
    /// `conversationId` — used as the emotion `openConversationId` and the card group target.
    pub conversation_id: String,
    /// `conversationType` wire value: `"1"` dm, `"2"` group (`adapter.py:597`).
    pub conversation_type: String,
    /// `senderStaffId` — the DM AI Card open-space target (`adapter.py:614`).
    pub sender_staff_id: String,
}

/// Stateful AI Card and emotion manager for one Stream-Mode DingTalk app.
///
/// Mirrors the adapter bookkeeping in `adapter.py:235-240,454-493,595-660`:
///
/// - cards are only enabled when a `card_template_id` is configured (`SUPPORTS_MESSAGE_EDITING`,
///   `adapter.py:217-222`); without one every card call is refused before any token request;
/// - `send_card(..., finalize = false)` creates and delivers a card and tracks it per chat so the
///   next send auto-finalizes it as a sibling (`_close_streaming_siblings`, `adapter.py:454-463`);
/// - `edit_card(..., finalize = true)` untracks the card and fires the Done reaction once per
///   inbound turn (`_fire_done_reaction`, `adapter.py:465-477`), while a non-final edit tracks the
///   card again (`adapter.py:639-643`);
/// - [`Self::finalize_all_open_cards`] is the disconnect close of every lingering card
///   (`adapter.py:390-392`).
pub struct DingTalkCards {
    openapi: DingTalkOpenApi,
    card_template_id: Option<String>,
    auto_reactions: bool,
    streaming_cards: Mutex<HashMap<String, BTreeMap<String, String>>>,
    message_contexts: Mutex<HashMap<String, DingTalkMessageContext>>,
    done_emoji_fired: Mutex<HashSet<String>>,
}

impl DingTalkCards {
    /// A manager over `openapi` with no card template and no automatic reactions.
    pub fn new(openapi: DingTalkOpenApi) -> Self {
        Self {
            openapi,
            card_template_id: None,
            auto_reactions: false,
            streaming_cards: Mutex::new(HashMap::new()),
            message_contexts: Mutex::new(HashMap::new()),
            done_emoji_fired: Mutex::new(HashSet::new()),
        }
    }

    /// Enable AI Cards for `card_template_id` (an empty string leaves them disabled).
    pub fn with_card_template_id(mut self, card_template_id: impl Into<String>) -> Self {
        let template = card_template_id.into();
        let template = template.trim();
        if !template.is_empty() {
            self.card_template_id = Some(template.to_string());
        }
        self
    }

    /// When `true`, an inbound event with a message and conversation id sends the Thinking
    /// reaction before dispatch (`IncomingHandler.process`, `adapter.py:856-858`). Default
    /// `false` so a host that has not opted into the extra OpenAPI call is not surprised.
    pub fn with_auto_reactions(mut self, enabled: bool) -> Self {
        self.auto_reactions = enabled;
        self
    }

    /// In-place card-template configuration.
    pub fn set_card_template_id(&mut self, card_template_id: impl Into<String>) {
        let template = card_template_id.into();
        let template = template.trim();
        if !template.is_empty() {
            self.card_template_id = Some(template.to_string());
        }
    }

    /// In-place auto-reactions toggle.
    pub fn set_auto_reactions(&mut self, enabled: bool) {
        self.auto_reactions = enabled;
    }

    /// The underlying OpenAPI client (token cache, raw card/emotion/media calls).
    pub fn openapi(&self) -> &DingTalkOpenApi {
        &self.openapi
    }

    /// Mutable access to the OpenAPI client for builder configuration.
    pub fn openapi_mut(&mut self) -> &mut DingTalkOpenApi {
        &mut self.openapi
    }

    /// The configured template id, if AI Cards are enabled.
    pub fn card_template_id(&self) -> Option<&str> {
        self.card_template_id.as_deref()
    }

    /// Reference `SUPPORTS_MESSAGE_EDITING`: cards need a configured template
    /// (`adapter.py:217-222`).
    pub fn supports_message_editing(&self) -> bool {
        self.card_template_id.is_some()
    }

    /// Reference `REQUIRES_EDIT_FINALIZE`, true exactly when message editing is supported
    /// (`adapter.py:222`).
    pub fn requires_edit_finalize(&self) -> bool {
        self.supports_message_editing()
    }

    /// Whether inbound events automatically fire the Thinking reaction.
    pub fn auto_reactions_enabled(&self) -> bool {
        self.auto_reactions
    }

    /// The last inbound context recorded for `chat_id`.
    pub fn context(&self, chat_id: &str) -> Option<DingTalkMessageContext> {
        self.message_contexts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(chat_id)
            .cloned()
    }

    /// Record an inbound event's context and reset its Done-reaction marker
    /// (`adapter.py:493-495`: `_message_contexts[chat_id] = message;
    /// _done_emoji_fired.discard(chat_id)`).
    pub fn remember_event(&self, event: &MessageEvent) -> Option<DingTalkMessageContext> {
        let raw = event.raw_message.as_ref();
        let raw_field = |key: &str| -> Option<String> {
            raw.and_then(|value| value.get(key))
                .and_then(|value| match value {
                    Value::String(text) => {
                        let trimmed = text.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    }
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
        };
        let chat_id = event.source.chat_id.trim().to_string();
        if chat_id.is_empty() {
            return None;
        }
        let message_id = event
            .message_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .or_else(|| raw_field("msgId"))
            .unwrap_or_default();
        let conversation_id = raw_field("conversationId").unwrap_or_else(|| chat_id.clone());
        let conversation_type = raw_field("conversationType").unwrap_or_else(|| {
            if event.source.chat_type == "group" {
                "2".to_string()
            } else {
                "1".to_string()
            }
        });
        let sender_staff_id = raw_field("senderStaffId").unwrap_or_default();
        let context = DingTalkMessageContext {
            message_id,
            conversation_id,
            conversation_type,
            sender_staff_id,
        };
        self.message_contexts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(chat_id.clone(), context.clone());
        self.done_emoji_fired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&chat_id);
        Some(context)
    }

    /// Record `event` and, when auto-reactions are enabled, send the Thinking reaction
    /// (best effort: failures are swallowed like the reference debug log, `adapter.py:856-858`).
    pub async fn on_inbound_event(&self, event: &MessageEvent) -> Option<DingTalkMessageContext> {
        let context = self.remember_event(event)?;
        if self.auto_reactions
            && !context.message_id.is_empty()
            && !context.conversation_id.is_empty()
        {
            let _ = self
                .openapi
                .reply_emotion(
                    &context.message_id,
                    &context.conversation_id,
                    EMOTION_THINKING,
                )
                .await;
        }
        Some(context)
    }

    /// Send the Thinking reaction on the context's original user message. `None` when no context
    /// with a message/conversation id is recorded (`adapter.py:855-858`).
    pub async fn fire_thinking(&self, chat_id: &str) -> Option<Result<(), DingTalkOpenApiError>> {
        let context = self.context(chat_id)?;
        if context.message_id.is_empty() || context.conversation_id.is_empty() {
            return None;
        }
        Some(
            self.openapi
                .reply_emotion(
                    &context.message_id,
                    &context.conversation_id,
                    EMOTION_THINKING,
                )
                .await,
        )
    }

    /// Swap Thinking → Done on the original user message; idempotent per chat until the next
    /// inbound event resets it (`_fire_done_reaction`, `adapter.py:465-477`). Best effort: errors
    /// are swallowed exactly like the reference's background task.
    pub async fn fire_done_reaction(&self, chat_id: &str) {
        let first = self
            .done_emoji_fired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(chat_id.to_string());
        if !first {
            return;
        }
        let Some(context) = self.context(chat_id) else {
            return;
        };
        if context.message_id.is_empty() || context.conversation_id.is_empty() {
            return;
        }
        let _ = self
            .openapi
            .recall_emotion(
                &context.message_id,
                &context.conversation_id,
                EMOTION_THINKING,
            )
            .await;
        let _ = self
            .openapi
            .reply_emotion(&context.message_id, &context.conversation_id, EMOTION_DONE)
            .await;
    }

    fn track_card(&self, chat_id: &str, out_track_id: &str, content: &str) {
        self.streaming_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(chat_id.to_string())
            .or_default()
            .insert(out_track_id.to_string(), content.to_string());
    }

    fn untrack_card(&self, chat_id: &str, out_track_id: &str) {
        let mut cards = self
            .streaming_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(chat) = cards.get_mut(chat_id) {
            chat.remove(out_track_id);
            if chat.is_empty() {
                cards.remove(chat_id);
            }
        }
    }

    /// A snapshot of the open streaming cards tracked for `chat_id` (test/diagnostic helper).
    pub fn open_cards(&self, chat_id: &str) -> BTreeMap<String, String> {
        self.streaming_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(chat_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Finalize every tracked card for `chat_id` with its last content
    /// (`_close_streaming_siblings`, `adapter.py:454-463`). The tracked set is dropped before the
    /// requests run, matching the reference's `pop`; failures are returned for callers that want
    /// them and do not stop the remaining cards.
    pub async fn close_streaming_siblings(
        &self,
        chat_id: &str,
    ) -> Vec<(String, DingTalkOpenApiError)> {
        let cards = self
            .streaming_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(chat_id);
        let Some(cards) = cards else {
            return Vec::new();
        };
        let mut failures = Vec::new();
        for (out_track_id, content) in cards {
            if let Err(err) = self
                .openapi
                .streaming_update(&out_track_id, &content, true)
                .await
            {
                failures.push((out_track_id, err));
            }
        }
        failures
    }

    /// Finalize every open card across every chat (the disconnect sweep, `adapter.py:390-392`).
    /// Returns `(chat_id, out_track_id, error)` for failures only.
    pub async fn finalize_all_open_cards(&self) -> Vec<(String, String, DingTalkOpenApiError)> {
        let chat_ids: Vec<String> = self
            .streaming_cards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect();
        let mut failures = Vec::new();
        for chat_id in chat_ids {
            for (out_track_id, err) in self.close_streaming_siblings(&chat_id).await {
                failures.push((chat_id.clone(), out_track_id, err));
            }
        }
        failures
    }

    /// Create, deliver and stream one AI Card, tracking or finalizing it exactly like
    /// `send()`/`_create_and_stream_card` (`adapter.py:535-547,595-620`).
    ///
    /// Refuses before any token request when no template is configured or no inbound context is
    /// recorded for `chat_id`; a card delivery needs the callback's conversation/type/sender.
    pub async fn send_card(
        &self,
        chat_id: &str,
        content: &str,
        finalize: bool,
    ) -> Result<String, DingTalkOpenApiError> {
        let template = self.card_template_id.as_deref().ok_or_else(|| {
            DingTalkOpenApiError::InvalidRequest(
                "AI Cards are not configured for message editing".to_string(),
            )
        })?;
        let context = self.context(chat_id).ok_or_else(|| {
            DingTalkOpenApiError::InvalidRequest(
                "AI Card send needs an inbound message context for this chat".to_string(),
            )
        })?;
        // Reference closes lingering tool-progress cards before creating a new one.
        let _ = self.close_streaming_siblings(chat_id).await;
        let out_track_id = new_card_out_track_id();
        self.openapi
            .create_and_stream_card(
                template,
                &out_track_id,
                &context.conversation_id,
                &context.conversation_type,
                &context.sender_staff_id,
                content,
                finalize,
            )
            .await?;
        if finalize {
            self.fire_done_reaction(chat_id).await;
        } else {
            self.track_card(chat_id, &out_track_id, content);
        }
        Ok(out_track_id)
    }

    /// Stream or finalize an existing card (`edit_message`, `adapter.py:624-647`).
    ///
    /// Refuses before touching the token cache when AI Cards are not configured or `message_id` is
    /// empty. A non-final edit tracks the card for sibling cleanup; a final edit untracks it and
    /// fires the Done reaction.
    pub async fn edit_card(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        finalize: bool,
    ) -> Result<(), DingTalkOpenApiError> {
        if !self.supports_message_editing() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "AI Cards are not configured for message editing".to_string(),
            ));
        }
        let message_id = message_id.trim();
        if message_id.is_empty() {
            return Err(DingTalkOpenApiError::InvalidRequest(
                "message_id required".to_string(),
            ));
        }
        self.openapi
            .streaming_update(message_id, content, finalize)
            .await?;
        if finalize {
            self.untrack_card(chat_id, message_id);
            self.fire_done_reaction(chat_id).await;
        } else {
            self.track_card(chat_id, message_id, content);
        }
        Ok(())
    }

    /// Add a text emotion through the shared OpenAPI client.
    pub async fn add_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        self.openapi
            .add_reaction(conversation_id, message_id, emoji)
            .await
    }

    /// Recall a text emotion through the shared OpenAPI client.
    pub async fn remove_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), DingTalkOpenApiError> {
        self.openapi
            .remove_reaction(conversation_id, message_id, emoji)
            .await
    }
}
