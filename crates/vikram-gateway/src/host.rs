//! The gateway host loop: one platform in, one agent turn per event, one reply out.
//!
//! Adapters know their wire format but nothing about the runtime. This module is the seam between
//! them: a [`GatewayPlatform`] exposes *next events* and *send*, and [`serve`] drives the loop. The
//! host supplies the handler — in VIKRAM that is a closure that submits the event to a runtime
//! session and returns the turn's final text.
//!
//! Wrappers for the polling adapters live here too, so a host does not have to know each adapter's
//! cursor shape.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::watch;

use crate::delivery::{DeliveryLedger, NewDelivery, now_unix};
use crate::event::MessageEvent;
use crate::platform::{OutboundMedia, OutboundVerb, PlatformAdapter, SendResult};
use crate::platforms::{
    a2a::A2aEngine,
    buzz::BuzzAdapter,
    dingtalk_stream::{
        CardCallback, DingTalkCards, DingTalkOpenApi, DingTalkOpenApiError, DingTalkStream,
    },
    discord::{DiscordAdapter, DiscordGateway},
    email::EmailAdapter,
    irc::IrcAdapter,
    matrix::MatrixAdapter,
    mattermost::MattermostAdapter,
    ntfy::NtfyAdapter,
    photon::{PhotonAdapter, SseSource},
    signal::SignalAdapter,
    simplex::SimplexAdapter,
    telegram::TelegramAdapter,
    wecom::WeComAdapter,
    weixin::WeixinAdapter,
    whatsapp::WhatsAppAdapter,
    yuanbao::YuanbaoAdapter,
};

/// What the host returns for one event: `Some(text)` is sent back, `None` means the handler already
/// delivered (or deliberately stayed silent).
pub type ReplyFuture = Pin<Box<dyn Future<Output = Option<String>> + Send>>;
pub type ReplyHandler = Arc<dyn Fn(MessageEvent) -> ReplyFuture + Send + Sync>;

#[async_trait]
pub trait GatewayPlatform: Send + Sync {
    fn name(&self) -> &str;
    /// Block until at least one event is available, or return an error to trigger a backoff.
    async fn next_events(&self) -> Result<Vec<MessageEvent>, String>;
    async fn send(&self, chat_id: &str, content: &str) -> SendResult;

    /// Send one attachment. The default refuses truthfully; adapters that implement uploads
    /// override it.
    async fn send_media(
        &self,
        _chat_id: &str,
        _media: &OutboundMedia,
        _reply_to: Option<&str>,
    ) -> SendResult {
        SendResult::failed("this platform does not send media", Some("bad_format"))
    }

    /// The [`PlatformAdapter`] this platform wraps, when it is a thin shell over one. Wrappers
    /// override this so [`send_verb`](Self::send_verb) reaches the adapter's real verb surface;
    /// platforms without an adapter keep the default dispatch.
    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        None
    }

    /// Whether this platform can display a typing indicator. Platforms wrapping an adapter
    /// report support by default; wrappers without an adapter can override this to delegate
    /// to their current inner platform.
    fn supports_typing(&self) -> bool {
        self.adapter().is_some()
    }

    /// Show a typing indicator in `chat_id`. The default delegates to the wrapped adapter when
    /// present and is a no-op otherwise; wrappers such as [`ReconnectablePlatform`] override it
    /// so the current inner platform receives the call.
    async fn send_typing(&self, chat_id: &str, metadata: Option<serde_json::Value>) {
        if let Some(adapter) = self.adapter() {
            adapter.send_typing(chat_id, metadata).await;
        }
    }

    /// Clear the typing indicator in `chat_id`. The default delegates to the wrapped adapter
    /// when present and is a no-op otherwise.
    async fn stop_typing(&self, chat_id: &str) {
        if let Some(adapter) = self.adapter() {
            adapter.stop_typing(chat_id).await;
        }
    }

    /// Release any long-lived transport the platform owns at gateway shutdown (close a socket,
    /// finalize pending cards, …). The default is a no-op; wrappers such as
    /// [`ReconnectablePlatform`] delegate to their current inner platform.
    async fn shutdown(&self) {}

    /// Re-establish the inbound transport after `next_events` failed repeatedly.
    ///
    /// `Ok(())` means polling may resume; `Err(reason)` means the platform could not heal —
    /// including auth/credential failures, which must keep failing loudly rather than being
    /// mistaken for a recovered transport. The default reports no reconnect path; polling
    /// platforms wrap themselves in [`ReconnectablePlatform`] to get a real one.
    async fn reconnect(&self) -> Result<(), String> {
        Err("this platform has no reconnect path".to_string())
    }

    /// A fatal platform condition that must suppress reconnects (for example WeCom's
    /// `disconnected_event` when another connection took over). `None` means ordinary failures.
    fn fatal_error(&self) -> Option<String> {
        None
    }

    /// The platform's inbound cursor as `(scope, value)`, when the adapter exposes one.
    ///
    /// `scope` namespaces cursors that are per-chat (a Mattermost channel id); platform-global
    /// cursors (Telegram's update offset, a Matrix `next_batch` token, an ntfy `since` id) use
    /// `""`. Returning `None` means the platform has no resumable cursor — socket-driven
    /// platforms replay nothing on their own, and adapters whose cursor lives server-side
    /// (Signal's daemon, the WhatsApp bridge queue, IMAP `\Seen` flags) need no client copy.
    /// The host persists the value so a restart resumes instead of replaying the backlog.
    fn cursor(&self) -> Option<(String, String)> {
        None
    }

    /// Seed a persisted cursor before the first poll. `scope` is the same namespace
    /// [`cursor`](Self::cursor) reports; platforms whose cursor is global ignore it.
    fn seed_cursor(&self, _scope: &str, _value: &str) {}

    /// Send one outbound verb. The default dispatches through [`adapter`](Self::adapter) when
    /// the platform wraps one — reaching media, reactions, polls, cards and drafts exactly as
    /// the adapter implements them — and otherwise handles text and media through
    /// [`send`](Self::send) / [`send_media`](Self::send_media), refusing every other verb
    /// honestly rather than dropping it.
    async fn send_verb(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
    ) -> SendResult {
        if let Some(adapter) = self.adapter() {
            return send_verb_on_adapter_with(adapter, chat_id, verb, reply_to, 0, None).await;
        }
        match verb {
            OutboundVerb::Text { body } => self.send(chat_id, body).await,
            OutboundVerb::Media { media } => self.send_media(chat_id, media, reply_to).await,
            _ => SendResult::failed(
                "this platform does not support this verb",
                Some("bad_format"),
            ),
        }
    }

    /// Send one outbound verb while preserving the inbound event's adapter metadata (thread id,
    /// chat type, reply token, …). The default dispatches through [`adapter`](Self::adapter) when
    /// present; platforms without an adapter fall back to [`send_verb`](Self::send_verb).
    async fn send_verb_with_metadata(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        if let Some(adapter) = self.adapter() {
            return send_verb_on_adapter_with(adapter, chat_id, verb, reply_to, 0, metadata).await;
        }
        let _ = metadata;
        self.send_verb(chat_id, verb, reply_to).await
    }

    /// [`send_verb_from`](Self::send_verb_from) with the event metadata preserved across retries.
    async fn send_verb_from_with_metadata(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        skip_chunks: u32,
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        if skip_chunks == 0 {
            return self
                .send_verb_with_metadata(chat_id, verb, reply_to, metadata)
                .await;
        }
        if let Some(adapter) = self.adapter() {
            return send_verb_on_adapter_with(
                adapter,
                chat_id,
                verb,
                reply_to,
                skip_chunks,
                metadata,
            )
            .await;
        }
        self.send_verb_from(chat_id, verb, reply_to, skip_chunks)
            .await
    }

    /// Send one outbound verb, resuming from `skip_chunks` when a previous attempt already
    /// delivered an initial prefix (`partial_overflow`).
    ///
    /// When `skip_chunks == 0`, this dispatches identically to [`send_verb`](Self::send_verb).
    /// When `skip_chunks > 0` on a text verb, adapter-backed platforms forward
    /// `{"skip_chunks": skip_chunks}` in `metadata` and omit `reply_to` (only the opening chunk
    /// carries the reply anchor), so adapters honoring `skip_chunks` send only the tail while
    /// adapters that ignore `metadata` fall back to resending the full body.
    async fn send_verb_from(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        skip_chunks: u32,
    ) -> SendResult {
        if skip_chunks == 0 {
            return self.send_verb(chat_id, verb, reply_to).await;
        }
        if let Some(adapter) = self.adapter() {
            return send_verb_on_adapter_from(adapter, chat_id, verb, reply_to, skip_chunks).await;
        }
        self.send_verb(chat_id, verb, reply_to).await
    }
}

/// Dispatch one verb onto a wrapped [`PlatformAdapter`]. Reactions report through [`SendResult`]
/// even though the adapter answers `bool`: `false` is a refusal, never a silent drop.
async fn send_verb_on_adapter(
    adapter: &dyn PlatformAdapter,
    chat_id: &str,
    verb: &OutboundVerb,
    reply_to: Option<&str>,
) -> SendResult {
    send_verb_on_adapter_with(adapter, chat_id, verb, reply_to, 0, None).await
}

async fn send_verb_on_adapter_from(
    adapter: &dyn PlatformAdapter,
    chat_id: &str,
    verb: &OutboundVerb,
    reply_to: Option<&str>,
    skip_chunks: u32,
) -> SendResult {
    send_verb_on_adapter_with(adapter, chat_id, verb, reply_to, skip_chunks, None).await
}

async fn send_verb_on_adapter_with(
    adapter: &dyn PlatformAdapter,
    chat_id: &str,
    verb: &OutboundVerb,
    reply_to: Option<&str>,
    skip_chunks: u32,
    metadata: Option<&serde_json::Value>,
) -> SendResult {
    match verb {
        OutboundVerb::Text { body } => {
            let mut merged = serde_json::Map::new();
            match metadata {
                Some(serde_json::Value::Object(map)) => {
                    merged.extend(map.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
                Some(other) => {
                    merged.insert("context".to_string(), other.clone());
                }
                None => {}
            }
            let reply_to = if skip_chunks > 0 {
                merged.insert(
                    "skip_chunks".to_string(),
                    serde_json::Value::from(skip_chunks),
                );
                None
            } else {
                reply_to
            };
            let metadata = if merged.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(merged))
            };
            adapter.send(chat_id, body, reply_to, metadata).await
        }
        OutboundVerb::Media { media } => adapter.send_media(chat_id, media, reply_to).await,
        OutboundVerb::Reaction {
            message_id,
            emoji,
            remove,
        } => {
            let reacted = if *remove {
                adapter.remove_reaction(chat_id, message_id, emoji).await
            } else {
                adapter.add_reaction(chat_id, message_id, emoji).await
            };
            if reacted {
                SendResult::ok(message_id.clone())
            } else {
                SendResult::failed("the platform refused the reaction", Some("bad_format"))
            }
        }
        OutboundVerb::Poll { question, options } => {
            adapter.send_poll(chat_id, question, options).await
        }
        OutboundVerb::Card { payload } => adapter.send_card(chat_id, payload).await,
        OutboundVerb::Draft { draft_id, content } => {
            adapter.send_draft(chat_id, *draft_id, content).await
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostStats {
    pub events: u64,
    pub replies: u64,
    pub errors: u64,
}

/// How often the delivery-ledger sweep runs: reclaim stale claims, then send due rows.
const LEDGER_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Rows one sweep may claim.
const LEDGER_SWEEP_BATCH: usize = 16;

/// Consecutive `next_events` failures before a reconnect is attempted. A lone transport blip is
/// already covered by the read backoff, so re-dialling a socket waits for a pattern, not one
/// error — and a platform whose failure is auth-shaped keeps failing loudly either way.
const RECONNECT_AFTER_FAILURES: u32 = 2;
/// Read-failure backoff mirrors the provider retry ladder in `vikram-runtime`: 0.5s doubling to
/// a 4s ceiling, with the same ±20% wobble so parallel platforms do not retry in lockstep.
const READ_BACKOFF_BASE_MS: u64 = 500;
const READ_BACKOFF_MAX_MS: u64 = 4000;

/// Exponential backoff for a failed `next_events`: 0.5s, 1s, 2s, then 4s.
fn read_backoff(failures: u32) -> std::time::Duration {
    let doublings = failures.saturating_sub(1).min(3);
    std::time::Duration::from_millis(
        READ_BACKOFF_BASE_MS
            .saturating_mul(1u64 << doublings)
            .min(READ_BACKOFF_MAX_MS),
    )
}

/// ±20% jitter on a backoff, applied where the sleep happens (same shape as
/// `vikram-runtime`'s `jittered`).
fn jittered(delay: std::time::Duration) -> std::time::Duration {
    let millis = delay.as_millis() as u64;
    let spread = (millis / 5).max(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    let offset = (nanos % (spread * 2 + 1)) as i64 - spread as i64;
    std::time::Duration::from_millis((millis as i64 + offset).max(1) as u64)
}

/// Write the platform's current inbound cursor to the ledger when it changed. `last` tracks the
/// last value written so an unchanged cursor costs no statement.
fn persist_cursor(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: &DeliveryLedger,
    last: &mut Option<(String, String)>,
) {
    let Some((scope, value)) = platform.cursor() else {
        return;
    };
    if last.as_ref() == Some(&(scope.clone(), value.clone())) {
        return;
    }
    match ledger.set_cursor(platform.name(), &scope, &value, now_unix()) {
        Ok(()) => *last = Some((scope, value)),
        Err(err) => eprintln!("[gateway:{}] cursor persist failed: {err}", platform.name()),
    }
}

/// Load every persisted cursor for the platform into it before the first poll, and return the
/// platform's current cursor so the caller can skip rewriting it unchanged.
fn seed_cursors(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
) -> Option<(String, String)> {
    let Some(ledger) = ledger else {
        return platform.cursor();
    };
    match ledger.cursors(platform.name()) {
        Ok(saved) => {
            for (scope, value) in saved {
                platform.seed_cursor(&scope, &value);
            }
        }
        Err(err) => eprintln!("[gateway:{}] cursor restore failed: {err}", platform.name()),
    }
    platform.cursor()
}

/// Serve one platform until `stop` flips to `true`.
///
/// Replies go through an in-memory [`DeliveryLedger`]: a failed send is recorded and retried by
/// the sweep instead of being dropped. [`serve_with_ledger`] is the entry point for a caller that
/// can supply a file-backed ledger (the documented `gateway_state.db`).
pub async fn serve(
    platform: Arc<dyn GatewayPlatform>,
    handler: ReplyHandler,
    stop: watch::Receiver<bool>,
) -> HostStats {
    let ledger = match DeliveryLedger::in_memory() {
        Ok(ledger) => Some(Arc::new(ledger)),
        Err(err) => {
            eprintln!(
                "[gateway] in-memory delivery ledger unavailable: {err}; replies are sent without retry"
            );
            None
        }
    };
    serve_with_ledger(platform, handler, stop, ledger).await
}

/// [`serve`] with a caller-supplied ledger. `None` disables the ledger and keeps the legacy
/// send-and-forget path.
pub async fn serve_with_ledger(
    platform: Arc<dyn GatewayPlatform>,
    handler: ReplyHandler,
    mut stop: watch::Receiver<bool>,
    ledger: Option<Arc<DeliveryLedger>>,
) -> HostStats {
    let sweep = ledger
        .as_ref()
        .map(|ledger| spawn_ledger_sweep(Arc::clone(&platform), Arc::clone(ledger), stop.clone()));
    let mut stats = HostStats::default();
    let mut reply_seq = 0u64;
    // Resume from the persisted inbound cursor so a restart does not replay the platform's
    // backlog (Telegram replays getUpdates, ntfy reads since=all, Matrix does a full /sync).
    let mut last_cursor = seed_cursors(&platform, ledger.as_deref());
    let mut read_failures = 0u32;
    loop {
        if *stop.borrow() {
            break;
        }
        let events = match platform.next_events().await {
            Ok(events) => {
                read_failures = 0;
                events
            }
            Err(err) => {
                stats.errors += 1;
                read_failures = read_failures.saturating_add(1);
                eprintln!("[gateway:{}] read failed: {err}", platform.name());
                if let Some(fatal) = platform.fatal_error() {
                    eprintln!(
                        "[gateway:{}] fatal platform condition, stopping without reconnect: {fatal}",
                        platform.name()
                    );
                    break;
                }
                if read_failures >= RECONNECT_AFTER_FAILURES {
                    // Flush cursor progress first so a rebuilt transport resumes at the last
                    // handled update, not the last persisted batch.
                    if let Some(ledger) = ledger.as_deref() {
                        persist_cursor(&platform, ledger, &mut last_cursor);
                    }
                    // A dead socket needs more than a pause: give the platform a chance to
                    // re-dial. Auth/credential failures come back as `Err` here and simply
                    // keep backing off — they are reported, never swallowed.
                    match platform.reconnect().await {
                        Ok(()) => {
                            eprintln!("[gateway:{}] transport re-established", platform.name())
                        }
                        Err(reason) => {
                            eprintln!("[gateway:{}] reconnect failed: {reason}", platform.name())
                        }
                    }
                }
                if wait_or_stop(&mut stop, jittered(read_backoff(read_failures))).await {
                    break;
                }
                continue;
            }
        };
        // A platform that answers "nothing yet" immediately would otherwise spin; a short pause
        // is enough because real long-poll transports already block server-side.
        if events.is_empty() && wait_or_stop(&mut stop, std::time::Duration::from_millis(250)).await
        {
            break;
        }
        for event in events {
            if *stop.borrow() {
                break;
            }
            let chat_id = event.source.chat_id.clone();
            // The platform message id is the ledger identity when the adapter supplied one
            // (hermes uses it so a redelivered update cannot enqueue a second reply); without
            // one, a unique id per reply keeps distinct answers distinct. Message ids are only
            // unique per chat — Telegram numbers them per chat — so the id is namespaced by
            // platform and chat: two chats' message "5" must not share one ledger row, or the
            // second reply's enqueue is swallowed by ON CONFLICT and never sent.
            let ledger_id = event
                .ledger_message_id
                .clone()
                .or_else(|| event.message_id.clone())
                .map(|id| format!("{}:{chat_id}:{id}", platform.name()))
                .unwrap_or_else(|| {
                    reply_seq += 1;
                    format!("{}:{chat_id}:{}:{reply_seq}", platform.name(), now_unix())
                });
            stats.events += 1;
            let reply_to = reply_anchor_for_event(&event);
            let send_metadata = send_metadata_for_event(&event);
            let reply = (handler)(event).await;
            if let Some(text) = reply {
                if text.trim().is_empty() {
                    continue;
                }
                deliver_text(
                    &platform,
                    ledger.as_deref(),
                    &ledger_id,
                    &chat_id,
                    &text,
                    reply_to.as_deref(),
                    send_metadata.as_ref(),
                    &mut stats,
                )
                .await;
            }
        }
        // The batch was fully handled, so its cursor is safe to persist: a crash now replays at
        // most nothing, while persisting earlier could skip events the handler never saw. A stop
        // mid-batch skips the write on purpose — the unprocessed tail is refetched next run.
        if !*stop.borrow()
            && let Some(ledger) = ledger.as_deref()
        {
            persist_cursor(&platform, ledger, &mut last_cursor);
        }
    }
    if let Some(task) = sweep {
        task.abort();
    }
    stats
}

/// Send one reply. With a ledger the send is claim-then-record so a failure becomes a retryable
/// row; without one (or when the ledger itself errors) the legacy direct send is preserved.
async fn deliver_text(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    ledger_id: &str,
    chat_id: &str,
    text: &str,
    reply_to: Option<&str>,
    metadata: Option<&serde_json::Value>,
    stats: &mut HostStats,
) {
    let verb = OutboundVerb::text(text);
    // `None` means the ledger already owns the row; the sweep delivers it.
    if let Some(result) = deliver_verb_inner(
        platform, ledger, ledger_id, chat_id, &verb, reply_to, metadata,
    )
    .await
    {
        record_send_stats(stats, platform.name(), chat_id, &result);
    }
}

/// Hermes `_reply_anchor_for_event`: the override wins; synthetic/internal events have none;
/// Telegram forum topics route by topic metadata rather than replying to the topic seed.
fn reply_anchor_for_event(event: &MessageEvent) -> Option<String> {
    if let Some(override_id) = &event.reply_anchor_override {
        return Some(override_id.clone());
    }
    if event.internal {
        return None;
    }
    let platform = event.source.platform.as_str();
    if platform == "telegram" && event.source.thread_id.is_some() {
        if event.source.chat_type != "dm" {
            return None;
        }
        return event
            .message_id
            .clone()
            .or_else(|| event.reply_to_message_id.clone());
    }
    event
        .message_id
        .clone()
        .or_else(|| event.reply_to_message_id.clone())
}

/// Hermes `_thread_metadata_for_event` plus the event's own platform metadata (QQBot
/// `chat_type`, WeCom `req_id`, …), so replies keep routing/threading context.
pub fn send_metadata_for_event(event: &MessageEvent) -> Option<serde_json::Value> {
    let mut map = serde_json::Map::new();
    for (key, value) in &event.metadata {
        map.insert(key.clone(), value.clone());
    }
    let platform = event.source.platform.as_str();
    if let Some(thread_id) = &event.source.thread_id {
        map.entry("thread_id".to_string())
            .or_insert_with(|| serde_json::Value::String(thread_id.clone()));
        if platform == "telegram" && event.source.chat_type == "dm" {
            map.insert(
                "telegram_dm_topic_reply_fallback".to_string(),
                serde_json::Value::Bool(true),
            );
            if !thread_id.is_empty() && thread_id != "1" {
                map.insert(
                    "direct_messages_topic_id".to_string(),
                    serde_json::Value::String(thread_id.clone()),
                );
            }
            if let Some(anchor) = reply_anchor_for_event(event) {
                map.insert(
                    "telegram_reply_to_message_id".to_string(),
                    serde_json::Value::String(anchor),
                );
            }
        }
    }
    if platform == "slack"
        && let Some(scope_id) = &event.source.scope_id
    {
        map.entry("slack_team_id".to_string())
            .or_insert_with(|| serde_json::Value::String(scope_id.clone()));
    }
    if map.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(map))
    }
}

/// Send one outbound verb — text, media, reaction, poll, card or draft — through the delivery
/// ledger when one is supplied, so retries and dedup apply exactly as they do for text replies.
///
/// The returned [`SendResult`] describes the send this call performed. When the ledger already
/// owns the row — delivered, in flight, or waiting out flood control — no second send happens
/// and the result reports the ledger id as its message id.
pub async fn deliver_verb(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    ledger_id: &str,
    chat_id: &str,
    verb: &OutboundVerb,
    reply_to: Option<&str>,
) -> SendResult {
    match deliver_verb_inner(platform, ledger, ledger_id, chat_id, verb, reply_to, None).await {
        Some(result) => result,
        None => SendResult::ok(ledger_id),
    }
}

/// The shared claim-then-record path. `None` means the ledger already owns the row and this
/// call performed no send.
async fn deliver_verb_inner(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    ledger_id: &str,
    chat_id: &str,
    verb: &OutboundVerb,
    reply_to: Option<&str>,
    metadata: Option<&serde_json::Value>,
) -> Option<SendResult> {
    let Some(ledger) = ledger else {
        return Some(
            platform
                .send_verb_with_metadata(chat_id, verb, reply_to, metadata)
                .await,
        );
    };
    let now = now_unix();
    let delivery = NewDelivery::for_verb(ledger_id, platform.name(), chat_id, verb.clone())
        .reply_to_opt(reply_to)
        .with_metadata(metadata);
    if let Err(err) = ledger.enqueue(delivery, now) {
        eprintln!(
            "[gateway:{}] delivery ledger enqueue failed: {err}; sending directly",
            platform.name()
        );
        return Some(
            platform
                .send_verb_with_metadata(chat_id, verb, reply_to, metadata)
                .await,
        );
    }
    match ledger.claim(ledger_id, now) {
        Ok(Some(entry)) => {
            let result = platform
                .send_verb_from_with_metadata(
                    chat_id,
                    verb,
                    reply_to,
                    entry.delivered_chunks,
                    metadata,
                )
                .await;
            if let Err(err) = ledger.record_send_result(ledger_id, &result, now_unix()) {
                eprintln!(
                    "[gateway:{}] delivery ledger record failed for {ledger_id}: {err}",
                    platform.name()
                );
            }
            Some(result)
        }
        // The row is already delivered, in flight, or waiting out flood control: the ledger
        // (and the sweep) owns it now, so a duplicate event must not send a second copy.
        Ok(None) => None,
        Err(err) => {
            eprintln!(
                "[gateway:{}] delivery ledger claim failed for {ledger_id}: {err}; sending directly",
                platform.name()
            );
            Some(
                platform
                    .send_verb_with_metadata(chat_id, verb, reply_to, metadata)
                    .await,
            )
        }
    }
}

fn record_send_stats(
    stats: &mut HostStats,
    platform_name: &str,
    chat_id: &str,
    result: &SendResult,
) {
    if result.success {
        stats.replies += 1;
    } else {
        stats.errors += 1;
        eprintln!(
            "[gateway:{platform_name}] reply to {chat_id} failed: {}",
            result
                .error
                .clone()
                .unwrap_or_else(|| "unknown error".into())
        );
    }
}

/// Background task owning retries: reclaim rows a dead send stranded, then claim and send every
/// due row through the same platform transport. Stops when `stop` flips or the task is aborted.
fn spawn_ledger_sweep(
    platform: Arc<dyn GatewayPlatform>,
    ledger: Arc<DeliveryLedger>,
    mut stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(LEDGER_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    sweep_once(&platform, &ledger, now_unix()).await;
                }
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

/// One sweep pass. `now` is explicit so tests are deterministic.
///
/// Resumed rows forward `entry.delivered_chunks` through [`GatewayPlatform::send_verb_from`]
/// (carrying `{"skip_chunks": delivered_chunks}` in adapter metadata and dropping `reply_to`
/// when `delivered_chunks > 0`). Adapters that honor `skip_chunks` resend only the undelivered
/// tail; adapters whose `send` currently ignores metadata still resend the full body because
/// chunk boundaries live inside each adapter.
async fn sweep_once(platform: &Arc<dyn GatewayPlatform>, ledger: &DeliveryLedger, now: i64) {
    if let Err(err) = ledger.reclaim_stale(now) {
        eprintln!("[gateway:{}] ledger reclaim failed: {err}", platform.name());
    }
    let claimed = match ledger.claim_due(now, LEDGER_SWEEP_BATCH) {
        Ok(claimed) => claimed,
        Err(err) => {
            eprintln!("[gateway:{}] ledger claim failed: {err}", platform.name());
            return;
        }
    };
    for entry in claimed {
        let result = platform
            .send_verb_from_with_metadata(
                &entry.chat_id,
                &entry.verb,
                entry.reply_to.as_deref(),
                entry.delivered_chunks,
                entry.metadata.as_ref(),
            )
            .await;
        if let Err(err) = ledger.record_send_result(&entry.ledger_id, &result, now_unix()) {
            eprintln!(
                "[gateway:{}] ledger record failed for {}: {err}",
                platform.name(),
                entry.ledger_id
            );
        }
        if !result.success {
            eprintln!(
                "[gateway:{}] ledger retry to {} failed: {}",
                platform.name(),
                entry.chat_id,
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            );
        }
    }
}

async fn wait_or_stop(stop: &mut watch::Receiver<bool>, duration: std::time::Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        changed = stop.changed() => changed.is_err() || *stop.borrow(),
    }
}

// ---------------------------------------------------------------------------------------------
// Adapter wrappers. Each owns the cursor the adapter's poll method needs.
// ---------------------------------------------------------------------------------------------

/// Rebuilds a platform's inbound transport after a fatal read error. The closure re-runs the
/// platform's dial-and-handshake (socket connect plus `connect(true)`), so a dead WebSocket or
/// dropped stream is replaced instead of leaving the platform dead until restart. It must return
/// `Err` when the failure is not transport-shaped — a rejected credential stays a loud failure.
pub type PlatformRebuild = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn GatewayPlatform>, String>> + Send>>
        + Send
        + Sync,
>;

/// A platform plus its rebuild closure: the reconnect supervisor's half. `next_events`, `send`
/// and friends delegate to the current inner platform; [`reconnect`](GatewayPlatform::reconnect)
/// swaps in a freshly built one, carrying the inbound cursor across so a re-dialed transport
/// resumes at the last handled update instead of replaying the backlog.
///
/// `adapter()` stays `None` on purpose: it cannot hand out a reference into the mutex, and
/// `send_verb` delegates to the inner platform, which dispatches through its own adapter.
pub struct ReconnectablePlatform {
    name: String,
    current: Mutex<Arc<dyn GatewayPlatform>>,
    rebuild: PlatformRebuild,
}

impl ReconnectablePlatform {
    pub fn new(platform: Arc<dyn GatewayPlatform>, rebuild: PlatformRebuild) -> Arc<Self> {
        Arc::new(Self {
            name: platform.name().to_string(),
            current: Mutex::new(platform),
            rebuild,
        })
    }

    fn current(&self) -> Arc<dyn GatewayPlatform> {
        Arc::clone(&self.current.lock().unwrap_or_else(|err| err.into_inner()))
    }
}

#[async_trait]
impl GatewayPlatform for ReconnectablePlatform {
    fn name(&self) -> &str {
        &self.name
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        self.current().next_events().await
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.current().send(chat_id, content).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.current().send_media(chat_id, media, reply_to).await
    }

    async fn send_verb(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.current().send_verb(chat_id, verb, reply_to).await
    }

    async fn send_verb_with_metadata(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        self.current()
            .send_verb_with_metadata(chat_id, verb, reply_to, metadata)
            .await
    }

    async fn send_verb_from(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        skip_chunks: u32,
    ) -> SendResult {
        self.current()
            .send_verb_from(chat_id, verb, reply_to, skip_chunks)
            .await
    }

    async fn send_verb_from_with_metadata(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        skip_chunks: u32,
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        self.current()
            .send_verb_from_with_metadata(chat_id, verb, reply_to, skip_chunks, metadata)
            .await
    }

    fn supports_typing(&self) -> bool {
        self.current().supports_typing()
    }

    async fn send_typing(&self, chat_id: &str, metadata: Option<serde_json::Value>) {
        self.current().send_typing(chat_id, metadata).await;
    }

    async fn stop_typing(&self, chat_id: &str) {
        self.current().stop_typing(chat_id).await;
    }

    async fn shutdown(&self) {
        self.current().shutdown().await;
    }

    fn fatal_error(&self) -> Option<String> {
        self.current().fatal_error()
    }

    async fn reconnect(&self) -> Result<(), String> {
        if let Some(fatal) = self.current().fatal_error() {
            return Err(fatal);
        }
        let previous = self.current();
        let cursor = previous.cursor();
        let rebuilt = (self.rebuild)().await?;
        if let Some((scope, value)) = cursor {
            rebuilt.seed_cursor(&scope, &value);
        }
        *self.current.lock().unwrap_or_else(|err| err.into_inner()) = rebuilt;
        Ok(())
    }

    fn cursor(&self) -> Option<(String, String)> {
        self.current().cursor()
    }

    fn seed_cursor(&self, scope: &str, value: &str) {
        self.current().seed_cursor(scope, value);
    }
}

pub struct TelegramPlatform {
    adapter: TelegramAdapter,
    cursor: Mutex<Option<i64>>,
}

impl TelegramPlatform {
    pub fn new(adapter: TelegramAdapter) -> Self {
        Self {
            adapter,
            cursor: Mutex::new(None),
        }
    }
}

#[async_trait]
impl GatewayPlatform for TelegramPlatform {
    fn name(&self) -> &str {
        "telegram"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let offset = *self.cursor.lock().unwrap_or_else(|err| err.into_inner());
        let updates = self.adapter.poll_once(offset, 25).await?;
        let mut events = Vec::with_capacity(updates.len());
        let mut next = offset;
        for update in updates {
            next = Some(match next {
                Some(current) => current.max(update.update_id + 1),
                None => update.update_id + 1,
            });
            events.push(update.event);
        }
        if next != offset {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = next;
        }
        Ok(events)
    }

    /// The `getUpdates` offset (next `update_id`), platform-global: `""` scope.
    fn cursor(&self) -> Option<(String, String)> {
        self.cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .map(|offset| (String::new(), offset.to_string()))
    }

    fn seed_cursor(&self, _scope: &str, value: &str) {
        if let Ok(offset) = value.parse::<i64>() {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(offset);
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct SignalPlatform {
    adapter: SignalAdapter,
}

impl SignalPlatform {
    pub fn new(adapter: SignalAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for SignalPlatform {
    fn name(&self) -> &str {
        "signal"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let mut events = self.adapter.poll_once(20).await?;
        self.adapter.resolve_inbound_media(&mut events).await;
        Ok(events)
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct NtfyPlatform {
    adapter: NtfyAdapter,
    cursor: Mutex<Option<String>>,
}

impl NtfyPlatform {
    pub fn new(adapter: NtfyAdapter) -> Self {
        Self {
            adapter,
            cursor: Mutex::new(None),
        }
    }
}

#[async_trait]
impl GatewayPlatform for NtfyPlatform {
    fn name(&self) -> &str {
        "ntfy"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let since = self
            .cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let events = self.adapter.poll_once(since.as_deref()).await?;
        if let Some(last) = events.last()
            && let Some(id) = last.message_id.clone()
        {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(id);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        Ok(events)
    }

    /// The ntfy `since` cursor (last message id), platform-global: `""` scope.
    fn cursor(&self) -> Option<(String, String)> {
        self.cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .map(|id| (String::new(), id))
    }

    fn seed_cursor(&self, _scope: &str, value: &str) {
        if !value.trim().is_empty() {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(value.to_string());
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }
}

pub struct WeixinPlatform {
    adapter: WeixinAdapter,
    cursor: Mutex<Option<String>>,
}

impl WeixinPlatform {
    pub fn new(adapter: WeixinAdapter) -> Self {
        Self {
            adapter,
            cursor: Mutex::new(None),
        }
    }
}

#[async_trait]
impl GatewayPlatform for WeixinPlatform {
    fn name(&self) -> &str {
        "weixin"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let since = self
            .cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let (events, next) = self.adapter.poll_once(since.as_deref()).await?;
        *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(next);
        Ok(events)
    }

    /// The `get_updates_buf` sync cursor, platform-global: `""` scope.
    fn cursor(&self) -> Option<(String, String)> {
        self.cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .map(|buf| (String::new(), buf))
    }

    fn seed_cursor(&self, _scope: &str, value: &str) {
        *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(value.to_string());
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct SimplexPlatform {
    adapter: SimplexAdapter,
}

impl SimplexPlatform {
    pub fn new(adapter: SimplexAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for SimplexPlatform {
    fn name(&self) -> &str {
        "simplex"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self.adapter.next_event().await?.into_iter().collect())
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }
}

pub struct IrcPlatform {
    adapter: IrcAdapter,
}

impl IrcPlatform {
    pub fn new(adapter: IrcAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for IrcPlatform {
    fn name(&self) -> &str {
        "irc"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self.adapter.next_event().await?.into_iter().collect())
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }
}

/// A platform whose inbound events are pushed by an ingress route rather than polled. Used for
/// wake-only bridges (raft) and anything else that answers HTTP but does not speak a pull protocol.
pub struct ChannelPlatform {
    name: &'static str,
    receiver: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<MessageEvent>>,
    refusal: &'static str,
}

impl ChannelPlatform {
    pub fn new(
        name: &'static str,
        receiver: tokio::sync::mpsc::Receiver<MessageEvent>,
        refusal: &'static str,
    ) -> Self {
        Self {
            name,
            receiver: tokio::sync::Mutex::new(receiver),
            refusal,
        }
    }
}

#[async_trait]
impl GatewayPlatform for ChannelPlatform {
    fn name(&self) -> &str {
        self.name
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let mut receiver = self.receiver.lock().await;
        match receiver.recv().await {
            Some(event) => Ok(vec![event]),
            None => Err("event channel closed".to_string()),
        }
    }

    async fn send(&self, _chat_id: &str, _content: &str) -> SendResult {
        SendResult::failed(self.refusal, None)
    }
}

pub struct YuanbaoPlatform {
    adapter: YuanbaoAdapter,
}

impl YuanbaoPlatform {
    pub fn new(adapter: YuanbaoAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for YuanbaoPlatform {
    fn name(&self) -> &str {
        "yuanbao"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self
            .adapter
            .next_event()
            .await
            .map_err(|err| err.to_string())?
            .into_iter()
            .collect())
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct BuzzPlatform {
    adapter: BuzzAdapter,
}

impl BuzzPlatform {
    pub fn new(adapter: BuzzAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for BuzzPlatform {
    fn name(&self) -> &str {
        "buzz"
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self
            .adapter
            .next_event()
            .await
            .map_err(|err| err.to_string())?
            .into_iter()
            .collect())
    }

    /// The whole [`BuzzCursorStore`] as JSON under the `""` scope: the store already carries
    /// per-channel `last_ts`/`seen` state keyed to this identity and relay, which is exactly
    /// what `restore_cursors` needs to close the restart gap.
    fn cursor(&self) -> Option<(String, String)> {
        let store = self.adapter.cursors();
        (!store.channels.is_empty()).then(|| (String::new(), store.to_json().to_string()))
    }

    fn seed_cursor(&self, _scope: &str, value: &str) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(value) else {
            return;
        };
        if let Some(store) = crate::platforms::buzz::BuzzCursorStore::from_json(&json) {
            self.adapter.restore_cursors(&store);
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }
}

/// DingTalk replies go to the per-message `sessionWebhook` carried by the inbound callback, so the
/// host remembers the newest webhook per conversation. An expired or unknown webhook fails the
/// send truthfully; nothing is reported delivered.
#[derive(Debug, Clone)]
struct CachedDingTalkWebhook {
    url: String,
    expires_at_ms: Option<i64>,
}

pub struct DingTalkStreamPlatform {
    stream: DingTalkStream,
    webhooks: std::sync::Mutex<std::collections::BTreeMap<String, CachedDingTalkWebhook>>,
}

impl DingTalkStreamPlatform {
    pub fn new(stream: DingTalkStream) -> Self {
        Self {
            stream,
            webhooks: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// The AI Card / emotion lifecycle over this stream's OpenAPI token cache.
    pub fn cards(&self) -> &DingTalkCards {
        self.stream.cards()
    }

    /// The raw OpenAPI client backing cards and reactions.
    pub fn openapi(&self) -> &DingTalkOpenApi {
        self.stream.openapi()
    }

    /// A card action callback received while polling events, if any.
    pub fn take_card_callback(&self) -> Option<CardCallback> {
        self.stream.take_card_callback()
    }

    /// Whether the underlying stream currently holds a socket.
    pub fn is_connected(&self) -> bool {
        self.stream.is_connected()
    }

    /// Send one message through the stream's card-first/webhook-fallback path.
    pub async fn send_message(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        session_webhook: Option<&str>,
    ) -> SendResult {
        self.stream
            .send_message(chat_id, content, reply_to, session_webhook)
            .await
    }

    /// Stream or finalize an AI Card message.
    pub async fn edit_message(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        finalize: bool,
    ) -> SendResult {
        self.stream
            .edit_message(chat_id, message_id, content, finalize)
            .await
    }

    /// Add a text emotion to a message.
    pub async fn add_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> SendResult {
        self.stream
            .add_reaction(conversation_id, message_id, emoji)
            .await
    }

    /// Recall a text emotion from a message.
    pub async fn remove_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> SendResult {
        self.stream
            .remove_reaction(conversation_id, message_id, emoji)
            .await
    }

    /// Finalize every open streaming card, returning per-card failures.
    pub async fn finalize_open_cards(&self) -> Vec<(String, String, DingTalkOpenApiError)> {
        self.stream.finalize_open_cards().await
    }

    /// Close the websocket and finalize every open streaming card.
    pub async fn disconnect(&self) -> Vec<(String, String, DingTalkOpenApiError)> {
        self.stream.disconnect().await
    }

    fn webhook_expired(entry: &CachedDingTalkWebhook) -> bool {
        const SAFETY_MARGIN_MS: i64 = 5 * 60 * 1000;
        let Some(expires) = entry.expires_at_ms else {
            return false;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        now_ms.saturating_add(SAFETY_MARGIN_MS) >= expires
    }

    async fn reply_via_metadata_or_cache(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        if let Some(metadata) = metadata {
            if let Some(url) = metadata
                .get("session_webhook")
                .and_then(|value| value.as_str())
            {
                let entry = CachedDingTalkWebhook {
                    url: url.to_string(),
                    expires_at_ms: metadata
                        .get("session_webhook_expired_time")
                        .and_then(|value| value.as_i64()),
                };
                if !Self::webhook_expired(&entry) {
                    // Prefer an AI Card when configured and the inbound message context is
                    // cached; the stream falls back to the markdown webhook and fires the Done
                    // reaction for a final reply (`reply_to.is_some()`).
                    return self
                        .stream
                        .send_message(chat_id, content, reply_to, Some(&entry.url))
                        .await;
                }
            }
        }
        let entry = self
            .webhooks
            .lock()
            .ok()
            .and_then(|webhooks| webhooks.get(chat_id).cloned());
        match entry {
            Some(entry) if !Self::webhook_expired(&entry) => {
                self.stream
                    .send_message(chat_id, content, reply_to, Some(&entry.url))
                    .await
            }
            Some(_) => {
                if let Ok(mut webhooks) = self.webhooks.lock() {
                    webhooks.remove(chat_id);
                }
                SendResult::failed(
                    format!("DingTalk session webhook for {chat_id} expired"),
                    Some("unknown"),
                )
            }
            None => SendResult::failed(
                format!("no DingTalk session webhook for {chat_id}"),
                Some("unknown"),
            ),
        }
    }
}

#[async_trait]
impl GatewayPlatform for DingTalkStreamPlatform {
    fn name(&self) -> &str {
        "dingtalk"
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let Some(event) = self
            .stream
            .next_event()
            .await
            .map_err(|err| err.to_string())?
        else {
            return Ok(Vec::new());
        };
        if let Some(webhook) = event
            .metadata
            .get("session_webhook")
            .and_then(|value| value.as_str())
            && let Ok(mut webhooks) = self.webhooks.lock()
        {
            // The map is a cache of the newest webhook per chat — bounded so a long-running
            // gateway can't grow it forever. An evicted chat simply re-registers on its next
            // inbound message.
            const MAX_WEBHOOKS: usize = 4096;
            if webhooks.len() >= MAX_WEBHOOKS {
                webhooks.pop_first();
            }
            webhooks.insert(
                event.source.chat_id.clone(),
                CachedDingTalkWebhook {
                    url: webhook.to_string(),
                    expires_at_ms: event
                        .metadata
                        .get("session_webhook_expired_time")
                        .and_then(|value| value.as_i64()),
                },
            );
        }
        Ok(vec![event])
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.reply_via_metadata_or_cache(chat_id, content, None, None)
            .await
    }

    async fn send_verb_with_metadata(
        &self,
        chat_id: &str,
        verb: &OutboundVerb,
        reply_to: Option<&str>,
        metadata: Option<&serde_json::Value>,
    ) -> SendResult {
        if let OutboundVerb::Text { body } = verb {
            return self
                .reply_via_metadata_or_cache(chat_id, body, reply_to, metadata)
                .await;
        }
        self.send_verb(chat_id, verb, reply_to).await
    }

    async fn shutdown(&self) {
        for (chat_id, card_id, err) in self.stream.disconnect().await {
            eprintln!(
                "[gateway:dingtalk] card finalize failed at shutdown for chat {chat_id} card {card_id}: {err}"
            );
        }
    }
}

pub struct PhotonPlatform {
    adapter: PhotonAdapter,
    source: Arc<dyn SseSource>,
}

impl PhotonPlatform {
    /// The sidecar stream is injected, so the platform is testable without a sidecar process.
    pub fn new(adapter: PhotonAdapter, source: Arc<dyn SseSource>) -> Self {
        Self { adapter, source }
    }
}

#[async_trait]
impl GatewayPlatform for PhotonPlatform {
    fn name(&self) -> &str {
        "photon"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self
            .adapter
            .next_event(self.source.as_ref())
            .await?
            .into_iter()
            .collect())
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct EmailPlatform {
    adapter: EmailAdapter,
}

impl EmailPlatform {
    pub fn new(adapter: EmailAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for EmailPlatform {
    fn name(&self) -> &str {
        "email"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        self.adapter.poll_once().await
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct A2aPlatform {
    engine: Arc<A2aEngine>,
    sender: tokio::sync::mpsc::Sender<MessageEvent>,
    receiver: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<MessageEvent>>,
    /// contextId → task id, so a reply can complete the task the HTTP request created.
    tasks: Mutex<std::collections::HashMap<String, String>>,
}

impl A2aPlatform {
    pub fn new(engine: Arc<A2aEngine>) -> Arc<Self> {
        let (sender, receiver) = tokio::sync::mpsc::channel(64);
        Arc::new(Self {
            engine,
            sender,
            receiver: tokio::sync::Mutex::new(receiver),
            tasks: Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// The ingress route's half: every accepted A2A message becomes one turn.
    pub fn sender(&self) -> tokio::sync::mpsc::Sender<MessageEvent> {
        self.sender.clone()
    }

    /// Bind an A2A context to the task the engine created for it.
    pub fn remember(&self, context_id: &str, task_id: &str) {
        if let Ok(mut tasks) = self.tasks.lock() {
            // Bounded like the DingTalk webhook cache: an evicted context simply gets "no A2A
            // task" on reply instead of growing the map forever.
            const MAX_TASKS: usize = 4096;
            if tasks.len() >= MAX_TASKS
                && let Some(oldest) = tasks.keys().next().cloned()
            {
                tasks.remove(&oldest);
            }
            tasks.insert(context_id.to_string(), task_id.to_string());
        }
    }
}

#[async_trait]
impl GatewayPlatform for A2aPlatform {
    fn name(&self) -> &str {
        "a2a"
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let mut receiver = self.receiver.lock().await;
        match receiver.recv().await {
            Some(event) => Ok(vec![event]),
            None => Err("a2a channel closed".to_string()),
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        let task_id = self
            .tasks
            .lock()
            .ok()
            .and_then(|tasks| tasks.get(chat_id).cloned());
        let Some(task_id) = task_id else {
            return SendResult::failed("no A2A task for this context", Some("not_found"));
        };
        match self.engine.complete(&task_id, content) {
            // The binding is spent: the task is complete, so the entry goes with it.
            Some(_) => {
                if let Ok(mut tasks) = self.tasks.lock() {
                    tasks.remove(chat_id);
                }
                SendResult::ok(task_id)
            }
            None => SendResult::failed("A2A task is no longer completable", Some("not_found")),
        }
    }
}

pub struct DiscordPlatform {
    adapter: DiscordAdapter,
    gateway: DiscordGateway,
}

impl DiscordPlatform {
    /// REST for sending, gateway socket for receiving.
    pub fn new(adapter: DiscordAdapter, gateway: DiscordGateway) -> Self {
        Self { adapter, gateway }
    }
}

#[async_trait]
impl GatewayPlatform for DiscordPlatform {
    fn name(&self) -> &str {
        "discord"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self.gateway.next_event().await?.into_iter().collect())
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct MattermostPlatform {
    adapter: MattermostAdapter,
    channel_id: String,
    cursor: Mutex<u64>,
}

impl MattermostPlatform {
    /// Mattermost's REST poll is per channel, so the runner must be told which one to watch.
    pub fn new(adapter: MattermostAdapter, channel_id: impl Into<String>) -> Self {
        Self {
            adapter,
            channel_id: channel_id.into(),
            cursor: Mutex::new(0),
        }
    }
}

#[async_trait]
impl GatewayPlatform for MattermostPlatform {
    fn name(&self) -> &str {
        "mattermost"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let since = *self.cursor.lock().unwrap_or_else(|err| err.into_inner());
        let events = self.adapter.poll_once(&self.channel_id, since).await?;
        // `since` compares on `UpdateAt` strictly (`UpdateAt > since`), and
        // `platform_update_id` carries that stamp, so the high-water mark is the max stamp
        // itself — storing `+1` would skip a post stamped exactly at the bound.
        let next = events
            .iter()
            .filter_map(|event| event.platform_update_id)
            .filter(|stamp| *stamp > 0)
            .max()
            .map(|stamp| stamp as u64)
            .unwrap_or(since);
        if next > since {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = next;
        }
        Ok(events)
    }

    /// The channel's `since` high-water mark, scoped to the watched channel id: the REST poll
    /// is per-channel, so the cursor is too. `0` (never polled) reports `None`.
    fn cursor(&self) -> Option<(String, String)> {
        let since = *self.cursor.lock().unwrap_or_else(|err| err.into_inner());
        (since > 0).then(|| (self.channel_id.clone(), since.to_string()))
    }

    fn seed_cursor(&self, scope: &str, value: &str) {
        if scope != self.channel_id {
            return;
        }
        if let Ok(since) = value.parse::<u64>() {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = since;
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct MatrixPlatform {
    adapter: MatrixAdapter,
    cursor: Mutex<Option<String>>,
}

impl MatrixPlatform {
    pub fn new(adapter: MatrixAdapter) -> Self {
        Self {
            adapter,
            cursor: Mutex::new(None),
        }
    }
}

#[async_trait]
impl GatewayPlatform for MatrixPlatform {
    fn name(&self) -> &str {
        "matrix"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let since = self
            .cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let (mut events, next) = self.adapter.poll_once(since.as_deref(), 25_000).await?;
        if let Some(next) = next {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(next);
        }
        // Matrix authenticated media requires the bearer token; the generic host fetcher has no
        // credentials. Download with the adapter and hand the turn an allowlisted cache file.
        self.adapter.resolve_inbound_media(&mut events).await;
        Ok(events)
    }

    /// The `/sync` `next_batch` token, platform-global: `""` scope.
    fn cursor(&self) -> Option<(String, String)> {
        self.cursor
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
            .map(|token| (String::new(), token))
    }

    fn seed_cursor(&self, _scope: &str, value: &str) {
        if !value.trim().is_empty() {
            *self.cursor.lock().unwrap_or_else(|err| err.into_inner()) = Some(value.to_string());
        }
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct WhatsAppPlatform {
    adapter: WhatsAppAdapter,
}

impl WhatsAppPlatform {
    pub fn new(adapter: WhatsAppAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for WhatsAppPlatform {
    fn name(&self) -> &str {
        "whatsapp"
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        let mut events = self.adapter.poll_once().await?;
        self.adapter.resolve_inbound_media(&mut events).await;
        Ok(events)
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

pub struct WeComPlatform {
    adapter: WeComAdapter,
}

impl WeComPlatform {
    pub fn new(adapter: WeComAdapter) -> Self {
        Self { adapter }
    }
}

#[async_trait]
impl GatewayPlatform for WeComPlatform {
    fn name(&self) -> &str {
        "wecom"
    }

    fn fatal_error(&self) -> Option<String> {
        self.adapter.is_kicked().then(|| {
            "wecom disconnected_event: another connection took over; reconnect suppressed"
                .to_string()
        })
    }

    fn adapter(&self) -> Option<&dyn PlatformAdapter> {
        Some(&self.adapter)
    }

    async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
        Ok(self.adapter.next_event().await?.into_iter().collect())
    }

    async fn send(&self, chat_id: &str, content: &str) -> SendResult {
        self.adapter.send(chat_id, content, None, None).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &OutboundMedia,
        reply_to: Option<&str>,
    ) -> SendResult {
        self.adapter.send_media(chat_id, media, reply_to).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    struct FakePlatform {
        events: Mutex<Vec<MessageEvent>>,
        sent: Mutex<Vec<(String, String)>>,
        fail_sends: std::sync::atomic::AtomicBool,
        wake: Notify,
    }

    impl FakePlatform {
        fn new(events: Vec<MessageEvent>) -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(events),
                sent: Mutex::new(Vec::new()),
                fail_sends: std::sync::atomic::AtomicBool::new(false),
                wake: Notify::new(),
            })
        }
    }

    #[async_trait]
    impl GatewayPlatform for FakePlatform {
        fn name(&self) -> &str {
            "fake"
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            if self.events.lock().unwrap().is_empty() {
                self.wake.notified().await;
            }
            Ok(self.events.lock().unwrap().drain(..).collect())
        }

        async fn send(&self, chat_id: &str, content: &str) -> SendResult {
            self.sent
                .lock()
                .unwrap()
                .push((chat_id.to_string(), content.to_string()));
            if self.fail_sends.load(std::sync::atomic::Ordering::SeqCst) {
                return SendResult::failed("boom", Some("transient"));
            }
            SendResult::ok("m")
        }
    }

    fn event(chat: &str, text: &str) -> MessageEvent {
        let platform = crate::event::Platform::new("fake").expect("valid");
        MessageEvent::new(text, crate::event::SessionSource::new(platform, chat))
    }

    fn echo() -> ReplyHandler {
        Arc::new(|event: MessageEvent| {
            let reply = format!("echo: {}", event.text);
            Box::pin(async move { Some(reply) })
        })
    }

    #[tokio::test]
    async fn one_event_produces_one_reply() {
        let platform = FakePlatform::new(vec![event("chat-1", "hello")]);
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve(platform.clone(), echo(), stop_rx));
        // Wait until the reply is recorded, then stop.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if !platform.sent.lock().unwrap().is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "no reply");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        stop_tx.send(true).unwrap();
        platform.wake.notify_waiters();
        let stats = task.await.unwrap();
        assert_eq!(stats.events, 1);
        assert_eq!(stats.replies, 1);
        assert_eq!(
            platform.sent.lock().unwrap().as_slice(),
            &[("chat-1".to_string(), "echo: hello".to_string())]
        );
    }

    #[tokio::test]
    async fn a_silent_handler_sends_nothing() {
        let platform = FakePlatform::new(vec![event("c", "x")]);
        let (stop_tx, stop_rx) = watch::channel(false);
        let handler: ReplyHandler = Arc::new(|_| Box::pin(async { None }));
        let task = tokio::spawn(serve(platform.clone(), handler, stop_rx));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            // The event is consumed when the queue empties; then stop.
            if platform.events.lock().unwrap().is_empty() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        stop_tx.send(true).unwrap();
        platform.wake.notify_waiters();
        let stats = task.await.unwrap();
        assert_eq!(stats.events, 1);
        assert_eq!(stats.replies, 0);
        assert!(platform.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_before_any_event_ends_the_loop() {
        let platform = FakePlatform::new(vec![]);
        let (_stop_tx, stop_rx) = watch::channel(true);
        let stats = serve(platform, echo(), stop_rx).await;
        assert_eq!(stats, HostStats::default());
    }

    #[test]
    fn stats_are_comparable() {
        assert_eq!(
            HostStats {
                events: 1,
                replies: 1,
                errors: 0
            },
            HostStats {
                events: 1,
                replies: 1,
                errors: 0
            }
        );
    }

    async fn wait_until(mut check: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !check() {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_successful_reply_is_recorded_delivered() {
        use crate::delivery::LedgerState;

        let mut inbound = event("chat-1", "hello");
        inbound.message_id = Some("m-1".to_string());
        let platform = FakePlatform::new(vec![inbound]);
        let ledger = Arc::new(crate::delivery::DeliveryLedger::in_memory().unwrap());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve_with_ledger(
            platform.clone(),
            echo(),
            stop_rx,
            Some(Arc::clone(&ledger)),
        ));
        wait_until(|| !platform.sent.lock().unwrap().is_empty()).await;
        stop_tx.send(true).unwrap();
        platform.wake.notify_waiters();
        let stats = task.await.unwrap();
        assert_eq!(stats.replies, 1);
        let entry = ledger.get("fake:chat-1:m-1").unwrap().expect("ledger row");
        assert_eq!(entry.state, LedgerState::Delivered);
        assert_eq!(entry.message_id.as_deref(), Some("m"));
        assert_eq!(entry.chat_id, "chat-1");
        assert_eq!(entry.body, "echo: hello");
    }

    #[tokio::test]
    async fn a_failed_reply_is_marked_failed_then_retried_by_the_sweep() {
        use crate::delivery::{DEFAULT_RETRY_BACKOFF_SECS, LedgerState, now_unix};

        let mut inbound = event("chat-1", "hello");
        inbound.message_id = Some("m-2".to_string());
        let platform = FakePlatform::new(vec![inbound]);
        platform
            .fail_sends
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let ledger = Arc::new(crate::delivery::DeliveryLedger::in_memory().unwrap());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve_with_ledger(
            platform.clone(),
            echo(),
            stop_rx,
            Some(Arc::clone(&ledger)),
        ));
        // First attempt fails; the ledger owns the retry instead of dropping the reply.
        wait_until(|| !platform.sent.lock().unwrap().is_empty()).await;
        wait_until(|| {
            ledger
                .get("fake:chat-1:m-2")
                .unwrap()
                .is_some_and(|entry| entry.state == LedgerState::Failed)
        })
        .await;
        let failed = ledger.get("fake:chat-1:m-2").unwrap().unwrap();
        assert_eq!(failed.attempts, 1);
        assert_eq!(failed.last_error.as_deref(), Some("boom"));
        assert_eq!(failed.error_kind.as_deref(), Some("transient"));
        assert!(failed.flood_not_before > now_unix());

        // The platform recovers; once the backoff has elapsed the sweep resends and delivers.
        platform
            .fail_sends
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        sweep_once(
            &dyn_platform,
            &ledger,
            now_unix() + DEFAULT_RETRY_BACKOFF_SECS + 1,
        )
        .await;
        let entry = ledger.get("fake:chat-1:m-2").unwrap().unwrap();
        assert_eq!(entry.state, LedgerState::Delivered);
        assert_eq!(entry.attempts, 2);
        assert_eq!(platform.sent.lock().unwrap().len(), 2);

        stop_tx.send(true).unwrap();
        platform.wake.notify_waiters();
        let _ = task.await.unwrap();
    }

    #[tokio::test]
    async fn the_sweep_reclaims_a_stale_attempt_and_sends_it() {
        use crate::delivery::{LedgerState, STALE_RECLAIM_AFTER_SECS};

        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        let now = now_unix();
        ledger
            .enqueue(
                NewDelivery::new("stale-1", "fake", "chat-9", " stranded reply"),
                now,
            )
            .unwrap()
            .unwrap();
        ledger.claim("stale-1", now).unwrap().unwrap();
        assert_eq!(
            ledger.get("stale-1").unwrap().unwrap().state,
            LedgerState::Attempting
        );

        let platform = FakePlatform::new(vec![]);
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        // A claim this old belongs to a dead process; the sweep reclaims it and sends the body.
        sweep_once(&dyn_platform, &ledger, now + STALE_RECLAIM_AFTER_SECS + 1).await;
        let entry = ledger.get("stale-1").unwrap().unwrap();
        assert_eq!(entry.state, LedgerState::Delivered);
        assert_eq!(entry.attempts, 2);
        assert_eq!(
            platform.sent.lock().unwrap().as_slice(),
            &[("chat-9".to_string(), " stranded reply".to_string())]
        );
    }

    #[tokio::test]
    async fn a_redelivered_message_id_does_not_send_twice() {
        let mut first = event("chat-1", "hello");
        first.message_id = Some("dup-1".to_string());
        let mut second = event("chat-1", "hello again");
        second.message_id = Some("dup-1".to_string());
        let platform = FakePlatform::new(vec![first, second]);
        let ledger = Arc::new(crate::delivery::DeliveryLedger::in_memory().unwrap());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve_with_ledger(
            platform.clone(),
            echo(),
            stop_rx,
            Some(Arc::clone(&ledger)),
        ));
        wait_until(|| !platform.sent.lock().unwrap().is_empty()).await;
        // Give the loop a moment to (not) process the duplicate, then stop.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        stop_tx.send(true).unwrap();
        platform.wake.notify_waiters();
        let _ = task.await.unwrap();
        assert_eq!(platform.sent.lock().unwrap().len(), 1);
        assert_eq!(ledger.len().unwrap(), 1);
    }

    /// An adapter that records every verb it is asked to perform. Card and draft keep the
    /// trait's honest defaults, so they refuse.
    struct VerbRecorder {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl PlatformAdapter for VerbRecorder {
        async fn connect(&mut self, _is_reconnect: bool) -> bool {
            true
        }
        async fn disconnect(&mut self) {}
        async fn send(
            &self,
            chat_id: &str,
            content: &str,
            _reply_to: Option<&str>,
            _metadata: Option<serde_json::Value>,
        ) -> SendResult {
            self.calls
                .lock()
                .unwrap()
                .push(format!("send:{chat_id}:{content}"));
            SendResult::ok("text-id")
        }
        async fn get_chat_info(&self, chat_id: &str) -> crate::platform::ChatInfo {
            crate::platform::ChatInfo {
                name: chat_id.to_string(),
                chat_type: "dm".to_string(),
            }
        }
        async fn send_media(
            &self,
            chat_id: &str,
            media: &OutboundMedia,
            reply_to: Option<&str>,
        ) -> SendResult {
            let detail = match &media.source {
                crate::platform::MediaSource::Url(url) => url.clone(),
                crate::platform::MediaSource::Bytes(bytes) => format!("{} bytes", bytes.len()),
            };
            self.calls.lock().unwrap().push(format!(
                "media:{chat_id}:{:?}:{detail}:{:?}:{reply_to:?}",
                media.kind, media.caption
            ));
            SendResult::ok("media-id")
        }
        async fn add_reaction(&self, chat_id: &str, message_id: &str, emoji: &str) -> bool {
            self.calls
                .lock()
                .unwrap()
                .push(format!("react:{chat_id}:{message_id}:{emoji}"));
            true
        }
        async fn send_poll(&self, chat_id: &str, question: &str, options: &[String]) -> SendResult {
            self.calls
                .lock()
                .unwrap()
                .push(format!("poll:{chat_id}:{question}:{}", options.join(",")));
            SendResult::ok("poll-id")
        }
    }

    /// A platform that is only a shell over [`VerbRecorder`]: `send` is deliberately unusable so
    /// a regression that bypasses `send_verb` fails loudly.
    struct AdapterPlatform {
        adapter: VerbRecorder,
    }

    impl AdapterPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                adapter: VerbRecorder {
                    calls: Mutex::new(Vec::new()),
                },
            })
        }
    }

    #[async_trait]
    impl GatewayPlatform for AdapterPlatform {
        fn name(&self) -> &str {
            "rec"
        }

        fn adapter(&self) -> Option<&dyn PlatformAdapter> {
            Some(&self.adapter)
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }

        async fn send(&self, _chat_id: &str, _content: &str) -> SendResult {
            SendResult::failed("AdapterPlatform::send is unused", None)
        }
    }

    #[tokio::test]
    async fn deliver_verb_routes_media_through_the_ledger_to_the_adapter() {
        use crate::delivery::LedgerState;

        let platform = AdapterPlatform::new();
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        let verb = OutboundVerb::media(
            OutboundMedia::image_url("https://example.test/a.png").with_caption("cap"),
        );
        let result = deliver_verb(&dyn_platform, Some(&ledger), "v1", "chat-1", &verb, None).await;
        assert!(result.success);
        assert_eq!(result.message_id.as_deref(), Some("media-id"));

        let entry = ledger.get("v1").unwrap().expect("ledger row");
        assert_eq!(entry.state, LedgerState::Delivered);
        assert_eq!(entry.verb, verb);
        assert_eq!(entry.chat_id, "chat-1");
        let calls = platform.adapter.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].starts_with("media:chat-1:Image:https://example.test/a.png"),
            "{}",
            calls[0]
        );
        assert!(calls[0].contains("Some(\"cap\")"), "{}", calls[0]);
    }

    #[tokio::test]
    async fn deliver_verb_dedups_a_second_enqueue() {
        let platform = AdapterPlatform::new();
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        let verb = OutboundVerb::reaction("m-9", "👍");
        let first = deliver_verb(&dyn_platform, Some(&ledger), "r1", "chat-1", &verb, None).await;
        assert!(first.success);
        let second = deliver_verb(&dyn_platform, Some(&ledger), "r1", "chat-1", &verb, None).await;
        assert!(second.success);
        assert_eq!(second.message_id.as_deref(), Some("r1"));
        let calls = platform.adapter.calls.lock().unwrap();
        assert_eq!(calls.as_slice(), &["react:chat-1:m-9:👍".to_string()]);
    }

    #[tokio::test]
    async fn an_unsupported_verb_fails_honestly_through_the_ledger() {
        use crate::delivery::LedgerState;

        let platform = AdapterPlatform::new();
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        let result = deliver_verb(
            &dyn_platform,
            Some(&ledger),
            "c1",
            "chat-1",
            &OutboundVerb::card(serde_json::json!({"type": "AdaptiveCard"})),
            None,
        )
        .await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        let entry = ledger.get("c1").unwrap().expect("ledger row");
        assert_eq!(entry.state, LedgerState::Failed);
        assert_eq!(entry.attempts, 1);
        assert!(platform.adapter.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_sweep_dispatches_a_verb_delivery_to_the_adapter() {
        use crate::delivery::LedgerState;

        let platform = AdapterPlatform::new();
        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        let now = now_unix();
        ledger
            .enqueue(
                NewDelivery::for_verb(
                    "p1",
                    "rec",
                    "chat-2",
                    OutboundVerb::poll("pick one?", vec!["a".to_string(), "b".to_string()]),
                ),
                now,
            )
            .unwrap()
            .unwrap();
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        sweep_once(&dyn_platform, &ledger, now + 1).await;
        let entry = ledger.get("p1").unwrap().expect("ledger row");
        assert_eq!(entry.state, LedgerState::Delivered);
        assert_eq!(entry.verb.kind(), "poll");
        assert_eq!(
            platform.adapter.calls.lock().unwrap().as_slice(),
            &["poll:chat-2:pick one?:a,b".to_string()]
        );
    }

    #[tokio::test]
    async fn send_verb_without_an_adapter_refuses_what_it_cannot_do() {
        let platform = FakePlatform::new(vec![]);
        assert!(
            platform
                .send_verb("c", &OutboundVerb::text("hi"), None)
                .await
                .success
        );
        let media = OutboundVerb::media(OutboundMedia::image_url("https://x.test/a.png"));
        let result = platform.send_verb("c", &media, None).await;
        assert!(!result.success);
        assert_eq!(result.error_kind.as_deref(), Some("bad_format"));
        let poll = OutboundVerb::poll("q", vec!["a".to_string()]);
        assert!(!platform.send_verb("c", &poll, None).await.success);
    }

    /// A platform whose `next_events` fails a scripted number of times, then recovers — the
    /// shape a dead socket takes before the supervisor re-dials it.
    struct FlakyPlatform {
        inner: FakePlatform,
        failures_left: std::sync::atomic::AtomicU32,
        reconnects: std::sync::atomic::AtomicU32,
    }

    impl FlakyPlatform {
        fn new(events: Vec<MessageEvent>, failures: u32) -> Arc<Self> {
            Arc::new(Self {
                inner: FakePlatform {
                    events: Mutex::new(events),
                    sent: Mutex::new(Vec::new()),
                    fail_sends: std::sync::atomic::AtomicBool::new(false),
                    wake: Notify::new(),
                },
                failures_left: std::sync::atomic::AtomicU32::new(failures),
                reconnects: std::sync::atomic::AtomicU32::new(0),
            })
        }
    }

    #[async_trait]
    impl GatewayPlatform for FlakyPlatform {
        fn name(&self) -> &str {
            "flaky"
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            if self
                .failures_left
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |left| left.checked_sub(1),
                )
                .is_ok()
            {
                return Err("transport dropped".to_string());
            }
            self.inner.next_events().await
        }

        async fn send(&self, chat_id: &str, content: &str) -> SendResult {
            self.inner.send(chat_id, content).await
        }

        async fn reconnect(&self) -> Result<(), String> {
            self.reconnects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failing_platform_is_retried_with_backoff_and_recovers() {
        let platform = FlakyPlatform::new(vec![event("chat-1", "back")], 2);
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve(platform.clone(), echo(), stop_rx));
        wait_until(|| !platform.inner.sent.lock().unwrap().is_empty()).await;
        stop_tx.send(true).unwrap();
        platform.inner.wake.notify_waiters();
        let stats = task.await.unwrap();
        assert_eq!(stats.events, 1);
        assert_eq!(stats.replies, 1);
        assert_eq!(stats.errors, 2);
        // Reconnect is attempted only from the second consecutive failure on.
        assert_eq!(
            platform
                .reconnects
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn a_platform_without_a_reconnect_path_keeps_failing() {
        struct AlwaysFails;
        #[async_trait]
        impl GatewayPlatform for AlwaysFails {
            fn name(&self) -> &str {
                "down"
            }
            async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
                Err("gone".to_string())
            }
            async fn send(&self, _chat_id: &str, _content: &str) -> SendResult {
                SendResult::failed("down", None)
            }
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve(Arc::new(AlwaysFails), echo(), stop_rx));
        tokio::time::sleep(std::time::Duration::from_millis(1400)).await;
        stop_tx.send(true).unwrap();
        let stats = task.await.unwrap();
        assert!(stats.errors >= 2, "errors: {}", stats.errors);
        assert_eq!(stats.events, 0);
    }

    /// A cursor-bearing fake: reports a fixed cursor and records seeds.
    struct CursorPlatform {
        inner: FakePlatform,
        cursor: Mutex<Option<String>>,
        seeds: Mutex<Vec<(String, String)>>,
    }

    impl CursorPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: FakePlatform {
                    events: Mutex::new(Vec::new()),
                    sent: Mutex::new(Vec::new()),
                    fail_sends: std::sync::atomic::AtomicBool::new(false),
                    wake: Notify::new(),
                },
                cursor: Mutex::new(None),
                seeds: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl GatewayPlatform for CursorPlatform {
        fn name(&self) -> &str {
            "cursorfake"
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            // Simulate a poll that advances the cursor on every batch.
            *self.cursor.lock().unwrap() = Some("42".to_string());
            self.inner.next_events().await
        }

        async fn send(&self, chat_id: &str, content: &str) -> SendResult {
            self.inner.send(chat_id, content).await
        }

        fn cursor(&self) -> Option<(String, String)> {
            self.cursor
                .lock()
                .unwrap()
                .clone()
                .map(|value| (String::new(), value))
        }

        fn seed_cursor(&self, scope: &str, value: &str) {
            self.seeds
                .lock()
                .unwrap()
                .push((scope.to_string(), value.to_string()));
            *self.cursor.lock().unwrap() = Some(value.to_string());
        }
    }

    #[tokio::test]
    async fn cursors_are_seeded_from_the_ledger_and_persisted_as_they_advance() {
        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        ledger.set_cursor("cursorfake", "", "7", 1).unwrap();
        let platform = CursorPlatform::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(serve_with_ledger(
            platform.clone(),
            Arc::new(|_| Box::pin(async { None })),
            stop_rx,
            Some(Arc::new(ledger)),
        ));
        // The seeded cursor is installed before the first poll; the first poll then advances
        // it to 42, which the host persists.
        wait_until(|| {
            platform
                .seeds
                .lock()
                .unwrap()
                .iter()
                .any(|(scope, value)| scope.is_empty() && value == "7")
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        stop_tx.send(true).unwrap();
        platform.inner.wake.notify_waiters();
        let _ = task.await.unwrap();
        assert_eq!(*platform.cursor.lock().unwrap(), Some("42".to_string()));
    }

    #[tokio::test]
    async fn reconnectable_platform_swaps_the_inner_and_carries_the_cursor() {
        let builds = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let first = CursorPlatform::new();
        *first.cursor.lock().unwrap() = Some("11".to_string());
        let first: Arc<dyn GatewayPlatform> = first;
        let rebuild: PlatformRebuild = {
            let builds = Arc::clone(&builds);
            Arc::new(move || {
                builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let platform = CursorPlatform::new();
                let platform: Arc<dyn GatewayPlatform> = platform;
                Box::pin(async move { Ok::<_, String>(platform) })
            })
        };
        let supervised = ReconnectablePlatform::new(first, rebuild);
        assert_eq!(supervised.name(), "cursorfake");
        assert_eq!(supervised.cursor(), Some((String::new(), "11".to_string())));
        supervised.reconnect().await.unwrap();
        assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The cursor survived the swap: the rebuilt platform was seeded with "11".
        assert_eq!(supervised.cursor(), Some((String::new(), "11".to_string())));
    }

    #[tokio::test]
    async fn reconnectable_platform_propagates_a_rebuild_failure() {
        let platform: Arc<dyn GatewayPlatform> = FakePlatform::new(vec![]);
        let rebuild: PlatformRebuild =
            Arc::new(|| Box::pin(async { Err("auth refused".to_string()) }));
        let supervised = ReconnectablePlatform::new(platform, rebuild);
        assert_eq!(
            supervised.reconnect().await,
            Err("auth refused".to_string())
        );
        // The inner platform is untouched, so polling resumes on the old transport.
        assert_eq!(supervised.name(), "fake");
    }

    struct TypingRecorder {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl PlatformAdapter for TypingRecorder {
        async fn connect(&mut self, _is_reconnect: bool) -> bool {
            true
        }
        async fn disconnect(&mut self) {}
        async fn send(
            &self,
            _chat_id: &str,
            _content: &str,
            _reply_to: Option<&str>,
            _metadata: Option<serde_json::Value>,
        ) -> SendResult {
            SendResult::ok("unused")
        }
        async fn get_chat_info(&self, chat_id: &str) -> crate::platform::ChatInfo {
            crate::platform::ChatInfo {
                name: chat_id.to_string(),
                chat_type: "dm".to_string(),
            }
        }
        async fn send_typing(&self, chat_id: &str, metadata: Option<serde_json::Value>) {
            let metadata = metadata.map(|value| value.to_string()).unwrap_or_default();
            self.calls
                .lock()
                .unwrap()
                .push(format!("typing:{chat_id}:{metadata}"));
        }
        async fn stop_typing(&self, chat_id: &str) {
            self.calls.lock().unwrap().push(format!("stop:{chat_id}"));
        }
    }

    struct TypingPlatform {
        adapter: TypingRecorder,
    }

    impl TypingPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                adapter: TypingRecorder {
                    calls: Mutex::new(Vec::new()),
                },
            })
        }
    }

    #[async_trait]
    impl GatewayPlatform for TypingPlatform {
        fn name(&self) -> &str {
            "typing"
        }

        fn adapter(&self) -> Option<&dyn PlatformAdapter> {
            Some(&self.adapter)
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }

        async fn send(&self, _chat_id: &str, _content: &str) -> SendResult {
            SendResult::failed("TypingPlatform::send is unused", None)
        }
    }

    #[tokio::test]
    async fn a_platform_with_an_adapter_supports_and_delegates_typing() {
        let platform = TypingPlatform::new();
        let trait_platform: Arc<dyn GatewayPlatform> = platform.clone();
        assert!(trait_platform.supports_typing());
        trait_platform
            .send_typing("chat-1", Some(serde_json::json!({ "thread": "t-1" })))
            .await;
        trait_platform.stop_typing("chat-1").await;
        assert_eq!(
            platform.adapter.calls.lock().unwrap().as_slice(),
            &[
                "typing:chat-1:{\"thread\":\"t-1\"}".to_string(),
                "stop:chat-1".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn reconnectable_platform_delegates_typing_to_the_current_inner_platform() {
        let inner = TypingPlatform::new();
        let rebuild: PlatformRebuild = Arc::new(|| {
            Box::pin(async { Err::<Arc<dyn GatewayPlatform>, String>("unused".to_string()) })
        });
        let supervised: Arc<dyn GatewayPlatform> =
            ReconnectablePlatform::new(inner.clone(), rebuild);
        assert!(supervised.supports_typing());
        supervised
            .send_typing("chat-1", Some(serde_json::json!({ "n": 1 })))
            .await;
        supervised.stop_typing("chat-1").await;
        assert_eq!(
            inner.adapter.calls.lock().unwrap().as_slice(),
            &[
                "typing:chat-1:{\"n\":1}".to_string(),
                "stop:chat-1".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn reconnectable_platform_typing_follows_a_rebuilt_inner_platform() {
        let first = TypingPlatform::new();
        let second = TypingPlatform::new();
        let replacement: Arc<dyn GatewayPlatform> = second.clone();
        let rebuild: PlatformRebuild = Arc::new(move || {
            let replacement = Arc::clone(&replacement);
            Box::pin(async move { Ok::<_, String>(replacement) })
        });
        let supervised = ReconnectablePlatform::new(first.clone(), rebuild);
        assert!(supervised.supports_typing());
        supervised.send_typing("chat-old", None).await;
        supervised.stop_typing("chat-old").await;
        assert_eq!(first.adapter.calls.lock().unwrap().len(), 2);
        assert!(second.adapter.calls.lock().unwrap().is_empty());

        supervised.reconnect().await.unwrap();
        assert!(supervised.supports_typing());
        supervised
            .send_typing("chat-new", Some(serde_json::json!({ "n": 2 })))
            .await;
        supervised.stop_typing("chat-new").await;
        assert_eq!(
            first.adapter.calls.lock().unwrap().len(),
            2,
            "stale inner platform must not receive typing after reconnect"
        );
        assert_eq!(
            second.adapter.calls.lock().unwrap().as_slice(),
            &[
                "typing:chat-new:{\"n\":2}".to_string(),
                "stop:chat-new".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn a_platform_without_an_adapter_has_no_typing_support() {
        let plain: Arc<dyn GatewayPlatform> = FakePlatform::new(vec![]);
        assert!(!plain.supports_typing());
        plain
            .send_typing("chat-1", Some(serde_json::json!({ "n": 1 })))
            .await;
        plain.stop_typing("chat-1").await;

        let rebuild: PlatformRebuild = Arc::new(|| {
            Box::pin(async { Err::<Arc<dyn GatewayPlatform>, String>("unused".to_string()) })
        });
        let wrapped: Arc<dyn GatewayPlatform> =
            ReconnectablePlatform::new(Arc::clone(&plain), rebuild);
        assert!(!wrapped.supports_typing());
        wrapped.send_typing("chat-1", None).await;
        wrapped.stop_typing("chat-1").await;
    }

    struct ShutdownRecorder {
        name: &'static str,
        shutdowns: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl GatewayPlatform for ShutdownRecorder {
        fn name(&self) -> &str {
            self.name
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }

        async fn send(&self, _chat_id: &str, _content: &str) -> SendResult {
            SendResult::failed("ShutdownRecorder::send is unused", None)
        }

        async fn shutdown(&self) {
            self.shutdowns
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn reconnectable_platform_delegates_shutdown_to_the_current_inner_platform() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // The trait default is a no-op for platforms that own no long-lived transport.
        FakePlatform::new(vec![]).shutdown().await;

        let first_shutdowns = Arc::new(AtomicUsize::new(0));
        let second_shutdowns = Arc::new(AtomicUsize::new(0));
        let first: Arc<dyn GatewayPlatform> = Arc::new(ShutdownRecorder {
            name: "shutdown-a",
            shutdowns: Arc::clone(&first_shutdowns),
        });
        let second: Arc<dyn GatewayPlatform> = Arc::new(ShutdownRecorder {
            name: "shutdown-b",
            shutdowns: Arc::clone(&second_shutdowns),
        });
        let replacement = Arc::clone(&second);
        let rebuild: PlatformRebuild = Arc::new(move || {
            let replacement = Arc::clone(&replacement);
            Box::pin(async move { Ok::<_, String>(replacement) })
        });
        let supervised = ReconnectablePlatform::new(first, rebuild);
        supervised.shutdown().await;
        assert_eq!(first_shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(second_shutdowns.load(Ordering::SeqCst), 0);

        supervised.reconnect().await.unwrap();
        supervised.shutdown().await;
        assert_eq!(
            first_shutdowns.load(Ordering::SeqCst),
            1,
            "the replaced platform must not be shut down again"
        );
        assert_eq!(second_shutdowns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dingtalk_stream_platform_exposes_cards_and_shuts_down_cleanly() {
        let stream = DingTalkStream::new(
            crate::platforms::dingtalk_stream::Credential::new("app", "secret"),
            crate::transport::ReqwestTransport::new()
                .expect("transport")
                .into_shared(),
        );
        let platform = DingTalkStreamPlatform::new(stream);
        assert_eq!(platform.name(), "dingtalk");
        assert!(platform.adapter().is_none());
        assert!(!platform.supports_typing());
        assert!(platform.take_card_callback().is_none());
        assert!(platform.cards().context("chat-1").is_none());
        assert!(!platform.cards().supports_message_editing());
        assert!(platform.finalize_open_cards().await.is_empty());
        assert!(platform.disconnect().await.is_empty());
        platform.shutdown().await;
        assert!(!platform.is_connected());
    }

    /// A transport that replays queued responses — enough for a one-shot adapter poll.
    struct QueueTransport {
        responses: Mutex<std::collections::VecDeque<crate::transport::HttpResponse>>,
    }

    #[async_trait]
    impl crate::transport::Transport for QueueTransport {
        async fn execute(
            &self,
            _request: crate::transport::HttpRequest,
        ) -> Result<crate::transport::HttpResponse, crate::transport::TransportError> {
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("queued response"))
        }
    }

    #[tokio::test]
    async fn mattermost_cursor_is_the_max_update_stamp_not_plus_one() {
        let transport = Arc::new(QueueTransport {
            responses: Mutex::new(std::collections::VecDeque::from([
                crate::transport::HttpResponse {
                    status: 200,
                    body: serde_json::json!({
                        "order": ["p1"],
                        "posts": {
                            "p1": {
                                "id": "p1",
                                "user_id": "u1",
                                "message": "hi",
                                "create_at": 2000,
                                "update_at": 9000,
                            },
                        },
                    })
                    .to_string(),
                    retry_after: None,
                },
            ])),
        });
        let platform = MattermostPlatform::new(
            MattermostAdapter::new(transport, "https://mm.test", "tok"),
            "chan1",
        );
        platform.seed_cursor("chan1", "1000");
        let events = platform.next_events().await.expect("poll");
        assert_eq!(events.len(), 1);
        // `since` compares `UpdateAt` strictly (`UpdateAt > since`), so the high-water mark is
        // the stamp itself: storing stamp+1 would skip a post updated at exactly the bound.
        assert_eq!(
            platform.cursor(),
            Some(("chan1".to_string(), "9000".to_string()))
        );
    }

    struct ChunkingAdapter {
        fail_after: usize,
        delivered: Mutex<Vec<String>>,
        calls: Mutex<Vec<(Option<String>, Option<serde_json::Value>)>>,
    }

    #[async_trait]
    impl PlatformAdapter for ChunkingAdapter {
        async fn connect(&mut self, _is_reconnect: bool) -> bool {
            true
        }
        async fn disconnect(&mut self) {}
        async fn send(
            &self,
            _chat_id: &str,
            content: &str,
            reply_to: Option<&str>,
            metadata: Option<serde_json::Value>,
        ) -> SendResult {
            let skip = metadata
                .as_ref()
                .and_then(|value| value.get("skip_chunks"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize;
            self.calls
                .lock()
                .unwrap()
                .push((reply_to.map(str::to_string), metadata));

            let chunks: Vec<&str> = content.split('|').collect();
            let total = chunks.len();
            let mut sent_now = Vec::new();
            for chunk in chunks.iter().skip(skip) {
                sent_now.push((*chunk).to_string());
                self.delivered.lock().unwrap().push((*chunk).to_string());
                if skip == 0 && sent_now.len() == self.fail_after {
                    let count = (skip + sent_now.len()) as u32;
                    return SendResult::ok_split(sent_now.last().unwrap().clone(), sent_now)
                        .with_partial_overflow(count, total as u32);
                }
            }
            SendResult::ok(sent_now.last().cloned().unwrap_or_default())
        }
        async fn get_chat_info(&self, chat_id: &str) -> crate::platform::ChatInfo {
            crate::platform::ChatInfo {
                name: chat_id.to_string(),
                chat_type: "dm".to_string(),
            }
        }
    }

    struct ChunkingPlatform {
        adapter: ChunkingAdapter,
    }

    #[async_trait]
    impl GatewayPlatform for ChunkingPlatform {
        fn name(&self) -> &str {
            "chunking"
        }
        fn adapter(&self) -> Option<&dyn PlatformAdapter> {
            Some(&self.adapter)
        }
        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }
        async fn send(&self, _chat_id: &str, _content: &str) -> SendResult {
            SendResult::failed("unused", None)
        }
    }

    #[tokio::test]
    async fn sweep_resumes_partial_overflow_from_delivered_chunks() {
        use crate::delivery::LedgerState;

        let platform = Arc::new(ChunkingPlatform {
            adapter: ChunkingAdapter {
                fail_after: 2,
                delivered: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
            },
        });
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = crate::delivery::DeliveryLedger::in_memory().unwrap();
        let verb = OutboundVerb::text("c0|c1|c2|c3");

        let first = deliver_verb(
            &dyn_platform,
            Some(&ledger),
            "ovf-1",
            "chat-1",
            &verb,
            Some("anchor-1"),
        )
        .await;
        assert!(first.success);
        assert_eq!(first.partial_overflow(), Some((2, 4)));

        let partial = ledger.get("ovf-1").unwrap().expect("ledger row");
        assert_eq!(partial.state, LedgerState::Pending);
        assert_eq!(partial.delivered_chunks, 2);
        assert_eq!(partial.total_chunks, 4);

        sweep_once(&dyn_platform, &ledger, now_unix() + 1).await;

        let done = ledger.get("ovf-1").unwrap().expect("ledger row");
        assert_eq!(done.state, LedgerState::Delivered);
        assert_eq!(done.delivered_chunks, 4);
        assert_eq!(
            platform.adapter.delivered.lock().unwrap().as_slice(),
            &["c0", "c1", "c2", "c3"],
            "already-delivered chunks must not be resent on partial-overflow resume"
        );
        let calls = platform.adapter.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], (Some("anchor-1".to_string()), None));
        assert_eq!(
            calls[1],
            (None, Some(serde_json::json!({ "skip_chunks": 2 })))
        );
    }
}
