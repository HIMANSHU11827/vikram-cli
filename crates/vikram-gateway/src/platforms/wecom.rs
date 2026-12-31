//! WeCom (Enterprise WeChat) adapter — the `openws` AI-bot gateway.
//!
//! The bot holds one WebSocket to `wss://openws.work.weixin.qq.com`. It subscribes with
//! `aibot_subscribe`, receives `aibot_msg_callback` frames, answers inside the same stream with
//! `aibot_respond_msg` (or starts a new message with `aibot_send_msg` when there is no inbound
//! `req_id`). The socket is injected as a [`LineSocket`](crate::socket::LineSocket); production
//! uses [`WsSocket`](crate::socket::WsSocket), which now carries `wss://`.
//!
//! Outbound media follows `research/hermes-platforms/wecom/media.py`: one
//! `aibot_upload_media_init`, then one `aibot_upload_media_chunk` per 512 KiB of payload
//! (0-based `chunk_index`, standard base64 body), then `aibot_upload_media_finish`; the returned
//! `media_id` rides an ordinary `aibot_send_msg` / `aibot_respond_msg` body of
//! `{msgtype, <msgtype>: {media_id}}`. Every phase is a request/response round trip over the same
//! socket (`_checked_request` in `adapter.py`) with the reference's 15 s deadline, and a failure at
//! any phase stops the flow before the next frame goes out.
//!
//! Inbound media follows `media.py`: inline base64 or URL attachments (`image`/`file`/`video`/
//! `voice`, mixed items, `appmsg` attachments and quoted media) are decoded or downloaded through
//! the optional shared HTTP transport (SSRF-checked, 100 MB cap), AES-256-CBC decrypted when
//! `aeskey` is present, and cached in the OS temp dir under a `vikram-wecom-*` name. The cached
//! paths, MIME types and filenames ride `media_urls` / `media_types` / `media_filenames` and drive
//! `message_type` exactly like the reference; attach a transport with
//! [`WeComAdapter::with_transport`].
//!
//! Not ported: streaming frames (`aibot_respond_msg` with `finish=false`), AI cards, reactions,
//! the per-chat send queue and reconnection. Outbound URL media follows the reference: the bytes
//! are downloaded through the optional shared HTTP transport (SSRF/redirect/size guarded) and then
//! uploaded; [`PlatformAdapter::send_image`] keeps the reference's text-link fallback when the
//! media path fails.

use aes::Aes256;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::md5;
use crate::event::{MessageEvent, MessageType, Platform, SessionSource, clean_attachment_filename};
use crate::helpers::{codepoint_len, guess_mime_for_filename, truncate_message, url_path_basename};
use crate::media_fetch::{
    MediaFetchLimits, base64_decode, base64_encode, fetch_media_bytes, sniff_image,
};
use crate::platform::{
    ChatInfo, MediaKind, MediaSource, OutboundMedia, PlatformAdapter, SendResult,
};
use crate::socket::SharedLineSocket;
use crate::transport::{HttpRequest, SharedTransport};

pub const WECOM_MAX_MESSAGE_LENGTH: usize = 4000;
pub const WECOM_WS_URL: &str = "wss://openws.work.weixin.qq.com";

const CMD_SUBSCRIBE: &str = "aibot_subscribe";
const CMD_CALLBACK: &str = "aibot_msg_callback";
const CMD_LEGACY_CALLBACK: &str = "aibot_callback";
const CMD_EVENT_CALLBACK: &str = "aibot_event_callback";
const CMD_SEND: &str = "aibot_send_msg";
const CMD_RESPOND: &str = "aibot_respond_msg";
const CMD_PING: &str = "ping";

// ----- media upload protocol (media.py) -----

/// Phase one: announce the upload (`_upload_media_bytes`).
const CMD_UPLOAD_INIT: &str = "aibot_upload_media_init";
/// Phase two: one frame per chunk, repeated until the whole payload is on the gateway.
const CMD_UPLOAD_CHUNK: &str = "aibot_upload_media_chunk";
/// Phase three: close the upload and take the `media_id`.
const CMD_UPLOAD_FINISH: &str = "aibot_upload_media_finish";

/// `UPLOAD_CHUNK_SIZE` — 512 KiB of raw bytes per chunk frame.
pub const WECOM_UPLOAD_CHUNK_SIZE: usize = 512 * 1024;
/// `MAX_UPLOAD_CHUNKS` — the gateway refuses more chunks than this.
pub const WECOM_MAX_UPLOAD_CHUNKS: usize = 100;
/// `IMAGE_MAX_BYTES`.
pub const WECOM_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;
/// `VIDEO_MAX_BYTES`.
pub const WECOM_VIDEO_MAX_BYTES: usize = 10 * 1024 * 1024;
/// `VOICE_MAX_BYTES`.
pub const WECOM_VOICE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// `FILE_MAX_BYTES`.
pub const WECOM_FILE_MAX_BYTES: usize = 20 * 1024 * 1024;
/// `ABSOLUTE_MAX_BYTES` — one upload can never exceed this.
pub const WECOM_ABSOLUTE_MAX_BYTES: usize = WECOM_FILE_MAX_BYTES;
/// `VOICE_SUPPORTED_MIMES` — the only audio the gateway plays as a voice message.
pub const WECOM_VOICE_SUPPORTED_MIMES: &[&str] = &["audio/amr"];
/// `REQUEST_TIMEOUT_SECONDS` — the deadline for one command round trip.
pub const WECOM_REQUEST_TIMEOUT_SECS: f64 = 15.0;
/// `INBOUND_MEDIA_MAX_BYTES` — inbound callbacks allow files and video up to 100 MB.
pub const WECOM_INBOUND_MEDIA_MAX_BYTES: usize = 100 * 1024 * 1024;

/// Hermes' default shared media-fetch ceiling (`gateway.max_inbound_media_bytes`, 128 MiB):
/// external URL media is buffered up to this cap before WeCom's own 20 MB upload cap is applied.
pub const WECOM_REMOTE_MEDIA_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Prefix of cached inbound media files in the OS temp dir.
const WECOM_CACHE_PREFIX: &str = "vikram-wecom-";
/// How many `_reply_req_ids` entries the reference keeps (`DEDUP_MAX_SIZE`).
const REPLY_REQ_ID_CACHE_SIZE: usize = 1000;

static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct WeComAdapter {
    socket: SharedLineSocket,
    /// Optional shared HTTP transport for URL-backed inbound media downloads. Base64 inline
    /// attachments work without it; URL attachments need a transport (SSRF-checked bytes client).
    transport: Option<SharedTransport>,
    bot_id: String,
    secret: String,
    device_id: String,
    /// Last inbound `req_id` per chat. WeCom groups only accept passive replies.
    last_req_ids: Mutex<HashMap<String, String>>,
    /// Inbound message id → its `req_id` (reference `_reply_req_ids`), so `send_media` can answer a
    /// specific message in-stream. Bounded to [`REPLY_REQ_ID_CACHE_SIZE`], newest first.
    message_req_ids: Mutex<Vec<(String, String)>>,
    /// Frames read while a media request owned the socket reader, handed back to [`Self::next_event`]
    /// so an inbound message is never swallowed by an upload.
    pending_inbound: Mutex<VecDeque<String>>,
    /// Set when the gateway reports `disconnected_event` (another connection took over). Reconnects
    /// must stop so two instances do not kick each other forever.
    kicked: AtomicBool,
    /// Bounded inbound msgid dedup (redeliveries are dropped).
    seen_messages: Mutex<SeenMessages>,
}

#[derive(Default)]
struct SeenMessages {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenMessages {
    /// `DEDUP_MAX_SIZE` in the reference.
    const CAP: usize = 1000;

    fn insert(&mut self, id: &str) -> bool {
        if !self.set.insert(id.to_string()) {
            return false;
        }
        self.order.push_back(id.to_string());
        while self.order.len() > Self::CAP {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

/// The WeCom media type that goes on the wire as the upload `type` and the message `msgtype`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WeComMediaType {
    Image,
    Video,
    Voice,
    File,
}

impl WeComMediaType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Voice => "voice",
            Self::File => "file",
        }
    }

    /// `_TYPE_LIMITS`: the per-type upload cap, plus the label and human cap the downgrade notice
    /// uses. `file` has no separate cap (the absolute cap covers it).
    fn type_limit(self) -> Option<(usize, &'static str, &'static str)> {
        match self {
            Self::Image => Some((WECOM_IMAGE_MAX_BYTES, "image", "10MB")),
            Self::Video => Some((WECOM_VIDEO_MAX_BYTES, "video", "10MB")),
            Self::Voice => Some((WECOM_VOICE_MAX_BYTES, "voice", "2MB")),
            Self::File => None,
        }
    }
}

/// `_apply_file_size_limits` verdict: the type that will actually be sent, the rejection reason
/// when the payload cannot go at all, and the notice when the type had to be downgraded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SizeVerdict {
    final_type: WeComMediaType,
    rejected: Option<String>,
    downgrade_note: Option<String>,
}

/// `_prepare_outbound_media` result: the bytes plus everything the wire frames need.
struct PreparedMedia<'a> {
    data: &'a [u8],
    filename: String,
    media_type: WeComMediaType,
    rejected: Option<String>,
    downgrade_note: Option<String>,
}

/// What `aibot_upload_media_finish` handed back.
struct UploadedMedia {
    /// `body.type` from the finish response, else the type that was uploaded (the reference keeps
    /// whatever the gateway calls it and uses it as the message `msgtype`).
    media_type: String,
    media_id: String,
    created_at: Option<Value>,
}

/// A media send failure, typed so [`PlatformAdapter::send_media`] can report a
/// [`crate::platform::SEND_ERROR_KINDS`] kind plus retryability instead of raw provider text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaError {
    /// The frame never reached the gateway: the socket refused it or closed mid-request.
    Transport(String),
    /// No correlated response frame arrived inside [`WECOM_REQUEST_TIMEOUT_SECS`].
    Timeout(String),
    /// The gateway answered with a non-zero `errcode`.
    Refused {
        operation: String,
        errcode: i64,
        errmsg: String,
    },
    /// The gateway accepted the frame but the response carried no `upload_id` / `media_id`, so the
    /// flow cannot continue — the reference raises here too, which is why it never fakes a send.
    Malformed(String),
    /// Refused locally, before any frame went out.
    Rejected { message: String, kind: &'static str },
}

impl MediaError {
    /// Failure code as a [`SendResult`] carrying the shared taxonomy.
    fn into_result(self) -> SendResult {
        match self {
            Self::Transport(message) | Self::Timeout(message) | Self::Malformed(message) => {
                SendResult::failed(message, Some("transient")).retryable(None)
            }
            Self::Refused {
                operation,
                errcode,
                errmsg,
            } => {
                let kind = errcode_kind(errcode);
                let result = SendResult::failed(
                    format!("{operation} failed: WeCom errcode {errcode}: {errmsg}"),
                    Some(kind),
                );
                if is_retryable_kind(kind) {
                    result.retryable(None)
                } else {
                    result
                }
            }
            Self::Rejected { message, kind } => SendResult::failed(message, Some(kind)),
        }
    }
}

impl WeComAdapter {
    pub fn new(
        socket: SharedLineSocket,
        bot_id: impl Into<String>,
        secret: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Self {
        Self {
            socket: Arc::clone(&socket),
            transport: None,
            bot_id: bot_id.into(),
            secret: secret.into(),
            device_id: device_id.into(),
            last_req_ids: Mutex::new(HashMap::new()),
            message_req_ids: Mutex::new(Vec::new()),
            pending_inbound: Mutex::new(VecDeque::new()),
            kicked: AtomicBool::new(false),
            seen_messages: Mutex::new(SeenMessages::default()),
        }
    }

    /// Attach the shared HTTP transport used for URL-backed inbound media downloads.
    pub fn with_transport(mut self, transport: SharedTransport) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Attach or replace the inbound-media HTTP transport after construction.
    pub fn set_transport(&mut self, transport: SharedTransport) {
        self.transport = Some(transport);
    }

    /// True after a `disconnected_event` told this connection another instance took over.
    pub fn is_kicked(&self) -> bool {
        self.kicked.load(Ordering::SeqCst)
    }

    fn req_id(prefix: &str) -> String {
        format!(
            "{prefix}-{}-{}",
            std::process::id(),
            REQ_SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    async fn send_json(&self, value: &Value) -> Result<(), String> {
        let line = serde_json::to_string(value).map_err(|err| err.to_string())?;
        self.socket
            .send_line(&line)
            .await
            .map_err(|err| err.to_string())
    }

    /// Remember the inbound `req_id` so a later reply to this chat can answer in-stream.
    pub fn remember_req_id(&self, chat_id: &str, req_id: &str) {
        if let Ok(mut map) = self.last_req_ids.lock() {
            const MAX_TRACKED_CHATS: usize = 4096;
            if map.len() >= MAX_TRACKED_CHATS && !map.contains_key(chat_id) {
                map.clear();
            }
            map.insert(chat_id.to_string(), req_id.to_string());
        }
    }

    fn cached_req_id(&self, chat_id: &str) -> Option<String> {
        self.last_req_ids
            .lock()
            .ok()
            .and_then(|map| map.get(chat_id).cloned())
    }

    /// Remember `message id → req_id` so `send_media(reply_to = Some(message_id))` can answer that
    /// message in-stream. The reference bounds this cache (`bounded_put`); the oldest entry goes
    /// first here.
    fn remember_message_req_id(&self, message_id: &str, req_id: &str) {
        if message_id.is_empty() || req_id.is_empty() {
            return;
        }
        let Ok(mut cache) = self.message_req_ids.lock() else {
            return;
        };
        cache.retain(|(cached, _)| cached != message_id);
        cache.insert(0, (message_id.to_string(), req_id.to_string()));
        cache.truncate(REPLY_REQ_ID_CACHE_SIZE);
    }

    /// `_reply_req_id_for_message`: a `quote:`-prefixed target is not a message id (the reference
    /// treats it as a quote request), so it never resolves to a `req_id`.
    fn reply_req_id_for_message(&self, reply_to: Option<&str>) -> Option<String> {
        let reply_to = reply_to?.trim();
        if reply_to.is_empty() || reply_to.starts_with("quote:") {
            return None;
        }
        self.message_req_ids.lock().ok().and_then(|cache| {
            cache
                .iter()
                .find(|(message_id, _)| message_id == reply_to)
                .map(|(_, req_id)| req_id.clone())
        })
    }

    /// `_cached_reply_req_id`: an explicit `reply_to` mapping first, else the chat's last inbound
    /// `req_id`. The reference additionally drops the `req_id` when a live or expired stream owns
    /// it; this adapter has no stream registry, so the cached id is always usable.
    fn cached_reply_req_id(&self, chat_id: &str, reply_to: Option<&str>) -> Option<String> {
        self.reply_req_id_for_message(reply_to)
            .or_else(|| self.cached_req_id(chat_id))
    }

    /// A frame that arrived while a request owned the reader; queued for [`Self::next_event`].
    fn stash_inbound(&self, line: String) {
        if let Ok(mut queue) = self.pending_inbound.lock()
            && queue.len() < 64
        {
            queue.push_back(line);
        }
    }

    fn take_stashed_inbound(&self) -> Option<String> {
        self.pending_inbound
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front())
    }

    /// Read the next inbound callback. Pings, acks and unknown frames are skipped.
    pub async fn next_event(&self) -> Result<Option<MessageEvent>, String> {
        loop {
            let line = match self.take_stashed_inbound() {
                Some(line) => line,
                None => match self
                    .socket
                    .next_line()
                    .await
                    .map_err(|err| err.to_string())?
                {
                    Some(line) => line,
                    // End of stream means the socket thread died; surface it so the host's
                    // reconnect supervisor re-subscribes on a fresh socket.
                    None => return Err("wecom socket closed".to_string()),
                },
            };
            let Ok(payload) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let cmd = payload.get("cmd").and_then(Value::as_str).unwrap_or("");
            if cmd == CMD_PING || cmd.is_empty() {
                continue;
            }
            if cmd == CMD_EVENT_CALLBACK {
                let event_type = payload
                    .get("body")
                    .and_then(|body| body.get("event_type"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if event_type == "disconnected_event" {
                    self.kicked.store(true, Ordering::SeqCst);
                    return Err(
                        "wecom disconnected_event: another connection took over; reconnect suppressed"
                            .to_string(),
                    );
                }
                continue;
            }
            if cmd != CMD_CALLBACK && cmd != CMD_LEGACY_CALLBACK {
                continue;
            }
            let req_id = payload
                .get("headers")
                .and_then(|headers| headers.get("req_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let Some(body) = payload.get("body") else {
                continue;
            };
            let sender = body.get("from").and_then(|from| from.get("userid"));
            let sender_id = sender
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let msg_id = body
                .get("msgid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| (!req_id.is_empty()).then(|| req_id.clone()))
                .unwrap_or_else(|| Self::req_id("msg"));
            if !self
                .seen_messages
                .lock()
                .map(|mut seen| seen.insert(&msg_id))
                .unwrap_or(true)
            {
                continue;
            }
            if !req_id.is_empty() {
                self.remember_message_req_id(&msg_id, &req_id);
            }
            let chat_id = body
                .get("chatid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(sender_id.as_str())
                .to_string();
            if chat_id.is_empty() {
                continue;
            }
            let is_group = body
                .get("chattype")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("group"));
            if !req_id.is_empty() {
                self.remember_req_id(&chat_id, &req_id);
            }
            let (mut text, quote_text) = extract_text_and_quote(body);
            if is_group && !text.is_empty() {
                // "(@Bot) /approve" → "/approve"; a bare mention leaves an empty message.
                if let Some(rest) = text.strip_prefix('@')
                    && let Some(first) = rest.chars().next()
                    && !first.is_whitespace()
                {
                    text = match rest.find(char::is_whitespace) {
                        Some(space) => rest[space..].trim_start().to_string(),
                        None => String::new(),
                    };
                }
            }
            let refs = collect_media_refs(body);
            let descriptors = media_descriptors(&refs);
            let cached = self.cache_inbound_refs(&refs).await;
            let has_reply_context =
                quote_text.is_some() && (!text.trim().is_empty() || !cached.is_empty());
            if quote_text.is_some()
                && !has_reply_context
                && let Some(quote) = quote_text.as_deref()
            {
                text = quote.to_string();
            }
            if text.trim().is_empty() && cached.is_empty() {
                continue;
            }
            let platform = Platform::new("wecom").expect("valid platform");
            let mut source = SessionSource::new(platform, chat_id.clone());
            source.chat_type = if is_group { "group" } else { "dm" }.to_string();
            if !sender_id.is_empty() {
                source.user_id = Some(sender_id.clone());
                source.user_name = Some(sender_id.clone());
            }
            source.message_id = Some(msg_id.clone());

            let mut event = MessageEvent::new(text, source);
            if !sender_id.is_empty() {
                event.user_id = Some(sender_id);
                event.user_name = event.user_id.clone();
            }
            event.message_id = Some(msg_id.clone());
            event.raw_message = Some(payload.clone());
            event.metadata.insert("req_id".to_string(), json!(req_id));
            event.metadata.insert(
                "chat_type".to_string(),
                json!(if is_group { "group" } else { "dm" }),
            );
            event.media_urls = cached.iter().map(|media| media.path.clone()).collect();
            event.media_types = cached.iter().map(|media| media.mime.clone()).collect();
            event.media_filenames = cached.iter().map(|media| media.filename.clone()).collect();
            let msgtype = body
                .get("msgtype")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            event.message_type = derive_message_type(&msgtype, &event.text, &event.media_types);
            if !descriptors.is_empty() {
                event
                    .metadata
                    .insert("wecom_media".to_string(), Value::Array(descriptors));
            }
            if has_reply_context {
                if let Some(quote) = quote_text {
                    event.reply_to_text = Some(quote);
                }
                event.reply_to_message_id = Some(format!("quote:{msg_id}"));
            }
            return Ok(Some(event));
        }
    }

    /// Cache every inbound media reference (`_extract_media`); failures cost only that attachment.
    async fn cache_inbound_refs(&self, refs: &[(String, Value)]) -> Vec<CachedInboundMedia> {
        let mut cached = Vec::new();
        for (kind, media) in refs {
            if let Some(item) = self.cache_inbound_media(kind, media).await {
                cached.push(item);
            }
        }
        cached
    }

    /// Cache one inbound media reference (`_cache_media`): inline base64 or URL download, optional
    /// WeCom AES-CBC decryption, magic-byte sniffing, then a local temp file.
    async fn cache_inbound_media(&self, kind: &str, media: &Value) -> Option<CachedInboundMedia> {
        if let Some(encoded) = media
            .get("base64")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            let raw = decode_wecom_base64(encoded).ok()?;
            if raw.len() > WECOM_INBOUND_MEDIA_MAX_BYTES {
                return None;
            }
            let mut filename = media
                .get("filename")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    media
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                })
                .unwrap_or("wecom_file")
                .to_string();
            let mut doc_mime = mime_for_extension(&extension_of(&filename))
                .unwrap_or("application/octet-stream")
                .to_string();
            let mut ext = detect_image_ext(&raw).to_string();
            if matches!(kind, "video" | "voice") && doc_mime == "application/octet-stream" {
                if let Some((mime, av_ext)) = detect_av_mime(&raw) {
                    doc_mime = mime.to_string();
                    let base = filename.rsplit(['/', '\\']).next().unwrap_or(&filename);
                    if !base.contains('.') {
                        filename.push_str(av_ext);
                    }
                    ext = av_ext.to_string();
                }
            }
            return store_inbound_media(kind, &raw, &ext, "", &filename, &doc_mime);
        }
        // Voice callbacks carry only the platform STT transcript unless a URL/base64 exists.
        let url = media
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_default();
        if url.is_empty() {
            return None;
        }
        let aes_key = percent_decode(
            media
                .get("aeskey")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim(),
        );
        let downloaded = self.download_inbound_media(url).await.ok()?;
        let raw = if aes_key.is_empty() {
            downloaded
        } else {
            decrypt_wecom_media_bytes(&downloaded, &aes_key).ok()?
        };
        if raw.len() > WECOM_INBOUND_MEDIA_MAX_BYTES {
            return None;
        }
        let url_ext = extension_of(url_path_name(url).as_str());
        let mut content_type = if url_ext.is_empty() {
            "application/octet-stream".to_string()
        } else {
            mime_for_extension(&url_ext)
                .unwrap_or("application/octet-stream")
                .to_string()
        };
        if matches!(kind, "video" | "voice") && content_type == "application/octet-stream" {
            if let Some((mime, _)) = detect_av_mime(&raw) {
                content_type = mime.to_string();
            }
        }
        let fallback_ext = detect_image_ext(&raw).to_string();
        let ext = guess_extension(url, &content_type, &fallback_ext);
        let image_mime = if content_type.starts_with("image/") {
            content_type.as_str()
        } else {
            ""
        };
        let filename = guess_filename(url, &content_type);
        store_inbound_media(kind, &raw, &ext, image_mime, &filename, &content_type)
    }

    /// Download one inbound media URL (`_download_remote_bytes`) with the shared transport.
    async fn download_inbound_media(&self, url: &str) -> Result<Vec<u8>, String> {
        let Some(transport) = self.transport.as_ref() else {
            return Err("wecom media download requires a transport".to_string());
        };
        let host = url_host(url)?;
        if let Some(reason) = crate::media_fetch::private_target(&host) {
            return Err(reason.to_string());
        }
        let request = HttpRequest::get(url)
            .header("User-Agent", "HermesAgent/1.0")
            .header("Accept", "*/*");
        let bytes = transport
            .execute_bytes(request, WECOM_INBOUND_MEDIA_MAX_BYTES)
            .await
            .map_err(|err| format!("wecom media download failed: {err}"))?;
        if bytes.len() > WECOM_INBOUND_MEDIA_MAX_BYTES {
            return Err(format!(
                "remote media exceeds WeCom limit: {} bytes > {} bytes",
                bytes.len(),
                WECOM_INBOUND_MEDIA_MAX_BYTES
            ));
        }
        Ok(bytes)
    }

    fn markdown_body(content: &str) -> Value {
        json!({ "msgtype": "markdown", "markdown": { "content": content } })
    }

    async fn send_proactive(
        &self,
        chat_id: &str,
        chunk: &str,
    ) -> Result<(String, Value), MediaError> {
        let req_id = Self::req_id("send");
        let mut body = Self::markdown_body(chunk);
        body["chatid"] = json!(chat_id);
        let payload = self.request_frame(CMD_SEND, &req_id, body).await?;
        ensure_accepted(&payload, "send message")?;
        Ok((req_id, payload))
    }

    fn clear_stale_req_ids(&self) {
        if let Ok(mut map) = self.last_req_ids.lock() {
            map.clear();
        }
        if let Ok(mut cache) = self.message_req_ids.lock() {
            cache.clear();
        }
    }

    // ----- outbound media (media.py) -----

    /// One command round trip: send the frame, then wait for the frame whose `headers.req_id`
    /// matches (`adapter.py::_request`). Pings are skipped; inbound callbacks that arrive while the
    /// request owns the reader are queued for [`Self::next_event`] instead of being dropped.
    ///
    /// The deadline is `REQUEST_TIMEOUT_SECONDS` per phase, exactly like the reference: a gateway
    /// that never answers fails the send rather than hanging it.
    async fn request_frame(
        &self,
        cmd: &str,
        req_id: &str,
        body: Value,
    ) -> Result<Value, MediaError> {
        let payload = json!({
            "cmd": cmd,
            "headers": { "req_id": req_id },
            "body": body,
        });
        self.send_json(&payload)
            .await
            .map_err(|err| MediaError::Transport(format!("wecom {cmd} failed: {err}")))?;
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs_f64(WECOM_REQUEST_TIMEOUT_SECS);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(MediaError::Timeout(format!(
                    "wecom {cmd} timed out after {WECOM_REQUEST_TIMEOUT_SECS}s"
                )));
            }
            let frame = match tokio::time::timeout(remaining, self.socket.next_line()).await {
                Err(_) => {
                    return Err(MediaError::Timeout(format!(
                        "wecom {cmd} timed out after {WECOM_REQUEST_TIMEOUT_SECS}s"
                    )));
                }
                Ok(Err(err)) => {
                    return Err(MediaError::Transport(format!("wecom {cmd} failed: {err}")));
                }
                Ok(Ok(None)) => {
                    return Err(MediaError::Transport(format!(
                        "wecom socket closed while waiting for {cmd}"
                    )));
                }
                Ok(Ok(Some(line))) => line,
            };
            let Ok(payload) = serde_json::from_str::<Value>(&frame) else {
                continue;
            };
            let frame_cmd = payload.get("cmd").and_then(Value::as_str).unwrap_or("");
            if frame_cmd == CMD_PING {
                continue;
            }
            if response_req_id(&payload) == Some(req_id) {
                return Ok(payload);
            }
            if matches!(
                frame_cmd,
                CMD_CALLBACK | CMD_LEGACY_CALLBACK | CMD_EVENT_CALLBACK
            ) {
                self.stash_inbound(frame);
            }
        }
    }

    /// A round trip whose `req_id` the adapter mints, as `_send_request` does.
    async fn request(&self, cmd: &str, body: Value) -> Result<Value, MediaError> {
        let req_id = Self::req_id(cmd);
        self.request_frame(cmd, &req_id, body).await
    }

    /// The reference's three-phase upload: `init` → one `chunk` per 512 KiB → `finish`.
    ///
    /// Field names, chunking and ordering come straight from `_upload_media_bytes`:
    /// `{type, filename, total_size, total_chunks, md5}`, then
    /// `{upload_id, chunk_index, base64_data}` with a 0-based `chunk_index` (the official SDK's
    /// numbering, as the reference notes), then `{upload_id}`. A failed phase returns early, so no
    /// later frame is emitted.
    async fn upload_media_bytes(
        &self,
        data: &[u8],
        media_type: WeComMediaType,
        filename: &str,
    ) -> Result<UploadedMedia, MediaError> {
        if data.is_empty() {
            return Err(MediaError::Rejected {
                message: "cannot upload empty media".to_string(),
                kind: "bad_format",
            });
        }
        let total_size = data.len();
        let total_chunks = total_size.div_ceil(WECOM_UPLOAD_CHUNK_SIZE);
        if total_chunks > WECOM_MAX_UPLOAD_CHUNKS {
            return Err(MediaError::Rejected {
                message: format!(
                    "file too large: {total_chunks} chunks exceeds WeCom's maximum of {WECOM_MAX_UPLOAD_CHUNKS} chunks"
                ),
                kind: "too_long",
            });
        }

        let init = self
            .request(
                CMD_UPLOAD_INIT,
                json!({
                    "type": media_type.as_str(),
                    "filename": filename,
                    "total_size": total_size,
                    "total_chunks": total_chunks,
                    "md5": md5_hex(data),
                }),
            )
            .await?;
        ensure_accepted(&init, "media upload init")?;
        let Some(upload_id) = body_text(&init, "upload_id") else {
            return Err(MediaError::Malformed(format!(
                "media upload init returned no upload_id: {}",
                summarise(&init)
            )));
        };
        let upload_id = upload_id.to_string();

        for (chunk_index, chunk) in data.chunks(WECOM_UPLOAD_CHUNK_SIZE).enumerate() {
            let ack = self
                .request(
                    CMD_UPLOAD_CHUNK,
                    json!({
                        "upload_id": &upload_id,
                        "chunk_index": chunk_index,
                        "base64_data": base64_encode(chunk),
                    }),
                )
                .await?;
            ensure_accepted(&ack, &format!("media upload chunk {chunk_index}"))?;
        }

        let finish = self
            .request(CMD_UPLOAD_FINISH, json!({ "upload_id": &upload_id }))
            .await?;
        ensure_accepted(&finish, "media upload finish")?;
        let Some(media_id) = body_text(&finish, "media_id") else {
            return Err(MediaError::Malformed(format!(
                "media upload finish returned no media_id: {}",
                summarise(&finish)
            )));
        };
        Ok(UploadedMedia {
            media_type: body_text(&finish, "type")
                .map(str::to_string)
                .unwrap_or_else(|| media_type.as_str().to_string()),
            media_id: media_id.to_string(),
            created_at: finish
                .get("body")
                .and_then(|body| body.get("created_at"))
                .cloned(),
        })
    }

    /// The reference's `_media_body` in both shapes: the passive reply carries the inbound `req_id`
    /// and no `chatid`, the proactive one is `aibot_send_msg` with `chatid`.
    async fn send_media_message(
        &self,
        chat_id: &str,
        reply_req_id: Option<&str>,
        media_type: &str,
        media_id: &str,
    ) -> Result<Value, MediaError> {
        let mut body = serde_json::Map::new();
        body.insert("msgtype".to_string(), json!(media_type));
        body.insert(media_type.to_string(), json!({ "media_id": media_id }));
        match reply_req_id {
            Some(req_id) => {
                let response = self
                    .request_frame(CMD_RESPOND, req_id, Value::Object(body))
                    .await?;
                ensure_accepted(&response, "send reply media message")?;
                Ok(response)
            }
            None => {
                body.insert("chatid".to_string(), json!(chat_id));
                let response = self.request(CMD_SEND, Value::Object(body)).await?;
                ensure_accepted(&response, "send media message")?;
                Ok(response)
            }
        }
    }

    /// `_send_media_source`: prepare, cap, upload, send, then the caption (and any downgrade
    /// notice) as follow-up markdown — WeCom media messages carry no caption field, which is why
    /// the reference splits it out.
    async fn deliver_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> Result<SendResult, MediaError> {
        let mut resolved_media;
        let media = match &media.source {
            MediaSource::Bytes(_) => media,
            MediaSource::Url(url) => {
                let Some(transport) = self.transport.clone() else {
                    return Err(MediaError::Rejected {
                        message: format!(
                            "wecom cannot send media by URL ({url}): this adapter has no HTTP \
                             transport configured — attach one with `with_transport` or hand over \
                             the bytes instead"
                        ),
                        kind: "bad_format",
                    });
                };
                let limits = MediaFetchLimits {
                    max_bytes: WECOM_REMOTE_MEDIA_MAX_BYTES,
                    ..MediaFetchLimits::default()
                };
                let bytes = fetch_media_bytes(transport.as_ref(), url, &limits)
                    .await
                    .map_err(|reason| MediaError::Rejected {
                        message: format!("wecom media download failed: {reason}"),
                        kind: if reason.contains("byte limit") {
                            "too_long"
                        } else {
                            "bad_format"
                        },
                    })?;
                if media.kind == MediaKind::Image && sniff_image(&bytes).is_none() {
                    return Err(MediaError::Rejected {
                        message: "wecom media download is not an image".to_string(),
                        kind: "bad_format",
                    });
                }
                resolved_media = media.clone();
                resolved_media.source = MediaSource::Bytes(bytes);
                if resolved_media.filename.is_none()
                    && let Some(name) = url_path_basename(url)
                {
                    resolved_media.filename = Some(name);
                }
                if resolved_media.mime.is_none()
                    && let Some(name) = resolved_media.filename.as_deref()
                    && let Some(mime) = guess_mime_for_filename(name)
                {
                    resolved_media.mime = Some(mime.to_string());
                }
                &resolved_media
            }
        };
        let bytes = match &media.source {
            MediaSource::Bytes(bytes) => bytes.as_slice(),
            MediaSource::Url(_) => unreachable!("URL media was resolved above"),
        };
        let prepared = prepare_outbound_media(
            media.kind,
            bytes,
            media.filename.as_deref(),
            media.mime.as_deref(),
        );
        if let Some(reason) = prepared.rejected.as_deref() {
            // the reference sends the rejection as follow-up markdown (caption included) first
            let notice = join_notice(&format!("⚠️ {reason}"), media.caption.as_deref());
            if !notice.is_empty() {
                let _ = self.send(chat_id, &notice, reply_to, None).await;
            }
            return Err(MediaError::Rejected {
                message: reason.to_string(),
                kind: "too_long",
            });
        }

        let reply_req_id = self.cached_reply_req_id(chat_id, reply_to);
        let uploaded = self
            .upload_media_bytes(prepared.data, prepared.media_type, &prepared.filename)
            .await?;
        let response = self
            .send_media_message(
                chat_id,
                reply_req_id.as_deref(),
                &uploaded.media_type,
                &uploaded.media_id,
            )
            .await?;

        // `_payload_req_id(media_response) or uuid4().hex[:12]`: the gateway's req_id when the
        // response carries one, else a fresh opaque id.
        let message_id = response_req_id(&response)
            .filter(|req_id| !req_id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Self::req_id("media"));

        let mut raw = serde_json::Map::new();
        raw.insert(
            "upload".to_string(),
            json!({
                "type": uploaded.media_type,
                "media_id": uploaded.media_id,
                "created_at": uploaded.created_at,
            }),
        );
        raw.insert("media".to_string(), response);

        let caption_result = match media
            .caption
            .as_deref()
            .map(str::trim)
            .filter(|caption| !caption.is_empty())
        {
            Some(caption) => Some(self.send(chat_id, caption, reply_to, None).await),
            None => None,
        };
        raw.insert(
            "caption".to_string(),
            caption_result
                .as_ref()
                .and_then(|result| result.raw_response.clone())
                .unwrap_or(Value::Null),
        );
        raw.insert(
            "caption_error".to_string(),
            match &caption_result {
                Some(result) => result.error.clone().map_or(Value::Null, Value::String),
                None => Value::Null,
            },
        );

        let downgrade_result = match prepared
            .downgrade_note
            .as_deref()
            .filter(|note| !note.is_empty())
        {
            Some(note) => Some(
                self.send(chat_id, &format!("ℹ️ {note}"), reply_to, None)
                    .await,
            ),
            None => None,
        };
        raw.insert(
            "downgrade".to_string(),
            downgrade_result
                .as_ref()
                .and_then(|result| result.raw_response.clone())
                .unwrap_or(Value::Null),
        );
        raw.insert(
            "downgrade_error".to_string(),
            match &downgrade_result {
                Some(result) => result.error.clone().map_or(Value::Null, Value::String),
                None => Value::Null,
            },
        );

        let mut result = SendResult::ok(message_id);
        result.raw_response = Some(Value::Object(raw));
        Ok(result)
    }
}

#[async_trait]
impl PlatformAdapter for WeComAdapter {
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        let req_id = Self::req_id("subscribe");
        let body = json!({
            "bot_id": self.bot_id,
            "secret": self.secret,
            "device_id": self.device_id,
        });
        match self.request_frame(CMD_SUBSCRIBE, &req_id, body).await {
            Ok(payload) => ensure_accepted(&payload, "subscribe").is_ok(),
            Err(_) => false,
        }
    }

    async fn disconnect(&mut self) {}

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        metadata: Option<Value>,
    ) -> SendResult {
        if chat_id.trim().is_empty() {
            return SendResult::failed("wecom needs a chat id", Some("bad_format"));
        }
        if content.trim().is_empty() {
            return SendResult::failed("empty message content", Some("bad_format"));
        }
        // A caller may pass the inbound req_id explicitly; otherwise the cached one for this chat
        // is used, which is what a group requires.
        let reply_req_id = metadata
            .as_ref()
            .and_then(|meta| meta.get("reply_req_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.cached_req_id(chat_id));

        let chunks = truncate_message(content, WECOM_MAX_MESSAGE_LENGTH, codepoint_len);
        let mut ids = Vec::new();
        for chunk in chunks {
            let attempt = match &reply_req_id {
                Some(inbound_req_id) => {
                    let response = self
                        .request_frame(CMD_RESPOND, inbound_req_id, Self::markdown_body(&chunk))
                        .await;
                    match response.and_then(|payload| {
                        ensure_accepted(&payload, "send reply markdown").map(|_| payload)
                    }) {
                        Ok(payload) => Ok((inbound_req_id.clone(), payload)),
                        Err(_) => self.send_proactive(chat_id, &chunk).await,
                    }
                }
                None => self.send_proactive(chat_id, &chunk).await,
            };
            match attempt {
                Ok((req_id, payload)) => {
                    if let Some((errcode, _)) = response_errcode(&payload)
                        && errcode == 846609
                    {
                        self.clear_stale_req_ids();
                    }
                    ids.push(req_id);
                }
                Err(err) => return err.into_result(),
            }
        }
        match ids.last() {
            Some(last) => SendResult::ok_split(last.clone(), ids),
            None => SendResult::ok(""),
        }
    }

    fn splits_long_messages(&self) -> bool {
        true
    }

    fn max_message_length(&self) -> usize {
        WECOM_MAX_MESSAGE_LENGTH
    }

    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: if chat_id.to_lowercase().starts_with("group") {
                "group".to_string()
            } else {
                "dm".to_string()
            },
        }
    }

    async fn send_typing(&self, _chat_id: &str, _metadata: Option<Value>) {}

    /// Uploads are implemented, so the router may hand media to this adapter.
    fn supports_media(&self) -> bool {
        true
    }

    /// Send one attachment through the reference's upload protocol.
    ///
    /// The frame sequence (media.py `_upload_media_bytes` + `_send_media_message`), each phase a
    /// correlated round trip with a 15 s deadline and an `errcode` check:
    /// 1. `aibot_upload_media_init` — `{type, filename, total_size, total_chunks, md5}`;
    /// 2. `aibot_upload_media_chunk` once per 512 KiB —
    ///    `{upload_id, chunk_index, base64_data}`, `chunk_index` starting at 0;
    /// 3. `aibot_upload_media_finish` — `{upload_id}` → `body.media_id` (`body.type` renames the
    ///    type when the gateway says so);
    /// 4. `aibot_respond_msg` with the inbound `req_id` when one is known, else `aibot_send_msg`
    ///    with `chatid`; both bodies are `{msgtype, <msgtype>: {media_id}}`.
    ///
    /// Any failing phase ends the send with a typed failure and no further frame, so a partial
    /// upload can never be mistaken for a delivered message. Empty payloads are refused, the
    /// reference's caps are enforced (image/video 10 MB, voice 2 MB, file 20 MB absolute, 100
    /// chunks) and an over-cap image/video/voice is downgraded to `file` with the reference's
    /// notice. The caption travels as a follow-up markdown message; the kind comes from
    /// [`MediaKind`] plus the filename/MIME, and `reply_to` resolves through the message-id cache
    /// (`quote:` targets deliberately do not). A URL source is downloaded through the configured
    /// shared transport under the 128 MiB media cap (SSRF/redirect/size guarded), validated for
    /// images, and then uploaded; without a configured transport it returns a clear refusal.
    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        if chat_id.trim().is_empty() {
            return SendResult::failed("wecom needs a chat id", Some("bad_format"));
        }
        match self.deliver_media(chat_id, media, reply_to).await {
            Ok(result) => result,
            Err(err) => err.into_result(),
        }
    }

    /// `send_image` with the reference's fallback: try the media path, then send the URL as text
    /// (`WeComMediaMixin.send_image`). An unsafe/undownloadable URL, missing transport, or failed
    /// upload ends up as a plain text send carrying the link plus the caption.
    async fn send_image(
        &self,
        chat_id: &str,
        url: &str,
        caption: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        let mut media = OutboundMedia::image_url(url);
        if let Some(caption) = caption {
            media = media.with_caption(caption);
        }
        let result = self.send_media(chat_id, &media, None).await;
        if result.success {
            return result;
        }
        let text = match caption {
            Some(caption) => format!("{caption}\n{url}"),
            None => url.to_string(),
        };
        self.send(chat_id, &text, None, None).await
    }
}

/// Extract text and quote text from a WeCom callback body.
fn extract_text_and_quote(body: &Value) -> (String, Option<String>) {
    let msgtype = body
        .get("msgtype")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut parts: Vec<String> = Vec::new();
    if msgtype == "mixed" {
        if let Some(items) = body.pointer("/mixed/msg_item").and_then(Value::as_array) {
            for item in items {
                if item.get("msgtype").and_then(Value::as_str) == Some("text")
                    && let Some(content) = item.pointer("/text/content").and_then(Value::as_str)
                {
                    let content = content.trim();
                    if !content.is_empty() {
                        parts.push(content.to_string());
                    }
                }
            }
        }
    } else {
        if let Some(content) = body.pointer("/text/content").and_then(Value::as_str) {
            let content = content.trim();
            if !content.is_empty() {
                parts.push(content.to_string());
            }
        }
        if msgtype == "voice"
            && let Some(content) = body.pointer("/voice/content").and_then(Value::as_str)
        {
            let content = content.trim();
            if !content.is_empty() {
                parts.push(content.to_string());
            }
        }
        if msgtype == "appmsg"
            && let Some(content) = body.pointer("/appmsg/title").and_then(Value::as_str)
        {
            let content = content.trim();
            if !content.is_empty() {
                parts.push(content.to_string());
            }
        }
    }
    let quote_text = body.get("quote").and_then(|quote| {
        let quote_type = quote
            .get("msgtype")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if quote_type == "text" || quote_type == "voice" {
            quote
                .pointer(&format!("/{quote_type}/content"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        } else {
            None
        }
    });
    (parts.join("\n").trim().to_string(), quote_text)
}

/// One inbound attachment cached locally from a callback.
struct CachedInboundMedia {
    path: String,
    mime: String,
    filename: String,
}

/// Collect `(kind, media)` references from a callback body, matching `WeComMediaMixin._extract_media`:
/// mixed items (`image`/`video`/`voice` only), the top-level `image`, `file`/`video`/`voice`
/// containers selected by `msgtype`, `appmsg` embedded attachments, and quoted media.
fn collect_media_refs(body: &Value) -> Vec<(String, Value)> {
    let mut refs = Vec::new();
    let msgtype = body
        .get("msgtype")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if msgtype == "mixed" {
        if let Some(items) = body.pointer("/mixed/msg_item").and_then(Value::as_array) {
            for item in items {
                if !item.is_object() {
                    continue;
                }
                let kind = item
                    .get("msgtype")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if matches!(kind.as_str(), "image" | "video" | "voice")
                    && let Some(media) = item.get(&kind).filter(|value| value.is_object())
                {
                    refs.push((kind, media.clone()));
                }
            }
        }
    } else {
        if let Some(media) = body.get("image").filter(|value| value.is_object()) {
            refs.push(("image".to_string(), media.clone()));
        }
        if msgtype == "file"
            && let Some(media) = body.get("file").filter(|value| value.is_object())
        {
            refs.push(("file".to_string(), media.clone()));
        }
        if msgtype == "video"
            && let Some(media) = body.get("video").filter(|value| value.is_object())
        {
            refs.push(("video".to_string(), media.clone()));
        }
        if msgtype == "voice"
            && let Some(media) = body.get("voice").filter(|value| value.is_object())
        {
            refs.push(("voice".to_string(), media.clone()));
        }
        if msgtype == "appmsg"
            && let Some(appmsg) = body.get("appmsg").filter(|value| value.is_object())
        {
            if let Some(media) = appmsg.get("file").filter(|value| value.is_object()) {
                refs.push(("file".to_string(), media.clone()));
            } else if let Some(media) = appmsg.get("image").filter(|value| value.is_object()) {
                refs.push(("image".to_string(), media.clone()));
            }
        }
    }
    if let Some(quote) = body.get("quote").filter(|value| value.is_object()) {
        let kind = quote
            .get("msgtype")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(kind.as_str(), "image" | "file" | "video" | "voice")
            && let Some(media) = quote.get(&kind).filter(|value| value.is_object())
        {
            refs.push((kind, media.clone()));
        }
    }
    refs
}

/// Preserve the raw inbound media references in event metadata (adding their `media_type`).
fn media_descriptors(refs: &[(String, Value)]) -> Vec<Value> {
    refs.iter()
        .map(|(kind, media)| {
            let mut descriptor = media.clone();
            if let Some(object) = descriptor.as_object_mut() {
                object.insert("media_type".to_string(), json!(kind));
            }
            descriptor
        })
        .collect()
}

/// `_derive_message_type`: attachment MIME types win over the callback `msgtype`.
fn derive_message_type(msgtype: &str, text: &str, media_types: &[String]) -> MessageType {
    if media_types
        .iter()
        .any(|mime| mime.starts_with("application/") || mime.starts_with("text/"))
    {
        return MessageType::Document;
    }
    if media_types.iter().any(|mime| mime.starts_with("image/")) {
        return if text.trim().is_empty() {
            MessageType::Photo
        } else {
            MessageType::Text
        };
    }
    if media_types.iter().any(|mime| mime.starts_with("video/")) {
        return if text.trim().is_empty() {
            MessageType::Video
        } else {
            MessageType::Text
        };
    }
    if msgtype == "voice" {
        return MessageType::Voice;
    }
    MessageType::Text
}

/// Store one inbound attachment (image validated by magic bytes) under a unique temp file whose
/// name starts with `vikram-wecom-`.
fn store_inbound_media(
    kind: &str,
    raw: &[u8],
    ext: &str,
    image_mime: &str,
    filename: &str,
    doc_mime: &str,
) -> Option<CachedInboundMedia> {
    if kind != "image" {
        let path = cache_wecom_media_file(raw, filename)?;
        return Some(CachedInboundMedia {
            path,
            mime: doc_mime.to_string(),
            filename: filename.to_string(),
        });
    }
    if !looks_like_image(raw) {
        return None;
    }
    let dot_ext = if ext.starts_with('.') {
        ext.to_string()
    } else if ext.is_empty() {
        ".jpg".to_string()
    } else {
        format!(".{ext}")
    };
    let path = cache_wecom_media_file(raw, &format!("image{dot_ext}"))?;
    let mime = if image_mime.is_empty() {
        mime_for_extension(dot_ext.trim_start_matches('.'))
            .unwrap_or("image/jpeg")
            .to_string()
    } else {
        image_mime.to_string()
    };
    Some(CachedInboundMedia {
        path,
        mime,
        filename: filename.to_string(),
    })
}

/// Write `bytes` to `temp_dir/vikram-wecom-<pid>-<nanos>-<seq>-<sanitized-name>` with `create_new`
/// and owner-only permissions where supported.
fn cache_wecom_media_file(bytes: &[u8], filename: &str) -> Option<String> {
    static MEDIA_SEQ: AtomicU64 = AtomicU64::new(0);
    let safe = clean_attachment_filename(filename).replace('@', "_");
    let mut safe = if safe.is_empty() {
        "attachment".to_string()
    } else {
        safe
    };
    let mut truncated = String::new();
    for ch in safe.chars() {
        if truncated.len() + ch.len_utf8() > 100 {
            break;
        }
        truncated.push(ch);
    }
    safe = truncated;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    for _ in 0..16 {
        let seq = MEDIA_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "{WECOM_CACHE_PREFIX}{}-{nanos}-{seq}-{safe}",
            std::process::id()
        );
        let path = std::env::temp_dir().join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                if file.write_all(bytes).is_err() {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                return Some(path.to_string_lossy().into_owned());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn looks_like_image(data: &[u8]) -> bool {
    if data.starts_with(b"\x89PNG\r\n\x1a\n")
        || data.starts_with(&[0xff, 0xd8, 0xff])
        || data.starts_with(b"GIF87a")
        || data.starts_with(b"GIF89a")
        || data.starts_with(b"BM")
    {
        return true;
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return true;
    }
    if data.len() >= 16 && &data[4..8] == b"ftyp" {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if size >= 16
            && size <= data.len()
            && matches!(
                &data[8..12],
                b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis"
            )
        {
            return true;
        }
    }
    false
}

fn detect_image_ext(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        ".jpg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        ".gif"
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        ".webp"
    } else {
        ".jpg"
    }
}

/// Magic-byte sniff for inbound audio/video containers (`_detect_av_mime`).
fn detect_av_mime(data: &[u8]) -> Option<(&'static str, &'static str)> {
    if data.len() > 12 && &data[4..8] == b"ftyp" {
        return Some(("video/mp4", ".mp4"));
    }
    if data.starts_with(b"#!AMR") {
        return Some(("audio/amr", ".amr"));
    }
    if data.starts_with(b"\x02#!") || data.get(1..7) == Some(b"#!SILK".as_slice()) {
        return Some(("audio/silk", ".silk"));
    }
    if data.starts_with(b"OggS") {
        return Some(("audio/ogg", ".ogg"));
    }
    if data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WAVE" {
        return Some(("audio/wav", ".wav"));
    }
    if data.starts_with(b"\x1aE\xdf\xa3") {
        return Some(("video/webm", ".webm"));
    }
    None
}

/// Decode a callback's inline base64 (optionally a `data:...;base64,` URL).
fn decode_wecom_base64(data: &str) -> Result<Vec<u8>, String> {
    let payload = data
        .split_once(',')
        .map(|(_, payload)| payload)
        .unwrap_or(data)
        .trim();
    let cleaned: String = payload.chars().filter(|ch| !ch.is_whitespace()).collect();
    let bytes = base64_decode(&cleaned)?;
    if bytes.len() > WECOM_INBOUND_MEDIA_MAX_BYTES {
        return Err("inbound media exceeds the WeCom limit".to_string());
    }
    Ok(bytes)
}

/// AES-256-CBC decrypt with the WeCom `aeskey` (base64 of 32 bytes, IV = first 16 key bytes),
/// PKCS#7 unpadded. Mirrors `_decrypt_file_bytes`.
fn decrypt_wecom_media_bytes(encrypted: &[u8], aes_key: &str) -> Result<Vec<u8>, String> {
    if encrypted.is_empty() {
        return Err("encrypted_data is empty".to_string());
    }
    if aes_key.is_empty() {
        return Err("aes_key is required".to_string());
    }
    let padding = (4 - aes_key.len() % 4) % 4;
    let padded_key = format!("{aes_key}{}", "=".repeat(padding));
    let key = base64_decode(&padded_key)?;
    if key.len() != 32 {
        return Err(format!(
            "Invalid WeCom AES key length: expected 32 bytes, got {}",
            key.len()
        ));
    }
    if !encrypted.len().is_multiple_of(16) {
        return Err("encrypted media is not block aligned".to_string());
    }
    let cipher = Aes256::new_from_slice(&key).map_err(|_| "invalid WeCom AES key".to_string())?;
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&key[..16]);
    let mut out = Vec::with_capacity(encrypted.len());
    for chunk in encrypted.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for (index, byte) in block.iter().enumerate() {
            out.push(byte ^ iv[index]);
        }
        iv.copy_from_slice(chunk);
    }
    let Some(&last) = out.last() else {
        return Err("decrypted media is empty".to_string());
    };
    let pad_len = last as usize;
    if pad_len < 1 || pad_len > 32 || pad_len > out.len() {
        return Err(format!("Invalid PKCS#7 padding value: {pad_len}"));
    }
    if out[out.len() - pad_len..]
        .iter()
        .any(|&byte| byte as usize != pad_len)
    {
        return Err("Invalid PKCS#7 padding: padding bytes mismatch".to_string());
    }
    out.truncate(out.len() - pad_len);
    Ok(out)
}

/// Percent-decode `aeskey` (`urllib.parse.unquote`, used for URL-encoded keys).
fn percent_decode(input: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Lowercased host of an `http`/`https` URL (no userinfo, port or IPv6 brackets).
fn url_host(url: &str) -> Result<String, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "the attachment URL is not absolute".to_string())?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("only http and https attachments are fetched".to_string());
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..end).unwrap_or_default();
    let host_port = match authority.rsplit_once('@') {
        Some((_, after)) => after,
        None => authority,
    };
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let close = bracketed
            .find(']')
            .ok_or_else(|| "the attachment URL has a malformed IPv6 host".to_string())?;
        let host = bracketed.get(..close).unwrap_or_default();
        if host.is_empty() {
            return Err("the attachment URL has no host".to_string());
        }
        return Ok(host.to_ascii_lowercase());
    }
    let host = match host_port.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) => {
            host
        }
        _ => host_port,
    };
    if host.is_empty() {
        return Err("the attachment URL has no host".to_string());
    }
    Ok(host.to_ascii_lowercase())
}

/// Path portion of a URL, without query or fragment.
fn url_path(url: &str) -> &str {
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest,
        None => url,
    };
    let Some(slash) = rest.find('/') else {
        return "";
    };
    let tail = &rest[slash..];
    let end = tail.find(['?', '#']).unwrap_or(tail.len());
    &tail[..end]
}

fn url_path_name(url: &str) -> String {
    url_path(url)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// `_guess_extension`: content-type mapping, then URL suffix, then the magic-byte fallback.
fn guess_extension(url: &str, content_type: &str, fallback: &str) -> String {
    let normalized = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if let Some(extension) = extension_for_mime(&normalized) {
        return format!(".{extension}");
    }
    let name = url_path_name(url);
    if let Some((_, extension)) = name.rsplit_once('.')
        && !extension.is_empty()
    {
        return format!(".{}", extension.to_ascii_lowercase());
    }
    fallback.to_string()
}

/// `_guess_filename`: URL basename, appending the guessed content-type extension when missing.
fn guess_filename(url: &str, content_type: &str) -> String {
    let name = url_path_name(url);
    if name.is_empty() {
        return "document".to_string();
    }
    if name.contains('.') {
        return name;
    }
    let normalized = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match extension_for_mime(&normalized) {
        Some(extension) => format!("{name}.{extension}"),
        None => format!("{name}.bin"),
    }
}

// ----- protocol helpers -----

/// The `req_id` a frame carries, if any (`_payload_req_id`).
fn response_req_id(payload: &Value) -> Option<&str> {
    payload
        .get("headers")?
        .get("req_id")?
        .as_str()
        .map(str::trim)
        .filter(|req_id| !req_id.is_empty())
}

/// A `body` field as trimmed text, treating an empty string as absent (the reference's
/// `str(... or "")` + `strip()`).
fn body_text<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get("body")?
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Raise when a response reports a non-zero `errcode` (`_checked_request`).
fn ensure_accepted(payload: &Value, operation: &str) -> Result<(), MediaError> {
    match response_errcode(payload) {
        None => Ok(()),
        Some((errcode, errmsg)) => Err(MediaError::Refused {
            operation: operation.to_string(),
            errcode,
            errmsg,
        }),
    }
}

/// The failure code a response frame reports; `None` means success (errcode 0 or absent).
///
/// `_response_error` reads the top-level `errcode`. When the top level carries none the port also
/// looks inside `body`, which can only turn a would-be success into a truthful failure — never the
/// reverse.
fn response_errcode(payload: &Value) -> Option<(i64, String)> {
    if payload.get("errcode").is_some() {
        return errcode_of(payload);
    }
    payload.get("body").and_then(errcode_of)
}

/// `(errcode, errmsg)` from one object, or `None` when the code is 0 or unusable.
fn errcode_of(container: &Value) -> Option<(i64, String)> {
    let raw = container.get("errcode")?;
    let errcode = raw
        .as_i64()
        .or_else(|| raw.as_str().and_then(|code| code.trim().parse().ok()))?;
    if errcode == 0 {
        return None;
    }
    let errmsg = container
        .get("errmsg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|errmsg| !errmsg.is_empty())
        .unwrap_or("unknown error");
    Some((errcode, errmsg.to_string()))
}

/// WeCom `errcode` → [`crate::platform::SEND_ERROR_KINDS`].
///
/// WeCom answers on the bot socket with a numeric `errcode` rather than an HTTP status, so both
/// vocabularies are mapped here: the HTTP-shaped codes the taxonomy names (400/403/404/413/429/5xx)
/// and the codes the gateway actually uses — 45009/45033/846607 are the frequency limits (846607 is
/// the 30 messages/min/chat cap), 40001/42001 a rejected or expired credential, 846604/846608 an
/// expired reply window and 846609 a lost subscription.
fn errcode_kind(errcode: i64) -> &'static str {
    match errcode {
        429 | 45009 | 45033 | 846607 => "rate_limited",
        401 | 403 | 40001 | 40013 | 40014 | 42001 | 48001 => "forbidden",
        404 | 40007 => "not_found",
        413 | 45002 => "too_long",
        400 | 40003 | 40006 | 40009 | 40035 | 44002 | 6000 => "bad_format",
        846604 | 846608 | 846609 => "transient",
        500..=599 => "transient",
        _ => "unknown",
    }
}

/// Kinds the delivery ledger may retry as-is.
fn is_retryable_kind(kind: &str) -> bool {
    matches!(kind, "rate_limited" | "transient")
}

/// A single-line, length-capped rendering of a frame for error text.
fn summarise(payload: &Value) -> String {
    let text = payload.to_string();
    if text.chars().count() <= 200 {
        return text;
    }
    let mut out: String = text.chars().take(200).collect();
    out.push('…');
    out
}

/// `warning_text` (base.py): the notice and the caption on separate lines, empty parts dropped.
fn join_notice(notice: &str, caption: Option<&str>) -> String {
    let caption = caption.map(str::trim).filter(|caption| !caption.is_empty());
    match caption {
        Some(caption) if !notice.is_empty() => format!("{notice}\n{caption}"),
        Some(caption) => caption.to_string(),
        None => notice.to_string(),
    }
}

// ----- MIME / media type mapping -----

/// `_prepare_outbound_media`: resolve the MIME type from what the caller gave us, detect the WeCom
/// media type, then apply the size verdict.
fn prepare_outbound_media<'a>(
    kind: MediaKind,
    data: &'a [u8],
    filename: Option<&str>,
    mime: Option<&str>,
) -> PreparedMedia<'a> {
    let content_type = normalize_content_type(mime, filename.unwrap_or_default());
    let filename = resolved_filename(kind, filename, &content_type);
    let detected = detect_wecom_media_type(kind, &content_type);
    let verdict = apply_file_size_limits(data.len(), detected, &content_type);
    PreparedMedia {
        data,
        filename,
        media_type: verdict.final_type,
        rejected: verdict.rejected,
        downgrade_note: verdict.downgrade_note,
    }
}

/// The wire `filename`. The reference always resolves one from the source path; a caller here may
/// pass none, so derive one from the kind plus the extension the MIME type implies.
fn resolved_filename(kind: MediaKind, filename: Option<&str>, mime: &str) -> String {
    if let Some(name) = filename.map(str::trim).filter(|name| !name.is_empty()) {
        // the wire field is a name, not a path
        return name.rsplit(['/', '\\']).next().unwrap_or(name).to_string();
    }
    let base = match kind {
        MediaKind::Image => "image",
        MediaKind::Video => "video",
        MediaKind::Audio => "voice",
        MediaKind::Document => "file",
    };
    match extension_for_mime(mime) {
        Some(extension) => format!("wecom_{base}.{extension}"),
        None => format!("wecom_{base}"),
    }
}

/// `_normalize_content_type`: the caller's MIME type unless it is missing or too generic to mean
/// anything, in which case the filename decides.
fn normalize_content_type(mime: Option<&str>, filename: &str) -> String {
    let normalized = mime
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if !normalized.is_empty()
        && normalized != "application/octet-stream"
        && normalized != "text/plain"
    {
        return normalized;
    }
    guess_mime_type(filename)
}

/// `_guess_mime_type` over the extension table; unknown extensions are `application/octet-stream`.
fn guess_mime_type(filename: &str) -> String {
    mime_for_extension(&extension_of(filename))
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// Lowercased extension without the dot, `""` when the name has none.
fn extension_of(filename: &str) -> String {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            extension.to_lowercase()
        }
        _ => String::new(),
    }
}

/// `_detect_wecom_media_type`, plus the trait's [`MediaKind`] as the fallback when the MIME type is
/// generic: `application/ogg` is the gateway's voice container, then the image/video/audio prefixes
/// decide, exactly as the reference does.
fn detect_wecom_media_type(kind: MediaKind, content_type: &str) -> WeComMediaType {
    if content_type == "application/ogg" {
        return WeComMediaType::Voice;
    }
    if content_type.starts_with("image/") {
        return WeComMediaType::Image;
    }
    if content_type.starts_with("video/") {
        return WeComMediaType::Video;
    }
    if content_type.starts_with("audio/") {
        return WeComMediaType::Voice;
    }
    match kind {
        MediaKind::Image => WeComMediaType::Image,
        MediaKind::Video => WeComMediaType::Video,
        MediaKind::Audio => WeComMediaType::Voice,
        MediaKind::Document => WeComMediaType::File,
    }
}

/// `_apply_file_size_limits`: over the absolute cap is a rejection (noticed, then failed), an
/// over-cap or non-AMR voice/image/video is downgraded to `file` with a notice, everything else
/// keeps its type.
fn apply_file_size_limits(
    size: usize,
    detected: WeComMediaType,
    content_type: &str,
) -> SizeVerdict {
    let size_mb = size as f64 / (1024.0 * 1024.0);
    if size > WECOM_ABSOLUTE_MAX_BYTES {
        return SizeVerdict {
            final_type: detected,
            rejected: Some(format!(
                "file too large ({size_mb:.2}MB): WeCom uploads at most {}MB",
                WECOM_ABSOLUTE_MAX_BYTES / (1024 * 1024)
            )),
            downgrade_note: None,
        };
    }
    if detected == WeComMediaType::Voice
        && !content_type.is_empty()
        && !WECOM_VOICE_SUPPORTED_MIMES.contains(&content_type)
    {
        return SizeVerdict {
            final_type: WeComMediaType::File,
            rejected: None,
            downgrade_note: Some(format!(
                "{content_type} cannot be played as a WeCom voice message (only audio/amr can); sent as a file"
            )),
        };
    }
    if let Some((cap, label, human)) = detected.type_limit()
        && size > cap
    {
        return SizeVerdict {
            final_type: WeComMediaType::File,
            rejected: None,
            downgrade_note: Some(format!(
                "{label} is {size_mb:.2}MB, over WeCom's {human} {label} cap; sent as a file"
            )),
        };
    }
    SizeVerdict {
        final_type: detected,
        rejected: None,
        downgrade_note: None,
    }
}

/// The part of Python's `mimetypes` this adapter needs: the extensions WeCom can be handed.
fn mime_for_extension(extension: &str) -> Option<&'static str> {
    let mime = match extension {
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mpg" | "mpeg" => "video/mpeg",
        "amr" => "audio/amr",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        _ => return None,
    };
    Some(mime)
}

/// The reverse direction, for naming a file the caller did not name.
fn extension_for_mime(mime: &str) -> Option<&'static str> {
    let extension = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "audio/amr" => "amr",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/ogg" => "ogg",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => return None,
    };
    Some(extension)
}

// ----- encoders (the crate may not add dependencies) -----

/// Lowercase hex MD5 of `data` — the init frame's `md5` field (`hashlib.md5(data).hexdigest()`).
fn md5_hex(data: &[u8]) -> String {
    md5::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{LineSocket, SocketError};
    use crate::transport::{HttpMethod, HttpResponse, Transport, TransportError};
    use aes::cipher::BlockEncrypt;
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

    struct MockSocket {
        sent: StdMutex<Vec<String>>,
        incoming: StdMutex<VecDeque<String>>,
        /// `req_id`s the gateway has not answered yet, oldest first.
        awaiting: StdMutex<VecDeque<String>>,
    }

    impl MockSocket {
        fn new(incoming: Vec<String>) -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                incoming: StdMutex::new(incoming.into()),
                awaiting: StdMutex::new(VecDeque::new()),
            })
        }
        fn sent(&self) -> Vec<String> {
            self.sent
                .lock()
                .map(|sent| sent.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl LineSocket for MockSocket {
        async fn send_line(&self, line: &str) -> Result<(), SocketError> {
            if let Ok(mut sent) = self.sent.lock() {
                sent.push(line.to_string());
            }
            if let Ok(payload) = serde_json::from_str::<Value>(line)
                && let Some(req_id) = payload
                    .get("headers")
                    .and_then(|headers| headers.get("req_id"))
                    .and_then(Value::as_str)
                && let Ok(mut awaiting) = self.awaiting.lock()
            {
                awaiting.push_back(req_id.to_string());
            }
            Ok(())
        }

        async fn next_line(&self) -> Result<Option<String>, SocketError> {
            let Some(line) = self
                .incoming
                .lock()
                .ok()
                .and_then(|mut queue| queue.pop_front())
            else {
                return Ok(None);
            };
            let Ok(mut payload) = serde_json::from_str::<Value>(&line) else {
                return Ok(Some(line));
            };
            // The adapter mints `req_id`s internally, so a scripted reply marks itself `@echo` and
            // the mock copies the `req_id` of the oldest unanswered request — the correlation the
            // gateway itself performs.
            if payload.get("@echo").and_then(Value::as_bool) == Some(true) {
                let echoed = self
                    .awaiting
                    .lock()
                    .ok()
                    .and_then(|mut queue| queue.pop_front());
                if let Some(echoed) = echoed
                    && let Some(object) = payload.as_object_mut()
                {
                    object.remove("@echo");
                    object.insert("headers".to_string(), json!({ "req_id": echoed }));
                }
            }
            Ok(Some(payload.to_string()))
        }
    }

    struct MockTransport {
        requests: StdMutex<Vec<HttpRequest>>,
        bodies: StdMutex<Vec<(String, Vec<u8>)>>,
        byte_caps: StdMutex<Vec<usize>>,
    }

    impl MockTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: StdMutex::new(Vec::new()),
                bodies: StdMutex::new(Vec::new()),
                byte_caps: StdMutex::new(Vec::new()),
            })
        }

        fn add_body(&self, url: &str, body: &[u8]) {
            if let Ok(mut bodies) = self.bodies.lock() {
                bodies.push((url.to_string(), body.to_vec()));
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .map(|requests| requests.clone())
                .unwrap_or_default()
        }

        fn byte_caps(&self) -> Vec<usize> {
            self.byte_caps
                .lock()
                .map(|caps| caps.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request("unused".to_string()))
        }

        async fn execute_bytes(
            &self,
            request: HttpRequest,
            max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request.clone());
            }
            if let Ok(mut caps) = self.byte_caps.lock() {
                caps.push(max_bytes);
            }
            let bodies = self
                .bodies
                .lock()
                .map_err(|_| TransportError::Request("body lock poisoned".to_string()))?;
            bodies
                .iter()
                .find(|(url, _)| url == &request.url)
                .map(|(_, body)| body.clone())
                .ok_or_else(|| TransportError::Request("no scripted body".to_string()))
        }
    }

    fn build(incoming: Vec<String>) -> (WeComAdapter, Arc<MockSocket>) {
        let socket = MockSocket::new(incoming);
        let adapter = WeComAdapter::new(
            Arc::clone(&socket) as SharedLineSocket,
            "bot-1",
            "secret-1",
            "device-1",
        );
        (adapter, socket)
    }

    fn png_bytes() -> Vec<u8> {
        vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x01, 0x02, 0x03,
        ]
    }

    fn encrypt_wecom_media_bytes(data: &[u8], key: &[u8; 32]) -> Vec<u8> {
        let cipher = Aes256::new_from_slice(key).expect("valid key");
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&key[..16]);
        let pad = 16 - data.len() % 16;
        let mut buffer = data.to_vec();
        buffer.extend(std::iter::repeat_n(pad as u8, pad));
        for chunk in buffer.chunks_exact_mut(16) {
            for (index, byte) in chunk.iter_mut().enumerate() {
                *byte ^= iv[index];
            }
            let mut block = GenericArray::clone_from_slice(chunk);
            cipher.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
            iv.copy_from_slice(chunk);
        }
        buffer
    }

    fn sent_json(socket: &MockSocket) -> Vec<Value> {
        socket
            .sent()
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn cmds(socket: &MockSocket) -> Vec<String> {
        sent_json(socket)
            .iter()
            .map(|frame| frame["cmd"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// A success reply for the pending request.
    fn ack(body: Value) -> String {
        json!({ "@echo": true, "errcode": 0, "errmsg": "ok", "body": body }).to_string()
    }

    /// A refusal for the pending request.
    fn refuse(errcode: i64, errmsg: &str) -> String {
        json!({ "@echo": true, "errcode": errcode, "errmsg": errmsg, "body": {} }).to_string()
    }

    /// init + `chunks` chunk acks + finish, i.e. everything up to the media message.
    fn upload_script(media_id: &str, chunks: usize, media_type: &str) -> Vec<String> {
        let mut script = vec![ack(json!({ "upload_id": "up-1" }))];
        for _ in 0..chunks {
            script.push(ack(json!({})));
        }
        script.push(ack(json!({ "media_id": media_id, "type": media_type })));
        script
    }

    fn inbound_callback(chat_id: &str, msg_id: &str, req_id: &str, text: &str) -> String {
        json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": req_id},
            "body": {"msgtype": "text", "chatid": chat_id, "chattype": "single",
                     "from": {"userid": chat_id}, "msgid": msg_id,
                     "text": {"content": text}}
        })
        .to_string()
    }

    fn image_bytes(data: &[u8]) -> OutboundMedia {
        OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(data.to_vec()))
            .with_filename("photo.png")
            .with_mime("image/png")
    }

    #[tokio::test]
    async fn connect_subscribes_with_the_bot_credentials() {
        let (mut adapter, socket) = build(vec![ack(json!({}))]);
        assert!(adapter.connect(false).await);
        let sent = sent_json(&socket);
        assert_eq!(sent[0]["cmd"], CMD_SUBSCRIBE);
        assert_eq!(sent[0]["body"]["bot_id"], "bot-1");
        assert_eq!(sent[0]["body"]["secret"], "secret-1");
        assert_eq!(sent[0]["body"]["device_id"], "device-1");
    }

    #[tokio::test]
    async fn connect_fails_on_nonzero_subscribe_errcode() {
        let (mut adapter, _) = build(vec![refuse(40001, "invalid credential")]);
        assert!(!adapter.connect(false).await);
    }

    #[tokio::test]
    async fn send_surfaces_gateway_errcode_and_falls_back_from_stale_reply() {
        let (adapter, _) = build(vec![refuse(40001, "denied")]);
        let result = adapter.send("chat-1", "hello", None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));

        let (adapter, _) = build(vec![
            refuse(846609, "subscription lost"),
            ack(json!({"msgid": "m-ok"})),
        ]);
        adapter.remember_req_id("group-1", "stale-req");
        let result = adapter.send("group-1", "hello", None, None).await;
        assert!(result.success, "{:?}", result.error);
    }

    #[tokio::test]
    async fn disconnected_event_stops_with_fatal_error_and_dedups_messages() {
        let event = json!({
            "cmd": CMD_EVENT_CALLBACK,
            "body": {"event_type": "disconnected_event"}
        })
        .to_string();
        let (adapter, _) = build(vec![event]);
        let err = adapter.next_event().await.unwrap_err();
        assert!(err.contains("disconnected_event"));
        assert!(adapter.is_kicked());

        let first = inbound_callback("u1", "same-id", "r1", "hello");
        let duplicate = inbound_callback("u1", "same-id", "r1", "hello");
        let (adapter, _) = build(vec![first, duplicate]);
        assert!(adapter.next_event().await.unwrap().is_some());
        assert!(adapter.next_event().await.is_err());
    }

    #[tokio::test]
    async fn send_starts_a_new_message_without_a_req_id() {
        let (adapter, socket) = build(vec![ack(json!({"msgid": "m-out"}))]);
        let result = adapter.send("chat-1", "hello", None, None).await;
        assert!(result.success);
        let sent = sent_json(&socket);
        assert_eq!(sent[0]["cmd"], CMD_SEND);
        assert_eq!(sent[0]["body"]["chatid"], "chat-1");
        assert_eq!(sent[0]["body"]["msgtype"], "markdown");
        assert_eq!(sent[0]["body"]["markdown"]["content"], "hello");
    }

    #[tokio::test]
    async fn send_answers_in_stream_when_a_req_id_is_known() {
        let reply = json!({"headers": {"req_id": "inbound-req"}, "errcode": 0}).to_string();
        let (adapter, socket) = build(vec![reply]);
        adapter.remember_req_id("group-1", "inbound-req");
        let result = adapter.send("group-1", "reply", None, None).await;
        assert!(result.success);
        let sent = sent_json(&socket);
        assert_eq!(sent[0]["cmd"], CMD_RESPOND);
        assert_eq!(sent[0]["headers"]["req_id"], "inbound-req");
        assert!(sent[0]["body"].get("chatid").is_none());
    }

    #[tokio::test]
    async fn long_text_is_chunked() {
        let content = "x".repeat(WECOM_MAX_MESSAGE_LENGTH + 1);
        let (adapter, socket) = build(vec![ack(json!({})), ack(json!({}))]);
        assert!(adapter.send("chat-1", &content, None, None).await.success);
        let sent = sent_json(&socket);
        assert_eq!(sent.len(), 2);
        for item in sent {
            assert!(
                item["body"]["markdown"]["content"]
                    .as_str()
                    .unwrap()
                    .chars()
                    .count()
                    <= WECOM_MAX_MESSAGE_LENGTH
            );
        }
    }

    #[tokio::test]
    async fn inbound_dm_and_group_callbacks_parse() {
        let dm = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r1"},
            "body": {"msgtype": "text", "chatid": "u1", "chattype": "single",
                     "from": {"userid": "u1"}, "msgid": "m1",
                     "text": {"content": "hello"}}
        })
        .to_string();
        let group = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r2"},
            "body": {"msgtype": "text", "chatid": "group-9", "chattype": "group",
                     "from": {"userid": "u2"}, "msgid": "m2",
                     "text": {"content": "@vikram /status"}}
        })
        .to_string();
        let ping = json!({"cmd": CMD_PING, "headers": {"req_id": "p"}}).to_string();
        let (adapter, _) = build(vec![ping, dm, group]);
        let first = adapter.next_event().await.unwrap().expect("dm");
        assert_eq!(first.text, "hello");
        assert_eq!(first.source.chat_type, "dm");
        assert_eq!(first.user_id.as_deref(), Some("u1"));
        let second = adapter.next_event().await.unwrap().expect("group");
        assert_eq!(second.text, "/status");
        assert_eq!(second.source.chat_type, "group");
        assert_eq!(second.metadata["req_id"], "r2");
    }

    #[tokio::test]
    async fn blank_inputs_do_not_touch_the_socket() {
        let (adapter, socket) = build(vec![]);
        assert!(!adapter.send("", "hi", None, None).await.success);
        assert!(!adapter.send("chat", "  ", None, None).await.success);
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn end_of_stream_is_an_error() {
        let (adapter, _) = build(vec![]);
        assert!(adapter.next_event().await.is_err());
    }

    // ----- media: capability -----

    #[tokio::test]
    async fn supports_media_is_advertised() {
        let (adapter, _) = build(vec![]);
        assert!(adapter.supports_media());
    }

    // ----- media: the three-phase upload -----

    #[tokio::test]
    async fn media_upload_walks_init_chunks_finish_then_sends() {
        let data = b"hello media".to_vec();
        let mut script = upload_script("mid-1", 1, "image");
        script.push(ack(json!({ "msgid": "m-out" })));
        let (adapter, socket) = build(script);

        let result = adapter
            .send_media("chat-1", &image_bytes(&data), None)
            .await;

        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            cmds(&socket),
            vec![
                CMD_UPLOAD_INIT,
                CMD_UPLOAD_CHUNK,
                CMD_UPLOAD_FINISH,
                CMD_SEND
            ]
        );
        let sent = sent_json(&socket);

        // phase 1: the reference's exact field set
        let init = &sent[0]["body"];
        assert_eq!(
            sent[0]["headers"]["req_id"]
                .as_str()
                .map(|id| id.starts_with(CMD_UPLOAD_INIT)),
            Some(true)
        );
        assert_eq!(init["type"], "image");
        assert_eq!(init["filename"], "photo.png");
        assert_eq!(init["total_size"], data.len());
        assert_eq!(init["total_chunks"], 1);
        assert_eq!(init["md5"], md5_hex(&data));

        // phase 2: body shape and 0-based chunk index
        let chunk = &sent[1]["body"];
        assert_eq!(chunk["upload_id"], "up-1");
        assert_eq!(chunk["chunk_index"], 0);
        assert_eq!(chunk["base64_data"], "aGVsbG8gbWVkaWE=");

        // phase 3: finish carries the upload id only
        assert_eq!(sent[2]["body"], json!({ "upload_id": "up-1" }));

        // the media message: the reference's `_media_body` plus `chatid`
        assert_eq!(sent[3]["body"]["msgtype"], "image");
        assert_eq!(sent[3]["body"]["image"]["media_id"], "mid-1");
        assert_eq!(sent[3]["body"]["chatid"], "chat-1");

        // reported success carries the gateway's req_id and the frames it came from
        assert!(
            result
                .message_id
                .as_deref()
                .is_some_and(|id| id.starts_with(CMD_SEND))
        );
        let raw = result.raw_response.as_ref().expect("raw response");
        assert_eq!(raw["upload"]["media_id"], "mid-1");
        assert_eq!(raw["media"]["body"]["msgid"], "m-out");
        assert_eq!(raw["caption"], Value::Null);
        assert_eq!(raw["downgrade"], Value::Null);
    }

    #[tokio::test]
    async fn upload_chunk_boundaries_split_on_512_kib() {
        let data = vec![7u8; WECOM_UPLOAD_CHUNK_SIZE + 1];
        let mut script = upload_script("mid-2", 2, "file");
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);

        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(data.clone()))
            .with_filename("report.pdf")
            .with_mime("application/pdf");
        assert!(adapter.send_media("chat-1", &media, None).await.success);

        let sent = sent_json(&socket);
        assert_eq!(
            cmds(&socket),
            vec![
                CMD_UPLOAD_INIT,
                CMD_UPLOAD_CHUNK,
                CMD_UPLOAD_CHUNK,
                CMD_UPLOAD_FINISH,
                CMD_SEND
            ]
        );
        assert_eq!(sent[0]["body"]["total_size"], WECOM_UPLOAD_CHUNK_SIZE + 1);
        assert_eq!(sent[0]["body"]["total_chunks"], 2);
        assert_eq!(sent[1]["body"]["chunk_index"], 0);
        assert_eq!(sent[2]["body"]["chunk_index"], 1);
        // 512 KiB encodes to 174_763 groups of four characters; the trailing byte to one group
        assert_eq!(
            sent[1]["body"]["base64_data"].as_str().map(str::len),
            Some(699_052)
        );
        assert_eq!(
            sent[2]["body"]["base64_data"].as_str().map(str::len),
            Some(4)
        );
        assert_eq!(sent[4]["body"]["msgtype"], "file");
        assert_eq!(sent[4]["body"]["file"]["media_id"], "mid-2");
    }

    #[tokio::test]
    async fn media_send_uses_the_cached_req_id_for_a_passive_reply() {
        let mut script = upload_script("mid-3", 1, "image");
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);
        adapter.remember_req_id("group-1", "inbound-req");

        let result = adapter
            .send_media("group-1", &image_bytes(b"png-bytes"), None)
            .await;

        assert!(result.success, "{:?}", result.error);
        let sent = sent_json(&socket);
        let reply = sent.last().expect("reply frame");
        assert_eq!(reply["cmd"], CMD_RESPOND);
        assert_eq!(reply["headers"]["req_id"], "inbound-req");
        assert_eq!(reply["body"]["image"]["media_id"], "mid-3");
        assert!(reply["body"].get("chatid").is_none());
    }

    #[tokio::test]
    async fn media_send_resolves_reply_to_through_the_message_cache() {
        let mut script = vec![inbound_callback("chat-a", "m-in", "r-in", "hello")];
        script.extend(upload_script("mid-4", 1, "image"));
        script.push(ack(json!({})));
        // a second media send for a chat with no cache: `quote:` never resolves to a req_id
        script.extend(upload_script("mid-5", 1, "image"));
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);

        let event = adapter.next_event().await.unwrap().expect("event");
        assert_eq!(event.message_id.as_deref(), Some("m-in"));

        // reply_to names the inbound message, so the reply goes to *its* req_id even though the
        // send targets another chat
        let first = adapter
            .send_media("other-chat", &image_bytes(b"a"), Some("m-in"))
            .await;
        assert!(first.success, "{:?}", first.error);
        let after_first = sent_json(&socket);
        let reply = &after_first[after_first.len() - 1];
        assert_eq!(reply["cmd"], CMD_RESPOND);
        assert_eq!(reply["headers"]["req_id"], "r-in");

        let second = adapter
            .send_media("other-chat", &image_bytes(b"b"), Some("quote:m-in"))
            .await;
        assert!(second.success, "{:?}", second.error);
        let after_second = sent_json(&socket);
        let proactive = &after_second[after_second.len() - 1];
        assert_eq!(proactive["cmd"], CMD_SEND);
        assert_eq!(proactive["body"]["chatid"], "other-chat");
    }

    #[tokio::test]
    async fn media_caption_is_sent_as_a_followup_markdown() {
        let mut script = upload_script("mid-6", 1, "image");
        script.push(ack(json!({})));
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);

        let media = image_bytes(b"cap").with_caption("here is the chart");
        let result = adapter.send_media("chat-1", &media, None).await;

        assert!(result.success, "{:?}", result.error);
        let sent = sent_json(&socket);
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[4]["cmd"], CMD_SEND);
        assert_eq!(sent[4]["body"]["msgtype"], "markdown");
        assert_eq!(sent[4]["body"]["markdown"]["content"], "here is the chart");
        let raw = result.raw_response.as_ref().expect("raw");
        assert_eq!(raw["caption_error"], Value::Null);
    }

    #[tokio::test]
    async fn media_without_caption_or_downgrade_sends_no_followup() {
        let mut script = upload_script("mid-7", 1, "image");
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);
        let media = image_bytes(b"x").with_caption("   ");
        assert!(adapter.send_media("chat-1", &media, None).await.success);
        assert_eq!(sent_json(&socket).len(), 4);
    }

    // ----- media: a failure at each phase stops the flow -----

    #[tokio::test]
    async fn init_failure_stops_before_any_chunk() {
        let (adapter, socket) = build(vec![refuse(45009, "api freq out of limit")]);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"bytes"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);
        assert_eq!(cmds(&socket), vec![CMD_UPLOAD_INIT]);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("media upload init failed"))
        );
    }

    #[tokio::test]
    async fn chunk_failure_stops_before_finish_and_send() {
        let data = vec![1u8; WECOM_UPLOAD_CHUNK_SIZE + 1];
        let script = vec![
            ack(json!({ "upload_id": "up-9" })),
            refuse(40006, "invalid filesize"),
        ];
        let (adapter, socket) = build(script);
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(data));
        let result = adapter.send_media("chat-1", &media, None).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(!result.retryable);
        assert_eq!(cmds(&socket), vec![CMD_UPLOAD_INIT, CMD_UPLOAD_CHUNK]);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("media upload chunk 0 failed"))
        );
    }

    #[tokio::test]
    async fn finish_failure_stops_before_the_media_send() {
        let script = vec![
            ack(json!({ "upload_id": "up-1" })),
            ack(json!({})),
            refuse(40001, "invalid credential"),
        ];
        let (adapter, socket) = build(script);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"bytes"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert_eq!(
            cmds(&socket),
            vec![CMD_UPLOAD_INIT, CMD_UPLOAD_CHUNK, CMD_UPLOAD_FINISH]
        );
    }

    #[tokio::test]
    async fn media_message_failure_is_reported_not_faked() {
        let mut script = upload_script("mid-8", 1, "image");
        script.push(refuse(846609, "subscription lost"));
        let (adapter, socket) = build(script);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"bytes"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert_eq!(
            cmds(&socket),
            vec![
                CMD_UPLOAD_INIT,
                CMD_UPLOAD_CHUNK,
                CMD_UPLOAD_FINISH,
                CMD_SEND
            ]
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("send media message failed"))
        );
    }

    #[tokio::test]
    async fn missing_upload_id_never_reaches_a_chunk() {
        let (adapter, socket) = build(vec![ack(json!({ "total_size": 3 }))]);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"abc"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert_eq!(cmds(&socket), vec![CMD_UPLOAD_INIT]);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("no upload_id"))
        );
    }

    #[tokio::test]
    async fn missing_media_id_never_sends_the_message() {
        let script = vec![
            ack(json!({ "upload_id": "up-1" })),
            ack(json!({})),
            ack(json!({ "type": "image" })),
        ];
        let (adapter, socket) = build(script);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"abc"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert_eq!(
            cmds(&socket),
            vec![CMD_UPLOAD_INIT, CMD_UPLOAD_CHUNK, CMD_UPLOAD_FINISH]
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("no media_id"))
        );
    }

    #[tokio::test]
    async fn closed_socket_maps_to_transient() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"abc"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert_eq!(cmds(&socket), vec![CMD_UPLOAD_INIT]);
    }

    #[tokio::test]
    async fn a_body_level_errcode_is_not_mistaken_for_success() {
        let (adapter, socket) = build(vec![
            json!({ "@echo": true, "body": { "errcode": 45009, "errmsg": "too many" } })
                .to_string(),
        ]);
        let result = adapter
            .send_media("chat-1", &image_bytes(b"abc"), None)
            .await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert_eq!(cmds(&socket), vec![CMD_UPLOAD_INIT]);
    }

    // ----- media: local refusals -----

    #[tokio::test]
    async fn empty_bytes_are_refused_without_touching_the_socket() {
        let (adapter, socket) = build(vec![]);
        let result = adapter.send_media("chat-1", &image_bytes(b""), None).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("empty media"))
        );
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn url_sources_without_a_transport_are_refused_truthfully() {
        let (adapter, socket) = build(vec![]);
        let media = OutboundMedia::image_url("https://example.test/a.png");
        let result = adapter.send_media("chat-1", &media, None).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("no HTTP")),
            "{:?}",
            result.error
        );
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn url_image_downloads_through_transport_then_uploads_bytes() {
        let png = png_bytes();
        let url = "https://cdn.example.test/pics/cat.png?token=secret";
        let transport = MockTransport::new();
        transport.add_body(url, &png);
        let mut script = upload_script("mid-url", 1, "image");
        script.push(ack(json!({})));
        let (mut adapter, socket) = build(script);
        adapter.set_transport(transport.clone());

        let result = adapter
            .send_media("chat-1", &OutboundMedia::image_url(url), None)
            .await;

        assert!(result.success, "{:?}", result.error);
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert_eq!(requests[0].url, url);
        assert_eq!(transport.byte_caps(), vec![WECOM_REMOTE_MEDIA_MAX_BYTES]);
        let sent = sent_json(&socket);
        assert_eq!(sent[0]["cmd"], CMD_UPLOAD_INIT);
        assert_eq!(sent[0]["body"]["filename"], "cat.png");
        assert_eq!(sent[0]["body"]["type"], "image");
        assert_eq!(sent[0]["body"]["total_size"], png.len());
        assert_eq!(sent[3]["body"]["image"]["media_id"], "mid-url");
    }

    #[tokio::test]
    async fn send_image_falls_back_to_text_on_unsafe_or_failed_url_download() {
        let transport = MockTransport::new();
        for url in [
            "http://127.0.0.1/secret.png",
            "https://cdn.example.test/missing.png?token=secret",
        ] {
            let (mut adapter, socket) = build(vec![ack(json!({}))]);
            adapter.set_transport(transport.clone());
            let result = adapter
                .send_image("chat-1", url, Some("see this"), None)
                .await;
            assert!(result.success, "{url}: {:?}", result.error);
            let sent = sent_json(&socket);
            assert_eq!(sent.len(), 1, "{url}");
            assert_eq!(sent[0]["cmd"], CMD_SEND);
            assert_eq!(
                sent[0]["body"]["markdown"]["content"],
                format!("see this\n{url}")
            );
        }
        // The SSRF target never reached the transport; the missing URL was attempted once.
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url,
            "https://cdn.example.test/missing.png?token=secret"
        );
    }

    #[tokio::test]
    async fn url_non_image_bytes_for_image_kind_are_rejected_without_uploading() {
        let url = "https://cdn.example.test/fake.png";
        let transport = MockTransport::new();
        transport.add_body(url, b"<html>not an image</html>");
        let (mut adapter, socket) = build(vec![]);
        adapter.set_transport(transport);
        let result = adapter
            .send_media("chat-1", &OutboundMedia::image_url(url), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(socket.sent().is_empty(), "no upload frames may be sent");
    }

    #[tokio::test]
    async fn blank_chat_id_is_refused() {
        let (adapter, socket) = build(vec![]);
        let result = adapter.send_media("  ", &image_bytes(b"abc"), None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn send_image_falls_back_to_a_text_send_for_a_url() {
        let (adapter, socket) = build(vec![ack(json!({}))]);
        let result = adapter
            .send_image(
                "chat-1",
                "https://example.test/a.png",
                Some("see this"),
                None,
            )
            .await;

        assert!(result.success);
        let sent = sent_json(&socket);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["cmd"], CMD_SEND);
        assert_eq!(
            sent[0]["body"]["markdown"]["content"],
            "see this\nhttps://example.test/a.png"
        );
    }

    #[tokio::test]
    async fn oversize_payload_is_rejected_after_a_notice() {
        let data = vec![0u8; WECOM_ABSOLUTE_MAX_BYTES + 1];
        let (adapter, socket) = build(vec![ack(json!({}))]);
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(data))
            .with_filename("huge.bin");
        let result = adapter.send_media("chat-1", &media, None).await;

        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("too_long"));
        // the rejection goes out as follow-up markdown instead of an upload attempt
        let sent = sent_json(&socket);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["cmd"], CMD_SEND);
        let notice = sent[0]["body"]["markdown"]["content"]
            .as_str()
            .unwrap_or_default();
        assert!(notice.contains("file too large"), "{notice}");
    }

    #[tokio::test]
    async fn non_amr_audio_is_downgraded_to_a_file() {
        let data = vec![3u8; 1024];
        let mut script = upload_script("mid-9", 1, "file");
        script.push(ack(json!({})));
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);
        let media = OutboundMedia::new(MediaKind::Audio, MediaSource::Bytes(data))
            .with_filename("voice.mp3")
            .with_mime("audio/mpeg");

        let result = adapter.send_media("chat-1", &media, None).await;

        assert!(result.success, "{:?}", result.error);
        let sent = sent_json(&socket);
        assert_eq!(sent[0]["body"]["type"], "file");
        assert_eq!(sent[3]["body"]["msgtype"], "file");
        assert_eq!(sent[3]["body"]["file"]["media_id"], "mid-9");
        // the downgrade rides a second follow-up markdown (no caption was given)
        assert_eq!(sent.len(), 5);
        let notice = sent[4]["body"]["markdown"]["content"]
            .as_str()
            .unwrap_or_default();
        assert!(notice.contains("sent as a file"), "{notice}");
        let raw = result.raw_response.as_ref().expect("raw");
        assert_eq!(raw["downgrade_error"], Value::Null);
    }

    #[tokio::test]
    async fn amr_audio_keeps_the_voice_type() {
        let mut script = upload_script("mid-10", 1, "voice");
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);
        let media = OutboundMedia::new(MediaKind::Audio, MediaSource::Bytes(vec![4u8; 64]))
            .with_filename("clip.amr");

        assert!(adapter.send_media("chat-1", &media, None).await.success);
        let sent = sent_json(&socket);
        assert_eq!(sent[0]["body"]["type"], "voice");
        assert_eq!(sent[0]["body"]["filename"], "clip.amr");
        assert_eq!(sent.len(), 4);
    }

    // ----- media: sizing, MIME mapping and the taxonomy -----

    #[test]
    fn size_caps_match_the_reference() {
        let mb = 1024 * 1024;
        // within the per-type caps: type survives
        assert_eq!(
            apply_file_size_limits(10 * mb, WeComMediaType::Image, "image/png"),
            SizeVerdict {
                final_type: WeComMediaType::Image,
                rejected: None,
                downgrade_note: None
            }
        );
        // over the image cap: downgraded to a file with a notice
        let image = apply_file_size_limits(10 * mb + 1, WeComMediaType::Image, "image/png");
        assert_eq!(image.final_type, WeComMediaType::File);
        assert!(image.rejected.is_none());
        assert!(
            image
                .downgrade_note
                .as_deref()
                .is_some_and(|note| note.contains("10MB"))
        );
        // over the video cap
        assert_eq!(
            apply_file_size_limits(10 * mb + 1, WeComMediaType::Video, "video/mp4").final_type,
            WeComMediaType::File
        );
        // over the voice cap
        let voice = apply_file_size_limits(2 * mb + 1, WeComMediaType::Voice, "audio/amr");
        assert_eq!(voice.final_type, WeComMediaType::File);
        assert!(
            voice
                .downgrade_note
                .as_deref()
                .is_some_and(|note| note.contains("2MB"))
        );
        // a file has no type cap of its own, only the absolute one
        assert_eq!(
            apply_file_size_limits(20 * mb, WeComMediaType::File, "application/pdf").final_type,
            WeComMediaType::File
        );
        // over the absolute cap: rejected outright
        let oversize = apply_file_size_limits(20 * mb + 1, WeComMediaType::File, "application/pdf");
        assert_eq!(oversize.final_type, WeComMediaType::File);
        assert!(
            oversize
                .rejected
                .as_deref()
                .is_some_and(|reason| reason.contains("file too large"))
        );
        assert!(oversize.downgrade_note.is_none());
        // a non-AMR voice is a file no matter how small
        let downgraded = apply_file_size_limits(1024, WeComMediaType::Voice, "audio/mpeg");
        assert_eq!(downgraded.final_type, WeComMediaType::File);
        assert!(
            downgraded
                .downgrade_note
                .as_deref()
                .is_some_and(|note| note.contains("audio/amr"))
        );
    }

    #[test]
    fn chunk_count_cap_is_enforced() {
        // 100 chunks of 512 KiB is the largest upload the gateway accepts; the absolute byte cap
        // (20 MB) is reached first, so this guard is a backstop, not the primary one.
        let largest_upload_chunks = WECOM_ABSOLUTE_MAX_BYTES.div_ceil(WECOM_UPLOAD_CHUNK_SIZE);
        assert_eq!(largest_upload_chunks, 40);
        assert!(largest_upload_chunks < WECOM_MAX_UPLOAD_CHUNKS);
    }

    #[test]
    fn media_type_detection_matches_the_reference() {
        // the reference's first rule: application/ogg is a voice message
        assert_eq!(
            detect_wecom_media_type(MediaKind::Document, "application/ogg"),
            WeComMediaType::Voice
        );
        // then the MIME prefixes decide, whatever the caller's kind says
        assert_eq!(
            detect_wecom_media_type(MediaKind::Document, "image/png"),
            WeComMediaType::Image
        );
        assert_eq!(
            detect_wecom_media_type(MediaKind::Image, "video/mp4"),
            WeComMediaType::Video
        );
        assert_eq!(
            detect_wecom_media_type(MediaKind::Document, "audio/amr"),
            WeComMediaType::Voice
        );
        // a generic MIME falls back to the trait's kind
        assert_eq!(
            detect_wecom_media_type(MediaKind::Document, "application/pdf"),
            WeComMediaType::File
        );
        assert_eq!(
            detect_wecom_media_type(MediaKind::Image, "application/octet-stream"),
            WeComMediaType::Image
        );
    }

    #[test]
    fn mime_types_are_normalized_and_guessed_like_the_reference() {
        assert_eq!(
            normalize_content_type(Some("image/png; charset=x"), ""),
            "image/png"
        );
        assert_eq!(normalize_content_type(Some("IMAGE/JPEG"), ""), "image/jpeg");
        // generic labels defer to the filename
        assert_eq!(
            normalize_content_type(Some("application/octet-stream"), "clip.amr"),
            "audio/amr"
        );
        assert_eq!(
            normalize_content_type(Some("text/plain"), "notes.pdf"),
            "application/pdf"
        );
        assert_eq!(normalize_content_type(None, "photo.png"), "image/png");
        assert_eq!(
            normalize_content_type(None, "mystery.bin"),
            "application/octet-stream"
        );
        // a nameless payload keeps the generic type and a derived name
        assert_eq!(normalize_content_type(None, ""), "application/octet-stream");
        let prepared = prepare_outbound_media(MediaKind::Audio, b"abc", None, Some("audio/mpeg"));
        assert_eq!(prepared.filename, "wecom_voice.mp3");
        // path-ish names are reduced to a bare name
        let prepared =
            prepare_outbound_media(MediaKind::Document, b"abc", Some("/tmp/x/report.pdf"), None);
        assert_eq!(prepared.filename, "report.pdf");
        assert_eq!(prepared.media_type, WeComMediaType::File);
    }

    #[test]
    fn errcode_taxonomy_covers_the_reference_codes() {
        for (errcode, kind) in [
            (429, "rate_limited"),
            (45009, "rate_limited"),
            (45033, "rate_limited"),
            (846607, "rate_limited"),
            (400, "bad_format"),
            (403, "forbidden"),
            (40001, "forbidden"),
            (42001, "forbidden"),
            (404, "not_found"),
            (40007, "not_found"),
            (413, "too_long"),
            (45002, "too_long"),
            (846609, "transient"),
            (846604, "transient"),
            (500, "transient"),
            (503, "transient"),
            (123456, "unknown"),
        ] {
            assert_eq!(errcode_kind(errcode), kind, "errcode {errcode}");
        }
        assert!(is_retryable_kind("rate_limited"));
        assert!(is_retryable_kind("transient"));
        assert!(!is_retryable_kind("bad_format"));
        assert!(!is_retryable_kind("forbidden"));
    }

    #[test]
    fn refusals_report_the_shared_kinds() {
        let refused = MediaError::Refused {
            operation: "media upload init".to_string(),
            errcode: 846607,
            errmsg: "too many messages".to_string(),
        };
        let result = refused.into_result();
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);

        let rejected = MediaError::Rejected {
            message: "cannot upload empty media".to_string(),
            kind: "bad_format",
        };
        let result = rejected.into_result();
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(!result.retryable);
    }

    // ----- media: the reader must not swallow inbound frames -----

    #[tokio::test]
    async fn callbacks_arriving_during_an_upload_are_delivered_to_next_event() {
        let mut script = vec![inbound_callback(
            "chat-a",
            "m-in",
            "r-in",
            "while uploading",
        )];
        script.extend(upload_script("mid-11", 1, "image"));
        script.push(ack(json!({})));
        let (adapter, socket) = build(script);

        let result = adapter
            .send_media("chat-b", &image_bytes(b"abc"), None)
            .await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            cmds(&socket),
            vec![
                CMD_UPLOAD_INIT,
                CMD_UPLOAD_CHUNK,
                CMD_UPLOAD_FINISH,
                CMD_SEND
            ]
        );

        let event = adapter.next_event().await.unwrap().expect("stashed event");
        assert_eq!(event.text, "while uploading");
        assert_eq!(event.metadata["req_id"], "r-in");
        assert!(adapter.next_event().await.is_err());
    }

    // ----- encoders -----

    #[test]
    fn md5_matches_the_rfc_1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            md5_hex(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"),
            "d174ab98d277d9f5a5611c2c9f419d9f"
        );
        assert_eq!(
            md5_hex(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            ),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"hello media"), "aGVsbG8gbWVkaWE=");
        assert_eq!(base64_encode(&[0xff, 0x00, 0x7f]), "/wB/");
    }

    // ----- inbound media caching and field mapping -----

    #[tokio::test]
    async fn inbound_base64_image_is_cached_with_media_metadata() {
        let raw = png_bytes();
        let callback = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-img"},
            "body": {
                "msgtype": "image",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-img",
                "image": {
                    "base64": format!("data:image/png;base64,{}", base64_encode(&raw)),
                    "filename": "photo.png"
                }
            }
        })
        .to_string();
        let (adapter, _) = build(vec![callback]);
        let event = adapter.next_event().await.unwrap().expect("event");

        assert_eq!(event.text, "");
        assert_eq!(event.message_type, MessageType::Photo);
        assert_eq!(event.media_types, vec!["image/png".to_string()]);
        assert_eq!(event.media_filenames, vec!["photo.png".to_string()]);
        let path = event.media_urls.first().expect("cached path").clone();
        let name = std::path::Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        assert!(name.starts_with("vikram-wecom-"), "{name}");
        assert!(std::path::Path::new(&path).starts_with(std::env::temp_dir()));
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        let descriptors = event
            .metadata
            .get("wecom_media")
            .and_then(Value::as_array)
            .expect("descriptor metadata");
        assert_eq!(descriptors[0]["media_type"], "image");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn inbound_base64_image_with_caption_derives_text_type() {
        let callback = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-cap"},
            "body": {
                "msgtype": "image",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-cap",
                "text": {"content": "look at this"},
                "image": {"base64": base64_encode(&png_bytes()), "filename": "photo.png"}
            }
        })
        .to_string();
        let (adapter, _) = build(vec![callback]);
        let event = adapter.next_event().await.unwrap().expect("event");

        assert_eq!(event.text, "look at this");
        assert_eq!(event.message_type, MessageType::Text);
        assert_eq!(event.media_urls.len(), 1);
        for path in event.media_urls {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn inbound_base64_voice_sniffs_amr_and_keeps_voice_type() {
        let raw = b"#!AMR\nvoice-data".to_vec();
        let callback = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-voice"},
            "body": {
                "msgtype": "voice",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-voice",
                "voice": {"base64": base64_encode(&raw)}
            }
        })
        .to_string();
        let (adapter, _) = build(vec![callback]);
        let event = adapter.next_event().await.unwrap().expect("event");

        assert_eq!(event.message_type, MessageType::Voice);
        assert_eq!(event.media_types, vec!["audio/amr".to_string()]);
        assert_eq!(event.media_filenames, vec!["wecom_file.amr".to_string()]);
        let path = event.media_urls.first().expect("cached path").clone();
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn inbound_url_media_downloads_decrypts_and_caches() {
        let plaintext = png_bytes();
        let key = [0xfb_u8; 32];
        let key_b64 = base64_encode(&key);
        let encoded_key = key_b64
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D");
        let ciphertext = encrypt_wecom_media_bytes(&plaintext, &key);
        let url = "https://cdn.example.test/media/photo.png";
        let mock = MockTransport::new();
        mock.add_body(url, &ciphertext);
        let callback = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-url"},
            "body": {
                "msgtype": "image",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-url",
                "image": {"url": url, "aeskey": encoded_key}
            }
        })
        .to_string();
        let (adapter, _) = build(vec![callback]);
        let adapter = adapter.with_transport(Arc::clone(&mock) as SharedTransport);
        let event = adapter.next_event().await.unwrap().expect("event");

        assert_eq!(event.message_type, MessageType::Photo);
        assert_eq!(event.media_types, vec!["image/png".to_string()]);
        let path = event.media_urls.first().expect("cached path").clone();
        assert_eq!(std::fs::read(&path).unwrap(), plaintext);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert_eq!(requests[0].url, url);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn private_media_urls_are_refused_before_download() {
        let callback = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-ssrf"},
            "body": {
                "msgtype": "image",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-ssrf",
                "text": {"content": "see"},
                "image": {"url": "http://127.0.0.1/private.png"}
            }
        })
        .to_string();
        let mock = MockTransport::new();
        let (adapter, _) = build(vec![callback]);
        let adapter = adapter.with_transport(Arc::clone(&mock) as SharedTransport);
        let event = adapter.next_event().await.unwrap().expect("event");

        assert_eq!(event.text, "see");
        assert!(event.media_urls.is_empty());
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn inbound_appmsg_and_quote_media_are_cached() {
        let file_raw = b"%PDF-1.4 test".to_vec();
        let quote_raw = png_bytes();
        let callback = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-app"},
            "body": {
                "msgtype": "appmsg",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-app",
                "text": {"content": "see attached"},
                "appmsg": {
                    "title": "report.pdf",
                    "file": {
                        "base64": base64_encode(&file_raw),
                        "filename": "report.pdf"
                    }
                },
                "quote": {
                    "msgtype": "image",
                    "image": {
                        "base64": base64_encode(&quote_raw),
                        "filename": "thumb.png"
                    }
                }
            }
        })
        .to_string();
        let (adapter, _) = build(vec![callback]);
        let event = adapter.next_event().await.unwrap().expect("event");

        assert_eq!(event.text, "see attached\nreport.pdf");
        assert_eq!(event.message_type, MessageType::Document);
        assert_eq!(
            event.media_types,
            vec!["application/pdf".to_string(), "image/png".to_string()]
        );
        assert_eq!(
            event.media_filenames,
            vec!["report.pdf".to_string(), "thumb.png".to_string()]
        );
        assert_eq!(event.reply_to_message_id, None);
        assert_eq!(event.reply_to_text, None);
        assert_eq!(std::fs::read(&event.media_urls[0]).unwrap(), file_raw);
        assert_eq!(std::fs::read(&event.media_urls[1]).unwrap(), quote_raw);
        for path in event.media_urls {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn inbound_quote_text_maps_reply_fields_and_quote_only_becomes_text() {
        let with_text = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-q1"},
            "body": {
                "msgtype": "text",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-q1",
                "text": {"content": "reply"},
                "quote": {"msgtype": "text", "text": {"content": "original"}}
            }
        })
        .to_string();
        let quote_only = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-q2"},
            "body": {
                "msgtype": "text",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "msgid": "m-q2",
                "quote": {"msgtype": "text", "text": {"content": "only quote"}}
            }
        })
        .to_string();
        let (adapter, _) = build(vec![with_text, quote_only]);
        let first = adapter.next_event().await.unwrap().expect("first");
        assert_eq!(first.reply_to_text.as_deref(), Some("original"));
        assert_eq!(first.reply_to_message_id.as_deref(), Some("quote:m-q1"));
        let second = adapter.next_event().await.unwrap().expect("second");
        assert_eq!(second.text, "only quote");
        assert_eq!(second.reply_to_text, None);
        assert_eq!(second.reply_to_message_id, None);
    }

    #[tokio::test]
    async fn group_bare_mention_is_dropped_and_mention_stripping_matches_reference() {
        let bare = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-mention-1"},
            "body": {
                "msgtype": "text",
                "chatid": "group-1",
                "chattype": "group",
                "from": {"userid": "u1"},
                "msgid": "m-mention-1",
                "text": {"content": "@Bot"}
            }
        })
        .to_string();
        let next = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "r-mention-2"},
            "body": {
                "msgtype": "text",
                "chatid": "group-1",
                "chattype": "group",
                "from": {"userid": "u1"},
                "msgid": "m-mention-2",
                "text": {"content": "@Bot  hello"}
            }
        })
        .to_string();
        let (adapter, _) = build(vec![bare, next]);
        let event = adapter.next_event().await.unwrap().expect("second frame");
        assert_eq!(event.text, "hello");
        assert!(adapter.next_event().await.is_err());
    }

    #[tokio::test]
    async fn dedup_uses_req_id_without_msgid_and_generates_ids_when_both_absent() {
        let duplicated = json!({
            "cmd": CMD_CALLBACK,
            "headers": {"req_id": "req-dup"},
            "body": {
                "msgtype": "text",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "text": {"content": "one"}
            }
        })
        .to_string();
        let no_ids_a = json!({
            "cmd": CMD_CALLBACK,
            "body": {
                "msgtype": "text",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "text": {"content": "a"}
            }
        })
        .to_string();
        let no_ids_b = json!({
            "cmd": CMD_CALLBACK,
            "body": {
                "msgtype": "text",
                "chatid": "u1",
                "chattype": "single",
                "from": {"userid": "u1"},
                "text": {"content": "b"}
            }
        })
        .to_string();
        let (adapter, _) = build(vec![duplicated.clone(), duplicated, no_ids_a, no_ids_b]);

        let first = adapter.next_event().await.unwrap().expect("first");
        assert_eq!(first.message_id.as_deref(), Some("req-dup"));
        let second = adapter.next_event().await.unwrap().expect("second");
        assert_eq!(second.text, "a");
        let third = adapter.next_event().await.unwrap().expect("third");
        assert_eq!(third.text, "b");
        let second_id = second.message_id.expect("generated id");
        let third_id = third.message_id.expect("generated id");
        assert!(!second_id.is_empty());
        assert!(!third_id.is_empty());
        assert_ne!(second_id, third_id);
        assert!(adapter.next_event().await.is_err());
    }
}
