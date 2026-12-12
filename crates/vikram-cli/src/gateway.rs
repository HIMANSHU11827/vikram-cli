//! `vikram gateway` — run configured chat platforms against the runtime.
//!
//! Each configured platform gets one host loop: read events, map the chat to a session, submit a
//! turn, then send the turn's text back. Configuration is environment-only for now, matching the
//! variable names in `docs/gateway-platforms.md`; a platform with no credentials is skipped with a
//! line explaining what is missing. Credentials resolve from the process environment first, then
//! `$VIKRAM_HOME/.env`, and `vikram gateway enable|disable` persists per-platform toggles in
//! `gateway.json` — a platform with no entry stays "auto" and follows the environment as before.
//!
//! The gateway is a headless surface, so it runs unattended: anything needing approval is refused
//! rather than waiting for a human who is not there.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::gateway_config::{self, env};
use vikram_contracts::{
    ApprovalId, Block, ImageSource, Message, PermissionMode, Role, SessionId, ToolCallId,
};
use vikram_gateway::access::{
    AuthzInput, EnvLookup, PairingVerdict, PlatformAuthSpec, authorize_source,
};
use vikram_gateway::delivery::{DeliveryLedger, now_unix};
use vikram_gateway::event::MessageEvent;
use vikram_gateway::host::{
    BuzzPlatform, ChannelPlatform, DingTalkStreamPlatform, DiscordPlatform, EmailPlatform,
    GatewayPlatform, IrcPlatform, MatrixPlatform, MattermostPlatform, NtfyPlatform, PhotonPlatform,
    ReconnectablePlatform, SignalPlatform, SimplexPlatform, TelegramPlatform, WeComPlatform,
    WeixinPlatform, WhatsAppPlatform, YuanbaoPlatform, deliver_verb, serve_with_ledger,
};
use vikram_gateway::ingress::{
    WebhookHandler, WebhookHub, WebhookPlatform, event_route, serve as serve_webhooks,
};
use vikram_gateway::media_fetch::{MediaFetchLimits, fetch_images_with_skips};
use vikram_gateway::pairing::PairingStore;
use vikram_gateway::platform::{
    MediaKind, MediaSource as GatewayMediaSource, MessageHandler, OutboundMedia, OutboundVerb,
    PlatformAdapter,
};
use vikram_gateway::platforms::bluebubbles::BlueBubblesAdapter;
use vikram_gateway::platforms::buzz::{BuzzAdapter, BuzzConfig, BuzzKeypair};
use vikram_gateway::platforms::dingtalk::DingTalkAdapter;
use vikram_gateway::platforms::dingtalk_stream::Credential as DingTalkCredential;
use vikram_gateway::platforms::discord::{DiscordAdapter, DiscordGateway};
use vikram_gateway::platforms::email::EmailAdapter;
use vikram_gateway::platforms::feishu::FeishuAdapter;
use vikram_gateway::platforms::google_chat::GoogleChatAdapter;
use vikram_gateway::platforms::irc::IrcAdapter;
use vikram_gateway::platforms::line::LineAdapter;
use vikram_gateway::platforms::matrix::MatrixAdapter;
use vikram_gateway::platforms::mattermost::MattermostAdapter;
use vikram_gateway::platforms::ntfy::NtfyAdapter;
use vikram_gateway::platforms::photon::{PhotonAdapter, ReqwestSse};
use vikram_gateway::platforms::qqbot::QqBotAdapter;
use vikram_gateway::platforms::raft::{RaftAdapter, RaftConfig};
use vikram_gateway::platforms::signal::SignalAdapter;
use vikram_gateway::platforms::simplex::SimplexAdapter;
use vikram_gateway::platforms::slack::SlackAdapter;
use vikram_gateway::platforms::sms::SmsAdapter;
use vikram_gateway::platforms::teams::TeamsAdapter;
use vikram_gateway::platforms::telegram::TelegramAdapter;
use vikram_gateway::platforms::wecom::WeComAdapter;
use vikram_gateway::platforms::weixin::WeixinAdapter;
use vikram_gateway::platforms::whatsapp::WhatsAppAdapter;
use vikram_gateway::platforms::whatsapp_cloud::WhatsAppCloudAdapter;
use vikram_gateway::platforms::yuanbao::{YuanbaoAdapter, YuanbaoConfig};
use vikram_gateway::registry::{ActivationContext, PlatformRegistry};
use vikram_gateway::routing::{SessionKeyOptions, build_session_key};
use vikram_gateway::socket::{
    SharedLineSocket, TcpLineSocket, TlsLineSocket, WsBinarySocket, WsSocket,
};
use vikram_gateway::transport::{ReqwestTransport, SharedTransport};
use vikram_link::local::Client as HubClient;
use vikram_link::wire::{EventKind, WireEvent};
use vikram_runtime::config::{Config, vikram_home};
use vikram_runtime::types::RuntimeEvent;
use vikram_runtime::{Runtime, RuntimeHandle};

/// The text parts of an A2A `message/send`, joined the way the engine joins them.
fn a2a_text(request: &serde_json::Value) -> String {
    request
        .get("params")
        .and_then(|params| params.get("message"))
        .and_then(|message| message.get("parts"))
        .and_then(|parts| parts.as_array())
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The process environment as [`EnvLookup`], through the same trim-and-drop-empty `env` helper
/// every credential read uses.
struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        env(key)
    }
}

/// What the inbound path needs to run `access::authorize_source`: the environment view the
/// allowlists are read from, and the pairing store operator-approved codes are checked against.
struct IngressAuth {
    env: ProcessEnv,
    pairing: Option<Arc<PairingStore>>,
}

/// The per-platform slice of the central authorizer's configuration. The env names follow the
/// `<PLATFORM>_ALLOWED_USERS` / `_ALLOW_ALL_USERS` / `_GROUP_ALLOWED_CHATS` / `_ALLOW_BOTS`
/// convention every adapter documents, derived from the platform's own name; the global lists
/// (`GATEWAY_ALLOWED_USERS`, `GATEWAY_ALLOW_ALL_USERS`) are read inside `authorize_source` itself.
fn auth_spec(platform: &str) -> PlatformAuthSpec {
    let prefix = platform
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    let named = |suffix: &str| Some(format!("{prefix}_{suffix}"));
    PlatformAuthSpec {
        allowed_users_env: named("ALLOWED_USERS"),
        allow_all_env: named("ALLOW_ALL_USERS"),
        group_allowed_chats_env: named("GROUP_ALLOWED_CHATS"),
        allow_bots_env: named("ALLOW_BOTS"),
        // A2A's only ingress is the bearer-checked `/a2a` route, so by the time an event exists
        // the upstream credential was already verified (access.rs decision 1). Its events carry
        // no user id, which the central layer would otherwise deny outright.
        trusted_inbound: platform == "a2a",
    }
}

/// Constant-time token comparison, the same shape every webhook verifier in this workspace uses.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Wrap a built platform in the reconnect supervisor. `rebuild` re-dials the transport and
/// re-runs `connect(true)`; it must return `Err` when the failure is credential-shaped so the
/// host keeps failing loudly instead of mistaking a refused token for a dropped socket.
fn supervised(
    platform: Arc<dyn GatewayPlatform>,
    rebuild: impl Fn() -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Arc<dyn GatewayPlatform>, String>> + Send>,
    > + Send
    + Sync
    + 'static,
) -> Arc<dyn GatewayPlatform> {
    ReconnectablePlatform::new(platform, Arc::new(rebuild))
}

/// What the platform registry says about one platform's activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlatformGate {
    /// The operator did not disable it and every required variable resolves.
    Active,
    /// `vikram gateway disable` switched it off; wins over missing credentials, as before.
    Disabled,
    /// Allowed, but required credential variables are missing.
    Unconfigured,
}

/// Ask the registry whether `name` would be brought up under `ctx`.
///
/// `is_activated` already folds the toggle predicate and the `required_env` gate together; the
/// disabled check only decides which report bucket an inactive platform lands in, so an explicit
/// disable is still reported as disabled even when its credentials are also absent.
fn platform_gate(
    registry: &PlatformRegistry,
    ctx: &ActivationContext<'_>,
    name: &str,
) -> PlatformGate {
    if registry.is_activated(name, ctx) {
        return PlatformGate::Active;
    }
    if ctx.disabled.contains(name) {
        return PlatformGate::Disabled;
    }
    PlatformGate::Unconfigured
}

/// Platforms retry a delivery they did not see answered in time (Slack's Events API repeats an
/// `event_id`, Feishu and WhatsApp Cloud redeliver webhooks, Matrix `/sync` replays a timeline
/// event). Re-dispatching a retry runs the same turn — and its tool side effects — again, so every
/// accepted delivery is remembered for this long.
const INBOUND_DEDUP_TTL: Duration = Duration::from_secs(10 * 60);

/// Upper bound on remembered deliveries; the oldest entry is evicted past this.
const INBOUND_DEDUP_CAP: usize = 1024;

/// A bounded, time-limited set of inbound delivery keys, shared by every webhook/polling platform
/// that can redeliver.
struct InboundDedup {
    entries: Mutex<HashMap<String, Instant>>,
    ttl: Duration,
    cap: usize,
}

impl InboundDedup {
    fn new(cap: usize, ttl: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            cap,
        }
    }

    /// `true` the first time `key` is seen inside the TTL, `false` for a retry.
    fn first_seen(&self, key: &str) -> bool {
        self.first_seen_at(key, Instant::now())
    }

    fn first_seen_at(&self, key: &str, now: Instant) -> bool {
        if self.cap == 0 {
            return false;
        }
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Drop expired keys before deciding: an old delivery must not suppress a new one, and
        // stale entries must not consume the cap.
        entries.retain(|_, seen| now.saturating_duration_since(*seen) < self.ttl);
        if entries.contains_key(key) {
            return false;
        }
        if entries.len() >= self.cap
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        }
        entries.insert(key.to_string(), now);
        true
    }
}

/// Slack's stable delivery key: the envelope `event_id`, or the `event.client_msg_id` inside an
/// `event_callback` envelope when the id is absent. `None` when neither exists, so unusual
/// payloads (the `url_verification` handshake, malformed shapes) are never suppressed.
fn slack_event_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if let Some(id) = value
        .get("event_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(format!("event_id:{id}"));
    }
    if value.get("type").and_then(serde_json::Value::as_str) != Some("event_callback") {
        return None;
    }
    value
        .get("event")
        .and_then(|event| event.get("client_msg_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(|id| format!("client_msg_id:{id}"))
}

/// Feishu's delivery key: the v2 envelope `header.event_id`, or the v1 `header.event.id` when the
/// envelope id is absent. `None` for the `url_verification` challenge and keyless payloads, so
/// neither is ever suppressed.
fn feishu_event_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) == Some("url_verification") {
        return None;
    }
    let header = value.get("header");
    if let Some(id) = header
        .and_then(|header| header.get("event_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Some(format!("event_id:{id}"));
    }
    header
        .and_then(|header| header.get("event"))
        .and_then(|event| event.get("id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| format!("event.id:{id}"))
}

/// WhatsApp Cloud's delivery key: the first message id in the first change of the first entry.
/// Status/error callbacks carry no message id, so they stay keyless and are never suppressed.
fn whatsapp_cloud_event_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get("entry")?
        .as_array()?
        .first()?
        .get("changes")?
        .as_array()?
        .first()?
        .get("value")?
        .get("messages")?
        .as_array()?
        .first()?
        .get("id")?
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| format!("message_id:{id}"))
}

/// LINE's delivery key: the first `events[i].webhookEventId` in the payload. LINE retries a
/// webhook it did not see answered, repeating the whole event list, so the first id identifies
/// the delivery. `deliveryContext.isRedelivery` is only a hint that the event is a repeat, not an
/// identity, so an event without a `webhookEventId` stays keyless and is never suppressed.
fn line_event_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get("events")?
        .as_array()?
        .iter()
        .find_map(|event| {
            event
                .get("webhookEventId")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
        })
        .map(|id| format!("webhook_event_id:{id}"))
}

/// Google Chat's delivery key: the message resource name when the payload carries one, else the
/// thread name plus the message's `createTime` (the pair that identifies one message inside a
/// thread when `message.name` is absent). Keyless payloads are never suppressed.
fn google_chat_message_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let message = value.get("message")?;
    if let Some(name) = message
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return Some(format!("message.name:{name}"));
    }
    let thread = message
        .get("thread")
        .and_then(|thread| thread.get("name"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    let created = message
        .get("createTime")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|stamp| !stamp.is_empty())?;
    Some(format!("thread:{thread}:{created}"))
}

/// Teams' delivery key: the activity id, either nested as `activity.id` or at the top level
/// (Bot Framework posts the activity object itself). Blank and absent ids stay keyless.
fn teams_activity_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let nested = value
        .get("activity")
        .and_then(|activity| activity.get("id"))
        .and_then(serde_json::Value::as_str);
    let top_level = value.get("id").and_then(serde_json::Value::as_str);
    nested
        .or(top_level)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| format!("activity_id:{id}"))
}

/// A Matrix delivery key from a room id and the event's top-level `event_id`. The id alone is
/// already globally unique; the room prefix keeps the key self-describing when one is available.
fn matrix_key(room_id: &str, event_id: &str) -> Option<String> {
    let event_id = event_id.trim();
    if event_id.is_empty() {
        return None;
    }
    let room_id = room_id.trim();
    Some(if room_id.is_empty() {
        format!("event_id:{event_id}")
    } else {
        format!("{room_id}:{event_id}")
    })
}

/// Matrix's delivery key from a raw event payload: the top-level `event_id`, qualified by
/// `room_id` when the payload carries one. `None` for malformed shapes and empty ids.
#[cfg(test)]
fn matrix_event_key(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let event_id = value.get("event_id").and_then(serde_json::Value::as_str)?;
    let room_id = value
        .get("room_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    matrix_key(room_id, event_id)
}

/// The normalized Matrix event keeps both identities the sync payload carried: the room is the
/// source `chat_id` and the event id is `message_id`.
fn matrix_message_key(event: &MessageEvent) -> Option<String> {
    matrix_key(
        &event.source.chat_id,
        event.message_id.as_deref().unwrap_or_default(),
    )
}

pub async fn run(config: Config) -> Result<(), String> {
    // Captured before the config moves into the runtime: inbound DMs resolve "talk to Vikram"
    // to the presence session while `presence.enabled` holds (docs/always-on.md §4.1). `cwd` and
    // `model` only matter on the creating call.
    let presence = if config.presence.enabled {
        let model = (!config.model.trim().is_empty()).then(|| config.model.clone());
        crate::presence::Presence::open(config.workspace_root(), model)
    } else {
        None
    };
    // Attached when a hub is live on this machine: the gateway then steers the hosting
    // surface's runtime and boots none of its own. Otherwise it boots one, as before, and
    // the guard keeps it alive for the whole run.
    let (backend, _runtime) = match crate::hub::attach() {
        Some(client) => {
            eprintln!("[gateway] attached to the hub runtime; this run boots none of its own");
            (GatewayBackend::Hub(client), None)
        }
        None => {
            let runtime = Runtime::start(config)
                .await
                .map_err(|err| format!("could not start runtime: {err}"))?;
            let backend = GatewayBackend::Runtime(runtime.handle());
            (backend, Some(runtime))
        }
    };
    // A gateway that booted its own runtime is long-lived, so it hosts the hub for the
    // surfaces that come later (a TUI's `--attach`, chat, ACP) instead of leaving each of
    // them to boot a parallel runtime beside this one.
    let _hub = match &backend {
        GatewayBackend::Runtime(handle) => Some(crate::hub::host(
            handle.clone(),
            tokio::runtime::Handle::current(),
            "gateway",
        )),
        GatewayBackend::Hub(_) => None,
    };

    let mut platforms: Vec<Arc<dyn GatewayPlatform>> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    // Per-platform on/off from `vikram gateway enable|disable`; absence is "auto" and unchanged.
    let toggles = gateway_config::load_for_run();
    let mut disabled: Vec<&'static str> = Vec::new();

    // Activation is the registry's call, not each gate's: `platform_registry` carries every
    // spec's required env vars, and this context feeds it the toggles as its enabled/disabled
    // sets. Every `platform_gate` below consults `is_activated`, so "is platform X active" has
    // exactly one answer.
    let registry = gateway_config::platform_registry();
    let mut enabled_names = BTreeSet::new();
    let mut disabled_names = BTreeSet::new();
    for spec in gateway_config::platform_specs() {
        if toggles.is_disabled(spec.name) {
            disabled_names.insert(spec.name.to_string());
        } else if toggles.toggle(spec.name) == Some(true) {
            enabled_names.insert(spec.name.to_string());
        }
    }
    // Discovered user/project webhook platforms join the same toggle sets so
    // `vikram gateway enable|disable <name>` works for manifest platforms too.
    let user_platforms = gateway_config::discover_user_platforms();
    for up in &user_platforms {
        let name = up.config.name.as_str();
        if toggles.is_disabled(name) {
            disabled_names.insert(name.to_string());
        } else if toggles.toggle(name) == Some(true) {
            enabled_names.insert(name.to_string());
        }
    }
    let env_lookup = ProcessEnv;
    let activation = ActivationContext::new(
        &enabled_names,
        !enabled_names.is_empty(),
        &disabled_names,
        &env_lookup,
    );

    match (
        platform_gate(&registry, &activation, "telegram"),
        env("TELEGRAM_BOT_TOKEN"),
    ) {
        (PlatformGate::Disabled, _) => disabled.push("telegram"),
        (PlatformGate::Active, Some(token)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let api_base = env("TELEGRAM_API_BASE");
            let adapter = TelegramAdapter::new(transport.into_shared(), token.clone());
            // A mirror or a local Bot API server; unset means the public endpoint.
            let adapter = match api_base.clone() {
                Some(base) => adapter.with_api_base(base),
                None => adapter,
            };
            platforms.push(supervised(
                Arc::new(TelegramPlatform::new(adapter)),
                move || {
                    let token = token.clone();
                    let api_base = api_base.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter = TelegramAdapter::new(transport.into_shared(), token);
                        if let Some(base) = api_base {
                            adapter = adapter.with_api_base(base);
                        }
                        if !adapter.connect(true).await {
                            return Err("telegram connect probe failed".to_string());
                        }
                        Ok(Arc::new(TelegramPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("telegram (TELEGRAM_BOT_TOKEN)".into()),
    }

    match (
        platform_gate(&registry, &activation, "discord"),
        env("DISCORD_BOT_TOKEN"),
    ) {
        (PlatformGate::Disabled, _) => disabled.push("discord"),
        (PlatformGate::Active, Some(token)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let mut adapter = DiscordAdapter::new(transport.into_shared(), token.clone());
            if let Some(base) = env("DISCORD_API_BASE") {
                adapter = adapter.with_api_base(base);
            }
            let gateway_url = env("DISCORD_GATEWAY_URL").unwrap_or_else(|| {
                vikram_gateway::platforms::discord::DISCORD_GATEWAY_URL.to_string()
            });
            let socket = WsSocket::connect(&gateway_url).map_err(|err| err.to_string())?;
            let gateway = DiscordGateway::new(socket.into_shared(), token.clone())
                .with_allowed_roles(discord_allowed_roles());
            match gateway.identify().await {
                Ok(()) => {
                    let rebuild_token = token.clone();
                    let rebuild_url = gateway_url.clone();
                    let rebuild_base = env("DISCORD_API_BASE");
                    platforms.push(supervised(
                        Arc::new(DiscordPlatform::new(adapter, gateway)),
                        move || {
                            let token = rebuild_token.clone();
                            let gateway_url = rebuild_url.clone();
                            let api_base = rebuild_base.clone();
                            Box::pin(async move {
                                let transport =
                                    ReqwestTransport::new().map_err(|err| err.to_string())?;
                                let mut adapter =
                                    DiscordAdapter::new(transport.into_shared(), token.clone());
                                if let Some(base) = api_base {
                                    adapter = adapter.with_api_base(base);
                                }
                                let socket = WsSocket::connect(&gateway_url)
                                    .map_err(|err| err.to_string())?;
                                let gateway =
                                    DiscordGateway::new(socket.into_shared(), token.clone())
                                        .with_allowed_roles(discord_allowed_roles());
                                gateway
                                    .identify()
                                    .await
                                    .map_err(|err| format!("discord identify: {err}"))?;
                                Ok(Arc::new(DiscordPlatform::new(adapter, gateway))
                                    as Arc<dyn GatewayPlatform>)
                            })
                        },
                    ));
                }
                Err(err) => eprintln!("[gateway] discord identify failed: {err}"),
            }
        }
        _ => skipped.push("discord (DISCORD_BOT_TOKEN)".into()),
    }

    match (
        platform_gate(&registry, &activation, "signal"),
        env("SIGNAL_HTTP_URL"),
        env("SIGNAL_ACCOUNT"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("signal"),
        (PlatformGate::Active, Some(base), Some(account)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let rebuild_base = base.clone();
            let rebuild_account = account.clone();
            platforms.push(supervised(
                Arc::new(SignalPlatform::new(SignalAdapter::new(
                    transport.into_shared(),
                    base,
                    account,
                ))),
                move || {
                    let base = rebuild_base.clone();
                    let account = rebuild_account.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter =
                            SignalAdapter::new(transport.into_shared(), base, account);
                        if !adapter.connect(true).await {
                            return Err("signal connect probe failed".to_string());
                        }
                        Ok(Arc::new(SignalPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("signal (SIGNAL_HTTP_URL, SIGNAL_ACCOUNT)".into()),
    }

    match (
        platform_gate(&registry, &activation, "ntfy"),
        env("NTFY_TOPIC"),
    ) {
        (PlatformGate::Disabled, _) => disabled.push("ntfy"),
        (PlatformGate::Active, Some(topic)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let server = env("NTFY_SERVER_URL").unwrap_or_else(|| "https://ntfy.sh".into());
            let rebuild_server = server.clone();
            let rebuild_topic = topic.clone();
            let rebuild_token = env("NTFY_TOKEN");
            platforms.push(supervised(
                Arc::new(NtfyPlatform::new(NtfyAdapter::new(
                    transport.into_shared(),
                    server,
                    topic,
                    env("NTFY_TOKEN"),
                ))),
                move || {
                    let server = rebuild_server.clone();
                    let topic = rebuild_topic.clone();
                    let token = rebuild_token.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter =
                            NtfyAdapter::new(transport.into_shared(), server, topic, token);
                        if !adapter.connect(true).await {
                            return Err("ntfy connect probe failed".to_string());
                        }
                        Ok(Arc::new(NtfyPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("ntfy (NTFY_TOPIC)".into()),
    }

    match (
        platform_gate(&registry, &activation, "weixin"),
        env("WEIXIN_ACCOUNT_ID"),
        env("WEIXIN_TOKEN"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("weixin"),
        (PlatformGate::Active, Some(account), Some(token)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let base =
                env("WEIXIN_BASE_URL").unwrap_or_else(|| "https://ilinkai.weixin.qq.com".into());
            let rebuild_base = base.clone();
            let rebuild_account = account.clone();
            let rebuild_token = token.clone();
            platforms.push(supervised(
                Arc::new(WeixinPlatform::new(WeixinAdapter::new(
                    transport.into_shared(),
                    base,
                    account,
                    token,
                ))),
                move || {
                    let base = rebuild_base.clone();
                    let account = rebuild_account.clone();
                    let token = rebuild_token.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter =
                            WeixinAdapter::new(transport.into_shared(), base, account, token);
                        if !adapter.connect(true).await {
                            return Err("weixin connect probe failed".to_string());
                        }
                        Ok(Arc::new(WeixinPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("weixin (WEIXIN_ACCOUNT_ID, WEIXIN_TOKEN)".into()),
    }

    match (
        platform_gate(&registry, &activation, "simplex"),
        env("SIMPLEX_WS_URL"),
    ) {
        (PlatformGate::Disabled, _) => disabled.push("simplex"),
        (PlatformGate::Active, Some(url)) => {
            let socket = WsSocket::connect(&url).map_err(|err| err.to_string())?;
            let rebuild_url = url.clone();
            platforms.push(supervised(
                Arc::new(SimplexPlatform::new(SimplexAdapter::new(
                    socket.into_shared(),
                ))),
                move || {
                    let url = rebuild_url.clone();
                    Box::pin(async move {
                        let socket = WsSocket::connect(&url).map_err(|err| err.to_string())?;
                        let mut adapter = SimplexAdapter::new(socket.into_shared());
                        if !adapter.connect(true).await {
                            return Err("simplex connect probe failed".to_string());
                        }
                        Ok(Arc::new(SimplexPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("simplex (SIMPLEX_WS_URL)".into()),
    }

    match (
        platform_gate(&registry, &activation, "irc"),
        env("IRC_SERVER"),
        env("IRC_NICKNAME"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("irc"),
        (PlatformGate::Active, Some(server), Some(nickname)) => {
            let port = env("IRC_PORT")
                .and_then(|value| value.parse::<u16>().ok())
                .unwrap_or(6667);
            let socket = TcpLineSocket::connect(&server, port)
                .await
                .map_err(|err| err.to_string())?;
            let channel = env("IRC_CHANNEL").unwrap_or_default();
            let rebuild_server = server.clone();
            let rebuild_nick = nickname.clone();
            let rebuild_channel = channel.clone();
            let rebuild_port = port;
            platforms.push(supervised(
                Arc::new(IrcPlatform::new(IrcAdapter::new(
                    socket.into_shared(),
                    nickname,
                    channel,
                ))),
                move || {
                    let server = rebuild_server.clone();
                    let nickname = rebuild_nick.clone();
                    let channel = rebuild_channel.clone();
                    Box::pin(async move {
                        let socket = TcpLineSocket::connect(&server, rebuild_port)
                            .await
                            .map_err(|err| err.to_string())?;
                        let mut adapter = IrcAdapter::new(socket.into_shared(), nickname, channel);
                        // connect(true) re-sends NICK/USER/JOIN — the handshake a fresh
                        // socket needs before any PRIVMSG arrives.
                        if !adapter.connect(true).await {
                            return Err("irc registration failed".to_string());
                        }
                        Ok(Arc::new(IrcPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("irc (IRC_SERVER, IRC_NICKNAME)".into()),
    }

    match (
        platform_gate(&registry, &activation, "matrix"),
        env("MATRIX_HOMESERVER"),
        env("MATRIX_ACCESS_TOKEN"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("matrix"),
        (PlatformGate::Active, Some(homeserver), Some(token)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let rebuild_home = homeserver.clone();
            let rebuild_token = token.clone();
            platforms.push(supervised(
                Arc::new(MatrixPlatform::new(MatrixAdapter::new(
                    transport.into_shared(),
                    homeserver,
                    token,
                ))),
                move || {
                    let homeserver = rebuild_home.clone();
                    let token = rebuild_token.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter =
                            MatrixAdapter::new(transport.into_shared(), homeserver, token);
                        if !adapter.connect(true).await {
                            return Err("matrix connect probe failed".to_string());
                        }
                        Ok(Arc::new(MatrixPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("matrix (MATRIX_HOMESERVER, MATRIX_ACCESS_TOKEN)".into()),
    }

    match (
        platform_gate(&registry, &activation, "mattermost"),
        env("MATTERMOST_URL"),
        env("MATTERMOST_TOKEN"),
        env("MATTERMOST_CHANNEL_ID"),
    ) {
        (PlatformGate::Disabled, _, _, _) => disabled.push("mattermost"),
        (PlatformGate::Active, Some(base), Some(token), Some(channel)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let rebuild_base = base.clone();
            let rebuild_token = token.clone();
            let rebuild_channel = channel.clone();
            platforms.push(supervised(
                Arc::new(MattermostPlatform::new(
                    MattermostAdapter::new(transport.into_shared(), base, token),
                    channel.clone(),
                )),
                move || {
                    let base = rebuild_base.clone();
                    let token = rebuild_token.clone();
                    let channel = rebuild_channel.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter =
                            MattermostAdapter::new(transport.into_shared(), base, token);
                        if !adapter.connect(true).await {
                            return Err("mattermost connect probe failed".to_string());
                        }
                        Ok(Arc::new(MattermostPlatform::new(adapter, channel))
                            as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped
            .push("mattermost (MATTERMOST_URL, MATTERMOST_TOKEN, MATTERMOST_CHANNEL_ID)".into()),
    }

    match (
        platform_gate(&registry, &activation, "whatsapp"),
        env("WHATSAPP_BRIDGE_URL"),
    ) {
        (PlatformGate::Disabled, _) => disabled.push("whatsapp"),
        (PlatformGate::Active, Some(base)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let rebuild_base = base.clone();
            platforms.push(supervised(
                Arc::new(WhatsAppPlatform::new(WhatsAppAdapter::new(
                    transport.into_shared(),
                    base,
                ))),
                move || {
                    let base = rebuild_base.clone();
                    Box::pin(async move {
                        let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                        let mut adapter = WhatsAppAdapter::new(transport.into_shared(), base);
                        if !adapter.connect(true).await {
                            return Err("whatsapp connect probe failed".to_string());
                        }
                        Ok(Arc::new(WhatsAppPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                    })
                },
            ));
        }
        _ => skipped.push("whatsapp (WHATSAPP_BRIDGE_URL)".into()),
    }

    match (
        platform_gate(&registry, &activation, "wecom"),
        env("WECOM_BOT_ID"),
        env("WECOM_SECRET"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("wecom"),
        (PlatformGate::Active, Some(bot_id), Some(secret)) => {
            let url = env("WECOM_WEBSOCKET_URL")
                .unwrap_or_else(|| vikram_gateway::platforms::wecom::WECOM_WS_URL.to_string());
            let socket = WsSocket::connect(&url).map_err(|err| err.to_string())?;
            let device = env("WECOM_DEVICE_ID").unwrap_or_else(|| "vikram".to_string());
            let mut adapter = WeComAdapter::new(
                socket.into_shared(),
                bot_id.clone(),
                secret.clone(),
                device.clone(),
            );
            if adapter.connect(false).await {
                let rebuild_url = url.clone();
                let rebuild_bot = bot_id;
                let rebuild_secret = secret;
                let rebuild_device = device;
                platforms.push(supervised(
                    Arc::new(WeComPlatform::new(adapter)),
                    move || {
                        let url = rebuild_url.clone();
                        let bot_id = rebuild_bot.clone();
                        let secret = rebuild_secret.clone();
                        let device = rebuild_device.clone();
                        Box::pin(async move {
                            let socket = WsSocket::connect(&url).map_err(|err| err.to_string())?;
                            let mut adapter =
                                WeComAdapter::new(socket.into_shared(), bot_id, secret, device);
                            // connect(true) re-sends the subscribe frame — the handshake a
                            // fresh socket needs before callbacks arrive.
                            if !adapter.connect(true).await {
                                return Err("wecom subscribe failed".to_string());
                            }
                            Ok(Arc::new(WeComPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                        })
                    },
                ));
            } else {
                eprintln!("[gateway] wecom subscription failed; platform skipped");
            }
        }
        _ => skipped.push("wecom (WECOM_BOT_ID, WECOM_SECRET)".into()),
    }

    match (
        platform_gate(&registry, &activation, "email"),
        env("EMAIL_FROM"),
        env("EMAIL_SMTP_HOST"),
        env("EMAIL_IMAP_HOST"),
    ) {
        (PlatformGate::Disabled, _, _, _) => disabled.push("email"),
        (PlatformGate::Active, Some(from), Some(smtp_host), Some(imap_host)) => {
            let tls = env("EMAIL_TLS").map(|v| v != "false").unwrap_or(true);
            let smtp_port = env("EMAIL_SMTP_PORT")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(if tls { 465 } else { 25 });
            let imap_port = env("EMAIL_IMAP_PORT")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(if tls { 993 } else { 143 });

            let smtp: vikram_gateway::socket::SharedLineSocket = if tls {
                Arc::new(
                    TlsLineSocket::connect(&smtp_host, smtp_port)
                        .await
                        .map_err(|err| format!("email smtp: {err}"))?,
                )
            } else {
                Arc::new(
                    TcpLineSocket::connect(&smtp_host, smtp_port)
                        .await
                        .map_err(|err| format!("email smtp: {err}"))?,
                )
            };
            let imap: vikram_gateway::socket::SharedLineSocket = if tls {
                Arc::new(
                    TlsLineSocket::connect(&imap_host, imap_port)
                        .await
                        .map_err(|err| format!("email imap: {err}"))?,
                )
            } else {
                Arc::new(
                    TcpLineSocket::connect(&imap_host, imap_port)
                        .await
                        .map_err(|err| format!("email imap: {err}"))?,
                )
            };
            let mut adapter = EmailAdapter::new(
                smtp,
                Some(imap),
                from.clone(),
                env("EMAIL_MAILBOX").unwrap_or_else(|| "INBOX".into()),
            );
            if let (Some(user), Some(password)) = (env("EMAIL_USERNAME"), env("EMAIL_PASSWORD")) {
                adapter = adapter.with_credentials(user, password);
            }
            if adapter.connect(false).await {
                let rebuild_from = from;
                let rebuild_smtp = (smtp_host.clone(), smtp_port, tls);
                let rebuild_imap = (imap_host.clone(), imap_port, tls);
                let rebuild_user = env("EMAIL_USERNAME");
                let rebuild_pass = env("EMAIL_PASSWORD");
                let rebuild_mailbox = env("EMAIL_MAILBOX")
                    .unwrap_or_else(|| "INBOX".to_string());
                platforms.push(supervised(
                    Arc::new(EmailPlatform::new(adapter)),
                    move || {
                        let from = rebuild_from.clone();
                        let (smtp_host, smtp_port, tls) = rebuild_smtp.clone();
                        let (imap_host, imap_port, _) = rebuild_imap.clone();
                        let user = rebuild_user.clone();
                        let pass = rebuild_pass.clone();
                        let mailbox = rebuild_mailbox.clone();
                        Box::pin(async move {
                            let connect_line: SharedLineSocket = if tls {
                                Arc::new(
                                    TlsLineSocket::connect(&smtp_host, smtp_port)
                                        .await
                                        .map_err(|err| format!("email smtp: {err}"))?,
                                )
                            } else {
                                Arc::new(
                                    TcpLineSocket::connect(&smtp_host, smtp_port)
                                        .await
                                        .map_err(|err| format!("email smtp: {err}"))?,
                                )
                            };
                            let imap: SharedLineSocket = if tls {
                                Arc::new(
                                    TlsLineSocket::connect(&imap_host, imap_port)
                                        .await
                                        .map_err(|err| format!("email imap: {err}"))?,
                                )
                            } else {
                                Arc::new(
                                    TcpLineSocket::connect(&imap_host, imap_port)
                                        .await
                                        .map_err(|err| format!("email imap: {err}"))?,
                                )
                            };
                            let mut adapter =
                                EmailAdapter::new(connect_line, Some(imap), from, mailbox);
                            if let (Some(user), Some(password)) = (user, pass) {
                                adapter = adapter.with_credentials(user, password);
                            }
                            if !adapter.connect(true).await {
                                return Err("email handshake failed".to_string());
                            }
                            Ok(Arc::new(EmailPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                        })
                    },
                ));
            } else {
                eprintln!("[gateway] email SMTP handshake failed; platform skipped");
            }
        }
        _ => skipped.push(
            "email (EMAIL_FROM, EMAIL_SMTP_HOST, EMAIL_IMAP_HOST; optional EMAIL_TLS, EMAIL_USERNAME, EMAIL_PASSWORD, EMAIL_MAILBOX)"
                .into(),
        ),
    }

    match (
        platform_gate(&registry, &activation, "yuanbao"),
        env("YUANBAO_APP_ID"),
        env("YUANBAO_APP_SECRET"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("yuanbao"),
        (PlatformGate::Active, Some(app_id), Some(app_secret)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let base = YuanbaoConfig::default();
            let config = YuanbaoConfig {
                app_id,
                app_secret,
                bot_id: env("YUANBAO_BOT_ID").unwrap_or_default(),
                ws_url: env("YUANBAO_WS_URL").unwrap_or(base.ws_url),
                api_domain: env("YUANBAO_API_DOMAIN").unwrap_or(base.api_domain),
                ..base
            };
            let socket = Arc::new(
                WsBinarySocket::connect(&config.ws_url)
                    .map_err(|err| format!("yuanbao socket: {err}"))?,
            );
            let mut adapter = YuanbaoAdapter::new(config, socket, transport.into_shared());
            if adapter.connect(false).await {
                let rebuild_ws =
                    env("YUANBAO_WS_URL").unwrap_or_else(|| YuanbaoConfig::default().ws_url);
                let rebuild_config = YuanbaoConfig {
                    app_id: env("YUANBAO_APP_ID").unwrap_or_default(),
                    app_secret: env("YUANBAO_APP_SECRET").unwrap_or_default(),
                    bot_id: env("YUANBAO_BOT_ID").unwrap_or_default(),
                    ws_url: rebuild_ws.clone(),
                    api_domain: env("YUANBAO_API_DOMAIN")
                        .unwrap_or_else(|| YuanbaoConfig::default().api_domain),
                    ..YuanbaoConfig::default()
                };
                platforms.push(supervised(
                    Arc::new(YuanbaoPlatform::new(adapter)),
                    move || {
                        let config = rebuild_config.clone();
                        let ws_url = rebuild_ws.clone();
                        Box::pin(async move {
                            let socket = Arc::new(
                                WsBinarySocket::connect(&ws_url)
                                    .map_err(|err| format!("yuanbao socket: {err}"))?,
                            );
                            let transport =
                                ReqwestTransport::new().map_err(|err| err.to_string())?;
                            let mut adapter =
                                YuanbaoAdapter::new(config, socket, transport.into_shared());
                            // connect(true) re-runs the sign-token + AUTH_BIND handshake.
                            if !adapter.connect(true).await {
                                return Err("yuanbao auth bind failed".to_string());
                            }
                            Ok(Arc::new(YuanbaoPlatform::new(adapter)) as Arc<dyn GatewayPlatform>)
                        })
                    },
                ));
            } else {
                eprintln!("[gateway] yuanbao auth bind failed; platform skipped");
            }
        }
        _ => skipped.push(
            "yuanbao (YUANBAO_APP_ID, YUANBAO_APP_SECRET; optional YUANBAO_BOT_ID, YUANBAO_WS_URL)"
                .into(),
        ),
    }

    match (
        platform_gate(&registry, &activation, "buzz"),
        env("BUZZ_RELAY_URL"),
        env("BUZZ_PRIVATE_KEY"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("buzz"),
        (PlatformGate::Active, Some(_), Some(_)) => match BuzzKeypair::from_env() {
            Ok(keys) => match BuzzAdapter::dial(keys.clone(), BuzzConfig::from_env()) {
                Ok(mut adapter) => {
                    if adapter.connect(false).await {
                        let rebuild_keys = keys.clone();
                        let rebuild_config = BuzzConfig::from_env();
                        platforms.push(supervised(
                            Arc::new(BuzzPlatform::new(adapter)),
                            move || {
                                let keys = rebuild_keys.clone();
                                let config = rebuild_config.clone();
                                Box::pin(async move {
                                    let mut adapter = BuzzAdapter::dial(keys, config)
                                        .map_err(|err| err.to_string())?;
                                    // connect(true) re-authenticates (NIP-42) and re-sends the
                                    // REQ subscriptions from the restored cursors.
                                    if !adapter.connect(true).await {
                                        return Err("buzz relay rejected the session".to_string());
                                    }
                                    Ok(Arc::new(BuzzPlatform::new(adapter))
                                        as Arc<dyn GatewayPlatform>)
                                })
                            },
                        ));
                    } else {
                        eprintln!("[gateway] buzz relay rejected the session; platform skipped");
                    }
                }
                Err(err) => eprintln!("[gateway] buzz socket failed: {err}; platform skipped"),
            },
            Err(err) => eprintln!("[gateway] buzz key invalid: {err}; platform skipped"),
        },
        _ => skipped.push("buzz (BUZZ_RELAY_URL, BUZZ_PRIVATE_KEY)".into()),
    }

    match (
        platform_gate(&registry, &activation, "dingtalk"),
        env("DINGTALK_CLIENT_ID"),
        env("DINGTALK_CLIENT_SECRET"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("dingtalk"),
        (PlatformGate::Active, Some(client_id), Some(client_secret)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let stream = vikram_gateway::platforms::dingtalk_stream::DingTalkStream::new(
                DingTalkCredential::new(client_id.clone(), client_secret.clone()),
                transport.into_shared(),
            );
            match stream.connect().await {
                Ok(_) => {
                    let rebuild_client = client_id;
                    let rebuild_secret = client_secret;
                    platforms.push(supervised(
                        Arc::new(DingTalkStreamPlatform::new(stream)),
                        move || {
                            let client_id = rebuild_client.clone();
                            let client_secret = rebuild_secret.clone();
                            Box::pin(async move {
                                let transport =
                                    ReqwestTransport::new().map_err(|err| err.to_string())?;
                                let stream =
                                    vikram_gateway::platforms::dingtalk_stream::DingTalkStream::new(
                                        DingTalkCredential::new(client_id, client_secret),
                                        transport.into_shared(),
                                    );
                                stream.connect().await.map_err(|err| err.to_string())?;
                                Ok(Arc::new(DingTalkStreamPlatform::new(stream))
                                    as Arc<dyn GatewayPlatform>)
                            })
                        },
                    ));
                }
                Err(err) => {
                    eprintln!("[gateway] dingtalk stream connect failed: {err}; platform skipped")
                }
            }
        }
        _ => skipped.push("dingtalk stream (DINGTALK_CLIENT_ID, DINGTALK_CLIENT_SECRET)".into()),
    }

    match (
        platform_gate(&registry, &activation, "photon"),
        env("PHOTON_SIDECAR_URL"),
        env("PHOTON_SIDECAR_TOKEN"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("photon"),
        (PlatformGate::Active, Some(url), Some(token)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let adapter = PhotonAdapter::new(transport.into_shared(), url.clone(), token.clone());
            let stream_url = format!("{}/inbound", url.trim_end_matches('/'));
            let source = Arc::new(ReqwestSse::connect(stream_url, token)?);
            platforms.push(Arc::new(PhotonPlatform::new(adapter, source)));
        }
        _ => skipped.push("photon (PHOTON_SIDECAR_URL, PHOTON_SIDECAR_TOKEN)".into()),
    }

    // Webhook-shaped platforms need the ingress listener; build their routes only when a bind
    // address is configured.
    let mut webhook_hub = WebhookHub::new();
    let mut webhook_routes = 0usize;

    match (
        platform_gate(&registry, &activation, "bluebubbles"),
        env("BLUEBUBBLES_SERVER_URL"),
        env("BLUEBUBBLES_PASSWORD"),
    ) {
        (PlatformGate::Disabled, _, _) => disabled.push("bluebubbles"),
        (PlatformGate::Active, Some(server), Some(password)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let adapter = Arc::new(BlueBubblesAdapter::new(
                transport.into_shared(),
                server,
                password.clone(),
            ));
            let platform = WebhookPlatform::new("bluebubbles", adapter.clone());
            let sender = platform.sender();
            let route_adapter = Arc::clone(&adapter);
            webhook_hub = webhook_hub.route(
                "/bluebubbles",
                event_route(move |request| {
                    let adapter = Arc::clone(&route_adapter);
                    let sender = sender.clone();
                    let password = password.clone();
                    Box::pin(async move {
                        // BlueBubbles documents the server password as a query parameter (the
                        // reference also accepts `x-password`). Refuse anything else outright.
                        let query = parse_query(&request.path);
                        let presented = query_value(&query, "password")
                            .map(str::to_string)
                            .or_else(|| request.header("x-password").map(str::to_string));
                        let matches = presented.as_deref().is_some_and(|given| {
                            constant_time_eq(given.as_bytes(), password.as_bytes())
                        });
                        if !matches {
                            return (403, "bad password".to_string());
                        }
                        let Ok(text) = request.body_text() else {
                            return (400, "body is not utf-8".to_string());
                        };
                        match adapter.parse_webhook(text) {
                            Ok(events) => {
                                for event in events {
                                    let _ = sender.send(event).await;
                                }
                                (200, "ok".to_string())
                            }
                            Err(err) => (400, err),
                        }
                    })
                }),
            );
            platforms.push(platform);
            webhook_routes += 1;
        }
        _ => skipped.push("bluebubbles (BLUEBUBBLES_SERVER_URL, BLUEBUBBLES_PASSWORD)".into()),
    }

    match (
        platform_gate(&registry, &activation, "whatsapp_cloud"),
        env("WHATSAPP_CLOUD_ACCESS_TOKEN"),
        env("WHATSAPP_CLOUD_PHONE_NUMBER_ID"),
        env("WHATSAPP_CLOUD_APP_SECRET"),
        env("WHATSAPP_CLOUD_VERIFY_TOKEN"),
    ) {
        (PlatformGate::Disabled, _, _, _, _) => disabled.push("whatsapp_cloud"),
        (
            PlatformGate::Active,
            Some(token),
            Some(phone_id),
            Some(app_secret),
            Some(verify_token),
        ) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let adapter = Arc::new(
                WhatsAppCloudAdapter::new(transport.into_shared(), token, phone_id)
                    .with_webhook_secrets(app_secret, verify_token),
            );
            let platform = WebhookPlatform::new("whatsapp_cloud", adapter.clone());
            let sender = platform.sender();
            let route_adapter = Arc::clone(&adapter);
            let dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
            webhook_hub = webhook_hub.route(
                "/whatsapp_cloud",
                event_route(move |request| {
                    let adapter = Arc::clone(&route_adapter);
                    let sender = sender.clone();
                    let dedup = Arc::clone(&dedup);
                    Box::pin(async move {
                        let query = parse_query(&request.path);
                        match request.method.as_str() {
                            "GET" => {
                                let mode = query_value(&query, "hub.mode").unwrap_or_default();
                                let token = query_value(&query, "hub.verify_token").unwrap_or_default();
                                let challenge =
                                    query_value(&query, "hub.challenge").unwrap_or_default();
                                match adapter.verify_webhook(mode, token, challenge) {
                                    Ok(challenge) => (200, challenge),
                                    Err(err) => (403, err),
                                }
                            }
                            "POST" => {
                                let signature = request
                                    .header("X-Hub-Signature-256")
                                    .unwrap_or_default()
                                    .to_string();
                                if !adapter.verify_signature(&request.body, &signature) {
                                    return (403, "bad signature".to_string());
                                }
                                let Ok(text) = request.body_text() else {
                                    return (400, "body is not utf-8".to_string());
                                };
                                match adapter.parse_webhook(text) {
                                    Ok(events) => {
                                        // Meta redelivers a webhook without a delivery receipt.
                                        // Ack the repeat without running its messages again;
                                        // statuses and errors carry no message id and stay keyless.
                                        if let Some(key) = whatsapp_cloud_event_key(text)
                                            && !dedup.first_seen(&key)
                                        {
                                            return (200, "ok".to_string());
                                        }
                                        for event in events {
                                            let _ = sender.send(event).await;
                                        }
                                        (200, "ok".to_string())
                                    }
                                    Err(err) => (400, err),
                                }
                            }
                            _ => (405, "method not allowed".to_string()),
                        }
                    })
                }),
            );
            platforms.push(platform);
            webhook_routes += 1;
        }
        _ => skipped.push(
            "whatsapp_cloud webhook (WHATSAPP_CLOUD_ACCESS_TOKEN, WHATSAPP_CLOUD_PHONE_NUMBER_ID, WHATSAPP_CLOUD_APP_SECRET, WHATSAPP_CLOUD_VERIFY_TOKEN)"
                .into(),
        ),
    }

    match (
        platform_gate(&registry, &activation, "sms"),
        env("TWILIO_ACCOUNT_SID"),
        env("TWILIO_AUTH_TOKEN"),
        env("TWILIO_FROM_NUMBER"),
        env("TWILIO_WEBHOOK_URL"),
    ) {
        (PlatformGate::Disabled, _, _, _, _) => disabled.push("sms"),
        (
            PlatformGate::Active,
            Some(account_sid),
            Some(auth_token),
            Some(from),
            Some(webhook_url),
        ) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let adapter = Arc::new(SmsAdapter::new(
                transport.into_shared(),
                account_sid,
                auth_token,
                from,
            ));
            let platform = WebhookPlatform::new("sms", adapter.clone());
            let sender = platform.sender();
            let route_adapter = Arc::clone(&adapter);
            webhook_hub = webhook_hub.route(
                "/sms",
                event_route(move |request| {
                    let adapter = Arc::clone(&route_adapter);
                    let sender = sender.clone();
                    let webhook_url = webhook_url.clone();
                    Box::pin(async move {
                        let Ok(text) = request.body_text() else {
                            return (400, "body is not utf-8".to_string());
                        };
                        let params = parse_form(text);
                        let borrowed: Vec<(&str, String)> = params
                            .iter()
                            .map(|(key, value)| (key.as_str(), value.clone()))
                            .collect();
                        let signature = request
                            .header("X-Twilio-Signature")
                            .unwrap_or_default()
                            .to_string();
                        if !adapter.verify_webhook(&webhook_url, &borrowed, &signature) {
                            return (403, "bad signature".to_string());
                        }
                        match adapter.parse_webhook(&borrowed) {
                            Ok(Some(event)) => {
                                let _ = sender.send(event).await;
                                (200, "ok".to_string())
                            }
                            Ok(None) => (200, "ignored".to_string()),
                            Err(err) => (400, err),
                        }
                    })
                }),
            );
            platforms.push(platform);
            webhook_routes += 1;
        }
        _ => skipped.push(
            "sms webhook (TWILIO_ACCOUNT_SID, TWILIO_AUTH_TOKEN, TWILIO_FROM_NUMBER, TWILIO_WEBHOOK_URL)"
                .into(),
        ),
    }

    // DingTalk's custom robot: outbound goes to `{api_base}/robot/send` with the access token
    // (plus HMAC signing when the robot has a secret); inbound is the enterprise-bot callback the
    // adapter's `parse_webhook` reads. Callback signature verification needs the enterprise app's
    // credentials, which a robot token does not carry — so the route authenticates posts itself
    // with the shared `DINGTALK_CALLBACK_TOKEN` (`?token=` or `x-dingtalk-token`), and refuses
    // outright when none is configured rather than accepting anonymous posts.
    match (
        platform_gate(&registry, &activation, "dingtalk_robot"),
        env("DINGTALK_ACCESS_TOKEN"),
    ) {
        (PlatformGate::Disabled, _) => disabled.push("dingtalk_robot"),
        (PlatformGate::Active, Some(token)) => {
            let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
            let mut adapter = DingTalkAdapter::new(
                transport.into_shared(),
                token,
                env("DINGTALK_ROBOT_SECRET"),
            );
            if let Some(base) = env("DINGTALK_API_BASE") {
                adapter = adapter.with_api_base(base);
            }
            let adapter = Arc::new(adapter);
            let platform = WebhookPlatform::new("dingtalk_robot", adapter.clone());
            let sender = platform.sender();
            let route_adapter = Arc::clone(&adapter);
            let callback_token = env("DINGTALK_CALLBACK_TOKEN");
            webhook_hub = webhook_hub.route(
                "/dingtalk_robot",
                event_route(move |request| {
                    let adapter = Arc::clone(&route_adapter);
                    let sender = sender.clone();
                    let callback_token = callback_token.clone();
                    Box::pin(async move {
                        if request.method != "POST" {
                            return (405, "method not allowed".to_string());
                        }
                        let query = parse_query(&request.path);
                        let presented = query_value(&query, "token")
                            .map(str::to_string)
                            .or_else(|| {
                                request
                                    .header("x-dingtalk-token")
                                    .map(str::to_string)
                            });
                        match callback_token.as_deref() {
                            Some(expected) => {
                                let ok = presented.as_deref().is_some_and(|value| {
                                    constant_time_eq(value.as_bytes(), expected.as_bytes())
                                });
                                if !ok {
                                    return (403, "bad token".to_string());
                                }
                            }
                            None => {
                                return (403, "dingtalk_robot inbound is not configured".to_string())
                            }
                        }
                        let Ok(text) = request.body_text() else {
                            return (400, "body is not utf-8".to_string());
                        };
                        match adapter.parse_webhook(text) {
                            Ok(events) => {
                                for event in events {
                                    let _ = sender.send(event).await;
                                }
                                (200, "ok".to_string())
                            }
                            Err(err) => (400, err),
                        }
                    })
                }),
            );
            platforms.push(platform);
            webhook_routes += 1;
        }
        _ => skipped.push(
            "dingtalk_robot webhook (DINGTALK_ACCESS_TOKEN; optional DINGTALK_ROBOT_SECRET, DINGTALK_API_BASE, DINGTALK_CALLBACK_TOKEN)"
                .into(),
        ),
    }

    let webhook_bind = env("GATEWAY_WEBHOOK_BIND");

    if webhook_bind.is_some() {
        match (
            platform_gate(&registry, &activation, "feishu"),
            env("FEISHU_APP_ID"),
            env("FEISHU_APP_SECRET"),
        ) {
            (PlatformGate::Disabled, _, _) => disabled.push("feishu"),
            (PlatformGate::Active, Some(app_id), Some(app_secret)) => {
                let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                let mut adapter = FeishuAdapter::new(transport.into_shared(), app_id, app_secret);
                if let Some(token) = env("FEISHU_VERIFICATION_TOKEN") {
                    adapter = adapter.with_verification_token(token);
                }
                if let Some(base) = env("FEISHU_API_BASE") {
                    adapter = adapter.with_api_base(base);
                }
                let adapter = Arc::new(adapter);
                let platform = WebhookPlatform::new("feishu", adapter.clone());
                let sender = platform.sender();
                let route_adapter = Arc::clone(&adapter);
                let dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
                webhook_hub = webhook_hub.route(
                    "/feishu",
                    event_route(move |request| {
                        let adapter = Arc::clone(&route_adapter);
                        let sender = sender.clone();
                        let dedup = Arc::clone(&dedup);
                        Box::pin(async move {
                            let Ok(text) = request.body_text() else {
                                return (400, "body is not utf-8".to_string());
                            };
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                                return (400, "body is not json".to_string());
                            };
                            // Feishu's subscription handshake is a challenge, not an event.
                            if value.get("type").and_then(|t| t.as_str())
                                == Some("url_verification")
                            {
                                let challenge = value
                                    .get("challenge")
                                    .and_then(|c| c.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                return (200, challenge);
                            }
                            if !adapter.verify_webhook(&value) {
                                return (403, "verification token mismatch".to_string());
                            }
                            match adapter.parse_webhook(text) {
                                Ok(events) => {
                                    // Feishu redelivers an event it did not see acknowledged. Ack
                                    // the repeat without dispatching it again; the challenge
                                    // already returned.
                                    if let Some(key) = feishu_event_key(text)
                                        && !dedup.first_seen(&key)
                                    {
                                        return (200, "ok".to_string());
                                    }
                                    for event in events {
                                        let _ = sender.send(event).await;
                                    }
                                    (200, "ok".to_string())
                                }
                                Err(err) => (400, err),
                            }
                        })
                    }),
                );
                platforms.push(platform);
                webhook_routes += 1;
            }
            _ => skipped.push("feishu webhook (FEISHU_APP_ID, FEISHU_APP_SECRET)".into()),
        }

        match (
            platform_gate(&registry, &activation, "line"),
            env("LINE_CHANNEL_ACCESS_TOKEN"),
            env("LINE_CHANNEL_SECRET"),
        ) {
            (PlatformGate::Disabled, _, _) => disabled.push("line"),
            (PlatformGate::Active, Some(token), Some(secret)) => {
                let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                let adapter = Arc::new(LineAdapter::new(transport.into_shared(), token, secret));
                let platform = WebhookPlatform::new("line", adapter.clone());
                let sender = platform.sender();
                let route_adapter = Arc::clone(&adapter);
                let dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
                webhook_hub = webhook_hub.route(
                    "/line",
                    event_route(move |request| {
                        let adapter = Arc::clone(&route_adapter);
                        let sender = sender.clone();
                        let dedup = Arc::clone(&dedup);
                        Box::pin(async move {
                            let signature = request
                                .header("X-Line-Signature")
                                .unwrap_or_default()
                                .to_string();
                            if !adapter.verify_webhook(&request.body, &signature) {
                                return (403, "bad signature".to_string());
                            }
                            let Ok(text) = request.body_text() else {
                                return (400, "body is not utf-8".to_string());
                            };
                            match adapter.parse_webhook(text) {
                                Ok(events) => {
                                    // LINE retries a delivery it did not see acknowledged.
                                    // Ack the repeat without running the same events again.
                                    if let Some(key) = line_event_key(text)
                                        && !dedup.first_seen(&key)
                                    {
                                        return (200, "ok".to_string());
                                    }
                                    for event in events {
                                        let _ = sender.send(event).await;
                                    }
                                    (200, "ok".to_string())
                                }
                                Err(err) => (400, err),
                            }
                        })
                    }),
                );
                platforms.push(platform);
                webhook_routes += 1;
            }
            _ => {
                skipped.push("line webhook (LINE_CHANNEL_ACCESS_TOKEN, LINE_CHANNEL_SECRET)".into())
            }
        }

        match (
            platform_gate(&registry, &activation, "slack"),
            env("SLACK_BOT_TOKEN"),
            env("SLACK_SIGNING_SECRET"),
        ) {
            (PlatformGate::Disabled, _, _) => disabled.push("slack"),
            (PlatformGate::Active, Some(bot_token), Some(secret)) => {
                let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                let mut adapter = SlackAdapter::new(transport.into_shared(), bot_token)
                    .with_signing_secret(secret);
                if let Some(base) = env("SLACK_API_BASE") {
                    adapter = adapter.with_api_base(base);
                }
                let adapter = Arc::new(adapter);
                let platform = WebhookPlatform::new("slack", adapter.clone());
                let sender = platform.sender();
                let route_adapter = Arc::clone(&adapter);
                let dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
                webhook_hub = webhook_hub.route(
                    "/slack",
                    event_route(move |request| {
                        let adapter = Arc::clone(&route_adapter);
                        let sender = sender.clone();
                        let dedup = Arc::clone(&dedup);
                        Box::pin(async move {
                            let Ok(text) = request.body_text() else {
                                return (400, "body is not utf-8".to_string());
                            };
                            let timestamp = request
                                .header("X-Slack-Request-Timestamp")
                                .unwrap_or_default()
                                .to_string();
                            let signature = request
                                .header("X-Slack-Signature")
                                .unwrap_or_default()
                                .to_string();
                            // Slack signs the url_verification handshake too. Verify
                            // before reflecting the challenge: an unsigned request
                            // must not make this endpoint answer anything.
                            if !adapter.verify_webhook(&request.body, &timestamp, &signature) {
                                return (403, "bad signature".to_string());
                            }
                            if let Some(challenge) = adapter.webhook_challenge(text) {
                                return (200, challenge);
                            }
                            match adapter.parse_webhook(text) {
                                Ok(events) => {
                                    // Slack retries a delivery it did not see answered in time.
                                    // Ack the repeat without running the turn again.
                                    if let Some(key) = slack_event_key(text)
                                        && !dedup.first_seen(&key)
                                    {
                                        return (200, "ok".to_string());
                                    }
                                    for event in events {
                                        let _ = sender.send(event).await;
                                    }
                                    (200, "ok".to_string())
                                }
                                Err(err) => (400, err),
                            }
                        })
                    }),
                );
                platforms.push(platform);
                webhook_routes += 1;
            }
            _ => skipped.push("slack webhook (SLACK_BOT_TOKEN, SLACK_SIGNING_SECRET)".into()),
        }

        // QQ Bot signs webhook POSTs with Ed25519 over `timestamp ++ body`.
        match (
            platform_gate(&registry, &activation, "qqbot"),
            env("QQ_BOT_APP_ID"),
            env("QQ_BOT_SECRET"),
        ) {
            (PlatformGate::Disabled, _, _) => disabled.push("qqbot"),
            (PlatformGate::Active, Some(app_id), Some(secret)) => {
                let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                let adapter = Arc::new(QqBotAdapter::new(transport.into_shared(), app_id, secret));
                if !adapter.has_webhook_secret() {
                    skipped.push(
                        "qqbot webhook (QQ_BOT_SECRET must be the 32-byte signing seed)".into(),
                    );
                } else {
                    let platform = WebhookPlatform::new("qqbot", adapter.clone());
                    let sender = platform.sender();
                    let route_adapter = Arc::clone(&adapter);
                    webhook_hub = webhook_hub.route(
                        "/qqbot",
                        event_route(move |request| {
                            let adapter = Arc::clone(&route_adapter);
                            let sender = sender.clone();
                            Box::pin(async move {
                                let timestamp = request
                                    .header("X-Signature-Timestamp")
                                    .unwrap_or_default()
                                    .to_string();
                                let signature = request
                                    .header("X-Signature-Ed25519")
                                    .unwrap_or_default()
                                    .to_string();
                                let Ok(text) = request.body_text() else {
                                    return (400, "body is not utf-8".to_string());
                                };
                                if !adapter.verify_webhook(&timestamp, &signature, text.as_bytes())
                                {
                                    return (403, "bad signature".to_string());
                                }
                                match adapter.parse_webhook(text) {
                                    Ok(events) => {
                                        for event in events {
                                            let _ = sender.send(event).await;
                                        }
                                        (200, "ok".to_string())
                                    }
                                    Err(err) => (400, err),
                                }
                            })
                        }),
                    );
                    platforms.push(platform);
                    webhook_routes += 1;
                }
            }
            _ => skipped.push("qqbot webhook (QQ_BOT_APP_ID, QQ_BOT_SECRET)".into()),
        }

        // Raft is a wake-only local bridge: it answers HTTP and hands the host a content-free hint.
        // Opt in with a bridge token — the routes are served on the same bind as every other
        // webhook, so enabling it must be explicit.
        match (
            platform_gate(&registry, &activation, "raft"),
            env("RAFT_BRIDGE_TOKEN"),
        ) {
            (PlatformGate::Disabled, _) => disabled.push("raft"),
            (PlatformGate::Active, Some(token)) => {
                let mut raft = RaftAdapter::new(RaftConfig {
                    host: env("RAFT_HOST").unwrap_or_else(|| "127.0.0.1".into()),
                    port: env("RAFT_PORT")
                        .and_then(|value| value.parse::<u16>().ok())
                        .unwrap_or(0),
                    path: env("RAFT_PATH").unwrap_or_else(|| "/wake".into()),
                    bridge_token: Some(token),
                    runtime_session: env("RAFT_RUNTIME_SESSION")
                        .unwrap_or_else(|| "default".into()),
                    max_body_bytes: 16_384,
                    dedup_window_ms: 300_000,
                    dedup_cap: 512,
                    activity_queue_cap: 500,
                });
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                let handler: MessageHandler = Arc::new(move |event| {
                    let tx = tx.clone();
                    Box::pin(async move {
                        let _ = tx.send(event).await;
                        None
                    })
                });
                raft.set_message_handler(handler);
                let raft = Arc::new(raft);
                for path in raft.routes() {
                    webhook_hub = webhook_hub.route(path, raft.clone());
                }
                platforms.push(Arc::new(ChannelPlatform::new(
                    "raft",
                    rx,
                    "raft is wake-only: reply through the raft CLI",
                )));
                webhook_routes += 4;
            }
            _ => skipped.push(
                "raft (RAFT_BRIDGE_TOKEN; optional RAFT_RUNTIME_SESSION, RAFT_PATH, RAFT_HOST, RAFT_PORT)"
                    .into(),
            ),
        }

        // Google Chat signs its webhook POSTs with a Google JWT.
        match (
            platform_gate(&registry, &activation, "google_chat"),
            env("GOOGLE_CHAT_WEBHOOK_URL"),
            env("GOOGLE_CHAT_PROJECT_NUMBER"),
        ) {
            (PlatformGate::Disabled, _, _) => disabled.push("google_chat"),
            (PlatformGate::Active, Some(webhook_url), Some(project)) => {
                let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                let adapter = Arc::new(
                    GoogleChatAdapter::new(transport.into_shared(), webhook_url)
                        .with_project_number(project),
                );
                let platform = WebhookPlatform::new("google_chat", adapter.clone());
                let sender = platform.sender();
                let route_adapter = Arc::clone(&adapter);
                let dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
                webhook_hub = webhook_hub.route(
                    "/google_chat",
                    event_route(move |request| {
                        let adapter = Arc::clone(&route_adapter);
                        let sender = sender.clone();
                        let dedup = Arc::clone(&dedup);
                        Box::pin(async move {
                            let authorization = request
                                .header("Authorization")
                                .unwrap_or_default()
                                .to_string();
                            if !adapter.verify_request(&authorization).await {
                                return (403, "bad JWT".to_string());
                            }
                            let Ok(text) = request.body_text() else {
                                return (400, "body is not utf-8".to_string());
                            };
                            match adapter.parse_webhook(text) {
                                Ok(events) => {
                                    // Google Chat can redeliver a message; ack the repeat
                                    // without running its turn again.
                                    if let Some(key) = google_chat_message_key(text)
                                        && !dedup.first_seen(&key)
                                    {
                                        return (200, "ok".to_string());
                                    }
                                    for event in events {
                                        let _ = sender.send(event).await;
                                    }
                                    (200, "ok".to_string())
                                }
                                Err(err) => (400, err),
                            }
                        })
                    }),
                );
                platforms.push(platform);
                webhook_routes += 1;
            }
            _ => skipped.push(
                "google_chat webhook (GOOGLE_CHAT_WEBHOOK_URL, GOOGLE_CHAT_PROJECT_NUMBER)".into(),
            ),
        }

        // Teams posts Bot Framework activities signed with a Microsoft JWT.
        match (
            platform_gate(&registry, &activation, "teams"),
            env("TEAMS_TENANT_ID"),
            env("TEAMS_CLIENT_ID"),
            env("TEAMS_CLIENT_SECRET"),
        ) {
            (PlatformGate::Disabled, _, _, _) => disabled.push("teams"),
            (PlatformGate::Active, Some(tenant), Some(client_id), Some(client_secret)) => {
                let transport = ReqwestTransport::new().map_err(|err| err.to_string())?;
                let adapter = Arc::new(TeamsAdapter::new(
                    transport.into_shared(),
                    tenant,
                    client_id,
                    client_secret,
                ));
                let platform = WebhookPlatform::new("teams", adapter.clone());
                let sender = platform.sender();
                let route_adapter = Arc::clone(&adapter);
                let dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
                webhook_hub = webhook_hub.route(
                    "/teams",
                    event_route(move |request| {
                        let adapter = Arc::clone(&route_adapter);
                        let sender = sender.clone();
                        let dedup = Arc::clone(&dedup);
                        Box::pin(async move {
                            let authorization = request
                                .header("Authorization")
                                .unwrap_or_default()
                                .to_string();
                            if !adapter.verify_request(&authorization).await {
                                return (403, "bad JWT".to_string());
                            }
                            let Ok(text) = request.body_text() else {
                                return (400, "body is not utf-8".to_string());
                            };
                            match adapter.parse_webhook(text) {
                                Ok(events) => {
                                    // Bot Framework can redeliver an activity it did not see
                                    // acknowledged. Ack the repeat without running it again.
                                    if let Some(key) = teams_activity_key(text)
                                        && !dedup.first_seen(&key)
                                    {
                                        return (200, "ok".to_string());
                                    }
                                    for event in events {
                                        let _ = sender.send(event).await;
                                    }
                                    (200, "ok".to_string())
                                }
                                Err(err) => (400, err),
                            }
                        })
                    }),
                );
                platforms.push(platform);
                webhook_routes += 1;
            }
            _ => skipped.push(
                "teams webhook (TEAMS_TENANT_ID, TEAMS_CLIENT_ID, TEAMS_CLIENT_SECRET)".into(),
            ),
        }

        // A2A is agent-facing: an unauthenticated `/a2a` would let anyone who can reach the bind
        // submit turns to the runtime, so the route requires `A2A_TOKEN` as a bearer credential —
        // the same shared-secret shape the other webhook routes verify. Without it configured the
        // route refuses rather than running open.
        match platform_gate(&registry, &activation, "a2a") {
            PlatformGate::Disabled => disabled.push("a2a"),
            _ => {
                let a2a_token = env("A2A_TOKEN");
                let engine = Arc::new(vikram_gateway::platforms::a2a::A2aEngine::new());
                let a2a = vikram_gateway::host::A2aPlatform::new(Arc::clone(&engine));
                let sender = a2a.sender();
                let route_engine = Arc::clone(&engine);
                let route_platform = Arc::clone(&a2a);
                webhook_hub = webhook_hub.route(
                    "/a2a",
                    event_route(move |request| {
                        let engine = Arc::clone(&route_engine);
                        let platform = Arc::clone(&route_platform);
                        let sender = sender.clone();
                        let a2a_token = a2a_token.clone();
                        Box::pin(async move {
                            if request.method != "POST" {
                                return (405, "method not allowed".to_string());
                            }
                            match a2a_token.as_deref() {
                                Some(expected) => {
                                    let authorization =
                                        request.header("Authorization").unwrap_or_default();
                                    let presented =
                                        authorization.strip_prefix("Bearer ").unwrap_or_default();
                                    if !constant_time_eq(presented.as_bytes(), expected.as_bytes())
                                    {
                                        return (401, "bad token".to_string());
                                    }
                                }
                                None => return (403, "a2a is not configured".to_string()),
                            }
                            let Ok(text) = request.body_text() else {
                                return (400, "body is not utf-8".to_string());
                            };
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                                return (400, "body is not json".to_string());
                            };
                            let response = engine.handle_jsonrpc(&value);
                            if value.get("method").and_then(|m| m.as_str()) == Some("message/send")
                                && let Some(task) = response.get("result")
                            {
                                let task_id = task.get("id").and_then(|v| v.as_str());
                                let context_id = task.get("contextId").and_then(|v| v.as_str());
                                if let (Some(task_id), Some(context_id)) = (task_id, context_id) {
                                    platform.remember(context_id, task_id);
                                    let prompt = a2a_text(&value);
                                    if !prompt.is_empty() {
                                        let platform_name =
                                            vikram_gateway::event::Platform::new("a2a")
                                                .expect("valid platform");
                                        let mut source = vikram_gateway::event::SessionSource::new(
                                            platform_name,
                                            context_id,
                                        );
                                        source.chat_type = "dm".to_string();
                                        let mut event = vikram_gateway::event::MessageEvent::new(
                                            prompt, source,
                                        );
                                        event.metadata.insert(
                                            "a2a_task".to_string(),
                                            serde_json::json!(task_id),
                                        );
                                        let _ = sender.send(event).await;
                                    }
                                }
                            }
                            (200, response.to_string())
                        })
                    }),
                );
                let card_engine = Arc::clone(&engine);
                webhook_hub = webhook_hub.route(
                    "/.well-known/agent.json",
                    event_route(move |request| {
                        let engine = Arc::clone(&card_engine);
                        Box::pin(async move {
                            if request.method != "GET" {
                                return (405, "method not allowed".to_string());
                            }
                            (200, engine.agent_card().to_string())
                        })
                    }),
                );
                platforms.push(a2a);
                webhook_routes += 1;
            }
        }
    }

    // User/project webhook platforms: `platform.json` manifests discovered under
    // `$VIKRAM_HOME/platforms/` and `./.vikram/platforms/`. Activation went through
    // the same registry gate as built-ins; `connect` runs the deferred loader,
    // which builds the bridge adapter from the manifest. The ingress route is
    // registered from the same config the adapter parsed, so send and receive
    // can never disagree about the mapping.
    for up in &user_platforms {
        let name = up.config.name.clone();
        match platform_gate(&registry, &activation, &name) {
            PlatformGate::Disabled => {
                eprintln!("[gateway] {name} disabled (vikram gateway enable {name} re-enables)");
            }
            PlatformGate::Unconfigured => {
                let missing: Vec<&str> = up
                    .config
                    .required_env
                    .iter()
                    .map(String::as_str)
                    .filter(|var| env(var).is_none())
                    .collect();
                skipped.push(format!(
                    "{name} ({})",
                    if missing.is_empty() {
                        "manifest present but not activated".to_string()
                    } else {
                        format!("missing {}", missing.join(", "))
                    }
                ));
            }
            PlatformGate::Active => match registry.connect(&name, &activation) {
                Ok(adapter) => {
                    let platform = WebhookPlatform::new(name.clone(), adapter);
                    let sender = platform.sender();
                    let config = up.config.clone();
                    webhook_hub = webhook_hub.route(
                        config.webhook_path.clone(),
                        event_route(move |request| {
                            let config = config.clone();
                            let sender = sender.clone();
                            Box::pin(async move {
                                // Token presentation: `?token=` query, `x-webhook-token`
                                // header, or `Authorization: Bearer <token>` — whichever
                                // the platform's backend can send.
                                let query = parse_query(&request.path);
                                let presented = query_value(&query, "token")
                                    .map(str::to_string)
                                    .or_else(|| {
                                        request.header("x-webhook-token").map(str::to_string)
                                    })
                                    .or_else(|| {
                                        request.header("authorization").and_then(|value| {
                                            value.strip_prefix("Bearer ").map(str::to_string)
                                        })
                                    });
                                if !config.verify_token(presented.as_deref()) {
                                    return (401, "bad token".to_string());
                                }
                                let Ok(text) = request.body_text() else {
                                    return (400, "body is not utf-8".to_string());
                                };
                                match config.parse_events(text) {
                                    Ok(events) => {
                                        for event in events {
                                            let _ = sender.send(event).await;
                                        }
                                        (200, "ok".to_string())
                                    }
                                    Err(err) => (400, err),
                                }
                            })
                        }),
                    );
                    platforms.push(platform);
                    webhook_routes += 1;
                }
                Err(err) => eprintln!("[gateway] {name}: {err}"),
            },
        }
    }

    // An explicit `gateway enable` with missing credentials is worth saying out loud: the
    // platform stays off, but silence would look like the toggle did nothing.
    for spec in gateway_config::platform_specs() {
        if toggles.toggle(spec.name) == Some(true) {
            let missing = spec.missing();
            if !missing.is_empty() {
                eprintln!(
                    "[gateway] {} is enabled but not configured; missing: {}",
                    spec.name,
                    missing.join(", ")
                );
            }
        }
    }

    if platforms.is_empty() {
        let mut message = format!(
            "no gateway platform is configured\nmissing: {}",
            skipped.join(", ")
        );
        if !disabled.is_empty() {
            message.push_str(&format!("\ndisabled: {}", disabled.join(", ")));
        }
        return Err(message);
    }
    for line in &skipped {
        eprintln!("[gateway] not configured: {line}");
    }
    for name in &disabled {
        eprintln!("[gateway] {name} disabled (vikram gateway enable {name} re-enables)");
    }

    // A pipe has no human at it: approvals are refused, never auto-granted. In process that
    // is the unattended posture on the first session; attached, there is no mode to set, so
    // the turn loop refuses each approval the hub announces instead.
    match &backend {
        GatewayBackend::Runtime(handle) if handle.mode() == PermissionMode::Ask => {
            if let Some(session) = handle.snapshot().sessions.first().map(|s| s.id.clone()) {
                handle
                    .set_mode_ephemeral(&session, PermissionMode::Unattended)
                    .map_err(|err| err.to_string())?;
            }
            eprintln!("[gateway] running unattended; anything needing approval is refused");
        }
        GatewayBackend::Hub(_) => {
            eprintln!("[gateway] running unattended; anything needing approval is refused");
        }
        GatewayBackend::Runtime(_) => {}
    }

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    // Sessions are keyed by the routing session key: it already encodes the platform, the chat,
    // and — for group chats under the default per-user isolation — the sender, so authorized
    // members of one group no longer share a transcript. Two platforms can still hand out the
    // same chat id, and the platform segment keeps their keys distinct.
    let routes = SessionRoutes {
        sessions: Arc::new(Mutex::new(HashMap::new())),
        presence: presence.map(Arc::new),
    };

    // Inbound authorization (access::authorize_source) runs on every event before a turn exists.
    // The pairing store holds the operator-approved senders; if it cannot be opened the gateway
    // still runs — allowlists and GATEWAY_ALLOW_ALL_USERS keep working, only pairing approvals are
    // lost, which is the deny-first direction.
    let pairing = match PairingStore::open(vikram_home().join("pairing")) {
        Ok(store) => Some(Arc::new(store)),
        Err(err) => {
            eprintln!("[gateway] pairing store unavailable: {err}; pairing approvals disabled");
            None
        }
    };
    let auth = Arc::new(IngressAuth {
        env: ProcessEnv,
        pairing,
    });

    if let Some(bind) = webhook_bind {
        if webhook_routes == 0 {
            eprintln!(
                "[gateway] GATEWAY_WEBHOOK_BIND is set but no webhook platform is configured"
            );
        } else {
            let hub: Arc<dyn WebhookHandler> = Arc::new(webhook_hub);
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                if let Err(err) = serve_webhooks(&bind, hub, stop).await {
                    eprintln!("[gateway] webhook ingress stopped: {err}");
                }
            });
        }
    }

    let mut tasks = Vec::new();
    // One transport for inbound attachments, shared by every platform's turn handler. It is built
    // here rather than per turn so the connection pool and the timeouts are reused.
    let media_transport: SharedTransport = ReqwestTransport::new()
        .map_err(|err| format!("could not build the media transport: {err}"))?
        .into_shared();
    // One file-backed delivery ledger shared by every platform: replies survive a restart and a
    // failed send is retried by the sweep instead of being dropped. If the store cannot be opened
    // the gateway still runs on the legacy send-and-forget path — never worse than before.
    let ledger = match DeliveryLedger::open(vikram_home().join("gateway_state.db")) {
        Ok(ledger) => Some(Arc::new(ledger)),
        Err(err) => {
            eprintln!("[gateway] delivery ledger unavailable: {err}; sends are not retried");
            None
        }
    };
    for platform in platforms {
        let backend = backend.clone();
        let routes = routes.clone();
        let media = Arc::clone(&media_transport);
        let auth = Arc::clone(&auth);
        let ledger = ledger.clone();
        let spec = auth_spec(platform.name());
        // Matrix `/sync` can replay a timeline event after a reconnect. Its transport has already
        // authenticated the sync, so drop a repeat at dispatch instead of starting the same turn —
        // and its tool side effects — twice.
        let dedup_matrix = platform.name() == "matrix";
        let matrix_dedup = Arc::new(InboundDedup::new(INBOUND_DEDUP_CAP, INBOUND_DEDUP_TTL));
        let outbound = Outbound {
            platform: Arc::clone(&platform),
            ledger: ledger.clone(),
        };
        let handler: vikram_gateway::host::ReplyHandler = Arc::new(move |event| {
            if dedup_matrix
                && let Some(key) = matrix_message_key(&event)
                && !matrix_dedup.first_seen(&key)
            {
                return Box::pin(async { None::<String> });
            }
            turn(
                backend.clone(),
                routes.clone(),
                media.clone(),
                Arc::clone(&auth),
                spec.clone(),
                outbound.clone(),
                event,
            )
        });
        let stop = stop_rx.clone();
        let name = platform.name().to_string();
        let platform_for_log = Arc::clone(&platform);
        tasks.push(tokio::spawn(async move {
            let stats = serve_with_ledger(platform, handler, stop, ledger.clone()).await;
            let suffix = if stats.errors > 0 {
                format!(", {} error(s)", stats.errors)
            } else {
                String::new()
            };
            eprintln!(
                "[gateway:{name}] stopped after {} event(s), {} repl{}",
                stats.events, stats.replies, suffix
            );
            let _ = platform_for_log;
        }));
    }

    eprintln!(
        "[gateway] serving {} platform(s); Ctrl+C stops",
        tasks.len()
    );
    tokio::select! {
        _ = tokio::signal::ctrl_c() => eprintln!("[gateway] stopping"),
        _ = async {
            for task in tasks {
                let _ = task.await;
            }
        } => {}
    }
    let _ = stop_tx.send(true);
    Ok(())
}

/// The caption a turn falls back to when the operator sent only an attachment.
const IMAGE_ONLY_CAPTION: &str = "[image attachment]";

/// The turn one inbound event becomes.
///
/// Text alone is the common case and stays exactly what it was. When attachments were fetched the
/// message carries them as image blocks next to the caption — or next to [`IMAGE_ONLY_CAPTION`],
/// because a turn whose text is empty would otherwise ask the model to interpret an image it was
/// never pointed at.
fn message_for_event(text: &str, images: Vec<ImageSource>) -> Message {
    if images.is_empty() {
        return Message::user(text);
    }
    let caption = if text.trim().is_empty() {
        IMAGE_ONLY_CAPTION.to_string()
    } else {
        text.to_string()
    };
    Message::user_with_images(caption, images)
}

/// Media blocks an assistant message committed during the turn asks the gateway to send back.
/// Only `Role::Assistant` counts: image blocks on user or tool messages are inbound content and
/// must never be echoed to the chat. The contract (`Block::Image`) already carries them; today no
/// producer emits them on assistant turns, so this is the delivery path waiting for one.
fn assistant_media(message: &Message) -> Vec<ImageSource> {
    if message.role != Role::Assistant {
        return Vec::new();
    }
    message.images().cloned().collect()
}

/// One contract image as an outbound attachment. Inline base64 becomes held bytes (a `data:` URL
/// is not something platform adapters can fetch); a fetch failure or undecodable payload is
/// `None` so the caller can log and skip rather than send a broken verb.
fn outbound_media(source: &ImageSource) -> Option<OutboundMedia> {
    match source {
        ImageSource::Url { url } => Some(OutboundMedia::image_url(url.clone())),
        ImageSource::Data { media_type, data } => {
            let bytes = crate::transforms::base64_decode(data).ok()?;
            Some(
                OutboundMedia::new(MediaKind::Image, GatewayMediaSource::Bytes(bytes))
                    .with_mime(media_type.clone()),
            )
        }
    }
}

/// Deliver the media an assistant turn produced, one ledgered [`OutboundVerb::Media`] each.
/// Fallback uniqueness for [`event_ledger_base`] when the platform supplied no message id.
static LEDGER_FALLBACK_SEQ: AtomicU64 = AtomicU64::new(0);

/// The ledger identity every verb of one inbound event hangs off (`{base}:media:{n}` etc.).
///
/// Platform message ids are only unique per chat — Telegram numbers them per chat — so the id is
/// namespaced by platform and chat. Without that, two chats' message "5" share one ledger row:
/// the second reply's enqueue hits `ON CONFLICT DO NOTHING`, the claim returns nothing, and the
/// message is reported sent while never leaving.
fn event_ledger_base(
    platform: &Arc<dyn GatewayPlatform>,
    event: &MessageEvent,
    chat_id: &str,
) -> String {
    event
        .ledger_message_id
        .clone()
        .or_else(|| event.message_id.clone())
        .map(|id| format!("{}:{chat_id}:{id}", platform.name()))
        .unwrap_or_else(|| {
            let seq = LEDGER_FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
            format!("{}:{chat_id}:{}:{seq}", platform.name(), now_unix())
        })
}

/// Ids hang off the event's delivery identity (`{base}:media:{n}`) so a redelivered event dedups
/// exactly like the text reply does; without a platform message id the fallback is unique per
/// event, matching what the host does for text.
async fn deliver_assistant_media(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    event: &MessageEvent,
    chat_id: &str,
    sources: &[ImageSource],
) {
    if sources.is_empty() {
        return;
    }
    let base = event_ledger_base(platform, event, chat_id);
    for (index, source) in sources.iter().enumerate() {
        let Some(media) = outbound_media(source) else {
            eprintln!(
                "[gateway:{}] assistant media could not be encoded; skipped",
                platform.name()
            );
            continue;
        };
        let verb = OutboundVerb::media(media);
        let result = deliver_verb(
            platform,
            ledger,
            &format!("{base}:media:{index}"),
            chat_id,
            &verb,
            None,
        )
        .await;
        if !result.success {
            eprintln!(
                "[gateway:{}] media reply to {chat_id} failed: {}",
                platform.name(),
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            );
        }
    }
}

/// The line a chat-facing tool ends its output with to ask the reply to carry a native poll:
/// `POLL:{"question":"…","options":["a","b"]}` on its own line. The marker rides the committed
/// tool result the way `IMAGE:` does, but its payload is already the shape
/// [`OutboundVerb::Poll`] sends, so no contract block type is needed: the tool result message
/// itself is the carrier.
const POLL_MARKER_PREFIX: &str = "POLL:";

/// One turn carries at most this many polls; a flooded tool batch must not spam the chat.
const MAX_TURN_POLLS: usize = 4;

/// The line a chat-facing tool ends its output with to ask the reply to carry a native card:
/// `CARD:{...}` on its own line. The payload is already the shape [`OutboundVerb::Card`] sends —
/// provider-native JSON passed through untouched — so, like the poll marker, the tool result
/// message itself is the carrier and no contract block type is needed.
const CARD_MARKER_PREFIX: &str = "CARD:";

/// One turn carries at most this many cards; same flood guard as [`MAX_TURN_POLLS`].
const MAX_TURN_CARDS: usize = 4;

/// Longest `CARD:` payload the gateway will deliver. The marker must stay a single line, so the
/// cap is on the raw JSON text, not the parsed value.
const MAX_CARD_MARKER_BYTES: usize = 16_000;

/// The line a chat-facing tool ends its output with to ask the reply to carry an unsent message
/// preview: `DRAFT:{"text":"…"}` on its own line. The payload is already the shape
/// [`OutboundVerb::Draft`] sends minus the caller-chosen `draft_id`, which the gateway derives
/// from the delivery identity so a retried or redelivered event animates the same preview
/// instead of opening a second one.
const DRAFT_MARKER_PREFIX: &str = "DRAFT:";

/// One turn carries at most this many drafts; same flood guard as [`MAX_TURN_POLLS`].
const MAX_TURN_DRAFTS: usize = 4;

/// Longest `DRAFT:` payload the gateway will deliver; same single-line cap as
/// [`MAX_CARD_MARKER_BYTES`].
const MAX_DRAFT_MARKER_BYTES: usize = 16_000;

/// The line a chat-facing tool ends its output with to ask the reply to react to the inbound
/// message: `REACT:{"emoji":"…","remove":false}` on its own line. Unlike the other markers the
/// payload names no target — the gateway attaches the reaction to the platform message id of
/// the event that triggered the turn, which is the only message a turn can honestly react to.
const REACT_MARKER_PREFIX: &str = "REACT:";

/// One turn carries at most this many reactions; same flood guard as [`MAX_TURN_POLLS`].
const MAX_TURN_REACTIONS: usize = 4;

/// Longest emoji a `REACT:` marker will carry; the tool caps at the same size, and anything
/// larger is not an emoji sequence a platform would accept anyway.
const MAX_REACTION_EMOJI_BYTES: usize = 128;

/// The JSON body of a [`REACT_MARKER_PREFIX`] line.
#[derive(serde::Deserialize)]
struct ReactionMarker {
    emoji: String,
    #[serde(default)]
    remove: bool,
}

/// The JSON body of a [`DRAFT_MARKER_PREFIX`] line.
#[derive(serde::Deserialize)]
struct DraftMarker {
    text: String,
}

/// The JSON body of a [`POLL_MARKER_PREFIX`] line.
#[derive(serde::Deserialize)]
struct PollMarker {
    question: String,
    options: Vec<String>,
}

/// Whether a tool's output may raise a poll. Most builtin tools never qualify: their results
/// carry fetched or computed content (a page, a file, a shell log) where the marker could appear
/// by accident or by injection. Only surfaces whose marker is deliberate qualify — operator-
/// installed code (`mcp.*`, `plugin.execute`) and `message.poll`, a builtin whose entire purpose
/// is emitting the marker.
fn poll_marker_tool(name: &str) -> bool {
    name.starts_with("mcp.") || name == "plugin.execute" || name == "message.poll"
}

/// Whether a tool's output may raise a card. Same deliberate-marker rule as
/// [`poll_marker_tool`]: operator-installed code and `message.card`, the builtin whose entire
/// purpose is emitting the marker.
fn card_marker_tool(name: &str) -> bool {
    name.starts_with("mcp.") || name == "plugin.execute" || name == "message.card"
}

/// Whether a tool's output may raise a draft. Same deliberate-marker rule as
/// [`poll_marker_tool`]: operator-installed code and `message.draft`, the builtin whose entire
/// purpose is emitting the marker.
fn draft_marker_tool(name: &str) -> bool {
    name.starts_with("mcp.") || name == "plugin.execute" || name == "message.draft"
}

/// Whether a tool's output may raise a reaction. Same deliberate-marker rule as
/// [`poll_marker_tool`]: operator-installed code and `message.react`, the builtin whose entire
/// purpose is emitting the marker.
fn react_marker_tool(name: &str) -> bool {
    name.starts_with("mcp.") || name == "plugin.execute" || name == "message.react"
}

/// Every well-formed `POLL:` line in a tool result, as `(question, options)`. A line whose JSON
/// does not describe a sendable poll — a blank question, or fewer than two usable options once
/// blanks are dropped and duplicates collapsed — is skipped rather than pushed onto a platform
/// that would refuse it anyway.
fn poll_markers(content: &str) -> Vec<(String, Vec<String>)> {
    let mut polls = Vec::new();
    for line in content.lines() {
        let Some(raw) = line.strip_prefix(POLL_MARKER_PREFIX) else {
            continue;
        };
        let Ok(marker) = serde_json::from_str::<PollMarker>(raw.trim()) else {
            continue;
        };
        let question = marker.question.trim();
        if question.is_empty() {
            continue;
        }
        let mut options: Vec<String> = Vec::new();
        for option in marker.options {
            let option = option.trim();
            if !option.is_empty() && !options.iter().any(|seen| seen == option) {
                options.push(option.to_owned());
            }
        }
        if options.len() < 2 {
            continue;
        }
        polls.push((question.to_owned(), options));
    }
    polls
}

/// Every well-formed `CARD:` line in a tool result, as the card payload. A line whose JSON is
/// not an object — or is too large to have come from a marker — is skipped rather than pushed
/// onto a platform that would refuse it anyway.
fn card_markers(content: &str) -> Vec<serde_json::Value> {
    let mut cards = Vec::new();
    for line in content.lines() {
        let Some(raw) = line.strip_prefix(CARD_MARKER_PREFIX) else {
            continue;
        };
        let raw = raw.trim();
        if raw.len() > MAX_CARD_MARKER_BYTES {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(raw) else {
            continue;
        };
        if payload.as_object().is_some_and(|map| !map.is_empty()) {
            cards.push(payload);
        }
    }
    cards
}

/// Every well-formed `DRAFT:` line in a tool result, as draft texts. A line whose JSON does not
/// describe a sendable draft — not an object with a `text` string, blank text, or a payload too
/// large to have come from a marker — is skipped rather than pushed onto a platform that would
/// refuse it anyway.
fn draft_markers(content: &str) -> Vec<String> {
    let mut drafts = Vec::new();
    for line in content.lines() {
        let Some(raw) = line.strip_prefix(DRAFT_MARKER_PREFIX) else {
            continue;
        };
        let raw = raw.trim();
        if raw.len() > MAX_DRAFT_MARKER_BYTES {
            continue;
        }
        let Ok(marker) = serde_json::from_str::<DraftMarker>(raw) else {
            continue;
        };
        if marker.text.trim().is_empty() {
            continue;
        }
        drafts.push(marker.text);
    }
    drafts
}

/// Every well-formed `REACT:` line in a tool result, as `(emoji, remove)` pairs. A line whose
/// JSON does not describe a sendable reaction — a missing or blank emoji, or one too large to
/// be an emoji sequence — is skipped rather than pushed onto a platform that would refuse it
/// anyway.
fn reaction_markers(content: &str) -> Vec<(String, bool)> {
    let mut reactions = Vec::new();
    for line in content.lines() {
        let Some(raw) = line.strip_prefix(REACT_MARKER_PREFIX) else {
            continue;
        };
        let Ok(marker) = serde_json::from_str::<ReactionMarker>(raw.trim()) else {
            continue;
        };
        let emoji = marker.emoji.trim();
        if emoji.is_empty() || emoji.len() > MAX_REACTION_EMOJI_BYTES {
            continue;
        }
        reactions.push((emoji.to_owned(), marker.remove));
    }
    reactions
}

/// The polls, cards, drafts and reactions a turn's committed messages asked the gateway to send. Assistant
/// messages carry the `ToolCall` blocks naming each call; tool messages carry the `ToolResult`
/// content the markers ride in. Both arrive through `MessageCommitted` call-then-result, so the
/// name map is always populated before the result that needs it.
#[derive(Default)]
struct TurnMarkers {
    names: HashMap<ToolCallId, String>,
    polls: Vec<(String, Vec<String>)>,
    cards: Vec<serde_json::Value>,
    drafts: Vec<String>,
    reactions: Vec<(String, bool)>,
}

impl TurnMarkers {
    fn observe(&mut self, message: &Message) {
        match message.role {
            Role::Assistant => {
                for block in &message.blocks {
                    if let Block::ToolCall { call } = block {
                        self.names.insert(call.id.clone(), call.name.clone());
                    }
                }
            }
            Role::Tool => {
                for block in &message.blocks {
                    let Block::ToolResult {
                        call, content, ok, ..
                    } = block
                    else {
                        continue;
                    };
                    if !*ok {
                        continue;
                    }
                    let Some(name) = self.names.get(call) else {
                        continue;
                    };
                    if self.polls.len() < MAX_TURN_POLLS && poll_marker_tool(name) {
                        for poll in poll_markers(content) {
                            if self.polls.len() >= MAX_TURN_POLLS {
                                break;
                            }
                            self.polls.push(poll);
                        }
                    }
                    if self.cards.len() < MAX_TURN_CARDS && card_marker_tool(name) {
                        for card in card_markers(content) {
                            if self.cards.len() >= MAX_TURN_CARDS {
                                break;
                            }
                            self.cards.push(card);
                        }
                    }
                    if self.drafts.len() < MAX_TURN_DRAFTS && draft_marker_tool(name) {
                        for draft in draft_markers(content) {
                            if self.drafts.len() >= MAX_TURN_DRAFTS {
                                break;
                            }
                            self.drafts.push(draft);
                        }
                    }
                    if self.reactions.len() < MAX_TURN_REACTIONS && react_marker_tool(name) {
                        for reaction in reaction_markers(content) {
                            if self.reactions.len() >= MAX_TURN_REACTIONS {
                                break;
                            }
                            self.reactions.push(reaction);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Deliver the polls a turn produced, one ledgered [`OutboundVerb::Poll`] each. Ids hang off
/// the event's delivery identity (`{base}:poll:{n}`) so a redelivered event dedups exactly
/// like the text reply and the media verbs do.
async fn deliver_assistant_polls(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    event: &MessageEvent,
    chat_id: &str,
    polls: &[(String, Vec<String>)],
) {
    if polls.is_empty() {
        return;
    }
    let base = event_ledger_base(platform, event, chat_id);
    for (index, (question, options)) in polls.iter().enumerate() {
        let verb = OutboundVerb::poll(question.clone(), options.clone());
        let result = deliver_verb(
            platform,
            ledger,
            &format!("{base}:poll:{index}"),
            chat_id,
            &verb,
            None,
        )
        .await;
        if !result.success {
            eprintln!(
                "[gateway:{}] poll reply to {chat_id} failed: {}",
                platform.name(),
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            );
        }
    }
}

/// Deliver the cards a turn produced, one ledgered [`OutboundVerb::Card`] each. Ids hang off
/// the event's delivery identity (`{base}:card:{n}`) so a redelivered event dedups exactly
/// like the text reply, the media verbs and the polls do. A platform without card support
/// refuses the verb honestly through [`PlatformAdapter::send_card`]'s default.
async fn deliver_assistant_cards(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    event: &MessageEvent,
    chat_id: &str,
    cards: &[serde_json::Value],
) {
    if cards.is_empty() {
        return;
    }
    let base = event_ledger_base(platform, event, chat_id);
    for (index, payload) in cards.iter().enumerate() {
        let verb = OutboundVerb::card(payload.clone());
        let result = deliver_verb(
            platform,
            ledger,
            &format!("{base}:card:{index}"),
            chat_id,
            &verb,
            None,
        )
        .await;
        if !result.success {
            eprintln!(
                "[gateway:{}] card reply to {chat_id} failed: {}",
                platform.name(),
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            );
        }
    }
}

/// A stable `u64` draft id for one ledgered draft delivery. [`OutboundVerb::Draft`]'s id is
/// chosen by the caller — platforms that stream drafts animate the same preview for the same id
/// — so hashing the delivery identity keeps ledger retries and event redeliveries on one
/// preview while distinct markers still open distinct ones.
fn draft_id_for(delivery_id: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in delivery_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Deliver the drafts a turn produced, one ledgered [`OutboundVerb::Draft`] each. Ids hang off
/// the event's delivery identity (`{base}:draft:{n}`) so a redelivered event dedups exactly
/// like the text reply, the media verbs, the polls and the cards do; the verb's `draft_id` is
/// derived from that same identity so a retry animates the same preview. A platform without
/// draft-streaming support refuses the verb honestly through
/// [`PlatformAdapter::send_draft`]'s default.
async fn deliver_assistant_drafts(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    event: &MessageEvent,
    chat_id: &str,
    drafts: &[String],
) {
    if drafts.is_empty() {
        return;
    }
    let base = event_ledger_base(platform, event, chat_id);
    for (index, text) in drafts.iter().enumerate() {
        let delivery_id = format!("{base}:draft:{index}");
        let verb = OutboundVerb::draft(draft_id_for(&delivery_id), text.clone());
        let result = deliver_verb(platform, ledger, &delivery_id, chat_id, &verb, None).await;
        if !result.success {
            eprintln!(
                "[gateway:{}] draft reply to {chat_id} failed: {}",
                platform.name(),
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            );
        }
    }
}

/// Deliver the reactions a turn produced, one ledgered [`OutboundVerb::Reaction`] each. The
/// target is the platform message id of the event that triggered the turn (`message_id`, with
/// `source.message_id` as the fallback some adapters only fill there); an event that carried
/// no message id cannot be reacted to, so the markers are dropped with a log line rather than
/// aimed at a guessed message. Ids hang off the event's delivery identity
/// (`{base}:react:{n}`) so a redelivered event dedups exactly like the text reply and the
/// other verbs do. A platform without reaction support refuses the verb honestly through
/// [`PlatformAdapter::add_reaction`]'s default.
async fn deliver_assistant_reactions(
    platform: &Arc<dyn GatewayPlatform>,
    ledger: Option<&DeliveryLedger>,
    event: &MessageEvent,
    chat_id: &str,
    reactions: &[(String, bool)],
) {
    if reactions.is_empty() {
        return;
    }
    let Some(target) = event
        .message_id
        .clone()
        .or_else(|| event.source.message_id.clone())
    else {
        eprintln!(
            "[gateway:{}] reaction markers dropped: event carried no message id",
            platform.name()
        );
        return;
    };
    let base = event_ledger_base(platform, event, chat_id);
    for (index, (emoji, remove)) in reactions.iter().enumerate() {
        let verb = if *remove {
            OutboundVerb::remove_reaction(target.clone(), emoji.clone())
        } else {
            OutboundVerb::reaction(target.clone(), emoji.clone())
        };
        let result = deliver_verb(
            platform,
            ledger,
            &format!("{base}:react:{index}"),
            chat_id,
            &verb,
            None,
        )
        .await;
        if !result.success {
            eprintln!(
                "[gateway:{}] reaction on {chat_id} failed: {}",
                platform.name(),
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| "unknown error".into())
            );
        }
    }
}

/// What a turn needs to deliver non-text outbound verbs itself: the platform to send through
/// and the ledger that dedups and retries the send. The text reply still returns through the
/// host's own path.
#[derive(Clone)]
struct Outbound {
    platform: Arc<dyn GatewayPlatform>,
    ledger: Option<Arc<DeliveryLedger>>,
}

/// `DISCORD_ALLOWED_ROLES` — comma-separated role ids whose holders the central authorizer
/// treats as adapter-verified (access step 5). Empty/unset means roles never grant access.
fn discord_allowed_roles() -> Vec<String> {
    env("DISCORD_ALLOWED_ROLES")
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|role| !role.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// What every inbound event shares: the per-key session map plus the optional presence
/// resolver DMs route "talk to Vikram" through (docs/always-on.md §4.1).
#[derive(Clone)]
struct SessionRoutes {
    sessions: Arc<Mutex<HashMap<String, vikram_contracts::SessionId>>>,
    presence: Option<Arc<crate::presence::Presence>>,
}

/// The runtime a gateway turn runs on: this process's own, or the hub's when one is live on
/// this machine. The hub arm carries the whole message, image blocks included (within the
/// link's request-body ceiling), and approvals seen on the wire are refused rather than left
/// waiting on a human this pipe does not have.
#[derive(Clone)]
enum GatewayBackend {
    Runtime(RuntimeHandle),
    Hub(HubClient),
}

impl GatewayBackend {
    async fn create_session(&self, title: String) -> Option<SessionId> {
        match self {
            Self::Runtime(handle) => handle.create_session(Some(title)).ok(),
            Self::Hub(client) => crate::chat::hub_call(client.clone(), move |client| {
                client.create_session(Some(&title))
            })
            .await
            .ok(),
        }
    }

    async fn open_session(&self, id: &SessionId) -> Option<SessionId> {
        match self {
            Self::Runtime(handle) => handle.open_session(id).ok(),
            // The hub's submit route opens a durable row it has not loaded, and the presence
            // resolver only hands out rows the shared store holds, so the id is submittable
            // as-is; a vanished row fails at submit and the turn is dropped, never rerouted.
            Self::Hub(_) => Some(id.clone()),
        }
    }

    /// Submit the turn's whole message. `fallback` is the caption text alone, for the arms
    /// that cannot carry the images.
    async fn submit_turn(
        &self,
        session: &SessionId,
        message: Message,
        _fallback: String,
        _carried_images: bool,
    ) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle
                .submit_message(session, message)
                .map_err(|err| err.to_string()),
            Self::Hub(client) => {
                let session = session.clone();
                crate::chat::hub_call(client.clone(), move |client| {
                    client.submit_message(&session, &message)
                })
                .await
            }
        }
    }

    async fn submit_text(&self, session: &SessionId, text: String) -> Result<(), String> {
        match self {
            Self::Runtime(handle) => handle.submit(session, text).map_err(|err| err.to_string()),
            Self::Hub(client) => {
                let session = session.clone();
                crate::chat::hub_call(client.clone(), move |client| client.submit(&session, &text))
                    .await
            }
        }
    }

    /// Refuse an approval the hub announced. Only the hub arm produces these; the in-process
    /// arm's posture was already settled unattended at boot.
    async fn refuse_approval(&self, approval: ApprovalId) {
        if let Self::Hub(client) = self {
            let _ = crate::chat::hub_call(client.clone(), move |client| {
                client.answer_approval(&approval, false, false)
            })
            .await;
        }
    }

    fn turn_events(&self) -> Result<TurnEvents, String> {
        match self {
            Self::Runtime(handle) => Ok(TurnEvents::Runtime(handle.events())),
            Self::Hub(client) => Ok(TurnEvents::Hub(crate::chat::hub_event_bridge(client)?)),
        }
    }
}

/// One turn-relevant observation, normalised across the in-process bus and the hub stream so
/// the reply loop below exists once.
enum TurnEvent {
    Delta(String),
    Reset,
    Committed(Message),
    Finished(vikram_runtime::types::TurnOutcome),
    Approval(ApprovalId),
    Lagged,
    Closed,
    Other,
}

enum TurnEvents {
    Runtime(tokio::sync::broadcast::Receiver<RuntimeEvent>),
    Hub(tokio::sync::mpsc::Receiver<WireEvent>),
}

impl TurnEvents {
    async fn next(&mut self, session: &SessionId) -> TurnEvent {
        match self {
            Self::Runtime(events) => match events.recv().await {
                Ok(RuntimeEvent::StreamDelta {
                    session: sid, text, ..
                }) if sid == *session => TurnEvent::Delta(text),
                Ok(RuntimeEvent::StreamReset { session: sid, .. }) if sid == *session => {
                    TurnEvent::Reset
                }
                Ok(RuntimeEvent::MessageCommitted {
                    session: sid,
                    message,
                }) if sid == *session => TurnEvent::Committed(message),
                Ok(RuntimeEvent::TurnFinished {
                    session: sid,
                    outcome,
                    ..
                }) if sid == *session => TurnEvent::Finished(outcome),
                Ok(RuntimeEvent::Shutdown) => TurnEvent::Closed,
                Ok(_) => TurnEvent::Other,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => TurnEvent::Lagged,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => TurnEvent::Closed,
            },
            Self::Hub(events) => {
                let Some(wire) = events.recv().await else {
                    return TurnEvent::Closed;
                };
                match wire.event {
                    EventKind::StreamDelta {
                        session: sid, text, ..
                    } if sid == *session => TurnEvent::Delta(text),
                    EventKind::StreamReset { session: sid, .. } if sid == *session => {
                        TurnEvent::Reset
                    }
                    EventKind::MessageCommitted {
                        session: sid,
                        message,
                    } if sid == *session => TurnEvent::Committed(message),
                    EventKind::TurnFinished {
                        session: sid,
                        outcome,
                        ..
                    } if sid == *session => TurnEvent::Finished(outcome),
                    EventKind::ApprovalRequested(row) if row.session == *session => {
                        TurnEvent::Approval(row.approval)
                    }
                    EventKind::Lagged { .. } => TurnEvent::Lagged,
                    EventKind::Shutdown => TurnEvent::Closed,
                    _ => TurnEvent::Other,
                }
            }
        }
    }
}

/// One inbound event → one runtime turn → the turn's text.
///
/// Authorization runs first: `access::authorize_source` decides whether this sender may talk to
/// the agent at all, and an unauthorized event is dropped before a session exists or a single
/// attachment is fetched. Synthetic `internal` events (the raft wake bridge) are exempt — they are
/// produced inside this process, not by a chat peer.
fn turn(
    backend: GatewayBackend,
    routes: SessionRoutes,
    media_transport: SharedTransport,
    auth: Arc<IngressAuth>,
    spec: PlatformAuthSpec,
    outbound: Outbound,
    event: MessageEvent,
) -> vikram_gateway::host::ReplyFuture {
    Box::pin(async move {
        if !event.internal {
            let input = AuthzInput {
                source: &event.source,
                role_authorized: event.source.role_authorized,
                is_bot: event.source.is_bot,
                spec: &spec,
                allow_adapter_delegation: true,
            };
            let pairing = auth
                .pairing
                .as_deref()
                .map(|store| store as &dyn PairingVerdict);
            if !authorize_source(&input, &auth.env, pairing) {
                eprintln!(
                    "[gateway:{}] dropped message from unauthorized sender (chat {}, user {:?})",
                    event.source.platform, event.source.chat_id, event.source.user_id
                );
                return None;
            }
        }
        let chat = event.source.chat_id.clone();
        let session_key = build_session_key(
            &event.source,
            &SessionKeyOptions::default(),
            event.source.profile.as_deref(),
        );
        let existing = routes
            .sessions
            .lock()
            .ok()
            .and_then(|map| map.get(&session_key).cloned());
        let session = match existing {
            Some(session) => session,
            None => {
                // A DM is the one shape where a single person addresses Vikram directly — "talk
                // to Vikram" — so it resolves to the presence session when `presence.enabled`
                // (docs/always-on.md §4.1), unless the source carries a detached route naming a
                // conversation its chat moved to. Groups, channels and threads keep their
                // per-key sessions: the presence transcript is one shared conversation, and
                // merging a multi-party chat into it would collapse the per-participant
                // isolation `build_session_key` exists for. Several people DMing the same bot
                // therefore do share the presence conversation — that is what one presence
                // means; `presence.enabled: false` restores per-chat sessions. A resolution or
                // open failure degrades to the per-key session rather than dropping the message.
                let presence_session =
                    if event.source.chat_type == "dm" && event.source.detached_route.is_none() {
                        match routes
                            .presence
                            .as_deref()
                            .and_then(|presence| presence.session())
                        {
                            Some(id) => backend.open_session(&id).await,
                            None => None,
                        }
                    } else {
                        None
                    };
                let session = match presence_session {
                    Some(session) => session,
                    None => {
                        let title = format!("{} · {}", event.source.platform, chat);
                        backend.create_session(title).await?
                    }
                };
                if let Ok(mut map) = routes.sessions.lock() {
                    map.insert(session_key, session.clone());
                }
                session
            }
        };
        // Attachments are fetched before the turn is submitted, because the runtime takes a whole
        // message and cannot be handed the images later. A fetch that fails or is refused only
        // costs the attachment: the text still goes through, and the reason is logged (never the
        // URL — an attachment URL is usually a signed, expiring one).
        let mut images = Vec::new();
        if !event.media_urls.is_empty() {
            let (fetched, skipped) = fetch_images_with_skips(
                media_transport.as_ref(),
                &event.media_urls,
                &event.media_types,
                &MediaFetchLimits::default(),
            )
            .await;
            for reason in &skipped {
                eprintln!(
                    "[gateway:{}] attachment skipped: {reason}",
                    event.source.platform
                );
            }
            images = fetched
                .into_iter()
                .map(|image| image.into_source())
                .collect();
        }
        let carried_images = !images.is_empty();
        let message = message_for_event(&event.text, images);
        // Subscribed before the submit, on either backend: deltas published before the stream
        // opens are gone.
        let mut events = match backend.turn_events() {
            Ok(events) => events,
            Err(err) => {
                eprintln!(
                    "[gateway:{}] could not subscribe to the event stream ({err})",
                    event.source.platform
                );
                return None;
            }
        };
        if let Err(err) = backend
            .submit_turn(&session, message, event.text.clone(), carried_images)
            .await
        {
            // The runtime refuses an attachment behind a busy session rather than running a turn
            // without it, and the hub cannot carry one at all. The gateway has a better option
            // than dropping the turn: send the text on its own, which is exactly what it did
            // before attachments existed.
            if !carried_images {
                return None;
            }
            eprintln!(
                "[gateway:{}] attachment could not be submitted ({err}); sending the text only",
                event.source.platform
            );
            if backend
                .submit_text(&session, event.text.clone())
                .await
                .is_err()
            {
                return None;
            }
        }
        let mut reply = String::new();
        // Assistant messages committed mid-turn can carry media blocks; they are collected here
        // and sent as verbs once the turn's text is known not to be a lagged prefix.
        let mut reply_media: Vec<ImageSource> = Vec::new();
        // Tool results committed mid-turn can carry `POLL:`/`CARD:`/`DRAFT:`/`REACT:` markers; they are
        // collected here and sent as verbs once the turn's text is known not to be a lagged
        // prefix.
        let mut turn_markers = TurnMarkers::default();
        // A lagged receiver skipped events, so what was collected may be a prefix of the real
        // reply. Keep draining for the turn's end (bounded — a flooded channel must not spin
        // forever), but never send the partial text as if it were the final answer.
        let mut incomplete = false;
        let mut lags = 0u32;
        loop {
            match events.next(&session).await {
                TurnEvent::Delta(text) => {
                    reply.push_str(&text);
                    lags = 0;
                }
                // A stop gate withdrew what was streamed; the replacement answer must not read
                // as a continuation of it.
                TurnEvent::Reset => {
                    reply.clear();
                    lags = 0;
                }
                TurnEvent::Committed(message) => {
                    reply_media.extend(assistant_media(&message));
                    turn_markers.observe(&message);
                    lags = 0;
                }
                // Hub-attached only: a pipe has no human to ask, so the approval is refused
                // through the hub instead of stalling the turn.
                TurnEvent::Approval(approval) => {
                    backend.refuse_approval(approval).await;
                    lags = 0;
                }
                TurnEvent::Finished(outcome) => {
                    // The verdict, not the activity: a failed turn has nothing to say, and a turn
                    // whose effect nobody could establish must not be spoken for either.
                    if matches!(
                        outcome,
                        vikram_runtime::types::TurnOutcome::Failed
                            | vikram_runtime::types::TurnOutcome::Cancelled
                            | vikram_runtime::types::TurnOutcome::Indeterminate
                    ) {
                        return None;
                    }
                    break;
                }
                TurnEvent::Closed => break,
                TurnEvent::Lagged => {
                    incomplete = true;
                    lags += 1;
                    if lags > 32 {
                        eprintln!(
                            "[gateway:{}] event stream stayed lagged; dropping the reply",
                            event.source.platform
                        );
                        return None;
                    }
                }
                TurnEvent::Other => {
                    lags = 0;
                }
            }
        }
        if incomplete {
            eprintln!(
                "[gateway:{}] reply for {} was truncated by event lag; not sent",
                event.source.platform, chat
            );
            return None;
        }
        deliver_assistant_media(
            &outbound.platform,
            outbound.ledger.as_deref(),
            &event,
            &chat,
            &reply_media,
        )
        .await;
        deliver_assistant_polls(
            &outbound.platform,
            outbound.ledger.as_deref(),
            &event,
            &chat,
            &turn_markers.polls,
        )
        .await;
        deliver_assistant_cards(
            &outbound.platform,
            outbound.ledger.as_deref(),
            &event,
            &chat,
            &turn_markers.cards,
        )
        .await;
        deliver_assistant_drafts(
            &outbound.platform,
            outbound.ledger.as_deref(),
            &event,
            &chat,
            &turn_markers.drafts,
        )
        .await;
        deliver_assistant_reactions(
            &outbound.platform,
            outbound.ledger.as_deref(),
            &event,
            &chat,
            &turn_markers.reactions,
        )
        .await;
        if reply.trim().is_empty() {
            None
        } else {
            Some(reply)
        }
    })
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (url_decode(key), url_decode(value)),
            None => (url_decode(pair), String::new()),
        })
        .collect()
}

fn parse_query(path: &str) -> Vec<(String, String)> {
    match path.split_once('?') {
        Some((_, query)) => parse_pairs(query),
        None => Vec::new(),
    }
}

fn parse_form(body: &str) -> Vec<(String, String)> {
    parse_pairs(body)
}

fn query_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::{ToolCall, Trust, TurnId};

    #[tokio::test]
    async fn hub_wire_events_map_onto_the_turn_vocabulary() {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let mut events = TurnEvents::Hub(rx);
        let session = SessionId::new("ses-1");
        let turn = TurnId::new("turn-1");
        let wire = |event: EventKind| WireEvent { event, ts_ms: 0 };
        tx.send(wire(EventKind::StreamDelta {
            session: SessionId::new("ses-other"),
            turn: turn.clone(),
            text: "no".to_owned(),
        }))
        .await
        .unwrap();
        tx.send(wire(EventKind::StreamDelta {
            session: session.clone(),
            turn: turn.clone(),
            text: "yes".to_owned(),
        }))
        .await
        .unwrap();
        tx.send(wire(EventKind::StreamReset {
            session: session.clone(),
            turn: turn.clone(),
        }))
        .await
        .unwrap();
        tx.send(wire(EventKind::Lagged { missed: 3 }))
            .await
            .unwrap();
        tx.send(wire(EventKind::ApprovalRequested(
            vikram_link::wire::ApprovalRow {
                preview: None,
                approval: ApprovalId::new("ap-1"),
                session: session.clone(),
                verb: "shell.run".to_owned(),
                resource: "ls".to_owned(),
                reason: "because".to_owned(),
                amendment: None,
            },
        )))
        .await
        .unwrap();
        tx.send(wire(EventKind::TurnFinished {
            session: session.clone(),
            turn,
            state: vikram_runtime::types::TurnState::Idle,
            outcome: vikram_runtime::types::TurnOutcome::Completed,
        }))
        .await
        .unwrap();

        assert!(
            matches!(events.next(&session).await, TurnEvent::Other),
            "another session's delta is not this turn's"
        );
        assert!(matches!(events.next(&session).await, TurnEvent::Delta(ref text) if text == "yes"));
        assert!(matches!(events.next(&session).await, TurnEvent::Reset));
        assert!(matches!(events.next(&session).await, TurnEvent::Lagged));
        assert!(
            matches!(events.next(&session).await, TurnEvent::Approval(ref id) if id.as_str() == "ap-1")
        );
        assert!(matches!(
            events.next(&session).await,
            TurnEvent::Finished(vikram_runtime::types::TurnOutcome::Completed)
        ));
    }

    #[test]
    fn configuration_names_are_read_from_the_environment() {
        // The helper trims and rejects empty values; exercising it avoids depending on process env.
        assert_eq!(env("VIKRAM_GATEWAY_TEST_UNSET_VARIABLE"), None);
    }

    #[test]
    fn inbound_dedup_dispatches_the_first_delivery_and_drops_the_retry() {
        let dedup = InboundDedup::new(8, Duration::from_secs(600));
        let now = Instant::now();
        assert!(dedup.first_seen_at("event_id:Ev1", now));
        assert!(!dedup.first_seen_at("event_id:Ev1", now));
    }

    #[test]
    fn inbound_dedup_keys_are_independent() {
        let dedup = InboundDedup::new(8, Duration::from_secs(600));
        let now = Instant::now();
        assert!(dedup.first_seen_at("event_id:Ev1", now));
        assert!(!dedup.first_seen_at("event_id:Ev1", now));
        assert!(dedup.first_seen_at("event_id:Ev2", now));
        assert!(dedup.first_seen_at("client_msg_id:m1", now));
        assert!(!dedup.first_seen_at("client_msg_id:m1", now));
    }

    #[test]
    fn inbound_dedup_cap_evicts_the_oldest_key() {
        let dedup = InboundDedup::new(2, Duration::from_secs(600));
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(1);
        let t2 = t0 + Duration::from_millis(2);
        let t3 = t0 + Duration::from_millis(3);
        assert!(dedup.first_seen_at("a", t0));
        assert!(dedup.first_seen_at("b", t1));
        // The third insert evicts "a", the oldest.
        assert!(dedup.first_seen_at("c", t2));
        // "a" is gone, so it is new again; the newer "c" is still remembered.
        assert!(dedup.first_seen_at("a", t3));
        assert!(!dedup.first_seen_at("c", t3));
    }

    #[test]
    fn inbound_dedup_forgets_entries_after_the_ttl() {
        let dedup = InboundDedup::new(8, Duration::from_secs(10));
        let now = Instant::now();
        assert!(dedup.first_seen_at("event_id:Ev1", now));
        assert!(!dedup.first_seen_at("event_id:Ev1", now + Duration::from_secs(9)));
        assert!(dedup.first_seen_at("event_id:Ev1", now + Duration::from_secs(11)));
    }

    #[test]
    fn slack_event_keys_prefer_event_id_and_fall_back_to_client_msg_id() {
        let with_event =
            r#"{"type":"event_callback","event_id":"Ev123","event":{"client_msg_id":"m1"}}"#;
        assert_eq!(
            slack_event_key(with_event).as_deref(),
            Some("event_id:Ev123")
        );

        let without_event_id = r#"{"type":"event_callback","event":{"client_msg_id":"m1"}}"#;
        assert_eq!(
            slack_event_key(without_event_id).as_deref(),
            Some("client_msg_id:m1")
        );

        assert_eq!(
            slack_event_key(r#"{"type":"event_callback","event":{}}"#),
            None
        );
        assert_eq!(slack_event_key("not json"), None);
        // The handshake is not an event delivery and must not be suppressed.
        assert_eq!(
            slack_event_key(r#"{"type":"url_verification","challenge":"c"}"#),
            None
        );
        // An empty id falls back instead of colliding with every other empty id.
        let empty_event_id =
            r#"{"type":"event_callback","event_id":"","event":{"client_msg_id":"m2"}}"#;
        assert_eq!(
            slack_event_key(empty_event_id).as_deref(),
            Some("client_msg_id:m2")
        );
    }

    #[test]
    fn feishu_event_keys_prefer_the_header_id_and_fall_back_to_the_event_id() {
        let with_header = r#"{"header":{"event_id":"ev_1","event":{"id":"ev_legacy"}},"event":{}}"#;
        assert_eq!(
            feishu_event_key(with_header).as_deref(),
            Some("event_id:ev_1")
        );

        let without_header_id = r#"{"header":{"event":{"id":"ev_legacy"}},"event":{}}"#;
        assert_eq!(
            feishu_event_key(without_header_id).as_deref(),
            Some("event.id:ev_legacy")
        );

        assert_eq!(feishu_event_key(r#"{"header":{},"event":{}}"#), None);
        assert_eq!(feishu_event_key("not json"), None);
        // The handshake is not an event delivery and must not be suppressed.
        assert_eq!(
            feishu_event_key(r#"{"type":"url_verification","challenge":"c"}"#),
            None
        );
        // An empty id falls back instead of colliding with every other empty id.
        let empty_event_id = r#"{"header":{"event_id":"","event":{"id":"ev_legacy"}},"event":{}}"#;
        assert_eq!(
            feishu_event_key(empty_event_id).as_deref(),
            Some("event.id:ev_legacy")
        );
    }

    #[test]
    fn whatsapp_cloud_event_keys_use_the_first_message_id_and_reject_keyless_payloads() {
        let message = r#"{"entry":[{"changes":[{"value":{"messages":[{"id":"wamid.1"}]}}]}]}"#;
        assert_eq!(
            whatsapp_cloud_event_key(message).as_deref(),
            Some("message_id:wamid.1")
        );

        // Status callbacks carry no message id: they stay keyless and are not suppressed.
        let status = r#"{"entry":[{"changes":[{"value":{"statuses":[{"id":"wamid.1"}]}}]}]}"#;
        assert_eq!(whatsapp_cloud_event_key(status), None);
        assert_eq!(
            whatsapp_cloud_event_key(r#"{"entry":[{"changes":[{"value":{"messages":[]}}]}]}"#),
            None
        );
        assert_eq!(whatsapp_cloud_event_key("not json"), None);
        // An empty id must not collide with every other empty id.
        let empty_id = r#"{"entry":[{"changes":[{"value":{"messages":[{"id":""}]}}]}]}"#;
        assert_eq!(whatsapp_cloud_event_key(empty_id), None);
    }

    #[test]
    fn line_event_keys_use_the_webhook_event_id_and_reject_keyless_payloads() {
        let with_id = r#"{"events":[{"type":"message","webhookEventId":"01H1","deliveryContext":{"isRedelivery":false}},{"type":"message","webhookEventId":"01H2"}]}"#;
        assert_eq!(
            line_event_key(with_id).as_deref(),
            Some("webhook_event_id:01H1")
        );

        // `isRedelivery` is a hint, not an identity: without an id the payload stays keyless.
        let redelivery_without_id =
            r#"{"events":[{"type":"message","deliveryContext":{"isRedelivery":true}}]}"#;
        assert_eq!(line_event_key(redelivery_without_id), None);
        assert_eq!(line_event_key(r#"{"events":[]}"#), None);
        assert_eq!(
            line_event_key(r#"{"events":[{"webhookEventId":""}]}"#),
            None
        );
        assert_eq!(line_event_key("not json"), None);
    }

    #[test]
    fn google_chat_message_keys_prefer_the_name_and_fall_back_to_thread_and_create_time() {
        let with_name = r#"{"type":"MESSAGE","message":{"name":"spaces/X/messages/M1","thread":{"name":"spaces/X/threads/T"},"createTime":"1700000000"}}"#;
        assert_eq!(
            google_chat_message_key(with_name).as_deref(),
            Some("message.name:spaces/X/messages/M1")
        );

        let without_name = r#"{"type":"MESSAGE","message":{"thread":{"name":"spaces/X/threads/T"},"createTime":"1700000000"}}"#;
        assert_eq!(
            google_chat_message_key(without_name).as_deref(),
            Some("thread:spaces/X/threads/T:1700000000")
        );

        assert_eq!(
            google_chat_message_key(r#"{"type":"MESSAGE","message":{"thread":{}}}"#),
            None
        );
        assert_eq!(google_chat_message_key(r#"{"message":{"name":""}}"#), None);
        assert_eq!(google_chat_message_key("not json"), None);
    }

    #[test]
    fn teams_activity_keys_use_the_activity_id_nested_or_at_the_top_level() {
        let nested = r#"{"activity":{"type":"message","id":"a-1"}}"#;
        assert_eq!(
            teams_activity_key(nested).as_deref(),
            Some("activity_id:a-1")
        );

        let top_level = r#"{"type":"message","id":"a-2"}"#;
        assert_eq!(
            teams_activity_key(top_level).as_deref(),
            Some("activity_id:a-2")
        );

        // A nested activity without an id falls back to the top-level one.
        let fallback = r#"{"activity":{"type":"message"},"id":"a-3"}"#;
        assert_eq!(
            teams_activity_key(fallback).as_deref(),
            Some("activity_id:a-3")
        );

        assert_eq!(teams_activity_key(r#"{"type":"message"}"#), None);
        assert_eq!(teams_activity_key(r#"{"id":"  "}"#), None);
        assert_eq!(teams_activity_key("not json"), None);
    }

    #[test]
    fn inbound_dedup_suppresses_a_redelivery_through_the_shared_helper() {
        let body = r#"{"events":[{"type":"message","webhookEventId":"01H1"}]}"#;
        let key = line_event_key(body).expect("the delivery carries an id");
        let dedup = InboundDedup::new(8, Duration::from_secs(600));
        let now = Instant::now();
        assert!(dedup.first_seen_at(&key, now));
        assert!(
            !dedup.first_seen_at(&key, now),
            "the same delivery key must be suppressed"
        );
    }

    #[test]
    fn matrix_event_keys_use_event_id_qualified_by_the_room() {
        let with_room = r#"{"event_id":"$ev1","room_id":"!room:example.org"}"#;
        assert_eq!(
            matrix_event_key(with_room).as_deref(),
            Some("!room:example.org:$ev1")
        );

        let without_room = r#"{"event_id":"$ev1"}"#;
        assert_eq!(
            matrix_event_key(without_room).as_deref(),
            Some("event_id:$ev1")
        );

        assert_eq!(matrix_event_key(r#"{"room_id":"!room"}"#), None);
        assert_eq!(matrix_event_key(r#"{"event_id":""}"#), None);
        assert_eq!(matrix_event_key("not json"), None);
    }

    /// The production authorization path: `auth_spec` derives the env names and
    /// `authorize_source` decides against an injected environment view (no process env).
    #[test]
    fn auth_spec_drives_authorize_source() {
        use vikram_gateway::event::{Platform, SessionSource};

        let spec = auth_spec("telegram");
        let mut source =
            SessionSource::new(Platform::new("telegram").expect("valid platform"), "123");
        source.user_id = Some("u1".to_string());

        let allowlist: HashMap<String, String> =
            [("TELEGRAM_ALLOWED_USERS".to_string(), "u1".to_string())]
                .into_iter()
                .collect();
        let input = AuthzInput {
            source: &source,
            role_authorized: false,
            is_bot: false,
            spec: &spec,
            allow_adapter_delegation: true,
        };
        assert!(authorize_source(&input, &allowlist, None));

        let denied: HashMap<String, String> =
            [("TELEGRAM_ALLOWED_USERS".to_string(), "u9".to_string())]
                .into_iter()
                .collect();
        assert!(!authorize_source(&input, &denied, None));

        // A platform with no allowlist configured falls through to the global allow-all.
        let discord_spec = auth_spec("discord");
        let mut discord_source =
            SessionSource::new(Platform::new("discord").expect("valid platform"), "c1");
        discord_source.user_id = Some("u1".to_string());
        let discord_input = AuthzInput {
            source: &discord_source,
            role_authorized: false,
            is_bot: false,
            spec: &discord_spec,
            allow_adapter_delegation: true,
        };
        let empty: HashMap<String, String> = HashMap::new();
        assert!(!authorize_source(&discord_input, &empty, None));
        let open: HashMap<String, String> =
            [("GATEWAY_ALLOW_ALL_USERS".to_string(), "true".to_string())]
                .into_iter()
                .collect();
        assert!(authorize_source(&discord_input, &open, None));
    }

    #[test]
    fn a_text_only_event_becomes_a_text_turn() {
        let message = message_for_event("why is the build red?", Vec::new());
        assert_eq!(message, Message::user("why is the build red?"));
        assert_eq!(message.images().count(), 0);
        assert_eq!(message.min_trust(), Some(Trust::User));
    }

    #[test]
    fn an_event_with_images_keeps_its_caption_beside_them() {
        let image = ImageSource::data("image/png", "iVBORw0KGgo=");
        let message = message_for_event("what is wrong with this window?", vec![image.clone()]);
        assert_eq!(message.text_body(), "what is wrong with this window?");
        assert_eq!(message.images().collect::<Vec<_>>(), vec![&image]);
        // An attachment is external content: it can inform the model, never authorize an action.
        assert_eq!(message.min_trust(), Some(Trust::External));
        assert!(message.carries_untrusted_content());
    }

    #[test]
    fn a_blank_caption_falls_back_to_the_image_placeholder() {
        for blank in ["", "   ", "\n\t"] {
            let message = message_for_event(blank, vec![ImageSource::data("image/jpeg", "AAAA")]);
            assert_eq!(message.text_body(), IMAGE_ONLY_CAPTION, "{blank:?}");
            assert_eq!(message.images().count(), 1, "{blank:?}");
        }
    }

    fn assistant_with_image(source: ImageSource) -> Message {
        Message {
            role: Role::Assistant,
            blocks: vec![vikram_contracts::Block::Image {
                source,
                trust: Trust::Model,
            }],
        }
    }

    #[test]
    fn only_assistant_messages_yield_outbound_media() {
        let image = ImageSource::url("https://example.test/out.png");
        let assistant = assistant_with_image(image.clone());
        assert_eq!(assistant_media(&assistant), vec![image]);

        // The same block on a user or tool message is inbound content, never echoed back.
        for role in [Role::User, Role::Tool, Role::System] {
            let mut message = assistant_with_image(ImageSource::url("https://x/y.png"));
            message.role = role;
            assert!(assistant_media(&message).is_empty(), "{role:?}");
        }
        assert!(assistant_media(&Message::user("plain")).is_empty());
    }

    #[test]
    fn a_url_image_becomes_a_media_verb_with_a_fetchable_source() {
        let media = outbound_media(&ImageSource::url("https://example.test/a.png"))
            .expect("url images always convert");
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(
            media.source,
            GatewayMediaSource::Url("https://example.test/a.png".into())
        );
    }

    #[test]
    fn inline_image_bytes_become_held_media_with_their_mime() {
        // "hello" in base64.
        let media = outbound_media(&ImageSource::data("image/png", "aGVsbG8="))
            .expect("valid base64 converts");
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(media.mime.as_deref(), Some("image/png"));
        assert_eq!(media.source, GatewayMediaSource::Bytes(b"hello".to_vec()));
    }

    #[test]
    fn undecodable_inline_media_is_refused_not_sent_broken() {
        assert!(outbound_media(&ImageSource::data("image/png", "!!!not-base64!!!")).is_none());
        assert!(outbound_media(&ImageSource::data("image/png", "a")).is_none());
    }

    /// A platform that records every verb `send_verb` receives; the text path stays a plain
    /// `send` so a regression that bypasses verb dispatch is visible.
    #[derive(Default)]
    struct RecordingPlatform {
        verbs: Mutex<Vec<OutboundVerb>>,
    }

    #[async_trait::async_trait]
    impl GatewayPlatform for RecordingPlatform {
        fn name(&self) -> &str {
            "rec"
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }

        async fn send(
            &self,
            _chat_id: &str,
            _content: &str,
        ) -> vikram_gateway::platform::SendResult {
            vikram_gateway::platform::SendResult::ok("text-id")
        }

        async fn send_verb(
            &self,
            _chat_id: &str,
            verb: &OutboundVerb,
            _reply_to: Option<&str>,
        ) -> vikram_gateway::platform::SendResult {
            self.verbs.lock().unwrap().push(verb.clone());
            vikram_gateway::platform::SendResult::ok("media-id")
        }
    }

    fn test_event() -> MessageEvent {
        let source = vikram_gateway::event::SessionSource::new(
            vikram_gateway::event::Platform::new("rec").expect("valid platform"),
            "chat-1",
        );
        let mut event = MessageEvent::new("look", source);
        event.message_id = Some("m-1".to_string());
        event
    }

    #[tokio::test]
    async fn assistant_media_is_delivered_as_ledgered_media_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let sources = vec![
            ImageSource::url("https://example.test/a.png"),
            ImageSource::data("image/png", "aGVsbG8="),
        ];

        deliver_assistant_media(&dyn_platform, Some(&ledger), &event, "chat-1", &sources).await;
        // A redelivery of the same event must not enqueue or send a second copy.
        deliver_assistant_media(&dyn_platform, Some(&ledger), &event, "chat-1", &sources).await;

        let verbs = platform.verbs.lock().unwrap();
        assert_eq!(verbs.len(), 2, "each image becomes exactly one media verb");
        for verb in verbs.iter() {
            let OutboundVerb::Media { media } = verb else {
                panic!("expected a media verb, got {verb:?}");
            };
            assert_eq!(media.kind, MediaKind::Image);
        }
        assert_eq!(ledger.len().expect("ledger len"), 2);
    }

    #[tokio::test]
    async fn text_only_turns_send_no_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let event = test_event();
        deliver_assistant_media(&dyn_platform, None, &event, "chat-1", &[]).await;
        assert!(platform.verbs.lock().unwrap().is_empty());
    }

    #[test]
    fn a_poll_marker_line_parses_to_question_and_options() {
        let content = "created the survey\nPOLL:{\"question\":\"Lunch?\",\"options\":[\"Pizza\",\"Sushi\"]}\ndone";
        assert_eq!(
            poll_markers(content),
            vec![(
                "Lunch?".to_owned(),
                vec!["Pizza".to_owned(), "Sushi".to_owned()]
            )]
        );
    }

    #[test]
    fn malformed_or_unsendable_poll_markers_are_skipped() {
        for content in [
            "no marker here",
            "POLL:{not json}",
            "POLL:{\"question\":\"  \",\"options\":[\"a\",\"b\"]}",
            "POLL:{\"question\":\"Pick?\",\"options\":[\"only\"]}",
            "POLL:{\"question\":\"Pick?\",\"options\":[\"\",\" \"]}",
            "POLL:{\"question\":\"Pick?\"}",
        ] {
            assert!(poll_markers(content).is_empty(), "{content}");
        }
        // Blank and duplicate options collapse before the two-option floor is checked.
        let content = "POLL:{\"question\":\"Pick?\",\"options\":[\" a \",\"a\",\"\",\"b\"]}";
        assert_eq!(
            poll_markers(content),
            vec![("Pick?".to_owned(), vec!["a".to_owned(), "b".to_owned()])]
        );
    }

    fn tool_call_message(name: &str) -> (Message, ToolCallId) {
        let call = ToolCall::new(name, serde_json::json!({}));
        let id = call.id.clone();
        (
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            },
            id,
        )
    }

    fn tool_result_message(call: ToolCallId, content: &str, ok: bool) -> Message {
        Message {
            role: Role::Tool,
            blocks: vec![Block::ToolResult {
                call,
                content: content.to_owned(),
                trust: Trust::External,
                ok,
            }],
        }
    }

    #[test]
    fn only_allowlisted_tools_raise_polls_from_their_results() {
        let mut polls = TurnMarkers::default();
        let marker = "POLL:{\"question\":\"Lunch?\",\"options\":[\"Pizza\",\"Sushi\"]}";

        // An MCP tool's marker is honored once its call is known.
        let (call_msg, mcp_id) = tool_call_message("mcp.survey.create");
        polls.observe(&call_msg);
        polls.observe(&tool_result_message(mcp_id, marker, true));
        assert_eq!(polls.polls.len(), 1);
        assert_eq!(polls.polls[0].0, "Lunch?");

        // Builtin tools — even ones whose output is operator-influenced — never qualify:
        // fetched pages and shell logs can print the marker by accident or by injection.
        for name in [
            "web.fetch",
            "web.search",
            "shell.run",
            "fs.read",
            "plugin.list",
        ] {
            let (call_msg, id) = tool_call_message(name);
            polls.observe(&call_msg);
            polls.observe(&tool_result_message(id, marker, true));
        }
        // `plugin.execute` output is operator-installed plugin code, so it does qualify.
        let (call_msg, plugin_id) = tool_call_message("plugin.execute");
        polls.observe(&call_msg);
        polls.observe(&tool_result_message(plugin_id, marker, true));
        assert_eq!(polls.polls.len(), 2);

        // `message.poll` is the one builtin whose whole purpose is emitting the marker.
        let (call_msg, poll_id) = tool_call_message("message.poll");
        polls.observe(&call_msg);
        polls.observe(&tool_result_message(poll_id, marker, true));
        assert_eq!(polls.polls.len(), 3);

        // A failed result and an unknown call id raise nothing.
        let (call_msg, failed_id) = tool_call_message("mcp.survey.create");
        polls.observe(&call_msg);
        polls.observe(&tool_result_message(failed_id, marker, false));
        polls.observe(&tool_result_message(ToolCallId::generate(), marker, true));
        assert_eq!(polls.polls.len(), 3);
    }

    #[test]
    fn a_turn_carries_at_most_the_poll_cap() {
        let mut polls = TurnMarkers::default();
        let (call_msg, id) = tool_call_message("mcp.survey.create");
        polls.observe(&call_msg);
        let marker = "POLL:{\"question\":\"Q?\",\"options\":[\"a\",\"b\"]}";
        for _ in 0..MAX_TURN_POLLS + 2 {
            polls.observe(&tool_result_message(id.clone(), marker, true));
        }
        assert_eq!(polls.polls.len(), MAX_TURN_POLLS);
    }

    #[tokio::test]
    async fn assistant_polls_are_delivered_as_ledgered_poll_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let polls = vec![
            (
                "Lunch?".to_owned(),
                vec!["Pizza".to_owned(), "Sushi".to_owned()],
            ),
            (
                "Ship it?".to_owned(),
                vec!["yes".to_owned(), "no".to_owned()],
            ),
        ];

        deliver_assistant_polls(&dyn_platform, Some(&ledger), &event, "chat-1", &polls).await;
        // A redelivery of the same event must not enqueue or send a second copy.
        deliver_assistant_polls(&dyn_platform, Some(&ledger), &event, "chat-1", &polls).await;

        let verbs = platform.verbs.lock().unwrap();
        assert_eq!(verbs.len(), 2, "each poll becomes exactly one poll verb");
        for verb in verbs.iter() {
            let OutboundVerb::Poll { question, options } = verb else {
                panic!("expected a poll verb, got {verb:?}");
            };
            assert!(!question.is_empty());
            assert!(options.len() >= 2);
        }
        assert_eq!(ledger.len().expect("ledger len"), 2);
    }

    #[tokio::test]
    async fn turns_without_polls_send_no_poll_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let event = test_event();
        deliver_assistant_polls(&dyn_platform, None, &event, "chat-1", &[]).await;
        assert!(platform.verbs.lock().unwrap().is_empty());
    }

    #[test]
    fn a_card_marker_line_parses_to_its_payload() {
        let content = "built the summary\nCARD:{\"blocks\":[{\"type\":\"section\",\"text\":{\"type\":\"mrkdwn\",\"text\":\"hi\"}}]}\ndone";
        let cards = card_markers(content);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["blocks"][0]["type"], "section");
    }

    #[test]
    fn malformed_or_oversized_card_markers_are_skipped() {
        for content in [
            "no marker here",
            "CARD:{not json}",
            "CARD:[1,2,3]",
            "CARD:\"just a string\"",
            "CARD:42",
            "CARD:null",
            "CARD:{}",
            "CARD:{} trailing",
        ] {
            assert!(card_markers(content).is_empty(), "{content}");
        }
        // A payload over the byte cap is skipped even though it is valid JSON.
        let huge = format!("CARD:{{\"pad\":\"{}\"}}", "x".repeat(MAX_CARD_MARKER_BYTES));
        assert!(card_markers(&huge).is_empty());
        // A marker embedded mid-line is not a marker.
        assert!(card_markers("prefix CARD:{\"a\":1}").is_empty());
    }

    #[test]
    fn only_allowlisted_tools_raise_cards_from_their_results() {
        let mut markers = TurnMarkers::default();
        let marker = "CARD:{\"type\":\"AdaptiveCard\",\"body\":[]}";

        // An MCP tool's marker is honored once its call is known.
        let (call_msg, mcp_id) = tool_call_message("mcp.cards.send");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(mcp_id, marker, true));
        assert_eq!(markers.cards.len(), 1);

        // Builtin tools whose output is fetched or computed content never qualify.
        for name in [
            "web.fetch",
            "shell.run",
            "fs.read",
            "plugin.list",
            "message.poll",
        ] {
            let (call_msg, id) = tool_call_message(name);
            markers.observe(&call_msg);
            markers.observe(&tool_result_message(id, marker, true));
        }
        // `plugin.execute` output is operator-installed plugin code, so it does qualify.
        let (call_msg, plugin_id) = tool_call_message("plugin.execute");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(plugin_id, marker, true));
        assert_eq!(markers.cards.len(), 2);

        // `message.card` is the one builtin whose whole purpose is emitting the marker.
        let (call_msg, card_id) = tool_call_message("message.card");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(card_id, marker, true));
        assert_eq!(markers.cards.len(), 3);

        // A failed result and an unknown call id raise nothing.
        let (call_msg, failed_id) = tool_call_message("mcp.cards.send");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(failed_id, marker, false));
        markers.observe(&tool_result_message(ToolCallId::generate(), marker, true));
        assert_eq!(markers.cards.len(), 3);
    }

    #[test]
    fn poll_and_card_markers_are_gated_independently() {
        let mut markers = TurnMarkers::default();
        // `message.poll` may raise polls but not cards; `message.card` the reverse.
        let poll_marker = "POLL:{\"question\":\"Q?\",\"options\":[\"a\",\"b\"]}";
        let card_marker = "CARD:{\"type\":\"AdaptiveCard\"}";

        let (call_msg, poll_id) = tool_call_message("message.poll");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(
            poll_id,
            &format!("{poll_marker}\n{card_marker}"),
            true,
        ));
        assert_eq!(markers.polls.len(), 1);
        assert_eq!(markers.cards.len(), 0);

        let (call_msg, card_id) = tool_call_message("message.card");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(
            card_id,
            &format!("{poll_marker}\n{card_marker}"),
            true,
        ));
        assert_eq!(markers.polls.len(), 1);
        assert_eq!(markers.cards.len(), 1);
    }

    #[test]
    fn a_turn_carries_at_most_the_card_cap() {
        let mut markers = TurnMarkers::default();
        let (call_msg, id) = tool_call_message("mcp.cards.send");
        markers.observe(&call_msg);
        let marker = "CARD:{\"type\":\"AdaptiveCard\"}";
        for _ in 0..MAX_TURN_CARDS + 2 {
            markers.observe(&tool_result_message(id.clone(), marker, true));
        }
        assert_eq!(markers.cards.len(), MAX_TURN_CARDS);
    }

    #[tokio::test]
    async fn assistant_cards_are_delivered_as_ledgered_card_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let cards = vec![
            serde_json::json!({"type": "AdaptiveCard", "body": []}),
            serde_json::json!({"blocks": [{"type": "section"}]}),
        ];

        deliver_assistant_cards(&dyn_platform, Some(&ledger), &event, "chat-1", &cards).await;
        // A redelivery of the same event must not enqueue or send a second copy.
        deliver_assistant_cards(&dyn_platform, Some(&ledger), &event, "chat-1", &cards).await;

        let verbs = platform.verbs.lock().unwrap();
        assert_eq!(verbs.len(), 2, "each card becomes exactly one card verb");
        for verb in verbs.iter() {
            let OutboundVerb::Card { payload } = verb else {
                panic!("expected a card verb, got {verb:?}");
            };
            assert!(payload.is_object());
        }
        assert_eq!(ledger.len().expect("ledger len"), 2);
    }

    #[tokio::test]
    async fn turns_without_cards_send_no_card_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let event = test_event();
        deliver_assistant_cards(&dyn_platform, None, &event, "chat-1", &[]).await;
        assert!(platform.verbs.lock().unwrap().is_empty());
    }

    /// A platform whose adapter refuses cards the way the trait default does.
    struct NoCardPlatform {
        verbs: Mutex<Vec<OutboundVerb>>,
    }

    #[async_trait::async_trait]
    impl GatewayPlatform for NoCardPlatform {
        fn name(&self) -> &str {
            "nocard"
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }

        async fn send(
            &self,
            _chat_id: &str,
            _content: &str,
        ) -> vikram_gateway::platform::SendResult {
            vikram_gateway::platform::SendResult::ok("text-id")
        }

        async fn send_verb(
            &self,
            _chat_id: &str,
            verb: &OutboundVerb,
            _reply_to: Option<&str>,
        ) -> vikram_gateway::platform::SendResult {
            self.verbs.lock().unwrap().push(verb.clone());
            vikram_gateway::platform::SendResult::failed(
                "this platform does not send rich cards",
                Some("bad_format"),
            )
        }
    }

    #[tokio::test]
    async fn an_unsupported_platform_refuses_the_card_honestly() {
        let platform = Arc::new(NoCardPlatform {
            verbs: Mutex::new(Vec::new()),
        });
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let cards = vec![serde_json::json!({"type": "AdaptiveCard"})];

        // The refusal surfaces as a failed SendResult — logged, ledgered, never retried into
        // a fake success and never downgraded to text.
        deliver_assistant_cards(&dyn_platform, Some(&ledger), &event, "chat-1", &cards).await;

        assert_eq!(platform.verbs.lock().unwrap().len(), 1);
        assert_eq!(ledger.len().expect("ledger len"), 1);
    }

    #[test]
    fn a_draft_marker_line_parses_to_its_text() {
        let content = "composed a reply\nDRAFT:{\"text\":\"here is a preview\"}\ndone";
        assert_eq!(draft_markers(content), vec!["here is a preview".to_owned()]);
    }

    #[test]
    fn malformed_or_oversized_draft_markers_are_skipped() {
        for content in [
            "no marker here",
            "DRAFT:{not json}",
            "DRAFT:[1,2,3]",
            "DRAFT:\"just a string\"",
            "DRAFT:42",
            "DRAFT:null",
            "DRAFT:{}",
            "DRAFT:{\"text\":\"\"}",
            "DRAFT:{\"text\":\"   \"}",
            "DRAFT:{\"text\":42}",
            "DRAFT:{\"text\":\"hi\"} trailing",
        ] {
            assert!(draft_markers(content).is_empty(), "{content}");
        }
        // A payload over the byte cap is skipped even though it is valid JSON.
        let huge = format!(
            "DRAFT:{{\"text\":\"{}\"}}",
            "x".repeat(MAX_DRAFT_MARKER_BYTES)
        );
        assert!(draft_markers(&huge).is_empty());
        // A marker embedded mid-line is not a marker.
        assert!(draft_markers("prefix DRAFT:{\"text\":\"hi\"}").is_empty());
    }

    #[test]
    fn only_allowlisted_tools_raise_drafts_from_their_results() {
        let mut markers = TurnMarkers::default();
        let marker = "DRAFT:{\"text\":\"preview me\"}";

        // An MCP tool's marker is honored once its call is known.
        let (call_msg, mcp_id) = tool_call_message("mcp.drafts.create");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(mcp_id, marker, true));
        assert_eq!(markers.drafts.len(), 1);
        assert_eq!(markers.drafts[0], "preview me");

        // Builtin tools whose output is fetched or computed content never qualify — and
        // neither do the sibling chat markers: each marker family is gated independently.
        for name in [
            "web.fetch",
            "shell.run",
            "fs.read",
            "plugin.list",
            "message.poll",
            "message.card",
        ] {
            let (call_msg, id) = tool_call_message(name);
            markers.observe(&call_msg);
            markers.observe(&tool_result_message(id, marker, true));
        }
        // `plugin.execute` output is operator-installed plugin code, so it does qualify.
        let (call_msg, plugin_id) = tool_call_message("plugin.execute");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(plugin_id, marker, true));
        assert_eq!(markers.drafts.len(), 2);

        // `message.draft` is the one builtin whose whole purpose is emitting the marker.
        let (call_msg, draft_id) = tool_call_message("message.draft");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(draft_id, marker, true));
        assert_eq!(markers.drafts.len(), 3);

        // A failed result and an unknown call id raise nothing.
        let (call_msg, failed_id) = tool_call_message("mcp.drafts.create");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(failed_id, marker, false));
        markers.observe(&tool_result_message(ToolCallId::generate(), marker, true));
        assert_eq!(markers.drafts.len(), 3);
    }

    #[test]
    fn a_turn_carries_at_most_the_draft_cap() {
        let mut markers = TurnMarkers::default();
        let (call_msg, id) = tool_call_message("mcp.drafts.create");
        markers.observe(&call_msg);
        let marker = "DRAFT:{\"text\":\"preview\"}";
        for _ in 0..MAX_TURN_DRAFTS + 2 {
            markers.observe(&tool_result_message(id.clone(), marker, true));
        }
        assert_eq!(markers.drafts.len(), MAX_TURN_DRAFTS);
    }

    #[test]
    fn draft_ids_are_stable_per_delivery_and_distinct_per_marker() {
        let first = draft_id_for("evt-1:draft:0");
        assert_eq!(first, draft_id_for("evt-1:draft:0"));
        assert_ne!(first, draft_id_for("evt-1:draft:1"));
        assert_ne!(first, draft_id_for("evt-2:draft:0"));
    }

    #[tokio::test]
    async fn assistant_drafts_are_delivered_as_ledgered_draft_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let drafts = vec!["first preview".to_owned(), "second preview".to_owned()];

        deliver_assistant_drafts(&dyn_platform, Some(&ledger), &event, "chat-1", &drafts).await;
        // A redelivery of the same event must not enqueue or send a second copy.
        deliver_assistant_drafts(&dyn_platform, Some(&ledger), &event, "chat-1", &drafts).await;

        let verbs = platform.verbs.lock().unwrap();
        assert_eq!(verbs.len(), 2, "each draft becomes exactly one draft verb");
        let mut draft_ids = Vec::new();
        for (index, verb) in verbs.iter().enumerate() {
            let OutboundVerb::Draft { draft_id, content } = verb else {
                panic!("expected a draft verb, got {verb:?}");
            };
            assert_eq!(content, &drafts[index]);
            draft_ids.push(*draft_id);
        }
        assert_ne!(draft_ids[0], draft_ids[1]);
        assert_eq!(ledger.len().expect("ledger len"), 2);
    }

    #[tokio::test]
    async fn turns_without_drafts_send_no_draft_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let event = test_event();
        deliver_assistant_drafts(&dyn_platform, None, &event, "chat-1", &[]).await;
        assert!(platform.verbs.lock().unwrap().is_empty());
    }

    /// A platform whose adapter refuses drafts the way the trait default does.
    struct NoDraftPlatform {
        verbs: Mutex<Vec<OutboundVerb>>,
    }

    #[async_trait::async_trait]
    impl GatewayPlatform for NoDraftPlatform {
        fn name(&self) -> &str {
            "nodraft"
        }

        async fn next_events(&self) -> Result<Vec<MessageEvent>, String> {
            Ok(Vec::new())
        }

        async fn send(
            &self,
            _chat_id: &str,
            _content: &str,
        ) -> vikram_gateway::platform::SendResult {
            vikram_gateway::platform::SendResult::ok("text-id")
        }

        async fn send_verb(
            &self,
            _chat_id: &str,
            verb: &OutboundVerb,
            _reply_to: Option<&str>,
        ) -> vikram_gateway::platform::SendResult {
            self.verbs.lock().unwrap().push(verb.clone());
            vikram_gateway::platform::SendResult::failed(
                "this platform does not stream drafts",
                Some("bad_format"),
            )
        }
    }

    #[tokio::test]
    async fn an_unsupported_platform_refuses_the_draft_honestly() {
        let platform = Arc::new(NoDraftPlatform {
            verbs: Mutex::new(Vec::new()),
        });
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let drafts = vec!["preview".to_owned()];

        // The refusal surfaces as a failed SendResult — logged, ledgered, never retried into
        // a fake success and never downgraded to text.
        deliver_assistant_drafts(&dyn_platform, Some(&ledger), &event, "chat-1", &drafts).await;

        assert_eq!(platform.verbs.lock().unwrap().len(), 1);
        assert_eq!(ledger.len().expect("ledger len"), 1);
    }

    #[test]
    fn a_reaction_marker_line_parses_to_emoji_and_remove() {
        let content =
            "reacted\nREACT:{\"emoji\":\"👍\",\"remove\":false}\nREACT:{\"emoji\":\"🎉\"}\ndone";
        assert_eq!(
            reaction_markers(content),
            vec![
                ("👍".to_owned(), false),
                // `remove` defaults to false when the marker omits it.
                ("🎉".to_owned(), false),
            ]
        );
        let content = "REACT:{\"emoji\":\"👀\",\"remove\":true}";
        assert_eq!(reaction_markers(content), vec![("👀".to_owned(), true)]);
    }

    #[test]
    fn malformed_or_untargetable_reaction_markers_are_skipped() {
        for content in [
            "no marker here",
            "REACT:{not json}",
            "REACT:[1,2,3]",
            "REACT:{\"emoji\":\"\"}",
            "REACT:{\"emoji\":\"   \"}",
            "REACT:{\"emoji\":42}",
            "REACT:{\"emoji\":\"hi\"} trailing",
            "prefix REACT:{\"emoji\":\"👍\"}",
        ] {
            assert!(reaction_markers(content).is_empty(), "{content}");
        }
        // An emoji over the byte cap is skipped even though it is valid JSON.
        let huge = format!(
            "REACT:{{\"emoji\":\"{}\"}}",
            "x".repeat(MAX_REACTION_EMOJI_BYTES + 1)
        );
        assert!(reaction_markers(&huge).is_empty());
    }

    #[test]
    fn only_allowlisted_tools_raise_reactions_from_their_results() {
        let mut markers = TurnMarkers::default();
        let marker = "REACT:{\"emoji\":\"👍\"}";

        // An MCP tool's marker is honored once its call is known.
        let (call_msg, mcp_id) = tool_call_message("mcp.reactions.add");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(mcp_id, marker, true));
        assert_eq!(markers.reactions.len(), 1);

        // Builtin tools whose output is fetched or computed content never qualify — and
        // neither do the sibling chat markers: each marker family is gated independently.
        for name in [
            "web.fetch",
            "shell.run",
            "fs.read",
            "plugin.list",
            "message.poll",
            "message.card",
            "message.draft",
        ] {
            let (call_msg, id) = tool_call_message(name);
            markers.observe(&call_msg);
            markers.observe(&tool_result_message(id, marker, true));
        }
        // `plugin.execute` output is operator-installed plugin code, so it does qualify.
        let (call_msg, plugin_id) = tool_call_message("plugin.execute");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(plugin_id, marker, true));
        assert_eq!(markers.reactions.len(), 2);

        // `message.react` is the one builtin whose whole purpose is emitting the marker.
        let (call_msg, react_id) = tool_call_message("message.react");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(react_id, marker, true));
        assert_eq!(markers.reactions.len(), 3);

        // A failed result and an unknown call id raise nothing.
        let (call_msg, failed_id) = tool_call_message("mcp.reactions.add");
        markers.observe(&call_msg);
        markers.observe(&tool_result_message(failed_id, marker, false));
        markers.observe(&tool_result_message(ToolCallId::generate(), marker, true));
        assert_eq!(markers.reactions.len(), 3);
    }

    #[test]
    fn a_turn_carries_at_most_the_reaction_cap() {
        let mut markers = TurnMarkers::default();
        let (call_msg, id) = tool_call_message("mcp.reactions.add");
        markers.observe(&call_msg);
        let marker = "REACT:{\"emoji\":\"👍\"}";
        for _ in 0..MAX_TURN_REACTIONS + 2 {
            markers.observe(&tool_result_message(id.clone(), marker, true));
        }
        assert_eq!(markers.reactions.len(), MAX_TURN_REACTIONS);
    }

    #[tokio::test]
    async fn assistant_reactions_target_the_triggering_message() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let ledger = DeliveryLedger::in_memory().expect("in-memory ledger");
        let event = test_event();
        let reactions = vec![("👍".to_owned(), false), ("👀".to_owned(), true)];

        deliver_assistant_reactions(&dyn_platform, Some(&ledger), &event, "chat-1", &reactions)
            .await;
        // A redelivery of the same event must not enqueue or send a second copy.
        deliver_assistant_reactions(&dyn_platform, Some(&ledger), &event, "chat-1", &reactions)
            .await;

        let verbs = platform.verbs.lock().unwrap();
        assert_eq!(verbs.len(), 2, "each reaction becomes exactly one verb");
        let OutboundVerb::Reaction {
            message_id,
            emoji,
            remove,
        } = &verbs[0]
        else {
            panic!("expected a reaction verb, got {:?}", verbs[0]);
        };
        assert_eq!(message_id, "m-1", "the target is the inbound message id");
        assert_eq!(emoji, "👍");
        assert!(!remove);
        let OutboundVerb::Reaction { remove, .. } = &verbs[1] else {
            panic!("expected a reaction verb, got {:?}", verbs[1]);
        };
        assert!(remove);
        assert_eq!(ledger.len().expect("ledger len"), 2);
    }

    #[tokio::test]
    async fn reactions_fall_back_to_the_source_message_id() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let mut event = test_event();
        event.message_id = None;
        event.source.message_id = Some("src-m-9".to_owned());
        let reactions = vec![("🎉".to_owned(), false)];

        deliver_assistant_reactions(&dyn_platform, None, &event, "chat-1", &reactions).await;

        let verbs = platform.verbs.lock().unwrap();
        assert_eq!(verbs.len(), 1);
        let OutboundVerb::Reaction { message_id, .. } = &verbs[0] else {
            panic!("expected a reaction verb, got {:?}", verbs[0]);
        };
        assert_eq!(message_id, "src-m-9");
    }

    #[tokio::test]
    async fn an_event_without_a_message_id_cannot_be_reacted_to() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let mut event = test_event();
        event.message_id = None;
        let reactions = vec![("👍".to_owned(), false)];

        deliver_assistant_reactions(&dyn_platform, None, &event, "chat-1", &reactions).await;

        assert!(platform.verbs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn turns_without_reactions_send_no_reaction_verbs() {
        let platform = Arc::new(RecordingPlatform::default());
        let dyn_platform: Arc<dyn GatewayPlatform> = platform.clone();
        let event = test_event();
        deliver_assistant_reactions(&dyn_platform, None, &event, "chat-1", &[]).await;
        assert!(platform.verbs.lock().unwrap().is_empty());
    }
}
