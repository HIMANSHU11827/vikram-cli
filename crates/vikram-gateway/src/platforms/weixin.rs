//! Weixin (WeChat) adapter — Tencent iLink Bot API.
//!
//! The bot speaks JSON over HTTPS at `ilinkai.weixin.qq.com`: `ilink/bot/sendmessage` to deliver
//! text, `ilink/bot/getupdates` to long-poll inbound messages. Every reply must echo the peer's
//! latest `context_token`; the adapter caches one per chat and retries once without it when iLink
//! reports the session stale.
//!
//! Outbound media is ported from the reference's `_send_file` path (`adapter.py:1142-1190`):
//! `ilink/bot/getuploadurl`, an AES-128-ECB + PKCS#7 encrypted POST to the Weixin CDN, then the
//! caption and the media `item_list` message. [`PlatformAdapter::send_media`] carries the
//! phase-by-phase mapping and the few deliberate deviations.
//!
//! Inbound media is downloaded from the Weixin CDN, AES-128-ECB decrypted, and cached to temp files
//! (the reference's `_process_message` / `_collect_media` / `_download_and_decrypt_media` path).
//!
//! Account linking mirrors the reference's `qr_login` state machine (`ilink/bot/get_bot_qrcode` /
//! `ilink/bot/get_qrcode_status`) and stores returned credentials under
//! `<home>/weixin/accounts/<account_id>.json` with atomic `0600` writes. `context_token`s persist
//! beside them in `<account_id>.context-tokens.json` (same atomic `0600` format). Outbound
//! `.silk` documents use the native `voice_item` shape; the reference has no SILK encoder, so
//! audio is never transcoded to SILK and `MediaKind::Audio` stays a file attachment.
//!
//! Not yet ported: typing tickets (`getconfig` / `sendtyping`; the trait's typing hooks remain
//! no-ops). Inbound SILK is kept as raw `.silk` because no SILK decoder is available in this
//! crate/toolchain, matching the reference's fallback when Python `pilk` is absent.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::md5;
use crate::event::{MessageEvent, MessageType, Platform, SessionSource};
use crate::helpers::{codepoint_len, truncate_message, url_path_basename};
use crate::media_fetch::{MediaFetchLimits, base64_decode, base64_encode, fetch_media_bytes};
use crate::platform::{
    ChatInfo, MediaKind, MediaSource, OutboundMedia, PlatformAdapter, SendResult,
};
use crate::transport::{HttpRequest, HttpResponse, SharedTransport, TransportError};

pub const WEIXIN_MAX_MESSAGE_LENGTH: usize = 2000;
/// Inbound media cap, the reference's `gateway.max_inbound_media_bytes` default (128 MiB).
pub const WEIXIN_INBOUND_MEDIA_MAX_BYTES: usize = 128 * 1024 * 1024;
/// Outbound URL-media fetch cap, the same 128 MiB media ceiling the reference uses for
/// `send_image` downloads (`_download_remote_media` -> `read_httpx_body_with_limit(media_type=media)`).
pub const WEIXIN_REMOTE_MEDIA_MAX_BYTES: usize = WEIXIN_INBOUND_MEDIA_MAX_BYTES;
/// `ILINK_BASE_URL`: the production iLink API base.
pub const WEIXIN_DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
/// Default QR login `bot_type` (`qr_login(..., bot_type="3")`, `adapter.py:833`).
pub const WEIXIN_QR_DEFAULT_BOT_TYPE: &str = "3";
/// Reference QR login timeout and poll cadence (`qr_login`, `adapter.py:833,886`).
pub const WEIXIN_QR_TIMEOUT: Duration = Duration::from_secs(480);
pub const WEIXIN_QR_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum QR refreshes after `expired` before giving up (`refresh_count > 3`, `adapter.py:866`).
pub const WEIXIN_QR_MAX_REFRESHES: u32 = 3;
/// `QR_TIMEOUT_MS` per QR API request (`adapter.py:61`).
const WEIXIN_QR_REQUEST_TIMEOUT: Duration = Duration::from_secs(35);
/// Account/context-token files under the Vikram home (`<home>/weixin/accounts`).
pub const WEIXIN_ACCOUNTS_SUBDIR: &str = "weixin/accounts";
/// Secret-bearing JSON files are created and kept at `0600` on Unix.
const PRIVATE_FILE_MODE: u32 = 0o600;
const APP_ID: &str = "bot";
/// `(2 << 16) | (2 << 8) | 0`, the client version iLink expects.
const APP_CLIENT_VERSION: &str = "131584";
/// `CHANNEL_VERSION`, sent in `base_info` on every JSON request.
const CHANNEL_VERSION: &str = "2.2.0";
/// Content-fingerprint dedup (`MESSAGE_DEDUP_TTL_SECONDS`, `MessageDeduplicator` default cap).
const CONTENT_DEDUP_TTL: Duration = Duration::from_secs(300);
const CONTENT_DEDUP_CAP: usize = 2000;
/// Persistent-equivalent in-memory message-id dedup TTL and cap (`_PERSISTENT_DEDUP_*`).
const MESSAGE_DEDUP_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MESSAGE_DEDUP_CAP: usize = 1000;
const ITEM_TEXT: i64 = 1;
const ITEM_VOICE: i64 = 3;
const MSG_TYPE_BOT: i64 = 2;
const MSG_STATE_FINISH: i64 = 2;
/// `MEDIA_DOWNLOAD_RETRY_COUNT` / `MEDIA_DOWNLOAD_RETRY_DELAY_SECONDS`.
const INBOUND_MEDIA_RETRY_COUNT: u32 = 2;
const INBOUND_MEDIA_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Temp-file prefix for cached inbound media; the host's cache allowlist matches it.
const INBOUND_MEDIA_PREFIX: &str = "vikram-weixin-";
/// `_WEIXIN_CDN_ALLOWLIST`: hosts an inbound `full_url` may point at.
const WEIXIN_CDN_ALLOWLIST: [&str; 7] = [
    "novac2c.cdn.weixin.qq.com",
    "ilinkai.weixin.qq.com",
    "wx.qlogo.cn",
    "thirdwx.qlogo.cn",
    "res.wx.qq.com",
    "mmbiz.qpic.cn",
    "mmbiz.qlogo.cn",
];

/// `getuploadurl` `media_type` values (`adapter.py:60`): image, video, file, voice. Voice (4) is
/// only used for an existing `.silk` path sent through the non-forced file builder
/// (`_outbound_media_builder`, `adapter.py:1740-1751`); `send_voice` forces a file attachment.
const MEDIA_TYPE_IMAGE: i64 = 1;
const MEDIA_TYPE_VIDEO: i64 = 2;
const MEDIA_TYPE_FILE: i64 = 3;
const MEDIA_TYPE_VOICE: i64 = 4;
/// `item_list` entry types (`adapter.py:61`): text, image, voice, file, video.
const ITEM_IMAGE: i64 = 2;
const ITEM_FILE: i64 = 4;
const ITEM_VIDEO: i64 = 5;
/// The CDN that accepts the AES-128-ECB ciphertext (`adapter.py:51`, `WEIXIN_CDN_BASE_URL`).
pub const WEIXIN_CDN_BASE_URL: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
/// `secrets.token_hex(16)` file key (`adapter.py:1146`).
const FILEKEY_BYTES: usize = 16;
/// AES-128 key length: `secrets.token_bytes(16)` (`adapter.py:1146`).
const AES_KEY_BYTES: usize = 16;
/// AES block / PKCS#7 block size (`adapter.py:132-139`).
const AES_BLOCK_BYTES: usize = 16;
/// Largest payload this adapter will upload.
///
/// The reference imposes no byte cap of its own — its only size arithmetic is the PKCS#7-rounded
/// `filesize` (`adapter.py:1146-1150`) — so the ceiling here is the one the wire format itself has:
/// `rawsize` and `filesize` are signed 32-bit JSON integers.
pub const WEIXIN_MEDIA_MAX_BYTES: usize = i32::MAX as usize;
/// iLink's stale-session return code (`SESSION_EXPIRED_ERRCODE`, `adapter.py:58`).
const SESSION_EXPIRED_ERRCODE: i64 = -14;
/// iLink's frequency-limit code (`RATE_LIMIT_ERRCODE`, `adapter.py:58`).
const RATE_LIMIT_ERRCODE: i64 = -2;

static CLIENT_SEQ: AtomicU64 = AtomicU64::new(0);
static MEDIA_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct WeixinAdapter {
    transport: SharedTransport,
    base_url: String,
    cdn_base_url: String,
    account_id: String,
    token: String,
    context_tokens: Mutex<HashMap<String, String>>,
    store: WeixinAccountStore,
    dedup: Mutex<HashMap<String, Instant>>,
    seen_message_ids: Mutex<HashMap<String, Instant>>,
}

impl WeixinAdapter {
    pub fn new(
        transport: SharedTransport,
        base_url: impl Into<String>,
        account_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self::with_account_store(
            transport,
            base_url,
            account_id,
            token,
            WeixinAccountStore::from_env(),
        )
    }

    /// Construct an adapter with an explicit account/context-token store (host/CLI/tests).
    ///
    /// Mirrors `WeixinAdapter.__init__` (`adapter.py:1030-1033`): when `account_id` is set and no
    /// token was supplied, the token/base URL saved by QR login are loaded from the store, and
    /// persisted `context_token`s for the account are restored into memory.
    pub fn with_account_store(
        transport: SharedTransport,
        base_url: impl Into<String>,
        account_id: impl Into<String>,
        token: impl Into<String>,
        store: WeixinAccountStore,
    ) -> Self {
        let account_id = account_id.into().trim().to_string();
        let mut token = token.into().trim().to_string();
        let mut base_url = base_url.into().trim().trim_end_matches('/').to_string();
        if !account_id.is_empty()
            && token.is_empty()
            && let Some(saved) = store.load_account(&account_id)
        {
            if !saved.token.trim().is_empty() {
                token = saved.token.trim().to_string();
            }
            if !saved.base_url.trim().is_empty() {
                base_url = saved.base_url.trim_end_matches('/').to_string();
            }
        }
        let context_tokens = if account_id.is_empty() {
            HashMap::new()
        } else {
            store.load_context_tokens(&account_id)
        };
        Self {
            transport,
            base_url,
            cdn_base_url: WEIXIN_CDN_BASE_URL.to_string(),
            account_id,
            token,
            context_tokens: Mutex::new(context_tokens),
            store,
            dedup: Mutex::new(HashMap::new()),
            seen_message_ids: Mutex::new(HashMap::new()),
        }
    }

    /// The account/context-token store backing this adapter.
    pub fn account_store(&self) -> &WeixinAccountStore {
        &self.store
    }

    /// Point uploads at another CDN base (the reference's `extra.cdn_base_url`, `adapter.py:720`).
    pub fn with_cdn_base_url(mut self, cdn_base_url: impl Into<String>) -> Self {
        self.cdn_base_url = cdn_base_url.into().trim_end_matches('/').to_string();
        self
    }

    /// Remember the peer's latest `context_token`; a reply must echo it. Persists the account's
    /// token map atomically (`ContextTokenStore.set`, `adapter.py:305-307, 335-347`).
    pub fn remember_context_token(&self, chat_id: &str, token: &str) {
        let chat_id = chat_id.trim();
        let token = token.trim();
        if chat_id.is_empty() || token.is_empty() {
            return;
        }
        if let Ok(mut map) = self.context_tokens.lock() {
            map.insert(chat_id.to_string(), token.to_string());
            let _ = self.store.save_context_tokens(&self.account_id, &map);
        }
    }

    fn context_token(&self, chat_id: &str) -> Option<String> {
        self.context_tokens
            .lock()
            .ok()
            .and_then(|map| map.get(chat_id).cloned())
    }

    /// Forget a `context_token` iLink rejected as stale, but only while it is still the stored
    /// token in memory and on disk, so a fresher token is never clobbered
    /// (`ContextTokenStore.discard`, `adapter.py:309-333`; `_discard_refused_token`,
    /// `adapter.py:1460-1463`). The next send for this peer starts tokenless.
    fn discard_context_token(&self, chat_id: &str, refused_token: &str) -> bool {
        let Ok(mut map) = self.context_tokens.lock() else {
            return false;
        };
        if map.get(chat_id).map(String::as_str) != Some(refused_token) {
            return false;
        }
        map.remove(chat_id);
        let _ = self
            .store
            .discard_context_token(&self.account_id, chat_id, refused_token);
        true
    }

    fn restore_context_tokens(&self) -> usize {
        if self.account_id.is_empty() {
            return 0;
        }
        let loaded = self.store.load_context_tokens(&self.account_id);
        let count = loaded.len();
        if count > 0
            && let Ok(mut map) = self.context_tokens.lock()
        {
            for (peer, token) in loaded {
                map.insert(peer, token);
            }
        }
        count
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{path}", self.base_url)
    }

    fn headers(&self, request: HttpRequest) -> HttpRequest {
        // iLink wants a per-request obfuscated user number; any decimal string works, base64'd.
        let uin = base64_encode(
            (CLIENT_SEQ.fetch_add(1, Ordering::Relaxed) + 1)
                .to_string()
                .as_bytes(),
        );
        request
            .header("AuthorizationType", "ilink_bot_token")
            .header("X-WECHAT-UIN", uin)
            .header("iLink-App-Id", APP_ID)
            .header("iLink-App-ClientVersion", APP_CLIENT_VERSION)
            .bearer(&self.token)
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let request = self.headers(HttpRequest::json(
            self.endpoint(path),
            &with_base_info(body.clone()),
        ));
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|err| format!("weixin transport error: {err}"))?;
        let value = response.json().unwrap_or(Value::Null);
        if !response.ok() {
            return Err(format!(
                "weixin returned {}: {}",
                response.status,
                truncate(&response.body, 200)
            ));
        }
        Ok(value)
    }

    async fn send_chunk(
        &self,
        chat_id: &str,
        text: &str,
        context_token: Option<&str>,
    ) -> Result<String, ChunkError> {
        let client_id = next_client_id();
        let mut message = json!({
            "from_user_id": "",
            "to_user_id": chat_id,
            "client_id": client_id,
            "message_type": MSG_TYPE_BOT,
            "message_state": MSG_STATE_FINISH,
            "item_list": [{"type": ITEM_TEXT, "text_item": {"text": text}}],
        });
        if let Some(token) = context_token {
            message["context_token"] = json!(token);
        }
        let request = self.headers(HttpRequest::json(
            self.endpoint("ilink/bot/sendmessage"),
            &with_base_info(json!({ "msg": message })),
        ));
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(|err| ChunkError::transport(format!("weixin transport error: {err}")))?;
        if !response.ok() {
            let (kind, retryable) = classify_status(response.status);
            return Err(ChunkError {
                status: Some(response.status),
                ret: 0,
                errcode: 0,
                errmsg: String::new(),
                transport: false,
                kind: Some(kind),
                retryable,
                uncertain: false,
                message: format!(
                    "weixin returned {}: {}",
                    response.status,
                    truncate(&response.body, 200)
                ),
            });
        }
        let reply = response.json().unwrap_or(Value::Null);
        let ret = reply.get("ret").and_then(Value::as_i64).unwrap_or(0);
        let errcode = reply.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if ret != 0 || errcode != 0 {
            let errmsg = reply
                .get("errmsg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string();
            return Err(ChunkError {
                status: None,
                ret,
                errcode,
                message: format!("weixin sendmessage ret={ret} errcode={errcode}: {errmsg}"),
                errmsg,
                transport: false,
                kind: None,
                retryable: false,
                uncertain: false,
            });
        }
        Ok(client_id)
    }

    /// Perform one request of the media pipeline, mapping transport and status failures onto a
    /// typed [`MediaFailure`] that names the phase, so a failure never lets a later phase run.
    async fn media_request(
        &self,
        phase: MediaPhase,
        request: HttpRequest,
    ) -> Result<HttpResponse, MediaFailure> {
        match self.transport.execute(request).await {
            Ok(response) if response.ok() => Ok(response),
            Ok(response) => {
                let (kind, retryable) = classify_status(response.status);
                let failure = MediaFailure::new(
                    phase,
                    kind,
                    format!(
                        "weixin {} HTTP {}: {}",
                        phase.as_str(),
                        response.status,
                        truncate(&response.body, 200)
                    ),
                );
                Err(if retryable {
                    failure.retryable(response.retry_after)
                } else {
                    failure
                })
            }
            Err(err) => Err(MediaFailure::new(
                phase,
                "transient",
                format!("weixin {} transport error: {err}", phase.as_str()),
            )
            .retryable(None)),
        }
    }

    /// The reference's whole outbound media path (`_send_file`, `adapter.py:1142-1190`).
    ///
    /// Returns the message ids in send order: the caption first when there is one, then the media
    /// message. Every step returns early on failure, so phases after a failed one never run.
    async fn send_media_bytes(
        &self,
        chat_id: &str,
        kind: MediaKind,
        filename: &str,
        caption: Option<&str>,
        plaintext: &[u8],
    ) -> Result<Vec<String>, MediaFailure> {
        let (media_type, item_type) = media_shape(kind, filename);
        let aes_key = random_aes_key().map_err(|err| {
            MediaFailure::new(
                MediaPhase::UploadUrl,
                "unknown",
                format!("weixin could not draw the AES-128 key: {err}"),
            )
        })?;
        let filekey = random_hex(FILEKEY_BYTES).map_err(|err| {
            MediaFailure::new(
                MediaPhase::UploadUrl,
                "unknown",
                format!("weixin could not draw the file key: {err}"),
            )
        })?;

        let rawsize = plaintext.len();
        let rawfilemd5 = md5_hex(plaintext);
        let filesize = padded_size(rawsize);
        // `getuploadurl` payload, field for field (`adapter.py:333-340`, called at 1148-1150). The
        // reference's `_api_post` also wraps every body in `base_info.channel_version`; like the
        // text path in this adapter (`post`), this port sends the payload alone.
        let payload = json!({
            "filekey": filekey,
            "media_type": media_type,
            "to_user_id": chat_id,
            "rawsize": rawsize,
            "rawfilemd5": rawfilemd5,
            "filesize": filesize,
            "no_need_thumb": true,
            "aeskey": hex_encode(&aes_key),
        });
        let request = self.headers(HttpRequest::json(
            self.endpoint("ilink/bot/getuploadurl"),
            &with_base_info(payload),
        ));
        let response = self.media_request(MediaPhase::UploadUrl, request).await?;
        let upload = response.json().map_err(|err| {
            MediaFailure::new(
                MediaPhase::UploadUrl,
                "unknown",
                format!("weixin getuploadurl returned an unreadable body: {err}"),
            )
        })?;
        let upload_url = upload_url_from(&self.cdn_base_url, &upload, &filekey)
            .map_err(|err| MediaFailure::new(MediaPhase::UploadUrl, "unknown", err))?;

        // AES-128-ECB + PKCS#7 over the plaintext (`adapter.py:1152`), then the ciphertext POST
        // (`_upload_ciphertext`, `adapter.py:343-352`).
        let ciphertext = aes128_ecb_encrypt(plaintext, &aes_key)
            .map_err(|err| MediaFailure::new(MediaPhase::CdnUpload, "bad_format", err))?;
        let request = HttpRequest::post(upload_url)
            .header("Content-Type", "application/octet-stream")
            .body(ciphertext.clone());
        let uploaded = self.media_request(MediaPhase::CdnUpload, request).await?;
        // Only a 200 carries the media token (`adapter.py:346-351`).
        if uploaded.status != 200 {
            let (kind, retryable) = classify_status(uploaded.status);
            let failure = MediaFailure::new(
                MediaPhase::CdnUpload,
                kind,
                format!(
                    "weixin CDN upload HTTP {}: {}",
                    uploaded.status,
                    truncate(&uploaded.body, 200)
                ),
            );
            return Err(if retryable {
                failure.retryable(uploaded.retry_after)
            } else {
                failure
            });
        }
        let encrypt_query_param = cdn_encrypt_query_param(&uploaded)
            .map_err(|err| MediaFailure::new(MediaPhase::CdnUpload, "unknown", err))?;

        // iLink wants `aes_key` as base64(hex string), not base64(raw bytes) — otherwise images
        // render as grey boxes (`adapter.py:1160-1163`).
        let aes_key_for_api = base64_encode(hex_encode(&aes_key).as_bytes());
        let item = media_item(
            item_type,
            &encrypt_query_param,
            &aes_key_for_api,
            ciphertext.len(),
            rawsize,
            filename,
            &rawfilemd5,
        );

        let mut context_token = self.context_token(chat_id);
        let mut ids = Vec::new();
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            // The caption travels as its own preceding text message, formatted like any text send
            // (`adapter.py:1167-1168`).
            let text = self.format_message(caption);
            let item_list = json!([{"type": ITEM_TEXT, "text_item": {"text": text}}]);
            ids.push(
                self.deliver_item_list(chat_id, &item_list, &mut context_token)
                    .await?,
            );
        }
        ids.push(
            self.deliver_item_list(chat_id, &json!([item]), &mut context_token)
                .await?,
        );
        Ok(ids)
    }

    /// One `ilink/bot/sendmessage` for an `item_list` (`_send_items`, `adapter.py:306-314`), with the
    /// reference's stale-session fallback: a `-14`/`-2` rejection re-sends once without the cached
    /// token, forgets it, and that tokenless state carries into the remaining item lists
    /// (`adapter.py:1170-1190`).
    async fn deliver_item_list(
        &self,
        chat_id: &str,
        item_list: &Value,
        context_token: &mut Option<String>,
    ) -> Result<String, MediaFailure> {
        let client_id = next_client_id();
        let mut stale_token: Option<String> = None;
        loop {
            let mut message = json!({
                "from_user_id": "",
                "to_user_id": chat_id,
                "client_id": client_id,
                "message_type": MSG_TYPE_BOT,
                "message_state": MSG_STATE_FINISH,
                "item_list": item_list,
            });
            if let Some(token) = context_token.as_deref() {
                message["context_token"] = json!(token);
            }
            let request = self.headers(HttpRequest::json(
                self.endpoint("ilink/bot/sendmessage"),
                &with_base_info(json!({ "msg": message })),
            ));
            let response = self
                .media_request(MediaPhase::MediaMessage, request)
                .await?;
            let reply = response.json().unwrap_or(Value::Null);
            let ret = reply.get("ret").and_then(Value::as_i64).unwrap_or(0);
            let errcode = reply.get("errcode").and_then(Value::as_i64).unwrap_or(0);
            if ret == 0 && errcode == 0 {
                if let Some(refused) = stale_token.take() {
                    self.discard_context_token(chat_id, &refused);
                }
                return Ok(client_id);
            }
            let errmsg = reply
                .get("errmsg")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if is_session_expired(ret, errcode) && context_token.is_some() {
                stale_token = context_token.take();
                continue;
            }
            // `-2` with "unknown error"/"prepare failed" after the tokenless re-send is iLink
            // refusing a bot-initiated send until the peer messages first: deterministic, not a
            // rate limit (`_session_not_ready_error`, `adapter.py:82-89`, 1187-1189).
            if is_stale_session_ret(ret, errcode, &errmsg) {
                return Err(MediaFailure::new(
                    MediaPhase::MediaMessage,
                    "forbidden",
                    format!(
                        "iLink sendmessage session not ready: ret={ret} errcode={errcode} errmsg={} \
                         — the user must send the bot a message first (or re-pair)",
                        if errmsg.is_empty() {
                            "unknown error"
                        } else {
                            errmsg.as_str()
                        }
                    ),
                ));
            }
            let detail = format!(
                "iLink sendmessage error: ret={ret} errcode={errcode} errmsg={}",
                if errmsg.is_empty() {
                    "unknown error"
                } else {
                    errmsg.as_str()
                }
            );
            return Err(
                if ret == RATE_LIMIT_ERRCODE || errcode == RATE_LIMIT_ERRCODE {
                    MediaFailure::new(MediaPhase::MediaMessage, "rate_limited", detail)
                } else {
                    MediaFailure::new(MediaPhase::MediaMessage, "transient", detail)
                }
                .retryable(None),
            );
        }
    }

    /// Long-poll inbound messages. Returns the new sync cursor alongside the events.
    pub async fn poll_once(
        &self,
        sync_buf: Option<&str>,
    ) -> Result<(Vec<MessageEvent>, String), String> {
        let body = json!({ "get_updates_buf": sync_buf.unwrap_or("") });
        let reply = self.post("ilink/bot/getupdates", &body).await?;
        let next = reply
            .get("get_updates_buf")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut events = Vec::new();
        let platform = Platform::new("weixin").expect("valid platform");
        if let Some(messages) = reply.get("msgs").and_then(Value::as_array) {
            for message in messages {
                if let Some(event) = self.parse_message(message, &platform).await {
                    events.push(event);
                }
            }
        }
        Ok((events, next))
    }

    async fn parse_message(&self, message: &Value, platform: &Platform) -> Option<MessageEvent> {
        let from = value_string(message.get("from_user_id")).trim().to_string();
        if from.is_empty() || from == self.account_id.trim() {
            return None;
        }
        let msg_id = message
            .get("message_id")
            .or_else(|| message.get("msg_id"))
            .or_else(|| message.get("client_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if let Some(id) = msg_id.as_deref()
            && self.is_duplicate_message_id(id)
        {
            return None;
        }
        let items = message
            .get("item_list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let text = extract_message_text(&items);
        let media_descriptors = extract_media_descriptors(&items);
        if text.is_empty() && media_descriptors.is_empty() {
            return None;
        }
        let (chat_type, chat_id) = guess_chat_type(message, &self.account_id);
        let is_approval_command = text
            .split_whitespace()
            .next()
            .map(|word| word.split('@').next().unwrap_or_default().to_lowercase())
            .is_some_and(|word| matches!(word.as_str(), "/approve" | "/deny"));
        let created_at = if is_approval_command {
            message
                .get("create_time_ms")
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
        } else {
            None
        };
        if !text.is_empty() && (!is_approval_command || created_at.is_some()) {
            let media_refs = inbound_media_refs(&items);
            let dedup_chat_id = if chat_type == "dm" {
                from.as_str()
            } else {
                chat_id.as_str()
            };
            let content_key = content_dedup_key(
                &from,
                &chat_type,
                dedup_chat_id,
                &text,
                created_at,
                &media_refs,
            );
            if self.is_duplicate_content(&content_key) {
                return None;
            }
        }

        let mut media_paths = Vec::new();
        let mut media_types = Vec::new();
        let mut media_filenames = Vec::new();
        let mut failed_downloads = Vec::new();
        let mut voice_flags = Vec::new();
        for item in &items {
            let mut candidates = vec![item];
            if let Some(ref_item) = item
                .get("ref_msg")
                .and_then(|reference| reference.get("message_item"))
                .filter(|value| value.is_object())
            {
                candidates.push(ref_item);
            }
            for candidate in candidates {
                let before = media_paths.len();
                if let Some(label) = self
                    .collect_media(
                        candidate,
                        &mut media_paths,
                        &mut media_types,
                        &mut media_filenames,
                    )
                    .await
                {
                    failed_downloads.push(label);
                }
                let added = media_paths.len() - before;
                if added > 0 {
                    let is_voice =
                        candidate.get("type").and_then(Value::as_i64) == Some(ITEM_VOICE);
                    voice_flags.extend(std::iter::repeat_n(is_voice, added));
                }
            }
        }

        let mut text = text;
        if !failed_downloads.is_empty() {
            let failed_note = failed_downloads
                .iter()
                .map(|label| format!("[Attachment download failed: {label}]"))
                .collect::<Vec<_>>()
                .join("\n");
            text = if text.is_empty() {
                failed_note
            } else {
                format!("{text}\n\n{failed_note}")
            };
        }
        if text.is_empty() && media_paths.is_empty() && failed_downloads.is_empty() {
            return None;
        }

        let message_type = if voice_flags.iter().any(|is_voice| *is_voice) {
            MessageType::Voice
        } else {
            let type_text = if is_approval_command {
                text.trim_start()
            } else {
                text.as_str()
            };
            message_type_from_media(&media_types, type_text)
        };
        let mut source = SessionSource::new(platform.clone(), chat_id.clone());
        source.chat_type = chat_type;
        source.user_id = Some(from.clone());
        source.user_name = Some(from.clone());
        source.message_id = msg_id.clone();

        let mut event = MessageEvent::new(text, source);
        event.user_id = Some(from.clone());
        event.user_name = Some(from);
        event.message_id = msg_id;
        event.message_type = message_type;
        event.platform_update_id = message.get("create_time").and_then(Value::as_i64);
        event.raw_message = Some(message.clone());
        event.media_urls = media_paths;
        event.media_types = media_types;
        event.media_filenames = media_filenames;
        if !media_descriptors.is_empty() {
            event
                .metadata
                .insert("weixin_media".to_string(), Value::Array(media_descriptors));
        }
        if let Some(token) = message
            .get("context_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            self.remember_context_token(&chat_id, token);
            event
                .metadata
                .insert("context_token".to_string(), json!(token));
        }
        Some(event)
    }

    async fn collect_media(
        &self,
        item: &Value,
        media_paths: &mut Vec<String>,
        media_types: &mut Vec<String>,
        media_filenames: &mut Vec<String>,
    ) -> Option<String> {
        let spec = inbound_media_spec(item)?;
        match self.download_media(item, spec).await {
            Some((path, mime, filename)) => {
                media_paths.push(path);
                media_types.push(mime);
                media_filenames.push(filename);
                None
            }
            None => Some(spec.label.to_string()),
        }
    }

    async fn download_media(
        &self,
        item: &Value,
        spec: InboundMediaSpec,
    ) -> Option<(String, String, String)> {
        let payload = item.get(spec.item_key).unwrap_or(&Value::Null);
        let media = payload.get("media").unwrap_or(&Value::Null);
        let raw_filename = value_string(payload.get("file_name"));
        let filename = if raw_filename.is_empty() {
            "document.bin".to_string()
        } else {
            raw_filename.clone()
        };
        let mime = spec
            .fixed_mime
            .map(str::to_owned)
            .unwrap_or_else(|| guess_mime(&filename));
        let url = inbound_media_url(&self.cdn_base_url, media).ok()?;
        let raw = self.download_media_bytes(&url).await.ok()?;
        let data = match resolve_inbound_aes_key(payload, spec.item_key, media).ok()? {
            Some(key) => aes128_ecb_decrypt(&raw, &key).ok()?,
            None => raw,
        };
        if data.len() > WEIXIN_INBOUND_MEDIA_MAX_BYTES {
            return None;
        }
        if spec.item_type == ITEM_IMAGE && !looks_like_image(&data) {
            return None;
        }
        let extension = inbound_cache_extension(spec, &filename);
        let path = write_media_temp_file(&data, &extension).ok()?;
        let display_name = if raw_filename.is_empty() {
            format!(
                "{}.{}",
                match spec.item_type {
                    ITEM_IMAGE => "image",
                    ITEM_VIDEO => "video",
                    ITEM_VOICE => "voice",
                    _ => "document",
                },
                extension
            )
        } else {
            raw_filename
        };
        Some((path.to_string_lossy().into_owned(), mime, display_name))
    }

    async fn download_media_bytes(&self, url: &str) -> Result<Vec<u8>, String> {
        for attempt in 0..=INBOUND_MEDIA_RETRY_COUNT {
            match self
                .transport
                .execute_bytes(HttpRequest::get(url), WEIXIN_INBOUND_MEDIA_MAX_BYTES)
                .await
            {
                Ok(bytes) => return Ok(bytes),
                Err(TransportError::TooLarge(limit)) => {
                    return Err(format!(
                        "weixin media exceeds the {limit}-byte inbound limit"
                    ));
                }
                Err(err) if attempt < INBOUND_MEDIA_RETRY_COUNT => {
                    let _ = err;
                    tokio::time::sleep(INBOUND_MEDIA_RETRY_DELAY).await;
                }
                Err(err) => return Err(err.to_string()),
            }
        }
        Err("weixin media download failed".to_string())
    }

    /// Fetch an outbound media URL through the SSRF/scheme/redirect/size-guarded byte transport,
    /// retrying connection failures twice with the reference's one-second delay
    /// (`_download_remote_media` -> `_download_bytes`, `adapter.py:515-550, 1661-1670`).
    async fn fetch_remote_media_bytes(&self, url: &str) -> Result<Vec<u8>, String> {
        let limits = MediaFetchLimits {
            max_bytes: WEIXIN_REMOTE_MEDIA_MAX_BYTES,
            ..MediaFetchLimits::default()
        };
        for attempt in 0..=INBOUND_MEDIA_RETRY_COUNT {
            match fetch_media_bytes(self.transport.as_ref(), url, &limits).await {
                Ok(bytes) => return Ok(bytes),
                Err(reason)
                    if reason == "the attachment could not be downloaded"
                        && attempt < INBOUND_MEDIA_RETRY_COUNT =>
                {
                    tokio::time::sleep(INBOUND_MEDIA_RETRY_DELAY).await;
                }
                Err(reason) => return Err(reason),
            }
        }
        Err("the attachment could not be downloaded".to_string())
    }

    fn is_duplicate_message_id(&self, message_id: &str) -> bool {
        Self::claim_dedup(
            &self.seen_message_ids,
            message_id,
            MESSAGE_DEDUP_TTL,
            MESSAGE_DEDUP_CAP,
        )
    }

    fn is_duplicate_content(&self, fingerprint: &str) -> bool {
        Self::claim_dedup(
            &self.dedup,
            fingerprint,
            CONTENT_DEDUP_TTL,
            CONTENT_DEDUP_CAP,
        )
    }

    fn claim_dedup(
        map: &Mutex<HashMap<String, Instant>>,
        key: &str,
        ttl: Duration,
        cap: usize,
    ) -> bool {
        let Ok(mut map) = map.lock() else {
            return false;
        };
        let now = Instant::now();
        map.retain(|_, seen| now.duration_since(*seen) < ttl);
        if map.contains_key(key) {
            return true;
        }
        while map.len() >= cap {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(key, _)| key.clone())
            {
                map.remove(&oldest);
            } else {
                break;
            }
        }
        map.insert(key.to_string(), now);
        false
    }
}

/// Root home for Weixin state: `$VIKRAM_HOME`, else `~/.vikram` — the same convention as
/// `vikram_runtime::config::vikram_home()`.
pub fn default_weixin_home() -> PathBuf {
    if let Some(home) = std::env::var_os("VIKRAM_HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".vikram")
}

/// `<home>/weixin/accounts` — the reference's `_account_dir` (`adapter.py:244-245`).
pub fn weixin_accounts_dir(home: impl AsRef<Path>) -> PathBuf {
    home.as_ref().join("weixin").join("accounts")
}

/// Disk-backed account and `context_token` store for Weixin.
///
/// Layout matches the reference (`adapter.py:244-347`):
/// - `<home>/weixin/accounts/<account_id>.json`
/// - `<home>/weixin/accounts/<account_id>.context-tokens.json`
///
/// Every write is atomic (temp file in the same directory, `fsync`, `rename`) and every
/// secret-bearing file is mode `0600` on Unix. `WeixinAccountStore::memory()` disables disk I/O
/// so tests and callers that only need in-memory state never touch a real home directory.
#[derive(Debug, Clone)]
pub struct WeixinAccountStore {
    home: PathBuf,
    memory_only: bool,
}

impl WeixinAccountStore {
    pub fn at_home(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            memory_only: false,
        }
    }

    /// Default store rooted at [`default_weixin_home`].
    pub fn from_env() -> Self {
        Self::at_home(default_weixin_home())
    }

    /// In-memory store: account/context-token loads return nothing and saves are no-ops. The
    /// adapter's own in-memory map still works.
    pub fn memory() -> Self {
        Self {
            home: PathBuf::new(),
            memory_only: true,
        }
    }

    pub fn is_memory(&self) -> bool {
        self.memory_only
    }

    pub fn accounts_dir(&self) -> PathBuf {
        weixin_accounts_dir(&self.home)
    }

    pub fn account_path(&self, account_id: &str) -> Result<PathBuf, String> {
        let stem = account_file_stem(account_id)?;
        Ok(self.accounts_dir().join(format!("{stem}.json")))
    }

    pub fn context_tokens_path(&self, account_id: &str) -> Result<PathBuf, String> {
        let stem = account_file_stem(account_id)?;
        Ok(self
            .accounts_dir()
            .join(format!("{stem}.context-tokens.json")))
    }

    /// Save QR-login credentials (`save_weixin_account`, `adapter.py:256-263`).
    pub fn save_credentials(
        &self,
        credentials: &WeixinQrCredentials,
    ) -> Result<WeixinAccount, String> {
        self.save_account_fields(
            &credentials.account_id,
            &credentials.token,
            &credentials.base_url,
            &credentials.user_id,
        )
    }

    /// Save account credentials to `<account_id>.json`, atomically with mode `0600`.
    pub fn save_account_fields(
        &self,
        account_id: &str,
        token: &str,
        base_url: &str,
        user_id: &str,
    ) -> Result<WeixinAccount, String> {
        let stem = account_file_stem(account_id)?;
        let saved_at = format_utc_timestamp(SystemTime::now());
        let account = WeixinAccount {
            account_id: stem.clone(),
            token: token.to_string(),
            base_url: base_url.to_string(),
            user_id: user_id.to_string(),
            saved_at: saved_at.clone(),
        };
        if !self.memory_only {
            let path = self.accounts_dir().join(format!("{stem}.json"));
            let payload = json!({
                "token": token,
                "base_url": base_url,
                "user_id": user_id,
                "saved_at": saved_at,
            });
            atomic_write_private_json(&path, &payload)?;
        }
        Ok(account)
    }

    /// Load saved QR-login credentials (`load_weixin_account`, `adapter.py:266-267`). Invalid or
    /// missing files return `None`, matching `_read_json`.
    pub fn load_account(&self, account_id: &str) -> Option<WeixinAccount> {
        if self.memory_only {
            return None;
        }
        let stem = account_file_stem(account_id).ok()?;
        let path = self.accounts_dir().join(format!("{stem}.json"));
        let data = read_json_file(&path)?;
        let object = data.as_object()?;
        let field = |name: &str| {
            object
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Some(WeixinAccount {
            account_id: stem,
            token: field("token"),
            base_url: field("base_url"),
            user_id: field("user_id"),
            saved_at: field("saved_at"),
        })
    }

    /// Restore an account's `context_token` map (`ContextTokenStore.restore`, `adapter.py:285-300`).
    /// Non-dict payloads, invalid JSON, empty keys/values and non-string values are ignored.
    pub fn load_context_tokens(&self, account_id: &str) -> HashMap<String, String> {
        if self.memory_only {
            return HashMap::new();
        }
        let Ok(stem) = account_file_stem(account_id) else {
            return HashMap::new();
        };
        let path = self
            .accounts_dir()
            .join(format!("{stem}.context-tokens.json"));
        let Some(data) = read_json_file(&path) else {
            return HashMap::new();
        };
        let Some(object) = data.as_object() else {
            return HashMap::new();
        };
        object
            .iter()
            .filter_map(|(user_id, token)| {
                let token = token.as_str()?;
                if user_id.trim().is_empty() || token.is_empty() {
                    None
                } else {
                    Some((user_id.clone(), token.to_string()))
                }
            })
            .collect()
    }

    /// Persist an account's complete `context_token` map (`ContextTokenStore._flush` /
    /// `_persist`, `adapter.py:335-347`), atomically with mode `0600`.
    pub fn save_context_tokens(
        &self,
        account_id: &str,
        tokens: &HashMap<String, String>,
    ) -> Result<(), String> {
        if self.memory_only {
            return Ok(());
        }
        let stem = account_file_stem(account_id)?;
        let mut payload = serde_json::Map::new();
        for (peer, token) in tokens {
            if !peer.trim().is_empty() && !token.is_empty() {
                payload.insert(peer.clone(), Value::String(token.clone()));
            }
        }
        let path = self
            .accounts_dir()
            .join(format!("{stem}.context-tokens.json"));
        atomic_write_private_json(&path, &Value::Object(payload))
    }

    /// Discard a refused token on disk only while it is still the stored value for this peer,
    /// preserving tokens written by another process (`_discard_on_disk`, `adapter.py:321-333`).
    /// Returns `true` only when a matching on-disk token was removed.
    pub fn discard_context_token(
        &self,
        account_id: &str,
        peer_id: &str,
        token: &str,
    ) -> Result<bool, String> {
        if self.memory_only {
            return Ok(false);
        }
        let stem = account_file_stem(account_id)?;
        let path = self
            .accounts_dir()
            .join(format!("{stem}.context-tokens.json"));
        let Some(data) = read_json_file(&path) else {
            return Ok(false);
        };
        let Some(object) = data.as_object() else {
            return Ok(false);
        };
        if object.get(peer_id).and_then(Value::as_str) != Some(token) {
            return Ok(false);
        }
        let mut next = object.clone();
        next.remove(peer_id);
        atomic_write_private_json(&path, &Value::Object(next))?;
        Ok(true)
    }
}

/// Saved Weixin account credentials (`<account_id>.json` payload, `save_weixin_account`,
/// `adapter.py:256-263`). `account_id` is the filename stem and is not serialized into the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeixinAccount {
    #[serde(skip)]
    pub account_id: String,
    pub token: String,
    pub base_url: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub saved_at: String,
}

/// Credentials returned by a confirmed Weixin QR login (`qr_login`, `adapter.py:876-885`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeixinQrCredentials {
    pub account_id: String,
    pub token: String,
    pub base_url: String,
    pub user_id: String,
}

impl WeixinQrCredentials {
    /// Credential env names the reference setup wizard writes (`interactive_setup`,
    /// `adapter.py:1933-1939`); the wizard's CDN/policy defaults are host concerns.
    pub fn env_pairs(&self) -> Vec<(&'static str, String)> {
        vec![
            ("WEIXIN_ACCOUNT_ID", self.account_id.clone()),
            ("WEIXIN_TOKEN", self.token.clone()),
            ("WEIXIN_BASE_URL", self.base_url.clone()),
        ]
    }
}

/// Save QR-login credentials under `<home>/weixin/accounts/<account_id>.json`
/// (`save_weixin_account`, `adapter.py:256-263`).
pub fn save_weixin_account(
    home: impl AsRef<Path>,
    account_id: &str,
    token: &str,
    base_url: &str,
    user_id: &str,
) -> Result<WeixinAccount, String> {
    WeixinAccountStore::at_home(home.as_ref().to_path_buf())
        .save_account_fields(account_id, token, base_url, user_id)
}

/// Load QR-login credentials from `<home>/weixin/accounts/<account_id>.json`
/// (`load_weixin_account`, `adapter.py:266-267`).
pub fn load_weixin_account(home: impl AsRef<Path>, account_id: &str) -> Option<WeixinAccount> {
    WeixinAccountStore::at_home(home.as_ref().to_path_buf()).load_account(account_id)
}

/// QR code returned by `ilink/bot/get_bot_qrcode` (`_fetch_qr`, `adapter.py:813-815`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeixinQrCode {
    pub qrcode: String,
    pub qrcode_img_content: String,
}

impl WeixinQrCode {
    /// Data WeChat must scan: the liteapp URL when present, else the bare QR token
    /// (`_print_qr`, `adapter.py:818-827`).
    pub fn scan_url(&self) -> &str {
        if self.qrcode_img_content.is_empty() {
            &self.qrcode
        } else {
            &self.qrcode_img_content
        }
    }
}

/// One result of polling `ilink/bot/get_qrcode_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeixinQrStep {
    Wait,
    Scaned,
    Redirected { base_url: String },
    Refreshed { qr: WeixinQrCode, refreshes: u32 },
    Expired,
    Confirmed(WeixinQrCredentials),
    Unknown(String),
    Invalid(String),
}

/// A stateful QR-login session host/CLI UIs can drive one poll at a time.
///
/// Mirrors `qr_login`'s loop (`adapter.py:833-888`) without its sleep/print side effects:
/// `scaned_but_redirect` switches the status-poll base URL to `https://<redirect_host>`,
/// `expired` refreshes up to [`WEIXIN_QR_MAX_REFRESHES`] times from the original QR endpoint,
/// and `confirmed` yields credentials with the default base URL fallback.
pub struct WeixinQrLogin {
    transport: SharedTransport,
    bot_type: String,
    fetch_base_url: String,
    poll_base_url: String,
    qr: WeixinQrCode,
    refresh_count: u32,
}

impl WeixinQrLogin {
    pub async fn begin(
        transport: SharedTransport,
        base_url: impl Into<String>,
        bot_type: impl Into<String>,
    ) -> Result<Self, String> {
        let raw_base = base_url.into();
        let trimmed = raw_base.trim().trim_end_matches('/');
        let base = if trimmed.is_empty() {
            WEIXIN_DEFAULT_BASE_URL.to_string()
        } else {
            trimmed.to_string()
        };
        let raw_bot_type = bot_type.into();
        let bot_type = if raw_bot_type.trim().is_empty() {
            WEIXIN_QR_DEFAULT_BOT_TYPE.to_string()
        } else {
            raw_bot_type.trim().to_string()
        };
        let qr = weixin_fetch_qr(&transport, &base, &bot_type).await?;
        Ok(Self {
            transport,
            bot_type,
            fetch_base_url: base.clone(),
            poll_base_url: base,
            qr,
            refresh_count: 0,
        })
    }

    pub fn qr_code(&self) -> &WeixinQrCode {
        &self.qr
    }

    pub fn base_url(&self) -> &str {
        &self.poll_base_url
    }

    pub fn refresh_count(&self) -> u32 {
        self.refresh_count
    }

    /// Poll the QR status once and apply the reference's state transitions.
    ///
    /// Status-request failures return `Err`; [`weixin_qr_login`] treats those as transient and
    /// retries until the deadline (the reference logs and sleeps). A failed QR *refresh* after
    /// `expired` also returns `Err`, which terminates the login like the reference. A confirmed
    /// response with missing credentials is [`WeixinQrStep::Invalid`].
    pub async fn poll_once(&mut self) -> Result<WeixinQrStep, String> {
        let endpoint = format!(
            "ilink/bot/get_qrcode_status?qrcode={}",
            percent_encode(&self.qr.qrcode)
        );
        let value = qr_api_get(&self.transport, &self.poll_base_url, &endpoint).await?;
        let raw_status = value_string(value.get("status"));
        let status = raw_status.trim();
        match if status.is_empty() { "wait" } else { status } {
            "wait" => Ok(WeixinQrStep::Wait),
            "scaned" => Ok(WeixinQrStep::Scaned),
            "scaned_but_redirect" => {
                let host = value_string(value.get("redirect_host")).trim().to_string();
                if host.is_empty() {
                    return Ok(WeixinQrStep::Unknown("scaned_but_redirect".to_string()));
                }
                if !valid_qr_redirect_host(&host) {
                    return Ok(WeixinQrStep::Invalid(format!(
                        "weixin QR redirect host is invalid: {host}"
                    )));
                }
                self.poll_base_url = format!("https://{host}");
                Ok(WeixinQrStep::Redirected {
                    base_url: self.poll_base_url.clone(),
                })
            }
            "expired" => {
                self.refresh_count += 1;
                if self.refresh_count > WEIXIN_QR_MAX_REFRESHES {
                    return Ok(WeixinQrStep::Expired);
                }
                let qr =
                    weixin_fetch_qr(&self.transport, &self.fetch_base_url, &self.bot_type).await?;
                self.qr = qr.clone();
                Ok(WeixinQrStep::Refreshed {
                    qr,
                    refreshes: self.refresh_count,
                })
            }
            "confirmed" => match qr_confirmed_credentials(&value) {
                Ok(credentials) => Ok(WeixinQrStep::Confirmed(credentials)),
                Err(reason) => Ok(WeixinQrStep::Invalid(reason)),
            },
            other => Ok(WeixinQrStep::Unknown(other.to_string())),
        }
    }
}

/// UI-visible events from [`weixin_qr_login`] (host/CLI prints the QR/status from these).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeixinQrEvent {
    Qr(WeixinQrCode),
    Waiting,
    Scaned,
    Redirected { base_url: String },
    Refreshed { qr: WeixinQrCode, refreshes: u32 },
}

/// Terminal outcome of [`weixin_qr_login`] (`None` on timeout/expired in the reference).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeixinQrLoginOutcome {
    Confirmed(WeixinQrCredentials),
    TimedOut,
    Expired,
}

/// Fetch the login QR (`ilink/bot/get_bot_qrcode?bot_type=...`, `_fetch_qr`, `adapter.py:813-815`).
pub async fn weixin_fetch_qr(
    transport: &SharedTransport,
    base_url: &str,
    bot_type: &str,
) -> Result<WeixinQrCode, String> {
    let endpoint = format!(
        "ilink/bot/get_bot_qrcode?bot_type={}",
        percent_encode(bot_type)
    );
    let value = qr_api_get(transport, base_url, &endpoint).await?;
    let qrcode = value_string(value.get("qrcode")).trim().to_string();
    let qrcode_img_content = value_string(value.get("qrcode_img_content"))
        .trim()
        .to_string();
    if qrcode.is_empty() {
        return Err("weixin QR response missing qrcode".to_string());
    }
    Ok(WeixinQrCode {
        qrcode,
        qrcode_img_content,
    })
}

/// Drive the reference's full QR-login flow: fetch, poll, follow redirects, refresh expired codes
/// up to three times, and save the confirmed credentials atomically under
/// `<home>/weixin/accounts/<account_id>.json`.
///
/// Transient status-poll errors are ignored until the deadline (reference logs and retries).
/// `on_event` is invoked for UI rendering; no terminal output is printed by this function.
pub async fn weixin_qr_login<F>(
    transport: SharedTransport,
    store: &WeixinAccountStore,
    base_url: impl Into<String>,
    bot_type: impl Into<String>,
    timeout: Duration,
    poll_interval: Duration,
    mut on_event: F,
) -> Result<WeixinQrLoginOutcome, String>
where
    F: FnMut(WeixinQrEvent),
{
    let mut session = WeixinQrLogin::begin(transport, base_url, bot_type).await?;
    on_event(WeixinQrEvent::Qr(session.qr_code().clone()));
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Ok(WeixinQrLoginOutcome::TimedOut);
        }
        let refreshes_before = session.refresh_count();
        match session.poll_once().await {
            Ok(WeixinQrStep::Confirmed(credentials)) => {
                store.save_credentials(&credentials)?;
                return Ok(WeixinQrLoginOutcome::Confirmed(credentials));
            }
            Ok(WeixinQrStep::Expired) => return Ok(WeixinQrLoginOutcome::Expired),
            Ok(WeixinQrStep::Invalid(reason)) => return Err(reason),
            Ok(WeixinQrStep::Wait) => on_event(WeixinQrEvent::Waiting),
            Ok(WeixinQrStep::Scaned) => on_event(WeixinQrEvent::Scaned),
            Ok(WeixinQrStep::Redirected { base_url }) => {
                on_event(WeixinQrEvent::Redirected { base_url })
            }
            Ok(WeixinQrStep::Refreshed { qr, refreshes }) => {
                on_event(WeixinQrEvent::Refreshed { qr, refreshes })
            }
            Ok(WeixinQrStep::Unknown(_)) => {}
            // A failed status poll is transient; a failed QR refresh (the reference returns
            // None on refresh failure) increments the refresh count before fetching, so stop.
            Err(err) => {
                if session.refresh_count() != refreshes_before {
                    return Err(err);
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(WeixinQrLoginOutcome::TimedOut);
        }
        let sleep_for = poll_interval.min(deadline - now);
        if !sleep_for.is_zero() {
            tokio::time::sleep(sleep_for).await;
        }
    }
}

async fn qr_api_get(
    transport: &SharedTransport,
    base_url: &str,
    endpoint: &str,
) -> Result<Value, String> {
    let url = format!("{}/{}", base_url.trim_end_matches('/'), endpoint);
    let request = HttpRequest::get(url)
        .header("iLink-App-Id", APP_ID)
        .header("iLink-App-ClientVersion", APP_CLIENT_VERSION);
    let response =
        match tokio::time::timeout(WEIXIN_QR_REQUEST_TIMEOUT, transport.execute(request)).await {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => return Err(format!("iLink GET {endpoint} transport error: {err}")),
            Err(_) => return Err(format!("iLink GET {endpoint} timed out")),
        };
    if !response.ok() {
        return Err(format!(
            "iLink GET {endpoint} HTTP {}: {}",
            response.status,
            truncate(&response.body, 200)
        ));
    }
    response
        .json()
        .map_err(|err| format!("iLink GET {endpoint} returned an unreadable body: {err}"))
}

fn qr_confirmed_credentials(value: &Value) -> Result<WeixinQrCredentials, String> {
    let account_id = value_string(value.get("ilink_bot_id")).trim().to_string();
    let token = value_string(value.get("bot_token")).trim().to_string();
    let raw_base = value_string(value.get("baseurl")).trim().to_string();
    let base_url = if raw_base.is_empty() {
        WEIXIN_DEFAULT_BASE_URL.to_string()
    } else {
        raw_base
    };
    let user_id = value_string(value.get("ilink_user_id")).trim().to_string();
    if account_id.is_empty() || token.is_empty() {
        return Err("weixin QR confirmed but credential payload was incomplete".to_string());
    }
    Ok(WeixinQrCredentials {
        account_id,
        token,
        base_url,
        user_id,
    })
}

fn valid_qr_redirect_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | ':'))
}

fn account_file_stem(account_id: &str) -> Result<String, String> {
    let stem = account_id.trim();
    if stem.is_empty() || stem == "." || stem == ".." || stem.contains(['/', '\\', '\0']) {
        return Err("weixin account id cannot be used as a file name".to_string());
    }
    Ok(stem.to_string())
}

/// Read a JSON file, tolerating a UTF-8 BOM like the reference's `utf-8-sig`.
fn read_json_file(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

/// Publish `value` atomically: temp file in the same directory, `fsync`, `rename`, mode `0600`.
/// On any failure the previous target file is left untouched and the temp file is removed.
fn atomic_write_private_json(path: &Path, value: &Value) -> Result<(), String> {
    atomic_write_private_json_with(path, value, |from, to| {
        fs::rename(from, to).map_err(|err| err.to_string())
    })
}

fn atomic_write_private_json_with<R>(path: &Path, value: &Value, replace: R) -> Result<(), String>
where
    R: FnOnce(&Path, &Path) -> Result<(), String>,
{
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| format!("weixin could not create {}: {err}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("weixin");
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        CLIENT_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let payload = serde_json::to_vec(value)
        .map_err(|err| format!("weixin could not serialize {}: {err}", path.display()))?;
    let write = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(PRIVATE_FILE_MODE);
        }
        let mut handle = options
            .open(&temp)
            .map_err(|err| format!("weixin could not create {}: {err}", temp.display()))?;
        handle
            .write_all(&payload)
            .map_err(|err| format!("weixin could not write {}: {err}", temp.display()))?;
        handle
            .flush()
            .map_err(|err| format!("weixin could not flush {}: {err}", temp.display()))?;
        handle
            .sync_all()
            .map_err(|err| format!("weixin could not sync {}: {err}", temp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            handle
                .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))
                .map_err(|err| format!("weixin could not chmod {}: {err}", temp.display()))?;
        }
        drop(handle);
        replace(&temp, path)
            .map_err(|err| format!("weixin could not replace {}: {err}", path.display()))
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write
}

/// `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())` without a date dependency.
fn format_utc_timestamp(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        remainder / 3600,
        (remainder % 3600) / 60,
        remainder % 60
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

#[async_trait]
impl PlatformAdapter for WeixinAdapter {
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        if !self.account_id.is_empty()
            && self.token.trim().is_empty()
            && let Some(saved) = self.store.load_account(&self.account_id)
        {
            if !saved.token.trim().is_empty() {
                self.token = saved.token.trim().to_string();
            }
            if !saved.base_url.trim().is_empty() {
                self.base_url = saved.base_url.trim_end_matches('/').to_string();
            }
        }
        if !self.account_id.is_empty() {
            self.restore_context_tokens();
        }
        !self.token.trim().is_empty() && !self.account_id.trim().is_empty()
    }

    async fn disconnect(&mut self) {
        if let Ok(mut map) = self.context_tokens.lock() {
            map.clear();
        }
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        if chat_id.trim().is_empty() {
            return SendResult::failed("weixin needs a recipient", Some("bad_format"));
        }
        if content.trim().is_empty() {
            return SendResult::failed("empty message content", Some("bad_format"));
        }
        let chunks = truncate_message(content, WEIXIN_MAX_MESSAGE_LENGTH, codepoint_len);
        let mut ids = Vec::new();
        for chunk in chunks {
            let mut token = self.context_token(chat_id);
            let mut stale_token: Option<String> = None;
            let mut rate_attempts = 0u32;
            let id = loop {
                match self.send_chunk(chat_id, &chunk, token.as_deref()).await {
                    Ok(id) => {
                        if let Some(refused) = stale_token.take() {
                            self.discard_context_token(chat_id, &refused);
                        }
                        break id;
                    }
                    Err(err) => {
                        if err.is_session_expired() && stale_token.is_none() && token.is_some() {
                            stale_token = token.take();
                            continue;
                        }
                        if err.is_session_not_ready() {
                            return SendResult::failed(err.message, Some("forbidden"));
                        }
                        if err.is_rate_limited() && rate_attempts < 2 {
                            rate_attempts += 1;
                            tokio::time::sleep(Duration::from_millis(
                                200 * u64::from(rate_attempts),
                            ))
                            .await;
                            continue;
                        }
                        let kind = if err.is_rate_limited() {
                            "rate_limited"
                        } else if let Some(kind) = err.kind {
                            kind
                        } else if err.transport {
                            "transient"
                        } else {
                            "forbidden"
                        };
                        let rate_limited = err.is_rate_limited();
                        let retryable = rate_limited || err.transport || err.retryable;
                        let uncertain = err.uncertain || err.transport;
                        let mut result = SendResult::failed(err.message, Some(kind));
                        if retryable {
                            result = result.retryable(None);
                        }
                        if uncertain {
                            result.raw_response = Some(json!({ "delivery_uncertain": true }));
                            result.retryable = false;
                        }
                        return result;
                    }
                }
            };
            ids.push(id);
        }
        match ids.last() {
            Some(last) => SendResult::ok_split(last.clone(), ids),
            None => SendResult::ok(""),
        }
    }

    fn splits_long_messages(&self) -> bool {
        true
    }

    /// Weixin uploads through the AES-128-ECB encrypted CDN (`_send_file`, `adapter.py:1142-1190`),
    /// so [`MediaSource::Bytes`] is genuinely supported.
    fn supports_media(&self) -> bool {
        true
    }

    /// Upload one attachment and send it as an iLink media message.
    ///
    /// The reference path, phase by phase (`_send_file`, `adapter.py:1142-1190`):
    ///
    /// 1. `ilink/bot/getuploadurl` with `filekey`, `media_type` (1 image / 2 video / 3 file),
    ///    `to_user_id`, `rawsize`, `rawfilemd5`, the PKCS#7-rounded `filesize`, `no_need_thumb` and
    ///    the hex `aeskey` — a fresh 16-byte AES key and a `secrets.token_hex(16)` file key
    ///    (`adapter.py:333-340`, 1146-1150);
    /// 2. AES-128-ECB with PKCS#7 over the payload (`_aes128_ecb_encrypt`, `adapter.py:132-139`) and
    ///    a **POST** of the ciphertext to `upload_full_url`, or to
    ///    `{cdn}/upload?encrypted_query_param=…&filekey=…` when only `upload_param` came back, with
    ///    `Content-Type: application/octet-stream` as the only header (`adapter.py:343-352`,
    ///    1153-1158);
    /// 3. the CDN's media token, then the caption as a preceding text message and the media
    ///    `item_list` entry carrying `media.encrypt_query_param`, base64(hex) `media.aes_key`,
    ///    `encrypt_type: 1` plus the per-type size/name fields (`adapter.py:661-679`, 1161-1190).
    ///
    /// - A [`MediaSource::Url`] is downloaded through [`fetch_media_bytes`] under
    ///   [`WEIXIN_REMOTE_MEDIA_MAX_BYTES`] (scheme/private-target/redirect/size guarded, with the
    ///   reference's two retries) and uploaded like bytes; its URL basename supplies the filename
    ///   when absent. This path returns a typed failure on download errors; [`send_image`] applies
    ///   the reference's text-link fallback instead.
    ///
    /// Deviations, all fail-safe:
    /// - `reply_to` is dropped, exactly as the reference drops it: `send_document` accepts
    ///   `reply_to` and never encodes it (`adapter.py:1119-1123`).
    /// - The CDN token is read from the response body, because the frozen `Transport` seam surfaces
    ///   no response headers (see [`cdn_encrypt_query_param`]).
    /// - Audio ships as a file attachment, mirroring `send_voice`'s
    ///   `force_file_attachment=True` (`adapter.py:1128-1130`).
    /// - `media.mime` is not consulted: [`MediaKind`] already carries the type the reference derives
    ///   from the mime, and `mime`/`filename` only ever influence its name (`adapter.py:1192-1200`,
    ///   1163).
    ///
    /// Any phase's failure returns its own typed [`SendResult`] with `raw_response.phase` set, and
    /// no later phase is attempted.
    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        let _ = reply_to;
        if chat_id.trim().is_empty() {
            return SendResult::failed("weixin needs a recipient", Some("bad_format"));
        }
        let mut resolved_media;
        let media = match &media.source {
            MediaSource::Bytes(_) => media,
            MediaSource::Url(url) => {
                let bytes = match self.fetch_remote_media_bytes(url).await {
                    Ok(bytes) => bytes,
                    Err(reason) => return remote_media_failure(&reason),
                };
                resolved_media = media.clone();
                resolved_media.source = MediaSource::Bytes(bytes);
                if resolved_media
                    .filename
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .is_none()
                {
                    resolved_media.filename = url_path_basename(url);
                }
                &resolved_media
            }
        };
        let plaintext = match &media.source {
            MediaSource::Bytes(bytes) => bytes.as_slice(),
            MediaSource::Url(_) => unreachable!("URL media was resolved above"),
        };
        if let Some((kind, message)) = media_size_error(plaintext.len()) {
            return SendResult::failed(message, Some(kind));
        }
        let filename = media
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_filename(media.kind));
        match self
            .send_media_bytes(
                chat_id,
                media.kind,
                &filename,
                media.caption.as_deref(),
                plaintext,
            )
            .await
        {
            Ok(ids) => match ids.last() {
                // Ids in send order; `message_id` stays the LAST one (the media message).
                Some(last) => SendResult::ok_split(last.clone(), ids),
                None => {
                    SendResult::failed("weixin media send produced no message", Some("unknown"))
                }
            },
            Err(failure) => failure.into_send_result(),
        }
    }

    /// Send a Weixin image. HTTP(S) URLs are downloaded and uploaded; an unsafe, oversized or
    /// failed download falls back to the base platform's text link (caption + URL), while an
    /// upload/send failure remains a typed failure (`send_image`, `adapter.py:1621-1640`).
    async fn send_image(
        &self,
        chat_id: &str,
        url: &str,
        caption: Option<&str>,
        metadata: Option<Value>,
    ) -> SendResult {
        let is_remote = url.starts_with("http://") || url.starts_with("https://");
        if !is_remote {
            let mut media = OutboundMedia::image_url(url);
            if let Some(caption) = caption {
                media = media.with_caption(caption);
            }
            return self.send_media(chat_id, &media, None).await;
        }
        let bytes = match self.fetch_remote_media_bytes(url).await {
            Ok(bytes) => bytes,
            Err(_) => {
                let text = match caption.filter(|caption| !caption.is_empty()) {
                    Some(caption) => format!("{caption}\n{url}"),
                    None => url.to_string(),
                };
                return self.send(chat_id, &text, None, metadata).await;
            }
        };
        let filename = url_path_basename(url).unwrap_or_else(|| default_filename(MediaKind::Image));
        let mut media =
            OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(bytes)).with_filename(filename);
        if let Some(caption) = caption {
            media = media.with_caption(caption);
        }
        self.send_media(chat_id, &media, None).await
    }

    fn max_message_length(&self) -> usize {
        WEIXIN_MAX_MESSAGE_LENGTH
    }

    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: "dm".to_string(),
        }
    }
}

#[derive(Debug)]
struct ChunkError {
    status: Option<u16>,
    ret: i64,
    errcode: i64,
    errmsg: String,
    message: String,
    transport: bool,
    kind: Option<&'static str>,
    retryable: bool,
    uncertain: bool,
}

impl ChunkError {
    fn transport(message: String) -> Self {
        Self {
            status: None,
            ret: 0,
            errcode: 0,
            errmsg: String::new(),
            message,
            transport: true,
            kind: Some("transient"),
            retryable: false,
            uncertain: true,
        }
    }

    fn is_session_expired(&self) -> bool {
        self.status.is_none() && is_session_expired(self.ret, self.errcode)
    }

    fn is_session_not_ready(&self) -> bool {
        self.status.is_none() && is_stale_session_ret(self.ret, self.errcode, &self.errmsg)
    }

    fn is_rate_limited(&self) -> bool {
        self.status.is_none()
            && (self.ret == RATE_LIMIT_ERRCODE || self.errcode == RATE_LIMIT_ERRCODE)
            && !self.is_session_not_ready()
    }
}

/// Wrap every iLink JSON body with the required `base_info.channel_version`.
fn with_base_info(mut body: Value) -> Value {
    if let Some(object) = body.as_object_mut() {
        object.insert(
            "base_info".to_string(),
            json!({ "channel_version": CHANNEL_VERSION }),
        );
    }
    body
}

fn quoted_prefix(item: &Value) -> Option<String> {
    let reference = item.get("ref_msg")?;
    let ref_item = reference.get("message_item").unwrap_or(&Value::Null);
    let ref_type = ref_item.get("type").and_then(Value::as_i64);
    let title = reference
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if matches!(ref_type, Some(2..=5)) {
        return Some(if title.is_empty() {
            "[引用媒体]".to_string()
        } else {
            format!("[引用媒体: {title}]")
        });
    }
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(title.clone());
    }
    if ref_item.is_object() {
        let inline = extract_item_text(std::slice::from_ref(ref_item));
        if !inline.is_empty() {
            parts.push(inline);
        }
    }
    if !parts.is_empty() {
        return Some(format!("[引用: {}]", parts.join(" | ")));
    }
    let ref_id = ref_item
        .get("msg_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            reference
                .get("svr_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
    if let Some(id) = ref_id {
        Some(format!("[引用: msg {id}]"))
    } else if !title.is_empty() || py_truthy(Some(ref_item)) {
        Some("[引用: 内容不可用]".to_string())
    } else {
        None
    }
}

fn extract_item_text(items: &[Value]) -> String {
    for item in items {
        if item.get("type").and_then(Value::as_i64) == Some(ITEM_TEXT) {
            let body = item
                .pointer("/text_item/text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let prefix = quoted_prefix(item);
            return match prefix {
                Some(prefix) => format!("{prefix}\n{body}").trim().to_string(),
                None => body.to_string(),
            };
        }
    }
    for item in items {
        if item.get("type").and_then(Value::as_i64) == Some(3) {
            let voice = item.get("voice_item").unwrap_or(&Value::Null);
            let has_media = py_truthy(voice.get("media"));
            let transcript = voice
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !has_media && !transcript.is_empty() {
                return format!("[Voice transcription provided by Weixin]\n{transcript}");
            }
        }
    }
    String::new()
}

fn extract_message_text(items: &[Value]) -> String {
    extract_item_text(items)
}

fn extract_media_descriptors(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for item in items {
        let mut candidates = vec![item];
        if let Some(ref_item) = item.get("ref_msg").and_then(|r| r.get("message_item")) {
            candidates.push(ref_item);
        }
        for candidate in candidates {
            let item_type = candidate.get("type").and_then(Value::as_i64).unwrap_or(0);
            let key = match item_type {
                ITEM_IMAGE => "image_item",
                3 => "voice_item",
                ITEM_FILE => "file_item",
                ITEM_VIDEO => "video_item",
                _ => continue,
            };
            let media = candidate.get(key).unwrap_or(&Value::Null);
            out.push(json!({
                "item_type": item_type,
                "media": media,
                "name": media.get("file_name").or_else(|| candidate.get("file_name")),
            }));
        }
    }
    out
}

/// `_message_type_from_media` (`adapter.py:797`): audio MIME alone is an audio file unless a native
/// voice item was downloaded, which the caller handles by forcing [`MessageType::Voice`].
fn message_type_from_media(media_types: &[String], text: &str) -> MessageType {
    for (prefix, kind) in [
        ("image/", MessageType::Photo),
        ("video/", MessageType::Video),
        ("audio/", MessageType::Audio),
    ] {
        if media_types.iter().any(|mime| mime.starts_with(prefix)) {
            return kind;
        }
    }
    if !media_types.is_empty() {
        return MessageType::Document;
    }
    if text.starts_with('/') {
        return MessageType::Command;
    }
    MessageType::Text
}

/// Python truthiness of a JSON value (`if value:`).
fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// `str(value or "")` over the string/number shapes inbound iLink payloads actually carry.
fn value_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => {
            if number.as_f64() == Some(0.0) {
                String::new()
            } else {
                number.to_string()
            }
        }
        Some(Value::Bool(true)) => "True".to_string(),
        _ => String::new(),
    }
}

/// `_guess_chat_type` (`adapter.py:378`): a room id wins; otherwise `to_user_id` differing from the
/// bot account on a `msg_type == 1` message is a group; everything else is a DM keyed by sender.
fn guess_chat_type(message: &Value, account_id: &str) -> (String, String) {
    let room_id = {
        let primary = value_string(message.get("room_id")).trim().to_string();
        if primary.is_empty() {
            value_string(message.get("chat_room_id")).trim().to_string()
        } else {
            primary
        }
    };
    let to_user_id = value_string(message.get("to_user_id")).trim().to_string();
    let account_id = account_id.trim();
    let from = value_string(message.get("from_user_id")).trim().to_string();
    let is_group = !room_id.is_empty()
        || (!to_user_id.is_empty()
            && !account_id.is_empty()
            && to_user_id != account_id
            && message.get("msg_type").and_then(Value::as_i64) == Some(1));
    if is_group {
        let chat_id = if !room_id.is_empty() {
            room_id
        } else if !to_user_id.is_empty() {
            to_user_id
        } else {
            from
        };
        ("group".to_string(), chat_id)
    } else {
        ("dm".to_string(), from)
    }
}

/// `_INBOUND_MEDIA` row (`adapter.py:943-948`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InboundMediaSpec {
    item_type: i64,
    item_key: &'static str,
    fixed_mime: Option<&'static str>,
    label: &'static str,
}

/// `_inbound_media_spec` (`adapter.py:951`): a transcript-only voice item is not downloaded.
fn inbound_media_spec(item: &Value) -> Option<InboundMediaSpec> {
    let item_type = item.get("type").and_then(Value::as_i64)?;
    let spec = match item_type {
        ITEM_IMAGE => InboundMediaSpec {
            item_type,
            item_key: "image_item",
            fixed_mime: Some("image/jpeg"),
            label: "image",
        },
        ITEM_VIDEO => InboundMediaSpec {
            item_type,
            item_key: "video_item",
            fixed_mime: Some("video/mp4"),
            label: "video",
        },
        ITEM_FILE => InboundMediaSpec {
            item_type,
            item_key: "file_item",
            fixed_mime: None,
            label: "file",
        },
        ITEM_VOICE => InboundMediaSpec {
            item_type,
            item_key: "voice_item",
            fixed_mime: Some("audio/silk"),
            label: "voice",
        },
        _ => return None,
    };
    if item_type == ITEM_VOICE {
        let voice = item.get("voice_item");
        let has_media = py_truthy(voice.and_then(|v| v.get("media")));
        let has_text = py_truthy(voice.and_then(|v| v.get("text")));
        if !has_media && has_text {
            return None;
        }
    }
    Some(spec)
}

/// `_inbound_media_refs` (`adapter.py:962`): top-level attachment CDN identity for content dedup.
fn inbound_media_refs(items: &[Value]) -> Vec<Value> {
    let mut refs = Vec::new();
    for item in items {
        let Some(spec) = inbound_media_spec(item) else {
            continue;
        };
        let media = item
            .get(spec.item_key)
            .and_then(|payload| payload.get("media"));
        let param = media.and_then(|m| m.get("encrypt_query_param"));
        let full_url = media.and_then(|m| m.get("full_url"));
        let reference = if py_truthy(param) {
            param.cloned().unwrap_or(Value::Null)
        } else if py_truthy(full_url) {
            full_url.cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        refs.push(json!([spec.item_type, reference]));
    }
    refs
}

/// `content:v2:` fingerprint over the reference's canonical `json.dumps` material
/// (`adapter.py:1235-1243`).
fn content_dedup_key(
    sender_id: &str,
    chat_type: &str,
    dedup_chat_id: &str,
    text: &str,
    created_at: Option<i64>,
    media_refs: &[Value],
) -> String {
    let material = json!([
        sender_id,
        chat_type,
        dedup_chat_id,
        md5_hex(text.as_bytes()),
        created_at,
        media_refs,
    ]);
    let material = serde_json::to_string(&material).unwrap_or_default();
    format!("content:v2:{}", md5_hex(material.as_bytes()))
}

/// `_parse_aes_key` (`adapter.py:368`): base64 decoding to 16 raw bytes, or to 32 ASCII hex chars.
fn parse_aes_key(aes_key_b64: &str) -> Result<[u8; AES_KEY_BYTES], String> {
    let decoded =
        base64_decode(aes_key_b64).map_err(|err| format!("unexpected aes_key format: {err}"))?;
    if decoded.len() == AES_KEY_BYTES {
        let mut key = [0u8; AES_KEY_BYTES];
        key.copy_from_slice(&decoded);
        return Ok(key);
    }
    if decoded.len() == 32 && decoded.iter().all(u8::is_ascii_hexdigit) {
        let text = std::str::from_utf8(&decoded)
            .map_err(|_| "unexpected aes_key format (non-ascii hex)".to_string())?;
        let bytes = hex_to_bytes(text)?;
        if bytes.len() == AES_KEY_BYTES {
            let mut key = [0u8; AES_KEY_BYTES];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }
    Err(format!(
        "unexpected aes_key format ({} decoded bytes)",
        decoded.len()
    ))
}

/// Decode an even-length ASCII hex string, ignoring ASCII whitespace like Python `bytes.fromhex`.
fn hex_to_bytes(text: &str) -> Result<Vec<u8>, String> {
    let compact: String = text
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    if compact.len() % 2 != 0 {
        return Err("hex string has an odd length".to_string());
    }
    let bytes = compact.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let pair = std::str::from_utf8(pair).map_err(|_| "hex is not ascii".to_string())?;
        out.push(
            u8::from_str_radix(pair, 16).map_err(|_| "hex string is not valid hex".to_string())?,
        );
    }
    Ok(out)
}

/// Resolve the inbound decryption key, honoring `image_item.aeskey` raw-hex override
/// (`adapter.py:1327-1329`).
fn resolve_inbound_aes_key(
    payload: &Value,
    item_key: &str,
    media: &Value,
) -> Result<Option<[u8; AES_KEY_BYTES]>, String> {
    if item_key == "image_item" && py_truthy(payload.get("aeskey")) {
        let raw = value_string(payload.get("aeskey"));
        let bytes = hex_to_bytes(&raw)?;
        if bytes.len() != AES_KEY_BYTES {
            return Err(format!(
                "unexpected image aeskey length ({} bytes)",
                bytes.len()
            ));
        }
        let mut key = [0u8; AES_KEY_BYTES];
        key.copy_from_slice(&bytes);
        return Ok(Some(key));
    }
    let Some(key_value) = media.get("aes_key") else {
        return Ok(None);
    };
    if !py_truthy(Some(key_value)) {
        return Ok(None);
    }
    parse_aes_key(&value_string(Some(key_value))).map(Some)
}

/// `_aes128_ecb_decrypt` (`adapter.py:224`): decrypt and strip PKCS#7 padding only when well-formed,
/// otherwise return the raw block output.
fn aes128_ecb_decrypt(ciphertext: &[u8], key: &[u8; AES_KEY_BYTES]) -> Result<Vec<u8>, String> {
    if !ciphertext.len().is_multiple_of(AES_BLOCK_BYTES) {
        return Err(format!(
            "weixin AES-128 ciphertext was {} bytes, expected a multiple of {AES_BLOCK_BYTES}",
            ciphertext.len()
        ));
    }
    let cipher = aes::Aes128::new_from_slice(key)
        .map_err(|err| format!("weixin AES-128 key rejected: {err}"))?;
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks(AES_BLOCK_BYTES) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        out.extend_from_slice(block.as_slice());
    }
    let pad_len = out.last().copied().unwrap_or(0) as usize;
    if (1..=AES_BLOCK_BYTES).contains(&pad_len)
        && out.len() >= pad_len
        && out[out.len() - pad_len..]
            .iter()
            .all(|byte| usize::from(*byte) == pad_len)
    {
        out.truncate(out.len() - pad_len);
    }
    Ok(out)
}

/// `_assert_weixin_cdn_url` (`adapter.py:557`): only http/https to the Weixin CDN allowlist.
fn assert_weixin_cdn_url(url: &str) -> Result<(), String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(format!("Unparseable media URL: {url:?}"));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "Media URL has disallowed scheme {scheme:?}; only http/https are permitted."
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default().to_string()
    } else {
        host_port.split(':').next().unwrap_or(host_port).to_string()
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty() || !WEIXIN_CDN_ALLOWLIST.contains(&host.as_str()) {
        return Err(format!(
            "Media URL host {host:?} is not in the WeChat CDN allowlist. Refusing to fetch to prevent SSRF."
        ));
    }
    Ok(())
}

/// `_download_and_decrypt_media` URL choice (`adapter.py:573-580`).
fn inbound_media_url(cdn_base_url: &str, media: &Value) -> Result<String, String> {
    let full_url = value_string(media.get("full_url"));
    if !full_url.is_empty() {
        assert_weixin_cdn_url(&full_url)?;
        return Ok(full_url);
    }
    let encrypted_query_param = value_string(media.get("encrypt_query_param"));
    if !encrypted_query_param.is_empty() {
        return Ok(format!(
            "{}/download?encrypted_query_param={}",
            cdn_base_url.trim_end_matches('/'),
            percent_encode(&encrypted_query_param)
        ));
    }
    Err("media item had neither encrypt_query_param nor full_url".to_string())
}

/// `_looks_like_image` (`gateway/platforms/base_image_sniff.py`): reject non-image bytes before
/// caching them as `.jpg`.
fn looks_like_image(data: &[u8]) -> bool {
    if data.len() >= 8 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return true;
    }
    if data.starts_with(b"\xff\xd8\xff")
        || data.starts_with(b"GIF87a")
        || data.starts_with(b"GIF89a")
        || data.starts_with(b"BM")
        || (data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP")
    {
        return true;
    }
    if data.len() >= 16 && data[4..8] == *b"ftyp" {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if size >= 16 && size <= data.len() {
            let brand = &data[8..12];
            return matches!(
                brand,
                b"avif"
                    | b"avis"
                    | b"heic"
                    | b"heix"
                    | b"hevc"
                    | b"hevx"
                    | b"mif1"
                    | b"msf1"
                    | b"heim"
                    | b"heis"
            );
        }
    }
    false
}

/// `mimetypes.guess_type(filename)[0] or "application/octet-stream"` for common document types.
fn guess_mime(filename: &str) -> String {
    let extension = filename
        .rsplit(['/', '\\'])
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "heic" | "heif" => "image/heic",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "wav" => "audio/x-wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Cache extension without the dot, matching the reference cache helpers (`.jpg`, `.mp4`, `.silk`)
/// and the file item's own sanitized filename extension.
fn inbound_cache_extension(spec: InboundMediaSpec, filename: &str) -> String {
    match spec.item_type {
        ITEM_IMAGE => "jpg".to_string(),
        ITEM_VIDEO => "mp4".to_string(),
        ITEM_VOICE => "silk".to_string(),
        _ => {
            let extension = filename
                .rsplit(['/', '\\'])
                .next()
                .and_then(|name| name.rsplit_once('.'))
                .map(|(_, ext)| ext)
                .unwrap_or_default();
            let sanitized: String = extension
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .take(16)
                .collect();
            if sanitized.is_empty() {
                "bin".to_string()
            } else {
                sanitized.to_ascii_lowercase()
            }
        }
    }
}

/// Write inbound media bytes to a fresh temp file with the `vikram-weixin-` prefix and no symlink
/// following (`create_new`).
fn write_media_temp_file(bytes: &[u8], extension: &str) -> std::io::Result<PathBuf> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    for _ in 0..3 {
        let sequence = MEDIA_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "{INBOUND_MEDIA_PREFIX}{}-{nanos}-{sequence}.{extension}",
            std::process::id()
        );
        let path = std::env::temp_dir().join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(bytes) {
                    let _ = std::fs::remove_file(&path);
                    return Err(err);
                }
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other(
        "could not pick an unused weixin media temp name",
    ))
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect::<String>() + "…"
}

// ----- media: reference path helpers -----

/// Where in the reference's media path a send stopped (`_send_file`, `adapter.py:1142-1190`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaPhase {
    /// `ilink/bot/getuploadurl` — the upload ticket (`adapter.py:1148-1157`).
    UploadUrl,
    /// The ciphertext POST to the Weixin CDN (`adapter.py:343-352`, 1158).
    CdnUpload,
    /// The caption and/or media `ilink/bot/sendmessage` (`adapter.py:1170-1190`).
    MediaMessage,
}

impl MediaPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::UploadUrl => "upload_url",
            Self::CdnUpload => "cdn_upload",
            Self::MediaMessage => "media_message",
        }
    }
}

/// One typed media failure: the phase that failed, its [`SendResult`] error kind, and the retry hint.
///
/// Failures are values, not panics: every phase returns one instead of unwrapping wire data.
#[derive(Debug)]
struct MediaFailure {
    phase: MediaPhase,
    kind: &'static str,
    message: String,
    retryable: bool,
    retry_after: Option<f64>,
}

impl MediaFailure {
    fn new(phase: MediaPhase, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            phase,
            kind,
            message: message.into(),
            retryable: false,
            retry_after: None,
        }
    }

    fn retryable(mut self, retry_after: Option<f64>) -> Self {
        self.retryable = true;
        self.retry_after = retry_after;
        self
    }

    /// The typed [`SendResult`]: taxonomy kind, plus the failing phase in `raw_response` so callers
    /// (and the tests) can see that no later phase ran.
    fn into_send_result(self) -> SendResult {
        let mut result = SendResult::failed(self.message, Some(self.kind));
        result.raw_response = Some(json!({
            "phase": self.phase.as_str(),
            "error_kind": self.kind,
            "retryable": self.retryable,
        }));
        if self.retryable {
            result = result.retryable(self.retry_after);
        }
        result
    }
}

/// Map a **non-2xx** HTTP status onto the send-error taxonomy and whether a retry can help:
/// 400 → `bad_format`, 403 → `forbidden`, 404 → `not_found`, 413 → `too_long`,
/// 429 → `rate_limited` (retryable), 5xx → `transient` (retryable), anything else → `unknown`.
fn classify_status(status: u16) -> (&'static str, bool) {
    match status {
        400 => ("bad_format", false),
        403 => ("forbidden", false),
        404 => ("not_found", false),
        413 => ("too_long", false),
        429 => ("rate_limited", true),
        500..=599 => ("transient", true),
        _ => ("unknown", false),
    }
}

/// `MediaKind` + filename → (`getuploadurl` `media_type`, `item_list` entry type).
///
/// The reference derives both from the file's mime and name (`_outbound_media_builder`,
/// `adapter.py:1740-1751`): raster image → image, `video/*` → video, `.silk` → native voice,
/// everything else — `audio/*` included — → file. `send_voice` forces a file attachment
/// (`adapter.py:1657-1659`), so [`MediaKind::Audio`] always ships as a file; only a
/// [`MediaKind::Document`] whose filename ends in `.silk` takes the native `voice_item` slot.
/// No encoder exists in the reference: `.silk` bytes must already be SILK v3.
fn media_shape(kind: MediaKind, filename: &str) -> (i64, i64) {
    match kind {
        MediaKind::Image => (MEDIA_TYPE_IMAGE, ITEM_IMAGE),
        MediaKind::Video => (MEDIA_TYPE_VIDEO, ITEM_VIDEO),
        MediaKind::Audio => (MEDIA_TYPE_FILE, ITEM_FILE),
        MediaKind::Document if filename.ends_with(".silk") => (MEDIA_TYPE_VOICE, ITEM_VOICE),
        MediaKind::Document => (MEDIA_TYPE_FILE, ITEM_FILE),
    }
}

/// Filename when the caller supplied none.
///
/// The reference always sends a real path and uses its last segment (`Path(path).name`,
/// `adapter.py:1163`); with bare bytes there is no path, so fall back to the names its inbound cache
/// already uses (`adapter.py:685-688`) and `document.bin`, its file default (`adapter.py:932`).
fn default_filename(kind: MediaKind) -> String {
    match kind {
        MediaKind::Image => "image.jpg",
        MediaKind::Video => "video.mp4",
        MediaKind::Audio => "audio.bin",
        MediaKind::Document => "document.bin",
    }
    .to_string()
}

/// One `item_list` entry for an uploaded file (`_media_item`, `adapter.py:661-679`, filled in at
/// `adapter.py:1161-1166`).
///
/// The shared `media` block is `{encrypt_query_param, aes_key, encrypt_type: 1}`; each type then
/// carries its own fields. `file_item.len` is a **string** (`str(kw["plaintext_size"])`,
/// `adapter.py:662`) while the image/video sizes are numbers — mirroring that exactly matters.
fn media_item(
    item_type: i64,
    encrypt_query_param: &str,
    aes_key_for_api: &str,
    ciphertext_size: usize,
    plaintext_size: usize,
    filename: &str,
    rawfilemd5: &str,
) -> Value {
    let media = json!({
        "encrypt_query_param": encrypt_query_param,
        "aes_key": aes_key_for_api,
        "encrypt_type": 1,
    });
    match item_type {
        ITEM_IMAGE => json!({
            "type": item_type,
            "image_item": {"media": media, "mid_size": ciphertext_size},
        }),
        ITEM_VIDEO => json!({
            "type": item_type,
            "video_item": {
                "media": media,
                "video_size": ciphertext_size,
                "play_length": 0,
                "video_md5": rawfilemd5,
            },
        }),
        ITEM_VOICE => json!({
            "type": item_type,
            "voice_item": {
                "media": media,
                "encode_type": 6,
                "bits_per_sample": 16,
                "sample_rate": 24000,
                "playtime": 0,
            },
        }),
        _ => json!({
            "type": item_type,
            "file_item": {
                "media": media,
                "file_name": filename,
                "len": plaintext_size.to_string(),
            },
        }),
    }
}

/// The CDN URL the ciphertext is POSTed to (`adapter.py:1153-1157`).
///
/// `upload_full_url` wins (direct CDN); otherwise the reference builds
/// `{cdn}/upload?encrypted_query_param={quote(upload_param)}&filekey={quote(filekey)}` and fails when
/// the response carried neither. POST, never PUT — the CDN 404s a PUT (`adapter.py:1153`).
fn upload_url_from(cdn_base_url: &str, upload: &Value, filekey: &str) -> Result<String, String> {
    if let Some(full) = upload
        .get("upload_full_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return Ok(full.to_string());
    }
    match upload
        .get("upload_param")
        .and_then(Value::as_str)
        .filter(|param| !param.is_empty())
    {
        Some(param) => Ok(format!(
            "{}/upload?encrypted_query_param={}&filekey={}",
            cdn_base_url.trim_end_matches('/'),
            percent_encode(param),
            percent_encode(filekey)
        )),
        None => Err(format!(
            "getUploadUrl returned neither upload_param nor upload_full_url: {upload}"
        )),
    }
}

/// The media token a successful CDN upload yields (`_upload_ciphertext`, `adapter.py:343-352`).
///
/// The reference reads it from the `x-encrypted-param` **response header**. The frozen
/// [`Transport`](crate::transport::Transport) seam hands adapters a header-less
/// [`HttpResponse`], so that header is not reachable from an adapter; iLink's CDN also echoes the
/// same token as the bare response body, which is what this reads. The body is accepted only when it
/// is exactly one opaque token — never markup, never JSON, never whitespace-separated — and anything
/// else fails the phase rather than sending a media message with an invented
/// `encrypt_query_param`.
fn cdn_encrypt_query_param(response: &HttpResponse) -> Result<String, String> {
    let token = response.body.trim();
    let plausible = !token.is_empty()
        && token.len() <= 1024
        && token.bytes().all(|byte| {
            matches!(
                byte,
                b'A'..=b'Z'
                    | b'a'..=b'z'
                    | b'0'..=b'9'
                    | b'-'
                    | b'_'
                    | b'.'
                    | b'~'
                    | b'='
                    | b'+'
                    | b'/'
                    | b'%'
            )
        });
    if plausible {
        Ok(token.to_string())
    } else {
        Err(format!(
            "CDN upload returned no x-encrypted-param token (the Transport seam exposes no response \
             headers); body: {}",
            truncate(&response.body, 200)
        ))
    }
}

/// `((rawsize + 16) // 16) * 16` — the reference's `filesize` (`adapter.py:1150`).
///
/// This is exactly the PKCS#7 ciphertext length: unaligned payloads round up to the next block, and
/// an already-aligned payload gains a whole 16-byte pad block.
fn padded_size(rawsize: usize) -> usize {
    ((rawsize + AES_BLOCK_BYTES) / AES_BLOCK_BYTES) * AES_BLOCK_BYTES
}

/// PKCS#7 pad to the 16-byte block (`_pkcs7_pad`, `adapter.py:132-134`): always 1..=16 pad bytes, so
/// an aligned payload grows by a full block.
fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad_len = AES_BLOCK_BYTES - (data.len() % AES_BLOCK_BYTES);
    let mut padded = Vec::with_capacity(data.len() + pad_len);
    padded.extend_from_slice(data);
    padded.extend(std::iter::repeat_n(pad_len as u8, pad_len));
    padded
}

/// AES-128-ECB over the PKCS#7-padded payload (`_aes128_ecb_encrypt`, `adapter.py:137-139`).
///
/// ECB has no IV: every 16-byte block is encrypted independently with the same key, which is what the
/// Weixin CDN expects. Errors instead of panicking on a bad key or a non-block payload.
fn aes128_ecb_encrypt(plaintext: &[u8], key: &[u8; AES_KEY_BYTES]) -> Result<Vec<u8>, String> {
    let cipher = aes::Aes128::new_from_slice(key)
        .map_err(|err| format!("weixin AES-128 key rejected: {err}"))?;
    let padded = pkcs7_pad(plaintext);
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks(AES_BLOCK_BYTES) {
        if chunk.len() != AES_BLOCK_BYTES {
            return Err(format!(
                "weixin AES-128 block was {} bytes, expected {AES_BLOCK_BYTES}",
                chunk.len()
            ));
        }
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(block.as_slice());
    }
    Ok(out)
}

/// The per-upload AES-128 key: `secrets.token_bytes(16)` (`adapter.py:1146`), drawn from the crate's
/// existing `getrandom` rather than a new dependency.
fn random_aes_key() -> Result<[u8; AES_KEY_BYTES], String> {
    let mut key = [0u8; AES_KEY_BYTES];
    getrandom::fill(&mut key).map_err(|err| format!("weixin entropy unavailable: {err}"))?;
    Ok(key)
}

/// `secrets.token_hex(len)` — `len` random bytes as lowercase hex (`adapter.py:1146`).
fn random_hex(len: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|err| format!("weixin entropy unavailable: {err}"))?;
    Ok(hex_encode(&bytes))
}

/// Lowercase hex, as Python's `bytes.hex()` (`aeskey`, `filekey`, and the hex string the media
/// message base64-encodes).
fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Python's `quote(value, safe="")` as used for the CDN URL (`adapter.py:1155`): letters, digits and
/// `-_.~` stay literal, every other byte becomes uppercase `%XX`.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Typed result for a failed outbound URL-media download. The fetch helper's reasons never carry
/// the URL or any payload; map oversized bodies to `too_long`, connection failures to retryable
/// `transient`, and unsafe/empty/non-http targets to `bad_format`.
fn remote_media_failure(reason: &str) -> SendResult {
    let message = format!("weixin media download failed: {reason}");
    if reason.contains("byte limit") {
        SendResult::failed(message, Some("too_long"))
    } else if reason == "the attachment could not be downloaded" {
        SendResult::failed(message, Some("transient")).retryable(None)
    } else {
        SendResult::failed(message, Some("bad_format"))
    }
}

/// Which media cap a payload breaks, if any, with the [`SendResult`] kind to report.
///
/// An empty payload is refused (there is nothing to encrypt, and PKCS#7 of nothing is a block of pure
/// padding); so is anything the signed 32-bit `rawsize`/`filesize` fields cannot describe. The
/// reference itself has no byte cap (`_send_file`, `adapter.py:1146-1150`), so no smaller cap is
/// invented here.
fn media_size_error(len: usize) -> Option<(&'static str, String)> {
    if len == 0 {
        return Some((
            "bad_format",
            "weixin media payload is empty: there is nothing to upload".to_string(),
        ));
    }
    if len > WEIXIN_MEDIA_MAX_BYTES {
        return Some((
            "too_long",
            format!(
                "weixin media payload is {len} bytes, above the {WEIXIN_MEDIA_MAX_BYTES}-byte wire \
                 limit (rawsize/filesize are 32-bit JSON integers)"
            ),
        ));
    }
    None
}

/// A fresh iLink `client_id` per message; the reference uses `hermes-weixin-{uuid4}`
/// (`adapter.py:1171`), this uses the process id plus the shared sequence so ids stay unique without
/// a uuid dependency.
fn next_client_id() -> String {
    format!(
        "vikram-weixin-{}-{}",
        std::process::id(),
        CLIENT_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// iLink reported the peer's session stale, so a tokenless re-send may work (`_is_session_expired`,
/// `adapter.py:78-79`).
fn is_session_expired(ret: i64, errcode: i64) -> bool {
    ret == SESSION_EXPIRED_ERRCODE || errcode == SESSION_EXPIRED_ERRCODE
}

/// The stale-session variants of iLink's `-2` (`_is_stale_session_ret`, `adapter.py:70-75`): `-2` with
/// `unknown error` / `prepare failed` is a not-ready session, not a real rate limit.
fn is_stale_session_ret(ret: i64, errcode: i64, errmsg: &str) -> bool {
    let limited = ret == RATE_LIMIT_ERRCODE || errcode == RATE_LIMIT_ERRCODE;
    let message = errmsg.trim().to_ascii_lowercase();
    limited && (message == "unknown error" || message == "prepare failed")
}

/// Lowercase hex MD5 of `data` — the `rawfilemd5` field (`hashlib.md5(data).hexdigest()`,
/// `adapter.py:1147`).
fn md5_hex(data: &[u8]) -> String {
    md5::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{HttpMethod, HttpResponse, Transport, TransportError};
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::Arc;

    struct MockTransport {
        requests: Mutex<Vec<HttpRequest>>,
        responses: Mutex<VecDeque<HttpResponse>>,
        byte_responses: Mutex<VecDeque<Result<Vec<u8>, TransportError>>>,
        byte_caps: Mutex<Vec<usize>>,
    }

    impl MockTransport {
        fn new(responses: Vec<HttpResponse>) -> Arc<Self> {
            Self::with_byte_responses(responses, Vec::new())
        }
        fn with_byte_responses(
            responses: Vec<HttpResponse>,
            byte_responses: Vec<Vec<u8>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
                byte_responses: Mutex::new(byte_responses.into_iter().map(Ok).collect()),
                byte_caps: Mutex::new(Vec::new()),
            })
        }
        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
        fn byte_caps(&self) -> Vec<usize> {
            self.byte_caps.lock().unwrap().clone()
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
            max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            self.requests.lock().unwrap().push(request);
            self.byte_caps.lock().unwrap().push(max_bytes);
            self.byte_responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(TransportError::Request("no scripted byte response".into())))
        }
    }

    fn build(responses: Vec<HttpResponse>) -> (WeixinAdapter, Arc<MockTransport>) {
        build_with_bytes(responses, Vec::new())
    }

    fn build_with_bytes(
        responses: Vec<HttpResponse>,
        byte_responses: Vec<Vec<u8>>,
    ) -> (WeixinAdapter, Arc<MockTransport>) {
        let mock = MockTransport::with_byte_responses(responses, byte_responses);
        let adapter = WeixinAdapter::with_account_store(
            Arc::clone(&mock) as SharedTransport,
            "https://ilinkai.weixin.qq.com",
            "acct",
            "tok",
            WeixinAccountStore::memory(),
        );
        (adapter, mock)
    }

    fn ok() -> HttpResponse {
        HttpResponse {
            status: 200,
            body: json!({"ret": 0, "errcode": 0}).to_string(),
            retry_after: None,
        }
    }

    fn body_of(request: &HttpRequest) -> Value {
        serde_json::from_slice(request.body.as_ref().expect("body")).expect("json")
    }

    /// A 200 whose body is the given JSON value.
    fn json_ok(value: Value) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: value.to_string(),
            retry_after: None,
        }
    }

    /// An arbitrary status with a text body.
    fn status(code: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status: code,
            body: body.to_string(),
            retry_after: None,
        }
    }

    /// A successful CDN upload: a bare media token, which is what
    /// [`cdn_encrypt_query_param`] accepts in place of the unreachable `x-encrypted-param` header.
    fn cdn_ok(token: &str) -> HttpResponse {
        status(200, token)
    }

    /// `getuploadurl`'s answer pointing at a direct CDN URL.
    fn upload_ticket() -> HttpResponse {
        json_ok(json!({"ret": 0, "upload_full_url": "https://cdn.test/upload"}))
    }

    /// Decode lowercase hex in tests (the adapter only ever encodes).
    fn hex_decode(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks(2)
            .map(|pair| {
                let text = std::str::from_utf8(pair).expect("hex");
                u8::from_str_radix(text, 16).expect("hex")
            })
            .collect()
    }

    /// The 16-byte payload most media tests upload (one full AES block).
    fn payload() -> Vec<u8> {
        vec![0x11; 16]
    }

    fn image_media() -> OutboundMedia {
        OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(payload())).with_filename("cat.png")
    }

    /// The three scripted responses of a successful image upload.
    fn happy_responses() -> Vec<HttpResponse> {
        vec![upload_ticket(), cdn_ok("enc-token-1"), ok()]
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[tokio::test]
    async fn send_posts_the_ilink_envelope_and_headers() {
        let (adapter, mock) = build(vec![ok()]);
        let result = adapter.send("peer1", "hi", None, None).await;
        assert!(result.success);
        let requests = mock.requests();
        assert_eq!(
            requests[0].url,
            "https://ilinkai.weixin.qq.com/ilink/bot/sendmessage"
        );
        for header in ["AuthorizationType", "X-WECHAT-UIN", "iLink-App-Id"] {
            assert!(
                requests[0].headers.iter().any(|(name, _)| name == header),
                "missing {header}"
            );
        }
        let body = body_of(&requests[0]);
        assert_eq!(body["msg"]["to_user_id"], "peer1");
        assert_eq!(body["msg"]["message_type"], MSG_TYPE_BOT);
        assert_eq!(body["msg"]["item_list"][0]["type"], ITEM_TEXT);
        assert_eq!(body["msg"]["item_list"][0]["text_item"]["text"], "hi");
    }

    #[tokio::test]
    async fn a_cached_context_token_is_echoed() {
        let (adapter, mock) = build(vec![ok()]);
        adapter.remember_context_token("peer1", "ctx-1");
        adapter.send("peer1", "hi", None, None).await;
        assert_eq!(
            body_of(&mock.requests()[0])["msg"]["context_token"],
            "ctx-1"
        );
    }

    #[tokio::test]
    async fn long_text_is_chunked() {
        let content = "x".repeat(WEIXIN_MAX_MESSAGE_LENGTH + 10);
        let (adapter, mock) = build(vec![ok(), ok()]);
        let result = adapter.send("peer1", &content, None, None).await;
        assert!(result.success);
        assert_eq!(result.continuation_message_ids.len(), 2);
        for request in mock.requests() {
            let text = body_of(&request)["msg"]["item_list"][0]["text_item"]["text"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(text.chars().count() <= WEIXIN_MAX_MESSAGE_LENGTH);
        }
    }

    #[tokio::test]
    async fn a_stale_session_is_retried_without_the_token() {
        let (adapter, mock) = build(vec![
            HttpResponse {
                status: 200,
                body: json!({"ret": -14, "errcode": 0, "errmsg": "session expired"}).to_string(),
                retry_after: None,
            },
            ok(),
        ]);
        adapter.remember_context_token("peer1", "ctx-old");
        let result = adapter.send("peer1", "hi", None, None).await;
        assert!(result.success);
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(body_of(&requests[0])["msg"].get("context_token").is_some());
        assert!(body_of(&requests[1])["msg"].get("context_token").is_none());
    }

    #[tokio::test]
    async fn blank_inputs_make_no_request() {
        let (adapter, mock) = build(vec![]);
        assert!(!adapter.send("", "hi", None, None).await.success);
        assert!(!adapter.send("peer", " ", None, None).await.success);
        assert!(mock.requests().is_empty());
    }

    #[tokio::test]
    async fn poll_parses_text_messages_and_returns_the_cursor() {
        let (adapter, mock) = build(vec![HttpResponse {
            status: 200,
            body: json!({
                "ret": 0,
                "get_updates_buf": "cursor-2",
                "msgs": [
                    {"from_user_id": "peer1", "msg_id": "m1", "create_time": 1700000000,
                     "context_token": "ctx-9",
                     "item_list": [{"type": 1, "text_item": {"text": "hello"}}]},
                    {"from_user_id": "peer2", "msg_id": "m2", "room_id": "room-1",
                     "item_list": [{"type": 1, "text_item": {"text": "group hi"}}]},
                    {"from_user_id": "peer3", "msg_id": "m3", "item_list": []}
                ]
            })
            .to_string(),
            retry_after: None,
        }]);
        let (events, cursor) = adapter.poll_once(Some("cursor-1")).await.unwrap();
        assert_eq!(cursor, "cursor-2");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].text, "hello");
        assert_eq!(events[0].message_id.as_deref(), Some("m1"));
        assert_eq!(events[1].source.chat_type, "group");
        assert_eq!(events[1].source.chat_id, "room-1");
        assert_eq!(body_of(&mock.requests()[0])["get_updates_buf"], "cursor-1");
        assert_eq!(adapter.context_token("peer1").as_deref(), Some("ctx-9"));
    }

    #[tokio::test]
    async fn connect_requires_credentials() {
        let (mut adapter, _) = build(vec![]);
        assert!(adapter.connect(false).await);
        let (mut empty, _) = build(vec![]);
        empty.token.clear();
        assert!(!empty.connect(false).await);
    }

    // ----- outbound media (`_send_file`, adapter.py:1142-1190) -----

    #[tokio::test]
    async fn supports_media_reports_uploads() {
        let (adapter, _) = build(vec![]);
        assert!(adapter.supports_media());
    }

    #[tokio::test]
    async fn url_media_downloads_under_the_guarded_cap_and_uploads_the_derived_filename() {
        let body = b"%PDF-1.4 report body".to_vec();
        let (adapter, mock) = build_with_bytes(happy_responses(), vec![body.clone()]);
        let url = "https://files.example.test/reports/final%20report.pdf?token=secret";
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Url(url.to_string()));
        let result = adapter.send_media("peer1", &media, None).await;
        assert!(result.success, "{:?}", result.error);

        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            4,
            "GET, getuploadurl, CDN POST, sendmessage"
        );
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert_eq!(requests[0].url, url);
        assert!(
            requests[0].headers.is_empty(),
            "the media GET carries no iLink credentials"
        );
        assert_eq!(
            mock.byte_caps(),
            vec![WEIXIN_REMOTE_MEDIA_MAX_BYTES],
            "URL media is capped at the reference 128 MiB media ceiling"
        );
        assert_eq!(body_of(&requests[1])["media_type"], MEDIA_TYPE_FILE);
        assert_eq!(body_of(&requests[1])["rawsize"], body.len());
        let item = &body_of(&requests[3])["msg"]["item_list"][0];
        assert_eq!(item["type"], ITEM_FILE);
        assert_eq!(item["file_item"]["file_name"], "final%20report.pdf");
        assert_eq!(item["file_item"]["len"], body.len().to_string());
    }

    #[tokio::test]
    async fn send_image_downloads_a_url_and_sends_an_image_with_its_caption() {
        let png = b"\x89PNG\r\n\x1a\nweixin-url-image".to_vec();
        let (adapter, mock) = build_with_bytes(
            vec![upload_ticket(), cdn_ok("enc-token-1"), ok(), ok()],
            vec![png.clone()],
        );
        let url = "https://cdn.example.test/cat.png?token=secret";
        let result = adapter.send_image("peer1", url, Some("look"), None).await;
        assert!(result.success, "{:?}", result.error);

        let requests = mock.requests();
        assert_eq!(requests.len(), 5, "GET, upload, CDN, caption, media");
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert_eq!(requests[0].url, url);
        assert!(requests[0].headers.is_empty());
        assert_eq!(mock.byte_caps(), vec![WEIXIN_REMOTE_MEDIA_MAX_BYTES]);
        assert_eq!(body_of(&requests[1])["media_type"], MEDIA_TYPE_IMAGE);
        assert_eq!(body_of(&requests[1])["rawsize"], png.len());
        assert_eq!(
            body_of(&requests[3])["msg"]["item_list"][0]["text_item"]["text"],
            "look"
        );
        assert_eq!(
            body_of(&requests[4])["msg"]["item_list"][0]["type"],
            ITEM_IMAGE
        );
    }

    #[tokio::test]
    async fn send_image_falls_back_to_text_on_an_unsafe_url_without_a_download() {
        let (adapter, mock) = build(vec![ok()]);
        let url = "http://127.0.0.1/secret.png";
        let result = adapter.send_image("peer1", url, Some("look"), None).await;
        assert!(result.success, "{:?}", result.error);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            body_of(&requests[0])["msg"]["item_list"][0]["text_item"]["text"],
            "look\nhttp://127.0.0.1/secret.png"
        );
        assert!(
            mock.byte_caps().is_empty(),
            "the guard refuses before the byte transport is called"
        );
    }

    #[tokio::test]
    async fn send_image_falls_back_to_text_after_retrying_a_failed_download() {
        let (adapter, mock) = build_with_bytes(vec![ok()], vec![]);
        let url = "https://cdn.example.test/missing.png?token=secret";
        let result = adapter.send_image("peer1", url, Some("look"), None).await;
        assert!(result.success, "{:?}", result.error);

        let requests = mock.requests();
        assert_eq!(requests.len(), 4, "two retries then the text fallback");
        assert_eq!(mock.byte_caps(), vec![WEIXIN_REMOTE_MEDIA_MAX_BYTES; 3]);
        for request in &requests[..3] {
            assert_eq!(request.method, HttpMethod::Get);
            assert_eq!(request.url, url);
        }
        assert_eq!(
            body_of(&requests[3])["msg"]["item_list"][0]["text_item"]["text"],
            format!("look\n{url}")
        );
    }

    #[tokio::test]
    async fn send_image_upload_failure_is_not_downgraded_to_text() {
        let png = b"\x89PNG\r\n\x1a\nweixin-url-image".to_vec();
        let (adapter, mock) = build_with_bytes(vec![status(403, "forbidden")], vec![png]);
        let result = adapter
            .send_image(
                "peer1",
                "https://cdn.example.test/cat.png",
                Some("look"),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert_eq!(
            mock.requests().len(),
            2,
            "the GET and the failed getuploadurl; no text fallback"
        );
    }

    #[tokio::test]
    async fn direct_url_send_media_refusal_is_typed_without_a_request() {
        let (adapter, mock) = build(vec![]);
        let media = OutboundMedia::image_url("http://127.0.0.1/secret.png");
        let result = adapter.send_media("peer1", &media, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            mock.requests().is_empty(),
            "a refusal must not hit the wire"
        );
    }

    #[tokio::test]
    async fn empty_bytes_and_a_blank_recipient_make_no_request() {
        let (adapter, mock) = build(vec![]);
        let empty = OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(Vec::new()));
        let result = adapter.send_media("peer1", &empty, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("empty")
        );

        let result = adapter.send_media("  ", &image_media(), None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(mock.requests().is_empty());
    }

    #[test]
    fn media_size_caps_come_from_the_wire_integers() {
        assert!(media_size_error(0).is_some());
        assert!(media_size_error(1).is_none());
        assert!(media_size_error(WEIXIN_MEDIA_MAX_BYTES).is_none());
        let (kind, message) = media_size_error(WEIXIN_MEDIA_MAX_BYTES + 1).expect("over the cap");
        assert_eq!(kind, "too_long");
        assert!(message.contains("32-bit"), "{message}");
        assert_eq!(WEIXIN_MEDIA_MAX_BYTES, i32::MAX as usize);
    }

    #[test]
    fn pkcs7_padding_and_the_filesize_formula_match_the_reference() {
        assert_eq!(pkcs7_pad(b""), vec![16u8; 16]);
        assert_eq!(pkcs7_pad(b"hello"), {
            let mut expected = b"hello".to_vec();
            expected.extend([11u8; 11]);
            expected
        });
        // An already-aligned payload gains a whole pad block (adapter.py:132-134).
        let aligned = pkcs7_pad(&[0xab; 16]);
        assert_eq!(aligned.len(), 32);
        assert_eq!(&aligned[16..], &[16u8; 16]);

        // `((rawsize + 16) // 16) * 16` (adapter.py:1150) is the padded length, always.
        for rawsize in [1usize, 5, 15, 16, 17, 31, 32, 1000] {
            assert_eq!(padded_size(rawsize), pkcs7_pad(&vec![0u8; rawsize]).len());
        }
    }

    #[test]
    fn aes128_ecb_matches_the_nist_vector_and_pads_with_pkcs7() {
        // Key from NIST SP 800-38A F.1.1; the first ciphertext block is that published vector, and
        // the second is the PKCS#7 pad block. Cross-checked with `openssl enc -aes-128-ecb -nosalt`.
        let key: [u8; AES_KEY_BYTES] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let plaintext = hex_decode("6bc1bee22e409f96e93d7e117393172a");
        let ciphertext = aes128_ecb_encrypt(&plaintext, &key).expect("encrypt");
        assert_eq!(
            hex_encode(&ciphertext),
            "3ad77bb40d7a3660a89ecaf32466ef97a254be88e037ddd9d79fb6411c3f9df8"
        );
        // 16 bytes in → 32 bytes out: PKCS#7 added a full block.
        assert_eq!(ciphertext.len(), padded_size(plaintext.len()));

        // Five bytes → one block, and the vector matches the same tool.
        let key: [u8; AES_KEY_BYTES] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let ciphertext = aes128_ecb_encrypt(b"hello", &key).expect("encrypt");
        assert_eq!(ciphertext.len(), 16);
        assert_eq!(hex_encode(&ciphertext), "5d8749e2af7531b2bf6661e9e5daf012");
    }

    #[test]
    fn md5_matches_the_rfc_1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }

    #[test]
    fn random_keys_are_hex_and_the_right_length() {
        let key = random_aes_key().expect("entropy");
        assert_eq!(key.len(), AES_KEY_BYTES);
        let filekey = random_hex(FILEKEY_BYTES).expect("entropy");
        assert_eq!(filekey.len(), FILEKEY_BYTES * 2);
        assert!(filekey.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(random_hex(FILEKEY_BYTES).expect("entropy"), filekey);
    }

    #[test]
    fn percent_encoding_matches_python_quote_with_an_empty_safe_set() {
        assert_eq!(percent_encode("abc-_.~"), "abc-_.~");
        assert_eq!(percent_encode("a+b/c=="), "a%2Bb%2Fc%3D%3D");
        assert_eq!(percent_encode("a b&c"), "a%20b%26c");
    }

    #[tokio::test]
    async fn getuploadurl_posts_the_reference_fields() {
        let (adapter, mock) = build(happy_responses());
        let payload = payload();
        assert!(
            adapter
                .send_media("peer1", &image_media(), None)
                .await
                .success
        );

        let requests = mock.requests();
        assert_eq!(
            requests[0].url,
            "https://ilinkai.weixin.qq.com/ilink/bot/getuploadurl"
        );
        assert_eq!(requests[0].method, HttpMethod::Post);
        for header in [
            "AuthorizationType",
            "X-WECHAT-UIN",
            "iLink-App-Id",
            "iLink-App-ClientVersion",
            "Authorization",
        ] {
            assert!(
                requests[0].headers.iter().any(|(name, _)| name == header),
                "missing {header}"
            );
        }
        let body = body_of(&requests[0]);
        // Field for field, adapter.py:333-340.
        assert_eq!(body["media_type"], MEDIA_TYPE_IMAGE);
        assert_eq!(body["to_user_id"], "peer1");
        assert_eq!(body["rawsize"], payload.len());
        assert_eq!(body["rawfilemd5"], md5_hex(&payload));
        assert_eq!(body["filesize"], padded_size(payload.len()));
        assert_eq!(body["no_need_thumb"], true);
        let filekey = body["filekey"].as_str().expect("filekey");
        assert_eq!(filekey.len(), FILEKEY_BYTES * 2, "secrets.token_hex(16)");
        assert!(filekey.chars().all(|c| c.is_ascii_hexdigit()));
        let aeskey = body["aeskey"].as_str().expect("aeskey");
        assert_eq!(aeskey.len(), AES_KEY_BYTES * 2);
        assert_eq!(hex_decode(aeskey).len(), AES_KEY_BYTES);
    }

    #[tokio::test]
    async fn cdn_upload_posts_the_ciphertext_with_only_the_content_type() {
        let (adapter, mock) = build(happy_responses());
        let payload = payload();
        assert!(
            adapter
                .send_media("peer1", &image_media(), None)
                .await
                .success
        );

        let requests = mock.requests();
        let upload = &requests[1];
        assert_eq!(upload.url, "https://cdn.test/upload");
        assert_eq!(upload.method, HttpMethod::Post);
        assert_eq!(
            upload.headers,
            vec![(
                "Content-Type".to_string(),
                "application/octet-stream".to_string()
            )],
            "the CDN POST carries no bot token, exactly like adapter.py:345"
        );
        // The body is the AES-128-ECB(+PKCS#7) encryption with the key from getuploadurl.
        let key: [u8; AES_KEY_BYTES] =
            hex_decode(body_of(&requests[0])["aeskey"].as_str().expect("aeskey"))
                .try_into()
                .expect("16-byte key");
        let expected = aes128_ecb_encrypt(&payload, &key).expect("encrypt");
        assert_eq!(upload.body.as_deref(), Some(expected.as_slice()));
        assert_eq!(upload.body.as_ref().map(Vec::len), Some(padded_size(16)));
    }

    #[tokio::test]
    async fn the_cdn_url_is_built_from_upload_param_when_no_full_url_is_given() {
        let (adapter, mock) = build(vec![
            json_ok(json!({"ret": 0, "upload_param": "a b+c/d="})),
            cdn_ok("token-2"),
            ok(),
        ]);
        assert!(
            adapter
                .send_media("peer1", &image_media(), None)
                .await
                .success
        );
        let requests = mock.requests();
        let filekey = body_of(&requests[0])["filekey"]
            .as_str()
            .expect("filekey")
            .to_string();
        assert_eq!(
            requests[1].url,
            format!(
                "{WEIXIN_CDN_BASE_URL}/upload?encrypted_query_param=a%20b%2Bc%2Fd%3D&filekey={filekey}"
            )
        );
    }

    #[tokio::test]
    async fn the_media_message_carries_the_reference_media_fields() {
        let (adapter, mock) = build(happy_responses());
        adapter.remember_context_token("peer1", "ctx-1");
        let payload = payload();
        let result = adapter
            .send_media("peer1", &image_media(), Some("ignored"))
            .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.error_kind, None);

        let requests = mock.requests();
        assert_eq!(
            requests[2].url,
            "https://ilinkai.weixin.qq.com/ilink/bot/sendmessage"
        );
        let msg = body_of(&requests[2])["msg"].clone();
        assert_eq!(msg["from_user_id"], "");
        assert_eq!(msg["to_user_id"], "peer1");
        assert_eq!(msg["message_type"], MSG_TYPE_BOT);
        assert_eq!(msg["message_state"], MSG_STATE_FINISH);
        assert_eq!(msg["context_token"], "ctx-1");
        assert!(
            msg["client_id"]
                .as_str()
                .unwrap_or_default()
                .starts_with("vikram-weixin-")
        );
        let item = &msg["item_list"][0];
        assert_eq!(item["type"], ITEM_IMAGE);
        let media = &item["image_item"]["media"];
        assert_eq!(media["encrypt_query_param"], "enc-token-1");
        assert_eq!(media["encrypt_type"], 1);
        let aeskey_hex = body_of(&requests[0])["aeskey"]
            .as_str()
            .expect("aeskey")
            .to_string();
        assert_eq!(
            media["aes_key"],
            Value::String(base64_encode(aeskey_hex.as_bytes())),
            "aes_key is base64(hex string), not base64(raw bytes) (adapter.py:1160-1163)"
        );
        assert_eq!(
            item["image_item"]["mid_size"],
            padded_size(payload.len()),
            "mid_size is the ciphertext size"
        );
        assert_eq!(
            result.message_id,
            msg["client_id"].as_str().map(str::to_owned)
        );
        // One media message, no caption: the id list holds exactly that send.
        assert_eq!(result.continuation_message_ids.len(), 1);
        assert_eq!(
            result.continuation_message_ids.first().map(String::as_str),
            result.message_id.as_deref()
        );
    }

    #[tokio::test]
    async fn document_and_video_and_audio_use_the_reference_item_shapes() {
        // Documents ship as file_item with a *string* length (adapter.py:662).
        let (adapter, mock) = build(vec![upload_ticket(), cdn_ok("tok-file"), ok()]);
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(payload()))
            .with_mime("application/pdf")
            .with_filename("report.pdf");
        assert!(adapter.send_media("peer1", &media, None).await.success);
        let requests = mock.requests();
        assert_eq!(body_of(&requests[0])["media_type"], MEDIA_TYPE_FILE);
        let item = &body_of(&requests[2])["msg"]["item_list"][0];
        assert_eq!(item["type"], ITEM_FILE);
        assert_eq!(item["file_item"]["file_name"], "report.pdf");
        assert_eq!(item["file_item"]["len"], payload().len().to_string());
        assert!(item["file_item"]["len"].is_string());

        // Video carries video_size, play_length and video_md5 (adapter.py:664-665).
        let (adapter, mock) = build(vec![upload_ticket(), cdn_ok("tok-video"), ok()]);
        let media = OutboundMedia::new(MediaKind::Video, MediaSource::Bytes(payload()))
            .with_filename("clip.mp4");
        assert!(adapter.send_media("peer1", &media, None).await.success);
        let requests = mock.requests();
        assert_eq!(body_of(&requests[0])["media_type"], MEDIA_TYPE_VIDEO);
        let item = &body_of(&requests[2])["msg"]["item_list"][0];
        assert_eq!(item["type"], ITEM_VIDEO);
        assert_eq!(item["video_item"]["video_size"], padded_size(16));
        assert_eq!(item["video_item"]["play_length"], 0);
        assert_eq!(item["video_item"]["video_md5"], md5_hex(&payload()));

        // Audio is deliberately a file attachment (adapter.py:1128-1130).
        let (adapter, mock) = build(vec![upload_ticket(), cdn_ok("tok-audio"), ok()]);
        let media = OutboundMedia::new(MediaKind::Audio, MediaSource::Bytes(payload()))
            .with_filename("voice.mp3");
        assert!(adapter.send_media("peer1", &media, None).await.success);
        let requests = mock.requests();
        assert_eq!(body_of(&requests[0])["media_type"], MEDIA_TYPE_FILE);
        let item = &body_of(&requests[2])["msg"]["item_list"][0];
        assert_eq!(item["type"], ITEM_FILE);
        assert_eq!(item["file_item"]["file_name"], "voice.mp3");
    }

    #[tokio::test]
    async fn a_missing_filename_falls_back_per_kind() {
        let (adapter, mock) = build(vec![upload_ticket(), cdn_ok("tok"), ok()]);
        let media = OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(payload()));
        assert!(adapter.send_media("peer1", &media, None).await.success);
        let requests = mock.requests();
        let item = &body_of(&requests[2])["msg"]["item_list"][0];
        assert_eq!(item["image_item"].get("file_name"), None);
        assert_eq!(default_filename(MediaKind::Image), "image.jpg");
        assert_eq!(default_filename(MediaKind::Document), "document.bin");
    }

    #[tokio::test]
    async fn a_caption_is_sent_as_a_preceding_text_message() {
        let (adapter, mock) = build(vec![upload_ticket(), cdn_ok("tok"), ok(), ok()]);
        let media = image_media().with_caption("look at this");
        let result = adapter.send_media("peer1", &media, None).await;
        assert!(result.success);
        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        let caption = body_of(&requests[2])["msg"].clone();
        assert_eq!(caption["item_list"][0]["type"], ITEM_TEXT);
        assert_eq!(caption["item_list"][0]["text_item"]["text"], "look at this");
        let media_msg = body_of(&requests[3])["msg"].clone();
        assert_eq!(media_msg["item_list"][0]["type"], ITEM_IMAGE);
        // Both ids in send order, media last (adapter.py:1166-1190).
        assert_eq!(result.continuation_message_ids.len(), 2);
        assert_eq!(
            result.continuation_message_ids.last().map(String::as_str),
            result.message_id.as_deref()
        );
        assert_eq!(
            result.continuation_message_ids[0],
            caption["client_id"].as_str().unwrap_or_default()
        );
        assert_eq!(
            result.message_id.as_deref(),
            media_msg["client_id"].as_str()
        );
    }

    #[tokio::test]
    async fn a_blank_caption_is_not_sent() {
        let (adapter, mock) = build(vec![upload_ticket(), cdn_ok("tok"), ok()]);
        let media = image_media().with_caption("   \n ");
        assert!(adapter.send_media("peer1", &media, None).await.success);
        assert_eq!(mock.requests().len(), 3);
        assert_eq!(
            body_of(&mock.requests()[2])["msg"]["item_list"][0]["type"],
            ITEM_IMAGE
        );
    }

    #[tokio::test]
    async fn an_upload_url_failure_stops_before_the_cdn() {
        for (scripted, expected_kind) in [
            (status(500, "boom"), "transient"),
            (status(429, "slow down"), "rate_limited"),
            (status(403, "nope"), "forbidden"),
            (status(400, "bad"), "bad_format"),
            (status(404, "gone"), "not_found"),
            (status(413, "big"), "too_long"),
            (status(418, "teapot"), "unknown"),
        ] {
            let (adapter, mock) = build(vec![scripted]);
            let result = adapter.send_media("peer1", &image_media(), None).await;
            assert!(!result.success);
            assert_eq!(result.error_kind.as_deref(), Some(expected_kind));
            assert_eq!(
                result
                    .raw_response
                    .as_ref()
                    .and_then(|raw| raw["phase"].as_str()),
                Some("upload_url")
            );
            assert_eq!(mock.requests().len(), 1, "the CDN must never be touched");
        }
    }

    #[tokio::test]
    async fn an_upload_ticket_without_a_cdn_target_stops_before_the_cdn() {
        let (adapter, mock) = build(vec![json_ok(json!({"ret": 0}))]);
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("neither upload_param nor upload_full_url")
        );
        assert_eq!(
            result
                .raw_response
                .as_ref()
                .and_then(|raw| raw["phase"].as_str()),
            Some("upload_url")
        );
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_cdn_status_failure_stops_before_the_message() {
        let (adapter, mock) = build(vec![upload_ticket(), status(403, "denied")]);
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert!(!result.retryable);
        assert_eq!(
            result
                .raw_response
                .as_ref()
                .and_then(|raw| raw["phase"].as_str()),
            Some("cdn_upload")
        );
        assert_eq!(
            mock.requests().len(),
            2,
            "no sendmessage after a CDN failure"
        );
    }

    #[tokio::test]
    async fn a_cdn_response_without_a_token_stops_before_the_message() {
        let (adapter, mock) = build(vec![
            upload_ticket(),
            status(200, "<html>not a token</html>"),
        ]);
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("x-encrypted-param"),
            "{:?}",
            result.error
        );
        assert_eq!(
            result
                .raw_response
                .as_ref()
                .and_then(|raw| raw["phase"].as_str()),
            Some("cdn_upload")
        );
        assert_eq!(mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_media_message_error_surfaces_the_phase() {
        let (adapter, mock) = build(vec![
            upload_ticket(),
            cdn_ok("tok"),
            json_ok(json!({"ret": 0, "errcode": -2, "errmsg": "rate limited"})),
        ]);
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("rate_limited"));
        assert!(result.retryable);
        assert_eq!(
            result
                .raw_response
                .as_ref()
                .and_then(|raw| raw["phase"].as_str()),
            Some("media_message")
        );
        assert_eq!(mock.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_not_ready_session_is_forbidden_and_not_retried() {
        let (adapter, mock) = build(vec![
            upload_ticket(),
            cdn_ok("tok"),
            json_ok(json!({"ret": -2, "errcode": -2, "errmsg": "prepare failed"})),
        ]);
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("forbidden"));
        assert!(!result.retryable);
        assert_eq!(mock.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_stale_session_is_retried_once_without_the_context_token() {
        let (adapter, mock) = build(vec![
            upload_ticket(),
            cdn_ok("tok"),
            json_ok(json!({"ret": -14, "errcode": 0, "errmsg": "session expired"})),
            ok(),
        ]);
        adapter.remember_context_token("peer1", "ctx-old");
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(result.success, "{result:?}");
        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(body_of(&requests[2])["msg"]["context_token"], "ctx-old");
        assert!(
            body_of(&requests[3])["msg"].get("context_token").is_none(),
            "the retry drops the stale token (adapter.py:1181-1185)"
        );
        assert!(
            adapter.context_token("peer1").is_none(),
            "the stale token is forgotten for later sends"
        );
    }

    #[tokio::test]
    async fn a_transport_error_is_retryable_and_stops_the_chain() {
        struct BrokenTransport;
        #[async_trait]
        impl Transport for BrokenTransport {
            async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
                Err(TransportError::Request("connection reset".into()))
            }
        }
        let adapter = WeixinAdapter::with_account_store(
            Arc::new(BrokenTransport) as SharedTransport,
            "https://ilinkai.weixin.qq.com",
            "acct",
            "tok",
            WeixinAccountStore::memory(),
        );
        let result = adapter.send_media("peer1", &image_media(), None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert_eq!(
            result
                .raw_response
                .as_ref()
                .and_then(|raw| raw["phase"].as_str()),
            Some("upload_url")
        );
    }

    #[test]
    fn status_mapping_covers_the_reference_statuses() {
        assert_eq!(classify_status(400), ("bad_format", false));
        assert_eq!(classify_status(403), ("forbidden", false));
        assert_eq!(classify_status(404), ("not_found", false));
        assert_eq!(classify_status(413), ("too_long", false));
        assert_eq!(classify_status(429), ("rate_limited", true));
        assert_eq!(classify_status(500), ("transient", true));
        assert_eq!(classify_status(503), ("transient", true));
        assert_eq!(classify_status(418), ("unknown", false));
        assert_eq!(classify_status(401), ("unknown", false));
    }

    #[test]
    fn media_shapes_follow_the_reference_mime_mapping() {
        assert_eq!(
            media_shape(MediaKind::Image, "cat.png"),
            (MEDIA_TYPE_IMAGE, ITEM_IMAGE)
        );
        assert_eq!(
            media_shape(MediaKind::Video, "clip.mp4"),
            (MEDIA_TYPE_VIDEO, ITEM_VIDEO)
        );
        assert_eq!(
            media_shape(MediaKind::Audio, "voice.mp3"),
            (MEDIA_TYPE_FILE, ITEM_FILE)
        );
        assert_eq!(
            media_shape(MediaKind::Audio, "voice.silk"),
            (MEDIA_TYPE_FILE, ITEM_FILE),
            "send_voice forces a file attachment even for .silk (adapter.py:1657-1659)"
        );
        assert_eq!(
            media_shape(MediaKind::Document, "report.pdf"),
            (MEDIA_TYPE_FILE, ITEM_FILE)
        );
        assert_eq!(
            media_shape(MediaKind::Document, "voice.silk"),
            (MEDIA_TYPE_VOICE, ITEM_VOICE),
            "an existing .silk document takes the native voice slot (adapter.py:1749-1750)"
        );
        assert_eq!(
            media_shape(MediaKind::Document, "voice.SILK"),
            (MEDIA_TYPE_FILE, ITEM_FILE),
            "the reference suffix check is case-sensitive (path.endswith('.silk'))"
        );
    }

    #[test]
    fn the_upload_ticket_prefers_the_direct_cdn_url() {
        let ticket = json!({
            "upload_full_url": "https://cdn.test/direct",
            "upload_param": "ignored",
        });
        assert_eq!(
            upload_url_from(WEIXIN_CDN_BASE_URL, &ticket, "fk"),
            Ok("https://cdn.test/direct".to_string())
        );
        let ticket = json!({"upload_full_url": "", "upload_param": "p"});
        assert_eq!(
            upload_url_from("https://cdn.test/c2c/", &ticket, "fk"),
            Ok("https://cdn.test/c2c/upload?encrypted_query_param=p&filekey=fk".to_string())
        );
        assert!(upload_url_from(WEIXIN_CDN_BASE_URL, &json!({}), "fk").is_err());
    }

    // ----- inbound parity: media, dedup, chat/message mapping -----

    fn updates(msgs: Value) -> HttpResponse {
        json_ok(json!({"ret": 0, "get_updates_buf": "cursor-next", "msgs": msgs}))
    }

    fn cleanup_event(event: &MessageEvent) {
        for path in &event.media_urls {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn inbound_image_downloads_to_cache_and_populates_media_fields() {
        let png = b"\x89PNG\r\n\x1a\nfake-image".to_vec();
        let message = json!({
            "from_user_id": "peer1",
            "message_id": "m-img",
            "item_list": [{
                "type": ITEM_IMAGE,
                "image_item": {
                    "file_name": "cat.png",
                    "media": {"encrypt_query_param": "img+q/1"}
                }
            }]
        });
        let (adapter, mock) = build_with_bytes(vec![updates(json!([message]))], vec![png.clone()]);
        let (events, _) = adapter.poll_once(None).await.unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.text, "");
        assert_eq!(event.message_type, MessageType::Photo);
        assert_eq!(event.media_types, vec!["image/jpeg"]);
        assert_eq!(event.media_filenames, vec!["cat.png"]);
        assert_eq!(event.media_urls.len(), 1);
        let path = &event.media_urls[0];
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .expect("temp file name");
        assert!(name.starts_with("vikram-weixin-"), "{name}");
        assert!(name.ends_with(".jpg"), "{name}");
        assert_eq!(std::fs::read(path).unwrap(), png);
        assert!(event.metadata.get("weixin_media").is_some());

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, HttpMethod::Get);
        assert_eq!(
            requests[1].url,
            "https://novac2c.cdn.weixin.qq.com/c2c/download?encrypted_query_param=img%2Bq%2F1"
        );
        assert_eq!(mock.byte_caps(), vec![WEIXIN_INBOUND_MEDIA_MAX_BYTES]);
        cleanup_event(event);
    }

    #[tokio::test]
    async fn inbound_image_decrypts_base64_hex_key_and_raw_aeskey_override() {
        let key = [0x11u8; 16];
        let plaintext = b"\x89PNG\r\n\x1a\nbody".to_vec();
        let ciphertext = aes128_ecb_encrypt(&plaintext, &key).unwrap();
        let aes_key_b64 = base64_encode(hex_encode(&key).as_bytes());
        let message = json!({
            "from_user_id": "peer1",
            "message_id": "m-key",
            "item_list": [{
                "type": ITEM_IMAGE,
                "image_item": {
                    "file_name": "a.jpg",
                    "media": {
                        "encrypt_query_param": "q1",
                        "aes_key": aes_key_b64
                    }
                }
            }]
        });
        let (adapter, _) = build_with_bytes(vec![updates(json!([message]))], vec![ciphertext]);
        let (events, _) = adapter.poll_once(None).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(std::fs::read(&events[0].media_urls[0]).unwrap(), plaintext);
        cleanup_event(&events[0]);

        let key2 = [0x22u8; 16];
        let ciphertext2 = aes128_ecb_encrypt(&plaintext, &key2).unwrap();
        let wrong_key = base64_encode(&[0x33u8; 16]);
        let message2 = json!({
            "from_user_id": "peer1",
            "message_id": "m-key-override",
            "item_list": [{
                "type": ITEM_IMAGE,
                "image_item": {
                    "aeskey": hex_encode(&key2),
                    "media": {
                        "encrypt_query_param": "q2",
                        "aes_key": wrong_key
                    }
                }
            }]
        });
        let (adapter, _) = build_with_bytes(vec![updates(json!([message2]))], vec![ciphertext2]);
        let (events, _) = adapter.poll_once(None).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(std::fs::read(&events[0].media_urls[0]).unwrap(), plaintext);
        cleanup_event(&events[0]);
    }

    #[test]
    fn inbound_media_url_uses_allowlist_and_query_fallback() {
        let media = json!({
            "full_url": "https://mmbiz.qpic.cn/x.jpg",
            "encrypt_query_param": "ignored"
        });
        assert_eq!(
            inbound_media_url(WEIXIN_CDN_BASE_URL, &media).unwrap(),
            "https://mmbiz.qpic.cn/x.jpg"
        );
        for bad in [
            "https://evil.example/x.jpg",
            "ftp://mmbiz.qpic.cn/x.jpg",
            "not a url",
        ] {
            assert!(
                inbound_media_url(WEIXIN_CDN_BASE_URL, &json!({"full_url": bad})).is_err(),
                "{bad}"
            );
        }
        assert_eq!(
            inbound_media_url(
                "https://novac2c.cdn.weixin.qq.com/c2c/",
                &json!({"encrypt_query_param": "a b+c/d="})
            )
            .unwrap(),
            "https://novac2c.cdn.weixin.qq.com/c2c/download?encrypted_query_param=a%20b%2Bc%2Fd%3D"
        );
        assert!(inbound_media_url(WEIXIN_CDN_BASE_URL, &json!({})).is_err());
    }

    #[tokio::test]
    async fn inbound_download_failures_append_reference_notes() {
        let messages = json!([
            {
                "from_user_id": "peer1",
                "message_id": "f1",
                "item_list": [
                    {"type": ITEM_TEXT, "text_item": {"text": "caption"}},
                    {"type": ITEM_FILE, "file_item": {
                        "file_name": "a.pdf",
                        "media": {"full_url": "https://evil.example/a.pdf"}
                    }}
                ]
            },
            {
                "from_user_id": "peer1",
                "message_id": "f2",
                "item_list": [{"type": ITEM_FILE, "file_item": {"file_name": "a.pdf"}}]
            },
            {
                "from_user_id": "peer1",
                "message_id": "f3",
                "item_list": [{"type": ITEM_IMAGE, "image_item": {
                    "media": {"encrypt_query_param": "bad"}
                }}]
            }
        ]);
        let (adapter, mock) = build_with_bytes(
            vec![updates(messages)],
            vec![b"<html>not an image</html>".to_vec()],
        );
        let (events, _) = adapter.poll_once(None).await.unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[0].text,
            "caption\n\n[Attachment download failed: file]"
        );
        assert_eq!(events[1].text, "[Attachment download failed: file]");
        assert_eq!(events[2].text, "[Attachment download failed: image]");
        assert!(events.iter().all(|event| event.media_urls.is_empty()));
        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            2,
            "disallowed full_url and missing media must not hit the wire"
        );
        assert_eq!(
            requests[1].url,
            "https://novac2c.cdn.weixin.qq.com/c2c/download?encrypted_query_param=bad"
        );
    }

    #[tokio::test]
    async fn content_dedup_suppresses_duplicate_text_and_tracks_media_refs() {
        let png = b"\x89PNG\r\n\x1a\nimg".to_vec();
        let messages = json!([
            {
                "from_user_id": "peer1",
                "message_id": "m1",
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "same text"}}]
            },
            {
                "from_user_id": "peer1",
                "message_id": "m2",
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "same text"}}]
            },
            {
                "from_user_id": "peer1",
                "message_id": "m3",
                "item_list": [
                    {"type": ITEM_TEXT, "text_item": {"text": "same text"}},
                    {"type": ITEM_IMAGE, "image_item": {
                        "media": {"encrypt_query_param": "img-1"}
                    }}
                ]
            },
            {
                "from_user_id": "peer1",
                "message_id": "m4",
                "item_list": [
                    {"type": ITEM_TEXT, "text_item": {"text": "same text"}},
                    {"type": ITEM_IMAGE, "image_item": {
                        "media": {"encrypt_query_param": "img-1"}
                    }}
                ]
            }
        ]);
        let (adapter, mock) = build_with_bytes(vec![updates(messages)], vec![png]);
        let (events, _) = adapter.poll_once(None).await.unwrap();
        let ids: Vec<_> = events
            .iter()
            .map(|event| event.message_id.clone().unwrap())
            .collect();
        assert_eq!(ids, vec!["m1", "m3"]);
        assert_eq!(events[1].media_urls.len(), 1);
        assert_eq!(events[1].media_filenames, vec!["image.jpg"]);
        assert_eq!(
            mock.requests().len(),
            2,
            "dedup runs before downloads; only m3 downloads its attachment"
        );
        cleanup_event(&events[1]);
    }

    #[tokio::test]
    async fn approval_dedup_requires_positive_create_time_ms() {
        let messages = json!([
            {
                "from_user_id": "u",
                "message_id": "a1",
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "/approve"}}]
            },
            {
                "from_user_id": "u",
                "message_id": "a2",
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "/approve"}}]
            },
            {
                "from_user_id": "u",
                "message_id": "a3",
                "create_time_ms": 42,
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "/approve"}}]
            },
            {
                "from_user_id": "u",
                "message_id": "a4",
                "create_time_ms": 42,
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "/approve"}}]
            },
            {
                "from_user_id": "u",
                "message_id": "a5",
                "create_time_ms": 43,
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "/approve"}}]
            }
        ]);
        let (adapter, _) = build(vec![updates(messages)]);
        let (events, _) = adapter.poll_once(None).await.unwrap();
        let ids: Vec<_> = events
            .iter()
            .map(|event| event.message_id.clone().unwrap())
            .collect();
        assert_eq!(ids, vec!["a1", "a2", "a3", "a5"]);
        assert_eq!(events[0].message_type, MessageType::Command);
    }

    #[test]
    fn content_dedup_key_matches_reference_json_vectors() {
        assert_eq!(
            content_dedup_key("wxid_user1", "dm", "wxid_user1", "hello world", None, &[]),
            "content:v2:2ab3d1faeed033ff42804cf65f9536b3"
        );
        let refs = vec![json!([ITEM_IMAGE, "img-q"])];
        assert_eq!(
            content_dedup_key("wxid_user1", "group", "room-1", "same text", None, &refs),
            "content:v2:c08f50eaad88bac0c412733f1f8d0e0a"
        );
        assert_eq!(
            content_dedup_key("wxid_user1", "dm", "wxid_user1", "/approve", Some(42), &[]),
            "content:v2:d49be825486c9b16439b82cf33cd91e4"
        );
    }

    #[test]
    fn chat_type_detection_matches_reference() {
        let account = "acct";
        assert_eq!(
            guess_chat_type(&json!({"room_id": "r1", "from_user_id": "u"}), account),
            ("group".to_string(), "r1".to_string())
        );
        assert_eq!(
            guess_chat_type(&json!({"chat_room_id": "r2", "from_user_id": "u"}), account),
            ("group".to_string(), "r2".to_string())
        );
        assert_eq!(
            guess_chat_type(
                &json!({"to_user_id": "other", "from_user_id": "u", "msg_type": 1}),
                account
            ),
            ("group".to_string(), "other".to_string())
        );
        assert_eq!(
            guess_chat_type(
                &json!({"to_user_id": "acct", "from_user_id": "u", "msg_type": 1}),
                account
            ),
            ("dm".to_string(), "u".to_string())
        );
        assert_eq!(
            guess_chat_type(
                &json!({"to_user_id": "other", "from_user_id": "u", "msg_type": 2}),
                account
            ),
            ("dm".to_string(), "u".to_string())
        );
        assert_eq!(
            guess_chat_type(
                &json!({"room_id": "", "chat_room_id": "r3", "from_user_id": "u"}),
                account
            ),
            ("group".to_string(), "r3".to_string())
        );
    }

    #[tokio::test]
    async fn poll_uses_chat_room_id_and_to_user_id_group_mapping() {
        let messages = json!([
            {
                "from_user_id": "u1",
                "message_id": "g1",
                "chat_room_id": "room-x",
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "hi"}}]
            },
            {
                "from_user_id": "u2",
                "message_id": "g2",
                "to_user_id": "other",
                "msg_type": 1,
                "item_list": [{"type": ITEM_TEXT, "text_item": {"text": "yo"}}]
            }
        ]);
        let (adapter, _) = build(vec![updates(messages)]);
        let (events, _) = adapter.poll_once(None).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].source.chat_type, "group");
        assert_eq!(events[0].source.chat_id, "room-x");
        assert_eq!(events[1].source.chat_type, "group");
        assert_eq!(events[1].source.chat_id, "other");
    }

    #[test]
    fn message_types_follow_media_mimes_and_command_text() {
        let mimes = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            message_type_from_media(&mimes(&["audio/mp4"]), ""),
            MessageType::Audio
        );
        assert_eq!(
            message_type_from_media(&mimes(&["image/jpeg"]), ""),
            MessageType::Photo
        );
        assert_eq!(
            message_type_from_media(&mimes(&["video/mp4"]), ""),
            MessageType::Video
        );
        assert_eq!(
            message_type_from_media(&mimes(&["application/pdf"]), "/cmd"),
            MessageType::Document
        );
        assert_eq!(
            message_type_from_media(&mimes(&[]), "/approve"),
            MessageType::Command
        );
        assert_eq!(
            message_type_from_media(&mimes(&[]), "hello"),
            MessageType::Text
        );
    }

    #[tokio::test]
    async fn audio_file_is_audio_while_native_voice_is_voice() {
        let messages = json!([
            {
                "from_user_id": "peer1",
                "message_id": "m-file",
                "item_list": [{
                    "type": ITEM_FILE,
                    "file_item": {
                        "file_name": "song.m4a",
                        "media": {"encrypt_query_param": "f1"}
                    }
                }]
            },
            {
                "from_user_id": "peer1",
                "message_id": "m-voice",
                "item_list": [{
                    "type": ITEM_VOICE,
                    "voice_item": {
                        "media": {"encrypt_query_param": "v1"},
                        "text": "tencent stt"
                    }
                }]
            },
            {
                "from_user_id": "peer1",
                "message_id": "m-transcript",
                "item_list": [{
                    "type": ITEM_VOICE,
                    "voice_item": {"media": {}, "text": "recognized speech"}
                }]
            }
        ]);
        let (adapter, mock) = build_with_bytes(
            vec![updates(messages)],
            vec![b"m4a-bytes".to_vec(), b"silk-bytes".to_vec()],
        );
        let (events, _) = adapter.poll_once(None).await.unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].message_type, MessageType::Audio);
        assert_eq!(events[0].media_types, vec!["audio/mp4"]);
        assert_eq!(events[0].media_filenames, vec!["song.m4a"]);
        assert_eq!(events[1].message_type, MessageType::Voice);
        assert_eq!(events[1].media_types, vec!["audio/silk"]);
        assert_eq!(events[1].text, "");
        assert_eq!(
            events[2].message_type,
            MessageType::Text,
            "transcript-only voice is plain text with no attempted download"
        );
        assert_eq!(
            events[2].text,
            "[Voice transcription provided by Weixin]\nrecognized speech"
        );
        assert!(events[2].media_urls.is_empty());
        assert_eq!(
            mock.requests().len(),
            3,
            "getupdates plus the two media downloads; transcript-only voice is skipped"
        );
        cleanup_event(&events[0]);
        cleanup_event(&events[1]);
    }

    #[test]
    fn aes_key_parsing_and_decryption_match_reference() {
        let key = [0x11u8; 16];
        assert_eq!(parse_aes_key(&base64_encode(&key)).unwrap(), key);
        let hex_b64 = base64_encode(hex_encode(&key).as_bytes());
        assert_eq!(parse_aes_key(&hex_b64).unwrap(), key);
        assert!(parse_aes_key("not-base64").is_err());

        let plaintext = b"hello weixin";
        let ciphertext = aes128_ecb_encrypt(plaintext, &key).unwrap();
        assert_eq!(aes128_ecb_decrypt(&ciphertext, &key).unwrap(), plaintext);

        let cipher = aes::Aes128::new_from_slice(&key).unwrap();
        let mut block = aes::cipher::generic_array::GenericArray::clone_from_slice(&[0x41u8; 16]);
        aes::cipher::BlockEncrypt::encrypt_block(&cipher, &mut block);
        assert_eq!(
            aes128_ecb_decrypt(&block, &key).unwrap(),
            vec![0x41u8; 16],
            "invalid PKCS#7 padding returns the raw decrypted blocks"
        );

        let payload = json!({"aeskey": hex_encode(&key)});
        let media = json!({"aes_key": base64_encode(&[0x33u8; 16])});
        assert_eq!(
            resolve_inbound_aes_key(&payload, "image_item", &media).unwrap(),
            Some(key)
        );
        assert_eq!(
            resolve_inbound_aes_key(&payload, "file_item", &json!({})).unwrap(),
            None
        );
    }

    // ----- account credentials and persistent context tokens -----

    fn qr_response(qrcode: &str, url: &str) -> HttpResponse {
        json_ok(json!({"qrcode": qrcode, "qrcode_img_content": url}))
    }

    fn poll_response(value: Value) -> HttpResponse {
        json_ok(value)
    }

    fn disk_adapter(
        store: WeixinAccountStore,
        base_url: &str,
        account: &str,
        token: &str,
        responses: Vec<HttpResponse>,
    ) -> (WeixinAdapter, Arc<MockTransport>) {
        let mock = MockTransport::new(responses);
        let adapter = WeixinAdapter::with_account_store(
            Arc::clone(&mock) as SharedTransport,
            base_url,
            account,
            token,
            store,
        );
        (adapter, mock)
    }

    #[test]
    fn account_and_context_token_paths_live_under_the_vikram_home() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let accounts = tmp.path().join("weixin").join("accounts");
        assert_eq!(store.accounts_dir(), accounts);
        assert_eq!(
            store.account_path("acct-1").unwrap(),
            accounts.join("acct-1.json")
        );
        assert_eq!(
            store.context_tokens_path("acct-1").unwrap(),
            accounts.join("acct-1.context-tokens.json")
        );
        assert!(store.account_path("../escape").is_err());
        assert!(store.context_tokens_path("").is_err());
        assert!(weixin_accounts_dir(tmp.path()) == accounts);
    }

    #[test]
    fn saved_account_credentials_round_trip_and_timestamp_format() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts = weixin_accounts_dir(tmp.path());
        let saved = save_weixin_account(
            tmp.path(),
            "bot-1",
            "secret-bot-token",
            "https://ilink.example.test",
            "user-1",
        )
        .unwrap();
        assert_eq!(saved.account_id, "bot-1");
        assert!(saved.saved_at.ends_with('Z'));
        assert_eq!(saved.saved_at.len(), 20, "{}", saved.saved_at);

        let path = accounts.join("bot-1.json");
        let raw = read_json_file(&path).unwrap();
        assert_eq!(raw["token"], "secret-bot-token");
        assert_eq!(raw["base_url"], "https://ilink.example.test");
        assert_eq!(raw["user_id"], "user-1");
        assert_eq!(raw["saved_at"], saved.saved_at);
        assert!(raw.get("account_id").is_none());

        let loaded = load_weixin_account(tmp.path(), "bot-1").unwrap();
        assert_eq!(loaded, saved);
        assert!(load_weixin_account(tmp.path(), "missing").is_none());

        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z"
        );
    }

    #[tokio::test]
    async fn tokenless_adapter_restores_saved_credentials_and_context_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        store
            .save_account_fields(
                "acct",
                "saved-token",
                "https://saved.example.test/",
                "wxid_user",
            )
            .unwrap();

        let (writer, _) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            "acct",
            "tok",
            Vec::new(),
        );
        writer.remember_context_token("peer1", "ctx-1");
        writer.remember_context_token("peer2", "ctx-2");
        let tokens_path = store.context_tokens_path("acct").unwrap();
        assert_eq!(
            read_json_file(&tokens_path).unwrap(),
            json!({"peer1": "ctx-1", "peer2": "ctx-2"})
        );

        let (mut restored, _) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            "acct",
            "",
            Vec::new(),
        );
        assert_eq!(restored.token, "saved-token");
        assert_eq!(restored.base_url, "https://saved.example.test");
        assert_eq!(restored.context_token("peer1").as_deref(), Some("ctx-1"));
        assert_eq!(restored.context_token("peer2").as_deref(), Some("ctx-2"));
        assert!(restored.connect(false).await);
        assert_eq!(restored.context_token("peer1").as_deref(), Some("ctx-1"));
    }

    #[test]
    fn context_token_restore_ignores_non_dict_and_invalid_payloads() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let path = store.context_tokens_path("acct").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for payload in ["[]", "null", "\"hello\"", "123", "{not json"] {
            fs::write(&path, payload).unwrap();
            assert!(
                store.load_context_tokens("acct").is_empty(),
                "payload {payload} must be ignored"
            );
        }
        fs::write(
            &path,
            json!({
                "good": "tok",
                "empty": "",
                "number": 7,
                "null": null,
                "": "no-peer",
            })
            .to_string(),
        )
        .unwrap();
        let loaded = store.load_context_tokens("acct");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("good").map(String::as_str), Some("tok"));

        let bom_path = store.context_tokens_path("bom").unwrap();
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(br#"{"peer":"token"}"#);
        fs::write(&bom_path, bytes).unwrap();
        assert_eq!(
            store
                .load_context_tokens("bom")
                .get("peer")
                .map(String::as_str),
            Some("token")
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_state_files_are_0600_and_tighten_legacy_modes() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        store
            .save_account_fields("acct", "tok", "https://example.test", "user")
            .unwrap();
        let account_path = store.account_path("acct").unwrap();
        assert_eq!(mode(&account_path), 0o600);
        fs::set_permissions(&account_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode(&account_path), 0o644);
        store
            .save_account_fields("acct", "tok-2", "https://example.test", "user")
            .unwrap();
        assert_eq!(mode(&account_path), 0o600);

        let (adapter, _) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            "acct",
            "tok",
            Vec::new(),
        );
        adapter.remember_context_token("peer1", "ctx-1");
        let tokens_path = store.context_tokens_path("acct").unwrap();
        assert_eq!(mode(&tokens_path), 0o600);
        assert_eq!(mode(store.accounts_dir().as_path()), 0o700);

        fs::set_permissions(&tokens_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode(&tokens_path), 0o644);
        adapter.remember_context_token("peer2", "ctx-2");
        assert_eq!(mode(&tokens_path), 0o600);
    }

    #[test]
    fn failed_atomic_replace_preserves_the_existing_file_and_cleans_up_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        store
            .save_account_fields("acct", "old-token", "https://old.example.test", "old-user")
            .unwrap();
        let account_path = store.account_path("acct").unwrap();
        let original = fs::read(&account_path).unwrap();

        let result = atomic_write_private_json_with(
            &account_path,
            &json!({"token": "new-token", "base_url": "https://new.example.test"}),
            |_from, _to| Err("disk full".to_string()),
        );
        let error = result.expect_err("a failed replace must propagate");
        assert!(error.contains("weixin could not replace"), "{error}");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(
            fs::read(&account_path).unwrap(),
            original,
            "the previous account file stays intact"
        );
        let leftovers: Vec<_> = fs::read_dir(store.accounts_dir())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp files cleaned: {leftovers:?}");
    }

    #[tokio::test]
    async fn discard_removes_matching_disk_token_only_and_preserves_fresher_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let initial = "ctx-token".to_string();
        let peer = "wxid_peer";
        let account = "acct";

        let (store_a_adapter, _) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            account,
            "tok",
            Vec::new(),
        );
        store_a_adapter.remember_context_token(peer, &initial);

        let (store_b_adapter, _) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            account,
            "tok",
            Vec::new(),
        );
        assert_eq!(
            store_b_adapter.context_token(peer).as_deref(),
            Some(initial.as_str())
        );

        // The live store refreshes the peer token and adds another peer.
        store_a_adapter.remember_context_token(peer, "fresh-token");
        store_a_adapter.remember_context_token("wxid_other", "other-token");

        assert!(!store_b_adapter.discard_context_token(peer, "not-the-token"));
        assert_eq!(
            store_a_adapter.context_token(peer).as_deref(),
            Some("fresh-token")
        );
        assert!(
            store_b_adapter.discard_context_token(peer, &initial),
            "the throwaway store drops its stale in-memory copy but leaves disk alone"
        );
        assert!(store_b_adapter.context_token(peer).is_none());

        let reloaded = store.load_context_tokens(account);
        assert_eq!(reloaded.get(peer).map(String::as_str), Some("fresh-token"));
        assert_eq!(
            reloaded.get("wxid_other").map(String::as_str),
            Some("other-token")
        );

        // When disk still matches, discard deletes only that peer.
        let (store_c_adapter, _) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            account,
            "tok",
            Vec::new(),
        );
        assert!(store_c_adapter.discard_context_token(peer, "fresh-token"));
        let reloaded = store.load_context_tokens(account);
        assert!(!reloaded.contains_key(peer));
        assert_eq!(
            reloaded.get("wxid_other").map(String::as_str),
            Some("other-token")
        );
    }

    #[tokio::test]
    async fn stale_session_send_persists_token_removal_for_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let (adapter, mock) = disk_adapter(
            store.clone(),
            WEIXIN_DEFAULT_BASE_URL,
            "acct",
            "tok",
            vec![
                json_ok(json!({"ret": -14, "errcode": 0, "errmsg": "session expired"})),
                ok(),
            ],
        );
        adapter.remember_context_token("peer1", "ctx-old");
        assert_eq!(store.load_context_tokens("acct").len(), 1);

        let result = adapter.send("peer1", "hi", None, None).await;
        assert!(result.success);
        assert_eq!(mock.requests().len(), 2);
        assert!(
            store.load_context_tokens("acct").is_empty(),
            "a refused token must not come back after restart"
        );
        let (restarted, _) =
            disk_adapter(store, WEIXIN_DEFAULT_BASE_URL, "acct", "tok", Vec::new());
        assert!(restarted.context_token("peer1").is_none());
    }

    // ----- QR login (adapter.py:813-889) -----

    #[tokio::test]
    async fn qr_fetch_uses_ilink_headers_and_scan_url_fallback() {
        let mock = MockTransport::new(vec![
            qr_response("qr-token", "https://liteapp.weixin.example/scan?q=1"),
            qr_response("qr-only", ""),
            status(500, "boom"),
            json_ok(json!({"qrcode_img_content": "missing-qrcode"})),
            status(200, "not-json"),
        ]);
        let transport = Arc::clone(&mock) as SharedTransport;

        let qr = weixin_fetch_qr(&transport, "https://qr.example.test/", "3")
            .await
            .unwrap();
        assert_eq!(qr.qrcode, "qr-token");
        assert_eq!(qr.scan_url(), "https://liteapp.weixin.example/scan?q=1");

        let bare = weixin_fetch_qr(&transport, "https://qr.example.test", "bot type")
            .await
            .unwrap();
        assert_eq!(bare.scan_url(), "qr-only");

        assert!(
            weixin_fetch_qr(&transport, "https://qr.example.test", "3")
                .await
                .is_err()
        );
        assert!(
            weixin_fetch_qr(&transport, "https://qr.example.test", "3")
                .await
                .is_err()
        );
        assert!(
            weixin_fetch_qr(&transport, "https://qr.example.test", "3")
                .await
                .is_err()
        );

        let requests = mock.requests();
        assert_eq!(
            requests[0].url,
            "https://qr.example.test/ilink/bot/get_bot_qrcode?bot_type=3"
        );
        assert_eq!(
            requests[1].url,
            "https://qr.example.test/ilink/bot/get_bot_qrcode?bot_type=bot%20type"
        );
        for request in &requests {
            assert_eq!(request.method, HttpMethod::Get);
            assert!(request.body.is_none());
            assert_eq!(
                request
                    .headers
                    .iter()
                    .find(|(name, _)| name == "iLink-App-Id")
                    .map(|(_, value)| value.as_str()),
                Some("bot")
            );
            assert_eq!(
                request
                    .headers
                    .iter()
                    .find(|(name, _)| name == "iLink-App-ClientVersion")
                    .map(|(_, value)| value.as_str()),
                Some("131584")
            );
            assert!(
                !request
                    .headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("Authorization")),
                "QR endpoints are unauthenticated"
            );
        }
    }

    #[tokio::test]
    async fn qr_poll_handles_wait_scaned_unknown_redirect_and_invalid_host() {
        let redirect_host = "redirect.example.test";
        let mock = MockTransport::new(vec![
            qr_response("qr-1", "https://liteapp.example/1"),
            poll_response(json!({})),
            poll_response(json!({"status": "scaned"})),
            poll_response(json!({"status": "mystery"})),
            poll_response(json!({
                "status": "scaned_but_redirect",
                "redirect_host": redirect_host
            })),
            poll_response(json!({"status": "wait"})),
            qr_response("qr-2", ""),
            poll_response(json!({
                "status": "scaned_but_redirect",
                "redirect_host": "evil.example/path"
            })),
        ]);
        let transport = Arc::clone(&mock) as SharedTransport;
        let mut session = WeixinQrLogin::begin(transport.clone(), "https://qr.example.test/", "3")
            .await
            .unwrap();

        assert_eq!(session.poll_once().await.unwrap(), WeixinQrStep::Wait);
        assert_eq!(session.poll_once().await.unwrap(), WeixinQrStep::Scaned);
        assert_eq!(
            session.poll_once().await.unwrap(),
            WeixinQrStep::Unknown("mystery".to_string())
        );
        assert_eq!(
            session.poll_once().await.unwrap(),
            WeixinQrStep::Redirected {
                base_url: format!("https://{redirect_host}")
            }
        );
        assert_eq!(session.base_url(), format!("https://{redirect_host}"));
        assert_eq!(session.poll_once().await.unwrap(), WeixinQrStep::Wait);

        let mut invalid = WeixinQrLogin::begin(transport, "https://qr.example.test", "3")
            .await
            .unwrap();
        let invalid_step = invalid.poll_once().await.unwrap();
        assert!(
            matches!(invalid_step, WeixinQrStep::Invalid(ref reason) if reason.contains("redirect host")),
            "{invalid_step:?}"
        );

        let requests = mock.requests();
        assert_eq!(
            requests[4].url,
            "https://qr.example.test/ilink/bot/get_qrcode_status?qrcode=qr-1"
        );
        assert_eq!(
            requests[5].url,
            format!("https://{redirect_host}/ilink/bot/get_qrcode_status?qrcode=qr-1"),
            "the next poll after redirect uses the new host"
        );
        assert_eq!(
            requests[7].url,
            "https://qr.example.test/ilink/bot/get_qrcode_status?qrcode=qr-2"
        );
        assert!(requests.iter().all(|request| {
            !request
                .headers
                .iter()
                .any(|(name, _)| name == "Authorization")
        }));
    }

    #[tokio::test]
    async fn qr_expired_refreshes_three_times_then_stops() {
        let mock = MockTransport::new(vec![
            qr_response("qr-1", ""),
            poll_response(json!({"status": "expired"})),
            qr_response("qr-2", ""),
            poll_response(json!({"status": "expired"})),
            qr_response("qr-3", ""),
            poll_response(json!({"status": "expired"})),
            qr_response("qr-4", ""),
            poll_response(json!({"status": "expired"})),
        ]);
        let mut session = WeixinQrLogin::begin(
            Arc::clone(&mock) as SharedTransport,
            "https://qr.example.test",
            "3",
        )
        .await
        .unwrap();
        assert_eq!(session.qr_code().qrcode, "qr-1");

        for (refresh, expected_qr) in [(1, "qr-2"), (2, "qr-3"), (3, "qr-4")] {
            let step = session.poll_once().await.unwrap();
            assert_eq!(
                step,
                WeixinQrStep::Refreshed {
                    qr: WeixinQrCode {
                        qrcode: expected_qr.to_string(),
                        qrcode_img_content: String::new(),
                    },
                    refreshes: refresh,
                }
            );
            assert_eq!(session.qr_code().qrcode, expected_qr);
            assert_eq!(session.refresh_count(), refresh);
        }
        assert_eq!(session.poll_once().await.unwrap(), WeixinQrStep::Expired);
        assert_eq!(session.refresh_count(), 4);
        assert_eq!(mock.requests().len(), 8, "no extra QR fetch after the cap");
        assert_eq!(
            mock.requests()[7].url,
            "https://qr.example.test/ilink/bot/get_qrcode_status?qrcode=qr-4"
        );
    }

    #[tokio::test]
    async fn qr_confirmed_requires_account_and_token_and_defaults_the_base_url() {
        let mock = MockTransport::new(vec![
            qr_response("qr-1", ""),
            poll_response(json!({
                "status": "confirmed",
                "ilink_bot_id": "bot-1",
                "bot_token": "token-1",
                "baseurl": "https://bot.example.test",
                "ilink_user_id": "user-1"
            })),
            qr_response("qr-2", ""),
            poll_response(json!({
                "status": "confirmed",
                "ilink_bot_id": "bot-2",
                "bot_token": "token-2"
            })),
            qr_response("qr-3", ""),
            poll_response(json!({
                "status": "confirmed",
                "ilink_bot_id": "bot-3",
                "baseurl": "https://ignored.example.test"
            })),
        ]);
        let transport = Arc::clone(&mock) as SharedTransport;

        let mut full = WeixinQrLogin::begin(transport.clone(), "https://qr.example.test", "3")
            .await
            .unwrap();
        assert_eq!(
            full.poll_once().await.unwrap(),
            WeixinQrStep::Confirmed(WeixinQrCredentials {
                account_id: "bot-1".to_string(),
                token: "token-1".to_string(),
                base_url: "https://bot.example.test".to_string(),
                user_id: "user-1".to_string(),
            })
        );

        let mut default_base =
            WeixinQrLogin::begin(transport.clone(), "https://qr.example.test", "3")
                .await
                .unwrap();
        assert_eq!(
            default_base.poll_once().await.unwrap(),
            WeixinQrStep::Confirmed(WeixinQrCredentials {
                account_id: "bot-2".to_string(),
                token: "token-2".to_string(),
                base_url: WEIXIN_DEFAULT_BASE_URL.to_string(),
                user_id: String::new(),
            })
        );

        let mut incomplete = WeixinQrLogin::begin(transport, "https://qr.example.test", "3")
            .await
            .unwrap();
        let step = incomplete.poll_once().await.unwrap();
        assert!(
            matches!(step, WeixinQrStep::Invalid(ref reason) if reason.contains("incomplete")),
            "{step:?}"
        );
    }

    #[tokio::test]
    async fn qr_login_drives_the_flow_saves_credentials_and_emits_events() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let mock = MockTransport::new(vec![
            qr_response("qr-token-1", "https://liteapp.example/qr"),
            poll_response(json!({"status": "wait"})),
            poll_response(json!({"status": "scaned"})),
            poll_response(json!({
                "status": "scaned_but_redirect",
                "redirect_host": "redirect.example.test"
            })),
            poll_response(json!({
                "status": "confirmed",
                "ilink_bot_id": "bot-9",
                "bot_token": "secret-token-9",
                "baseurl": "https://bot9.example.test/",
                "ilink_user_id": "wxid_owner"
            })),
        ]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let outcome = weixin_qr_login(
            Arc::clone(&mock) as SharedTransport,
            &store,
            "https://qr.example.test",
            "",
            Duration::from_secs(30),
            Duration::ZERO,
            move |event| sink.lock().unwrap().push(event),
        )
        .await
        .unwrap();

        let credentials = WeixinQrCredentials {
            account_id: "bot-9".to_string(),
            token: "secret-token-9".to_string(),
            base_url: "https://bot9.example.test/".to_string(),
            user_id: "wxid_owner".to_string(),
        };
        assert_eq!(
            outcome,
            WeixinQrLoginOutcome::Confirmed(credentials.clone())
        );
        assert_eq!(
            credentials.env_pairs(),
            vec![
                ("WEIXIN_ACCOUNT_ID", "bot-9".to_string()),
                ("WEIXIN_TOKEN", "secret-token-9".to_string()),
                ("WEIXIN_BASE_URL", "https://bot9.example.test/".to_string()),
            ]
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                WeixinQrEvent::Qr(WeixinQrCode {
                    qrcode: "qr-token-1".to_string(),
                    qrcode_img_content: "https://liteapp.example/qr".to_string(),
                }),
                WeixinQrEvent::Waiting,
                WeixinQrEvent::Scaned,
                WeixinQrEvent::Redirected {
                    base_url: "https://redirect.example.test".to_string(),
                },
            ]
        );

        let saved = store.load_account("bot-9").expect("credentials saved");
        assert_eq!(saved.token, "secret-token-9");
        assert_eq!(saved.base_url, "https://bot9.example.test/");
        assert_eq!(saved.user_id, "wxid_owner");
        assert!(saved.saved_at.ends_with('Z'));

        let requests = mock.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests[0].url, "https://qr.example.test/ilink/bot/get_bot_qrcode?bot_type=3",
            "empty bot_type defaults to the reference value 3"
        );
        assert_eq!(
            requests[3].url,
            "https://qr.example.test/ilink/bot/get_qrcode_status?qrcode=qr-token-1"
        );
        assert_eq!(
            requests[4].url,
            "https://redirect.example.test/ilink/bot/get_qrcode_status?qrcode=qr-token-1",
            "redirected status polling follows redirect_host"
        );
    }

    #[tokio::test]
    async fn qr_login_refresh_failure_stops_and_expiry_cap_returns_expired() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());

        let failing = MockTransport::new(vec![
            qr_response("qr-1", ""),
            poll_response(json!({"status": "expired"})),
            status(500, "refresh down"),
        ]);
        let result = weixin_qr_login(
            Arc::clone(&failing) as SharedTransport,
            &store,
            "https://qr.example.test",
            "3",
            Duration::from_secs(5),
            Duration::ZERO,
            |_| {},
        )
        .await;
        let error = result.expect_err("refresh failure ends the login");
        assert!(error.contains("HTTP 500"), "{error}");
        assert_eq!(failing.requests().len(), 3);

        let expired = MockTransport::new(vec![
            qr_response("qr-1", ""),
            poll_response(json!({"status": "expired"})),
            qr_response("qr-2", ""),
            poll_response(json!({"status": "expired"})),
            qr_response("qr-3", ""),
            poll_response(json!({"status": "expired"})),
            qr_response("qr-4", ""),
            poll_response(json!({"status": "expired"})),
        ]);
        let outcome = weixin_qr_login(
            Arc::clone(&expired) as SharedTransport,
            &store,
            "https://qr.example.test",
            "3",
            Duration::from_secs(5),
            Duration::ZERO,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(outcome, WeixinQrLoginOutcome::Expired);
        assert_eq!(expired.requests().len(), 8);
        assert!(store.load_account("bot-1").is_none());
    }

    #[tokio::test]
    async fn qr_login_times_out_when_status_never_confirms() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WeixinAccountStore::at_home(tmp.path());
        let mut responses = vec![qr_response("qr-1", "")];
        for _ in 0..50 {
            responses.push(poll_response(json!({"status": "wait"})));
        }
        let mock = MockTransport::new(responses);
        let started = Instant::now();
        let outcome = weixin_qr_login(
            Arc::clone(&mock) as SharedTransport,
            &store,
            "https://qr.example.test",
            "3",
            Duration::from_millis(25),
            Duration::from_millis(10),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(outcome, WeixinQrLoginOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(mock.requests().len() <= 6);
    }

    // ----- native .silk voice item shape -----

    #[tokio::test]
    async fn silk_document_uploads_as_native_voice_item_with_reference_metadata() {
        let (adapter, mock) = build(happy_responses());
        let silk = b"\x02#!SILK_V3\x01\x00".to_vec();
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(silk))
            .with_filename("voice.silk");
        let result = adapter.send_media("peer1", &media, None).await;
        assert!(result.success, "{:?}", result.error);

        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        let upload = body_of(&requests[0]);
        assert_eq!(upload["media_type"], MEDIA_TYPE_VOICE);
        let item = &body_of(&requests[2])["msg"]["item_list"][0];
        assert_eq!(item["type"], ITEM_VOICE);
        assert!(item.get("file_item").is_none());
        let voice = &item["voice_item"];
        assert_eq!(voice["media"]["encrypt_query_param"], "enc-token-1");
        assert_eq!(voice["media"]["encrypt_type"], 1);
        assert!(
            voice["media"]["aes_key"]
                .as_str()
                .is_some_and(|key| !key.is_empty())
        );
        assert_eq!(voice["encode_type"], 6);
        assert_eq!(voice["sample_rate"], 24000);
        assert_eq!(voice["bits_per_sample"], 16);
        assert_eq!(voice["playtime"], 0);
    }

    #[tokio::test]
    async fn audio_with_silk_extension_stays_a_file_attachment() {
        let (adapter, mock) = build(happy_responses());
        let media = OutboundMedia::new(
            MediaKind::Audio,
            MediaSource::Bytes(b"\x02#!SILK_V3\x01\x00".to_vec()),
        )
        .with_filename("voice.silk");
        let result = adapter.send_media("peer1", &media, None).await;
        assert!(result.success, "{:?}", result.error);

        let requests = mock.requests();
        assert_eq!(body_of(&requests[0])["media_type"], MEDIA_TYPE_FILE);
        let item = &body_of(&requests[2])["msg"]["item_list"][0];
        assert_eq!(item["type"], ITEM_FILE);
        assert_eq!(item["file_item"]["file_name"], "voice.silk");
        assert!(item.get("voice_item").is_none());
    }
}
