//! WhatsApp Cloud adapter — Meta Graph API.
//!
//! Outbound is one REST call per message: `POST /{version}/{phone-number-id}/messages`.
//! Inbound is a webhook Meta posts to us: a `GET` handshake carries `hub.verify_token`, and every
//! `POST` carries an `X-Hub-Signature-256` HMAC over the raw body keyed by the app secret.
//!
//! Outbound media ([`PlatformAdapter::send_media`]) is the reference's two-step flow
//! (`research/hermes-platforms/whatsapp_cloud/adapter.py:528-574`): held bytes are uploaded to
//! `POST /{version}/{phone-number-id}/media` as `multipart/form-data` (`file`, `messaging_product`,
//! `type`), the returned `id` is then sent as an `image` / `video` / `audio` / `document`
//! message carrying it, while a [`MediaSource::Url`] skips the upload and travels as
//! `{"link": …}` because Meta fetches the link itself (`adapter.py:584-589`). A failed upload
//! never reaches the send, and a send only counts when Graph returns a `messages[0].id`.
//!
//! Port of `plugins/platforms/whatsapp_cloud/adapter.py`. Differences that are deliberate:
//! no in-process HTTP server (the host owns the listener and calls [`WhatsAppCloudAdapter::parse_webhook`] /
//! [`WhatsAppCloudAdapter::verify_signature`]), and no rich-sent store (the host decides what to do
//! with a quoted message id).

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Process-wide sequence for cached inbound attachment filenames.
static MEDIA_SEQ: AtomicU64 = AtomicU64::new(0);

use crate::event::{MessageEvent, MessageType, Platform, SessionSource};
use crate::helpers::{codepoint_len, sanitize_part_token, truncate_message};
use crate::platform::{
    ChatInfo, MediaKind, MediaSource, OutboundMedia, PlatformAdapter, SendResult,
};
use crate::transport::{HttpRequest, SharedTransport};

pub const GRAPH_API_BASE: &str = "https://graph.facebook.com";
pub const GRAPH_API_VERSION: &str = "v21.0";
/// Meta's text body limit; longer answers are chunked.
pub const MAX_MESSAGE_LENGTH: usize = 4096;

/// Meta's per-kind upload cap for images (5 MiB, `adapter.py:72-75`).
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Meta's per-kind upload cap for video (16 MiB, `adapter.py:72-75`).
pub const MAX_VIDEO_BYTES: usize = 16 * 1024 * 1024;
/// Meta's per-kind upload cap for audio (16 MiB, `adapter.py:72-75`).
pub const MAX_AUDIO_BYTES: usize = 16 * 1024 * 1024;
/// Meta's per-kind upload cap for documents (100 MiB, `adapter.py:72-75`).
pub const MAX_DOCUMENT_BYTES: usize = 100 * 1024 * 1024;
/// Meta's per-kind upload cap for stickers (100 KiB, `adapter.py:72-75`).
pub const MAX_STICKER_BYTES: usize = 100 * 1024;

/// `interactive.body.text` cap (`_truncate_body`, `adapter.py:461-464`).
pub const MAX_INTERACTIVE_BODY_CHARS: usize = 1024;
/// Quick-reply button title cap (`_truncate_button_label`, `adapter.py:455-458`).
pub const MAX_BUTTON_TITLE_CHARS: usize = 20;
/// List-section title and list-row title cap (Meta Cloud API list limits).
pub const MAX_LIST_ROW_TITLE_CHARS: usize = 24;
/// List-row description cap (Meta Cloud API).
pub const MAX_LIST_ROW_DESCRIPTION_CHARS: usize = 72;
/// Meta's button/list payload id cap.
pub const MAX_BUTTON_ID_CHARS: usize = 256;
/// `interactive.type=button` accepts at most three quick-reply buttons.
pub const MAX_INTERACTIVE_BUTTONS: usize = 3;
/// Meta's Cloud API caps one list message at ten rows across its sections.
pub const MAX_LIST_ROWS: usize = 10;
/// Meta's Cloud API caps one list message at ten sections.
pub const MAX_LIST_SECTIONS: usize = 10;

/// Metadata returned by `GET /{version}/{media-id}` for an inbound media object.
///
/// Meta's two-step download (`_download_media_to_cache`, `adapter.py:691-724`) first resolves the
/// media id to a short-lived signed URL, then requires the bearer token again when fetching that
/// URL's bytes. The token is never placed in either URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMedia {
    /// Signed temporary download URL from Graph (`url`).
    pub url: String,
    /// Declared media content type (`mime_type`), when Graph supplies one.
    pub mime_type: Option<String>,
    /// Declared byte size (`file_size`), when Graph supplies one.
    pub file_size: Option<u64>,
}

pub struct WhatsAppCloudAdapter {
    transport: SharedTransport,
    access_token: String,
    phone_number_id: String,
    app_secret: Option<String>,
    verify_token: Option<String>,
    api_base: String,
    /// Last inbound message id per chat: Meta couples read receipts and the typing indicator into
    /// one call, and both need the wamid that started the turn.
    last_inbound: Mutex<HashMap<String, String>>,
}

impl WhatsAppCloudAdapter {
    pub fn new(
        transport: SharedTransport,
        access_token: impl Into<String>,
        phone_number_id: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            access_token: access_token.into(),
            phone_number_id: phone_number_id.into(),
            app_secret: None,
            verify_token: None,
            api_base: GRAPH_API_BASE.to_string(),
            last_inbound: Mutex::new(HashMap::new()),
        }
    }

    /// Secrets needed to accept inbound webhooks. Without them, webhook verification and signature
    /// checks fail closed.
    pub fn with_webhook_secrets(
        mut self,
        app_secret: impl Into<String>,
        verify_token: impl Into<String>,
    ) -> Self {
        self.app_secret = Some(app_secret.into());
        self.verify_token = Some(verify_token.into());
        self
    }

    /// Point the adapter at a mirror or a test double.
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into();
        self
    }

    fn graph_url(&self, leaf: &str) -> String {
        format!(
            "{}/{}/{}/{}",
            self.api_base.trim_end_matches('/'),
            GRAPH_API_VERSION,
            self.phone_number_id,
            leaf
        )
    }

    async fn post_messages(&self, payload: &Value) -> Result<Vec<Value>, Failure> {
        let request = crate::transport::HttpRequest::json(self.graph_url("messages"), payload)
            .bearer(&self.access_token);
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|err| Failure::transient(err.to_string()))?;
        let body: Value = response.json().unwrap_or(Value::Null);
        if !response.ok() {
            return Err(classify_failure(
                response.status,
                &body,
                response.retry_after,
            ));
        }
        Ok(body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Resolve an inbound Meta media id to its signed download URL and metadata.
    ///
    /// Mirrors the first half of Hermes' two-step download (`_download_media_to_cache`,
    /// `adapter.py:691-724`): `GET {GRAPH_API_BASE}/{version}/{media-id}` with the bearer token in
    /// the `Authorization` header (never in the URL), reading `url`, `mime_type` and `file_size`.
    /// The returned URL still requires the same bearer token when its bytes are fetched; this
    /// method only resolves it. The media id is checked against Meta's plain-id alphabet first,
    /// since it becomes a path segment. A declared `file_size` above the matching per-kind cap is
    /// refused with `too_long` before the caller can download it.
    pub async fn resolve_media_url(&self, media_id: &str) -> Result<ResolvedMedia, SendResult> {
        let media_id = media_id.trim();
        if media_id.is_empty()
            || !media_id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        {
            return Err(SendResult::failed(
                format!("whatsapp_cloud refusing malformed media id `{media_id}`"),
                Some("bad_format"),
            ));
        }
        let url = format!(
            "{}/{}/{}",
            self.api_base.trim_end_matches('/'),
            GRAPH_API_VERSION,
            media_id
        );
        let request = HttpRequest::get(url).bearer(&self.access_token);
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|err| Failure::transient(err.to_string()).into_result())?;
        let body: Value = response.json().unwrap_or(Value::Null);
        if !response.ok() {
            return Err(
                classify_failure(response.status, &body, response.retry_after).into_result(),
            );
        }
        let temp_url = body
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                SendResult::failed(
                    "whatsapp_cloud media metadata response missing 'url'",
                    Some("unknown"),
                )
            })?;
        let mime_type = trimmed_str(body.get("mime_type")).map(str::to_string);
        let file_size = declared_file_size(&body);
        if let Some(size) = file_size {
            let cap = media_cap_for_mime(mime_type.as_deref());
            if size > cap as u64 {
                return Err(SendResult::failed(
                    format!(
                        "whatsapp_cloud media {media_id} is {size} bytes; Meta's cap is {cap} bytes"
                    ),
                    Some("too_long"),
                ));
            }
        }
        Ok(ResolvedMedia {
            url: temp_url.to_string(),
            mime_type,
            file_size,
        })
    }

    /// Download one inbound media id through Meta's two-step flow and cache it locally.
    ///
    /// The signed temporary URL still requires `Authorization: Bearer`, so the host's generic
    /// URL fetcher cannot retrieve it. Bytes are capped by the declared media kind (`image` 5 MiB
    /// and so on) and stored under the allowlisted `vikram-whatsapp-cloud-` temp prefix. Returns
    /// the local path plus the resolved MIME type.
    pub async fn download_inbound_media(
        &self,
        media_id: &str,
    ) -> Result<(PathBuf, String), SendResult> {
        let resolved = self.resolve_media_url(media_id).await?;
        if !(resolved.url.starts_with("https://") || resolved.url.starts_with("http://")) {
            return Err(SendResult::failed(
                "whatsapp_cloud media metadata returned a non-http URL",
                Some("bad_format"),
            ));
        }
        let cap = media_cap_for_mime(resolved.mime_type.as_deref());
        if let Some(size) = resolved.file_size
            && size > cap as u64
        {
            return Err(SendResult::failed(
                format!(
                    "whatsapp_cloud media {media_id} is {size} bytes; Meta's cap is {cap} bytes"
                ),
                Some("too_long"),
            ));
        }
        let request = HttpRequest::get(&resolved.url).bearer(&self.access_token);
        let bytes = self
            .transport
            .execute_bytes(request, cap)
            .await
            .map_err(|err| {
                let reason = match err {
                    crate::transport::TransportError::TooLarge(_) => {
                        format!("whatsapp_cloud media {media_id} exceeds the {cap} byte cap")
                    }
                    _ => format!("whatsapp_cloud media download failed: {err}"),
                };
                SendResult::failed(reason, Some("unknown"))
            })?;
        if bytes.is_empty() {
            return Err(SendResult::failed(
                "whatsapp_cloud media download returned no bytes",
                Some("unknown"),
            ));
        }
        if bytes.len() < 4096
            && let Ok(body) = serde_json::from_slice::<Value>(&bytes)
            && let Some(error) = body.get("error").and_then(Value::as_object)
        {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Meta refused the media download");
            return Err(SendResult::failed(
                format!("whatsapp_cloud media download failed: {message}"),
                Some("unknown"),
            ));
        }
        let path = write_media_temp_file(media_id, &bytes)?;
        Ok((path, resolved.mime_type.unwrap_or_default()))
    }

    /// Replace each inbound media id on `events` with a locally cached path, recording download
    /// failures in `metadata["whatsapp_cloud_media_error"]` so text and remaining attachments
    /// still proceed. Cleanup is left to the OS temp-dir policy, matching Hermes' media cache.
    pub async fn resolve_inbound_media(&self, events: &mut [MessageEvent]) {
        for event in events {
            if event.media_urls.is_empty() {
                continue;
            }
            let ids = std::mem::take(&mut event.media_urls);
            let types = std::mem::take(&mut event.media_types);
            let names = std::mem::take(&mut event.media_filenames);
            for (index, media_id) in ids.into_iter().enumerate() {
                match self.download_inbound_media(&media_id).await {
                    Ok((path, mime)) => {
                        event.media_urls.push(path.to_string_lossy().into_owned());
                        let declared = types.get(index).cloned().unwrap_or_default();
                        event
                            .media_types
                            .push(if mime.is_empty() { declared } else { mime });
                        event
                            .media_filenames
                            .push(names.get(index).cloned().unwrap_or_default());
                    }
                    Err(failure) => {
                        event.metadata.insert(
                            "whatsapp_cloud_media_error".to_string(),
                            json!(
                                failure
                                    .error
                                    .unwrap_or_else(|| "media download failed".to_string())
                            ),
                        );
                    }
                }
            }
        }
    }

    /// Upload one attachment to `POST /{phone-number-id}/media` and return Meta's media id.
    ///
    /// The body is `multipart/form-data` (RFC 7578, CRLF framing) with the reference's three
    /// fields in its order (`adapter.py:535-541`): `file` (filename, content type, raw bytes),
    /// `messaging_product=whatsapp`, and `type=<mime>` — Meta's upload `type` field carries the
    /// media's content type, not the `image`/`video`/`audio`/`document` message kind. The
    /// `Authorization: Bearer` header rides along because `/media` is a Graph endpoint like any
    /// other (`_auth_headers(json_body=False)`, `adapter.py:541`).
    ///
    /// Every failure is returned as the classified [`SendResult`] — transport error, non-2xx
    /// (Graph's `error.message` / `error.code` are surfaced by [`classify_failure`]), an
    /// unparseable body, or an answer without an `id` (`adapter.py:545-551`) — so the caller
    /// stops before sending a message that references nothing. The failure is boxed to keep the
    /// success path (`String`) small.
    ///
    /// Any 2xx counts as uploaded where the reference compares against `200` exactly
    /// (`adapter.py:545`): Graph answers `200` for an upload, and the sibling `/messages` path in
    /// this file already accepts 2xx ([`WhatsAppCloudAdapter::post_messages`]).
    async fn upload_media(
        &self,
        filename: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<String, Box<SendResult>> {
        let boundary = multipart_boundary();
        let request = HttpRequest::post(self.graph_url("media"))
            .bearer(&self.access_token)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(encode_media_multipart(&boundary, filename, mime, bytes));
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|err| Box::new(Failure::transient(err.to_string()).into_result()))?;
        let body: Value = response.json().unwrap_or(Value::Null);
        if !response.ok() {
            return Err(Box::new(
                classify_failure(response.status, &body, response.retry_after).into_result(),
            ));
        }
        body.get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                Box::new(SendResult::failed(
                    "whatsapp_cloud media upload response missing 'id'",
                    Some("unknown"),
                ))
            })
    }

    /// POST one media message and report Meta's message id.
    ///
    /// Success requires `messages[0].id`, exactly like the reference (`_post_message_result`,
    /// `adapter.py:350-355`): an accepted-but-unidentified answer is reported as a failure rather
    /// than as a delivery that never happened.
    async fn post_media(&self, payload: &Value) -> SendResult {
        match self.post_messages(payload).await {
            Ok(messages) => match messages
                .first()
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            {
                Some(id) => SendResult::ok(id),
                None => SendResult::failed(
                    "whatsapp_cloud media send returned no message id",
                    Some("unknown"),
                ),
            },
            Err(failure) => failure.into_result(),
        }
    }

    /// Build the `/messages` envelope. `reply_to` quotes on the first chunk only, which is what the
    /// reference adapter does (quoting every chunk would produce N quotes for one answer).
    fn outbound_payload(chat_id: &str, kind: &str, block: Value) -> Value {
        json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": chat_id,
            "type": kind,
            kind: block,
        })
    }

    /// The `/messages` envelope for a media message; `reply_to` becomes `context.message_id`
    /// (`_outbound_payload`, `adapter.py:357-363`). A blank reference adds no `context`, which is
    /// the same as an absent one.
    fn media_payload(chat_id: &str, kind: &str, block: Value, reply_to: Option<&str>) -> Value {
        let mut payload = Self::outbound_payload(chat_id, kind, block);
        if let Some(reply_to) = reply_to.filter(|id| !id.trim().is_empty()) {
            payload["context"] = json!({ "message_id": reply_to });
        }
        payload
    }

    fn record_inbound(&self, chat_id: &str, message_id: &str) {
        if let Ok(mut map) = self.last_inbound.lock() {
            // Bound the map: distinct senders must not grow it forever. Clearing is fine —
            // the entry is only an optimization for the next read receipt.
            const MAX_TRACKED_CHATS: usize = 4096;
            if map.len() >= MAX_TRACKED_CHATS && !map.contains_key(chat_id) {
                map.clear();
            }
            map.insert(chat_id.to_string(), message_id.to_string());
        }
    }

    /// Truncate a button/list label to `limit` characters, counting the ellipsis
    /// (`_truncate_button_label`, `adapter.py:455-458`). Surrounding whitespace is stripped;
    /// the result never exceeds `limit` code points unless `limit` is zero.
    pub fn truncate_button_label(text: &str, limit: usize) -> String {
        let text = text.trim();
        if limit == 0 {
            return String::new();
        }
        if text.chars().count() <= limit {
            return text.to_string();
        }
        let keep = limit.saturating_sub(1).max(1);
        let mut out: String = text.chars().take(keep).collect();
        out.push('…');
        out
    }

    /// Truncate `interactive.body.text` to `limit` code points with a trailing `...`
    /// (`_truncate_body`, `adapter.py:461-464`). For tiny limits the text is cut without the
    /// suffix so the result still fits.
    pub fn truncate_body(text: &str, limit: usize) -> String {
        if text.chars().count() <= limit {
            return text.to_string();
        }
        if limit <= 3 {
            return text.chars().take(limit).collect();
        }
        let mut out: String = text.chars().take(limit - 3).collect();
        out.push_str("...");
        out
    }

    /// Build an `interactive.type=button` payload, truncating the body and button titles and
    /// stripping entries whose id or title is blank (`_button_interactive`, `adapter.py:467-473`).
    pub fn button_interactive(body_text: &str, buttons: &[(&str, &str)]) -> Value {
        let rendered: Vec<Value> = buttons
            .iter()
            .filter_map(|(id, title)| {
                let id = id.trim();
                let title = title.trim();
                if id.is_empty() || title.is_empty() {
                    return None;
                }
                Some(json!({
                    "type": "reply",
                    "reply": {
                        "id": id,
                        "title": Self::truncate_button_label(title, MAX_BUTTON_TITLE_CHARS),
                    }
                }))
            })
            .collect();
        json!({
            "type": "button",
            "body": { "text": Self::truncate_body(body_text, MAX_INTERACTIVE_BODY_CHARS) },
            "action": { "buttons": rendered },
        })
    }

    fn validate_interactive(interactive: &Value) -> Result<Value, SendResult> {
        let object = interactive.as_object().ok_or_else(|| {
            SendResult::failed(
                "whatsapp_cloud interactive payload must be a JSON object",
                Some("bad_format"),
            )
        })?;
        let kind = trimmed_str(object.get("type")).unwrap_or_default();
        if !matches!(kind, "button" | "list") {
            return Err(SendResult::failed(
                format!(
                    "whatsapp_cloud interactive type `{kind}` is not supported (expected `button` or `list`)"
                ),
                Some("bad_format"),
            ));
        }
        let body = object
            .get("body")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                SendResult::failed(
                    "whatsapp_cloud interactive is missing `body`",
                    Some("bad_format"),
                )
            })?;
        let body_text = trimmed_str(body.get("text")).ok_or_else(|| {
            SendResult::failed(
                "whatsapp_cloud interactive `body.text` is empty",
                Some("bad_format"),
            )
        })?;
        if body_text.chars().count() > MAX_INTERACTIVE_BODY_CHARS {
            return Err(SendResult::failed(
                format!(
                    "whatsapp_cloud interactive body is {} chars; Meta's cap is {MAX_INTERACTIVE_BODY_CHARS}",
                    body_text.chars().count()
                ),
                Some("too_long"),
            ));
        }
        let action = object
            .get("action")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                SendResult::failed(
                    "whatsapp_cloud interactive is missing `action`",
                    Some("bad_format"),
                )
            })?;
        let mut sanitized_action = serde_json::Map::new();
        match kind {
            "button" => {
                let raw_buttons =
                    action
                        .get("buttons")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            SendResult::failed(
                                "whatsapp_cloud button interactive is missing `action.buttons`",
                                Some("bad_format"),
                            )
                        })?;
                let mut buttons: Vec<Value> = Vec::new();
                for button in raw_buttons {
                    let button = button.as_object().ok_or_else(|| {
                        SendResult::failed(
                            "whatsapp_cloud button entry must be a JSON object",
                            Some("bad_format"),
                        )
                    })?;
                    let reply = button.get("reply").and_then(Value::as_object);
                    let id = reply
                        .and_then(|reply| trimmed_str(reply.get("id")))
                        .unwrap_or_default();
                    let title = reply
                        .and_then(|reply| trimmed_str(reply.get("title")))
                        .unwrap_or_default();
                    if id.is_empty() && title.is_empty() {
                        continue;
                    }
                    let button_type = trimmed_str(button.get("type")).unwrap_or("reply");
                    if button_type != "reply" {
                        return Err(SendResult::failed(
                            format!(
                                "whatsapp_cloud button type `{button_type}` is not supported (expected `reply`)"
                            ),
                            Some("bad_format"),
                        ));
                    }
                    if id.is_empty() {
                        return Err(SendResult::failed(
                            "whatsapp_cloud button reply is missing `id`",
                            Some("bad_format"),
                        ));
                    }
                    if title.is_empty() {
                        return Err(SendResult::failed(
                            format!("whatsapp_cloud button `{id}` is missing `title`"),
                            Some("bad_format"),
                        ));
                    }
                    if id.chars().count() > MAX_BUTTON_ID_CHARS {
                        return Err(SendResult::failed(
                            format!(
                                "whatsapp_cloud button id is {} chars; Meta's cap is {MAX_BUTTON_ID_CHARS}",
                                id.chars().count()
                            ),
                            Some("too_long"),
                        ));
                    }
                    if title.chars().count() > MAX_BUTTON_TITLE_CHARS {
                        return Err(SendResult::failed(
                            format!(
                                "whatsapp_cloud button title `{title}` is {} chars; Meta's cap is {MAX_BUTTON_TITLE_CHARS}",
                                title.chars().count()
                            ),
                            Some("too_long"),
                        ));
                    }
                    buttons.push(json!({
                        "type": "reply",
                        "reply": { "id": id, "title": title }
                    }));
                }
                if buttons.is_empty() {
                    return Err(SendResult::failed(
                        "whatsapp_cloud button interactive has no non-empty buttons",
                        Some("bad_format"),
                    ));
                }
                if buttons.len() > MAX_INTERACTIVE_BUTTONS {
                    return Err(SendResult::failed(
                        format!(
                            "whatsapp_cloud button interactive has {} buttons; Meta's cap is {MAX_INTERACTIVE_BUTTONS}",
                            buttons.len()
                        ),
                        Some("too_long"),
                    ));
                }
                sanitized_action.insert("buttons".to_string(), Value::Array(buttons));
            }
            "list" => {
                let button_label = trimmed_str(action.get("button")).ok_or_else(|| {
                    SendResult::failed(
                        "whatsapp_cloud list interactive is missing `action.button`",
                        Some("bad_format"),
                    )
                })?;
                if button_label.chars().count() > MAX_BUTTON_TITLE_CHARS {
                    return Err(SendResult::failed(
                        format!(
                            "whatsapp_cloud list action button is {} chars; Meta's cap is {MAX_BUTTON_TITLE_CHARS}",
                            button_label.chars().count()
                        ),
                        Some("too_long"),
                    ));
                }
                let raw_sections = action
                    .get("sections")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        SendResult::failed(
                            "whatsapp_cloud list interactive is missing `action.sections`",
                            Some("bad_format"),
                        )
                    })?;
                let mut sections: Vec<Value> = Vec::new();
                let mut row_count = 0usize;
                for section in raw_sections {
                    let section = section.as_object().ok_or_else(|| {
                        SendResult::failed(
                            "whatsapp_cloud list section must be a JSON object",
                            Some("bad_format"),
                        )
                    })?;
                    let title = trimmed_str(section.get("title")).ok_or_else(|| {
                        SendResult::failed(
                            "whatsapp_cloud list section is missing a non-empty `title`",
                            Some("bad_format"),
                        )
                    })?;
                    if title.chars().count() > MAX_LIST_ROW_TITLE_CHARS {
                        return Err(SendResult::failed(
                            format!(
                                "whatsapp_cloud list section title `{title}` is {} chars; Meta's cap is {MAX_LIST_ROW_TITLE_CHARS}",
                                title.chars().count()
                            ),
                            Some("too_long"),
                        ));
                    }
                    let raw_rows =
                        section
                            .get("rows")
                            .and_then(Value::as_array)
                            .ok_or_else(|| {
                                SendResult::failed(
                                    "whatsapp_cloud list section is missing `rows`",
                                    Some("bad_format"),
                                )
                            })?;
                    let mut rows: Vec<Value> = Vec::new();
                    for row in raw_rows {
                        let row = row.as_object().ok_or_else(|| {
                            SendResult::failed(
                                "whatsapp_cloud list row must be a JSON object",
                                Some("bad_format"),
                            )
                        })?;
                        let id = trimmed_str(row.get("id")).unwrap_or_default();
                        let row_title = trimmed_str(row.get("title")).unwrap_or_default();
                        if id.is_empty() && row_title.is_empty() {
                            continue;
                        }
                        if id.is_empty() {
                            return Err(SendResult::failed(
                                format!("whatsapp_cloud list row `{row_title}` is missing `id`"),
                                Some("bad_format"),
                            ));
                        }
                        if row_title.is_empty() {
                            return Err(SendResult::failed(
                                format!("whatsapp_cloud list row `{id}` is missing `title`"),
                                Some("bad_format"),
                            ));
                        }
                        if id.chars().count() > MAX_BUTTON_ID_CHARS {
                            return Err(SendResult::failed(
                                format!(
                                    "whatsapp_cloud list row id is {} chars; Meta's cap is {MAX_BUTTON_ID_CHARS}",
                                    id.chars().count()
                                ),
                                Some("too_long"),
                            ));
                        }
                        if row_title.chars().count() > MAX_LIST_ROW_TITLE_CHARS {
                            return Err(SendResult::failed(
                                format!(
                                    "whatsapp_cloud list row title `{row_title}` is {} chars; Meta's cap is {MAX_LIST_ROW_TITLE_CHARS}",
                                    row_title.chars().count()
                                ),
                                Some("too_long"),
                            ));
                        }
                        let mut normalized = serde_json::Map::new();
                        normalized.insert("id".to_string(), json!(id));
                        normalized.insert("title".to_string(), json!(row_title));
                        if let Some(description) = row.get("description") {
                            if let Some(description) = description.as_str() {
                                let description = description.trim();
                                if !description.is_empty() {
                                    if description.chars().count() > MAX_LIST_ROW_DESCRIPTION_CHARS
                                    {
                                        return Err(SendResult::failed(
                                            format!(
                                                "whatsapp_cloud list row description is {} chars; Meta's cap is {MAX_LIST_ROW_DESCRIPTION_CHARS}",
                                                description.chars().count()
                                            ),
                                            Some("too_long"),
                                        ));
                                    }
                                    normalized
                                        .insert("description".to_string(), json!(description));
                                }
                            } else if !description.is_null() {
                                return Err(SendResult::failed(
                                    "whatsapp_cloud list row `description` must be a string",
                                    Some("bad_format"),
                                ));
                            }
                        }
                        rows.push(Value::Object(normalized));
                        row_count += 1;
                    }
                    if rows.is_empty() {
                        continue;
                    }
                    sections.push(json!({ "title": title, "rows": rows }));
                    if sections.len() > MAX_LIST_SECTIONS {
                        return Err(SendResult::failed(
                            format!(
                                "whatsapp_cloud list interactive has more than {MAX_LIST_SECTIONS} sections"
                            ),
                            Some("too_long"),
                        ));
                    }
                }
                if sections.is_empty() {
                    return Err(SendResult::failed(
                        "whatsapp_cloud list interactive has no non-empty sections",
                        Some("bad_format"),
                    ));
                }
                if row_count > MAX_LIST_ROWS {
                    return Err(SendResult::failed(
                        format!(
                            "whatsapp_cloud list interactive has {row_count} rows; Meta's cap is {MAX_LIST_ROWS}"
                        ),
                        Some("too_long"),
                    ));
                }
                sanitized_action.insert("button".to_string(), json!(button_label));
                sanitized_action.insert("sections".to_string(), Value::Array(sections));
            }
            _ => unreachable!("kind checked above"),
        }
        let mut out = object.clone();
        out.insert("type".to_string(), json!(kind));
        let mut sanitized_body = body.clone();
        sanitized_body.insert("text".to_string(), json!(body_text));
        out.insert("body".to_string(), Value::Object(sanitized_body));
        out.insert("action".to_string(), Value::Object(sanitized_action));
        Ok(Value::Object(out))
    }

    /// POST one `type=interactive` message (`_send_interactive`, `adapter.py:438-452`).
    ///
    /// `interactive` is the WhatsApp Cloud interactive object: `type` is `button` or `list`,
    /// `body.text` is non-empty and at most [`MAX_INTERACTIVE_BODY_CHARS`], and `action` carries
    /// quick-reply buttons (≤ [`MAX_INTERACTIVE_BUTTONS`], ids ≤ [`MAX_BUTTON_ID_CHARS`], titles ≤
    /// [`MAX_BUTTON_TITLE_CHARS`]) or list sections/rows (≤ [`MAX_LIST_ROWS`], titles ≤
    /// [`MAX_LIST_ROW_TITLE_CHARS`], descriptions ≤ [`MAX_LIST_ROW_DESCRIPTION_CHARS`]). Blank
    /// button/row entries are stripped, strings are trimmed, and violations are refused locally
    /// with `bad_format` / `too_long` before any Graph call. `reply_to` becomes `context.message_id`
    /// on the same envelope as every other outbound message. Success requires `messages[0].id`.
    pub async fn send_interactive(
        &self,
        chat_id: &str,
        interactive: &Value,
        reply_to: Option<&str>,
    ) -> SendResult {
        let chat_id = chat_id.trim();
        if chat_id.is_empty() {
            return SendResult::failed(
                "whatsapp_cloud send interactive: chat id is empty",
                Some("bad_format"),
            );
        }
        let interactive = match Self::validate_interactive(interactive) {
            Ok(interactive) => interactive,
            Err(result) => return result,
        };
        let mut payload = Self::outbound_payload(chat_id, "interactive", interactive);
        if let Some(reply_to) = reply_to.map(str::trim).filter(|id| !id.is_empty()) {
            payload["context"] = json!({ "message_id": reply_to });
        }
        match self.post_messages(&payload).await {
            Ok(messages) => match messages
                .first()
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            {
                Some(id) => SendResult::ok(id),
                None => SendResult::failed(
                    "whatsapp_cloud interactive send returned no message id",
                    Some("unknown"),
                ),
            },
            Err(failure) => failure.into_result(),
        }
    }

    /// Send a clarify question as native interactive controls (`send_clarify`,
    /// `adapter.py:475-510`).
    ///
    /// No choices sends `❓ {question}` as plain text. One to three choices become quick-reply
    /// buttons labelled `1`, `2`, …; four or more become a list whose full choice text lives in
    /// the body and rows (plus an `Other` row that asks the user to type an answer). Button ids
    /// carry `cl:{clarify_id}:{idx}` / `cl:{clarify_id}:other` so the inbound tap preserves both
    /// id and title in event metadata. The body and labels are truncated to Meta's caps.
    pub async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        reply_to: Option<&str>,
    ) -> SendResult {
        let question = question.trim();
        let mut choices_list: Vec<&str> = choices
            .iter()
            .map(|choice| choice.trim())
            .filter(|choice| !choice.is_empty())
            .take(MAX_LIST_ROWS)
            .collect();
        if choices_list.is_empty() {
            return self
                .send(chat_id, &format!("❓ {question}"), reply_to, None)
                .await;
        }
        if choices_list.len() <= MAX_INTERACTIVE_BUTTONS {
            let body_text = Self::truncate_body(
                &format!(
                    "❓ {question}\n\n{}",
                    choices_list
                        .iter()
                        .enumerate()
                        .map(|(idx, choice)| format!("{}. {choice}", idx + 1))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                MAX_INTERACTIVE_BODY_CHARS,
            );
            let titles: Vec<String> = (0..choices_list.len())
                .map(|idx| {
                    Self::truncate_button_label(&(idx + 1).to_string(), MAX_BUTTON_TITLE_CHARS)
                })
                .collect();
            let ids: Vec<String> = (0..choices_list.len())
                .map(|idx| format!("cl:{clarify_id}:{idx}"))
                .collect();
            let buttons: Vec<(&str, &str)> = ids
                .iter()
                .zip(titles.iter())
                .map(|(id, title)| (id.as_str(), title.as_str()))
                .collect();
            let interactive = Self::button_interactive(&body_text, &buttons);
            return self.send_interactive(chat_id, &interactive, reply_to).await;
        }
        choices_list.truncate(MAX_LIST_ROWS - 1);
        let body_text = Self::truncate_body(
            &format!(
                "❓ {question}\n\n{}",
                choices_list
                    .iter()
                    .enumerate()
                    .map(|(idx, choice)| format!("{}. {choice}", idx + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
            MAX_INTERACTIVE_BODY_CHARS,
        );
        let mut rows: Vec<Value> = choices_list
            .iter()
            .enumerate()
            .map(|(idx, choice)| {
                json!({
                    "id": format!("cl:{clarify_id}:{idx}"),
                    "title": Self::truncate_button_label(
                        &(idx + 1).to_string(),
                        MAX_LIST_ROW_TITLE_CHARS,
                    ),
                    "description": Self::truncate_button_label(
                        choice,
                        MAX_LIST_ROW_DESCRIPTION_CHARS,
                    ),
                })
            })
            .collect();
        rows.push(json!({
            "id": format!("cl:{clarify_id}:other"),
            "title": Self::truncate_button_label("✏️ Other", MAX_LIST_ROW_TITLE_CHARS),
            "description": Self::truncate_button_label("Type your own answer", MAX_LIST_ROW_DESCRIPTION_CHARS),
        }));
        let interactive = json!({
            "type": "list",
            "body": { "text": body_text },
            "action": {
                "button": Self::truncate_button_label("Choose", MAX_BUTTON_TITLE_CHARS),
                "sections": [{ "title": "Options", "rows": rows }],
            }
        });
        self.send_interactive(chat_id, &interactive, reply_to).await
    }

    /// Send an approval prompt as Approve / Deny quick-reply buttons
    /// (`_send_exec_approval_prompt`, `adapter.py:524-535`).
    ///
    /// `allow_approve` mirrors Hermes' "once" choice check: when false only Deny is offered.
    /// Button ids carry `appr:{approval_id}:approve` / `appr:{approval_id}:deny`.
    pub async fn send_approval_prompt(
        &self,
        chat_id: &str,
        prompt_text: &str,
        approval_id: &str,
        allow_approve: bool,
        reply_to: Option<&str>,
    ) -> SendResult {
        let body_text = Self::truncate_body(prompt_text, MAX_INTERACTIVE_BODY_CHARS);
        let mut owned: Vec<(String, String)> = Vec::new();
        if allow_approve {
            owned.push((
                format!("appr:{approval_id}:approve"),
                "✅ Approve".to_string(),
            ));
        }
        owned.push((format!("appr:{approval_id}:deny"), "❌ Deny".to_string()));
        let buttons: Vec<(&str, &str)> = owned
            .iter()
            .map(|(id, title)| (id.as_str(), title.as_str()))
            .collect();
        let interactive = Self::button_interactive(&body_text, &buttons);
        self.send_interactive(chat_id, &interactive, reply_to).await
    }

    /// Send a slash-command confirmation as Approve Once / Always / Cancel quick replies
    /// (`send_slash_confirm`, `adapter.py:537-547`). Button ids carry
    /// `sc:once:{confirm_id}`, `sc:always:{confirm_id}` and `sc:cancel:{confirm_id}`.
    pub async fn send_slash_confirm(
        &self,
        chat_id: &str,
        title: &str,
        message: &str,
        confirm_id: &str,
        reply_to: Option<&str>,
    ) -> SendResult {
        let body_text = Self::truncate_body(
            &format!("*{title}*\n\n{message}"),
            MAX_INTERACTIVE_BODY_CHARS,
        );
        let owned = [
            (
                format!("sc:once:{confirm_id}"),
                "✅ Approve Once".to_string(),
            ),
            (format!("sc:always:{confirm_id}"), "🔒 Always".to_string()),
            (format!("sc:cancel:{confirm_id}"), "❌ Cancel".to_string()),
        ];
        let buttons: Vec<(&str, &str)> = owned
            .iter()
            .map(|(id, title)| (id.as_str(), title.as_str()))
            .collect();
        let interactive = Self::button_interactive(&body_text, &buttons);
        self.send_interactive(chat_id, &interactive, reply_to).await
    }

    /// The `GET` half of Meta's webhook handshake. Returns the challenge to echo, or why it refused.
    pub fn verify_webhook(
        &self,
        mode: &str,
        token: &str,
        challenge: &str,
    ) -> Result<String, String> {
        let expected = self
            .verify_token
            .as_deref()
            .ok_or_else(|| "verify_token is not configured".to_string())?;
        if mode != "subscribe" {
            return Err(format!("unsupported hub.mode `{mode}`"));
        }
        if !constant_time_eq(token.as_bytes(), expected.as_bytes()) {
            return Err("hub.verify_token mismatch".to_string());
        }
        Ok(challenge.to_string())
    }

    /// `X-Hub-Signature-256: sha256=<hex>` over the exact bytes Meta sent.
    pub fn verify_signature(&self, raw_body: &[u8], header: &str) -> bool {
        let Some(secret) = self.app_secret.as_deref() else {
            return false;
        };
        let Some(provided) = header.strip_prefix("sha256=") else {
            return false;
        };
        let expected = hmac_sha256_hex(secret.as_bytes(), raw_body);
        constant_time_eq(provided.as_bytes(), expected.as_bytes())
    }

    /// Parse one webhook delivery into events. Status callbacks (delivered/read) produce none.
    pub fn parse_webhook(&self, body: &str) -> Result<Vec<MessageEvent>, String> {
        let root: Value =
            serde_json::from_str(body).map_err(|err| format!("invalid json: {err}"))?;
        let mut events = Vec::new();
        let platform = Platform::new("whatsapp_cloud").expect("valid platform");

        let Some(entries) = root.get("entry").and_then(Value::as_array) else {
            return Ok(events);
        };
        for entry in entries {
            let Some(changes) = entry.get("changes").and_then(Value::as_array) else {
                continue;
            };
            for change in changes {
                let Some(value) = change.get("value") else {
                    continue;
                };
                let contact_name = value
                    .get("contacts")
                    .and_then(Value::as_array)
                    .and_then(|contacts| contacts.first())
                    .and_then(|contact| contact.get("profile"))
                    .and_then(|profile| profile.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let Some(messages) = value.get("messages").and_then(Value::as_array) else {
                    continue;
                };
                for message in messages {
                    if let Some(event) = parse_message(message, contact_name.clone(), &platform) {
                        if let Some(id) = event.message_id.as_deref() {
                            self.record_inbound(&event.source.chat_id, id);
                        }
                        events.push(event);
                    }
                }
            }
        }
        Ok(events)
    }
}

fn parse_message(
    message: &Value,
    contact_name: Option<String>,
    platform: &Platform,
) -> Option<MessageEvent> {
    let from = message.get("from")?.as_str()?;
    let id = message.get("id").and_then(Value::as_str).map(str::to_owned);
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("text");

    let mut source = SessionSource::new(platform.clone(), from);
    source.chat_type = "dm".to_string();
    source.user_id = Some(from.to_string());
    source.user_name = contact_name;
    source.message_id = id.clone();

    let mut event = MessageEvent::new(String::new(), source);
    event.message_id = id;
    event.user_id = Some(from.to_string());
    event.user_name = event.source.user_name.clone();
    event.raw_message = Some(message.clone());
    event.reply_to_message_id = message
        .get("context")
        .and_then(|context| context.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    match kind {
        "text" => {
            event.text = message
                .get("text")
                .and_then(|text| text.get("body"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            event.message_type = MessageType::Text;
        }
        "image" | "video" | "audio" | "voice" | "document" | "sticker" => {
            let block = message.get(kind)?;
            event.message_type = match kind {
                "image" => MessageType::Photo,
                "video" => MessageType::Video,
                "audio" => {
                    // Hermes maps `audio` to VOICE unless Meta marks it as an attached file.
                    if block.get("voice").and_then(Value::as_bool) == Some(false) {
                        MessageType::Audio
                    } else {
                        MessageType::Voice
                    }
                }
                "voice" => MessageType::Voice,
                "document" => MessageType::Document,
                _ => MessageType::Sticker,
            };
            let media_id = trimmed_str(block.get("id"));
            let filename = block
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or_default();
            event.text = block
                .get("caption")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if let Some(media_id) = media_id {
                let declared_size = declared_file_size(block);
                let cap = inbound_media_cap(kind);
                if let Some(size) = declared_size
                    && size > cap as u64
                {
                    // Reject oversized attachments before they reach a downloader; keep the
                    // readable caption (if any) and record why the attachment was dropped.
                    event
                        .metadata
                        .insert("media_rejected".to_string(), json!("too_large"));
                    event
                        .metadata
                        .insert("media_file_size".to_string(), json!(size));
                    event
                        .metadata
                        .insert("media_max_bytes".to_string(), json!(cap));
                } else {
                    if let Some(size) = declared_size {
                        event
                            .metadata
                            .insert("media_file_size".to_string(), json!(size));
                    }
                    // `media_types`/`media_filenames` are index-parallel to `media_urls`, so they
                    // only land alongside a fetchable id and pad with `""` when a field is absent.
                    event.media_urls.push(media_id.to_string());
                    event.media_types.push(
                        block
                            .get("mime_type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    );
                    event.media_filenames.push(filename.to_string());
                    if event.text.trim().is_empty()
                        && kind == "document"
                        && !filename.trim().is_empty()
                    {
                        // Hermes' readable fallback when an uncaptioned document arrives
                        // (`_collect_inbound_media`, `adapter.py:1022-1023`).
                        event.text = format!("[Document: {}]", filename.trim());
                    }
                }
            }
        }
        "button" => {
            event.text = message
                .get("button")
                .and_then(|button| button.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            event.message_type = MessageType::Text;
        }
        "interactive" => {
            let Some(interactive) = message.get("interactive") else {
                return None;
            };
            if let Some((selection_id, title, selection_type)) = interactive_selection(interactive)
            {
                event.text = title.to_string();
                event.message_type = MessageType::Text;
                event
                    .metadata
                    .insert("interactive_id".to_string(), json!(selection_id));
                event
                    .metadata
                    .insert("interactive_type".to_string(), json!(selection_type));
                event
                    .metadata
                    .insert("interactive_title".to_string(), json!(title));
            } else if let Some(text) = flow_reply_text(interactive) {
                event.text = text;
                event.message_type = MessageType::Text;
                if let Some(kind) = trimmed_str(interactive.get("type")) {
                    event
                        .metadata
                        .insert("interactive_type".to_string(), json!(kind));
                }
            } else {
                // Unsupported or malformed interactive payloads carry no readable input.
                return None;
            }
        }
        "location" => {
            let block = message.get("location")?;
            event.text = location_text(block)?;
            event.message_type = MessageType::Text;
        }
        "contacts" => {
            let block = message.get("contacts")?;
            event.text = contacts_text(block)?;
            event.message_type = MessageType::Text;
        }
        // Contentless envelopes (Hermes `_CONTENTLESS_KINDS`, `adapter.py:97`) carry no user
        // utterance; skipping avoids starting a blank turn.
        "reaction" | "system" | "unsupported" | "unknown" => return None,
        _ => return None,
    }

    if event.text.trim().is_empty() && event.media_urls.is_empty() {
        return None;
    }
    Some(event)
}

fn trimmed_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn declared_file_size(block: &Value) -> Option<u64> {
    match block.get("file_size")? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn inbound_media_cap(kind: &str) -> usize {
    match kind {
        "image" => MAX_IMAGE_BYTES,
        "video" => MAX_VIDEO_BYTES,
        "audio" | "voice" => MAX_AUDIO_BYTES,
        "document" => MAX_DOCUMENT_BYTES,
        "sticker" => MAX_STICKER_BYTES,
        _ => MAX_DOCUMENT_BYTES,
    }
}

fn media_cap_for_mime(mime: Option<&str>) -> usize {
    let mime = mime.unwrap_or_default().to_ascii_lowercase();
    if mime.starts_with("image/") {
        MAX_IMAGE_BYTES
    } else if mime.starts_with("video/") {
        MAX_VIDEO_BYTES
    } else if mime.starts_with("audio/") {
        MAX_AUDIO_BYTES
    } else {
        MAX_DOCUMENT_BYTES
    }
}

/// `button_reply` / `list_reply` require both a non-empty id and title
/// (`_interactive_inner`, `adapter.py:112-116`). Returns `(id, title, interactive_type)`.
fn interactive_selection(interactive: &Value) -> Option<(&str, &str, &str)> {
    for key in ["button_reply", "list_reply"] {
        let Some(reply) = interactive.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(id) = trimmed_str(reply.get("id")) else {
            continue;
        };
        let Some(title) = trimmed_str(reply.get("title")) else {
            continue;
        };
        let selection_type = trimmed_str(interactive.get("type")).unwrap_or(key);
        return Some((id, title, selection_type));
    }
    None
}

/// Flow/NFM replies arrive as opaque JSON from WhatsApp Flows; render whatever readable text the
/// payload carries instead of panicking or dropping a valid response.
fn flow_reply_text(interactive: &Value) -> Option<String> {
    for key in ["nfm_reply", "flow_response"] {
        let Some(node) = interactive.get(key) else {
            continue;
        };
        if let Some(text) = node.as_str().map(str::trim).filter(|text| !text.is_empty()) {
            return Some(text.to_string());
        }
        if let Some(object) = node.as_object() {
            for field in ["response_json", "response", "body", "text", "title", "name"] {
                let Some(value) = object.get(field) else {
                    continue;
                };
                if let Some(text) = value.as_str() {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                } else if !value.is_null() {
                    return Some(value.to_string());
                }
            }
            if !object.is_empty() {
                return Some(Value::Object(object.clone()).to_string());
            }
        }
        if !node.is_null() && !node.is_object() {
            return Some(node.to_string());
        }
    }
    None
}

fn coordinate_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
        _ => None,
    }
}

fn location_text(block: &Value) -> Option<String> {
    let name = trimmed_str(block.get("name"));
    let address = trimmed_str(block.get("address"));
    let url = trimmed_str(block.get("url"));
    let latitude = coordinate_text(block.get("latitude"));
    let longitude = coordinate_text(block.get("longitude"));
    let mut lines = Vec::new();
    if let Some(name) = name {
        lines.push(format!("Name: {name}"));
    }
    if let Some(address) = address {
        lines.push(format!("Address: {address}"));
    }
    match (&latitude, &longitude) {
        (Some(latitude), Some(longitude)) => {
            lines.push(format!("Location: {latitude}, {longitude}"));
        }
        (Some(latitude), None) => lines.push(format!("Latitude: {latitude}")),
        (None, Some(longitude)) => lines.push(format!("Longitude: {longitude}")),
        (None, None) => {}
    }
    if let Some(url) = url {
        lines.push(format!("URL: {url}"));
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn contacts_text(block: &Value) -> Option<String> {
    let contacts = block.as_array()?;
    let mut rendered = Vec::new();
    for contact in contacts {
        let Some(contact) = contact.as_object() else {
            continue;
        };
        let mut lines = Vec::new();
        let name = contact
            .get("name")
            .and_then(Value::as_object)
            .and_then(|name| {
                trimmed_str(name.get("formatted_name"))
                    .map(str::to_string)
                    .or_else(|| {
                        let first = trimmed_str(name.get("first_name")).unwrap_or("");
                        let last = trimmed_str(name.get("last_name")).unwrap_or("");
                        let joined = format!("{first} {last}").trim().to_string();
                        if joined.is_empty() {
                            None
                        } else {
                            Some(joined)
                        }
                    })
            });
        if let Some(name) = name {
            lines.push(format!("Name: {name}"));
        }
        if let Some(org) = contact.get("org").and_then(Value::as_object) {
            if let Some(company) = trimmed_str(org.get("company")) {
                lines.push(format!("Company: {company}"));
            }
            if let Some(org_title) = trimmed_str(org.get("title")) {
                lines.push(format!("Title: {org_title}"));
            }
        }
        if let Some(phones) = contact.get("phones").and_then(Value::as_array) {
            for phone in phones {
                let Some(phone) = phone.as_object() else {
                    continue;
                };
                let number =
                    trimmed_str(phone.get("phone")).or_else(|| trimmed_str(phone.get("wa_id")));
                if let Some(number) = number {
                    match trimmed_str(phone.get("type")) {
                        Some(kind) => lines.push(format!("Phone ({kind}): {number}")),
                        None => lines.push(format!("Phone: {number}")),
                    }
                }
            }
        }
        if let Some(emails) = contact.get("emails").and_then(Value::as_array) {
            for email in emails {
                let Some(email) = email.as_object() else {
                    continue;
                };
                if let Some(address) = trimmed_str(email.get("email")) {
                    match trimmed_str(email.get("type")) {
                        Some(kind) => lines.push(format!("Email ({kind}): {address}")),
                        None => lines.push(format!("Email: {address}")),
                    }
                }
            }
        }
        if !lines.is_empty() {
            rendered.push(lines.join("\n"));
        }
    }
    if rendered.is_empty() {
        None
    } else {
        Some(rendered.join("\n\n"))
    }
}

struct Failure {
    message: String,
    kind: &'static str,
    retryable: bool,
    retry_after: Option<f64>,
}

impl Failure {
    fn transient(message: String) -> Self {
        Self {
            message,
            kind: "transient",
            retryable: true,
            retry_after: None,
        }
    }

    /// Render this failure as a [`SendResult`], carrying the retry hint when it is worth retrying.
    fn into_result(self) -> SendResult {
        let mut result = SendResult::failed(self.message, Some(self.kind));
        if self.retryable {
            result = result.retryable(self.retry_after);
        }
        result
    }
}

fn classify_failure(status: u16, body: &Value, retry_after: Option<f64>) -> Failure {
    let error = body.get("error");
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("graph api error")
        .to_string();
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64);
    let rendered = match code {
        Some(code) => format!("graph error {code} (HTTP {status}): {message}"),
        None => format!("HTTP {status}: {message}"),
    };
    // Meta's documented throttling codes: 130429, 131048, 131056.
    let throttled = matches!(code, Some(130429 | 131048 | 131056));
    let (kind, retryable) = match status {
        429 => ("rate_limited", true),
        401 | 403 => ("forbidden", false),
        404 => ("not_found", false),
        400 if throttled => ("rate_limited", true),
        400 if matches!(code, Some(131009 | 100)) => ("bad_format", false),
        500..=599 => ("transient", true),
        _ if throttled => ("rate_limited", true),
        _ => ("unknown", false),
    };
    Failure {
        message: rendered,
        kind,
        retryable,
        retry_after,
    }
}

#[async_trait]
impl PlatformAdapter for WhatsAppCloudAdapter {
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        // The Graph API has no cheap "who am I" call for Cloud API tokens that is always permitted;
        // connectivity is proven by the first send, and the webhook is proven by its handshake.
        !self.access_token.trim().is_empty() && !self.phone_number_id.trim().is_empty()
    }

    async fn disconnect(&mut self) {
        if let Ok(mut map) = self.last_inbound.lock() {
            map.clear();
        }
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        if content.trim().is_empty() {
            // The reference adapter treats a blank reply as "nothing to say", not as an error.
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

        let chunks = truncate_message(content, MAX_MESSAGE_LENGTH, codepoint_len);
        let mut ids: Vec<String> = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let mut payload = Self::outbound_payload(
                chat_id,
                "text",
                json!({"body": chunk, "preview_url": true}),
            );
            if index == 0
                && let Some(reply_to) = reply_to
            {
                payload["context"] = json!({"message_id": reply_to});
            }
            match self.post_messages(&payload).await {
                Ok(messages) => {
                    if let Some(id) = messages
                        .first()
                        .and_then(|message| message.get("id"))
                        .and_then(Value::as_str)
                    {
                        ids.push(id.to_string());
                    }
                }
                Err(failure) => {
                    let mut result = SendResult::failed(failure.message, Some(failure.kind));
                    result.continuation_message_ids = ids;
                    if failure.retryable {
                        result = result.retryable(failure.retry_after);
                    }
                    return result;
                }
            }
        }

        match ids.last() {
            Some(last) => SendResult::ok_split(last.clone(), ids),
            None => SendResult {
                success: true,
                message_id: None,
                error: None,
                raw_response: None,
                retryable: false,
                retry_after: None,
                continuation_message_ids: Vec::new(),
                error_kind: None,
            },
        }
    }

    /// Meta couples "mark read" and "typing" into one call, and both need the wamid of the message
    /// being answered. Best effort: the main reply path is never blocked by this.
    async fn send_typing(&self, chat_id: &str, _metadata: Option<Value>) {
        let wamid = self
            .last_inbound
            .lock()
            .ok()
            .and_then(|map| map.get(chat_id).cloned());
        let Some(wamid) = wamid else {
            return;
        };
        let payload = json!({
            "messaging_product": "whatsapp",
            "status": "read",
            "message_id": wamid,
            "typing_indicator": {"type": "text"},
        });
        let request = crate::transport::HttpRequest::json(self.graph_url("messages"), &payload)
            .bearer(&self.access_token);
        let _ = self.transport.execute(request).await;
    }

    async fn send_image(
        &self,
        chat_id: &str,
        url: &str,
        caption: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return SendResult::failed(
                "whatsapp_cloud sends images by public link; uploading a local file needs multipart, which the shared transport does not expose",
                Some("bad_format"),
            );
        }
        let mut block = json!({"link": url});
        if let Some(caption) = caption {
            block["caption"] = json!(caption);
        }
        let payload = Self::outbound_payload(chat_id, "image", block);
        match self.post_messages(&payload).await {
            Ok(messages) => {
                let id = messages
                    .first()
                    .and_then(|message| message.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                SendResult::ok(id)
            }
            Err(failure) => {
                let mut result = SendResult::failed(failure.message, Some(failure.kind));
                if failure.retryable {
                    result = result.retryable(failure.retry_after);
                }
                result
            }
        }
    }

    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        // The Cloud API has no chat-info endpoint; the profile name arrives on the webhook.
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: "dm".to_string(),
        }
    }

    /// Cloud API interactive messages are implemented through `type=interactive`.
    fn supports_cards(&self) -> bool {
        true
    }

    /// Send a WhatsApp Cloud interactive payload as a card (`interactive` object with `type`,
    /// `body` and `action`). The payload is validated and posted through
    /// [`WhatsAppCloudAdapter::send_interactive`]; invalid shapes or limits are refused locally
    /// with `bad_format` / `too_long`.
    async fn send_card(&self, chat_id: &str, card: &Value) -> SendResult {
        self.send_interactive(chat_id, card, None).await
    }

    /// Uploads are implemented: one attachment per message, capped per kind by Meta.
    fn supports_media(&self) -> bool {
        true
    }

    /// Send one attachment, following the reference's upload-then-send flow step for step.
    ///
    /// - [`MediaSource::Bytes`]: `POST /{phone-number-id}/media` as `multipart/form-data`
    ///   (`adapter.py:528-551`), read `id` off the answer, then `POST /{phone-number-id}/messages`
    ///   with `{"id": <media id>}` (`adapter.py:564`).
    /// - [`MediaSource::Url`]: no upload at all — one `POST /messages` with `{"link": <url>}` and
    ///   Meta fetches the public URL itself (`adapter.py:584-590`).
    ///
    /// The block's extra keys are the reference's rules (`adapter.py:565-568`): `caption` on
    /// image/video/document only (never on audio — Meta rejects the field there), `filename` on
    /// documents only. `reply_to` adds `context.message_id` (`adapter.py:357-363`).
    ///
    /// Refusals happen before the wire is touched: empty bytes are `bad_format`, bytes over the
    /// kind's Meta cap ([`MAX_IMAGE_BYTES`] / [`MAX_VIDEO_BYTES`] / [`MAX_AUDIO_BYTES`] /
    /// [`MAX_DOCUMENT_BYTES`], `adapter.py:70-75` and `adapter.py:534-536`) are `too_long`, and a
    /// non-HTTP URL is `bad_format` because there is no local path to upload in its place. A
    /// failed upload ends the send there — nothing half-referenced is ever posted — and a failed
    /// send is surfaced with its own classification; only `messages[0].id` counts as delivered.
    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        let kind = media_kind_name(media.kind);
        let caption = media
            .caption
            .as_deref()
            .filter(|caption| !caption.is_empty())
            .filter(|_| media_kind_takes_caption(media.kind));

        match &media.source {
            MediaSource::Bytes(bytes) => {
                if bytes.is_empty() {
                    return SendResult::failed(
                        "refusing to upload empty media bytes",
                        Some("bad_format"),
                    );
                }
                let cap = media_size_cap(media.kind);
                if bytes.len() > cap {
                    return SendResult::failed(
                        format!(
                            "whatsapp_cloud {kind} upload is {} bytes; Meta's cap is {cap} bytes",
                            bytes.len()
                        ),
                        Some("too_long"),
                    );
                }

                let (default_name, default_mime) = default_media_file(media.kind);
                let filename = media
                    .filename
                    .as_deref()
                    .map(sanitize_part_token)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| default_name.to_string());
                let mime = media
                    .mime
                    .as_deref()
                    .map(sanitize_part_token)
                    .filter(|mime| mime.contains('/'))
                    .unwrap_or_else(|| default_mime.to_string());

                // Step 1: the upload is a hard prerequisite. Its failure ends the send here.
                let media_id = match self.upload_media(&filename, &mime, bytes).await {
                    Ok(media_id) => media_id,
                    Err(failure) => return *failure,
                };

                // Step 2: the message that references the uploaded id.
                let mut block = json!({ "id": media_id });
                if let Some(caption) = caption {
                    block["caption"] = json!(caption);
                }
                if media.kind == MediaKind::Document {
                    block["filename"] = json!(filename);
                }
                self.post_media(&Self::media_payload(chat_id, kind, block, reply_to))
                    .await
            }
            MediaSource::Url(url) => {
                let url = url.trim();
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    return SendResult::failed(
                        format!(
                            "whatsapp_cloud sends media by public link; `{url}` is not an http(s) \
                             URL and this adapter cannot upload it"
                        ),
                        Some("bad_format"),
                    );
                }
                let mut block = json!({ "link": url });
                if let Some(caption) = caption {
                    block["caption"] = json!(caption);
                }
                if media.kind == MediaKind::Document
                    && let Some(filename) = media
                        .filename
                        .as_deref()
                        .map(sanitize_part_token)
                        .filter(|name| !name.is_empty())
                {
                    block["filename"] = json!(filename);
                }
                self.post_media(&Self::media_payload(chat_id, kind, block, reply_to))
                    .await
            }
        }
    }
}

/// The Graph `type` / block key Meta expects for a media kind (`adapter.py:99-104`).
fn media_kind_name(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
        MediaKind::Document => "document",
    }
}

/// Whether a caption may ride along with this kind. The reference lists exactly these three
/// (`adapter.py:565`); audio has no caption field on the Cloud API.
fn media_kind_takes_caption(kind: MediaKind) -> bool {
    matches!(
        kind,
        MediaKind::Image | MediaKind::Video | MediaKind::Document
    )
}

/// Meta's hard per-kind upload cap (`_MEDIA_SIZE_LIMITS`, `adapter.py:70-75`).
fn media_size_cap(kind: MediaKind) -> usize {
    match kind {
        MediaKind::Image => MAX_IMAGE_BYTES,
        MediaKind::Video => MAX_VIDEO_BYTES,
        MediaKind::Audio => MAX_AUDIO_BYTES,
        MediaKind::Document => MAX_DOCUMENT_BYTES,
    }
}

/// Filename and content type used when the caller labels neither.
///
/// The reference guesses the mime from the path's extension and falls back to `_DEFAULT_MIME`
/// (`adapter.py:77-80`, `adapter.py:537`); held bytes have no path, so those defaults are what
/// remains. The filename is only ever read by Meta for documents, but every upload part needs
/// one to be well formed.
fn default_media_file(kind: MediaKind) -> (&'static str, &'static str) {
    match kind {
        MediaKind::Image => ("image.jpg", "image/jpeg"),
        MediaKind::Video => ("video.mp4", "video/mp4"),
        MediaKind::Audio => ("audio.mp3", "audio/mpeg"),
        MediaKind::Document => ("attachment.bin", "application/octet-stream"),
    }
}

/// Write downloaded inbound media to a unique temp file the host media fetcher allowlists.
fn write_media_temp_file(media_id: &str, bytes: &[u8]) -> Result<PathBuf, SendResult> {
    let safe_id: String = media_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .take(64)
        .collect();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    for _ in 0..3 {
        let sequence = MEDIA_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "vikram-whatsapp-cloud-{}-{nanos}-{sequence}-{safe_id}.bin",
            std::process::id()
        );
        let path = std::env::temp_dir().join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes) {
                    let _ = std::fs::remove_file(&path);
                    return Err(SendResult::failed(
                        format!("whatsapp_cloud media cache write failed: {error}"),
                        Some("unknown"),
                    ));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(SendResult::failed(
                    format!("whatsapp_cloud media cache write failed: {error}"),
                    Some("unknown"),
                ));
            }
        }
    }
    Err(SendResult::failed(
        "could not pick an unused whatsapp_cloud media temp name",
        Some("unknown"),
    ))
}

/// A fresh `multipart/form-data` boundary for one upload.
///
/// The delimiter must not occur inside the parts, so it mixes the clock with a process counter
/// rather than being a constant. The clock read cannot fail an upload: an unavailable or
/// pre-epoch system clock contributes a zero nonce and the counter still makes the token unique.
fn multipart_boundary() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    format!("----VIKRAMFormBoundary{nanos:016x}{seq:08x}")
}

/// Encode the body `POST /media` expects, CRLF-framed per RFC 7578.
///
/// Field order and shapes are the reference's `files=` mapping (`adapter.py:540`): `file` with the
/// filename and content type attached to the part, then the plain `messaging_product` and `type`
/// fields — `type` carrying the content type, which is what Meta documents for this endpoint.
/// Nothing here can fail (every part is bytes), so the caller never has to invent a body.
fn encode_media_multipart(boundary: &str, filename: &str, mime: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + filename.len() + mime.len() + 512);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n");
    for (name, value) in [("messaging_product", "whatsapp"), ("type", mime)] {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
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

/// HMAC-SHA-256 over `message`, hex encoded. The hash lives in `pairing::sha256`; this only adds
/// the HMAC construction.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{HttpMethod, HttpRequest, HttpResponse, Transport, TransportError};
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::Arc;

    struct MockTransport {
        requests: Mutex<Vec<HttpRequest>>,
        responses: Mutex<VecDeque<HttpResponse>>,
        bytes: Mutex<VecDeque<Vec<u8>>>,
    }

    impl MockTransport {
        fn new(responses: Vec<HttpResponse>) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
                bytes: Mutex::new(VecDeque::new()),
            })
        }

        fn push_bytes(&self, bytes: Vec<u8>) {
            self.bytes.lock().unwrap().push_back(bytes);
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| TransportError::Request("no scripted response".into()))
        }

        async fn execute_bytes(
            &self,
            request: HttpRequest,
            _max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            self.requests.lock().unwrap().push(request);
            self.bytes
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| TransportError::Request("no scripted bytes".into()))
        }
    }

    fn adapter(responses: Vec<HttpResponse>) -> (WhatsAppCloudAdapter, Arc<MockTransport>) {
        let mock = MockTransport::new(responses);
        let adapter =
            WhatsAppCloudAdapter::new(Arc::clone(&mock) as SharedTransport, "token", "phone-id");
        (adapter, mock)
    }

    fn ok_with_id(id: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: json!({"messages": [{"id": id}]}).to_string(),
            retry_after: None,
        }
    }

    fn body_of(request: &HttpRequest) -> Value {
        serde_json::from_slice(request.body.as_ref().expect("body")).expect("json")
    }

    fn raw_body(request: &HttpRequest) -> &[u8] {
        request.body.as_deref().unwrap_or_default()
    }

    fn text_body(request: &HttpRequest) -> String {
        String::from_utf8_lossy(raw_body(request)).into_owned()
    }

    fn header<'a>(request: &'a HttpRequest, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn boundary_of(request: &HttpRequest) -> String {
        header(request, "Content-Type")
            .and_then(|value| value.strip_prefix("multipart/form-data; boundary="))
            .unwrap_or_default()
            .to_string()
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    fn upload_ok(id: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: json!({ "id": id }).to_string(),
            retry_after: None,
        }
    }

    fn error_body(code: i64, message: &str) -> String {
        json!({"error": {"code": code, "message": message, "type": "OAuthException"}}).to_string()
    }

    fn bytes_media(kind: MediaKind, bytes: &[u8]) -> OutboundMedia {
        OutboundMedia::new(kind, MediaSource::Bytes(bytes.to_vec()))
    }

    #[tokio::test]
    async fn send_builds_the_graph_envelope_and_quotes_the_first_chunk() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.1")]);
        let result = adapter
            .send("15551234567", "hello", Some("wamid.0"), None)
            .await;
        assert!(result.success);
        assert_eq!(result.message_id.as_deref(), Some("wamid.1"));
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://graph.facebook.com/v21.0/phone-id/messages"
        );
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer token")
        );
        let body = body_of(&requests[0]);
        assert_eq!(body["to"], "15551234567");
        assert_eq!(body["type"], "text");
        assert_eq!(body["text"]["body"], "hello");
        assert_eq!(body["context"]["message_id"], "wamid.0");
    }

    #[tokio::test]
    async fn a_long_answer_is_chunked_and_quoted_once() {
        let content = "x".repeat(5000);
        let (adapter, mock) = adapter(vec![ok_with_id("a"), ok_with_id("b")]);
        let result = adapter.send("1", &content, Some("wamid.0"), None).await;
        assert!(result.success);
        assert_eq!(result.continuation_message_ids, vec!["a", "b"]);
        assert_eq!(result.message_id.as_deref(), Some("b"));
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let first = body_of(&requests[0]);
        let second = body_of(&requests[1]);
        assert!(first["text"]["body"].as_str().unwrap().len() <= MAX_MESSAGE_LENGTH);
        assert!(second["text"]["body"].as_str().unwrap().len() <= MAX_MESSAGE_LENGTH);
        assert_eq!(first["context"]["message_id"], "wamid.0");
        assert!(
            second.get("context").is_none(),
            "only the first chunk quotes"
        );
    }

    #[tokio::test]
    async fn a_blank_reply_sends_nothing_and_is_not_an_error() {
        let (adapter, mock) = adapter(vec![]);
        let result = adapter.send("1", "   ", None, None).await;
        assert!(result.success);
        assert!(result.message_id.is_none());
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn throttling_is_retryable_with_the_server_delay() {
        let (adapter, _) = adapter(vec![HttpResponse {
            status: 429,
            body: json!({"error": {"code": 130429, "message": "rate limited"}}).to_string(),
            retry_after: Some(7.0),
        }]);
        let result = adapter.send("1", "hi", None, None).await;
        assert!(!result.success);
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(7.0));
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
    }

    #[tokio::test]
    async fn an_auth_failure_is_forbidden_and_not_retryable() {
        let (adapter, _) = adapter(vec![HttpResponse {
            status: 401,
            body: json!({"error": {"code": 190, "message": "bad token"}}).to_string(),
            retry_after: None,
        }]);
        let result = adapter.send("1", "hi", None, None).await;
        assert!(!result.success);
        assert!(!result.retryable);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
    }

    #[test]
    fn the_webhook_handshake_requires_the_configured_token() {
        let (adapter, _) = adapter(vec![]);
        assert!(adapter.verify_webhook("subscribe", "t", "c").is_err());
        let adapter = adapter.with_webhook_secrets("secret", "verify-me");
        assert_eq!(
            adapter
                .verify_webhook("subscribe", "verify-me", "challenge")
                .unwrap(),
            "challenge"
        );
        assert!(adapter.verify_webhook("subscribe", "wrong", "c").is_err());
        assert!(
            adapter
                .verify_webhook("unsubscribe", "verify-me", "c")
                .is_err()
        );
    }

    #[test]
    fn the_signature_requires_the_exact_body_and_secret() {
        let (adapter, _) = adapter(vec![]);
        let adapter = adapter.with_webhook_secrets("secret", "v");
        let body = br#"{"entry":[]}"#;
        let good = format!("sha256={}", hmac_sha256_hex(b"secret", body));
        assert!(adapter.verify_signature(body, &good));
        assert!(!adapter.verify_signature(br#"{"entry":[1]}"#, &good));
        assert!(!adapter.verify_signature(body, "sha256=deadbeef"));
        assert!(!adapter.verify_signature(body, &good.replace("sha256=", "")));
    }

    #[test]
    fn a_text_webhook_becomes_an_event_with_the_sender_and_id() {
        let (adapter, _) = adapter(vec![]);
        let body = json!({
            "entry": [{"changes": [{"value": {
                "contacts": [{"profile": {"name": "Asha"}}],
                "messages": [{
                    "from": "15551234567",
                    "id": "wamid.ABC",
                    "timestamp": "1700000000",
                    "type": "text",
                    "text": {"body": "hello there"}
                }]
            }}]}]
        })
        .to_string();
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "hello there");
        assert_eq!(event.source.chat_id, "15551234567");
        assert_eq!(event.source.chat_type, "dm");
        assert_eq!(event.user_id.as_deref(), Some("15551234567"));
        assert_eq!(event.user_name.as_deref(), Some("Asha"));
        assert_eq!(event.message_id.as_deref(), Some("wamid.ABC"));
        assert_eq!(event.message_type, MessageType::Text);
    }

    #[test]
    fn an_image_webhook_keeps_the_media_and_the_quoted_id() {
        let (adapter, _) = adapter(vec![]);
        let body = json!({
            "entry": [{"changes": [{"value": {"messages": [{
                "from": "1",
                "id": "wamid.IMG",
                "type": "image",
                "context": {"id": "wamid.QUOTED"},
                "image": {"id": "media-123", "mime_type": "image/jpeg", "caption": "look"}
            }]}}]}]
        })
        .to_string();
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "look");
        assert_eq!(event.message_type, MessageType::Photo);
        assert_eq!(event.media_urls, vec!["media-123"]);
        assert_eq!(event.media_types, vec!["image/jpeg"]);
        assert_eq!(event.reply_to_message_id.as_deref(), Some("wamid.QUOTED"));
    }

    #[test]
    fn media_metadata_stays_index_parallel_and_needs_a_fetchable_id() {
        // `media_types`/`media_filenames` are parallel to `media_urls`: a missing field pads
        // with `""`, and a block with no media id contributes nothing at all.
        let (adapter, _) = adapter(vec![]);
        let body = json!({
            "entry": [{"changes": [{"value": {"messages": [{
                "from": "1",
                "id": "wamid.DOC",
                "type": "document",
                "document": {"id": "media-9", "caption": "doc"}
            }]}}]}]
        })
        .to_string();
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].media_urls, vec!["media-9"]);
        assert_eq!(events[0].media_types, vec![""]);
        assert_eq!(events[0].media_filenames, vec![""]);
    }

    #[test]
    fn status_callbacks_produce_no_events() {
        let (adapter, _) = adapter(vec![]);
        let body = json!({
            "entry": [{"changes": [{"value": {"statuses": [{"id": "wamid.X", "status": "read"}]}}]}]
        })
        .to_string();
        assert!(adapter.parse_webhook(&body).unwrap().is_empty());
    }

    // ----- outbound media (`supports_media` / `send_media`) -----

    #[test]
    fn media_is_supported() {
        let (adapter, _) = adapter(vec![]);
        assert!(adapter.supports_media());
    }

    #[tokio::test]
    async fn every_kind_uploads_multipart_then_sends_the_media_id() {
        for (kind, kind_name, filename, mime) in [
            (MediaKind::Image, "image", "photo.jpg", "image/jpeg"),
            (MediaKind::Video, "video", "clip.mp4", "video/mp4"),
            (MediaKind::Audio, "audio", "note.mp3", "audio/mpeg"),
            (
                MediaKind::Document,
                "document",
                "report.pdf",
                "application/pdf",
            ),
        ] {
            let (adapter, mock) = adapter(vec![upload_ok("media-9"), ok_with_id("wamid.9")]);
            let media = bytes_media(kind, b"-bytes-")
                .with_filename(filename)
                .with_mime(mime);
            let result = adapter.send_media("15551234567", &media, None).await;
            assert!(result.success, "{kind_name}: {:?}", result.error);
            assert_eq!(result.message_id.as_deref(), Some("wamid.9"));

            let requests = mock.requests();
            assert_eq!(requests.len(), 2, "{kind_name}: one upload, then one send");

            // 1. `POST /{phone}/media`, multipart, bearing the token.
            let upload = &requests[0];
            assert_eq!(upload.method, HttpMethod::Post);
            assert_eq!(
                upload.url,
                "https://graph.facebook.com/v21.0/phone-id/media"
            );
            assert_eq!(header(upload, "Authorization"), Some("Bearer token"));
            let boundary = boundary_of(upload);
            assert!(!boundary.is_empty(), "{kind_name}: boundary is declared");
            assert_eq!(
                header(upload, "Content-Type"),
                Some(format!("multipart/form-data; boundary={boundary}").as_str())
            );

            let body = text_body(upload);
            assert!(body.starts_with(&format!("--{boundary}\r\n")), "{body}");
            assert!(
                body.contains(&format!(
                    "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
                     Content-Type: {mime}\r\n\r\n"
                )),
                "{kind_name}: the file part carries the filename and content type: {body}"
            );
            assert!(
                body.contains(
                    "Content-Disposition: form-data; name=\"messaging_product\"\r\n\r\nwhatsapp\r\n"
                ),
                "{kind_name}: {body}"
            );
            assert!(
                body.contains(&format!(
                    "Content-Disposition: form-data; name=\"type\"\r\n\r\n{mime}\r\n"
                )),
                "{kind_name}: Meta's upload `type` field is the content type: {body}"
            );
            assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
            assert!(
                contains_bytes(raw_body(upload), b"-bytes-"),
                "{kind_name}: the raw bytes travel inside the file part"
            );

            // 2. `POST /{phone}/messages` with `type` = the media kind and `{kind: {id}}`.
            let send = &requests[1];
            assert_eq!(
                send.url,
                "https://graph.facebook.com/v21.0/phone-id/messages"
            );
            let payload = body_of(send);
            assert_eq!(payload["messaging_product"], "whatsapp");
            assert_eq!(payload["to"], "15551234567");
            assert_eq!(payload["type"], kind_name);
            assert_eq!(payload[kind_name]["id"], "media-9");
        }
    }

    #[tokio::test]
    async fn a_caption_and_a_quote_ride_on_an_image_send() {
        let (adapter, mock) = adapter(vec![upload_ok("media-1"), ok_with_id("wamid.1")]);
        let media = bytes_media(MediaKind::Image, b"png-bytes").with_caption("a chart");
        let result = adapter.send_media("1", &media, Some("wamid.0")).await;
        assert!(result.success);
        let requests = mock.requests();
        let payload = body_of(&requests[1]);
        assert_eq!(payload["type"], "image");
        assert_eq!(payload["image"]["id"], "media-1");
        assert_eq!(payload["image"]["caption"], "a chart");
        assert_eq!(payload["context"]["message_id"], "wamid.0");
        assert!(
            payload["image"].get("filename").is_none(),
            "filename is document-only: {payload}"
        );
    }

    #[tokio::test]
    async fn audio_never_carries_a_caption() {
        let (adapter, mock) = adapter(vec![upload_ok("media-a"), ok_with_id("wamid.a")]);
        let media = bytes_media(MediaKind::Audio, b"mp3")
            .with_caption("ignored")
            .with_filename("note.mp3");
        let result = adapter.send_media("1", &media, None).await;
        assert!(result.success);
        let payload = body_of(&mock.requests()[1]);
        assert_eq!(payload["type"], "audio");
        assert!(
            payload["audio"].get("caption").is_none(),
            "audio takes no caption: {payload}"
        );
        assert!(payload["audio"].get("filename").is_none(), "{payload}");
    }

    #[tokio::test]
    async fn a_document_carries_its_filename_on_the_wire_and_in_the_message() {
        let (adapter, mock) = adapter(vec![upload_ok("media-d"), ok_with_id("wamid.d")]);
        let media = bytes_media(MediaKind::Document, b"pdf")
            .with_filename("quarterly report.pdf")
            .with_mime("application/pdf")
            .with_caption("Q3");
        let result = adapter.send_media("1", &media, None).await;
        assert!(result.success);
        let requests = mock.requests();
        assert!(
            text_body(&requests[0]).contains("filename=\"quarterly report.pdf\""),
            "{}",
            text_body(&requests[0])
        );
        let payload = body_of(&requests[1]);
        assert_eq!(payload["document"]["filename"], "quarterly report.pdf");
        assert_eq!(payload["document"]["caption"], "Q3");
    }

    #[tokio::test]
    async fn url_media_is_sent_as_a_link_without_an_upload() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.u")]);
        let media =
            OutboundMedia::image_url("https://cdn.example.test/a.png").with_caption("remote");
        let result = adapter.send_media("1", &media, Some("wamid.0")).await;
        assert!(result.success);
        assert_eq!(result.message_id.as_deref(), Some("wamid.u"));
        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            1,
            "a link send is one call — Meta fetches the URL"
        );
        assert_eq!(
            requests[0].url,
            "https://graph.facebook.com/v21.0/phone-id/messages"
        );
        let payload = body_of(&requests[0]);
        assert_eq!(payload["type"], "image");
        assert_eq!(payload["image"]["link"], "https://cdn.example.test/a.png");
        assert_eq!(payload["image"]["caption"], "remote");
        assert_eq!(payload["context"]["message_id"], "wamid.0");
        assert!(payload["image"].get("id").is_none(), "{payload}");
    }

    #[tokio::test]
    async fn link_media_follows_the_same_caption_and_filename_rules() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.a"), ok_with_id("wamid.d")]);

        let audio = OutboundMedia::new(
            MediaKind::Audio,
            MediaSource::Url("https://cdn.example.test/a.mp3".into()),
        )
        .with_caption("ignored")
        .with_filename("a.mp3");
        assert!(adapter.send_media("1", &audio, None).await.success);

        let document = OutboundMedia::new(
            MediaKind::Document,
            MediaSource::Url("https://cdn.example.test/r.pdf".into()),
        )
        .with_filename("r.pdf");
        assert!(adapter.send_media("1", &document, None).await.success);

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let audio_payload = body_of(&requests[0]);
        assert_eq!(audio_payload["type"], "audio");
        assert!(audio_payload["audio"].get("caption").is_none());
        assert!(audio_payload["audio"].get("filename").is_none());

        let document_payload = body_of(&requests[1]);
        assert_eq!(document_payload["type"], "document");
        assert_eq!(document_payload["document"]["filename"], "r.pdf");
        assert!(document_payload["document"].get("caption").is_none());
    }

    #[tokio::test]
    async fn a_failed_upload_never_reaches_the_send() {
        let (adapter, mock) = adapter(vec![HttpResponse {
            status: 500,
            body: error_body(2, "upload exploded"),
            retry_after: None,
        }]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Image, b"png"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("upload exploded"),
            "{:?}",
            result.error
        );
        assert_eq!(
            mock.requests().len(),
            1,
            "the send must not happen after a failed upload"
        );
    }

    #[tokio::test]
    async fn a_failed_send_after_the_upload_is_surfaced() {
        let (adapter, mock) = adapter(vec![
            upload_ok("media-1"),
            HttpResponse {
                status: 400,
                body: error_body(100, "Invalid parameter"),
                retry_after: None,
            },
        ]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Image, b"png"), None)
            .await;
        assert!(!result.success);
        assert!(result.message_id.is_none());
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert_eq!(
            result.error.as_deref(),
            Some("graph error 100 (HTTP 400): Invalid parameter")
        );
        assert_eq!(mock.requests().len(), 2, "upload then the refused send");
    }

    #[tokio::test]
    async fn a_graph_error_envelope_on_the_upload_is_surfaced() {
        let (adapter, mock) = adapter(vec![HttpResponse {
            status: 400,
            body: error_body(131009, "Unsupported file type"),
            retry_after: None,
        }]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Document, b"pdf"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert_eq!(
            result.error.as_deref(),
            Some("graph error 131009 (HTTP 400): Unsupported file type")
        );
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn media_throttling_is_retryable_with_the_server_delay() {
        let (adapter, _) = adapter(vec![
            upload_ok("media-1"),
            HttpResponse {
                status: 429,
                body: error_body(130429, "rate limited"),
                retry_after: Some(11.0),
            },
        ]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Video, b"mp4"), None)
            .await;
        assert!(!result.success);
        assert!(result.retryable);
        assert_eq!(result.retry_after, Some(11.0));
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
    }

    #[tokio::test]
    async fn http_failures_on_the_upload_map_onto_the_send_taxonomy() {
        for (status, code, expected, retryable) in [
            (403u16, 190i64, "forbidden", false),
            (404, 100, "not_found", false),
            (500, 2, "transient", true),
        ] {
            let (adapter, mock) = adapter(vec![HttpResponse {
                status,
                body: error_body(code, "nope"),
                retry_after: None,
            }]);
            let result = adapter
                .send_media("1", &bytes_media(MediaKind::Image, b"png"), None)
                .await;
            assert!(!result.success, "{status}");
            assert_eq!(result.error_kind.as_deref(), Some(expected), "{status}");
            assert_eq!(result.retryable, retryable, "{status}");
            assert_eq!(mock.requests().len(), 1, "{status}");
        }
    }

    #[tokio::test]
    async fn a_transport_failure_is_transient_and_retryable() {
        // No scripted response: the mock's transport returns a `TransportError`.
        let (adapter, _) = adapter(vec![]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Video, b"mp4"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(result.retry_after.is_none());
    }

    #[tokio::test]
    async fn each_kind_refuses_bytes_over_metas_cap_before_the_wire() {
        for (kind, cap) in [
            (MediaKind::Image, MAX_IMAGE_BYTES),
            (MediaKind::Video, MAX_VIDEO_BYTES),
            (MediaKind::Audio, MAX_AUDIO_BYTES),
            (MediaKind::Document, MAX_DOCUMENT_BYTES),
        ] {
            assert_eq!(media_size_cap(kind), cap);
            let (adapter, mock) = adapter(vec![]);
            let oversize = vec![0u8; cap + 1];
            let result = adapter
                .send_media("1", &bytes_media(kind, &oversize), None)
                .await;
            assert!(!result.success, "{kind:?}");
            assert_eq!(result.error_kind.as_deref(), Some("too_long"), "{kind:?}");
            assert!(
                mock.requests().is_empty(),
                "{kind:?}: an over-cap upload must not reach the network"
            );
        }
        assert_eq!(MAX_IMAGE_BYTES, 5 * 1024 * 1024);
        assert_eq!(MAX_VIDEO_BYTES, 16 * 1024 * 1024);
        assert_eq!(MAX_AUDIO_BYTES, 16 * 1024 * 1024);
        assert_eq!(MAX_DOCUMENT_BYTES, 100 * 1024 * 1024);
    }

    #[tokio::test]
    async fn bytes_at_the_cap_are_still_uploaded() {
        let bytes = vec![7u8; MAX_IMAGE_BYTES];
        let (adapter, mock) = adapter(vec![upload_ok("media-cap"), ok_with_id("wamid.cap")]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Image, &bytes), None)
            .await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn empty_bytes_are_refused_before_the_wire() {
        let (adapter, mock) = adapter(vec![]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Document, b""), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn a_non_http_url_is_refused_before_the_wire() {
        let (adapter, mock) = adapter(vec![]);
        let media = OutboundMedia::new(MediaKind::Image, MediaSource::Url("/tmp/a.png".into()));
        let result = adapter.send_media("1", &media, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn an_accepted_send_without_a_message_id_is_not_success() {
        let (adapter, _) = adapter(vec![
            upload_ok("media-1"),
            HttpResponse {
                status: 200,
                body: json!({"messages": []}).to_string(),
                retry_after: None,
            },
        ]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Image, b"png"), None)
            .await;
        assert!(!result.success);
        assert!(result.message_id.is_none());
        assert_eq!(result.error_kind.as_deref(), Some("unknown"));
    }

    #[tokio::test]
    async fn an_upload_without_an_id_is_a_failure_and_stops_the_send() {
        let (adapter, mock) = adapter(vec![HttpResponse {
            status: 200,
            body: json!({"id": ""}).to_string(),
            retry_after: None,
        }]);
        let result = adapter
            .send_media("1", &bytes_media(MediaKind::Image, b"png"), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("unknown"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("missing 'id'"),
            "{:?}",
            result.error
        );
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn part_headers_cannot_be_injected_from_a_filename_or_mime() {
        let (adapter, mock) = adapter(vec![upload_ok("media-1"), ok_with_id("wamid.1")]);
        let media = bytes_media(MediaKind::Document, b"pdf")
            .with_filename("a\r\nContent-Type: text/html\r\n\r\n<b>hi</b>")
            .with_mime("application/pdf\r\nX-Evil: 1");
        let result = adapter.send_media("1", &media, None).await;
        assert!(result.success, "{:?}", result.error);
        let requests = mock.requests();
        let body = text_body(&requests[0]);
        // The payload survives as text on one line; what must never appear is a line break in front
        // of it, which is what would turn it into a header of its own.
        assert!(!body.contains("\r\nX-Evil"), "{body}");
        assert!(!body.contains("\r\nContent-Type: text/html"), "{body}");
        assert!(
            body.contains("filename=\"aContent-Type: text/html<b>hi</b>\""),
            "{body}"
        );
        assert!(
            body.contains("Content-Type: application/pdfX-Evil: 1\r\n\r\n"),
            "{body}"
        );
        assert_eq!(
            body_of(&requests[1])["document"]["filename"],
            "aContent-Type: text/html<b>hi</b>"
        );
    }

    // ----- inbound interactive / rich payloads -----

    fn webhook_with_message(message: Value) -> String {
        json!({
            "entry": [{"changes": [{"value": {"messages": [message]}}]}]
        })
        .to_string()
    }

    #[test]
    fn interactive_button_reply_keeps_id_type_and_title() {
        let (adapter, _) = adapter(vec![]);
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.BTN",
            "type": "interactive",
            "interactive": {
                "type": "button_reply",
                "button_reply": {"id": "cl:42:1", "title": "  Yes please  "}
            }
        }));
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "Yes please");
        assert_eq!(event.message_type, MessageType::Text);
        assert_eq!(
            event.metadata.get("interactive_id").and_then(Value::as_str),
            Some("cl:42:1")
        );
        assert_eq!(
            event
                .metadata
                .get("interactive_type")
                .and_then(Value::as_str),
            Some("button_reply")
        );
        assert_eq!(
            event
                .metadata
                .get("interactive_title")
                .and_then(Value::as_str),
            Some("Yes please")
        );
    }

    #[test]
    fn interactive_list_reply_keeps_id_type_and_title() {
        let (adapter, _) = adapter(vec![]);
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.LIST",
            "type": "interactive",
            "interactive": {
                "type": "list_reply",
                "list_reply": {"id": "cl:7:other", "title": "Other"}
            }
        }));
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "Other");
        assert_eq!(
            event.metadata.get("interactive_id").and_then(Value::as_str),
            Some("cl:7:other")
        );
        assert_eq!(
            event
                .metadata
                .get("interactive_type")
                .and_then(Value::as_str),
            Some("list_reply")
        );
        assert_eq!(
            event
                .metadata
                .get("interactive_title")
                .and_then(Value::as_str),
            Some("Other")
        );
    }

    #[test]
    fn malformed_or_unsupported_interactive_payloads_are_skipped_without_panics() {
        let (adapter, _) = adapter(vec![]);
        let messages = [
            json!({
                "from": "1", "id": "wamid.1", "type": "interactive",
                "interactive": {"type": "button_reply", "button_reply": {"id": "x"}}
            }),
            json!({
                "from": "1", "id": "wamid.2", "type": "interactive",
                "interactive": {"type": "button_reply", "button_reply": {"title": "No id"}}
            }),
            json!({
                "from": "1", "id": "wamid.3", "type": "interactive",
                "interactive": {"type": "list_reply", "list_reply": {"id": "", "title": " "}}
            }),
            json!({
                "from": "1", "id": "wamid.4", "type": "interactive",
                "interactive": {"type": "address_message"}
            }),
            json!({
                "from": "1", "id": "wamid.5", "type": "interactive"
            }),
            json!({
                "from": "1", "id": "wamid.6", "type": "interactive",
                "interactive": {"type": "nfm_reply", "nfm_reply": {}}
            }),
        ];
        for message in messages {
            let events = adapter
                .parse_webhook(&webhook_with_message(message))
                .unwrap();
            assert!(events.is_empty());
        }
    }

    #[test]
    fn flow_replies_are_surfaced_as_readable_text() {
        let (adapter, _) = adapter(vec![]);
        let nfm = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.FLOW1",
            "type": "interactive",
            "interactive": {
                "type": "nfm_reply",
                "nfm_reply": {
                    "name": "appointment_flow",
                    "body": "Sent",
                    "response_json": "{\"date\":\"2026-01-02\"}"
                }
            }
        }));
        let events = adapter.parse_webhook(&nfm).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "{\"date\":\"2026-01-02\"}");
        assert_eq!(
            events[0]
                .metadata
                .get("interactive_type")
                .and_then(Value::as_str),
            Some("nfm_reply")
        );

        let flow = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.FLOW2",
            "type": "interactive",
            "interactive": {
                "type": "flow_response",
                "flow_response": {"body": "  booked for Friday  "}
            }
        }));
        let events = adapter.parse_webhook(&flow).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "booked for Friday");
    }

    #[test]
    fn location_becomes_readable_text() {
        let (adapter, _) = adapter(vec![]);
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.LOC",
            "type": "location",
            "location": {
                "latitude": 12.9716,
                "longitude": 77.5946,
                "name": "Cubbon Park",
                "address": "Kasturba Road, Bengaluru",
                "url": "https://maps.example.test/cubbon"
            }
        }));
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.message_type, MessageType::Text);
        assert!(event.text.contains("Cubbon Park"), "{}", event.text);
        assert!(
            event.text.contains("Kasturba Road, Bengaluru"),
            "{}",
            event.text
        );
        assert!(event.text.contains("12.9716"), "{}", event.text);
        assert!(event.text.contains("77.5946"), "{}", event.text);
    }

    #[test]
    fn contacts_become_readable_text() {
        let (adapter, _) = adapter(vec![]);
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.CONTACT",
            "type": "contacts",
            "contacts": [{
                "name": {"formatted_name": "Asha Rao"},
                "org": {"company": "Acme", "title": "Engineer"},
                "phones": [{"phone": "+91 98765 43210", "type": "mobile"}],
                "emails": [{"email": "asha@example.test", "type": "work"}]
            }]
        }));
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.message_type, MessageType::Text);
        assert!(event.text.contains("Asha Rao"), "{}", event.text);
        assert!(event.text.contains("+91 98765 43210"), "{}", event.text);
        assert!(event.text.contains("asha@example.test"), "{}", event.text);
        assert!(event.text.contains("Acme"), "{}", event.text);
    }

    #[test]
    fn contentless_kinds_are_skipped() {
        let (adapter, _) = adapter(vec![]);
        for kind in ["reaction", "system", "unsupported", "unknown"] {
            let body = webhook_with_message(json!({
                "from": "1",
                "id": format!("wamid.{kind}"),
                "type": kind,
                kind: {"body": "ignored"}
            }));
            assert!(adapter.parse_webhook(&body).unwrap().is_empty(), "{kind}");
        }
    }

    #[test]
    fn attached_audio_is_audio_while_a_voice_note_is_voice() {
        let (adapter, _) = adapter(vec![]);
        let attached = adapter
            .parse_webhook(&webhook_with_message(json!({
                "from": "1",
                "id": "wamid.AUD",
                "type": "audio",
                "audio": {"id": "media-a", "voice": false, "mime_type": "audio/mpeg"}
            })))
            .unwrap();
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].message_type, MessageType::Audio);

        let voice = adapter
            .parse_webhook(&webhook_with_message(json!({
                "from": "1",
                "id": "wamid.VOICE",
                "type": "audio",
                "audio": {"id": "media-v", "voice": true, "mime_type": "audio/ogg"}
            })))
            .unwrap();
        assert_eq!(voice.len(), 1);
        assert_eq!(voice[0].message_type, MessageType::Voice);
    }

    #[test]
    fn declared_media_file_size_over_the_cap_is_rejected() {
        let (adapter, _) = adapter(vec![]);
        let oversize = (MAX_IMAGE_BYTES + 1) as u64;
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.BIG",
            "type": "image",
            "image": {"id": "media-big", "caption": "too big", "file_size": oversize}
        }));
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "too big");
        assert!(event.media_urls.is_empty());
        assert_eq!(
            event.metadata.get("media_rejected").and_then(Value::as_str),
            Some("too_large")
        );
        assert_eq!(
            event
                .metadata
                .get("media_file_size")
                .and_then(Value::as_u64),
            Some(oversize)
        );

        let uncaptioned = adapter
            .parse_webhook(&webhook_with_message(json!({
                "from": "1",
                "id": "wamid.BIG2",
                "type": "image",
                "image": {"id": "media-big", "file_size": oversize}
            })))
            .unwrap();
        assert!(uncaptioned.is_empty());

        let allowed = adapter
            .parse_webhook(&webhook_with_message(json!({
                "from": "1",
                "id": "wamid.OK",
                "type": "image",
                "image": {"id": "media-ok", "file_size": 1024}
            })))
            .unwrap();
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].media_urls, vec!["media-ok"]);
        assert_eq!(
            allowed[0]
                .metadata
                .get("media_file_size")
                .and_then(Value::as_u64),
            Some(1024)
        );
    }

    #[test]
    fn uncaptioned_document_gets_readable_filename_fallback() {
        let (adapter, _) = adapter(vec![]);
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.DOC2",
            "type": "document",
            "document": {"id": "media-doc", "filename": "report.pdf"}
        }));
        let events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "[Document: report.pdf]");
        assert_eq!(events[0].media_urls, vec!["media-doc"]);
        assert_eq!(events[0].media_filenames, vec!["report.pdf"]);
    }

    // ----- media resolution -----

    #[tokio::test]
    async fn resolve_media_url_gets_metadata_with_the_bearer_header_only() {
        let (adapter, mock) = adapter(vec![HttpResponse {
            status: 200,
            body: json!({
                "url": "https://lookaside.facebook.com/media/abc",
                "mime_type": "image/jpeg",
                "file_size": 2048
            })
            .to_string(),
            retry_after: None,
        }]);
        let resolved = adapter.resolve_media_url("media-123").await.unwrap();
        assert_eq!(resolved.url, "https://lookaside.facebook.com/media/abc");
        assert_eq!(resolved.mime_type.as_deref(), Some("image/jpeg"));
        assert_eq!(resolved.file_size, Some(2048));

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert_eq!(
            requests[0].url,
            "https://graph.facebook.com/v21.0/media-123"
        );
        assert!(!requests[0].url.contains("token"));
        assert_eq!(header(&requests[0], "Authorization"), Some("Bearer token"));
    }

    #[tokio::test]
    async fn resolve_media_url_refuses_malformed_ids_before_the_wire() {
        let (adapter, mock) = adapter(vec![]);
        for bad in ["", "  ", "../secret", "a/b", "id?token=x"] {
            let err = adapter.resolve_media_url(bad).await.unwrap_err();
            assert!(!err.success, "{bad}");
            assert_eq!(err.error_kind.as_deref(), Some("bad_format"), "{bad}");
        }
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn resolve_media_url_classifies_errors_missing_url_and_oversize() {
        let (forbidden_adapter, _) = adapter(vec![HttpResponse {
            status: 401,
            body: error_body(190, "bad token"),
            retry_after: None,
        }]);
        let err = forbidden_adapter
            .resolve_media_url("media-1")
            .await
            .unwrap_err();
        assert_eq!(err.error_kind.as_deref(), Some("forbidden"));

        let (no_url_adapter, _) = adapter(vec![HttpResponse {
            status: 200,
            body: json!({"mime_type": "image/jpeg"}).to_string(),
            retry_after: None,
        }]);
        let err = no_url_adapter
            .resolve_media_url("media-1")
            .await
            .unwrap_err();
        assert_eq!(err.error_kind.as_deref(), Some("unknown"));
        assert!(err.error.unwrap_or_default().contains("missing 'url'"));

        let (oversize_adapter, _) = adapter(vec![HttpResponse {
            status: 200,
            body: json!({
                "url": "https://lookaside.facebook.com/media/big",
                "mime_type": "image/jpeg",
                "file_size": MAX_IMAGE_BYTES + 1
            })
            .to_string(),
            retry_after: None,
        }]);
        let err = oversize_adapter
            .resolve_media_url("media-1")
            .await
            .unwrap_err();
        assert_eq!(err.error_kind.as_deref(), Some("too_long"));

        let (offline_adapter, _) = adapter(vec![]);
        let err = offline_adapter
            .resolve_media_url("media-1")
            .await
            .unwrap_err();
        assert_eq!(err.error_kind.as_deref(), Some("transient"));
        assert!(err.retryable);
    }

    // ----- interactive outbound -----

    #[tokio::test]
    async fn send_interactive_posts_a_trimmed_button_payload_with_reply_context() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.I")]);
        let interactive = json!({
            "type": "  button ",
            "body": {"text": "  Pick one  "},
            "action": {
                "buttons": [
                    {"type": "reply", "reply": {"id": " ", "title": " "}},
                    {"type": "reply", "reply": {"id": " yes ", "title": "  Yes  "}}
                ]
            }
        });
        let result = adapter
            .send_interactive(" 15551234567 ", &interactive, Some("wamid.0"))
            .await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.message_id.as_deref(), Some("wamid.I"));

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        let payload = body_of(&requests[0]);
        assert_eq!(payload["to"], "15551234567");
        assert_eq!(payload["messaging_product"], "whatsapp");
        assert_eq!(payload["type"], "interactive");
        assert_eq!(payload["context"]["message_id"], "wamid.0");
        assert_eq!(payload["interactive"]["type"], "button");
        assert_eq!(payload["interactive"]["body"]["text"], "Pick one");
        let buttons = payload["interactive"]["action"]["buttons"]
            .as_array()
            .unwrap();
        assert_eq!(buttons.len(), 1);
        assert_eq!(buttons[0]["type"], "reply");
        assert_eq!(buttons[0]["reply"]["id"], "yes");
        assert_eq!(buttons[0]["reply"]["title"], "Yes");
    }

    #[tokio::test]
    async fn send_interactive_enforces_meta_limits_before_the_wire() {
        let (adapter, mock) = adapter(vec![]);
        let too_many_buttons = json!({
            "type": "button",
            "body": {"text": "pick"},
            "action": {"buttons": (0..4).map(|i| json!({
                "type": "reply", "reply": {"id": format!("b{i}"), "title": format!("B{i}")}
            })).collect::<Vec<_>>()}
        });
        let long_body = json!({
            "type": "button",
            "body": {"text": "x".repeat(MAX_INTERACTIVE_BODY_CHARS + 1)},
            "action": {"buttons": [{"type": "reply", "reply": {"id": "a", "title": "A"}}]}
        });
        let long_title = json!({
            "type": "button",
            "body": {"text": "pick"},
            "action": {"buttons": [{"type": "reply", "reply": {
                "id": "a", "title": "123456789012345678901"
            }}]}
        });
        let long_id = json!({
            "type": "button",
            "body": {"text": "pick"},
            "action": {"buttons": [{"type": "reply", "reply": {
                "id": "i".repeat(MAX_BUTTON_ID_CHARS + 1), "title": "A"
            }}]}
        });
        let eleven_rows = json!({
            "type": "list",
            "body": {"text": "pick"},
            "action": {
                "button": "Choose",
                "sections": [{
                    "title": "Options",
                    "rows": (0..11).map(|i| json!({"id": format!("r{i}"), "title": format!("R{i}")})).collect::<Vec<_>>()
                }]
            }
        });
        let no_buttons = json!({
            "type": "button",
            "body": {"text": "pick"},
            "action": {"buttons": [{"type": "reply", "reply": {"id": "", "title": " "}}]}
        });
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({"type": "template", "body": {"text": "x"}}),
                "bad_format",
            ),
            (
                json!({"type": "button", "action": {"buttons": []}}),
                "bad_format",
            ),
            (
                json!({"type": "button", "body": {"text": "   "}, "action": {"buttons": []}}),
                "bad_format",
            ),
            (
                json!({"type": "button", "body": {"text": "pick"}}),
                "bad_format",
            ),
            (no_buttons, "bad_format"),
            (too_many_buttons, "too_long"),
            (long_body, "too_long"),
            (long_title, "too_long"),
            (long_id, "too_long"),
            (eleven_rows, "too_long"),
        ];
        for (index, (interactive, expected_kind)) in cases.iter().enumerate() {
            let result = adapter.send_interactive("1", interactive, None).await;
            assert!(!result.success, "case {index}");
            assert_eq!(
                result.error_kind.as_deref(),
                Some(*expected_kind),
                "case {index}: {:?}",
                result.error
            );
        }
        let blank = adapter.send_interactive("   ", &json!({}), None).await;
        assert!(!blank.success);
        assert!(
            mock.requests().is_empty(),
            "no invalid interactive reaches Graph"
        );
    }

    #[tokio::test]
    async fn send_interactive_accepts_a_valid_ten_row_list_and_strips_blank_rows() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.L")]);
        let mut rows: Vec<Value> = (0..10)
            .map(|i| json!({"id": format!("r{i}"), "title": format!("Row {i}")}))
            .collect();
        rows.insert(0, json!({"id": " ", "title": " "}));
        let interactive = json!({
            "type": "list",
            "body": {"text": "Choose one"},
            "action": {
                "button": "Options",
                "sections": [
                    {"title": "Options", "rows": rows},
                    {"title": "Empty", "rows": [{"id": "", "title": ""}]}
                ]
            }
        });
        let result = adapter.send_interactive("1", &interactive, None).await;
        assert!(result.success, "{:?}", result.error);
        let payload = body_of(&mock.requests()[0]);
        assert_eq!(payload["interactive"]["type"], "list");
        let sections = payload["interactive"]["action"]["sections"]
            .as_array()
            .unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["rows"].as_array().unwrap().len(), 10);
    }

    #[tokio::test]
    async fn send_card_uses_interactive_capability_and_refuses_invalid_cards() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.CARD")]);
        assert!(adapter.supports_cards());
        let card = json!({
            "type": "button",
            "body": {"text": "Approve deploy?"},
            "action": {"buttons": [
                {"type": "reply", "reply": {"id": "approve", "title": "Approve"}},
                {"type": "reply", "reply": {"id": "deny", "title": "Deny"}}
            ]}
        });
        let result = adapter.send_card("1", &card).await;
        assert!(result.success, "{:?}", result.error);
        let payload = body_of(&mock.requests()[0]);
        assert_eq!(payload["type"], "interactive");
        assert_eq!(payload["interactive"]["body"]["text"], "Approve deploy?");

        let invalid = adapter.send_card("1", &json!({"body": "nope"})).await;
        assert!(!invalid.success);
        assert_eq!(invalid.error_kind.as_deref(), Some("bad_format"));
        assert_eq!(mock.requests().len(), 1, "invalid card never reaches Graph");
    }

    #[tokio::test]
    async fn send_clarify_without_choices_falls_back_to_plain_text() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.T"), ok_with_id("wamid.T2")]);
        let result = adapter
            .send_clarify("1", "  Which env?  ", &[], "clarify-1", Some("wamid.0"))
            .await;
        assert!(result.success, "{:?}", result.error);
        let payload = body_of(&mock.requests()[0]);
        assert_eq!(payload["type"], "text");
        assert_eq!(payload["text"]["body"], "❓ Which env?");
        assert_eq!(payload["context"]["message_id"], "wamid.0");

        let blank_choices = adapter
            .send_clarify("1", "Which env?", &["  ".into(), "".into()], "c", None)
            .await;
        assert!(blank_choices.success);
    }

    #[tokio::test]
    async fn send_clarify_with_up_to_three_choices_uses_buttons() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.B")]);
        let choices: Vec<String> = ["Alpha", "Beta", "Gamma"].map(String::from).to_vec();
        let result = adapter
            .send_clarify("1", "Pick a track", &choices, "c1", Some("wamid.0"))
            .await;
        assert!(result.success, "{:?}", result.error);
        let payload = body_of(&mock.requests()[0]);
        assert_eq!(payload["type"], "interactive");
        assert_eq!(payload["context"]["message_id"], "wamid.0");
        let interactive = &payload["interactive"];
        assert_eq!(interactive["type"], "button");
        assert_eq!(
            interactive["body"]["text"],
            "❓ Pick a track\n\n1. Alpha\n2. Beta\n3. Gamma"
        );
        let buttons = interactive["action"]["buttons"].as_array().unwrap();
        assert_eq!(buttons.len(), 3);
        assert_eq!(buttons[0]["reply"]["id"], "cl:c1:0");
        assert_eq!(buttons[0]["reply"]["title"], "1");
        assert_eq!(buttons[1]["reply"]["id"], "cl:c1:1");
        assert_eq!(buttons[2]["reply"]["id"], "cl:c1:2");
    }

    #[tokio::test]
    async fn send_clarify_with_many_choices_uses_a_capped_list_with_other() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.M")]);
        let choices: Vec<String> = (1..=12).map(|i| format!("Choice {i}")).collect();
        let result = adapter
            .send_clarify("1", "Pick one", &choices, "c9", None)
            .await;
        assert!(result.success, "{:?}", result.error);
        let payload = body_of(&mock.requests()[0]);
        let interactive = &payload["interactive"];
        assert_eq!(interactive["type"], "list");
        assert_eq!(interactive["action"]["button"], "Choose");
        let sections = interactive["action"]["sections"].as_array().unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["title"], "Options");
        let rows = sections[0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), MAX_LIST_ROWS);
        assert_eq!(rows[0]["id"], "cl:c9:0");
        assert_eq!(rows[0]["title"], "1");
        assert_eq!(rows[0]["description"], "Choice 1");
        assert_eq!(rows[8]["id"], "cl:c9:8");
        let other = rows.last().unwrap();
        assert_eq!(other["id"], "cl:c9:other");
        assert!(other["title"].as_str().unwrap().contains("Other"));
        let body = interactive["body"]["text"].as_str().unwrap();
        assert!(body.contains("❓ Pick one"));
        assert!(body.chars().count() <= MAX_INTERACTIVE_BODY_CHARS);
    }

    #[tokio::test]
    async fn send_clarify_truncates_long_body_and_row_descriptions() {
        let (adapter, mock) = adapter(vec![ok_with_id("wamid.TR")]);
        let choices: Vec<String> = vec!["x".repeat(200); 4];
        let result = adapter
            .send_clarify("1", &"q".repeat(2000), &choices, "c", None)
            .await;
        assert!(result.success, "{:?}", result.error);
        let payload = body_of(&mock.requests()[0]);
        let interactive = &payload["interactive"];
        assert!(
            interactive["body"]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= MAX_INTERACTIVE_BODY_CHARS
        );
        let rows = interactive["action"]["sections"][0]["rows"]
            .as_array()
            .unwrap();
        let description = rows[0]["description"].as_str().unwrap();
        assert!(description.chars().count() <= MAX_LIST_ROW_DESCRIPTION_CHARS);
        assert!(description.ends_with('…'), "{description}");
    }

    #[tokio::test]
    async fn approval_and_slash_confirm_helpers_post_expected_buttons() {
        let (adapter, mock) = adapter(vec![
            ok_with_id("wamid.A1"),
            ok_with_id("wamid.A2"),
            ok_with_id("wamid.S1"),
        ]);
        let deny_only = adapter
            .send_approval_prompt("1", "Run rm -rf?", "a1", false, Some("wamid.0"))
            .await;
        assert!(deny_only.success, "{:?}", deny_only.error);
        let approve_and_deny = adapter
            .send_approval_prompt("1", "Run ls?", "a2", true, None)
            .await;
        assert!(approve_and_deny.success, "{:?}", approve_and_deny.error);
        let confirm = adapter
            .send_slash_confirm("1", "Reset session", "This clears context.", "s1", None)
            .await;
        assert!(confirm.success, "{:?}", confirm.error);

        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        let first = body_of(&requests[0]);
        let first_buttons = first["interactive"]["action"]["buttons"]
            .as_array()
            .unwrap();
        assert_eq!(first_buttons.len(), 1);
        assert_eq!(first_buttons[0]["reply"]["id"], "appr:a1:deny");
        assert_eq!(first["context"]["message_id"], "wamid.0");

        let second = body_of(&requests[1]);
        let second_buttons = second["interactive"]["action"]["buttons"]
            .as_array()
            .unwrap();
        assert_eq!(second_buttons.len(), 2);
        assert_eq!(second_buttons[0]["reply"]["id"], "appr:a2:approve");
        assert_eq!(second_buttons[1]["reply"]["id"], "appr:a2:deny");

        let third = body_of(&requests[2]);
        let third_buttons = third["interactive"]["action"]["buttons"]
            .as_array()
            .unwrap();
        assert_eq!(third_buttons.len(), 3);
        assert_eq!(third_buttons[0]["reply"]["id"], "sc:once:s1");
        assert_eq!(third_buttons[1]["reply"]["id"], "sc:always:s1");
        assert_eq!(third_buttons[2]["reply"]["id"], "sc:cancel:s1");
        assert_eq!(
            third["interactive"]["body"]["text"],
            "*Reset session*\n\nThis clears context."
        );
    }

    #[test]
    fn truncation_and_button_builders_match_hermes() {
        assert_eq!(
            WhatsAppCloudAdapter::truncate_button_label("short", 20),
            "short"
        );
        assert_eq!(
            WhatsAppCloudAdapter::truncate_button_label("123456789012345678901", 20),
            "1234567890123456789…"
        );
        assert_eq!(
            WhatsAppCloudAdapter::truncate_body(&"a".repeat(1025), 1024)
                .chars()
                .count(),
            1024
        );
        assert_eq!(WhatsAppCloudAdapter::truncate_body("abcdef", 5), "ab...");
        let interactive = WhatsAppCloudAdapter::button_interactive(
            "  body  ",
            &[("", "dropped"), ("id", "  A very long button label  ")],
        );
        assert_eq!(interactive["body"]["text"], "  body  ");
        let buttons = interactive["action"]["buttons"].as_array().unwrap();
        assert_eq!(buttons.len(), 1);
        assert_eq!(buttons[0]["reply"]["id"], "id");
        assert!(
            buttons[0]["reply"]["title"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= 20
        );
    }

    #[tokio::test]
    async fn download_inbound_media_resolves_then_authenticates_and_caches() {
        let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 9, 8];
        let metadata = HttpResponse {
            status: 200,
            body: json!({
                "url": "https://cdn.example.test/media-1",
                "mime_type": "image/png",
                "file_size": png.len()
            })
            .to_string(),
            retry_after: None,
        };
        let (adapter, mock) = adapter(vec![metadata]);
        mock.push_bytes(png.clone());
        let (path, mime) = adapter
            .download_inbound_media("media-1")
            .await
            .expect("download");
        assert_eq!(mime, "image/png");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("vikram-whatsapp-cloud-"), "{name}");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .url
                .ends_with(&format!("/{GRAPH_API_VERSION}/media-1"))
        );
        assert_eq!(requests[1].url, "https://cdn.example.test/media-1");
        for request in &requests {
            assert_eq!(
                header(request, "Authorization"),
                Some("Bearer token"),
                "both graph metadata and signed URL bytes require the bearer"
            );
        }
        assert_eq!(std::fs::read(&path).unwrap(), png);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn resolve_inbound_media_records_failures_without_dropping_the_event() {
        let (adapter, _mock) = adapter(vec![HttpResponse {
            status: 200,
            body: json!({
                "url": "https://cdn.example.test/media-1",
                "mime_type": "image/png",
                "file_size": 10
            })
            .to_string(),
            retry_after: None,
        }]);
        let body = webhook_with_message(json!({
            "from": "1",
            "id": "wamid.IMG",
            "type": "image",
            "image": {"id": "media-1", "mime_type": "image/png"}
        }));
        let mut events = adapter.parse_webhook(&body).unwrap();
        assert_eq!(events.len(), 1);
        adapter.resolve_inbound_media(&mut events).await;
        assert!(events[0].media_urls.is_empty());
        let error = events[0]
            .metadata
            .get("whatsapp_cloud_media_error")
            .and_then(Value::as_str)
            .expect("media error recorded");
        assert!(error.contains("no scripted bytes"), "{error}");
    }
}
