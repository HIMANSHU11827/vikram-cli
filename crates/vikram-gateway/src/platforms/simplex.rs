//! SimpleX Chat adapter — the `simplex-chat` daemon WebSocket API.
//!
//! The daemon accepts JSON commands (`{"corrId": "…", "cmd": "…"}`) over a WebSocket and pushes
//! events back on the same socket. Text is sent with `/_send <target> json <items>`; inbound
//! `newChatItem` events are normalized into gateway events.
//!
//! Transport is injected as a [`LineSocket`](crate::socket::LineSocket); [`WsSocket`] is the real
//! implementation for `ws://127.0.0.1:5225`. Outbound attachments ride the same `/_send` command
//! (see [`PlatformAdapter::send_media`]). Inbound XFTP transfers follow the reference: the daemon
//! performs the XFTP download/decryption, and this adapter requests authorized files with
//! `/freceive <fileId>`, parks incomplete transfers until `rcvFileComplete`, dedupes delivered
//! transfers per conversation, and caches completed attachments into `vikram-simplex-` temp files
//! under [`SIMPLEX_MAX_INBOUND_ATTACHMENT_BYTES`]. Still not ported: contact requests/auto-accept,
//! image transcoding/thumbnails, and the runner's pairing-aware authorization callback (local
//! `/freceive` gating uses the SimpleX/Gateway allowlist env vars and the group allowlist).

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::access::{allows, coerce_allow_set, is_truthy};
use crate::event::{MessageEvent, MessageType, Platform, SessionSource};
use crate::helpers::{codepoint_len, truncate_message, url_path_basename};
use crate::media_fetch::{MediaFetchLimits, fetch_media_bytes, sniff_image};
use crate::platform::{
    ChatInfo, MediaKind, MediaSource, OutboundMedia, PlatformAdapter, SendResult,
};
use crate::socket::SharedLineSocket;
use crate::transport::SharedTransport;

pub const SIMPLEX_MAX_MESSAGE_LENGTH: usize = 8000;

/// `duration` sent on an inline voice note when the caller did not measure one.
///
/// The reference's `send_voice` takes `duration: int = 0` and always serialises it
/// (`adapter.py:591-598`), so an unknown length travels as `0` rather than as a missing field.
pub const SIMPLEX_VOICE_DURATION_UNKNOWN: u32 = 0;

/// Longest filename component this adapter will stage.
///
/// The daemon takes the attachment's display name from the `filePath` basename (that is the only
/// name carrier `/_send … json` has, `adapter.py:108-112`), so it must stay one path component and
/// must stay short enough that the staged path cannot run past a platform path limit.
const MAX_STAGED_NAME_CHARS: usize = 96;

/// How many times a temp-file name collision is retried before the send is reported as failed.
const TEMP_FILE_ATTEMPTS: u8 = 3;

/// Prefix on every staged media path, so a leaked file is traceable to this adapter.
const STAGED_PREFIX: &str = "vikram-simplex";

/// Default cap on an inbound daemon-provided attachment cached into a temp file.
pub const SIMPLEX_MAX_INBOUND_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// Shared URL-media fetch cap for outbound attachments, matching Hermes' default
/// `gateway.max_inbound_media_bytes` (128 MiB) used by `cache_image_from_url`.
pub const SIMPLEX_REMOTE_MEDIA_MAX_BYTES: usize = 128 * 1024 * 1024;

static CORR_SEQ: AtomicU64 = AtomicU64::new(0);

const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const STAGED_GRACE_HOLD: Duration = Duration::from_secs(60);
const DEFAULT_FILE_WAIT_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_PENDING_FILES: usize = 200;
const MAX_REQUESTED_FILES: usize = 200;
const MAX_DELIVERED_FILES: usize = 500;
const MAX_TIMED_OUT_FILES: usize = 500;

/// One entry returned by [`SimplexAdapter::list_channels`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimplexChannel {
    pub id: String,
    pub name: String,
    pub channel_type: String,
}

struct GraceFile {
    path: PathBuf,
    expires_at: Instant,
}

enum CommandFailure {
    Write(String),
    Closed(String),
    Timeout,
}

struct PendingTransfer {
    key: String,
    item: Value,
    parked_at: Instant,
}

enum InboundCache {
    Cached(String),
    Fallback(String),
    Rejected(String),
}

pub struct SimplexAdapter {
    socket: SharedLineSocket,
    transport: Option<SharedTransport>,
    connected: bool,
    group_allowed: HashSet<String>,
    allowed_users: HashSet<String>,
    allow_all_users: bool,
    files_folder: Option<String>,
    pending_events: Mutex<VecDeque<MessageEvent>>,
    stashed_lines: Mutex<VecDeque<String>>,
    grace_files: Mutex<Vec<GraceFile>>,
    pending_files: Mutex<VecDeque<PendingTransfer>>,
    requested_files: Mutex<VecDeque<String>>,
    delivered_files: Mutex<VecDeque<String>>,
    timed_out_files: Mutex<VecDeque<String>>,
    file_wait_timeout: Duration,
    max_inbound_bytes: u64,
    response_timeout: Duration,
}

impl SimplexAdapter {
    pub fn new(socket: SharedLineSocket) -> Self {
        let group_allowed =
            parse_group_allowlist(std::env::var("SIMPLEX_GROUP_ALLOWED").ok().as_deref());
        let allowed_users = env_allowed_users();
        let allow_all_users = env_allow_all_users();
        let files_folder = std::env::var("SIMPLEX_FILES_FOLDER")
            .ok()
            .map(|folder| folder.trim().to_string())
            .filter(|folder| !folder.is_empty());
        Self {
            socket: Arc::clone(&socket),
            transport: None,
            connected: false,
            group_allowed,
            allowed_users,
            allow_all_users,
            files_folder,
            pending_events: Mutex::new(VecDeque::new()),
            stashed_lines: Mutex::new(VecDeque::new()),
            grace_files: Mutex::new(Vec::new()),
            pending_files: Mutex::new(VecDeque::new()),
            requested_files: Mutex::new(VecDeque::new()),
            delivered_files: Mutex::new(VecDeque::new()),
            timed_out_files: Mutex::new(VecDeque::new()),
            file_wait_timeout: DEFAULT_FILE_WAIT_TIMEOUT,
            max_inbound_bytes: SIMPLEX_MAX_INBOUND_ATTACHMENT_BYTES,
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
        }
    }

    /// Override the group allowlist (`SIMPLEX_GROUP_ALLOWED` values: group ids or `*`). An empty
    /// list rejects every group, matching Hermes' safer default.
    pub fn with_group_allowed<I, S>(mut self, allowed: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.group_allowed = allowed
            .into_iter()
            .map(|entry| entry.as_ref().trim().to_string())
            .filter(|entry| !entry.is_empty())
            .collect();
        self
    }

    pub fn with_group_allowlist_raw(mut self, raw: impl AsRef<str>) -> Self {
        self.group_allowed = parse_group_allowlist(Some(raw.as_ref()));
        self
    }

    /// Override how long command replies (connect, media acknowledgement, channel listing) wait.
    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// Override the contact/member allowlist used to gate inbound `/freceive` requests.
    pub fn with_allowed_users<I, S>(mut self, allowed: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.allowed_users =
            normalize_allowed_users(allowed.into_iter().map(|entry| entry.as_ref().to_string()));
        self
    }

    /// Override the allow-all switch for inbound `/freceive` requests.
    pub fn with_allow_all_users(mut self, allow: bool) -> Self {
        self.allow_all_users = allow;
        self
    }

    /// Override the daemon's `--files-folder` base for relative received-file paths.
    pub fn with_files_folder(mut self, folder: impl Into<String>) -> Self {
        let folder = folder.into();
        let folder = folder.trim();
        self.files_folder = if folder.is_empty() {
            None
        } else {
            Some(folder.to_string())
        };
        self
    }

    /// Override how long an incomplete inbound transfer waits for `rcvFileComplete`.
    pub fn with_file_wait_timeout(mut self, timeout: Duration) -> Self {
        self.file_wait_timeout = timeout;
        self
    }

    /// Override the inbound attachment cache size cap.
    pub fn with_max_inbound_bytes(mut self, max: u64) -> Self {
        self.max_inbound_bytes = max;
        self
    }

    /// Attach the shared HTTP transport used for URL-backed outbound media.
    pub fn with_transport(mut self, transport: SharedTransport) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Attach or replace the URL-media HTTP transport after construction.
    pub fn set_transport(&mut self, transport: SharedTransport) {
        self.transport = Some(transport);
    }

    fn corr_id() -> String {
        format!(
            "vikram-{}-{}",
            std::process::id(),
            CORR_SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// The daemon's target syntax: `@contactId` for a contact, `#groupId` for a group.
    fn target(chat_id: &str) -> String {
        match chat_id.strip_prefix("group:") {
            Some(id) => format!("#{id}"),
            None => format!("@{chat_id}"),
        }
    }

    async fn send_json(&self, value: &Value) -> Result<(), String> {
        let line = serde_json::to_string(value).map_err(|err| err.to_string())?;
        self.socket
            .send_line(&line)
            .await
            .map_err(|err| err.to_string())
    }

    /// Send one command and wait for the daemon response with the matching `corrId`.
    ///
    /// Any event line that arrives while waiting is stashed and handed to `next_event` later.
    async fn send_command(
        &self,
        command: &str,
        timeout: Duration,
    ) -> Result<Value, CommandFailure> {
        let corr_id = Self::corr_id();
        let payload = json!({ "corrId": corr_id, "cmd": command });
        let line = serde_json::to_string(&payload)
            .map_err(|err| CommandFailure::Write(err.to_string()))?;
        self.socket
            .send_line(&line)
            .await
            .map_err(|err| CommandFailure::Write(err.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CommandFailure::Timeout);
            }
            let next = match tokio::time::timeout(remaining, self.socket.next_line()).await {
                Err(_) => return Err(CommandFailure::Timeout),
                Ok(Err(err)) => return Err(CommandFailure::Closed(err.to_string())),
                Ok(Ok(None)) => {
                    return Err(CommandFailure::Closed("simplex socket closed".to_string()));
                }
                Ok(Ok(Some(line))) => line,
            };
            let Ok(value) = serde_json::from_str::<Value>(&next) else {
                lock(&self.stashed_lines).push_back(next);
                continue;
            };
            if value.get("corrId").and_then(Value::as_str) == Some(corr_id.as_str()) {
                return Ok(value.get("resp").cloned().unwrap_or(value));
            }
            lock(&self.stashed_lines).push_back(next);
        }
    }

    async fn send_fire_and_forget(&self, command: &str) -> bool {
        let payload = json!({ "corrId": Self::corr_id(), "cmd": command });
        self.send_json(&payload).await.is_ok()
    }

    fn sender_allowed(&self, sender_id: &str) -> bool {
        let id = sender_id.trim();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        self.allow_all_users || allows(&self.allowed_users, id)
    }

    fn may_receive_file(&self, chat_item: &Value) -> bool {
        let Some(chat_info) = chat_item.get("chatInfo") else {
            return false;
        };
        match chat_info.get("type").and_then(Value::as_str) {
            Some("direct") => chat_info
                .get("contact")
                .and_then(|contact| contact.get("contactId"))
                .and_then(id_string)
                .is_some_and(|contact_id| self.sender_allowed(&contact_id)),
            Some("group") => {
                let Some(group_id) = chat_info
                    .get("groupInfo")
                    .and_then(|group| group.get("groupId"))
                    .and_then(id_string)
                else {
                    return false;
                };
                if !self.group_is_allowed(&group_id) {
                    return false;
                }
                chat_item
                    .pointer("/chatItem/chatDir/groupMember/memberId")
                    .and_then(id_string)
                    .is_some_and(|member_id| self.sender_allowed(&member_id))
            }
            _ => false,
        }
    }

    async fn request_file(&self, chat_item: &Value, file_id: &str) {
        let key = file_key_for_item(chat_item, file_id);
        if lock(&self.requested_files)
            .iter()
            .any(|entry| entry == &key)
        {
            return;
        }
        if !self
            .send_fire_and_forget(&format!("/freceive {file_id}"))
            .await
        {
            return;
        }
        let mut requested = lock(&self.requested_files);
        if !requested.iter().any(|entry| entry == &key) {
            requested.push_back(key);
            while requested.len() > MAX_REQUESTED_FILES {
                requested.pop_front();
            }
        }
    }

    fn park_pending_file(&self, key: &str, chat_item: &Value) {
        let mut pending = lock(&self.pending_files);
        if let Some(position) = pending.iter().position(|entry| entry.key == key) {
            pending.remove(position);
        }
        while pending.len() >= MAX_PENDING_FILES {
            pending.pop_front();
        }
        pending.push_back(PendingTransfer {
            key: key.to_string(),
            item: chat_item.clone(),
            parked_at: Instant::now(),
        });
    }

    fn pop_pending_transfer(
        &self,
        event_item: Option<&Value>,
        file_id: &str,
    ) -> (Option<String>, Option<Value>) {
        let mut pending = lock(&self.pending_files);
        let candidate = event_item
            .and_then(|item| item.get("chatInfo"))
            .filter(|info| info.is_object())
            .map(|info| file_key(info, file_id))
            .filter(|key| !key.starts_with(':'));
        let position = match candidate {
            Some(candidate) => pending.iter().position(|entry| entry.key == candidate),
            None => {
                let suffix = format!(":{file_id}");
                pending
                    .iter()
                    .position(|entry| entry.key.ends_with(&suffix))
            }
        };
        match position {
            Some(position) => match pending.remove(position) {
                Some(entry) => (Some(entry.key), Some(entry.item)),
                None => (None, None),
            },
            None => (None, None),
        }
    }

    fn is_file_delivered(&self, key: &str) -> bool {
        lock(&self.delivered_files).iter().any(|entry| entry == key)
    }

    fn mark_file_delivered(&self, key: &str) {
        let mut delivered = lock(&self.delivered_files);
        if delivered.iter().any(|entry| entry == key) {
            return;
        }
        delivered.push_back(key.to_string());
        while delivered.len() > MAX_DELIVERED_FILES {
            delivered.pop_front();
        }
    }

    fn mark_timed_out(&self, key: &str) {
        let mut timed_out = lock(&self.timed_out_files);
        if timed_out.iter().any(|entry| entry == key) {
            return;
        }
        timed_out.push_back(key.to_string());
        while timed_out.len() > MAX_TIMED_OUT_FILES {
            timed_out.pop_front();
        }
    }

    fn take_timed_out(&self, key: &str) -> bool {
        let mut timed_out = lock(&self.timed_out_files);
        match timed_out.iter().position(|entry| entry == key) {
            Some(position) => {
                timed_out.remove(position);
                true
            }
            None => false,
        }
    }

    fn expire_stalled_files(&self) {
        let timeout = self.file_wait_timeout;
        let now = Instant::now();
        let expired: Vec<(String, Value)> = {
            let mut pending = lock(&self.pending_files);
            let mut keep = VecDeque::new();
            let mut expired = Vec::new();
            while let Some(entry) = pending.pop_front() {
                if now.duration_since(entry.parked_at) >= timeout {
                    expired.push((entry.key, entry.item));
                } else {
                    keep.push_back(entry);
                }
            }
            *pending = keep;
            expired
        };
        for (key, item) in expired {
            let text = item
                .pointer("/chatItem/content/msgContent/text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if text.is_empty() {
                continue;
            }
            self.mark_timed_out(&key);
            let Some(basics) = parse_item_basics(&item, &self.group_allowed) else {
                continue;
            };
            if let Some(event) = self.build_event(
                &basics,
                &item,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
            ) {
                lock(&self.pending_events).push_back(event);
            }
        }
    }

    async fn process_line(&self, line: &str) {
        let Ok(root) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let body = root.get("resp").unwrap_or(&root);
        match body.get("type").and_then(Value::as_str) {
            Some("newChatItem") => {
                if let Some(item) = body.get("chatItem").filter(|item| item.is_object()) {
                    self.handle_chat_item(item, &root, false, false, false)
                        .await;
                }
            }
            Some("newChatItems") => match body.get("chatItems") {
                Some(Value::Array(items)) => {
                    for item in items {
                        if item.is_object() {
                            self.handle_chat_item(item, &root, false, false, false)
                                .await;
                        }
                    }
                }
                Some(item @ Value::Object(_)) => {
                    self.handle_chat_item(item, &root, false, false, false)
                        .await;
                }
                _ => {}
            },
            Some("rcvFileDescrReady") => self.handle_file_descr_ready(body).await,
            Some("rcvFileComplete") => self.handle_file_complete(body, &root).await,
            _ => {}
        }
    }

    async fn handle_file_descr_ready(&self, body: &Value) {
        let Some(file_id) = body
            .get("rcvFileTransfer")
            .and_then(|transfer| transfer.get("fileId"))
            .and_then(id_string)
        else {
            return;
        };
        let Some(chat_item) = body.get("chatItem").filter(|item| item.is_object()) else {
            return;
        };
        if !self.may_receive_file(chat_item) {
            return;
        }
        self.request_file(chat_item, &file_id).await;
    }

    async fn handle_file_complete(&self, body: &Value, root: &Value) {
        let (Some(file_id), Some(file_path), file_name) = file_transfer_details(body) else {
            return;
        };
        let event_item = body
            .get("chatItem")
            .filter(|item| item.is_object())
            .cloned();
        let (key, pending) = self.pop_pending_transfer(event_item.as_ref(), &file_id);
        let mut item = match pending {
            Some(item) => item,
            None => match event_item {
                Some(item) if item.get("chatItem").is_some_and(Value::is_object) => item,
                _ => return,
            },
        };
        let key = key.unwrap_or_else(|| file_key_for_item(&item, &file_id));
        if self.is_file_delivered(&key) {
            return;
        }
        let Some(data) = item.get_mut("chatItem").and_then(Value::as_object_mut) else {
            return;
        };
        if !data.get("file").is_some_and(Value::is_object) {
            data.insert("file".to_string(), json!({}));
        }
        let Some(file) = data.get_mut("file").and_then(Value::as_object_mut) else {
            return;
        };
        if file.get("fileId").is_none_or(Value::is_null) {
            let id = serde_json::from_str::<i64>(&file_id)
                .map(Value::from)
                .unwrap_or_else(|_| Value::String(file_id.clone()));
            file.insert("fileId".to_string(), id);
        }
        if !file_name.is_empty()
            && file
                .get("fileName")
                .and_then(Value::as_str)
                .is_none_or(|name| name.trim().is_empty())
        {
            file.insert("fileName".to_string(), Value::String(file_name));
        }
        file.insert("fileSource".to_string(), json!({ "filePath": file_path }));
        let attachment_only = self.take_timed_out(&key);
        self.handle_chat_item(&item, root, true, false, attachment_only)
            .await;
    }

    async fn handle_chat_item(
        &self,
        item: &Value,
        root: &Value,
        from_completion: bool,
        deliver_without_file: bool,
        attachment_only: bool,
    ) {
        let Some(mut basics) = parse_item_basics(item, &self.group_allowed) else {
            return;
        };
        let mut media_urls = Vec::new();
        let mut media_types = Vec::new();
        let mut media_filenames = Vec::new();
        let mut metadata = BTreeMap::new();
        let file_info = item
            .get("chatItem")
            .and_then(|data| data.get("file"))
            .filter(|file| file.is_object());
        if !deliver_without_file && let Some(file) = file_info {
            let file_id = file
                .get("fileId")
                .filter(|value| !value.is_null())
                .and_then(id_string);
            let raw_path = file
                .get("fileSource")
                .and_then(|source| source.get("filePath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned);
            let file_name = file
                .get("fileName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            let key = file_id.as_deref().map(|id| file_key_for_item(item, id));
            if let Some(key) = key.as_deref()
                && self.is_file_delivered(key)
            {
                return;
            }
            if !from_completion && needs_deferral(file, raw_path.as_deref(), false) {
                if let (Some(file_id), Some(key)) = (file_id.as_deref(), key.as_deref())
                    && self.may_receive_file(item)
                {
                    self.park_pending_file(key, item);
                    self.request_file(item, file_id).await;
                    return;
                }
            } else if let Some(raw) = raw_path {
                if let Some(key) = key.as_deref() {
                    self.mark_file_delivered(key);
                }
                let resolved = self.resolve_daemon_path(&raw);
                let extension = Path::new(&resolved)
                    .extension()
                    .or_else(|| {
                        file_name
                            .as_deref()
                            .and_then(|name| Path::new(name).extension())
                    })
                    .and_then(|ext| ext.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let mime = mime_for_extension(&extension);
                let media_kind = if mime.starts_with("image/") {
                    MediaKind::Image
                } else if mime.starts_with("audio/") {
                    MediaKind::Audio
                } else if basics.msg_type == "video" {
                    MediaKind::Video
                } else {
                    MediaKind::Document
                };
                match self.cache_inbound_attachment(&resolved, file_name.as_deref(), media_kind) {
                    InboundCache::Cached(path) | InboundCache::Fallback(path) => {
                        media_urls.push(path);
                        media_types.push(mime);
                        media_filenames.push(file_name.unwrap_or_default());
                    }
                    InboundCache::Rejected(reason) => {
                        metadata.insert("simplex_media_error".to_string(), json!(reason));
                    }
                }
            }
        }
        if attachment_only {
            basics.text.clear();
        }
        if basics.text.trim().is_empty()
            && media_urls.is_empty()
            && !matches!(basics.msg_type.as_str(), "image" | "file" | "voice")
        {
            return;
        }
        if let Some(event) = self.build_event(
            &basics,
            root,
            media_urls,
            media_types,
            media_filenames,
            metadata,
        ) {
            lock(&self.pending_events).push_back(event);
        }
    }

    fn resolve_daemon_path(&self, path: &str) -> String {
        if is_daemon_absolute(path) {
            return path.to_string();
        }
        let folder = self.files_folder.clone().or_else(|| {
            std::env::var("SIMPLEX_FILES_FOLDER")
                .ok()
                .map(|folder| folder.trim().to_string())
                .filter(|folder| !folder.is_empty())
        });
        match folder {
            Some(folder) => {
                let folder = expand_home(folder);
                Path::new(&folder).join(path).to_string_lossy().into_owned()
            }
            None => path.to_string(),
        }
    }

    fn cache_inbound_attachment(
        &self,
        source: &str,
        file_name: Option<&str>,
        kind: MediaKind,
    ) -> InboundCache {
        let path = Path::new(source);
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return InboundCache::Fallback(source.to_string());
            }
            Err(err) => {
                return InboundCache::Rejected(format!("could not read inbound attachment: {err}"));
            }
        };
        if !metadata.is_file() {
            return InboundCache::Rejected("inbound attachment is not a regular file".to_string());
        }
        if metadata.len() > self.max_inbound_bytes {
            return InboundCache::Rejected(format!(
                "inbound attachment is {} bytes, over the {} byte cap",
                metadata.len(),
                self.max_inbound_bytes
            ));
        }
        let mut bytes = Vec::new();
        let read = std::fs::File::open(path).and_then(|file| {
            let mut limited = file.take(self.max_inbound_bytes.saturating_add(1));
            limited.read_to_end(&mut bytes).map(|_| ())
        });
        if let Err(err) = read {
            return if err.kind() == ErrorKind::NotFound {
                InboundCache::Fallback(source.to_string())
            } else {
                InboundCache::Rejected(format!("could not read inbound attachment: {err}"))
            };
        }
        if bytes.len() as u64 > self.max_inbound_bytes {
            return InboundCache::Rejected(format!(
                "inbound attachment exceeds the {} byte cap",
                self.max_inbound_bytes
            ));
        }
        let name = sanitize_media_name(
            file_name.or_else(|| path.file_name().and_then(|name| name.to_str())),
            kind,
        );
        match cache_temp_file(&name, &bytes) {
            Ok(path) => InboundCache::Cached(path.to_string_lossy().into_owned()),
            Err(err) => {
                InboundCache::Rejected(format!("could not cache inbound attachment: {err}"))
            }
        }
    }

    fn build_event(
        &self,
        basics: &ItemBasics,
        root: &Value,
        media_urls: Vec<String>,
        media_types: Vec<String>,
        media_filenames: Vec<String>,
        metadata: BTreeMap<String, Value>,
    ) -> Option<MessageEvent> {
        let message_type = if media_types.is_empty() {
            MessageType::Text
        } else {
            let mime = media_types.first().map(String::as_str).unwrap_or_default();
            if mime.starts_with("audio/") {
                MessageType::Voice
            } else if mime.starts_with("image/") {
                MessageType::Photo
            } else if basics.msg_type == "video" {
                MessageType::Video
            } else {
                MessageType::Document
            }
        };
        let platform = Platform::new("simplex").expect("valid platform");
        let mut source = SessionSource::new(platform, basics.context.chat_id.clone());
        source.chat_type = basics.context.kind.to_string();
        source.user_id = Some(basics.context.user_id.clone());
        source.user_name = Some(basics.context.user_name.clone());
        let mut event = MessageEvent::new(basics.text.clone(), source);
        event.message_type = message_type;
        event.user_id = Some(basics.context.user_id.clone());
        event.user_name = Some(basics.context.user_name.clone());
        event.media_urls = media_urls;
        event.media_types = media_types;
        event.media_filenames = media_filenames;
        event.metadata = metadata;
        event.raw_message = Some(root.clone());
        Some(event)
    }

    fn cleanup_grace_files(&self) {
        let now = Instant::now();
        let mut grace = lock(&self.grace_files);
        let mut retained = Vec::new();
        for file in grace.drain(..) {
            if file.expires_at > now {
                retained.push(file);
            } else {
                let _ = std::fs::remove_file(&file.path);
            }
        }
        *grace = retained;
    }

    fn hold_grace_file(&self, path: PathBuf) {
        lock(&self.grace_files).push(GraceFile {
            path,
            expires_at: Instant::now() + STAGED_GRACE_HOLD,
        });
    }

    /// Read the next inbound message. Commands/responses without a chat item are skipped.
    pub async fn next_event(&self) -> Result<Option<MessageEvent>, String> {
        loop {
            self.expire_stalled_files();
            let event = { lock(&self.pending_events).pop_front() };
            if let Some(event) = event {
                return Ok(Some(event));
            }
            let stashed = { lock(&self.stashed_lines).pop_front() };
            if let Some(line) = stashed {
                self.process_line(&line).await;
                continue;
            }
            let Some(line) = self
                .socket
                .next_line()
                .await
                .map_err(|err| err.to_string())?
            else {
                // End of stream means the socket died; surface it so the host re-dials.
                return Err("simplex socket closed".to_string());
            };
            self.process_line(&line).await;
        }
    }

    /// Enumerate contacts and groups from the daemon, matching Hermes' `list_channels`.
    ///
    /// Returns `None` when the daemon is unreachable or rejects `/contacts`; a failing `/groups`
    /// simply omits groups. Group entries are filtered by the configured allowlist.
    pub async fn list_channels(&self) -> Option<Vec<SimplexChannel>> {
        let contacts = match self.send_command("/contacts", self.response_timeout).await {
            Ok(value) if daemon_error(&value).is_none() => value,
            _ => return None,
        };
        let mut channels = Vec::new();
        if let Some(entries) = contacts.get("contacts").and_then(Value::as_array) {
            for contact in entries {
                let Some(contact_id) = contact.get("contactId").and_then(id_string) else {
                    continue;
                };
                let name = display_name(contact, "profile").unwrap_or_else(|| contact_id.clone());
                channels.push(SimplexChannel {
                    id: contact_id,
                    name,
                    channel_type: "dm".to_string(),
                });
            }
        }
        if let Ok(groups) = self.send_command("/groups", self.response_timeout).await
            && daemon_error(&groups).is_none()
            && let Some(entries) = groups.get("groups").and_then(Value::as_array)
        {
            for entry in entries {
                let group = match entry {
                    Value::Array(items) => items.first().unwrap_or(entry),
                    other => other,
                };
                let Some(group_id) = group.get("groupId").and_then(id_string) else {
                    continue;
                };
                if !self.group_is_allowed(&group_id) {
                    continue;
                }
                let name = display_name(group, "groupProfile").unwrap_or_else(|| group_id.clone());
                channels.push(SimplexChannel {
                    id: format!("group:{group_id}"),
                    name,
                    channel_type: "group".to_string(),
                });
            }
        }
        Some(channels)
    }

    fn group_is_allowed(&self, group_id: &str) -> bool {
        self.group_allowed.contains("*") || self.group_allowed.contains(group_id)
    }
}

impl Drop for SimplexAdapter {
    fn drop(&mut self) {
        let mut grace = lock(&self.grace_files);
        for file in grace.drain(..) {
            let _ = std::fs::remove_file(file.path);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn parse_group_allowlist(raw: Option<&str>) -> HashSet<String> {
    let Some(raw) = raw else {
        return HashSet::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return HashSet::new();
    }
    if let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(trimmed) {
        return entries
            .into_iter()
            .filter_map(|entry| entry.as_str().map(str::trim).map(str::to_owned))
            .filter(|entry| !entry.is_empty())
            .collect();
    }
    trimmed
        .split(',')
        .map(|entry| entry.trim().trim_matches('"').to_string())
        .filter(|entry| !entry.is_empty())
        .collect()
}

fn daemon_error(response: &Value) -> Option<String> {
    if !response.is_object() {
        return Some("empty or non-object daemon response".to_string());
    }
    let kind = response
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind.to_ascii_lowercase().contains("error") || response.get("chatError").is_some() {
        return Some(
            response
                .get("chatError")
                .map(Value::to_string)
                .or_else(|| response.get("message").map(Value::to_string))
                .unwrap_or_else(|| response.to_string()),
        );
    }
    None
}

fn id_string(value: &Value) -> Option<String> {
    value.as_i64().map(|id| id.to_string()).or_else(|| {
        value
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    })
}

struct ChatContext {
    chat_id: String,
    user_id: String,
    user_name: String,
    kind: &'static str,
}

struct ItemBasics {
    context: ChatContext,
    text: String,
    msg_type: String,
}

fn parse_item_basics(item: &Value, group_allowed: &HashSet<String>) -> Option<ItemBasics> {
    let chat_info = item.get("chatInfo")?;
    let data = item.get("chatItem")?;
    let direction = data
        .get("chatDir")
        .and_then(|dir| dir.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if direction == "directSnd" || direction == "groupSnd" {
        return None;
    }
    let content = data.get("content")?;
    if content.get("type").and_then(Value::as_str) != Some("rcvMsgContent") {
        return None;
    }
    let msg = content.get("msgContent")?;
    let msg_type = msg.get("type").and_then(Value::as_str)?;
    if !matches!(
        msg_type,
        "text" | "image" | "file" | "voice" | "link" | "video"
    ) {
        return None;
    }
    let text = msg
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let chat_type = chat_info
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let context = match chat_type {
        "direct" => {
            let contact = chat_info.get("contact")?;
            let id = contact.get("contactId").and_then(id_string)?;
            let name = display_name(contact, "profile").unwrap_or_else(|| id.clone());
            ChatContext {
                chat_id: id.clone(),
                user_id: id,
                user_name: name,
                kind: "dm",
            }
        }
        "group" => {
            let group = chat_info.get("groupInfo")?;
            let group_id = group.get("groupId").and_then(id_string)?;
            if !(group_allowed.contains("*") || group_allowed.contains(&group_id)) {
                return None;
            }
            let member = data.get("chatDir").and_then(|dir| dir.get("groupMember"));
            let member_id = member.and_then(|m| m.get("memberId")).and_then(id_string)?;
            let member_name = member
                .and_then(|m| display_name(m, "memberProfile"))
                .unwrap_or_else(|| member_id.clone());
            ChatContext {
                chat_id: format!("group:{group_id}"),
                user_id: member_id,
                user_name: member_name,
                kind: "group",
            }
        }
        _ => return None,
    };
    if context.user_id.trim().is_empty() {
        return None;
    }
    Some(ItemBasics {
        context,
        text,
        msg_type: msg_type.to_string(),
    })
}

fn file_key(chat_info: &Value, file_id: &str) -> String {
    let chat_ref = match chat_info.get("type").and_then(Value::as_str) {
        Some("group") => format!(
            "group:{}",
            chat_info
                .get("groupInfo")
                .and_then(|group| group.get("groupId"))
                .and_then(id_string)
                .unwrap_or_default()
        ),
        Some("direct") => format!(
            "direct:{}",
            chat_info
                .get("contact")
                .and_then(|contact| contact.get("contactId"))
                .and_then(id_string)
                .unwrap_or_default()
        ),
        _ => String::new(),
    };
    format!("{chat_ref}:{file_id}")
}

fn file_key_for_item(item: &Value, file_id: &str) -> String {
    file_key(item.get("chatInfo").unwrap_or(&Value::Null), file_id)
}

fn file_transfer_details(resp: &Value) -> (Option<String>, Option<String>, String) {
    let transfer = resp.get("rcvFileTransfer").and_then(Value::as_object);
    let inner = resp
        .pointer("/chatItem/chatItem")
        .and_then(Value::as_object);
    let item_file = inner
        .and_then(|inner| inner.get("file"))
        .and_then(Value::as_object);
    let file_id = item_file
        .and_then(|file| file.get("fileId"))
        .filter(|value| !value.is_null())
        .and_then(id_string)
        .or_else(|| {
            transfer
                .and_then(|transfer| transfer.get("fileId"))
                .filter(|value| !value.is_null())
                .and_then(id_string)
        });
    let file_path = [item_file, transfer]
        .into_iter()
        .flatten()
        .find_map(|block| {
            block
                .get("fileSource")
                .and_then(Value::as_object)
                .and_then(|source| source.get("filePath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
        });
    let file_name = [item_file, transfer]
        .into_iter()
        .flatten()
        .find_map(|block| {
            block
                .get("fileName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    (file_id, file_path, file_name)
}

fn needs_deferral(file_info: &Value, raw_path: Option<&str>, from_completion: bool) -> bool {
    if from_completion {
        return false;
    }
    let status = file_info
        .get("fileStatus")
        .and_then(Value::as_object)
        .and_then(|status| status.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if matches!(status, "rcvCancelled" | "rcvAborted") {
        return false;
    }
    let Some(path) = raw_path else {
        return true;
    };
    if matches!(status, "rcvInvitation" | "rcvAccepted" | "rcvProgress") {
        return true;
    }
    if status.is_empty() || status == "rcvComplete" || !is_daemon_absolute(path) {
        return false;
    }
    match std::fs::metadata(path) {
        Ok(metadata) => !metadata.is_file() || metadata.len() == 0,
        Err(_) => true,
    }
}

fn is_daemon_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\'))
}

fn expand_home(folder: String) -> String {
    if let Some(rest) = folder.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return Path::new(&home).join(rest).to_string_lossy().into_owned();
    }
    folder
}

fn normalize_allowed_users<I>(entries: I) -> HashSet<String>
where
    I: IntoIterator<Item = String>,
{
    entries
        .into_iter()
        .map(|entry| entry.trim().to_string())
        .filter(|entry| {
            entry == "*" || (!entry.is_empty() && entry.chars().all(|c| c.is_ascii_digit()))
        })
        .collect()
}

fn env_allowed_users() -> HashSet<String> {
    let mut entries = Vec::new();
    for key in ["SIMPLEX_ALLOWED_USERS", "GATEWAY_ALLOWED_USERS"] {
        if let Ok(raw) = std::env::var(key) {
            entries.extend(coerce_allow_set(Some(raw.as_str())));
        }
    }
    normalize_allowed_users(entries)
}

fn env_allow_all_users() -> bool {
    ["SIMPLEX_ALLOW_ALL_USERS", "GATEWAY_ALLOW_ALL_USERS"]
        .into_iter()
        .any(|key| std::env::var(key).ok().is_some_and(|raw| is_truthy(&raw)))
}

fn cache_temp_file(filename: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let mut last_error = None;
    for attempt in 0..TEMP_FILE_ATTEMPTS {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "{STAGED_PREFIX}-{}-{nanos}-{sequence}-{filename}",
            std::process::id()
        );
        let path = std::env::temp_dir().join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(bytes)?;
                return Ok(path);
            }
            Err(err)
                if err.kind() == ErrorKind::AlreadyExists && attempt + 1 < TEMP_FILE_ATTEMPTS =>
            {
                last_error = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_error
        .unwrap_or_else(|| std::io::Error::other("could not pick an unused temp media name")))
}

fn mime_for_extension(extension: &str) -> String {
    match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "m4a" | "aac" => "audio/mp4",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn display_name(object: &Value, profile_key: &str) -> Option<String> {
    if let Some(name) = object.get("localDisplayName").and_then(Value::as_str)
        && !name.is_empty()
    {
        return Some(name.to_string());
    }
    object
        .get(profile_key)
        .and_then(|profile| profile.get("displayName"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

// ----- outbound media helpers -----

/// The `msgContent.type` one outbound attachment travels as.
///
/// The mapping is the reference's: images are `image` (`adapter.py:572`), documents are `file` and
/// videos reuse that path — `send_video` simply delegates to `send_document` (`adapter.py:579-589`)
/// — and audio is an inline `voice` note (`adapter.py:596`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireKind {
    Image,
    File,
    Voice,
}

impl WireKind {
    /// The `msgContent.type` string the daemon expects.
    fn msg_type(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
            Self::Voice => "voice",
        }
    }
}

/// An image container SimpleX clients render inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InlineImage {
    Png,
    Jpeg,
}

impl InlineImage {
    /// The filename extension to stage the payload under.
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }
}

/// Recognise a PNG or JPEG payload by its magic bytes.
///
/// These are exactly the two containers `_prepare_image` leaves alone (`adapter.py:516`, whose
/// `needs_png` check is suffix-based); every other image format is one the reference would
/// transcode before sending.
fn inline_image(bytes: &[u8]) -> Option<InlineImage> {
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    const JPEG_MAGIC: [u8; 3] = [0xff, 0xd8, 0xff];
    if bytes.starts_with(&PNG_MAGIC) {
        Some(InlineImage::Png)
    } else if bytes.starts_with(&JPEG_MAGIC) {
        Some(InlineImage::Jpeg)
    } else {
        None
    }
}

/// The filename used when the caller supplied none (or one that sanitised away).
///
/// The extension is a container the kind's readers expect; the bytes, not the name, decide how the
/// message renders.
fn default_media_name(kind: MediaKind) -> String {
    let extension = match kind {
        MediaKind::Image => "png",
        MediaKind::Video => "mp4",
        MediaKind::Audio => "m4a",
        MediaKind::Document => "bin",
    };
    format!("attachment.{extension}")
}

/// Reduce a caller filename to one bare path component.
///
/// Everything outside ASCII alphanumerics, `.`, `-` and `_` becomes `_` (path separators, spaces,
/// control characters, non-ASCII), leading dots are dropped so the name can never be `..` or a
/// hidden file, an empty result falls back to [`default_media_name`], and the length is capped at
/// [`MAX_STAGED_NAME_CHARS`]. The result is therefore safe as the last component of a staged path
/// in [`std::env::temp_dir()`], whatever the caller sent.
fn sanitize_media_name(filename: Option<&str>, kind: MediaKind) -> String {
    let base = filename
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    let mut name: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    while name.starts_with('.') {
        name.remove(0);
    }
    if name.is_empty() {
        return default_media_name(kind);
    }
    if name.chars().count() > MAX_STAGED_NAME_CHARS {
        name = name.chars().take(MAX_STAGED_NAME_CHARS).collect();
    }
    name
}

/// `name` without its extension, so the sniffed image extension can replace it.
///
/// Only a short alphanumeric suffix counts as an extension; anything else stays part of the stem.
fn stem_of(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, extension))
            if !stem.is_empty()
                && !extension.is_empty()
                && extension.chars().count() <= 5
                && extension.chars().all(|ch| ch.is_ascii_alphanumeric()) =>
        {
            stem
        }
        _ => name,
    }
}

/// A staged attachment file that deletes itself when dropped.
///
/// The daemon reads `filePath` off the local filesystem when it consumes the `/_send` command, so
/// the bytes have to exist on disk for the duration of the call. `Drop` removes the file however
/// `send_media` returns — delivered, refused after staging, transport error, or a panic unwinding
/// through it.
struct StagedFile {
    path: PathBuf,
}

impl StagedFile {
    /// Stage `bytes` in [`std::env::temp_dir()`] under a unique name ending in `filename`.
    ///
    /// The name is `vikram-simplex-<pid>-<nanos>-<sequence>-<filename>`: one path component, so a
    /// hostile `filename` cannot escape the temp directory ([`sanitize_media_name`] already reduced
    /// it to a bare name, and this prefix is added on top). `create_new` never reuses an existing
    /// path, so a pre-planted file or symlink at the chosen name fails the call instead of being
    /// followed or overwritten; pid + clock + sequence make a collision in practice impossible, and
    /// a genuine one is retried before it is reported.
    fn create(filename: &str, bytes: &[u8]) -> std::io::Result<Self> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let mut last_error = None;
        for attempt in 0..TEMP_FILE_ATTEMPTS {
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                "{STAGED_PREFIX}-{}-{nanos}-{sequence}-{filename}",
                std::process::id()
            );
            let path = std::env::temp_dir().join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    // The guard owns the path before a byte is written: a short write still deletes
                    // the partial file when the error unwinds through it.
                    let guard = Self { path };
                    file.write_all(bytes)?;
                    return Ok(guard);
                }
                Err(err)
                    if err.kind() == ErrorKind::AlreadyExists
                        && attempt + 1 < TEMP_FILE_ATTEMPTS =>
                {
                    last_error = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_error
            .unwrap_or_else(|| std::io::Error::other("could not pick an unused temp media name")))
    }

    /// The staged path as the JSON string the command carries.
    ///
    /// Lossy on purpose: a non-UTF-8 `TMPDIR` must not turn a sendable attachment into a panic, and
    /// a command carrying a lossily-rendered path fails at the daemon (path not found), which is
    /// reported as a real failure rather than a success.
    fn wire_path(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// Hand the path to a grace holder so `Drop` does not unlink it while the daemon may still open it.
    fn disarm(mut self) -> PathBuf {
        let path = self.path.clone();
        self.path = PathBuf::new();
        path
    }
}

impl Drop for StagedFile {
    /// Best-effort removal. A leftover file in the OS temp directory is not worth turning a sent
    /// message into an error.
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[async_trait]
impl PlatformAdapter for SimplexAdapter {
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        let connected = match self.send_command("/user", self.response_timeout).await {
            Ok(response) if daemon_error(&response).is_none() => {
                response.get("type").and_then(Value::as_str) == Some("user")
                    || response.get("user").is_some_and(Value::is_object)
                    || response.get("userId").is_some()
            }
            _ => false,
        };
        self.connected = connected;
        connected
    }

    async fn disconnect(&mut self) {
        self.connected = false;
        lock(&self.pending_files).clear();
        lock(&self.requested_files).clear();
        lock(&self.timed_out_files).clear();
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        if chat_id.trim().is_empty() {
            return SendResult::failed("simplex needs a contact or group id", Some("bad_format"));
        }
        if content.trim().is_empty() {
            return SendResult::failed("empty message content", Some("bad_format"));
        }
        let chunks = truncate_message(content, SIMPLEX_MAX_MESSAGE_LENGTH, codepoint_len);
        for chunk in chunks {
            let items = json!([{ "msgContent": { "type": "text", "text": chunk } }]);
            let command = format!("/_send {} json {items}", Self::target(chat_id));
            let payload = json!({ "corrId": Self::corr_id(), "cmd": command });
            if let Err(err) = self.send_json(&payload).await {
                return SendResult::failed(
                    format!("simplex send failed: {err}"),
                    Some("transient"),
                )
                .retryable(None);
            }
        }
        SendResult::ok("")
    }

    fn splits_long_messages(&self) -> bool {
        true
    }

    fn max_message_length(&self) -> usize {
        SIMPLEX_MAX_MESSAGE_LENGTH
    }

    /// Attachments are implemented for bytes and guarded URL downloads; see [`send_media`].
    ///
    /// [`send_media`]: PlatformAdapter::send_media
    fn supports_media(&self) -> bool {
        true
    }

    /// Download an image URL through the guarded transport, then send it as a SimpleX image item.
    /// Hermes `send_image` rejects the URL on download/validation failure instead of falling back
    /// to text; [`send_media`] carries the typed failure.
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
        self.send_media(chat_id, &media, None).await
    }

    /// Send one attachment as a `/_send <target> json [item]` command.
    ///
    /// The item shapes are the reference's, field for field:
    /// - image — `{"filePath": <path>, "msgContent": {"type": "image", "image": <thumb>, "text": <caption>}}`
    ///   (`adapter.py:572`);
    /// - document — `{"filePath": <path>, "msgContent": {"type": "file", "text": <caption>}}`
    ///   (`adapter.py:588`), and video reuses it because `send_video` delegates to `send_document`
    ///   (`adapter.py:579-582`);
    /// - audio — `{"msgContent": {"type": "voice", "text": <caption>, "duration": 0},
    ///   "fileSource": {"filePath": <path>}}` (`adapter.py:596-597`); the path rides under
    ///   `fileSource` here, not at the item's top level, and `duration` is the reference's default
    ///   of `0` (`adapter.py:592`) because a byte slice carries no length measurement.
    ///
    /// The command itself is `_send_cmd` (`adapter.py:108-112`) — `/_send @<contactId> json <items>`
    /// or `/_send #<groupId> json <items>`, the item list serialised inline — i.e. exactly the
    /// channel [`send`](PlatformAdapter::send) already uses. The caption goes into
    /// `msgContent.text` as `caption or ""` (`adapter.py:572,588,596`), so the field is always
    /// present and an absent caption is `""`.
    ///
    /// `reply_to` is accepted and ignored, following the reference: its media senders take the
    /// argument (`send_voice`, `adapter.py:591-598`; `send_image_file`, `adapter.py:575-577`) but
    /// never place a quote or reply anchor in the item, so no field is invented here.
    ///
    /// **Thumbnail, and the format downgrade.** `_prepare_image` (`adapter.py:508-552`) does two
    /// jobs that both need an image codec: transcode non-PNG/JPEG inputs to PNG, and build a
    /// downscaled 128px JPEG `data:` URI for `msgContent.image`. This crate has no image
    /// dependency, so neither is possible. PNG and JPEG payloads (recognised by magic bytes) are
    /// still sent as `msgContent.type == "image"` with `"image": ""` — the exact value the
    /// reference itself emits when Pillow *and* ImageMagick are unavailable
    /// (`adapter.py:538-552` leave `thumb_uri = ""`; `adapter.py:572` still writes the key) — and no
    /// scaled thumbnail is fabricated, because a mislabelled full-size image would be a worse lie
    /// than the empty string the reference sends. Any other image payload (WebP, GIF, AVIF …) is
    /// **downgraded to `msgContent.type == "file"`**: those are precisely the containers
    /// `_prepare_image` exists to transcode (`adapter.py:510-516`: SimpleX clients cannot show WebP
    /// inline), so sending one as `image` would render an empty bubble instead of the picture.
    ///
    /// Bytes are staged in [`std::env::temp_dir()`] under a unique sanitised name before the
    /// command is built, because the daemon reads `filePath` off the local filesystem
    /// ([`StagedFile`] removes it on every return path; the reference never deletes its staged
    /// files at all, `adapter.py:554-598`). Because the unlink happens as the command write
    /// returns, a daemon that only opens the path long after accepting the frame is the one case
    /// where the staged copy can be gone; the reference instead keeps the file forever and waits
    /// for the daemon's reply.
    ///
    /// [`MediaSource::Url`] is downloaded through [`fetch_media_bytes`] under
    /// [`SIMPLEX_REMOTE_MEDIA_MAX_BYTES`] (SSRF/scheme/redirect/size guarded), and image payloads
    /// must pass the image magic-byte sniff, matching Hermes' `cache_image_from_url` in
    /// `send_image` (`adapter.py:796-814`). Failures are returned as typed failures (never a text
    /// fallback, like the reference); a missing transport refuses with a clear error. The URL
    /// basename supplies the staged filename when the caller did not provide one.
    ///
    /// There is no media size cap to apply: the reference checks the file only for existence
    /// (`adapter.py:564,586,594`), and its one length constant — [`SIMPLEX_MAX_MESSAGE_LENGTH`] =
    /// 8000 (`adapter.py:39`) — is a *text* chunking limit that media never passes through.
    ///
    /// Success means the command was accepted by the daemon socket, which is what
    /// [`send`](PlatformAdapter::send) already reports: this transport is fire-and-forget and routes
    /// no corrId replies back, so there is no acknowledgement to await (the reference's
    /// `_send_items`, `adapter.py:449-452`, does await one — see the module notes). A refused write
    /// is `transient` and retryable, and refuses the whole attachment rather than reporting a
    /// partial delivery.
    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        // The reference's media senders never place `reply_to` in the item (`adapter.py:554-598`).
        let _ = reply_to;
        self.cleanup_grace_files();
        if chat_id.trim().is_empty() {
            return SendResult::failed("simplex needs a contact or group id", Some("bad_format"));
        }
        let mut resolved_media;
        let media = match &media.source {
            MediaSource::Bytes(_) => media,
            MediaSource::Url(url) => {
                let Some(transport) = self.transport.as_ref() else {
                    return SendResult::failed(
                        "simplex cannot send URL media without an HTTP transport configured — \
                         attach one with `with_transport` or pass MediaSource::Bytes",
                        Some("bad_format"),
                    );
                };
                let limits = MediaFetchLimits {
                    max_bytes: SIMPLEX_REMOTE_MEDIA_MAX_BYTES,
                    ..MediaFetchLimits::default()
                };
                let bytes = match fetch_media_bytes(transport.as_ref(), url, &limits).await {
                    Ok(bytes) => bytes,
                    Err(reason) => {
                        let kind = if reason.contains("byte limit") {
                            "too_long"
                        } else if reason == "the attachment could not be downloaded" {
                            "transient"
                        } else {
                            "bad_format"
                        };
                        let failure = SendResult::failed(
                            format!("simplex media download failed: {reason}"),
                            Some(kind),
                        );
                        return if kind == "transient" {
                            failure.retryable(None)
                        } else {
                            failure
                        };
                    }
                };
                if media.kind == MediaKind::Image && sniff_image(&bytes).is_none() {
                    return SendResult::failed(
                        "simplex media download did not return a supported image",
                        Some("bad_format"),
                    );
                }
                resolved_media = media.clone();
                resolved_media.source = MediaSource::Bytes(bytes);
                if resolved_media.filename.is_none()
                    && let Some(name) = url_path_basename(url)
                {
                    resolved_media.filename = Some(name);
                }
                &resolved_media
            }
        };
        let bytes = match &media.source {
            MediaSource::Bytes(bytes) => bytes,
            MediaSource::Url(_) => unreachable!("URL media was resolved above"),
        };
        if bytes.is_empty() {
            return SendResult::failed("refusing to send empty media bytes", Some("bad_format"));
        }

        let fallback = sanitize_media_name(media.filename.as_deref(), media.kind);
        let (name, wire) = match media.kind {
            MediaKind::Image => match inline_image(bytes) {
                // A container clients render inline: stage it under its own extension
                // (`p.with_suffix(".png")`, `adapter.py:517`).
                Some(format) => (
                    format!("{}.{}", stem_of(&fallback), format.extension()),
                    WireKind::Image,
                ),
                // Anything else is one the reference would have transcoded — send the file.
                None => (fallback, WireKind::File),
            },
            MediaKind::Video | MediaKind::Document => (fallback, WireKind::File),
            MediaKind::Audio => (fallback, WireKind::Voice),
        };

        let staged = match StagedFile::create(&name, bytes) {
            Ok(staged) => staged,
            Err(err) => {
                return SendResult::failed(
                    format!("simplex could not stage the attachment: {err}"),
                    Some("unknown"),
                );
            }
        };
        let path = staged.wire_path();
        let caption = media.caption.clone().unwrap_or_default();
        let item = match wire {
            WireKind::Image => json!({
                "filePath": path,
                "msgContent": {"type": wire.msg_type(), "image": "", "text": caption},
            }),
            WireKind::File => json!({
                "filePath": path,
                "msgContent": {"type": wire.msg_type(), "text": caption},
            }),
            WireKind::Voice => json!({
                "msgContent": {
                    "type": wire.msg_type(),
                    "text": caption,
                    "duration": SIMPLEX_VOICE_DURATION_UNKNOWN,
                },
                "fileSource": {"filePath": path},
            }),
        };
        let command = format!("/_send {} json {}", Self::target(chat_id), json!([item]));
        // Keep the staged file alive while awaiting the daemon's corrId acknowledgement.
        match self.send_command(&command, self.response_timeout).await {
            Ok(response) => {
                if let Some(err) = daemon_error(&response) {
                    return SendResult::failed(
                        format!("simplex media send failed: {err}"),
                        Some("bad_format"),
                    );
                }
                SendResult::ok("")
            }
            Err(CommandFailure::Timeout) => {
                // The daemon may still open the path: keep it for a bounded grace period instead
                // of unlinking it immediately.
                let path = staged.disarm();
                self.hold_grace_file(path);
                SendResult::failed(
                    "simplex media send failed: daemon did not acknowledge before timeout",
                    Some("transient"),
                )
                .retryable(None)
            }
            Err(CommandFailure::Write(err)) => SendResult::failed(
                format!("simplex media send failed: {err}"),
                Some("transient"),
            )
            .retryable(None),
            Err(CommandFailure::Closed(err)) => SendResult::failed(
                format!("simplex media send failed: {err}"),
                Some("transient"),
            )
            .retryable(None),
        }
    }

    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: if chat_id.starts_with("group:") {
                "group".to_string()
            } else {
                "dm".to_string()
            },
        }
    }

    async fn send_typing(&self, _chat_id: &str, _metadata: Option<Value>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{LineSocket, SocketError};
    use crate::transport::{HttpRequest, HttpResponse, Transport, TransportError};
    use async_trait::async_trait;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    /// One staged path named by a command, read back the instant the command was written.
    ///
    /// `bytes` is `Some` only when the file existed at that moment, which is what proves the
    /// attachment was on disk while the daemon could still have read it.
    #[derive(Clone)]
    struct StagedProbe {
        path: String,
        bytes: Option<Vec<u8>>,
    }

    /// One command as the mock socket saw it.
    #[derive(Clone)]
    struct SentCommand {
        command: String,
        items: Vec<Value>,
        staged: Vec<StagedProbe>,
    }

    impl SentCommand {
        fn item(&self) -> &Value {
            self.items.first().unwrap_or(&Value::Null)
        }
        fn msg_content(&self) -> &Value {
            self.item().get("msgContent").unwrap_or(&Value::Null)
        }
        fn msg_type(&self) -> &str {
            self.msg_content()
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
        }
        fn staged_path(&self) -> &str {
            self.staged
                .first()
                .map(|probe| probe.path.as_str())
                .unwrap_or_default()
        }
    }

    /// Split a `/_send <target> json <items>` command back into its item list.
    fn observe(line: &str) -> SentCommand {
        let value: Value = serde_json::from_str(line).unwrap_or(Value::Null);
        let command = value
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let items = command
            .split_once(" json ")
            .and_then(|(_, tail)| serde_json::from_str::<Value>(tail).ok())
            .and_then(|parsed| parsed.as_array().cloned())
            .unwrap_or_default();
        let mut staged = Vec::new();
        for item in &items {
            let paths = [
                item.get("filePath"),
                item.get("fileSource")
                    .and_then(|source| source.get("filePath")),
            ];
            for path in paths.into_iter().flatten().filter_map(Value::as_str) {
                staged.push(StagedProbe {
                    path: path.to_string(),
                    bytes: std::fs::read(path).ok(),
                });
            }
        }
        SentCommand {
            command,
            items,
            staged,
        }
    }

    struct MockSocket {
        sent: Mutex<Vec<String>>,
        incoming: Mutex<std::collections::VecDeque<String>>,
        observed: Mutex<Vec<SentCommand>>,
        fail_sends: AtomicBool,
        auto_reply: AtomicBool,
        block_on_empty: AtomicBool,
        response_override: Mutex<Option<Value>>,
    }

    impl MockSocket {
        fn new(incoming: Vec<String>) -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                incoming: Mutex::new(incoming.into()),
                observed: Mutex::new(Vec::new()),
                fail_sends: AtomicBool::new(false),
                auto_reply: AtomicBool::new(true),
                block_on_empty: AtomicBool::new(false),
                response_override: Mutex::new(None),
            })
        }
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
        /// Every command the adapter tried to write, including the failed ones.
        fn observed(&self) -> Vec<SentCommand> {
            self.observed.lock().unwrap().clone()
        }
        /// The single command the adapter wrote; panics when the count is not one.
        fn only(&self) -> SentCommand {
            let observed = self.observed.lock().unwrap();
            assert_eq!(observed.len(), 1, "expected exactly one command");
            observed[0].clone()
        }
        fn set_auto_reply(&self, enabled: bool) {
            self.auto_reply.store(enabled, Ordering::Relaxed);
        }
        fn set_block_on_empty(&self, enabled: bool) {
            self.block_on_empty.store(enabled, Ordering::Relaxed);
        }
        fn set_response_override(&self, response: Option<Value>) {
            *self.response_override.lock().unwrap() = response;
        }
    }

    fn default_mock_response(command: &str) -> Value {
        if command == "/user" {
            json!({"type": "user", "userId": 1, "user": {"userId": 1}})
        } else if command.starts_with("/_send ") {
            json!({"type": "sent"})
        } else if command == "/contacts" {
            json!({"type": "contacts", "contacts": [
                {"contactId": 42, "localDisplayName": "Alice"},
                {"contactId": 43, "profile": {"displayName": "Bob"}}
            ]})
        } else if command == "/groups" {
            json!({"type": "groups", "groups": [
                [{"groupId": 7, "localDisplayName": "Team"}],
                {"groupId": 8, "groupProfile": {"displayName": "Other"}}
            ]})
        } else {
            json!({"type": "ok"})
        }
    }

    #[async_trait]
    impl LineSocket for MockSocket {
        async fn send_line(&self, line: &str) -> Result<(), SocketError> {
            // Observed before the failure branch: a refused write still has to be inspectable.
            self.observed.lock().unwrap().push(observe(line));
            if self.fail_sends.load(Ordering::Relaxed) {
                return Err(SocketError::Closed);
            }
            self.sent.lock().unwrap().push(line.to_string());
            if self.auto_reply.load(Ordering::Relaxed)
                && let Ok(value) = serde_json::from_str::<Value>(line)
                && let Some(corr_id) = value.get("corrId").and_then(Value::as_str)
            {
                let command = value.get("cmd").and_then(Value::as_str).unwrap_or_default();
                let response = self
                    .response_override
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| default_mock_response(command));
                self.incoming
                    .lock()
                    .unwrap()
                    .push_back(json!({"corrId": corr_id, "resp": response}).to_string());
            }
            Ok(())
        }
        async fn next_line(&self) -> Result<Option<String>, SocketError> {
            if let Some(line) = self.incoming.lock().unwrap().pop_front() {
                return Ok(Some(line));
            }
            if self.block_on_empty.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            Ok(None)
        }
    }

    fn build_with_group(
        incoming: Vec<String>,
        groups: &[&str],
    ) -> (SimplexAdapter, Arc<MockSocket>) {
        let socket = MockSocket::new(incoming);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_group_allowed(groups.iter().copied());
        (adapter, socket)
    }

    fn build(incoming: Vec<String>) -> (SimplexAdapter, Arc<MockSocket>) {
        let socket = MockSocket::new(incoming);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket);
        (adapter, socket)
    }

    /// An adapter whose socket refuses every write.
    fn build_failing() -> (SimplexAdapter, Arc<MockSocket>) {
        let (adapter, socket) = build(vec![]);
        socket.fail_sends.store(true, Ordering::Relaxed);
        (adapter, socket)
    }

    struct MockTransport {
        requests: Mutex<Vec<HttpRequest>>,
        bytes: Mutex<std::collections::VecDeque<Result<Vec<u8>, TransportError>>>,
        caps: Mutex<Vec<usize>>,
    }

    impl MockTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                bytes: Mutex::new(std::collections::VecDeque::new()),
                caps: Mutex::new(Vec::new()),
            })
        }
        fn queue(&self, result: Result<Vec<u8>, TransportError>) {
            self.bytes.lock().unwrap().push_back(result);
        }
        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
        fn caps(&self) -> Vec<usize> {
            self.caps.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn execute(&self, _request: HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Request("execute is not used".to_string()))
        }

        async fn execute_bytes(
            &self,
            request: HttpRequest,
            max_bytes: usize,
        ) -> Result<Vec<u8>, TransportError> {
            self.requests.lock().unwrap().push(request);
            self.caps.lock().unwrap().push(max_bytes);
            self.bytes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(TransportError::Request("no scripted bytes".to_string())))
        }
    }

    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\npayload";
    const JPEG_BYTES: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, b'j', b'f', b'i', b'f'];
    const WEBP_BYTES: &[u8] = b"RIFF\x24\x00\x00\x00WEBPVP8 ";

    fn media(
        kind: MediaKind,
        bytes: &[u8],
        filename: Option<&str>,
        caption: Option<&str>,
    ) -> OutboundMedia {
        let mut media = OutboundMedia::new(kind, MediaSource::Bytes(bytes.to_vec()));
        media.filename = filename.map(str::to_owned);
        media.caption = caption.map(str::to_owned);
        media
    }

    fn assert_removed(path: &str) {
        assert!(
            !std::path::Path::new(path).exists(),
            "staged file {path} should have been cleaned up"
        );
    }

    #[tokio::test]
    async fn connect_probes_the_daemon() {
        let (mut adapter, socket) = build(vec![]);
        assert!(adapter.connect(false).await);
        let sent = socket.sent();
        assert_eq!(sent.len(), 1);
        let value: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(value["cmd"], "/user");
        assert!(value["corrId"].as_str().unwrap().starts_with("vikram-"));
    }

    #[tokio::test]
    async fn send_addresses_contacts_and_groups() {
        let (adapter, socket) = build(vec![]);
        assert!(adapter.send("42", "hello", None, None).await.success);
        assert!(
            adapter
                .send("group:7", "hi group", None, None)
                .await
                .success
        );
        let sent = socket.sent();
        let direct: Value = serde_json::from_str(&sent[0]).unwrap();
        let cmd = direct["cmd"].as_str().expect("command string");
        assert!(cmd.starts_with("/_send @42 json "), "got {cmd}");
        assert!(cmd.contains(r#""type":"text""#), "got {cmd}");
        assert!(cmd.contains(r#""text":"hello""#), "got {cmd}");
        let group: Value = serde_json::from_str(&sent[1]).unwrap();
        assert!(
            group["cmd"]
                .as_str()
                .unwrap()
                .starts_with("/_send #7 json ")
        );
    }

    #[tokio::test]
    async fn long_text_is_chunked() {
        let content = "x".repeat(SIMPLEX_MAX_MESSAGE_LENGTH + 5);
        let (adapter, socket) = build(vec![]);
        assert!(adapter.send("42", &content, None, None).await.success);
        assert_eq!(socket.sent().len(), 2);
    }

    #[tokio::test]
    async fn blank_inputs_make_no_request() {
        let (adapter, socket) = build(vec![]);
        assert!(!adapter.send("", "hi", None, None).await.success);
        assert!(!adapter.send("42", "  ", None, None).await.success);
        assert!(socket.sent().is_empty());
    }

    #[tokio::test]
    async fn inbound_direct_and_group_messages_parse() {
        let direct = json!({"resp": {"type": "newChatItem", "chatItem": {
            "chatInfo": {"type": "direct", "contact": {"contactId": 42, "localDisplayName": "Alice"}},
            "chatItem": {
                "chatDir": {"type": "directRcv"},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "hello"}}
            }
        }}})
        .to_string();
        let group = json!({"type": "newChatItem", "chatItem": {
            "chatInfo": {"type": "group", "groupInfo": {"groupId": 7, "localDisplayName": "Team"}},
            "chatItem": {
                "chatDir": {"type": "groupRcv", "groupMember": {"memberId": 9, "localDisplayName": "Bob"}},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "hi all"}}
            }
        }})
        .to_string();
        let own = json!({"resp": {"type": "newChatItem", "chatItem": {
            "chatInfo": {"type": "direct", "contact": {"contactId": 42}},
            "chatItem": {
                "chatDir": {"type": "directSnd"},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "mine"}}
            }
        }}})
        .to_string();
        let (adapter, _) = build_with_group(vec![direct, own, group], &["7"]);
        let first = adapter.next_event().await.unwrap().expect("direct event");
        assert_eq!(first.text, "hello");
        assert_eq!(first.source.chat_type, "dm");
        assert_eq!(first.user_id.as_deref(), Some("42"));
        let second = adapter.next_event().await.unwrap().expect("group event");
        assert_eq!(second.text, "hi all");
        assert_eq!(second.source.chat_id, "group:7");
        assert_eq!(second.source.chat_type, "group");
        assert_eq!(second.user_id.as_deref(), Some("9"));
    }

    #[tokio::test]
    async fn chat_info_and_typing_are_local() {
        let (adapter, socket) = build(vec![]);
        assert_eq!(adapter.get_chat_info("group:7").await.chat_type, "group");
        assert_eq!(adapter.get_chat_info("42").await.chat_type, "dm");
        adapter.send_typing("42", None).await;
        assert!(socket.sent().is_empty());
    }

    // ----- outbound media (`supports_media` / `send_media`) -----

    #[tokio::test]
    async fn supports_media_reports_true() {
        let (adapter, _) = build(vec![]);
        assert!(adapter.supports_media());
    }

    #[tokio::test]
    async fn image_sends_an_image_item_with_the_staged_file() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(
                "42",
                &media(MediaKind::Image, PNG_BYTES, Some("cat.png"), Some("a cat")),
                None,
            )
            .await;
        assert!(result.success);
        assert_eq!(result.error, None);

        let command = socket.only();
        assert!(
            command.command.starts_with("/_send @42 json "),
            "got {}",
            command.command
        );
        assert_eq!(command.msg_type(), "image");
        let item = command.item();
        assert!(
            item["filePath"]
                .as_str()
                .unwrap_or_default()
                .ends_with(".png")
        );
        // Reference: `{"type": "image", "image": thumb_uri, "text": caption or ""}`
        // (`adapter.py:572`). Without an image codec there is no 128px thumbnail, so `image` is the
        // empty string the reference itself sends when its converters are missing.
        assert_eq!(item["msgContent"]["image"], "");
        assert_eq!(item["msgContent"]["text"], "a cat");

        // Existed, with the caller's bytes, while the command was written.
        let probe = &command.staged[0];
        assert_eq!(probe.bytes.as_deref(), Some(PNG_BYTES));
        assert!(std::path::Path::new(&probe.path).starts_with(std::env::temp_dir()));
        // ... and is gone once the send returned.
        assert_removed(&probe.path);
    }

    #[tokio::test]
    async fn jpeg_images_are_staged_with_a_jpg_extension() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(
                "42",
                &media(MediaKind::Image, JPEG_BYTES, Some("photo.webp"), None),
                None,
            )
            .await;
        assert!(result.success);
        let command = socket.only();
        assert_eq!(command.msg_type(), "image");
        // The sniffed container, not the caller's (wrong) extension.
        assert!(
            command.staged_path().ends_with(".jpg"),
            "{}",
            command.staged_path()
        );
        assert_eq!(command.msg_content()["text"], "");
        assert_removed(command.staged_path());
    }

    #[tokio::test]
    async fn documents_and_videos_send_as_file_items() {
        let (adapter, socket) = build(vec![]);
        assert!(
            adapter
                .send_media(
                    "42",
                    &media(
                        MediaKind::Document,
                        b"%PDF-1.7",
                        Some("notes.pdf"),
                        Some("read me")
                    ),
                    None,
                )
                .await
                .success
        );
        assert!(
            adapter
                .send_media(
                    "42",
                    &media(
                        MediaKind::Video,
                        b"\x00\x00\x00\x18ftypmp42",
                        Some("clip.mp4"),
                        None
                    ),
                    None,
                )
                .await
                .success
        );

        let commands = socket.observed();
        assert_eq!(commands.len(), 2);
        // `send_video` delegates to `send_document` in the reference (`adapter.py:579-582`), so both
        // ride `msgContent.type == "file"` (`adapter.py:588`).
        for command in &commands {
            assert_eq!(command.msg_type(), "file");
            assert!(command.item().get("fileSource").is_none());
        }
        assert!(commands[0].staged_path().ends_with(".pdf"));
        assert_eq!(commands[0].msg_content()["text"], "read me");
        assert_eq!(
            commands[0].staged[0].bytes.as_deref(),
            Some(&b"%PDF-1.7"[..])
        );
        assert!(commands[1].staged_path().ends_with(".mp4"));
        assert_eq!(commands[1].msg_content()["text"], "");
        for command in &commands {
            assert_removed(command.staged_path());
        }
    }

    #[tokio::test]
    async fn audio_sends_a_voice_item_with_zero_duration() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(
                "42",
                &media(
                    MediaKind::Audio,
                    b"OggS\x00voice",
                    Some("note.ogg"),
                    Some("listen"),
                ),
                None,
            )
            .await;
        assert!(result.success);

        let command = socket.only();
        assert_eq!(command.msg_type(), "voice");
        // `{"type": "voice", "text": caption or "", "duration": duration}`
        // + `{"fileSource": {"filePath": ...}}` (`adapter.py:596-597`), duration defaulting to 0
        // (`adapter.py:592`).
        assert_eq!(
            command.msg_content()["duration"],
            SIMPLEX_VOICE_DURATION_UNKNOWN
        );
        assert_eq!(command.msg_content()["duration"], 0);
        assert_eq!(command.msg_content()["text"], "listen");
        // The path rides under `fileSource`, never at the item's top level.
        assert!(command.item().get("filePath").is_none());
        assert!(
            command.item()["fileSource"]["filePath"]
                .as_str()
                .unwrap_or_default()
                .ends_with(".ogg")
        );
        assert_eq!(
            command.staged[0].bytes.as_deref(),
            Some(&b"OggS\x00voice"[..])
        );
        assert_removed(command.staged_path());
    }

    #[tokio::test]
    async fn media_to_a_group_uses_the_group_target() {
        let (adapter, socket) = build(vec![]);
        assert!(
            adapter
                .send_media(
                    "group:7",
                    &media(MediaKind::Document, b"data", None, None),
                    Some("ignored")
                )
                .await
                .success
        );
        let command = socket.only();
        assert!(
            command.command.starts_with("/_send #7 json "),
            "got {}",
            command.command
        );
        // `reply_to` is accepted and ignored, like the reference's media senders.
        assert!(command.item().get("quotedItemId").is_none());
    }

    #[tokio::test]
    async fn non_png_images_downgrade_to_file_items() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(
                "42",
                &media(
                    MediaKind::Image,
                    WEBP_BYTES,
                    Some("shot.webp"),
                    Some("webp"),
                ),
                None,
            )
            .await;
        assert!(result.success);
        let command = socket.only();
        // `_prepare_image` exists to transcode WebP-like formats to PNG before the item is built
        // (`adapter.py:510-524`); without a codec the honest wire form is a file attachment.
        assert_eq!(command.msg_type(), "file");
        assert!(command.staged_path().ends_with(".webp"));
        assert_eq!(command.msg_content()["text"], "webp");
        assert_removed(command.staged_path());
    }

    #[tokio::test]
    async fn url_media_without_a_transport_is_refused_and_writes_nothing() {
        let (adapter, socket) = build(vec![]);
        let media = OutboundMedia::image_url("https://example.test/a.png");
        let result = adapter.send_media("42", &media, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        let error = result.error.unwrap_or_default();
        assert!(error.contains("transport"), "got {error}");
        assert!(socket.observed().is_empty());
    }

    #[tokio::test]
    async fn url_image_downloads_guarded_bytes_and_sends_an_image_item() {
        let png = b"\x89PNG\r\n\x1a\npayload";
        let transport = MockTransport::new();
        transport.queue(Ok(png.to_vec()));
        let (adapter, socket) = build(vec![]);
        let adapter = adapter.with_transport(Arc::clone(&transport) as SharedTransport);
        let url = "https://cdn.example.test/cat.png?token=secret";
        let result = adapter.send_image("42", url, Some("look"), None).await;
        assert!(result.success, "{:?}", result.error);

        let request = transport.requests().into_iter().next().expect("GET");
        assert_eq!(request.method, crate::transport::HttpMethod::Get);
        assert_eq!(request.url, url);
        assert!(
            request.headers.is_empty(),
            "the GET carries no SimpleX or gateway credentials"
        );
        assert_eq!(transport.caps(), vec![SIMPLEX_REMOTE_MEDIA_MAX_BYTES]);

        let command = socket.only();
        assert!(command.command.starts_with("/_send @42 json "));
        assert_eq!(command.msg_type(), "image");
        assert!(command.staged_path().ends_with(".png"));
        assert_eq!(command.staged[0].bytes.as_deref(), Some(&png[..]));
        assert_eq!(command.msg_content()["text"], "look");
        assert_removed(command.staged_path());
    }

    #[tokio::test]
    async fn url_fetch_refusals_and_failures_are_typed_without_a_text_fallback() {
        let transport = MockTransport::new();
        let (adapter, socket) = build(vec![]);
        let adapter = adapter.with_transport(Arc::clone(&transport) as SharedTransport);

        // Unsafe/private and non-http targets are refused before the transport is called.
        for url in ["http://127.0.0.1/secret.png", "file:///etc/passwd"] {
            let media = OutboundMedia::image_url(url);
            let result = adapter.send_media("42", &media, None).await;
            assert!(!result.success, "{url}");
            assert_eq!(result.error_kind.as_deref(), Some("bad_format"), "{url}");
        }
        assert!(transport.requests().is_empty());
        assert!(socket.observed().is_empty());

        // A transport failure is retryable and still never falls back to text.
        transport.queue(Err(TransportError::Request("reset".to_string())));
        let result = adapter
            .send_media(
                "42",
                &OutboundMedia::image_url("https://cdn.example.test/missing.png?token=secret"),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(socket.observed().is_empty());

        // Non-image bytes cannot become an image item.
        transport.queue(Ok(b"<html>not an image</html>".to_vec()));
        let result = adapter
            .send_media(
                "42",
                &OutboundMedia::image_url("https://cdn.example.test/fake.png"),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(socket.observed().is_empty());
        assert_eq!(transport.requests().len(), 2);
    }

    #[tokio::test]
    async fn empty_bytes_are_refused_and_write_nothing() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(
                "42",
                &media(MediaKind::Document, b"", Some("empty.bin"), None),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(!result.retryable);
        assert!(socket.observed().is_empty());
    }

    #[tokio::test]
    async fn blank_chat_id_is_refused_for_media() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(" ", &media(MediaKind::Document, b"x", None, None), None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(socket.observed().is_empty());
    }

    #[tokio::test]
    async fn refused_write_is_transient_and_leaves_no_staged_file() {
        let (adapter, socket) = build_failing();
        let result = adapter
            .send_media(
                "42",
                &media(
                    MediaKind::Document,
                    b"payload",
                    Some("doc.bin"),
                    Some("cap"),
                ),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert_eq!(result.message_id, None);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("simplex media send failed"), "got {error}");

        // The write was attempted with the file on disk ...
        let command = socket.only();
        assert_eq!(command.staged[0].bytes.as_deref(), Some(&b"payload"[..]));
        // ... and the failure still cleaned it up.
        assert_removed(command.staged_path());
    }

    #[tokio::test]
    async fn hostile_filenames_stay_inside_the_temp_directory() {
        let (adapter, socket) = build(vec![]);
        let result = adapter
            .send_media(
                "42",
                &media(
                    MediaKind::Document,
                    b"payload",
                    Some("../../etc/pass wd\n.bin"),
                    None,
                ),
                None,
            )
            .await;
        assert!(result.success);
        let command = socket.only();
        let path = std::path::Path::new(command.staged_path());
        assert_eq!(
            path.parent(),
            Some(std::env::temp_dir().as_path()),
            "staged {path:?} escaped the temp directory"
        );
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        assert!(name.starts_with(STAGED_PREFIX), "got {name}");
        assert!(!name.contains(['/', '\\', ' ', '\n']), "got {name}");
        assert_removed(command.staged_path());
    }

    #[tokio::test]
    async fn text_sends_are_unchanged_by_the_media_path() {
        let (adapter, socket) = build(vec![]);
        assert!(adapter.send("42", "hello", None, None).await.success);
        let command = socket.only();
        assert_eq!(command.msg_type(), "text");
        assert!(command.item().get("filePath").is_none());
        assert!(command.staged.is_empty());
        assert_eq!(command.msg_content()["text"], "hello");
    }

    fn direct_item(content: Value) -> Value {
        json!({
            "chatInfo": {"type": "direct", "contact": {"contactId": 42, "localDisplayName": "Alice"}},
            "chatItem": {
                "chatDir": {"type": "directRcv"},
                "content": {"type": "rcvMsgContent", "msgContent": content}
            }
        })
    }

    #[tokio::test]
    async fn new_chat_items_parse_every_item_and_content_type() {
        let batch = json!({
            "resp": {
                "type": "newChatItems",
                "chatItems": [
                    direct_item(json!({"type": "text", "text": "hello"})),
                    {
                        "chatInfo": {"type": "direct", "contact": {"contactId": 42}},
                        "chatItem": {
                            "chatDir": {"type": "directRcv"},
                            "content": {"type": "rcvMsgContent", "msgContent": {"type": "image", "text": "a cat"}},
                            "file": {"fileId": 1, "fileName": "cat.png", "fileSource": {"filePath": "/tmp/cat.png"}}
                        }
                    },
                    {
                        "chatInfo": {"type": "direct", "contact": {"contactId": 42}},
                        "chatItem": {
                            "chatDir": {"type": "directRcv"},
                            "content": {"type": "rcvMsgContent", "msgContent": {"type": "file", "text": "report"}},
                            "file": {"fileId": 2, "fileName": "report.pdf", "fileSource": {"filePath": "/tmp/report.pdf"}}
                        }
                    },
                    {
                        "chatInfo": {"type": "direct", "contact": {"contactId": 42}},
                        "chatItem": {
                            "chatDir": {"type": "directRcv"},
                            "content": {"type": "rcvMsgContent", "msgContent": {"type": "voice", "text": "voice note"}},
                            "file": {"fileId": 3, "fileName": "note.ogg", "fileSource": {"filePath": "/tmp/note.ogg"}}
                        }
                    },
                    direct_item(json!({"type": "link", "text": "https://example.test/page"}))
                ]
            }
        })
        .to_string();
        let (adapter, _) = build(vec![batch]);
        let mut events = Vec::new();
        for _ in 0..5 {
            events.push(adapter.next_event().await.unwrap().expect("event"));
        }
        assert_eq!(events[0].text, "hello");
        assert_eq!(events[0].message_type, MessageType::Text);

        assert_eq!(events[1].text, "a cat");
        assert_eq!(events[1].message_type, MessageType::Photo);
        assert_eq!(events[1].media_urls, vec!["/tmp/cat.png"]);
        assert_eq!(events[1].media_types, vec!["image/png"]);

        assert_eq!(events[2].text, "report");
        assert_eq!(events[2].message_type, MessageType::Document);
        assert_eq!(events[2].media_types, vec!["application/octet-stream"]);

        assert_eq!(events[3].message_type, MessageType::Voice);
        assert_eq!(events[3].media_types, vec!["audio/ogg"]);

        assert_eq!(events[4].text, "https://example.test/page");
        assert_eq!(events[4].message_type, MessageType::Text);
    }

    #[tokio::test]
    async fn group_messages_require_the_allowlist() {
        let group7 = json!({"type": "newChatItem", "chatItem": {
            "chatInfo": {"type": "group", "groupInfo": {"groupId": 7, "localDisplayName": "Team"}},
            "chatItem": {
                "chatDir": {"type": "groupRcv", "groupMember": {"memberId": 9, "localDisplayName": "Bob"}},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "group hi"}}
            }
        }})
        .to_string();
        let direct = json!({"type": "newChatItem", "chatItem": {
            "chatInfo": {"type": "direct", "contact": {"contactId": 42, "localDisplayName": "Alice"}},
            "chatItem": {
                "chatDir": {"type": "directRcv"},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "dm"}}
            }
        }})
        .to_string();

        // Default empty allowlist rejects the group without dropping the following DM.
        let (adapter, _) = build_with_group(vec![group7.clone(), direct.clone()], &[]);
        let event = adapter.next_event().await.unwrap().expect("dm event");
        assert_eq!(event.text, "dm");

        // Explicit group id allows it.
        let (adapter, _) = build_with_group(vec![group7.clone()], &["7"]);
        let event = adapter.next_event().await.unwrap().expect("group event");
        assert_eq!(event.source.chat_id, "group:7");

        // Wildcard allows any group.
        let (adapter, _) = build_with_group(vec![group7], &["*"]);
        let event = adapter.next_event().await.unwrap().expect("group event");
        assert_eq!(event.text, "group hi");

        let expected: HashSet<String> = ["7".to_string(), "*".to_string()].into_iter().collect();
        assert_eq!(
            parse_group_allowlist(Some("[\"7\", \"*\", \"\"]")),
            expected
        );
        let comma: HashSet<String> = ["7".to_string(), "*".to_string()].into_iter().collect();
        assert_eq!(parse_group_allowlist(Some("7, *")), comma);
        assert!(parse_group_allowlist(Some("  ")).is_empty());
    }

    #[tokio::test]
    async fn connect_rejects_daemon_errors_and_timeouts() {
        let (mut adapter, socket) = build(vec![]);
        socket.set_response_override(Some(json!({"type": "chatCmdError", "chatError": "boom"})));
        assert!(!adapter.connect(false).await);

        let socket = MockSocket::new(vec![]);
        socket.set_auto_reply(false);
        socket.set_block_on_empty(true);
        let mut adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_response_timeout(Duration::from_millis(20));
        assert!(!adapter.connect(false).await);
    }

    #[tokio::test]
    async fn list_channels_reads_contacts_and_allowed_groups() {
        let (adapter, socket) = build_with_group(vec![], &["*"]);
        let channels = adapter.list_channels().await.expect("channel list");
        assert_eq!(
            channels,
            vec![
                SimplexChannel {
                    id: "42".to_string(),
                    name: "Alice".to_string(),
                    channel_type: "dm".to_string(),
                },
                SimplexChannel {
                    id: "43".to_string(),
                    name: "Bob".to_string(),
                    channel_type: "dm".to_string(),
                },
                SimplexChannel {
                    id: "group:7".to_string(),
                    name: "Team".to_string(),
                    channel_type: "group".to_string(),
                },
                SimplexChannel {
                    id: "group:8".to_string(),
                    name: "Other".to_string(),
                    channel_type: "group".to_string(),
                },
            ]
        );
        let commands: Vec<String> = socket
            .sent()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|value| value.get("cmd").and_then(Value::as_str).map(str::to_owned))
            .collect();
        assert_eq!(commands, vec!["/contacts", "/groups"]);

        // A restricted allowlist hides disallowed groups from the listing too.
        let (adapter, _) = build_with_group(vec![], &["7"]);
        let channels = adapter.list_channels().await.expect("channel list");
        assert_eq!(
            channels
                .iter()
                .filter(|channel| channel.channel_type == "group")
                .map(|channel| channel.id.as_str())
                .collect::<Vec<_>>(),
            vec!["group:7"]
        );
    }

    #[tokio::test]
    async fn media_send_awaits_daemon_ack_and_keeps_file_on_timeout_grace() {
        let (adapter, socket) = build(vec![]);
        socket.set_auto_reply(false);
        socket.set_block_on_empty(true);
        let adapter = adapter.with_response_timeout(Duration::from_millis(20));
        let result = adapter
            .send_media(
                "42",
                &media(MediaKind::Document, b"payload", Some("doc.bin"), None),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("did not acknowledge"),
            "{result:?}"
        );
        let command = socket.only();
        let staged = command.staged_path().to_string();
        assert!(
            std::path::Path::new(&staged).exists(),
            "staged file must survive for the grace hold after timeout"
        );
        drop(adapter);
        assert_removed(&staged);
    }

    #[tokio::test]
    async fn media_send_rejects_daemon_error_response_and_cleans_staged_file() {
        let (adapter, socket) = build(vec![]);
        socket.set_response_override(Some(json!({
            "type": "chatCmdError",
            "chatError": {"error": "no such contact"}
        })));
        let result = adapter
            .send_media(
                "42",
                &media(MediaKind::Document, b"payload", Some("doc.bin"), None),
                None,
            )
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("simplex media send failed"),
            "{result:?}"
        );
        let command = socket.only();
        assert_removed(command.staged_path());
    }

    fn direct_file_item(
        contact_id: u64,
        file_id: u64,
        file_name: &str,
        msg_type: &str,
        text: &str,
        path: Option<&str>,
        status: Option<&str>,
    ) -> Value {
        let mut file = json!({"fileId": file_id, "fileName": file_name});
        if let Some(path) = path {
            file["fileSource"] = json!({"filePath": path});
        }
        if let Some(status) = status {
            file["fileStatus"] = json!({"type": status});
        }
        json!({
            "chatInfo": {"type": "direct", "contact": {"contactId": contact_id, "localDisplayName": "someone"}},
            "chatItem": {
                "chatDir": {"type": "directRcv"},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": msg_type, "text": text}},
                "file": file
            }
        })
    }

    fn group_file_item(group_id: u64, member_id: u64, file_id: u64, file_name: &str) -> Value {
        json!({
            "chatInfo": {"type": "group", "groupInfo": {"groupId": group_id}},
            "chatItem": {
                "chatDir": {"type": "groupRcv", "groupMember": {"memberId": member_id}},
                "content": {"type": "rcvMsgContent", "msgContent": {"type": "file", "text": "group doc"}},
                "file": {"fileId": file_id, "fileName": file_name}
            }
        })
    }

    fn event_line(resp: Value) -> String {
        json!({"resp": resp}).to_string()
    }

    fn sent_commands(socket: &MockSocket) -> Vec<String> {
        socket
            .sent()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|value| value.get("cmd").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    fn cleanup_cached(urls: &[String]) {
        for url in urls {
            if Path::new(url)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(STAGED_PREFIX))
            {
                let _ = std::fs::remove_file(url);
            }
        }
    }

    #[tokio::test]
    async fn xftp_receive_is_requested_only_for_authorized_senders() {
        let socket = MockSocket::new(vec![]);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_allowed_users(["4"])
            .with_group_allowed(["7"]);

        for item in [
            direct_file_item(9, 11, "doc.pdf", "file", "", None, None),
            direct_file_item(4, 12, "doc.pdf", "file", "", None, None),
            group_file_item(7, 9, 31, "doc.pdf"),
            group_file_item(8, 4, 32, "doc.pdf"),
            group_file_item(7, 4, 33, "doc.pdf"),
        ] {
            let file_id = item
                .pointer("/chatItem/file/fileId")
                .unwrap()
                .as_u64()
                .unwrap();
            let line = event_line(json!({
                "type": "rcvFileDescrReady",
                "rcvFileTransfer": {"fileId": file_id},
                "chatItem": item
            }));
            adapter.process_line(&line).await;
        }

        assert_eq!(sent_commands(&socket), vec!["/freceive 12", "/freceive 33"]);

        // A later newChatItems for the same transfer must not ask again.
        let repeat = direct_file_item(4, 12, "doc.pdf", "file", "", None, None);
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [repeat]
            })))
            .await;
        assert_eq!(sent_commands(&socket), vec!["/freceive 12", "/freceive 33"]);
        assert!(lock(&adapter.pending_events).is_empty());
        assert_eq!(lock(&adapter.pending_files).len(), 1);
    }

    #[tokio::test]
    async fn incomplete_transfer_defers_until_completion_and_caches_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("my_report_2026.pdf");
        std::fs::write(&target, b"").unwrap();
        let target_str = target.to_string_lossy().into_owned();

        let socket = MockSocket::new(vec![]);
        let adapter =
            SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket).with_allowed_users(["4"]);
        let item = direct_file_item(
            4,
            57,
            "my_report_2026.pdf",
            "file",
            "please review",
            Some(&target_str),
            Some("rcvInvitation"),
        );
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item.clone()]
            })))
            .await;
        assert_eq!(sent_commands(&socket), vec!["/freceive 57"]);
        assert!(lock(&adapter.pending_events).is_empty());

        std::fs::write(&target, b"%PDF-1.4\nbody").unwrap();
        let done = direct_file_item(
            4,
            57,
            "my_report_2026.pdf",
            "file",
            "please review",
            Some(&target_str),
            Some("rcvComplete"),
        );
        let completion = event_line(json!({
            "type": "rcvFileComplete",
            "rcvFileTransfer": {"fileId": 57},
            "chatItem": done
        }));
        adapter.process_line(&completion).await;

        let event = adapter
            .next_event()
            .await
            .unwrap()
            .expect("delivered event");
        assert_eq!(event.text, "please review");
        assert_eq!(event.message_type, MessageType::Document);
        assert_eq!(event.media_filenames, vec!["my_report_2026.pdf"]);
        assert_eq!(event.media_types, vec!["application/octet-stream"]);
        let cached = event.media_urls[0].clone();
        let cached_path = Path::new(&cached);
        assert_eq!(cached_path.parent(), Some(std::env::temp_dir().as_path()));
        assert!(
            cached_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("vikram-simplex-"))
        );
        assert_eq!(std::fs::read(&cached).unwrap(), b"%PDF-1.4\nbody");
        assert!(lock(&adapter.pending_files).is_empty());

        // Duplicate completion must not replay the event.
        adapter.process_line(&completion).await;
        assert!(lock(&adapter.pending_events).is_empty());
        cleanup_cached(&[cached]);
    }

    #[tokio::test]
    async fn completion_path_from_rcv_file_transfer_without_chat_item() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("x.png");
        let png_str = png.to_string_lossy().into_owned();
        let item = direct_file_item(4, 71, "x.png", "image", "", None, None);

        let socket = MockSocket::new(vec![]);
        let adapter =
            SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket).with_allowed_users(["4"]);
        adapter
            .process_line(&event_line(json!({
                "type": "rcvFileDescrReady",
                "rcvFileTransfer": {"fileId": 71},
                "chatItem": item.clone()
            })))
            .await;
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item]
            })))
            .await;
        assert_eq!(sent_commands(&socket), vec!["/freceive 71"]);

        std::fs::write(&png, b"\x89PNG\r\n").unwrap();
        adapter
            .process_line(&event_line(json!({
                "type": "rcvFileComplete",
                "rcvFileTransfer": {"fileId": 71, "fileSource": {"filePath": png_str}}
            })))
            .await;
        let event = adapter
            .next_event()
            .await
            .unwrap()
            .expect("delivered event");
        assert_eq!(event.message_type, MessageType::Photo);
        let cached = event.media_urls[0].clone();
        assert_eq!(std::fs::read(&cached).unwrap(), b"\x89PNG\r\n");
        cleanup_cached(&[cached]);
    }

    #[tokio::test]
    async fn unauthorized_incomplete_file_is_text_only_and_not_requested() {
        let socket = MockSocket::new(vec![]);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_allowed_users(Vec::<String>::new())
            .with_allow_all_users(false);
        let item = direct_file_item(
            9,
            91,
            "secret.pdf",
            "file",
            "check this",
            Some("/tmp/definitely-missing-secret.pdf"),
            Some("rcvInvitation"),
        );
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item]
            })))
            .await;

        assert!(sent_commands(&socket).is_empty());
        assert!(lock(&adapter.pending_files).is_empty());
        let event = adapter.next_event().await.unwrap().expect("text event");
        assert_eq!(event.text, "check this");
        assert!(event.media_urls.is_empty());
        assert_eq!(event.user_id.as_deref(), Some("9"));
    }

    #[tokio::test]
    async fn file_ids_are_conversation_scoped_and_completion_cannot_steal_another_chat() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.pdf");
        let second = dir.path().join("b.pdf");
        let first_str = first.to_string_lossy().into_owned();
        let second_str = second.to_string_lossy().into_owned();
        std::fs::write(&first, b"%PDF-A").unwrap();
        std::fs::write(&second, b"%PDF-B").unwrap();

        let socket = MockSocket::new(vec![]);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_allowed_users(["4", "5"]);
        let item_a = direct_file_item(4, 7, "a.pdf", "file", "from A", None, None);
        let item_b = direct_file_item(5, 7, "b.pdf", "file", "from B", None, None);
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item_a, item_b]
            })))
            .await;
        assert_eq!(lock(&adapter.pending_files).len(), 2);

        // A completion naming contact 5 must not claim contact 4's parked transfer.
        let done_b = direct_file_item(
            5,
            7,
            "b.pdf",
            "file",
            "from B",
            Some(&second_str),
            Some("rcvComplete"),
        );
        adapter
            .process_line(&event_line(json!({
                "type": "rcvFileComplete",
                "chatItem": done_b
            })))
            .await;
        assert_eq!(lock(&adapter.pending_files).len(), 1);

        let done_a = direct_file_item(
            4,
            7,
            "a.pdf",
            "file",
            "from A",
            Some(&first_str),
            Some("rcvComplete"),
        );
        adapter
            .process_line(&event_line(json!({
                "type": "rcvFileComplete",
                "chatItem": done_a
            })))
            .await;
        let event_b = adapter.next_event().await.unwrap().expect("B event");
        let event_a = adapter.next_event().await.unwrap().expect("A event");
        assert_eq!(
            (event_b.source.chat_id.as_str(), event_b.text.as_str()),
            ("5", "from B")
        );
        assert_eq!(
            (event_a.source.chat_id.as_str(), event_a.text.as_str()),
            ("4", "from A")
        );
        assert_eq!(std::fs::read(&event_a.media_urls[0]).unwrap(), b"%PDF-A");
        assert_eq!(std::fs::read(&event_b.media_urls[0]).unwrap(), b"%PDF-B");
        assert!(lock(&adapter.pending_files).is_empty());
        cleanup_cached(&event_a.media_urls);
        cleanup_cached(&event_b.media_urls);
    }

    #[tokio::test]
    async fn stalled_transfer_times_out_delivers_caption_then_late_completion_is_attachment_only() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("snap.jpg");
        let target_str = target.to_string_lossy().into_owned();
        let item = direct_file_item(4, 61, "snap.jpg", "image", "here you go", None, None);

        let socket = MockSocket::new(vec![]);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_allowed_users(["4"])
            .with_file_wait_timeout(Duration::ZERO);
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item]
            })))
            .await;
        assert!(lock(&adapter.pending_events).is_empty());

        let caption = adapter.next_event().await.unwrap().expect("caption event");
        assert_eq!(caption.text, "here you go");
        assert!(caption.media_urls.is_empty());
        assert!(lock(&adapter.pending_files).is_empty());

        std::fs::write(&target, b"\xff\xd8\xff").unwrap();
        let done = direct_file_item(
            4,
            61,
            "snap.jpg",
            "image",
            "here you go",
            Some(&target_str),
            Some("rcvComplete"),
        );
        let completion = event_line(json!({
            "type": "rcvFileComplete",
            "chatItem": done
        }));
        adapter.process_line(&completion).await;
        let event = adapter.next_event().await.unwrap().expect("file event");
        assert_eq!(event.text, "");
        assert_eq!(event.message_type, MessageType::Photo);
        let cached = event.media_urls[0].clone();
        assert_eq!(std::fs::read(&cached).unwrap(), b"\xff\xd8\xff");

        adapter.process_line(&completion).await;
        assert!(lock(&adapter.pending_events).is_empty());
        assert!(lock(&adapter.timed_out_files).is_empty());
        cleanup_cached(&[cached]);
    }

    #[tokio::test]
    async fn inbound_attachment_is_cached_with_prefix_and_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("hello.bin");
        let source_str = source.to_string_lossy().into_owned();
        std::fs::write(&source, b"hello").unwrap();

        let socket = MockSocket::new(vec![]);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket);
        let item = direct_file_item(4, 1, "hello.bin", "file", "ok", Some(&source_str), None);
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item]
            })))
            .await;
        let event = adapter.next_event().await.unwrap().expect("cached event");
        let cached = event.media_urls[0].clone();
        let path = Path::new(&cached);
        assert_eq!(path.parent(), Some(std::env::temp_dir().as_path()));
        assert!(
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("vikram-simplex-"))
        );
        assert_eq!(std::fs::read(&cached).unwrap(), b"hello");
        assert_eq!(event.media_filenames, vec!["hello.bin"]);
        cleanup_cached(&[cached]);

        // Over the cap: attachment is omitted, text still delivered, error recorded.
        let capped =
            SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket).with_max_inbound_bytes(4);
        let oversized = direct_file_item(
            4,
            2,
            "hello.bin",
            "file",
            "too big",
            Some(&source_str),
            None,
        );
        capped
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [oversized]
            })))
            .await;
        let event = capped.next_event().await.unwrap().expect("text-only event");
        assert_eq!(event.text, "too big");
        assert!(event.media_urls.is_empty());
        assert!(
            event
                .metadata
                .get("simplex_media_error")
                .and_then(Value::as_str)
                .is_some_and(|reason| reason.contains("cap")),
            "{:?}",
            event.metadata
        );
    }

    #[tokio::test]
    async fn relative_received_paths_join_files_folder_and_windows_paths_pass_through() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("files");
        let socket = MockSocket::new(vec![]);
        let adapter = SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket)
            .with_files_folder(folder.to_string_lossy().into_owned());
        let relative = direct_file_item(4, 5, "pic.jpg", "image", "", Some("pic.jpg"), None);
        let windows = direct_file_item(4, 6, "pic.jpg", "image", "", Some("C:/srv/pic.jpg"), None);
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [relative, windows]
            })))
            .await;
        let first = adapter.next_event().await.unwrap().expect("relative event");
        let second = adapter.next_event().await.unwrap().expect("windows event");
        assert_eq!(
            first.media_urls,
            vec![folder.join("pic.jpg").to_string_lossy().into_owned()]
        );
        assert_eq!(second.media_urls, vec!["C:/srv/pic.jpg"]);
    }

    #[tokio::test]
    async fn failed_freceive_write_is_retried_and_successful_write_is_not() {
        let socket = MockSocket::new(vec![]);
        socket.fail_sends.store(true, Ordering::Relaxed);
        let adapter =
            SimplexAdapter::new(Arc::clone(&socket) as SharedLineSocket).with_allowed_users(["4"]);
        let item = direct_file_item(4, 7, "voice.m4a", "voice", "", None, None);
        adapter
            .process_line(&event_line(json!({
                "type": "rcvFileDescrReady",
                "rcvFileTransfer": {"fileId": 7},
                "chatItem": item.clone()
            })))
            .await;
        assert!(socket.sent().is_empty());
        assert!(lock(&adapter.requested_files).is_empty());

        socket.fail_sends.store(false, Ordering::Relaxed);
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item.clone()]
            })))
            .await;
        adapter
            .process_line(&event_line(json!({
                "type": "newChatItems",
                "chatItems": [item]
            })))
            .await;
        assert_eq!(sent_commands(&socket), vec!["/freceive 7"]);
    }

    #[tokio::test]
    async fn list_channels_returns_none_when_contacts_fail() {
        let (adapter, socket) = build_with_group(vec![], &["*"]);
        socket.set_response_override(Some(json!({
            "type": "chatCmdError",
            "chatError": {"error": "daemon unavailable"}
        })));
        assert!(adapter.list_channels().await.is_none());
    }
}
