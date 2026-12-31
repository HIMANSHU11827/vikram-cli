//! Email adapter — SMTP submission and IMAP polling over injected line sockets.
//!
//! Outbound is a real SMTP dialogue over a [`LineSocket`]: greeting → `EHLO` → optional
//! `AUTH LOGIN` → `MAIL FROM` → `RCPT TO` → `DATA` → dot-stuffed body → `.`. Inbound is IMAP4rev1
//! polling: `LOGIN`, `SELECT`, `UID SEARCH UNSEEN`, one `UID FETCH (BODY.PEEK[])` per hit, and a
//! best-effort `UID STORE … +FLAGS (\Seen)` once the batch is parsed.
//!
//! The host owns both sockets and therefore TLS: an `AUTH LOGIN` password must only ever ride a
//! TLS-terminated stream, so `smtps://` / `imaps://` (or `STARTTLS`) is the host's terminator's
//! job. This file contains no TLS code, no DNS, no listener — it only ever sees lines.
//!
//! Fidelity notes and simplifications:
//!
//! - **Sender authentication.** Inbound `From:` drives authorization, so it is verified against the
//!   receiving MTA's topmost `Authentication-Results` header pinned to `EMAIL_AUTHSERV_ID` (or
//!   [`EmailAdapter::with_authserv_id`]): aligned DMARC pass, aligned SPF pass, or aligned DKIM
//!   pass. Automated senders (`Auto-Submitted`, bulk `Precedence`, `List-Unsubscribe`, noreply
//!   local parts) are dropped. Authentication is required by default and fails closed when no
//!   pinned verdict exists; `EMAIL_REQUIRE_AUTHENTICATED_SENDER=false` or
//!   `EMAIL_TRUST_FROM_HEADER=true` (or [`EmailAdapter::with_require_authenticated_sender`]) opts
//!   out explicitly.
//! - **FETCH literals.** A `BODY[] {len}` literal is reassembled across as many transport lines as
//!   needed until exactly `len` octets have been read, with a bounded size cap. The older scripted
//!   shape without `{len}` is still accepted as one line.
//! - **Outbound headers.** Text and media paths share one RFC 5322 builder emitting `From`, `To`,
//!   `Subject`, optional `In-Reply-To` / `References`, `Date`, `Message-ID` and `MIME-Version`.
//!   The subject is taken from the last inbound message from that peer (`Re: …`) when known.
//! - **Outbound media.** [`send_media`](PlatformAdapter::send_media) submits one `multipart/mixed`
//!   message per call with a `text/plain` caption/detail part and one base64 attachment part.
//!   [`MediaSource::Url`] degrades to a link in the plain-text body (the reference links URL
//!   images instead of downloading them).
//! - **Message ids.** SMTP assigns no id to a plain `250`, so `send` returns a locally generated
//!   `vikram-{counter}` (`vikram-1`, `vikram-2`, …) and never claims a server-assigned one.
//!   `send_media` reports the queue id a `250` after `DATA` actually names (`queued as …`,
//!   `id=…`) because that id is real, and falls back to the local counter when it names none.
//! - **Inbound shape.** One event per unseen message: decoded RFC 2047 subject (prefixed
//!   `[Subject: …]` unless it starts with `Re:`), decoded text/plain or stripped text/html body,
//!   attachments cached locally and reported in `media_urls`/`media_types`/`media_filenames`; the
//!   conversation is always a `dm` with the sender's address. A UID is flagged `\Seen` only after
//!   the message parses, authenticates, and becomes an event; rejected or unparseable UIDs stay
//!   unseen.
//! - **IMAP status words.** SMTP replies are numeric (`250`, `354`); IMAP answers with a tag and a
//!   status word (`a1 OK`). Both parsers live here because they are different grammars.
//!
//! Deliberately not ported: STARTTLS / implicit TLS (host-terminated), SMTP extensions beyond
//! `AUTH LOGIN` (PIPELINING, SIZE, 8BITMIME), IMAP `IDLE` (polling is the ingress), and
//! UIDVALIDITY bookkeeping.

use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::event::{
    MessageEvent, MessageType, Platform, SessionSource, clean_attachment_filename, platform_names,
};
use crate::media_fetch::{base64_decode, base64_encode};
use crate::platform::{
    ChatInfo, MediaKind, MediaSource, OutboundMedia, PlatformAdapter, SendResult,
};
use crate::socket::SharedLineSocket;

/// SMTP "service ready" greeting.
const SMTP_READY: u16 = 220;
/// SMTP "requested action completed".
const SMTP_OK: u16 = 250;
/// SMTP "authentication challenge / credentials accepted so far".
const SMTP_AUTH_CHALLENGE: u16 = 334;
/// SMTP "authentication successful".
const SMTP_AUTH_OK: u16 = 235;
/// SMTP "start mail input; end with <CRLF>.<CRLF>".
const SMTP_START_INPUT: u16 = 354;
/// SMTP "user not local; will forward" — an accepted recipient.
const SMTP_RCPT_FORWARD: u16 = 251;

/// Characters of a server reply repeated in an error message.
const REPLY_PREVIEW_CHARS: usize = 200;

/// Longest line a base64 body part may carry, excluding the CRLF (RFC 2045 §2.7).
const BASE64_LINE_CHARS: usize = 76;

/// Longest filename kept from a caller value, so one absurd name cannot bloat a part header.
const MAX_FILENAME_CHARS: usize = 200;

/// Longest MIME type kept from a caller value.
const MAX_MIME_CHARS: usize = 100;

/// Largest inbound message literal this adapter will buffer.
const MAX_INBOUND_MESSAGE_BYTES: usize = 10 * 1024 * 1024;

/// Largest decoded inbound attachment cached to disk.
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

/// Deepest MIME nesting walked before treating the remainder as opaque.
const MAX_MIME_DEPTH: usize = 16;

/// Most MIME parts inspected in one message.
const MAX_MIME_PARTS: usize = 200;

/// Longest `From:` value parsed; hostile superlinear inputs are dropped.
const MAX_FROM_LEN: usize = 2048;

/// Address substrings that mark automated/bulk senders (matches the reference).
const NOREPLY_PATTERNS: &[&str] = &[
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "mailer-daemon",
    "postmaster",
    "bounce",
    "notifications@",
    "automated@",
    "auto-confirm",
    "auto-reply",
    "automailer",
];

/// Per-peer reply context remembered from the last accepted inbound message.
#[derive(Debug, Clone, Default)]
struct ThreadContext {
    subject: String,
    message_id: String,
}

/// SMTP + IMAP email adapter.
///
/// An e-mail chat id *is* the peer's address, and every reply leaves from the one configured
/// `from` address through the same SMTP session. Thread context is kept per peer so replies carry
/// `Re: <subject>` and thread on the last inbound id.
pub struct EmailAdapter {
    smtp: SharedLineSocket,
    imap: Option<SharedLineSocket>,
    from: String,
    mailbox: String,
    username: Option<String>,
    password: Option<String>,
    /// Source of local outbound ids, `vikram-{n}`.
    counter: AtomicU64,
    /// `LOGIN`/`SELECT` already ran; later polls reuse the same IMAP session.
    imap_ready: AtomicBool,
    /// Require a pinned, aligned Authentication-Results verdict on inbound mail.
    require_authenticated_sender: bool,
    /// Receiving MTA's exact authserv-id (`EMAIL_AUTHSERV_ID`).
    authserv_id: Option<String>,
    /// Last inbound subject + message-id per peer address.
    thread_context: Mutex<HashMap<String, ThreadContext>>,
}

impl EmailAdapter {
    /// Build an adapter over an SMTP socket and an optional IMAP socket (`None` = send-only).
    ///
    /// `from` is the SMTP envelope sender, `mailbox` the IMAP mailbox to select (`"INBOX"`).
    /// Sender authentication defaults on (fail closed) and reads `EMAIL_AUTHSERV_ID`; explicit
    /// builder methods override both.
    pub fn new(
        smtp: SharedLineSocket,
        imap: Option<SharedLineSocket>,
        from: impl Into<String>,
        mailbox: impl Into<String>,
    ) -> Self {
        let authserv_id = std::env::var("EMAIL_AUTHSERV_ID")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        Self {
            smtp,
            imap,
            from: from.into(),
            mailbox: mailbox.into(),
            username: None,
            password: None,
            counter: AtomicU64::new(0),
            imap_ready: AtomicBool::new(false),
            require_authenticated_sender: default_require_authenticated_sender(),
            authserv_id,
            thread_context: Mutex::new(HashMap::new()),
        }
    }

    /// Credentials for both protocols: base64 in `AUTH LOGIN`, quoted strings in IMAP `LOGIN`.
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }

    /// Override whether inbound mail must carry an aligned authenticated-sender verdict.
    pub fn with_require_authenticated_sender(mut self, require: bool) -> Self {
        self.require_authenticated_sender = require;
        self
    }

    /// Pin the `Authentication-Results` authserv-id to the operator's receiving MTA.
    pub fn with_authserv_id(mut self, authserv_id: impl Into<String>) -> Self {
        let normalized = authserv_id.into().trim().to_ascii_lowercase();
        self.authserv_id = (!normalized.is_empty()).then_some(normalized);
        self
    }

    /// The SMTP envelope sender.
    pub fn from_address(&self) -> &str {
        &self.from
    }

    /// The IMAP mailbox [`poll_once`](Self::poll_once) selects.
    pub fn mailbox(&self) -> &str {
        &self.mailbox
    }

    /// Poll the inbox once: at most one event per unseen message, in `SEARCH` order.
    ///
    /// The first poll logs in and selects the mailbox; later polls only search, so a long-lived
    /// adapter keeps one IMAP session. Returns `Ok([])` when no IMAP socket was configured.
    ///
    /// Every failure — a closed socket, a `NO`/`BAD` status, a `FETCH` that carried no `BODY[]`
    /// literal — is an `Err(String)`. A message that fails to parse, fails sender authentication,
    /// or is automated is skipped **without** being flagged `\Seen`; only a message that becomes an
    /// event is marked seen.
    pub async fn poll_once(&self) -> Result<Vec<MessageEvent>, String> {
        let Some(imap) = self.imap.as_ref() else {
            return Ok(Vec::new());
        };
        if !self.imap_ready.load(Ordering::SeqCst) {
            self.imap_login(imap).await?;
            self.imap_ready.store(true, Ordering::SeqCst);
        }

        let search = imap_expect_ok(imap, "a3", "UID SEARCH UNSEEN", "UID SEARCH UNSEEN").await?;
        let uids = parse_search_uids(&search.lines);
        if uids.is_empty() {
            return Ok(Vec::new());
        }

        let mut events = Vec::with_capacity(uids.len());
        let mut seen_uids = Vec::new();
        for uid in &uids {
            let literal = imap_fetch(imap, "a4", *uid).await?;
            if let Some(event) = parse_imap_message(
                *uid,
                &literal,
                &self.from,
                self.require_authenticated_sender,
                self.authserv_id.as_deref(),
            ) {
                self.remember_thread_context(&event);
                events.push(event);
                seen_uids.push(*uid);
            }
        }

        for uid in &seen_uids {
            // Best effort: a refused STORE must not discard the events already parsed.
            let command = format!("UID STORE {uid} +FLAGS (\\Seen)");
            let _ = imap_expect_ok(imap, "a5", "UID STORE", &command).await;
        }
        Ok(events)
    }

    /// Remember the peer's subject and message id for reply threading.
    fn remember_thread_context(&self, event: &MessageEvent) {
        let subject = event
            .raw_message
            .as_ref()
            .and_then(|raw| raw.get("subject"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let message_id = event.message_id.clone().unwrap_or_default();
        let key = event.source.chat_id.to_ascii_lowercase();
        self.thread_context_lock().insert(
            key,
            ThreadContext {
                subject,
                message_id,
            },
        );
    }

    fn thread_context_lock(&self) -> MutexGuard<'_, HashMap<String, ThreadContext>> {
        lock_or_recover(&self.thread_context)
    }

    /// The opening SMTP session: greeting, `EHLO`, and `AUTH LOGIN` when credentials are set.
    async fn smtp_handshake(&self) -> Result<(), String> {
        let greeting = read_reply(&self.smtp).await?;
        if greeting.code != SMTP_READY {
            return Err(format!(
                "smtp server greeted with {} instead of {SMTP_READY}",
                greeting.code
            ));
        }
        self.expect_reply("EHLO vikram", "EHLO vikram", &[SMTP_OK])
            .await?;
        let (Some(username), Some(password)) = (self.username.as_deref(), self.password.as_deref())
        else {
            return Ok(());
        };
        self.expect_reply("AUTH LOGIN", "AUTH LOGIN", &[SMTP_AUTH_CHALLENGE])
            .await?;
        self.expect_reply(
            "AUTH LOGIN username",
            &base64_encode(username.as_bytes()),
            &[SMTP_AUTH_CHALLENGE],
        )
        .await?;
        // A wrong password is reported in the reply, never in the step name we return.
        self.expect_reply(
            "AUTH LOGIN password",
            &base64_encode(password.as_bytes()),
            &[SMTP_AUTH_OK],
        )
        .await
        .map(|_| ())
    }

    /// Send one command line and require one of `expected`, with the server's text on failure.
    ///
    /// `label` names the step in error messages and must never carry credentials: the two
    /// `AUTH LOGIN` lines pass their base64 value as `command` but a plain step name as `label`.
    async fn expect_reply(
        &self,
        label: &str,
        command: &str,
        expected: &[u16],
    ) -> Result<Reply, String> {
        if let Err(err) = self.smtp.send_line(command).await {
            return Err(format!("smtp transport error while sending {label}: {err}"));
        }
        let reply = read_reply(&self.smtp).await?;
        if expected.contains(&reply.code) {
            return Ok(reply);
        }
        Err(refusal_message(label, &reply))
    }

    /// Send one command line and classify its reply for [`send`](PlatformAdapter::send).
    ///
    /// `None` = accepted; `Some(failure)` = a ready-to-return classified `SendResult`. The label
    /// is the command itself: no credential ever travels through this path.
    async fn smtp_expect(&self, command: &str, expected: &[u16]) -> Option<SendResult> {
        if let Err(err) = self.smtp.send_line(command).await {
            return Some(transient_failure(command, &err.to_string()));
        }
        match read_reply(&self.smtp).await {
            Ok(reply) if expected.contains(&reply.code) => None,
            Ok(reply) => Some(refusal(command, &reply)),
            Err(err) => Some(transient_failure(command, &err)),
        }
    }

    /// Submit one message body over the already-open SMTP session.
    ///
    /// Runs `MAIL FROM`, `RCPT TO`, `DATA`, writes `lines` (header block, blank line, dot-stuffed
    /// body, `.`) and returns the reply that accepted the message, or the classified
    /// [`SendResult`] that refused it. Nothing is written when the sender or the recipient is
    /// refused: the sequence stops at the first refusal exactly as RFC 5321 requires. The failure
    /// is boxed so the success path never pays for [`SendResult`]'s size (clippy
    /// `result_large_err`).
    async fn submit(&self, recipient: &str, lines: &[String]) -> Result<Reply, Box<SendResult>> {
        let mail_from = format!("MAIL FROM:<{}>", self.from);
        if let Some(failure) = self.smtp_expect(&mail_from, &[SMTP_OK]).await {
            return Err(Box::new(failure));
        }
        let rcpt_to = format!("RCPT TO:<{recipient}>");
        if let Some(failure) = self
            .smtp_expect(&rcpt_to, &[SMTP_OK, SMTP_RCPT_FORWARD])
            .await
        {
            return Err(Box::new(failure));
        }
        if let Some(failure) = self.smtp_expect("DATA", &[SMTP_START_INPUT]).await {
            return Err(Box::new(failure));
        }

        for line in lines {
            if let Err(err) = self.smtp.send_line(line).await {
                return Err(Box::new(transient_failure(
                    "message body",
                    &err.to_string(),
                )));
            }
        }
        match read_reply(&self.smtp).await {
            Ok(reply) if reply.code == SMTP_OK => Ok(reply),
            Ok(reply) => Err(Box::new(refusal("message body", &reply))),
            Err(err) => Err(Box::new(transient_failure("message body", &err))),
        }
    }

    /// Log in and select the mailbox, once per session.
    async fn imap_login(&self, imap: &SharedLineSocket) -> Result<(), String> {
        let (Some(username), Some(password)) = (self.username.as_deref(), self.password.as_deref())
        else {
            return Err(
                "imap polling needs credentials; build the adapter with with_credentials"
                    .to_string(),
            );
        };
        let command = format!(
            "LOGIN {} {}",
            quote_string(username),
            quote_string(password)
        );
        imap_expect_ok(imap, "a1", "LOGIN", &command).await?;
        let command = format!("SELECT {}", quote_string(&self.mailbox));
        imap_expect_ok(imap, "a2", "SELECT", &command).await?;
        Ok(())
    }

    /// Next `vikram-{n}` id. SMTP reports none, so local uniqueness is the best available claim.
    fn next_message_id(&self) -> String {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("vikram-{counter}")
    }

    /// A fresh RFC 5322 `Message-ID` header value for the configured sender's domain.
    fn next_header_message_id(&self) -> String {
        static HEADER_COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = HEADER_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        format!(
            "<vikram-{nanos:x}-{sequence}@{}>",
            message_id_domain(&self.from)
        )
    }

    /// Build the shared RFC 5322 envelope for a reply to `recipient`.
    fn build_envelope(&self, recipient: &str, reply_to: Option<&str>) -> OutboundEnvelope {
        let key = recipient.trim().to_ascii_lowercase();
        let context = self.thread_context_lock().get(&key).cloned();
        let subject = match context
            .as_ref()
            .map(|ctx| ctx.subject.trim())
            .filter(|subject| !subject.is_empty())
        {
            Some(subject) => {
                if subject.to_ascii_lowercase().starts_with("re:") {
                    subject.to_string()
                } else {
                    format!("Re: {subject}")
                }
            }
            None => "vikram".to_string(),
        };
        let parent_id = reply_to.and_then(thread_message_id).or_else(|| {
            context
                .as_ref()
                .and_then(|ctx| thread_message_id(&ctx.message_id))
        });
        OutboundEnvelope {
            from: self.from.clone(),
            to: recipient.to_string(),
            subject,
            parent_id,
            date: rfc5322_date(SystemTime::now()),
            message_id: self.next_header_message_id(),
        }
    }
}

#[async_trait]
impl PlatformAdapter for EmailAdapter {
    /// Open the SMTP session and, when configured, log in and select the IMAP mailbox.
    ///
    /// `is_reconnect` changes nothing: the adapter keeps no server-side queue, so a reconnect is
    /// the same handshake as a first connect.
    async fn connect(&mut self, _is_reconnect: bool) -> bool {
        if self.smtp_handshake().await.is_err() {
            return false;
        }
        if let Some(imap) = self.imap.clone()
            && !self.imap_ready.load(Ordering::SeqCst)
        {
            if self.imap_login(&imap).await.is_err() {
                return false;
            }
            self.imap_ready.store(true, Ordering::SeqCst);
        }
        true
    }

    /// Best effort: close the SMTP session politely and drop the cached IMAP login.
    ///
    /// The sockets themselves belong to the host, which closes them.
    async fn disconnect(&mut self) {
        let _ = self.smtp.send_line("QUIT").await;
        self.imap_ready.store(false, Ordering::SeqCst);
    }

    /// Submit `content` as one plain-text RFC 5322 message.
    ///
    /// Blank content and a blank recipient are rejected as `bad_format` without a single byte on
    /// the wire. A `5xx` refusal is `bad_format` (permanent), a `4xx` refusal or a transport error
    /// is `transient` and retryable. `reply_to` adds `In-Reply-To` / `References`; the shared
    /// builder adds `From`/`To`/`Subject`/`Date`/`Message-ID`/`MIME-Version`.
    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        _metadata: Option<Value>,
    ) -> SendResult {
        if content.trim().is_empty() {
            return SendResult::failed("email send skipped: content is empty", Some("bad_format"));
        }
        let recipient = chat_id.trim();
        if recipient.is_empty() || recipient.contains(['\r', '\n']) {
            return SendResult::failed(
                "email send skipped: invalid or empty recipient address",
                Some("bad_format"),
            );
        }

        let envelope = self.build_envelope(recipient, reply_to);
        let lines = plain_message_lines(&envelope, content);
        match self.submit(recipient, &lines).await {
            Ok(_) => SendResult::ok(self.next_message_id()),
            Err(failure) => *failure,
        }
    }

    /// `{name: chat_id, chat_type: "dm"}` — an address is its own display name and every
    /// conversation is a DM. No traffic, so this cannot fail.
    async fn get_chat_info(&self, chat_id: &str) -> ChatInfo {
        ChatInfo {
            name: chat_id.to_string(),
            chat_type: "dm".to_string(),
        }
    }

    /// Attachments are implemented: one `multipart/mixed` message per call.
    fn supports_media(&self) -> bool {
        true
    }

    /// Submit one attachment as a `multipart/mixed` MIME message.
    ///
    /// The message mirrors the reference's shape (`_new_reply` + `_attach_file`): shared RFC 5322
    /// envelope headers (`From`, `To`, `Subject`, optional `In-Reply-To` / `References`, `Date`,
    /// `Message-ID`, `MIME-Version: 1.0`), `Content-Type: multipart/mixed; boundary=…`, a
    /// `text/plain; charset=utf-8` part whose body is the caption — or, when the caption is blank,
    /// a line naming the attachment — then one base64 attachment part wrapped at
    /// [`BASE64_LINE_CHARS`] with `Content-Disposition: attachment; filename=…`.
    ///
    /// [`MediaSource::Url`] degrades to a link in a plain-text message (the reference links URL
    /// images instead of downloading them), honoring `reply_to` through the same builder.
    /// Acceptance follows SMTP: only a `250` after `DATA` is success, reported with the queue id
    /// that reply names when it names one; `5xx` is `bad_format`, `4xx` is `transient`, socket
    /// errors are `transient`.
    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        let recipient = chat_id.trim();
        if recipient.is_empty() || recipient.contains(['\r', '\n']) {
            return SendResult::failed(
                "email media send skipped: invalid or empty recipient address",
                Some("bad_format"),
            );
        }
        let bytes = match &media.source {
            MediaSource::Bytes(bytes) => bytes,
            MediaSource::Url(url) => {
                let url = url.trim();
                if url.is_empty() {
                    return SendResult::failed(
                        "email media send skipped: empty media URL",
                        Some("bad_format"),
                    );
                }
                let label = match media.kind {
                    MediaKind::Image => "Image",
                    MediaKind::Video => "Video",
                    MediaKind::Audio => "Audio",
                    MediaKind::Document => "File",
                };
                let body = match media
                    .caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                {
                    Some(caption) => format!("{caption}\n\n{label}: {url}"),
                    None => format!("{label}: {url}"),
                };
                return self.send(recipient, &body, reply_to, None).await;
            }
        };
        if bytes.is_empty() {
            return SendResult::failed(
                "email media send skipped: attachment bytes are empty",
                Some("bad_format"),
            );
        }

        let (default_filename, default_mime) = default_media_attachment(media.kind);
        let filename = attachment_filename(media.filename.as_deref(), default_filename);
        let mime = attachment_mime(media.mime.as_deref(), default_mime);
        let body = media_body(media, &filename, &mime);
        let boundary = multipart_boundary(&body, bytes);
        let envelope = self.build_envelope(recipient, reply_to);
        let lines = multipart_message_lines(&boundary, &envelope, &body, &filename, &mime, bytes);

        match self.submit(recipient, &lines).await {
            Ok(reply) => {
                let queue_id = queue_id_from_reply(&reply.text);
                let message_id = match queue_id.clone() {
                    Some(queue_id) => queue_id,
                    None => self.next_message_id(),
                };
                let mut result = SendResult::ok(message_id);
                // The server's own wording stays visible: a caller can see which id is a queue id
                // and which is the local fallback.
                result.raw_response = Some(serde_json::json!({
                    "smtp_reply": reply.text,
                    "queue_id": queue_id,
                }));
                result
            }
            Err(failure) => *failure,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// SMTP wire helpers
// ---------------------------------------------------------------------------------------------

/// One parsed SMTP reply: the status code and the text of every line, folded with `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reply {
    code: u16,
    text: String,
}

/// Read one complete SMTP reply, folding `NNN-` continuations until the terminating `NNN ` line.
///
/// The code of the first line wins (RFC 5321 requires every line to repeat it). A stream that
/// ends before the terminator, or a line that is not a status line, is an `Err`.
async fn read_reply(socket: &SharedLineSocket) -> Result<Reply, String> {
    let mut code: Option<u16> = None;
    let mut texts: Vec<String> = Vec::new();
    loop {
        let Some(line) = socket
            .next_line()
            .await
            .map_err(|err| format!("smtp transport error while reading a reply: {err}"))?
        else {
            return Err("smtp connection closed while waiting for a reply".to_string());
        };
        let (line_code, text, more) = parse_reply_line(&line)?;
        code.get_or_insert(line_code);
        if !text.is_empty() {
            texts.push(text);
        }
        if !more {
            return Ok(Reply {
                code: code.unwrap_or(line_code),
                text: texts.join("\n"),
            });
        }
    }
}

/// Split one SMTP reply line into `(code, text, more_lines_follow)`.
fn parse_reply_line(line: &str) -> Result<(u16, String, bool), String> {
    let mut chars = line.chars();
    let mut digits = String::with_capacity(3);
    for _ in 0..3 {
        match chars.next() {
            Some(digit) if digit.is_ascii_digit() => digits.push(digit),
            _ => {
                return Err(format!(
                    "smtp reply line is not a status line: {}",
                    shortened(line, REPLY_PREVIEW_CHARS)
                ));
            }
        }
    }
    let code = digits
        .parse::<u16>()
        .map_err(|_| format!("smtp reply code is not a number: {digits}"))?;
    let (more, text) = match chars.next() {
        Some('-') => (true, chars.as_str()),
        Some(' ') => (false, chars.as_str()),
        // A bare code, or an unexpected separator: treat it as the last line.
        _ => (false, chars.as_str()),
    };
    Ok((code, text.to_string(), more))
}

/// Human-readable form of a refusal, used where a bare `Result` err is enough.
fn refusal_message(command: &str, reply: &Reply) -> String {
    let detail = shortened(&reply.text, REPLY_PREVIEW_CHARS);
    if detail.is_empty() {
        format!("smtp {command} was refused with status {}", reply.code)
    } else {
        format!(
            "smtp {command} was refused with status {}: {detail}",
            reply.code
        )
    }
}

/// Classify a refusal: `5xx` is permanent (`bad_format`), `4xx` is temporary and retryable.
fn refusal(command: &str, reply: &Reply) -> SendResult {
    let message = refusal_message(command, reply);
    match reply.code {
        500..=599 => SendResult::failed(message, Some("bad_format")),
        400..=499 => SendResult::failed(message, Some("transient")).retryable(None),
        _ => SendResult::failed(message, Some("unknown")),
    }
}

/// A transport-level failure: always retryable.
fn transient_failure(command: &str, detail: &str) -> SendResult {
    SendResult::failed(
        format!("smtp transport error during {command}: {detail}"),
        Some("transient"),
    )
    .retryable(None)
}

/// The shared RFC 5322 envelope of one outbound message.
struct OutboundEnvelope {
    from: String,
    to: String,
    subject: String,
    parent_id: Option<String>,
    date: String,
    message_id: String,
}

impl OutboundEnvelope {
    /// Top-level header lines shared by the plain-text and multipart paths.
    fn header_lines(&self) -> Vec<String> {
        let mut headers = vec![
            format!("From: {}", sanitize_header_value(&self.from)),
            format!("To: {}", sanitize_header_value(&self.to)),
            format!("Subject: {}", sanitize_header_value(&self.subject)),
        ];
        if let Some(parent_id) = self.parent_id.as_deref() {
            headers.push(format!("In-Reply-To: {parent_id}"));
            headers.push(format!("References: {parent_id}"));
        }
        headers.push(format!("Date: {}", self.date));
        headers.push(format!("Message-ID: {}", self.message_id));
        headers.push("MIME-Version: 1.0".to_string());
        headers
    }
}

/// Strip CR/LF and other controls from a top-level header value so caller data cannot inject one.
fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_string()
}

/// The domain used in generated `Message-ID`s, `localhost` when the sender has none.
fn message_id_domain(from: &str) -> String {
    let domain = from
        .rsplit_once('@')
        .map(|(_, domain)| domain.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !domain.is_empty()
        && domain.len() <= 255
        && domain
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        domain
    } else {
        "localhost".to_string()
    }
}

/// RFC 5322 `Date` header value for `time`, in UTC (`Mon, 1 Jan 2024 00:00:00 +0000`).
fn rfc5322_date(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let weekday = ((days + 4).rem_euclid(7)) as usize;
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month_name = MONTHS
        .get((month.saturating_sub(1)) as usize)
        .copied()
        .unwrap_or("Jan");
    format!(
        "{}, {day} {month_name} {year} {hour:02}:{minute:02}:{second:02} +0000",
        WEEKDAYS[weekday]
    )
}

/// Gregorian `(year, month, day)` from days since the Unix epoch (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// The DATA payload of a plain-text RFC 5322 message: shared headers, the blank separator, the
/// dot-stuffed content, `.`.
fn plain_message_lines(envelope: &OutboundEnvelope, content: &str) -> Vec<String> {
    let mut headers = envelope.header_lines();
    headers.push("Content-Type: text/plain; charset=utf-8".to_string());
    let body: Vec<String> = content.lines().map(str::to_string).collect();
    envelope_lines(&headers, &body)
}

/// A DATA payload: header lines, the blank separator, the dot-stuffed body lines, `.`.
///
/// A body line that starts with `.` gets one more `.` (RFC 5321 §4.5.2) so it cannot be mistaken
/// for the end-of-data terminator. The rule is applied to every line of the body, which is what
/// makes it safe for MIME payloads too: a caption line is stuffed exactly like a plain-text `send`.
fn envelope_lines(headers: &[String], body: &[String]) -> Vec<String> {
    let mut lines = Vec::with_capacity(headers.len() + body.len() + 2);
    lines.extend(headers.iter().cloned());
    lines.push(String::new());
    for line in body {
        if line.starts_with('.') {
            lines.push(format!(".{line}"));
        } else {
            lines.push(line.clone());
        }
    }
    lines.push(".".to_string());
    lines
}

// ---------------------------------------------------------------------------------------------
// Outbound MIME helpers
// ---------------------------------------------------------------------------------------------

/// The `(filename, mime)` an attachment gets when the caller supplied neither.
///
/// Deliberately the same table the Discord uploader uses, so one `OutboundMedia` reads the same on
/// every adapter that can attach it.
fn default_media_attachment(kind: MediaKind) -> (&'static str, &'static str) {
    match kind {
        MediaKind::Image => ("image.png", "image/png"),
        MediaKind::Video => ("video.mp4", "video/mp4"),
        MediaKind::Audio => ("audio.mp3", "audio/mpeg"),
        MediaKind::Document => ("attachment.bin", "application/octet-stream"),
    }
}

/// The filename a `Content-Disposition` parameter may carry.
///
/// The last path component of `raw` (an absolute path is not a filename), with quotes,
/// backslashes and control characters dropped — a raw CR/LF would end the header line and let a
/// caller inject headers — cut to [`MAX_FILENAME_CHARS`]. An absent or unusable name becomes
/// `default`.
fn attachment_filename(raw: Option<&str>, default: &'static str) -> String {
    let basename = raw
        .and_then(|value| value.rsplit(['/', '\\']).next())
        .unwrap_or_default();
    let cleaned: String = basename
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '"' | '\\'))
        .take(MAX_FILENAME_CHARS)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        default.to_string()
    } else {
        cleaned.to_string()
    }
}

/// The MIME type an attachment part may carry: `raw` when it is a plausible `type/subtype` of
/// token characters (no whitespace, no parameters — a `; charset=…` would break the header), else
/// `default`.
fn attachment_mime(raw: Option<&str>, default: &'static str) -> String {
    raw.map(str::trim)
        .filter(|value| {
            value.len() <= MAX_MIME_CHARS
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '+' | '.'))
        })
        .filter(|value| {
            value
                .split_once('/')
                .is_some_and(|(kind, subtype)| !kind.is_empty() && !subtype.is_empty())
        })
        .unwrap_or(default)
        .to_string()
}

/// The `text/plain` body of a media message: the caption when it carries words, else a line
/// naming what was attached.
///
/// The fallback keeps the mandatory text part truthful instead of shipping a blank body: hermes
/// attaches a text part to every media mail (`attach_empty_body`, adapter.py:875), so the message
/// still says what arrived.
fn media_body(media: &OutboundMedia, filename: &str, mime: &str) -> String {
    match media
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|caption| !caption.is_empty())
    {
        Some(caption) => caption.to_string(),
        None => format!("Attached file: {filename} ({mime})"),
    }
}

/// `reply_to` as a message-id header value, or `None` when it names nothing.
///
/// Whitespace — CR and LF above all, since either would end the header line and let a caller
/// inject headers — is dropped rather than kept: a message id is one token, so anything that would
/// split or terminate the header cannot be part of it. A bare id gains the angle brackets RFC 5322
/// requires; `<m1@example.com>` stays as it is.
fn thread_message_id(reply_to: &str) -> Option<String> {
    let cleaned: String = reply_to.chars().filter(|ch| !ch.is_whitespace()).collect();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() > 2 && cleaned.starts_with('<') && cleaned.ends_with('>') {
        Some(cleaned)
    } else {
        Some(format!("<{cleaned}>"))
    }
}

/// A fresh `multipart/mixed` boundary for one message.
///
/// The delimiter must not occur inside any part, so it mixes the clock with a process counter
/// rather than being a constant, and is regenerated while it still collides with the caption or
/// the attachment's base64 (base64 output can never contain `-`, so only the caption can collide;
/// nine successive 47-character collisions would need a caption holding all nine tokens). The
/// token is 47 characters, inside RFC 2046's 70-character limit.
fn multipart_boundary(text_body: &str, data: &[u8]) -> String {
    let encoded = base64_encode(data);
    for _ in 0..9 {
        let candidate = fresh_boundary();
        if !text_body.contains(&candidate) && !encoded.contains(&candidate) {
            return candidate;
        }
    }
    fresh_boundary()
}

/// One boundary candidate: `----VIKRAMMediaBoundary{nanos}{counter}`, always the same length.
///
/// The clock read cannot fail a send: an unavailable or pre-epoch system clock contributes a zero
/// nonce and the process-wide counter still makes the token unique.
fn fresh_boundary() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        "----VIKRAMMediaBoundary{nanos:016x}{:08x}",
        seq & 0xffff_ffff
    )
}

/// `data` as base64 lines of at most [`BASE64_LINE_CHARS`] characters (RFC 2045 §2.7).
fn base64_lines(data: &[u8]) -> Vec<String> {
    let encoded = base64_encode(data);
    encoded
        .as_bytes()
        .chunks(BASE64_LINE_CHARS)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect()
}

/// The DATA payload lines of a one-attachment `multipart/mixed` message.
///
/// Shape: the shared RFC 5322 envelope headers, a `text/plain` part carrying `text_body`, then one
/// base64 attachment part, closed by the `--boundary--` delimiter. `MIME-Version` appears once, at
/// the top, as RFC 2045 requires.
fn multipart_message_lines(
    boundary: &str,
    envelope: &OutboundEnvelope,
    text_body: &str,
    filename: &str,
    mime: &str,
    data: &[u8],
) -> Vec<String> {
    let mut headers = envelope.header_lines();
    headers.push(format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\""
    ));

    let mut body: Vec<String> = Vec::with_capacity(text_body.lines().count() + data.len() / 57 + 9);
    // Part 1: the caption/body, as raw UTF-8 text (this port has no quoted-printable).
    body.push(format!("--{boundary}"));
    body.push("Content-Type: text/plain; charset=utf-8".to_string());
    body.push("Content-Transfer-Encoding: 8bit".to_string());
    body.push(String::new());
    body.extend(text_body.lines().map(str::to_string));
    // Part 2: the attachment itself.
    body.push(format!("--{boundary}"));
    body.push(format!("Content-Type: {mime}"));
    body.push("Content-Transfer-Encoding: base64".to_string());
    body.push(format!(
        "Content-Disposition: attachment; filename=\"{filename}\""
    ));
    body.push(String::new());
    body.extend(base64_lines(data));
    body.push(format!("--{boundary}--"));

    envelope_lines(&headers, &body)
}

/// The queue id a `250` reply names, else `None`.
///
/// Postfix (`250 2.0.0 Ok: queued as 4Wxyz123`) and Exim (`250 OK id=1abcd-000`) are the two
/// spellings MTAs use. The value is taken from the accepted reply only: an id is never invented,
/// so a reply that names none leaves the caller with the local `vikram-{n}` fallback.
fn queue_id_from_reply(text: &str) -> Option<String> {
    let lowered = text.to_ascii_lowercase();
    for marker in ["queued as ", "id="] {
        let Some(start) = lowered.find(marker) else {
            continue;
        };
        let Some(rest) = text.get(start + marker.len()..) else {
            continue;
        };
        let Some(token) = rest.split_whitespace().next() else {
            continue;
        };
        let token = token.trim_matches(|ch: char| matches!(ch, ',' | ';' | '.' | ')' | ']' | '"'));
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// IMAP wire helpers
// ---------------------------------------------------------------------------------------------

/// A tagged IMAP reply: every line read while waiting (untagged ones included), the status word
/// (`OK` / `NO` / `BAD`, uppercased) and the text after it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImapReply {
    lines: Vec<String>,
    status: String,
    text: String,
}

/// Send `{tag} {command}` and require an `OK` status.
///
/// `label` names the command in error messages and must never contain credentials.
async fn imap_expect_ok(
    imap: &SharedLineSocket,
    tag: &str,
    label: &str,
    command: &str,
) -> Result<ImapReply, String> {
    imap.send_line(&format!("{tag} {command}"))
        .await
        .map_err(|err| format!("imap transport error during {label}: {err}"))?;
    let reply = imap_await_tag(imap, tag, label).await?;
    if reply.status == "OK" {
        Ok(reply)
    } else {
        Err(format!(
            "imap {label} failed: {} {}",
            reply.status,
            shortened(&reply.text, REPLY_PREVIEW_CHARS)
        ))
    }
}

/// Read lines until the one tagged `{tag}`, keeping every untagged line seen on the way.
async fn imap_await_tag(
    imap: &SharedLineSocket,
    tag: &str,
    label: &str,
) -> Result<ImapReply, String> {
    let mut lines: Vec<String> = Vec::new();
    loop {
        let Some(line) = imap
            .next_line()
            .await
            .map_err(|err| format!("imap transport error during {label}: {err}"))?
        else {
            return Err(format!("imap connection closed while waiting for {label}"));
        };
        lines.push(line.clone());
        let Some(rest) = strip_tag(&line, tag) else {
            continue;
        };
        let mut parts = rest.splitn(2, char::is_whitespace);
        let status = parts.next().unwrap_or_default().to_uppercase();
        let text = parts.next().unwrap_or_default().trim().to_string();
        if status.is_empty() {
            return Err(format!(
                "imap reply to {label} carried no status: {}",
                shortened(&line, REPLY_PREVIEW_CHARS)
            ));
        }
        return Ok(ImapReply {
            lines,
            status,
            text,
        });
    }
}

/// `Some(rest)` when `line` is tagged `{tag}` (a tag is followed by a space or ends the line).
fn strip_tag<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(tag)?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.starts_with(' ').then(|| rest.trim_start())
}

/// Fetch one message body with `UID FETCH … (BODY.PEEK[])` and return its literal.
///
/// A `BODY[] {len}` header announces exactly `len` octets on the wire; this reads transport lines
/// until that many octets are reassembled (restoring CRLF line endings the line socket stripped),
/// bounded by [`MAX_INBOUND_MESSAGE_BYTES`]. The older scripted shape without `{len}` is accepted
/// as one line for compatibility.
async fn imap_fetch(imap: &SharedLineSocket, tag: &str, uid: u32) -> Result<String, String> {
    imap.send_line(&format!("{tag} UID FETCH {uid} (BODY.PEEK[])"))
        .await
        .map_err(|err| format!("imap transport error during UID FETCH {uid}: {err}"))?;
    let mut literal: Option<String> = None;
    loop {
        let Some(line) = imap
            .next_line()
            .await
            .map_err(|err| format!("imap transport error during UID FETCH {uid}: {err}"))?
        else {
            return Err(format!(
                "imap connection closed while waiting for UID FETCH {uid}"
            ));
        };
        if let Some(rest) = strip_tag(&line, tag) {
            let status = rest
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_uppercase();
            if status != "OK" {
                return Err(format!(
                    "imap UID FETCH {uid} failed: {} {}",
                    status,
                    shortened(&line, REPLY_PREVIEW_CHARS)
                ));
            }
            return literal
                .ok_or_else(|| format!("imap UID FETCH {uid} answered without a BODY[] literal"));
        }
        if is_fetch_literal_header(&line) {
            literal = Some(match parse_literal_size(&line) {
                Some(len) => {
                    if len > MAX_INBOUND_MESSAGE_BYTES {
                        return Err(format!(
                            "imap UID FETCH {uid} literal is {len} bytes, above the \
                             {MAX_INBOUND_MESSAGE_BYTES}-byte cap"
                        ));
                    }
                    read_imap_literal(imap, uid, len).await?
                }
                None => {
                    let next = imap.next_line().await.map_err(|err| {
                        format!("imap transport error during UID FETCH {uid}: {err}")
                    })?;
                    let payload = next.ok_or_else(|| {
                        format!("imap connection closed inside the literal of UID FETCH {uid}")
                    })?;
                    if payload.len() > MAX_INBOUND_MESSAGE_BYTES {
                        return Err(format!(
                            "imap UID FETCH {uid} literal is {} bytes, above the \
                             {MAX_INBOUND_MESSAGE_BYTES}-byte cap",
                            payload.len()
                        ));
                    }
                    payload
                }
            });
        }
    }
}

/// Parse the `{len}` (or `{len+}`) literal announcement from a FETCH response line.
fn parse_literal_size(line: &str) -> Option<usize> {
    let close = line.rfind('}')?;
    let open = line.get(..close)?.rfind('{')?;
    let inner = line.get(open + 1..close)?.trim().trim_end_matches('+');
    inner.parse::<usize>().ok()
}

/// Read exactly `len` octets of an IMAP literal across the transport's lines.
///
/// `LineSocket::next_line` strips each line terminator, so a full continuation line contributes
/// its bytes plus the CRLF that terminated it on the wire; the final line may share the wire with
/// the closing `)` and is truncated to the announced byte count.
async fn read_imap_literal(
    imap: &SharedLineSocket,
    uid: u32,
    len: usize,
) -> Result<String, String> {
    if len == 0 {
        return Ok(String::new());
    }
    let mut bytes: Vec<u8> = Vec::with_capacity(len.min(64 * 1024));
    while bytes.len() < len {
        let Some(line) = imap
            .next_line()
            .await
            .map_err(|err| format!("imap transport error during UID FETCH {uid}: {err}"))?
        else {
            return Err(format!(
                "imap connection closed inside the literal of UID FETCH {uid}"
            ));
        };
        let chunk = line.into_bytes();
        let remaining = len - bytes.len();
        if chunk.len() + 2 <= remaining {
            bytes.extend_from_slice(&chunk);
            bytes.extend_from_slice(b"\r\n");
        } else if chunk.len() <= remaining {
            bytes.extend_from_slice(&chunk);
            // A single trailing LF byte the line socket stripped.
            if remaining - chunk.len() == 1 {
                bytes.push(b'\n');
            }
        } else {
            bytes.extend_from_slice(&chunk[..remaining]);
        }
    }
    bytes.truncate(len);
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Is this the untagged `* n FETCH (… BODY[] {len}` line whose next line is the literal?
fn is_fetch_literal_header(line: &str) -> bool {
    line.starts_with("* ")
        && line.contains("BODY[")
        && line
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("FETCH"))
}

/// Uids from `* SEARCH 1 2 3` (the untagged line of a `UID SEARCH UNSEEN` reply), de-duplicated.
fn parse_search_uids(lines: &[String]) -> Vec<u32> {
    let mut uids: Vec<u32> = Vec::new();
    for line in lines {
        let Some(rest) = line.strip_prefix("* ") else {
            continue;
        };
        let rest = rest.trim_start();
        if !rest
            .get(..6)
            .is_some_and(|keyword| keyword.eq_ignore_ascii_case("SEARCH"))
        {
            continue;
        }
        for token in rest.get(6..).unwrap_or_default().split_whitespace() {
            if let Ok(uid) = token.parse::<u32>()
                && !uids.contains(&uid)
            {
                uids.push(uid);
            }
        }
    }
    uids
}

/// Sender authentication is fail-closed unless the operator explicitly opts out.
fn default_require_authenticated_sender() -> bool {
    let truthy = |value: &str| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    };
    if std::env::var("EMAIL_TRUST_FROM_HEADER")
        .map(|value| truthy(&value))
        .unwrap_or(false)
    {
        return false;
    }
    match std::env::var("EMAIL_REQUIRE_AUTHENTICATED_SENDER") {
        Ok(value) if !value.trim().is_empty() => truthy(&value),
        _ => true,
    }
}

/// Recover a poisoned lock instead of turning one panic into a permanently broken adapter.
fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Build the gateway event for one fetched message, or `None` when it must be dropped.
#[allow(clippy::too_many_arguments)]
fn parse_imap_message(
    uid: u32,
    literal: &str,
    own_address: &str,
    require_authenticated_sender: bool,
    authserv_id: Option<&str>,
) -> Option<MessageEvent> {
    let (header_block, raw_body) = split_headers(literal);
    let headers = parse_headers(header_block);

    let sender = sender_address(header(&headers, "From")?)?;
    if sender == own_address.trim().to_ascii_lowercase() {
        return None;
    }
    if is_automated_sender(&sender, &headers) {
        return None;
    }
    let sender_authenticated = authserv_id
        .map(|authserv_id| verify_sender_authentication(&headers, &sender, authserv_id))
        .unwrap_or(false);
    if require_authenticated_sender && !sender_authenticated {
        return None;
    }

    let raw_subject = header(&headers, "Subject").unwrap_or("(no subject)");
    let subject = decode_header_value(raw_subject);
    let date = header(&headers, "Date").unwrap_or_default();
    let in_reply_to = header(&headers, "In-Reply-To")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let message_id = header(&headers, "Message-ID")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("<uid-{uid}@local>"));

    let mut plain = None;
    let mut html = None;
    let mut attachments: Vec<MimeAttachment> = Vec::new();
    let mut parts_seen = 0usize;
    let root_headers = headers.clone();
    collect_mime_part(
        &root_headers,
        raw_body,
        0,
        &mut parts_seen,
        &mut plain,
        &mut html,
        &mut attachments,
    );
    let mut body = plain
        .filter(|text| !text.trim().is_empty())
        .or_else(|| html.map(|text| strip_html(&text)))
        .unwrap_or_default()
        .trim()
        .to_string();

    let text = if subject.is_empty() || subject.starts_with("Re:") {
        body.clone()
    } else {
        format!("[Subject: {subject}]\n\n{body}")
    };
    if text.trim().is_empty() {
        body = "(empty email)".to_string();
    }
    let final_text = if text.trim().is_empty() { body } else { text };

    let sender_name = display_name(header(&headers, "From").unwrap_or_default(), &sender);
    let mut media_urls = Vec::new();
    let mut media_types = Vec::new();
    let mut media_filenames = Vec::new();
    for attachment in attachments {
        if let Some(path) = cache_email_attachment(&attachment.filename, &attachment.bytes) {
            media_urls.push(path);
            media_types.push(attachment.content_type);
            media_filenames.push(attachment.filename);
        }
    }
    let message_type = if media_urls.iter().zip(media_types.iter()).any(|(_, mime)| {
        !(mime.starts_with("image/") || media_types.iter().any(|mime| mime.starts_with("image/")))
    }) {
        MessageType::Document
    } else if media_types.iter().any(|mime| mime.starts_with("image/")) {
        MessageType::Photo
    } else {
        MessageType::Text
    };

    let mut source = SessionSource::new(email_platform(), sender.clone());
    source.chat_name = Some(sender_name.clone());
    source.chat_type = "dm".to_string();
    source.user_id = Some(sender.clone());
    source.user_name = Some(sender_name.clone());
    source.message_id = Some(message_id.clone());

    let mut event = MessageEvent::new(final_text, source);
    event.message_type = message_type;
    event.user_id = Some(sender.clone());
    event.user_name = Some(sender_name);
    event.message_id = Some(message_id);
    event.reply_to_message_id = in_reply_to;
    event.media_urls = media_urls;
    event.media_types = media_types;
    event.media_filenames = media_filenames;
    event.metadata.insert(
        "sender_authenticated".to_string(),
        serde_json::Value::Bool(sender_authenticated),
    );
    event.raw_message = Some(serde_json::json!({
        "uid": uid,
        "date": date,
        "subject": subject,
        "literal": literal,
    }));
    Some(event)
}

/// An attachment extracted from a MIME entity and cached to a local file.
struct MimeAttachment {
    filename: String,
    content_type: String,
    bytes: Vec<u8>,
}

/// True for bulk/automated senders: address markers or automated headers.
fn is_automated_sender(address: &str, headers: &[(String, String)]) -> bool {
    let lower = address.to_ascii_lowercase();
    if NOREPLY_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return true;
    }
    if let Some(value) = header(headers, "Auto-Submitted") {
        if !value.trim().eq_ignore_ascii_case("no") {
            return true;
        }
    }
    if let Some(value) = header(headers, "Precedence") {
        if matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "bulk" | "list" | "junk"
        ) {
            return true;
        }
    }
    for name in ["X-Auto-Response-Suppress", "List-Unsubscribe"] {
        if header(headers, name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Verify `From:` against the receiving MTA's topmost `Authentication-Results` header, pinned to
/// `authserv_id`. Accepts DMARC pass, aligned SPF pass, or aligned DKIM pass; fails closed on
/// missing/untrusted headers, ambiguous DMARC/SPF, or domains that do not align.
fn verify_sender_authentication(
    headers: &[(String, String)],
    from_addr: &str,
    authserv_id: &str,
) -> bool {
    let from_domain = domain_of(from_addr);
    let pin = authserv_id.trim().to_ascii_lowercase();
    if from_domain.is_empty() || pin.is_empty() {
        return false;
    }
    let Some(raw) = header(headers, "Authentication-Results") else {
        return false;
    };
    let trusted = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(clauses) = split_auth_clauses(&trusted) else {
        return false;
    };
    if clauses
        .first()
        .map(|clause| clause.trim().to_ascii_lowercase())
        .as_deref()
        != Some(pin.as_str())
    {
        return false;
    }

    let mut dmarc = Vec::new();
    let mut spf = Vec::new();
    let mut dkim = Vec::new();
    for clause in clauses.iter().skip(1) {
        let trimmed = clause.trim_start();
        let Some((method, verdict)) = parse_auth_method(trimmed) else {
            continue;
        };
        let props = auth_properties(trimmed);
        let entry = (verdict, props);
        match method.as_str() {
            "dmarc" => dmarc.push(entry),
            "spf" => spf.push(entry),
            "dkim" => dkim.push(entry),
            _ => {}
        }
    }
    let aligned = |props: &[(String, String)], names: &[&str], required: bool| {
        let domains: Vec<String> = props
            .iter()
            .filter(|(name, _)| names.contains(&name.as_str()))
            .map(|(_, value)| domain_of(value))
            .collect();
        (bool::from(!domains.is_empty()) || !required)
            && domains
                .iter()
                .all(|domain| domains_aligned(domain, &from_domain))
    };

    if dmarc.len() > 1 {
        return false;
    }
    if dmarc
        .iter()
        .any(|(verdict, props)| verdict == "pass" && aligned(props, &["header.from"], false))
    {
        return true;
    }
    if spf.len() == 1 {
        let (verdict, props) = &spf[0];
        if verdict == "pass"
            && aligned(
                props,
                &["smtp.mailfrom", "smtp.from", "envelope-from"],
                true,
            )
        {
            return true;
        }
    }
    dkim.iter().any(|(verdict, props)| {
        if verdict != "pass" {
            return false;
        }
        let names: &[&str] = if props.iter().any(|(name, _)| name == "header.d") {
            &["header.d"]
        } else {
            &["header.from"]
        };
        aligned(props, names, true)
    })
}

/// Split an `Authentication-Results` value on `;` outside quotes and (nested) comments.
fn split_auth_clauses(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && (quoted || depth > 0) {
            if quoted && i + 1 < chars.len() {
                current.push(chars[i + 1]);
            }
            i += 2;
            continue;
        }
        if quoted {
            quoted = c != '"';
            current.push(c);
        } else if depth > 0 {
            if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
                if depth == 0 {
                    current.push(' ');
                }
            }
        } else if c == '(' {
            depth = 1;
        } else if c == '"' {
            quoted = true;
            current.push(c);
        } else if c == ')' {
            return None;
        } else if c == ';' {
            clauses.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
        i += 1;
    }
    if quoted || depth != 0 {
        return None;
    }
    clauses.push(current);
    Some(clauses)
}

fn parse_auth_method(clause: &str) -> Option<(String, String)> {
    let token: String = clause
        .chars()
        .take_while(|ch| !ch.is_whitespace() && *ch != ';')
        .collect();
    let (method, verdict) = token.split_once('=')?;
    let method = method.trim().to_ascii_lowercase();
    let verdict = verdict.trim().to_ascii_lowercase();
    matches!(method.as_str(), "dmarc" | "spf" | "dkim").then_some((method, verdict))
}

/// Extract `property=value` pairs from one comment-free clause, ignoring values inside quoted
/// strings so they cannot smuggle another property.
fn auth_properties(clause: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = clause.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if quoted {
            current.push(c);
            if c == '\\' && i + 1 < chars.len() {
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                quoted = false;
            }
        } else if c == '"' {
            quoted = true;
            current.push(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
        i += 1;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    let mut props = Vec::new();
    for token in tokens {
        let Some((name, value)) = token.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        if !matches!(
            name.as_str(),
            "header.from" | "header.d" | "smtp.mailfrom" | "smtp.from" | "envelope-from"
        ) {
            continue;
        }
        let value = value.trim().trim_matches('"').to_string();
        props.push((name, value));
    }
    props
}

/// Lowercased domain part of an address/property value, ASCII folding only.
fn domain_of(address: &str) -> String {
    let value = address.trim().trim_matches('"');
    value
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .unwrap_or(value)
        .trim()
        .chars()
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn domains_aligned(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('.').to_ascii_lowercase();
    let b = b.trim_end_matches('.').to_ascii_lowercase();
    !a.is_empty()
        && !b.is_empty()
        && (a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}")))
}

/// Decode RFC 2047 encoded words in a header into plain UTF-8, degrading malformed input.
fn decode_header_value(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find("=?") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let encoded = &after[..end];
        let decoded = encoded.splitn(3, '?').collect::<Vec<_>>();
        let parsed = if decoded.len() == 3 {
            let charset = decoded[0].trim();
            let encoding = decoded[1].trim().to_ascii_uppercase();
            let payload = decoded[2];
            let bytes = match encoding.as_str() {
                "B" => {
                    let compact: String =
                        payload.chars().filter(|ch| !ch.is_whitespace()).collect();
                    let padded = match compact.len() % 4 {
                        2 => format!("{compact}=="),
                        3 => format!("{compact}="),
                        _ => compact,
                    };
                    base64_decode(&padded).ok()
                }
                "Q" => {
                    let mut bytes = Vec::new();
                    let chars: Vec<char> = payload.chars().collect();
                    let mut idx = 0;
                    while idx < chars.len() {
                        match chars[idx] {
                            '_' => bytes.push(b' '),
                            '=' if idx + 2 < chars.len() => {
                                let hex: String = chars[idx + 1..=idx + 2].iter().collect();
                                if let Ok(value) = u8::from_str_radix(&hex, 16) {
                                    bytes.push(value);
                                    idx += 2;
                                } else {
                                    bytes.push(b'=');
                                }
                            }
                            ch => bytes.push(ch as u8),
                        }
                        idx += 1;
                    }
                    Some(bytes)
                }
                _ => None,
            };
            bytes.map(|bytes| decode_bytes(&bytes, charset))
        } else {
            None
        };
        match parsed {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + end + 2]),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn decode_bytes(bytes: &[u8], charset: &str) -> String {
    let label = charset.trim().trim_matches('"').to_ascii_lowercase();
    if matches!(
        label.as_str(),
        "latin-1" | "latin1" | "iso-8859-1" | "windows-1252" | "cp1252" | "ansi_x3.110-1983"
    ) {
        return bytes.iter().map(|&byte| byte as char).collect();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Decode a MIME entity's transfer encoding to raw bytes.
fn decode_transfer(body: &str, encoding: &str) -> Vec<u8> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let compact: String = body.chars().filter(|ch| !ch.is_whitespace()).collect();
            let padded = match compact.len() % 4 {
                0 => compact,
                2 => format!("{compact}=="),
                3 => format!("{compact}="),
                _ => return Vec::new(),
            };
            base64_decode(&padded).unwrap_or_default()
        }
        "quoted-printable" => {
            let bytes = body.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'=' {
                    if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                        i += 3;
                        continue;
                    }
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        i += 2;
                        continue;
                    }
                    if i + 2 < bytes.len() {
                        if let (Some(high), Some(low)) =
                            (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
                        {
                            out.push((high << 4) | low);
                            i += 3;
                            continue;
                        }
                    }
                    out.push(b'=');
                    i += 1;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            out
        }
        _ => body.as_bytes().to_vec(),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A header parameter, e.g. `boundary="x"` or `charset=utf-8`.
fn header_param(headers: &[(String, String)], header_name: &str, param: &str) -> Option<String> {
    let value = header(headers, header_name)?;
    let mut rest = value;
    // Skip the main value up to the first semicolon.
    rest = rest.split_once(';').map(|(_, tail)| tail)?;
    for segment in rest.split(';') {
        let Some((name, val)) = segment.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(param) {
            return Some(val.trim().trim_matches('"').trim().to_string());
        }
    }
    None
}

fn header_content_type(headers: &[(String, String)]) -> String {
    header(headers, "Content-Type")
        .unwrap_or("text/plain")
        .split(';')
        .next()
        .unwrap_or("text/plain")
        .trim()
        .to_ascii_lowercase()
}

fn mime_boundary<'a>(body: &'a str, boundary: &str) -> Vec<&'a str> {
    let marker = format!("--{boundary}");
    let mut parts = Vec::new();
    for segment in body.split(&marker).skip(1) {
        if segment.starts_with("--") {
            break;
        }
        let segment = segment
            .strip_prefix("\r\n")
            .or_else(|| segment.strip_prefix('\n'))
            .unwrap_or(segment);
        let segment = segment
            .strip_suffix("\r\n")
            .or_else(|| segment.strip_suffix('\n'))
            .unwrap_or(segment);
        parts.push(segment);
    }
    parts
}

/// Walk a MIME tree: capture the first plain/HTML body and cache attachment payloads.
#[allow(clippy::too_many_arguments)]
fn collect_mime_part(
    headers: &[(String, String)],
    body: &str,
    depth: usize,
    parts_seen: &mut usize,
    plain: &mut Option<String>,
    html: &mut Option<String>,
    attachments: &mut Vec<MimeAttachment>,
) {
    if *parts_seen >= MAX_MIME_PARTS {
        return;
    }
    *parts_seen += 1;
    let content_type = header_content_type(headers);
    if content_type.starts_with("multipart/") {
        if depth >= MAX_MIME_DEPTH {
            return;
        }
        let Some(boundary) = header_param(headers, "Content-Type", "boundary") else {
            return;
        };
        if boundary.is_empty() || boundary.len() > 200 {
            return;
        }
        for part in mime_boundary(body, &boundary) {
            let (part_headers, part_body) = split_headers(part);
            let part_headers = parse_headers(part_headers);
            collect_mime_part(
                &part_headers,
                part_body,
                depth + 1,
                parts_seen,
                plain,
                html,
                attachments,
            );
        }
        return;
    }

    let disposition = header(headers, "Content-Disposition")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_text_body = content_type == "text/plain" || content_type == "text/html";
    let is_attachment =
        disposition.contains("attachment") || (disposition.contains("inline") && !is_text_body);
    let encoding = header(headers, "Content-Transfer-Encoding").unwrap_or("7bit");
    if is_attachment {
        let bytes = decode_transfer(body, encoding);
        if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
            return;
        }
        let raw_name = header_param(headers, "Content-Disposition", "filename")
            .or_else(|| header_param(headers, "Content-Type", "name"))
            .map(|name| decode_header_value(&name))
            .unwrap_or_default();
        let filename = clean_attachment_filename(&raw_name);
        let filename = if filename.is_empty() {
            format!(
                "attachment.{}",
                content_type.split('/').nth(1).unwrap_or("bin")
            )
        } else {
            filename
        };
        let content_type = if content_type.is_empty() || !content_type.contains('/') {
            "application/octet-stream".to_string()
        } else {
            content_type
        };
        attachments.push(MimeAttachment {
            filename,
            content_type,
            bytes,
        });
        return;
    }
    if !is_text_body {
        return;
    }
    let bytes = decode_transfer(body, encoding);
    let charset =
        header_param(headers, "Content-Type", "charset").unwrap_or_else(|| "utf-8".to_string());
    let decoded = decode_bytes(&bytes, &charset);
    match content_type.as_str() {
        "text/plain" if plain.is_none() => *plain = Some(decoded),
        "text/html" if html.is_none() => *html = Some(decoded),
        _ => {}
    }
}

fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut chars = html.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '<' => {
                in_tag = true;
                let lower: String = chars
                    .clone()
                    .take(3)
                    .collect::<String>()
                    .to_ascii_lowercase();
                if lower.starts_with("br") || lower.starts_with("p") {
                    out.push('\n');
                }
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_string()
}

/// A display name for the sender: the From header before `<addr>`, decoded, falling back to the
/// address itself.
fn display_name(from_header: &str, address: &str) -> String {
    let decoded = decode_header_value(from_header);
    if let Some((name, _)) = decoded.split_once('<') {
        let name = name.trim().trim_matches('"').trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    address.to_string()
}

/// Cache one inbound attachment under the process temp dir with a unique, sanitized name.
fn cache_email_attachment(filename: &str, bytes: &[u8]) -> Option<String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let safe_name = clean_attachment_filename(filename);
    let safe_name = if safe_name.is_empty() {
        "attachment.bin".to_string()
    } else {
        safe_name
    };
    let dir: PathBuf = std::env::temp_dir().join("vikram-email-media");
    std::fs::create_dir_all(&dir).ok()?;
    for _ in 0..16 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let path = dir.join(format!("{}-{seq}-{safe_name}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(bytes).ok()?;
                return Some(path.to_string_lossy().into_owned());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Split an RFC 5322 message at the first blank line into `(headers, body)`.
fn split_headers(literal: &str) -> (&str, &str) {
    if let Some((headers, body)) = literal.split_once("\n\n") {
        return (headers, body);
    }
    if let Some((headers, body)) = literal.split_once("\r\n\r\n") {
        return (headers, body);
    }
    (literal, "")
}

/// Parse header lines into `(name, value)` pairs, unfolding continuation lines.
///
/// Names keep their wire spelling; look them up with [`header`], which is case-insensitive.
fn parse_headers(block: &str) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in block.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    headers
}

/// First header with `name`, case-insensitively.
fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The bare, ASCII-lowercased address from a `From:` value: `Alice <alice@example.com>` →
/// `alice@example.com`. Rejects control characters, folded/multi-mailbox values and values that
/// do not re-parse as exactly one `local@domain` mailbox (GHSA-rxqh-5572-8m77).
fn sender_address(value: &str) -> Option<String> {
    if value.len() > MAX_FROM_LEN {
        return None;
    }
    let unfolded = value.replace("\r\n", " ").replace(['\r', '\n'], " ");
    if unfolded.chars().any(|ch| ch.is_control()) {
        return None;
    }
    let mut trimmed = unfolded.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().filter(|&ch| ch == '(').count() > 64 {
        return None;
    }
    // Remove simple comments before reading the mailbox.
    while let Some(start) = trimmed.rfind('(') {
        let Some(relative_end) = trimmed[start..].find(')') else {
            return None;
        };
        let end = start + relative_end;
        trimmed = &trimmed[..start];
        let _ = end;
    }
    let address = match (trimmed.rfind('<'), trimmed.rfind('>')) {
        (Some(start), Some(end)) if start < end => {
            let display = trimmed[..start].trim();
            if display.contains(['@', ';', ':', '(']) {
                return None;
            }
            &trimmed[start + 1..end]
        }
        (None, None) => trimmed,
        _ => return None,
    };
    let address = address.trim().trim_matches('"').trim();
    if address.is_empty()
        || address.contains(',')
        || address.contains(';')
        || address.contains(':')
        || address
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\\'))
    {
        return None;
    }
    let (local, domain) = address.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    let lowered = format!(
        "{}@{}",
        local.to_ascii_lowercase(),
        domain.to_ascii_lowercase()
    );
    Some(lowered)
}

/// An IMAP quoted string (RFC 3501 `quoted`): `"` and `\` escaped, control characters dropped.
fn quote_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            // A bare CR/LF cannot appear inside a quoted string.
            '\r' | '\n' => {}
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// The gateway's platform handle for this adapter. The constant is a fixed non-empty name, so the
/// fallback arm is unreachable and exists only to keep this function panic-free.
fn email_platform() -> Platform {
    match Platform::new(platform_names::EMAIL) {
        Some(platform) => platform,
        None => Platform::local(),
    }
}

/// First `limit` characters plus an ellipsis, for error text.
fn shortened(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{LineSocket, SocketError};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, MutexGuard};

    /// Records every line written and replays the scripted incoming lines in order.
    struct MockSocket {
        sent: Mutex<Vec<String>>,
        incoming: Mutex<VecDeque<String>>,
    }

    impl MockSocket {
        fn new(incoming: Vec<&str>) -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                incoming: Mutex::new(incoming.into_iter().map(str::to_string).collect()),
            })
        }

        fn sent(&self) -> Vec<String> {
            lock(&self.sent).clone()
        }
    }

    #[async_trait]
    impl LineSocket for MockSocket {
        async fn send_line(&self, line: &str) -> Result<(), SocketError> {
            lock(&self.sent).push(line.to_string());
            Ok(())
        }

        async fn next_line(&self) -> Result<Option<String>, SocketError> {
            Ok(lock(&self.incoming).pop_front())
        }
    }

    /// An SMTP socket that accepts `ok_lines` writes and then fails every further write.
    struct WriteFailingSocket {
        ok_lines: usize,
        written: Mutex<usize>,
        incoming: Mutex<VecDeque<String>>,
    }

    impl WriteFailingSocket {
        fn new(ok_lines: usize, incoming: Vec<&str>) -> Arc<Self> {
            Arc::new(Self {
                ok_lines,
                written: Mutex::new(0),
                incoming: Mutex::new(incoming.into_iter().map(str::to_string).collect()),
            })
        }
    }

    #[async_trait]
    impl LineSocket for WriteFailingSocket {
        async fn send_line(&self, _line: &str) -> Result<(), SocketError> {
            let mut written = lock(&self.written);
            if *written >= self.ok_lines {
                return Err(SocketError::Io("connection reset by peer".to_string()));
            }
            *written += 1;
            Ok(())
        }

        async fn next_line(&self) -> Result<Option<String>, SocketError> {
            Ok(lock(&self.incoming).pop_front())
        }
    }

    /// Poisoned-lock-free guard: a panic in one test must not cascade into an unreadable failure.
    fn lock<T>(guard: &Mutex<T>) -> MutexGuard<'_, T> {
        guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn shared(socket: &Arc<MockSocket>) -> SharedLineSocket {
        Arc::clone(socket) as SharedLineSocket
    }

    const FROM: &str = "bot@example.com";
    const RECIPIENT: &str = "bob@example.com";

    fn adapter(smtp: &Arc<MockSocket>, imap: Option<&Arc<MockSocket>>) -> EmailAdapter {
        EmailAdapter::new(shared(smtp), imap.map(shared), FROM, "INBOX")
            .with_require_authenticated_sender(false)
    }

    fn envelope(reply_to: Option<&str>) -> OutboundEnvelope {
        OutboundEnvelope {
            from: FROM.to_string(),
            to: RECIPIENT.to_string(),
            subject: "vikram".to_string(),
            parent_id: reply_to.and_then(thread_message_id),
            date: "Mon, 1 Jan 2024 00:00:00 +0000".to_string(),
            message_id: "<test@example.com>".to_string(),
        }
    }

    /// Greeting, EHLO, AUTH LOGIN and one accepted message.
    fn smtp_session() -> Vec<&'static str> {
        vec![
            "220 mock.test ESMTP",
            "250-mock.test greets you",
            "250-PIPELINING",
            "250 AUTH LOGIN PLAIN",
            "334 VXNlcm5hbWU6",
            "334 UGFzc3dvcmQ6",
            "235 2.7.0 accepted",
            "250 2.1.0 sender ok",
            "250 2.1.5 recipient ok",
            "354 end with . on a line by itself",
            "250 2.0.0 queued as abc123",
        ]
    }

    /// One SMTP dialogue for a message body: sender ok, recipient ok, `DATA`, then the verdict.
    fn media_session(verdict: &'static str) -> Vec<&'static str> {
        vec!["250 sender ok", "250 recipient ok", "354 go", verdict]
    }

    /// The boundary a submitted message declared, read back out of its `Content-Type` header.
    fn boundary_of(sent: &[String]) -> String {
        sent.iter()
            .find_map(|line| line.strip_prefix("Content-Type: multipart/mixed; boundary=\""))
            .and_then(|rest| rest.strip_suffix('"'))
            .map(str::to_string)
            .expect("a multipart/mixed Content-Type header")
    }

    const MESSAGE_ONE: &str = "From: Alice <alice@example.com>\nSubject: Hello there\nMessage-ID: <m1@example.com>\nDate: Mon, 1 Jan 2024 00:00:00 +0000\n\nBody line one\nBody line two";
    const MESSAGE_TWO: &str = "from: bob@example.com\nsubject: Re: hello\nmessage-id: <m2@example.com>\ndate: Tue, 2 Jan 2024 00:00:00 +0000\n\n  reply body  ";

    /// LOGIN, SELECT, a two-hit SEARCH, both FETCHes and both STOREs.
    fn imap_session() -> Vec<&'static str> {
        vec![
            "a1 OK LOGIN completed",
            "a2 OK [READ-WRITE] SELECT completed",
            "* SEARCH 7 11",
            "a3 OK SEARCH completed",
            "* 1 FETCH (UID 7 BODY[] 147)",
            MESSAGE_ONE,
            ")",
            "a4 OK FETCH completed",
            "* 2 FETCH (UID 11 BODY[] 122)",
            MESSAGE_TWO,
            ")",
            "a4 OK FETCH completed",
            "a5 OK STORE completed",
            "a5 OK STORE completed",
        ]
    }

    #[test]
    fn base64_matches_the_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // The two credential lines AUTH LOGIN sends.
        assert_eq!(base64_encode(b"alice"), "YWxpY2U=");
        assert_eq!(base64_encode(b"s3cr3t"), "czNjcjN0");
    }

    #[tokio::test]
    async fn reply_parser_folds_multiline_continuations() {
        let socket = MockSocket::new(vec![
            "250-mock.test greets you",
            "250-PIPELINING",
            "250 AUTH LOGIN PLAIN",
        ]);
        let reply = read_reply(&shared(&socket)).await.expect("a reply");
        assert_eq!(reply.code, 250);
        assert_eq!(
            reply.text,
            "mock.test greets you\nPIPELINING\nAUTH LOGIN PLAIN"
        );

        let single = MockSocket::new(vec!["220 ready"]);
        let reply = read_reply(&shared(&single)).await.expect("a reply");
        assert_eq!((reply.code, reply.text.as_str()), (220, "ready"));

        let bare = MockSocket::new(vec!["354"]);
        let reply = read_reply(&shared(&bare)).await.expect("a reply");
        assert_eq!((reply.code, reply.text.as_str()), (354, ""));

        // A line that is not a status line, and a stream that simply ends, are both errors.
        let junk = MockSocket::new(vec!["not a status line"]);
        assert!(read_reply(&shared(&junk)).await.is_err());
        let closed = MockSocket::new(vec![]);
        assert!(read_reply(&shared(&closed)).await.is_err());
    }

    #[tokio::test]
    async fn connect_and_send_run_the_smtp_dialogue_with_dot_stuffing() {
        let smtp = MockSocket::new(smtp_session());
        let mut adapter = adapter(&smtp, None).with_credentials("alice", "s3cr3t");
        assert!(adapter.connect(false).await);

        let result = adapter
            .send(RECIPIENT, "hello\n.leading dot\nbye", None, None)
            .await;
        assert!(result.success);
        assert_eq!(result.message_id.as_deref(), Some("vikram-1"));
        assert_eq!(result.error_kind, None);
        assert!(!result.retryable);

        let sent = smtp.sent();
        assert_eq!(
            &sent[..9],
            &[
                "EHLO vikram",
                "AUTH LOGIN",
                "YWxpY2U=",
                "czNjcjN0",
                "MAIL FROM:<bot@example.com>",
                "RCPT TO:<bob@example.com>",
                "DATA",
                "From: bot@example.com",
                "To: bob@example.com",
            ]
        );
        assert!(sent.contains(&"Subject: vikram".to_string()), "{sent:?}");
        assert!(
            sent.iter().any(|line| line.starts_with("Date: ")),
            "{sent:?}"
        );
        assert!(
            sent.iter().any(|line| line.starts_with("Message-ID: ")),
            "{sent:?}"
        );
        let content_type = sent
            .iter()
            .position(|line| line == "Content-Type: text/plain; charset=utf-8")
            .expect("content type header");
        assert_eq!(sent[content_type + 1], "");
        assert_eq!(
            &sent[content_type + 2..],
            &["hello", "..leading dot", "bye", "."]
        );
    }

    #[tokio::test]
    async fn connect_without_credentials_skips_auth() {
        let smtp = MockSocket::new(vec![
            "220 mock.test ESMTP",
            "250-mock.test greets you",
            "250 SIZE 10240000",
        ]);
        let mut adapter = adapter(&smtp, None);
        assert!(adapter.connect(false).await);
        assert_eq!(smtp.sent(), vec!["EHLO vikram"]);
        assert_eq!(adapter.from_address(), FROM);
        assert_eq!(adapter.mailbox(), "INBOX");
    }

    #[tokio::test]
    async fn connect_fails_on_a_bad_greeting_ehlo_or_password() {
        // 554: the server refuses to serve us at all.
        let greeting = MockSocket::new(vec!["554 5.3.2 no service here"]);
        let mut bad_greeting = adapter(&greeting, None);
        assert!(!bad_greeting.connect(false).await);
        assert!(greeting.sent().is_empty(), "nothing to say before EHLO");

        // EHLO refused.
        let ehlo = MockSocket::new(vec!["220 ready", "502 5.5.1 no EHLO here"]);
        let mut bad_ehlo = adapter(&ehlo, None);
        assert!(!bad_ehlo.connect(false).await);
        assert_eq!(ehlo.sent(), vec!["EHLO vikram"]);

        // Wrong password: 535 instead of 235.
        let auth = MockSocket::new(vec![
            "220 ready",
            "250 ok",
            "334 VXNlcm5hbWU6",
            "334 UGFzc3dvcmQ6",
            "535 5.7.8 credentials invalid",
        ]);
        let mut bad_auth = adapter(&auth, None).with_credentials("alice", "wrong");
        assert!(!bad_auth.connect(false).await);
        assert_eq!(
            auth.sent(),
            vec!["EHLO vikram", "AUTH LOGIN", "YWxpY2U=", "d3Jvbmc=",]
        );

        // A socket that dies before the greeting.
        let closed = MockSocket::new(vec![]);
        let mut no_socket = adapter(&closed, None);
        assert!(!no_socket.connect(false).await);
    }

    #[tokio::test]
    async fn smtp_refusals_are_classified() {
        // 550 on MAIL FROM is permanent: bad_format, not retryable, and no RCPT/DATA after it.
        let permanent = MockSocket::new(vec!["550 5.1.1 sender rejected"]);
        let result = adapter(&permanent, None)
            .send(RECIPIENT, "hi", None, None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(!result.retryable);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("550"), "{error}");
        assert!(error.contains("MAIL FROM"), "{error}");
        assert_eq!(permanent.sent(), vec!["MAIL FROM:<bot@example.com>"]);

        // 451 on RCPT TO is temporary: transient and retryable.
        let transient = MockSocket::new(vec!["250 sender ok", "451 4.3.0 try again later"]);
        let result = adapter(&transient, None)
            .send(RECIPIENT, "hi", None, None)
            .await;
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(
            result.error.unwrap_or_default().contains("451"),
            "the server code must survive into the error text"
        );

        // A 554 at the end of DATA is a permanent body refusal.
        let body = MockSocket::new(vec![
            "250 ok",
            "250 ok",
            "354 go",
            "554 5.6.0 content rejected",
        ]);
        let result = adapter(&body, None).send(RECIPIENT, "hi", None, None).await;
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));

        // A socket that dies mid-dialogue is a transport failure: transient and retryable.
        let closed = MockSocket::new(vec![]);
        let result = adapter(&closed, None)
            .send(RECIPIENT, "hi", None, None)
            .await;
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
    }

    #[tokio::test]
    async fn blank_content_and_blank_recipient_never_touch_the_wire() {
        for content in ["", "   ", "\n\t "] {
            let smtp = MockSocket::new(vec![]);
            let result = adapter(&smtp, None)
                .send(RECIPIENT, content, None, None)
                .await;
            assert!(!result.success, "{content:?}");
            assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
            assert!(
                smtp.sent().is_empty(),
                "blank content must not reach the wire: {content:?}"
            );
        }
        let smtp = MockSocket::new(vec![]);
        let result = adapter(&smtp, None).send("  ", "hello", None, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(smtp.sent().is_empty());
    }

    #[tokio::test]
    async fn outbound_message_ids_are_unique_per_send() {
        let smtp = MockSocket::new(vec![
            "250 ok",
            "250 ok",
            "354 go",
            "250 queued",
            "250 ok",
            "250 ok",
            "354 go",
            "250 queued",
        ]);
        let adapter = adapter(&smtp, None);
        let first = adapter.send(RECIPIENT, "one", None, None).await;
        let second = adapter.send(RECIPIENT, "two", None, None).await;
        assert_eq!(first.message_id.as_deref(), Some("vikram-1"));
        assert_eq!(second.message_id.as_deref(), Some("vikram-2"));
    }

    #[tokio::test]
    async fn chat_info_is_the_address_as_a_dm() {
        let smtp = MockSocket::new(vec![]);
        let info = adapter(&smtp, None).get_chat_info(RECIPIENT).await;
        assert_eq!(info.name, RECIPIENT);
        assert_eq!(info.chat_type, "dm");
        assert!(
            smtp.sent().is_empty(),
            "there is no chat metadata to ask for"
        );
    }

    #[tokio::test]
    async fn imap_poll_logs_in_searches_and_builds_events() {
        let smtp = MockSocket::new(vec![]);
        let imap = MockSocket::new(imap_session());
        let adapter = adapter(&smtp, Some(&imap)).with_credentials("alice@example.com", "hunter2");

        let events = adapter.poll_once().await.expect("two events");
        assert_eq!(events.len(), 2);

        let first = &events[0];
        assert_eq!(
            first.text,
            "[Subject: Hello there]\n\nBody line one\nBody line two"
        );
        assert_eq!(first.source.platform.as_str(), "email");
        assert_eq!(first.source.chat_id, "alice@example.com");
        assert_eq!(first.source.chat_name.as_deref(), Some("Alice"));
        assert_eq!(first.source.chat_type, "dm");
        assert_eq!(first.source.user_id.as_deref(), Some("alice@example.com"));
        assert_eq!(first.user_id.as_deref(), Some("alice@example.com"));
        assert_eq!(first.user_name.as_deref(), Some("Alice"));
        assert_eq!(first.message_id.as_deref(), Some("<m1@example.com>"));
        assert_eq!(first.source.message_id, first.message_id);
        match first.raw_message.as_ref() {
            Some(raw) => {
                assert_eq!(raw["uid"], serde_json::json!(7));
                assert_eq!(
                    raw["date"],
                    serde_json::json!("Mon, 1 Jan 2024 00:00:00 +0000")
                );
            }
            None => panic!("the raw fetch payload must be kept"),
        }

        // Headers are matched case-insensitively and the bare address is the chat id.
        let second = &events[1];
        assert_eq!(second.text, "reply body");
        assert_eq!(second.source.chat_id, "bob@example.com");
        assert_eq!(second.message_id.as_deref(), Some("<m2@example.com>"));

        assert_eq!(
            imap.sent(),
            vec![
                "a1 LOGIN \"alice@example.com\" \"hunter2\"",
                "a2 SELECT \"INBOX\"",
                "a3 UID SEARCH UNSEEN",
                "a4 UID FETCH 7 (BODY.PEEK[])",
                "a4 UID FETCH 11 (BODY.PEEK[])",
                "a5 UID STORE 7 +FLAGS (\\Seen)",
                "a5 UID STORE 11 +FLAGS (\\Seen)",
            ]
        );
        assert!(
            smtp.sent().is_empty(),
            "polling must not use the SMTP socket"
        );
    }

    #[tokio::test]
    async fn an_empty_search_returns_no_events() {
        let smtp = MockSocket::new(vec![]);
        let imap = MockSocket::new(vec![
            "a1 OK LOGIN completed",
            "a2 OK SELECT completed",
            "* SEARCH",
            "a3 OK SEARCH completed",
        ]);
        let adapter = adapter(&smtp, Some(&imap)).with_credentials("u", "p");
        assert!(adapter.poll_once().await.expect("no events").is_empty());
        assert!(
            !imap.sent().iter().any(|line| line.starts_with("a4")),
            "an empty SEARCH must not FETCH anything"
        );
    }

    #[tokio::test]
    async fn imap_failures_are_errors() {
        let smtp = MockSocket::new(vec![]);

        // A FETCH that answered without a BODY[] literal is malformed.
        let imap = MockSocket::new(vec![
            "a1 OK LOGIN completed",
            "a2 OK SELECT completed",
            "* SEARCH 3",
            "a3 OK SEARCH completed",
            "* 1 FETCH (UID 3 FLAGS (\\Seen))",
            "a4 OK FETCH completed",
        ]);
        let malformed = adapter(&smtp, Some(&imap)).with_credentials("u", "hunter2");
        let error = malformed
            .poll_once()
            .await
            .expect_err("a literal-less FETCH is malformed");
        assert!(error.contains("BODY[]"), "{error}");

        // A refused LOGIN is an error, and the password never appears in it.
        let imap = MockSocket::new(vec!["a1 NO [AUTHENTICATIONFAILED] invalid credentials"]);
        let refused = adapter(&smtp, Some(&imap)).with_credentials("u", "hunter2");
        let error = refused.poll_once().await.expect_err("NO is an error");
        assert!(error.contains("LOGIN"), "{error}");
        assert!(!error.contains("hunter2"), "the password leaked: {error}");

        // Polling without credentials cannot open a session.
        let imap = MockSocket::new(vec![]);
        let credential_less = adapter(&smtp, Some(&imap));
        assert!(credential_less.poll_once().await.is_err());
    }

    #[tokio::test]
    async fn imap_credentials_are_quote_escaped() {
        let smtp = MockSocket::new(vec![]);
        let imap = MockSocket::new(vec![
            "a1 OK LOGIN completed",
            "a2 OK SELECT completed",
            "* SEARCH",
            "a3 OK SEARCH completed",
        ]);
        let adapter = adapter(&smtp, Some(&imap)).with_credentials("al\"ice", "pa\\ss\"word");
        adapter.poll_once().await.expect("no events");
        let sent = imap.sent();
        assert_eq!(sent[0], "a1 LOGIN \"al\\\"ice\" \"pa\\\\ss\\\"word\"");
    }

    #[tokio::test]
    async fn a_message_without_a_sender_is_skipped_and_not_marked_seen() {
        let smtp = MockSocket::new(vec![]);
        let imap = MockSocket::new(vec![
            "a1 OK LOGIN completed",
            "a2 OK SELECT completed",
            "* SEARCH 9",
            "a3 OK SEARCH completed",
            "* 1 FETCH (UID 9 BODY[] 42)",
            "Subject: anonymous\n\nno sender here",
            ")",
            "a4 OK FETCH completed",
            "a5 OK STORE completed",
        ]);
        let adapter = adapter(&smtp, Some(&imap)).with_credentials("u", "p");
        let events = adapter.poll_once().await.expect("no event, no error");
        assert!(
            events.is_empty(),
            "a message with no From cannot be answered"
        );
        assert!(
            !imap
                .sent()
                .contains(&"a5 UID STORE 9 +FLAGS (\\Seen)".to_string()),
            "a rejected message stays unseen"
        );
    }

    #[tokio::test]
    async fn polling_without_an_imap_socket_is_a_no_op() {
        let smtp = MockSocket::new(vec![]);
        let adapter = adapter(&smtp, None);
        assert!(adapter.poll_once().await.expect("no events").is_empty());
        assert!(smtp.sent().is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // Outbound media
    // -----------------------------------------------------------------------------------------

    #[tokio::test]
    async fn supports_media_is_true() {
        let smtp = MockSocket::new(vec![]);
        assert!(adapter(&smtp, None).supports_media());
        assert!(smtp.sent().is_empty(), "the capability flag has no wire");
    }

    #[tokio::test]
    async fn media_mime_transcript_is_a_multipart_mixed_message() {
        // 60 bytes encode to exactly 80 base64 characters: one full 76-char line plus a 4-char tail.
        let payload: Vec<u8> = (0..60u8).map(|i| b'a' + (i % 26)).collect();
        let smtp = MockSocket::new(media_session("250 2.0.0 Ok: queued as 4Wxyz123"));
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(payload.clone()))
            .with_caption("quarterly numbers");

        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.message_id.as_deref(), Some("4Wxyz123"));
        assert!(result.error_kind.is_none());
        assert!(!result.retryable);
        match result.raw_response.as_ref() {
            Some(raw) => {
                assert_eq!(raw["queue_id"], serde_json::json!("4Wxyz123"));
                assert_eq!(
                    raw["smtp_reply"],
                    serde_json::json!("2.0.0 Ok: queued as 4Wxyz123")
                );
            }
            None => panic!("an accepted media message must keep the server reply"),
        }

        let sent = smtp.sent();
        let boundary = boundary_of(&sent);
        assert_eq!(boundary.len(), 47, "RFC 2046 caps a boundary at 70 chars");
        assert!(
            boundary.starts_with("----VIKRAMMediaBoundary"),
            "{boundary}"
        );

        let encoded = base64_encode(&payload);
        assert_eq!(encoded.len(), 80);
        let (first, second) = encoded.split_at(BASE64_LINE_CHARS);

        assert_eq!(
            &sent[..4],
            &[
                "MAIL FROM:<bot@example.com>",
                "RCPT TO:<bob@example.com>",
                "DATA",
                "From: bot@example.com",
            ]
        );
        assert!(
            sent.contains(&"To: bob@example.com".to_string()),
            "{sent:?}"
        );
        assert!(sent.contains(&"Subject: vikram".to_string()), "{sent:?}");
        assert!(sent.contains(&"MIME-Version: 1.0".to_string()), "{sent:?}");
        assert!(
            sent.contains(&format!(
                "Content-Type: multipart/mixed; boundary=\"{boundary}\""
            )),
            "{sent:?}"
        );
        assert!(sent.contains(&format!("--{boundary}")), "{sent:?}");
        assert!(
            sent.contains(&"Content-Transfer-Encoding: 8bit".to_string()),
            "{sent:?}"
        );
        assert!(sent.contains(&"quarterly numbers".to_string()), "{sent:?}");
        assert!(
            sent.contains(&"Content-Type: application/octet-stream".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"Content-Transfer-Encoding: base64".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(
                &"Content-Disposition: attachment; filename=\"attachment.bin\"".to_string()
            ),
            "{sent:?}"
        );
        assert!(sent.contains(&first.to_string()), "{sent:?}");
        assert!(sent.contains(&second.to_string()), "{sent:?}");
        assert!(sent.contains(&format!("--{boundary}--")), "{sent:?}");
        assert_eq!(sent.last().map(String::as_str), Some("."));
    }

    #[tokio::test]
    async fn media_attachment_defaults_and_the_caption_policy() {
        // No caption, filename or mime: per-kind defaults plus a body that names the attachment.
        let smtp = MockSocket::new(media_session("250 ok"));
        let media = OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(b"png".to_vec()));
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, None)
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            sent.contains(&"Content-Type: image/png".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"Content-Disposition: attachment; filename=\"image.png\"".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"Attached file: image.png (image/png)".to_string()),
            "{sent:?}"
        );

        // A blank caption falls back to the same default body rather than an empty text part.
        let smtp = MockSocket::new(media_session("250 ok"));
        let media = OutboundMedia::new(MediaKind::Video, MediaSource::Bytes(b"mp4".to_vec()))
            .with_caption("   \n\t ");
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, None)
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            sent.contains(&"Content-Type: video/mp4".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"Attached file: video.mp4 (video/mp4)".to_string()),
            "{sent:?}"
        );

        // Caller values win; a path is cut to its basename.
        let smtp = MockSocket::new(media_session("250 ok"));
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(b"a,b\n".to_vec()))
            .with_filename("/tmp/reports/Q3.csv")
            .with_mime("text/csv")
            .with_caption("numbers");
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, None)
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            sent.contains(&"Content-Disposition: attachment; filename=\"Q3.csv\"".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"Content-Type: text/csv".to_string()),
            "{sent:?}"
        );
        assert!(sent.contains(&"numbers".to_string()), "{sent:?}");
        assert!(
            !sent
                .iter()
                .any(|line| line.contains('\r') || line.contains('\n')),
            "a header line must never carry a line break: {sent:?}"
        );

        // A MIME value with parameters is not a MIME type, and a filename with a CRLF is not a
        // filename: both fall back / get cleaned instead of ending up in a header verbatim.
        let smtp = MockSocket::new(media_session("250 ok"));
        let media = OutboundMedia::new(MediaKind::Audio, MediaSource::Bytes(b"ID3".to_vec()))
            .with_filename("voice\r\n.wav")
            .with_mime("audio/wav; charset=binary");
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, None)
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            sent.contains(&"Content-Type: audio/mpeg".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"Content-Disposition: attachment; filename=\"voice.wav\"".to_string()),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn media_body_is_dot_stuffed_like_a_text_send() {
        let smtp = MockSocket::new(media_session("250 ok"));
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(b"x".to_vec()))
            .with_caption(".hidden\n.\nkept");
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, None)
                .await
                .success
        );

        let sent = smtp.sent();
        let text_part = sent
            .iter()
            .position(|line| line == "Content-Type: text/plain; charset=utf-8")
            .expect("a text part");
        assert_eq!(
            sent.get(text_part + 1).map(String::as_str),
            Some("Content-Transfer-Encoding: 8bit")
        );
        assert_eq!(sent.get(text_part + 2).map(String::as_str), Some(""));
        assert_eq!(
            sent.get(text_part + 3).map(String::as_str),
            Some("..hidden")
        );
        assert_eq!(sent.get(text_part + 4).map(String::as_str), Some(".."));
        assert_eq!(sent.get(text_part + 5).map(String::as_str), Some("kept"));
        assert!(!sent.contains(&".hidden".to_string()), "{sent:?}");
        // The end-of-data terminator stays the only bare dot in the payload's tail.
        assert_eq!(sent.last().map(String::as_str), Some("."));
        assert_eq!(
            sent.iter().filter(|line| *line == ".").count(),
            1,
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn media_refusals_are_classified() {
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(b"data".to_vec()));

        // 550 on MAIL FROM is permanent: bad_format, not retryable, nothing after it.
        let smtp = MockSocket::new(vec!["550 5.1.1 sender rejected"]);
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(!result.retryable);
        assert!(result.message_id.is_none());
        let error = result.error.as_deref().unwrap_or_default().to_string();
        assert!(
            error.contains("550") && error.contains("MAIL FROM"),
            "{error}"
        );
        assert_eq!(smtp.sent(), vec!["MAIL FROM:<bot@example.com>"]);

        // 451 on RCPT TO is temporary: transient, retryable, and DATA is never reached.
        let smtp = MockSocket::new(vec!["250 sender ok", "451 4.3.0 try again later"]);
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(result.message_id.is_none());
        assert!(
            result.error.as_deref().unwrap_or_default().contains("451"),
            "the server code must survive into the error text"
        );
        assert!(!smtp.sent().contains(&"DATA".to_string()));

        // 550 after DATA: the message was written but refused, so success is never reported.
        let smtp = MockSocket::new(media_session("550 5.6.0 content rejected"));
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(result.message_id.is_none());
        assert!(result.raw_response.is_none());
        assert!(
            result.error.as_deref().unwrap_or_default().contains("550"),
            "{:?}",
            result.error
        );
        assert_eq!(smtp.sent().last().map(String::as_str), Some("."));
    }

    #[tokio::test]
    async fn media_queue_id_is_reported_only_when_the_server_names_one() {
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(b"data".to_vec()));

        for (verdict, expected) in [
            ("250 2.0.0 Ok: queued as 4Wxyz123", "4Wxyz123"),
            ("250 OK id=1a2b3c-000", "1a2b3c-000"),
        ] {
            let smtp = MockSocket::new(media_session(verdict));
            let result = adapter(&smtp, None)
                .send_media(RECIPIENT, &media, None)
                .await;
            assert!(result.success, "{verdict}");
            assert_eq!(result.message_id.as_deref(), Some(expected), "{verdict}");
        }

        // A folded 250 keeps its queue id in the terminating line.
        let smtp = MockSocket::new(vec![
            "250 sender ok",
            "250 recipient ok",
            "354 go",
            "250-mock.test says",
            "250 2.0.0 Ok: queued as FOLDED1",
        ]);
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert_eq!(result.message_id.as_deref(), Some("FOLDED1"));

        // A 250 that names no queue id gets the truthful local id, never a fabricated server one.
        let smtp = MockSocket::new(media_session("250 OK"));
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(result.success);
        assert_eq!(result.message_id.as_deref(), Some("vikram-1"));
        match result.raw_response.as_ref() {
            Some(raw) => assert_eq!(raw["queue_id"], serde_json::Value::Null),
            None => panic!("an accepted media message must keep the server reply"),
        }

        // `send` is untouched by that rule: the same accepted reply still yields the local id.
        let smtp = MockSocket::new(media_session("250 2.0.0 Ok: queued as 4Wxyz123"));
        let result = adapter(&smtp, None)
            .send(RECIPIENT, "hello", None, None)
            .await;
        assert_eq!(result.message_id.as_deref(), Some("vikram-1"));
    }

    #[tokio::test]
    async fn media_url_empty_bytes_and_blank_recipient_never_touch_the_wire() {
        // A URL is linked in a plain-text mail (the reference never downloads arbitrary URLs).
        let smtp = MockSocket::new(media_session("250 ok"));
        let media = OutboundMedia::image_url("https://example.test/a.png");
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(result.success, "{result:?}");
        let sent = smtp.sent();
        assert!(
            sent.iter()
                .any(|line| line.contains("Image: https://example.test/a.png"))
        );
        assert!(
            !sent
                .iter()
                .any(|line| line.starts_with("Content-Type: multipart/"))
        );

        // Empty bytes are not a zero-byte attachment.
        let smtp = MockSocket::new(vec![]);
        let media = OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(Vec::new()));
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(smtp.sent().is_empty());

        // A blank recipient is refused before MAIL FROM.
        let smtp = MockSocket::new(vec![]);
        let media = OutboundMedia::new(MediaKind::Image, MediaSource::Bytes(b"x".to_vec()));
        let result = adapter(&smtp, None).send_media("  ", &media, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        assert!(smtp.sent().is_empty());
    }

    #[tokio::test]
    async fn media_threads_with_the_reply_parent_id() {
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(b"data".to_vec()));

        let smtp = MockSocket::new(media_session("250 ok"));
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, Some("<m1@example.com>"))
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            sent.contains(&"In-Reply-To: <m1@example.com>".to_string()),
            "{sent:?}"
        );
        assert!(
            sent.contains(&"References: <m1@example.com>".to_string()),
            "{sent:?}"
        );

        // A bare id gains the angle brackets; whitespace cannot smuggle in another header.
        let smtp = MockSocket::new(media_session("250 ok"));
        assert!(
            adapter(&smtp, None)
                .send_media(
                    RECIPIENT,
                    &media,
                    Some("m2@example.com\r\nBcc: eve@example.com"),
                )
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            sent.contains(&"In-Reply-To: <m2@example.comBcc:eve@example.com>".to_string()),
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|line| line.starts_with("Bcc:")),
            "header injection: {sent:?}"
        );

        // No parent, no threading headers.
        let smtp = MockSocket::new(media_session("250 ok"));
        assert!(
            adapter(&smtp, None)
                .send_media(RECIPIENT, &media, Some("   "))
                .await
                .success
        );
        let sent = smtp.sent();
        assert!(
            !sent
                .iter()
                .any(|line| line.starts_with("In-Reply-To:") || line.starts_with("References:")),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn media_transport_failures_are_transient() {
        let media = OutboundMedia::new(MediaKind::Document, MediaSource::Bytes(b"data".to_vec()));

        // A socket that dies while the DATA verdict is awaited.
        let smtp = MockSocket::new(vec!["250 ok", "250 ok", "354 go"]);
        let result = adapter(&smtp, None)
            .send_media(RECIPIENT, &media, None)
            .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(result.message_id.is_none());

        // A write that fails part-way through the multipart body.
        let socket = WriteFailingSocket::new(3, vec!["250 ok", "250 ok", "354 go"]);
        let adapter =
            EmailAdapter::new(Arc::clone(&socket) as SharedLineSocket, None, FROM, "INBOX");
        let result = adapter.send_media(RECIPIENT, &media, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("transient"));
        assert!(result.retryable);
        assert!(result.message_id.is_none());
    }

    #[test]
    fn base64_lines_wrap_at_76_characters() {
        // 60 bytes encode to 80 characters: one full line and a 4-character tail.
        let wrapped = base64_lines(&[0u8; 60]);
        assert_eq!(wrapped.len(), 2, "{wrapped:?}");
        assert_eq!(wrapped[0].len(), BASE64_LINE_CHARS);
        assert_eq!(wrapped[1].len(), 4);
        assert!(
            wrapped
                .iter()
                .all(|line| line.len() <= BASE64_LINE_CHARS && !line.starts_with('.')),
            "{wrapped:?}"
        );
        // 57 bytes are exactly one full line.
        assert_eq!(base64_lines(&[0u8; 57]), vec!["A".repeat(76)]);
    }

    // -- arbitrary-input tests: SMTP/IMAP/MIME helpers must never panic ------------------------

    /// Deterministic xorshift for the arbitrary-input tests.
    struct FuzzRng(u64);

    impl FuzzRng {
        fn next(&mut self) -> u64 {
            let mut state = self.0;
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.0 = state;
            state
        }

        fn below(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next() % bound as u64) as usize
            }
        }
    }

    /// A pseudo-random string over SMTP/IMAP/MIME-hostile characters.
    fn fuzz_text(rng: &mut FuzzRng, max_len: usize) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.@:+ \t\"'<>\\|{}[]()\r\n\x00\x1f\x7f\xc3\xa9\xf0\x9f\x99\x82";
        let len = rng.below(max_len + 1);
        (0..len)
            .map(|_| ALPHABET[rng.below(ALPHABET.len())] as char)
            .collect()
    }

    /// `parse_reply_line`, header/literal helpers and `parse_imap_message` on arbitrary input:
    /// `Err`/`None`/`Some`, never a panic.
    #[test]
    fn smtp_and_imap_parsers_never_panic() {
        let mut rng = FuzzRng(0xE4A1_1CE5_0000_0001);
        for _ in 0..2500 {
            let line = fuzz_text(&mut rng, 96);
            let _ = parse_reply_line(&line);
            let (headers, body) = split_headers(&line);
            let parsed = parse_headers(headers);
            let _ = header(&parsed, "From");
            let _ = header(&parsed, "Subject");
            let _ = sender_address(&line);
            let uid = rng.next() as u32;
            let _ = parse_imap_message(uid, &format!("{headers}\n\n{body}"), FROM, false, None);
            let _ = shortened(&line, 16);
            let _ = thread_message_id(&line);
        }
        // Edge shapes.
        let long_digits = "9".repeat(500);
        for line in [
            "",
            "250",
            "250-",
            "250 Ok",
            "5xx nope",
            "\u{0}\u{fffd}",
            long_digits.as_str(),
        ] {
            let _ = parse_reply_line(line);
        }
        // Header unfolding and continuation lines.
        let literal = "From: a@b\r\n\tcontinued\r\nSubject: x\r\n\r\nbody\r\nmore";
        let (h, _) = split_headers(literal);
        let headers = parse_headers(h);
        assert_eq!(header(&headers, "From"), Some("a@b continued"));
        let _ = sender_address("Alice <alice@example.com>");
        let _ = sender_address("\"quoted\" <q@x>");
        let _ = sender_address("");
        let _ = quote_string("a\"b\\c\nd");
    }

    /// The multipart builders on arbitrary input: `multipart_boundary`, `multipart_message_lines`
    /// and `base64_lines` are total and always produce a frame.
    #[test]
    fn multipart_builders_never_panic() {
        let mut rng = FuzzRng(0xB10B_5EED_C0DE_0001);
        for _ in 0..2000 {
            let text_body = fuzz_text(&mut rng, 200);
            let data: Vec<u8> = (0..rng.below(512)).map(|_| rng.next() as u8).collect();
            let filename = fuzz_text(&mut rng, 40);
            let mime = fuzz_text(&mut rng, 30);
            let reply_to = if rng.below(2) == 0 {
                Some(fuzz_text(&mut rng, 60))
            } else {
                None
            };
            let boundary = multipart_boundary(&text_body, &data);
            let envelope = envelope(reply_to.as_deref());
            let headers =
                multipart_message_lines(&boundary, &envelope, &text_body, &filename, &mime, &data);
            assert!(
                headers
                    .iter()
                    .any(|line| line.contains(&format!("boundary=\"{boundary}\""))),
                "no multipart Content-Type header"
            );
            assert!(
                headers
                    .iter()
                    .any(|line| line == &format!("--{boundary}--"))
            );
            let _ = base64_lines(&data);
        }
        // Edge shapes: empty body/data, boundary colliding with the caption.
        let boundary = multipart_boundary("", &[]);
        let envelope = envelope(None);
        let lines = multipart_message_lines(&boundary, &envelope, "", "", "", &[]);
        assert!(!lines.is_empty());
        let tricky = format!("----VIKRAMMediaBoundary{}", "x".repeat(60));
        let _ = multipart_boundary(&tricky, &[0u8; 8]);
    }
}
