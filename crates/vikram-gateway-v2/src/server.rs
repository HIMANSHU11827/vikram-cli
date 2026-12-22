//! Async Hyper 1.12 HTTP/SSE, A2A JSON-RPC 2.0, and MCP Streamable HTTP server.

use crate::adapters::{
    InboundWebhookOutcome, WebhookSecrets, constant_time_eq, verify_discord_webhook,
    verify_generic_webhook, verify_slack_webhook, verify_telegram_webhook,
};
use crate::channels::{ChannelRouter, InboundMessage, NodeRegistry};
use crate::web_api;
use crate::web_ui;
use crate::{GatewayError, Result};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body::{Body, Frame};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, Semaphore, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;
use vikram_hive::AgentInbox;
use vikram_kernel::{
    BlackboardTuple, CapabilityLease, DeliveryMode, Event, EventBus, EventMsg, KernelError,
    KernelStore, Op, SharedBeliefStore, Submission, TurnOutcome, classify_session_entity, now_ms,
};
use vikram_loop::{
    FileStampTracker, PathLockTable, ToolContext, ToolEffectClass, ToolError, ToolRegistry,
};
use vikram_tools::{ComputerControlMode, ComputerController, GuideOverlayShape};

const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 256;

/// Authentication settings for `GatewayServer`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GatewayAuth {
    pub bearer_token: Option<String>,
    /// Disabled by default. Only for explicit local dev; never for remote/public binds.
    pub allow_unauthenticated_loopback: bool,
}

/// Server configuration for authentication, request limits, and connection capping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    pub auth: GatewayAuth,
    pub max_body_bytes: usize,
    pub max_concurrent_connections: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            auth: GatewayAuth::default(),
            max_body_bytes: MAX_REQUEST_BODY_BYTES,
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
        }
    }
}

type GatewayBody = UnsyncBoxBody<Bytes, GatewayError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum A2aTaskState {
    Submitted,
    Working,
    Completed,
    Canceled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A2aTaskStatus {
    pub task_id: String,
    pub session_id: String,
    pub state: A2aTaskState,
    pub message: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PooledMcpServer {
    pub name: String,
    pub transport: String,
    pub healthy: bool,
    pub tool_count: usize,
    pub last_ping_ms: Option<u64>,
}

pub type McpPool = Arc<RwLock<Vec<PooledMcpServer>>>;

/// Shared state passed to `GatewayServer::bind`.
#[derive(Clone)]
pub struct GatewayState {
    pub bus: EventBus,
    pub belief: SharedBeliefStore,
    pub store: KernelStore,
    pub registry: Arc<ToolRegistry>,
    pub submit_tx: mpsc::Sender<Submission>,
    pub root_lease: CapabilityLease,
    pub workspace_root: PathBuf,
    pub a2a_tasks: Arc<Mutex<HashMap<String, A2aTaskStatus>>>,
    pub config: GatewayConfig,
    pub channel_router: Arc<ChannelRouter>,
    pub node_registry: Arc<NodeRegistry>,
    pub mcp_lease: Option<CapabilityLease>,
    pub mcp_pool: McpPool,
    pub webhook_secrets: WebhookSecrets,
    pub guide_computer: Option<Arc<ComputerController>>,
    pub agent_inbox: Arc<RwLock<AgentInbox>>,
}

impl GatewayState {
    pub fn new(
        bus: EventBus,
        belief: SharedBeliefStore,
        store: KernelStore,
        registry: Arc<ToolRegistry>,
        submit_tx: mpsc::Sender<Submission>,
        root_lease: CapabilityLease,
        workspace_root: PathBuf,
    ) -> Self {
        Self {
            bus,
            belief,
            store,
            registry,
            submit_tx,
            root_lease,
            workspace_root,
            a2a_tasks: Arc::new(Mutex::new(HashMap::new())),
            config: GatewayConfig::default(),
            channel_router: Arc::new(ChannelRouter::default()),
            node_registry: Arc::new(NodeRegistry::new()),
            mcp_lease: None,
            mcp_pool: Arc::new(RwLock::new(Vec::new())),
            webhook_secrets: WebhookSecrets::from_env(),
            guide_computer: None,
            agent_inbox: Arc::new(RwLock::new(AgentInbox::new(now_ms()))),
        }
    }

    pub fn with_config(mut self, config: GatewayConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_auth(mut self, auth: GatewayAuth) -> Self {
        self.config.auth = auth;
        self
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.config.max_body_bytes = max_body_bytes;
        self
    }

    pub fn with_max_concurrent_connections(mut self, max_concurrent_connections: usize) -> Self {
        self.config.max_concurrent_connections = max_concurrent_connections;
        self
    }

    pub fn with_channel_router(mut self, channel_router: Arc<ChannelRouter>) -> Self {
        self.channel_router = channel_router;
        self
    }

    pub fn with_node_registry(mut self, node_registry: Arc<NodeRegistry>) -> Self {
        self.node_registry = node_registry;
        self
    }

    pub fn with_mcp_lease(mut self, lease: CapabilityLease) -> Self {
        self.mcp_lease = Some(lease);
        self
    }

    pub fn with_mcp_pool(mut self, mcp_pool: McpPool) -> Self {
        self.mcp_pool = mcp_pool;
        self
    }

    pub fn with_webhook_secrets(mut self, secrets: WebhookSecrets) -> Self {
        self.webhook_secrets = secrets;
        self
    }

    pub fn with_computer(mut self, computer: Arc<ComputerController>) -> Self {
        self.guide_computer = Some(computer);
        self
    }

    pub fn with_agent_inbox(mut self, agent_inbox: Arc<RwLock<AgentInbox>>) -> Self {
        self.agent_inbox = agent_inbox;
        self
    }
}

#[derive(Clone)]
struct ServerContext {
    state: GatewayState,
    locks: Arc<PathLockTable>,
    stamps: Arc<FileStampTracker>,
    cancel: CancellationToken,
}

/// Handle to a running `GatewayServer` instance.
pub struct GatewayHandle {
    local_addr: SocketAddr,
    cancel: CancellationToken,
    join: Option<JoinHandle<()>>,
    tracker_join: Option<JoinHandle<()>>,
}

impl GatewayHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
        if let Some(tracker_join) = self.tracker_join.take() {
            let _ = tracker_join.await;
        }
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Protocol-first async HTTP/SSE, A2A, and MCP server powered by Tokio + Hyper 1.12.
pub struct GatewayServer;

impl GatewayServer {
    pub async fn bind(addr: SocketAddr, state: GatewayState) -> Result<GatewayHandle> {
        let has_token = state
            .config
            .auth
            .bearer_token
            .as_deref()
            .is_some_and(|t| !t.is_empty());

        if !has_token {
            if !addr.ip().is_loopback() {
                return Err(GatewayError::AuthRequired(format!(
                    "refusing to bind non-loopback address {addr} without bearer_token"
                )));
            }
            if !state.config.auth.allow_unauthenticated_loopback {
                return Err(GatewayError::AuthRequired(format!(
                    "refusing to bind {addr} without bearer_token when allow_unauthenticated_loopback is false"
                )));
            }
        }

        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        let cancel = CancellationToken::new();

        let bus_rx = state.bus.subscribe();
        let tracker_join = tokio::spawn(run_a2a_event_tracker(
            bus_rx,
            state.a2a_tasks.clone(),
            cancel.clone(),
        ));

        let conn_semaphore = Arc::new(Semaphore::new(
            state.config.max_concurrent_connections.max(1),
        ));
        let ctx = ServerContext {
            state,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            cancel: cancel.clone(),
        };

        info!(%local_addr, "vikram-gateway-v2 listening");
        let join = tokio::spawn(run_accept_loop(listener, ctx, conn_semaphore));

        Ok(GatewayHandle {
            local_addr,
            cancel,
            join: Some(join),
            tracker_join: Some(tracker_join),
        })
    }

    pub async fn bind_with_config(
        addr: SocketAddr,
        mut state: GatewayState,
        config: GatewayConfig,
    ) -> Result<GatewayHandle> {
        state.config = config;
        Self::bind(addr, state).await
    }
}

async fn run_accept_loop(
    listener: TcpListener,
    ctx: ServerContext,
    conn_semaphore: Arc<Semaphore>,
) {
    loop {
        let permit = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                debug!("gateway accept loop shutting down");
                break;
            }
            res = conn_semaphore.clone().acquire_owned() => match res {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        let accepted = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                drop(permit);
                debug!("gateway accept loop shutting down");
                break;
            }
            res = listener.accept() => res,
        };

        let (stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "gateway tcp accept failed");
                continue;
            }
        };

        let conn_ctx = ctx.clone();
        let conn_cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let io = TokioIo::new(stream);
            let service = service_fn(move |req| {
                let req_ctx = conn_ctx.clone();
                async move { handle_http_request(req, req_ctx, peer_addr).await }
            });

            let mut conn = std::pin::pin!(http1::Builder::new().serve_connection(io, service));
            tokio::select! {
                res = conn.as_mut() => {
                    if let Err(err) = res {
                        debug!(%peer_addr, error = %err, "http connection closed with error");
                    }
                }
                _ = conn_cancel.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }
}

async fn handle_http_request(
    req: Request<Incoming>,
    ctx: ServerContext,
    peer_addr: SocketAddr,
) -> std::result::Result<Response<GatewayBody>, GatewayError> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);

    let is_static_web_get = method == Method::GET && !is_reserved_api_path(&path);
    let is_public = is_static_web_get
        || matches!(
            (&method, path.as_str()),
            (&Method::GET, "/")
                | (&Method::GET, "/web")
                | (&Method::GET, "/web/")
                | (&Method::GET, "/health")
                | (&Method::GET, "/.well-known/agent-card.json")
        );
    let is_webhook = matches!(
        (&method, path.as_str()),
        (&Method::POST, "/webhooks/telegram")
            | (&Method::POST, "/webhooks/slack")
            | (&Method::POST, "/webhooks/discord")
            | (&Method::POST, "/webhooks/generic")
    );
    let principal = request_principal(&req, &ctx.state.config.auth, peer_addr);
    let is_owner = principal == Some(Principal::Owner);
    if !is_public && !is_webhook {
        if principal.is_none() {
            return Ok(json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "unauthorized" }),
            ));
        }
        if let Some(rejection) = shape_rejection(&req, &method, principal, peer_addr) {
            return Ok(rejection);
        }
    }

    let resp = match (method, path.as_str()) {
        (Method::GET, "/") | (Method::GET, "/web") | (Method::GET, "/web/") => {
            handle_web_ui().await
        }
        (Method::GET, "/health") => handle_health(&ctx),
        (Method::GET, "/.well-known/agent-card.json") => handle_agent_card(),
        (Method::GET, "/v2/sessions") => handle_sessions(&ctx, is_owner).await,
        (Method::GET, "/v2/agents") => handle_agents(&ctx, is_owner).await,
        (Method::GET, "/v2/status") => handle_status(&ctx, is_owner).await,
        (Method::GET, "/v2/bots") => {
            handle_tuple_space(&ctx, is_owner, "bots", "bots", false).await
        }
        (Method::GET, "/v2/hives") => {
            handle_tuple_space(&ctx, is_owner, "hives", "hives", false).await
        }
        (Method::GET, "/v2/cron") => {
            handle_tuple_space(&ctx, is_owner, "cron_jobs", "jobs", true).await
        }
        (Method::GET, "/v2/approvals") => {
            handle_tuple_space(&ctx, is_owner, "approval_rules", "rules", false).await
        }
        (Method::GET, "/v2/memory") => {
            handle_tuple_space(&ctx, is_owner, "memory", "memory", true).await
        }
        (Method::GET, "/v2/tasks") => {
            handle_tuple_space(&ctx, is_owner, "tasks", "tasks", true).await
        }
        (Method::GET, "/v2/dreamer") => handle_dreamer(&ctx, is_owner).await,
        (Method::GET, "/v2/skills") => {
            handle_tuple_space(&ctx, is_owner, "skills", "skills", true).await
        }
        (Method::GET, "/v2/tools") => {
            handle_tuple_space(&ctx, is_owner, "tools", "tools", true).await
        }
        (Method::GET, "/v2/runtime/skills") => handle_skills_merged(&ctx, is_owner).await,
        (Method::GET, "/v2/runtime/tools") => handle_tools_merged(&ctx, is_owner).await,
        (Method::GET, "/v2/mcp/pool") => handle_mcp_pool(&ctx, is_owner).await,
        (Method::GET, "/v2/guide") => handle_guide_get(&ctx, is_owner).await,
        (Method::POST, "/v2/guide") => handle_guide_post(req, &ctx, is_owner).await,
        (Method::GET, "/v2/inbox") => handle_inbox_get(&ctx, is_owner).await,
        (Method::POST, "/v2/inbox/ack") => handle_inbox_ack(req, &ctx, is_owner).await,
        (Method::POST, "/v2/submit") => handle_submit(req, &ctx).await,
        (Method::POST, "/v2/approvals/resolve") => handle_owner_resolve(req, &ctx, is_owner).await,
        (Method::GET, "/v2/events") => handle_events(query.as_deref(), &ctx, is_owner),
        (Method::POST, "/a2a") => handle_a2a(req, &ctx).await,
        (Method::POST, "/mcp") => handle_mcp(req, &ctx).await,
        (Method::POST, "/v2/nodes/register") => handle_nodes_register(req, &ctx).await,
        (Method::POST, "/v2/nodes/challenge") => handle_nodes_challenge(req, &ctx).await,
        (Method::POST, "/v2/nodes/verify") => handle_nodes_verify(req, &ctx).await,
        (Method::POST, "/v2/channels/inbound") => {
            handle_channels_inbound(req, &ctx, is_owner).await
        }
        (Method::POST, "/webhooks/telegram") => {
            handle_webhook(WebhookPlatform::Telegram, req, &ctx).await
        }
        (Method::POST, "/webhooks/slack") => {
            handle_webhook(WebhookPlatform::Slack, req, &ctx).await
        }
        (Method::POST, "/webhooks/discord") => {
            handle_webhook(WebhookPlatform::Discord, req, &ctx).await
        }
        (Method::POST, "/webhooks/generic") => {
            handle_webhook(WebhookPlatform::Generic, req, &ctx).await
        }
        (Method::GET, "/v2/workspace/files") => {
            handle_workspace_files(query.as_deref(), &ctx, is_owner).await
        }
        (Method::GET, "/v2/workspace/file") => {
            handle_workspace_read_file(query.as_deref(), &ctx, is_owner).await
        }
        (Method::GET, "/v2/workspace/git") => handle_workspace_git(&ctx, is_owner).await,
        (Method::POST, "/v2/workspace/shell") => handle_workspace_shell(req, &ctx, is_owner).await,
        (Method::GET, "/v2/artifacts") => handle_artifacts_list(&ctx, is_owner).await,
        (Method::GET, "/v2/artifact") => {
            handle_workspace_read_file(query.as_deref(), &ctx, is_owner).await
        }
        (Method::GET, "/v2/config") => handle_config_get(is_owner),
        (Method::POST, "/v2/config/update") => handle_config_update(req, is_owner).await,
        (Method::POST, "/v2/config/provider") => handle_config_provider(req, is_owner).await,
        (Method::GET, "/v2/models") => handle_models_list(is_owner),
        (Method::GET, "/v2/env") => handle_env_list(is_owner),
        (Method::POST, "/v2/env/set") => handle_env_set(req, is_owner).await,
        (Method::GET, "/v2/mcp/config") => handle_mcp_config_list(is_owner),
        (Method::POST, "/v2/mcp/config/save") => handle_mcp_config_save(req, is_owner).await,
        (Method::POST, "/v2/mcp/config/toggle") => handle_mcp_config_toggle(req, is_owner).await,
        (Method::POST, "/v2/mcp/config/remove") => handle_mcp_config_remove(req, is_owner).await,
        (Method::GET, "/v2/skills/detail") => {
            handle_skill_detail(query.as_deref(), is_owner)
        }
        (Method::POST, "/v2/skills/create") => handle_skill_create(req, is_owner).await,
        (Method::POST, "/v2/skills/rename") => handle_skill_rename(req, is_owner).await,
        (Method::POST, "/v2/skills/delete") => handle_skill_delete(req, is_owner).await,
        (Method::POST, "/v2/skills/import") => handle_skill_import(req, is_owner).await,
        (Method::POST, "/v2/skills/toggle") => handle_skill_toggle(req, is_owner).await,
        (Method::POST, "/v2/tools/toggle") => handle_tool_toggle(req, is_owner).await,
        (Method::GET, "/v2/plugins") => handle_plugins_list(is_owner),
        (Method::POST, "/v2/plugins/install") => handle_plugin_install(req, is_owner).await,
        (Method::POST, "/v2/plugins/uninstall") => handle_plugin_uninstall(req, is_owner).await,
        (Method::POST, "/v2/plugins/toggle") => handle_plugin_toggle(req, is_owner).await,
        (Method::GET, "/v2/triggers") => handle_triggers_list(&ctx, is_owner).await,
        (Method::POST, "/v2/triggers/fire") => handle_trigger_fire(req, &ctx, is_owner).await,
        (Method::POST, "/v2/hives/run") => handle_hive_run(req, &ctx, is_owner).await,
        (Method::GET, "/v2/hives/run/get") => {
            handle_hive_run_get(query.as_deref(), &ctx, is_owner).await
        }
        (Method::POST, "/v2/feedback") => handle_feedback_save(req, &ctx, is_owner).await,
        (Method::POST, "/v2/verify_command") => handle_verify_command_set(req, is_owner).await,
        (Method::GET, "/v2/imports") => handle_imports_list(is_owner),
        (Method::GET, "/v2/platforms") => handle_platforms_list(is_owner),
        (Method::POST, "/v2/platforms/toggle") => handle_platform_toggle(req, is_owner).await,
        (Method::POST, "/v2/platforms/credential") => handle_platform_credential(req, is_owner).await,
        (Method::GET, "/v2/cron/get") => handle_cron_get(query.as_deref(), &ctx, is_owner).await,
        (Method::GET, "/v2/cron/history") => {
            handle_cron_history(query.as_deref(), &ctx, is_owner).await
        }
        (Method::POST, "/v2/cron/update") => handle_cron_update(req, &ctx, is_owner).await,
        (Method::POST, "/v2/cron/run") => handle_cron_run(req, &ctx, is_owner).await,
        (Method::POST, "/v2/bots/update") => handle_bot_update(req, &ctx, is_owner).await,
        (Method::POST, "/v2/hives/remove_member") => {
            handle_hive_remove_member(req, &ctx, is_owner).await
        }
        (Method::POST, "/v2/sessions/meta") => handle_session_meta(req, &ctx, is_owner).await,
        (Method::GET, "/v2/sessions/archived") => handle_sessions_archived(&ctx, is_owner).await,
        (Method::POST, "/v2/memory/save") => handle_memory_save(req, &ctx, is_owner).await,
        (Method::POST, "/v2/memory/delete") => handle_memory_delete(req, &ctx, is_owner).await,
        (Method::POST, "/v2/tasks/complete") => handle_task_complete(req, &ctx, is_owner).await,
        (Method::POST, "/v2/cron/create") => handle_cron_create(req, &ctx, is_owner).await,
        (Method::POST, "/v2/cron/toggle") => handle_cron_toggle(req, &ctx, is_owner).await,
        (Method::POST, "/v2/cron/delete") => handle_cron_delete(req, &ctx, is_owner).await,
        (Method::POST, "/v2/bots/create") => handle_bot_create(req, &ctx, is_owner).await,
        (Method::POST, "/v2/bots/delete") => handle_bot_delete(req, &ctx, is_owner).await,
        (Method::POST, "/v2/hives/create") => handle_hive_create(req, &ctx, is_owner).await,
        (Method::POST, "/v2/hives/delete") => handle_hive_delete(req, &ctx, is_owner).await,
        (Method::POST, "/v2/approvals/rule/add") => {
            handle_approval_rule_add(req, &ctx, is_owner).await
        }
        (Method::POST, "/v2/approvals/rule/remove") => {
            handle_approval_rule_remove(req, &ctx, is_owner).await
        }
        (Method::GET, p) if p.starts_with("/v2/sessions/") => {
            let sid = p.trim_start_matches("/v2/sessions/");
            handle_session_get(sid, &ctx, is_owner).await
        }
        (Method::DELETE, p) if p.starts_with("/v2/sessions/") => {
            let sid = p.trim_start_matches("/v2/sessions/");
            handle_session_delete(sid, &ctx, is_owner).await
        }
        (Method::GET, asset_path) if !is_reserved_api_path(asset_path) => {
            handle_web_asset(asset_path).await
        }
        _ => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": format!("route `{path}` not found") }),
        ),
    };

    Ok(resp)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Principal {
    /// Caller presented the configured bearer token.
    Owner,
    /// No token configured and the operator explicitly opted into
    /// unauthenticated loopback; peer is loopback (checked here).
    Loopback,
}

fn bearer_matches<B>(req: &Request<B>, auth: &GatewayAuth) -> bool {
    let Some(expected) = auth.bearer_token.as_deref().filter(|t| !t.is_empty()) else {
        return false;
    };
    let Some(raw) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    if raw.len() < 7 || !raw[..7].eq_ignore_ascii_case("bearer ") {
        return false;
    }
    constant_time_eq(&raw.as_bytes()[7..], expected.as_bytes())
}

fn request_principal<B>(
    req: &Request<B>,
    auth: &GatewayAuth,
    peer_addr: SocketAddr,
) -> Option<Principal> {
    match auth.bearer_token.as_deref() {
        Some(expected) if !expected.is_empty() => {
            bearer_matches(req, auth).then_some(Principal::Owner)
        }
        Some(_) => None,
        None => (auth.allow_unauthenticated_loopback && peer_addr.ip().is_loopback())
            .then_some(Principal::Loopback),
    }
}

fn host_name_of(value: &str) -> &str {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    value
        .rsplit('@')
        .next()
        .unwrap_or(value)
        .split(':')
        .next()
        .unwrap_or(value)
}

fn is_loopback_host_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Browser-shape defenses for non-public routes: DNS-rebinding (foreign Host
/// aimed at loopback), cross-origin simple requests (Origin / Sec-Fetch-Site).
/// JSON content-type is enforced where JSON bodies are read.
fn shape_rejection<B>(
    req: &Request<B>,
    method: &Method,
    principal: Option<Principal>,
    peer_addr: SocketAddr,
) -> Option<Response<GatewayBody>> {
    let loopback_mode = principal == Some(Principal::Loopback);
    if loopback_mode && !peer_addr.ip().is_loopback() {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "peer is not loopback" }),
        ));
    }

    let host_header = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if loopback_mode && !is_loopback_host_name(host_name_of(host_header)) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "host header is not loopback" }),
        ));
    }

    if *method == Method::POST {
        if let Some(fetch_site) = req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            && fetch_site.eq_ignore_ascii_case("cross-site")
        {
            return Some(json_response(
                StatusCode::FORBIDDEN,
                &json!({ "error": "cross-site request refused" }),
            ));
        }
        if let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        {
            let origin_host = origin
                .split("://")
                .nth(1)
                .unwrap_or(origin)
                .split('/')
                .next()
                .unwrap_or("");
            let origin_name = host_name_of(origin_host);
            let same_host = !origin_name.is_empty()
                && origin_name.eq_ignore_ascii_case(host_name_of(host_header));
            if !is_loopback_host_name(origin_name) && !same_host {
                return Some(json_response(
                    StatusCode::FORBIDDEN,
                    &json!({ "error": "origin is not trusted" }),
                ));
            }
        }
    }

    None
}

fn require_json_content_type<B>(req: &Request<B>) -> std::result::Result<(), (StatusCode, String)> {
    let ok = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        });
    if ok {
        Ok(())
    } else {
        Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content-type must be application/json".to_owned(),
        ))
    }
}

fn is_reserved_api_path(path: &str) -> bool {
    path == "/v2"
        || path.starts_with("/v2/")
        || path.starts_with("/health")
        || path.starts_with("/rpc")
        || path.starts_with("/mcp")
        || path == "/webhooks"
        || path.starts_with("/webhooks/")
        || path == "/a2a"
        || path.starts_with("/a2a/")
        || path.starts_with("/.well-known/")
}

fn resolve_ui_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("VIKRAM_WEB_UI_DIR") {
        let path = PathBuf::from(dir);
        if path.is_dir() {
            return Some(path);
        }
    }
    let cwd_ui = PathBuf::from("./crates/vikram-desktop/ui");
    if cwd_ui.is_dir() {
        return Some(cwd_ui);
    }
    let manifest_ui = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../vikram-desktop/ui"));
    if manifest_ui.is_dir() {
        return Some(manifest_ui);
    }
    None
}

fn content_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "json" => "application/json",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn not_found_response(path: &str) -> Response<GatewayBody> {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({ "error": format!("route `{path}` not found") }),
    )
}

async fn handle_web_ui() -> Response<GatewayBody> {
    let Some(ui_root) = resolve_ui_root() else {
        return html_response(StatusCode::OK, web_ui::INDEX_HTML);
    };
    let index_path = ui_root.join("index.html");
    match tokio::fs::read(&index_path).await {
        Ok(bytes) => bytes_response(StatusCode::OK, "text/html; charset=utf-8", bytes),
        Err(_) => not_found_response("/"),
    }
}

async fn handle_web_asset(request_path: &str) -> Response<GatewayBody> {
    let rel_path = request_path
        .strip_prefix("/web/")
        .or_else(|| request_path.strip_prefix('/'))
        .unwrap_or(request_path);
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains('\0')
        || rel_path.contains("..")
        || Path::new(rel_path).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return not_found_response(request_path);
    }

    let Some(ui_root) = resolve_ui_root() else {
        return not_found_response(request_path);
    };
    let Ok(canon_root) = tokio::fs::canonicalize(&ui_root).await else {
        return not_found_response(request_path);
    };
    let Ok(canon_file) = tokio::fs::canonicalize(canon_root.join(rel_path)).await else {
        return not_found_response(request_path);
    };
    if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
        return not_found_response(request_path);
    }

    match tokio::fs::read(&canon_file).await {
        Ok(bytes) => bytes_response(StatusCode::OK, content_type_for_path(&canon_file), bytes),
        Err(_) => not_found_response(request_path),
    }
}

async fn handle_sessions(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    match ctx.state.store.list_sessions(50).await {
        Ok(sessions) => json_response(StatusCode::OK, &json!({ "sessions": sessions })),
        Err(err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_agents(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let (sessions, tuples) = match tokio::try_join!(
        ctx.state.store.list_sessions(200),
        ctx.state.store.query_tuples("agents", None, now_ms()),
    ) {
        Ok(res) => res,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": err.to_string() }),
            );
        }
    };

    let mut seen_ids = HashSet::new();
    let mut agents = Vec::new();

    for s in sessions {
        if s.session_id.starts_with("subagent-") || s.session_id.starts_with("verifier-") {
            let (_, _, display_name) = classify_session_entity(&s.session_id);
            seen_ids.insert(s.session_id.clone());
            agents.push(json!({
                "id": s.session_id,
                "name": display_name,
                "session_id": s.session_id,
                "event_count": s.event_count,
                "last_ts_ms": s.last_ts_ms,
                "preview": s.preview,
            }));
        }
    }

    for tuple in tuples {
        if tuple.payload.get("deleted").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let key = tuple
            .payload
            .get("session_id")
            .or_else(|| tuple.payload.get("id"))
            .and_then(Value::as_str)
            .unwrap_or(&tuple.id);
        if seen_ids.insert(key.to_owned()) {
            agents.push(tuple.payload);
        }
    }

    json_response(StatusCode::OK, &json!({ "agents": agents }))
}

async fn handle_status(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let belief_version = ctx.state.belief.load().version;
    let (sessions, bots, hives) = match tokio::try_join!(
        ctx.state.store.list_sessions(1000),
        ctx.state.store.query_tuples("bots", None, now_ms()),
        ctx.state.store.query_tuples("hives", None, now_ms()),
    ) {
        Ok(res) => res,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": err.to_string() }),
            );
        }
    };

    let cfg = web_api::config_get_value();
    let cfg_model = cfg.get("model").and_then(Value::as_str).unwrap_or("default");
    let cfg_mode = cfg.get("permission_mode").and_then(Value::as_str).unwrap_or("code");
    let mut payload = json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "model": cfg_model,
        "mode": cfg_mode,
        "workspace": ctx.state.workspace_root.to_string_lossy(),
        "belief_version": belief_version,
        "active_session_count": sessions.len(),
        "bot_count": bots.len(),
        "hive_count": hives.len(),
        "mcp_pool_count": ctx.state.mcp_pool.read().await.len(),
        "untold_inbox": ctx.state.agent_inbox.read().await.untold_news().len(),
    });
    if let Some(computer) = &ctx.state.guide_computer {
        payload["guide_overlays"] = json!(computer.guide_overlays().shapes.len());
    }
    json_response(StatusCode::OK, &payload)
}

async fn handle_dreamer(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let now = now_ms();
    let (sessions, skills, dreamer_tuples) = match tokio::try_join!(
        ctx.state.store.list_sessions(1000),
        ctx.state.store.query_tuples("skills", None, now),
        ctx.state.store.query_tuples("dreamer", None, now),
    ) {
        Ok(res) => res,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": err.to_string() }),
            );
        }
    };

    let total_episodes = sessions.len();
    let compiled_skills = skills
        .into_iter()
        .filter(|t| t.payload.get("deleted").and_then(Value::as_bool) != Some(true))
        .count();
    let consolidated_count = dreamer_tuples
        .into_iter()
        .filter(|t| {
            t.payload.get("deleted").and_then(Value::as_bool) != Some(true)
                && (t.payload.get("consolidated").and_then(Value::as_bool) == Some(true)
                    || t.payload.get("status").and_then(Value::as_str) == Some("consolidated"))
        })
        .count()
        .min(total_episodes);
    let pending_count = total_episodes.saturating_sub(consolidated_count);

    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "total_episodes": total_episodes,
            "pending_count": pending_count,
            "consolidated_count": consolidated_count,
            "compiled_skills": compiled_skills,
        }),
    )
}

async fn handle_mcp_pool(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let servers = ctx.state.mcp_pool.read().await.clone();
    json_response(StatusCode::OK, &json!({ "servers": servers }))
}

#[derive(Debug, Deserialize)]
struct GuideUpdateRequest {
    #[serde(default)]
    mode: Option<ComputerControlMode>,
    #[serde(default)]
    action: Option<String>,
}

async fn handle_guide_get(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let Some(computer) = &ctx.state.guide_computer else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "computer controller not configured" }),
        );
    };
    let overlays = computer.guide_overlays();
    json_response(
        StatusCode::OK,
        &json!({
            "mode": computer.mode(),
            "overlays": overlays.shapes,
            "updated_ms": overlays.updated_ms,
        }),
    )
}

async fn handle_guide_post(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let Some(computer) = &ctx.state.guide_computer else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "computer controller not configured" }),
        );
    };
    let body =
        match read_json_body::<GuideUpdateRequest>(req, ctx.state.config.max_body_bytes).await {
            Ok(body) => body,
            Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
        };
    if body.mode.is_none() && body.action.is_none() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "expected `mode` or `action` in request body" }),
        );
    }
    if let Some(action) = body.action.as_deref() {
        if action != "clear" {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": format!("unsupported guide action `{action}`") }),
            );
        }
        computer.apply_guide_action(GuideOverlayShape::Clear);
    }
    if let Some(mode) = body.mode {
        computer.set_mode(mode);
    }
    let overlays = computer.guide_overlays();
    json_response(
        StatusCode::OK,
        &json!({
            "mode": computer.mode(),
            "overlays": overlays.shapes,
            "updated_ms": overlays.updated_ms,
        }),
    )
}

async fn handle_session_get(
    session_id: &str,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let sid = session_id.trim();
    if sid.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "empty session id" }));
    }
    let events = match ctx.state.store.list_events(sid, 0).await {
        Ok(ev) => ev,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": err.to_string() }),
            );
        }
    };
    let mut rows = Vec::new();
    let mut assistant_buf = String::new();
    let mut reasoning_buf = String::new();
    let flush_assistant = |rows: &mut Vec<Value>, a: &mut String, r: &mut String| {
        if !r.is_empty() {
            rows.push(json!({ "role": "reasoning", "text": std::mem::take(r) }));
        }
        if !a.is_empty() {
            rows.push(json!({ "role": "assistant", "text": std::mem::take(a) }));
        }
    };
    for ev in &events {
        let Ok(v) = serde_json::to_value(&ev.msg) else {
            continue;
        };
        let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user_message" | "user_prompt" => {
                flush_assistant(&mut rows, &mut assistant_buf, &mut reasoning_buf);
                if let Some(t) = v.get("text").and_then(Value::as_str) {
                    rows.push(json!({ "role": "user", "text": t }));
                }
            }
            "thinking_delta" => {
                if let Some(t) = v.get("text").and_then(Value::as_str) {
                    reasoning_buf.push_str(t);
                }
            }
            "text_delta" => {
                if let Some(t) = v.get("text").and_then(Value::as_str) {
                    assistant_buf.push_str(t);
                }
            }
            "tool_call_started" => {
                flush_assistant(&mut rows, &mut assistant_buf, &mut reasoning_buf);
                let tool = v.get("tool").and_then(Value::as_str).unwrap_or("tool");
                rows.push(json!({ "role": "tool", "name": tool, "text": format!("Running {tool}...") }));
            }
            "tool_call_completed" => {
                let tool = v.get("tool").and_then(Value::as_str).unwrap_or("tool");
                let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(true);
                rows.push(json!({ "role": "tool", "name": tool, "text": if ok { format!("{tool} completed") } else { format!("{tool} failed") } }));
            }
            "error" => {
                flush_assistant(&mut rows, &mut assistant_buf, &mut reasoning_buf);
                let msg = v.get("message").and_then(Value::as_str).unwrap_or("error");
                rows.push(json!({ "role": "status", "text": msg }));
            }
            _ => {}
        }
    }
    flush_assistant(&mut rows, &mut assistant_buf, &mut reasoning_buf);
    json_response(
        StatusCode::OK,
        &json!({
            "sessionId": sid,
            "title": sid,
            "rows": rows,
        }),
    )
}

async fn handle_session_delete(
    session_id: &str,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    match ctx.state.store.delete_session(session_id.trim()).await {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": err.to_string() }),
        ),
    }
}

fn query_param(query: Option<&str>, key: &str) -> String {
    let Some(q) = query else {
        return String::new();
    };
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == key {
            return percent_decode_str(v);
        }
    }
    String::new()
}

fn percent_decode_str(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&input[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_workspace_subpath(root: &Path, rel: &str) -> Option<PathBuf> {
    let clean = rel.trim().trim_start_matches('/');
    let target = if clean.is_empty() {
        root.to_path_buf()
    } else {
        root.join(clean)
    };
    let canon_root = root.canonicalize().ok()?;
    let canon_target = target.canonicalize().ok()?;
    if canon_target.starts_with(&canon_root) {
        Some(canon_target)
    } else {
        None
    }
}

async fn handle_workspace_files(
    query: Option<&str>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let dir = query_param(query, "dir");
    let Some(target) = resolve_workspace_subpath(&ctx.state.workspace_root, &dir) else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "invalid directory" }));
    };
    let mut rd = match tokio::fs::read_dir(&target).await {
        Ok(r) => r,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": err.to_string() }),
            );
        }
    };
    let canon_root = ctx
        .state
        .workspace_root
        .canonicalize()
        .unwrap_or_else(|_| ctx.state.workspace_root.clone());
    let mut entries = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        if entries.len() >= 500 {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".git") {
            continue;
        }
        let meta = entry.metadata().await.ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = meta.as_ref().map_or(0, |m| m.len());
        let rel = entry
            .path()
            .strip_prefix(&canon_root)
            .unwrap_or(&entry.path())
            .to_string_lossy()
            .into_owned();
        entries.push(json!({
            "name": name,
            "path": rel,
            "isDir": is_dir,
            "size": size,
        }));
    }
    entries.sort_by(|a, b| {
        let ad = a["isDir"].as_bool().unwrap_or(false);
        let bd = b["isDir"].as_bool().unwrap_or(false);
        bd.cmp(&ad).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    json_response(StatusCode::OK, &json!({ "files": entries }))
}

async fn handle_workspace_read_file(
    query: Option<&str>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let rel = query_param(query, "path");
    let Some(target) = resolve_workspace_subpath(&ctx.state.workspace_root, &rel) else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "invalid file path" }));
    };
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let capped = if bytes.len() > 262_144 {
                &bytes[..262_144]
            } else {
                &bytes[..]
            };
            let content = String::from_utf8_lossy(capped).into_owned();
            json_response(StatusCode::OK, &json!({ "path": rel, "content": content }))
        }
        Err(err) => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_workspace_git(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let root = &ctx.state.workspace_root;
    let branch_out = tokio::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(root)
        .output()
        .await
        .ok();
    let branch = branch_out
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let status_out = tokio::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(root)
        .output()
        .await
        .ok();
    let files: Vec<Value> = status_out
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|line| {
                    if line.len() < 4 {
                        return None;
                    }
                    Some(json!({
                        "status": line[..2].trim(),
                        "path": line[3..].trim(),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let diff_out = tokio::process::Command::new("git")
        .args(["diff", "--stat"])
        .current_dir(root)
        .output()
        .await
        .ok();
    let diff = diff_out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    json_response(
        StatusCode::OK,
        &json!({
            "branch": branch,
            "clean": files.is_empty(),
            "files": files,
            "diff": diff,
        }),
    )
}

async fn put_space_tuple(
    store: &KernelStore,
    space: &str,
    kind: &str,
    id: String,
    payload: Value,
) -> std::result::Result<(), String> {
    let now = now_ms();
    store
        .put_tuple(BlackboardTuple {
            id,
            space: space.to_owned(),
            kind: kind.to_owned(),
            payload,
            owner: "web".to_owned(),
            expires_ms: now.saturating_add(365 * 24 * 3600 * 1000),
            created_ms: now,
        })
        .await
        .map_err(|e| e.to_string())
}

async fn read_json_body_owner(
    req: Request<Incoming>,
    is_owner: bool,
) -> std::result::Result<Value, Response<GatewayBody>> {
    if !is_owner {
        return Err(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        ));
    }
    read_json_body::<Value>(req, MAX_REQUEST_BODY_BYTES)
        .await
        .map_err(|(status, msg)| json_response(status, &json!({ "error": msg })))
}

async fn handle_skills_merged(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let tuples = ctx
        .state
        .store
        .query_tuples("skills", None, now_ms())
        .await
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut skills = Vec::new();
    for t in tuples {
        if t.payload.get("deleted").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let name = t
            .payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&t.id)
            .to_owned();
        if seen.insert(name) {
            skills.push(t.payload);
        }
    }
    for disk in web_api::disk_skills_list() {
        let name = disk
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !name.is_empty() && seen.insert(name) {
            skills.push(disk);
        }
    }
    json_response(StatusCode::OK, &json!({ "skills": skills }))
}

async fn handle_tools_merged(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let cfg = web_api::config_get_value();
    let disabled: HashSet<String> = cfg
        .get("disabled_tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let tuples = ctx
        .state
        .store
        .query_tuples("tools", None, now_ms())
        .await
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut tools = Vec::new();
    for t in tuples {
        if t.payload.get("deleted").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let name = t
            .payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&t.id)
            .to_owned();
        if seen.insert(name) {
            tools.push(t.payload);
        }
    }
    for (name, tool) in ctx.state.registry.named_tools() {
        if seen.insert(name.clone()) {
            let desc = tool.description().to_owned();
            let enabled = !disabled.contains(&name);
            tools.push(json!({
                "name": name,
                "desc": desc,
                "description": desc,
                "enabled": enabled,
                "source": "runtime",
            }));
        }
    }
    json_response(StatusCode::OK, &json!({ "tools": tools }))
}

async fn handle_workspace_shell(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let command = body.get("command").and_then(Value::as_str).unwrap_or("").trim();
    if command.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "command is empty" }));
    }
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(["-c", command]).current_dir(&ctx.state.workspace_root);
    match tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output()).await {
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": out.status.success(),
                    "exitCode": code,
                    "code": code,
                    "stdout": stdout.chars().take(65536).collect::<String>(),
                    "stderr": stderr.chars().take(65536).collect::<String>(),
                    "timedOut": false,
                }),
            )
        }
        Ok(Err(e)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "exitCode": -1, "stdout": "", "stderr": e.to_string(), "timedOut": false }),
        ),
        Err(_) => json_response(
            StatusCode::OK,
            &json!({ "ok": false, "exitCode": -1, "stdout": "", "stderr": "Command timed out after 15s", "timedOut": true }),
        ),
    }
}

fn require_owner_resp(is_owner: bool) -> Option<Response<GatewayBody>> {
    if is_owner {
        None
    } else {
        Some(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        ))
    }
}

fn handle_config_get(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &web_api::config_get_value())
}

async fn handle_config_update(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let patch = body.get("patch").unwrap_or(&body);
    match web_api::config_update_patch(patch) {
        Ok(updated) => json_response(StatusCode::OK, &updated),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_config_provider(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut patch = serde_json::Map::new();
    for key in ["provider", "model", "base_url", "api_key_env"] {
        if let Some(v) = body.get(key)
            && !v.is_null()
        {
            patch.insert(key.to_owned(), v.clone());
        }
    }
    match web_api::config_update_patch(&Value::Object(patch)) {
        Ok(updated) => json_response(StatusCode::OK, &updated),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

fn handle_models_list(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &json!({ "models": web_api::models_list() }))
}

fn handle_env_list(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &json!({ "env": web_api::env_list_keys() }))
}

async fn handle_env_set(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let value = body.get("value").and_then(Value::as_str).unwrap_or("");
    match web_api::env_set_key(name, value) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

fn handle_mcp_config_list(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &json!({ "servers": web_api::mcp_config_list() }))
}

async fn handle_mcp_config_save(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let input = body.get("input").unwrap_or(&body);
    match web_api::mcp_config_save(input) {
        Ok(item) => json_response(StatusCode::OK, &item),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_mcp_config_toggle(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match web_api::mcp_config_set_enabled(name, enabled) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_mcp_config_remove(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    match web_api::mcp_config_remove(name) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

fn handle_skill_detail(query: Option<&str>, is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let name = query_param(query, "name");
    match web_api::disk_skill_get(&name) {
        Some(detail) => json_response(StatusCode::OK, &detail),
        None => json_response(StatusCode::NOT_FOUND, &json!({ "error": "skill not found" })),
    }
}

async fn handle_skill_create(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = body.get("description").or_else(|| body.get("desc")).and_then(Value::as_str).unwrap_or("");
    let content = body.get("content").and_then(Value::as_str).unwrap_or("");
    match web_api::disk_skill_create(name, desc, content) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true, "name": name })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_skill_rename(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let new_name = body.get("newName").or_else(|| body.get("new_name")).and_then(Value::as_str).unwrap_or("");
    match web_api::disk_skill_rename(name, new_name) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_skill_delete(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    match web_api::disk_skill_delete(name) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_skill_import(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = body
        .get("path")
        .or_else(|| body.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match web_api::disk_skill_import(path) {
        Ok(v) => json_response(StatusCode::OK, &v),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_plugin_install(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let path = body.get("path").and_then(Value::as_str).unwrap_or("");
    match web_api::disk_plugin_install(path) {
        Ok(id) => json_response(StatusCode::OK, &json!({ "id": id })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_plugin_uninstall(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or("");
    match web_api::disk_plugin_uninstall(id) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_triggers_list(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let tuples = ctx
        .state
        .store
        .query_tuples("triggers", None, now_ms())
        .await
        .unwrap_or_default();
    let list: Vec<Value> = tuples.into_iter().map(|t| t.payload).collect();
    json_response(StatusCode::OK, &json!({ "triggers": list }))
}

async fn handle_trigger_fire(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("manual");
    let detail = body.get("detail").and_then(Value::as_str).unwrap_or("");
    let id = format!("trig-{}", Uuid::new_v4());
    let payload = json!({ "id": id, "name": name, "detail": detail, "fired_ms": now_ms() });
    let _ = web_api::upsert_tuple(&ctx.state.store, "triggers", "triggers", id, payload.clone()).await;
    json_response(StatusCode::OK, &payload)
}

async fn handle_hive_run(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let run_id = format!("hiverun-{}", Uuid::new_v4());
    let roster = body.get("roster").or_else(|| body.get("name")).and_then(Value::as_str).unwrap_or("default");
    let message = body.get("message").and_then(Value::as_str).unwrap_or("");
    let payload = json!({
        "runId": run_id,
        "roster": roster,
        "message": message,
        "status": "started",
        "ts_ms": now_ms(),
    });
    let _ = web_api::upsert_tuple(&ctx.state.store, "hive_runs", "runs", run_id, payload.clone()).await;
    json_response(StatusCode::OK, &payload)
}

async fn handle_hive_run_get(
    query: Option<&str>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let run = query_param(query, "run");
    let tuples = ctx
        .state
        .store
        .query_tuples("hive_runs", None, now_ms())
        .await
        .unwrap_or_default();
    if let Some(t) = tuples.into_iter().find(|t| t.id == run || t.payload.get("runId").and_then(Value::as_str) == Some(run.as_str())) {
        json_response(StatusCode::OK, &t.payload)
    } else {
        json_response(StatusCode::NOT_FOUND, &json!({ "error": "hive run not found" }))
    }
}

async fn handle_feedback_save(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let text = body.get("feedback").or_else(|| body.get("text")).and_then(Value::as_str).unwrap_or("");
    let id = format!("fb-{}", Uuid::new_v4());
    let payload = json!({
        "id": id,
        "key": format!("feedback.{}", now_ms()),
        "scope": "user",
        "value": text,
        "ts_ms": now_ms(),
    });
    let _ = web_api::upsert_tuple(&ctx.state.store, "memory", "memory", id, payload.clone()).await;
    json_response(StatusCode::OK, &payload)
}

async fn handle_verify_command_set(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cmd = body.get("command").and_then(Value::as_str).unwrap_or("");
    let patch = json!({ "verify_command": cmd });
    match web_api::config_update_patch(&patch) {
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true, "command": cmd })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

fn handle_imports_list(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &json!({ "imports": web_api::discover_local_imports() }))
}

async fn handle_skill_toggle(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match web_api::toggle_disabled_list("disabled_skills", name, enabled) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_tool_toggle(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match web_api::toggle_disabled_list("disabled_tools", name, enabled) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

fn handle_plugins_list(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &json!({ "plugins": web_api::disk_plugins_list() }))
}

async fn handle_plugin_toggle(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match web_api::toggle_disabled_list("disabled_plugins", id, enabled) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

fn handle_platforms_list(is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    json_response(StatusCode::OK, &json!({ "platforms": web_api::gateway_platforms_list() }))
}

async fn handle_platform_toggle(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let platform = body.get("platform").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let patch = json!({ "gateways": { platform: { "enabled": enabled } } });
    match web_api::config_update_patch(&patch) {
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_platform_credential(req: Request<Incoming>, is_owner: bool) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let key = body.get("field").or_else(|| body.get("key")).or_else(|| body.get("envKey")).and_then(Value::as_str).unwrap_or("");
    let val = body.get("value").and_then(Value::as_str).unwrap_or("");
    match web_api::env_set_key(key, val) {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": e })),
    }
}

async fn handle_cron_get(
    query: Option<&str>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let needle = query_param(query, "needle");
    let tuples = ctx.state.store.query_tuples("cron_jobs", None, now_ms()).await.unwrap_or_default();
    if let Some(t) = tuples.into_iter().find(|t| {
        t.id == needle
            || t.payload.get("id").and_then(Value::as_str) == Some(needle.as_str())
            || t.payload.get("name").and_then(Value::as_str) == Some(needle.as_str())
    }) {
        json_response(StatusCode::OK, &t.payload)
    } else {
        json_response(StatusCode::NOT_FOUND, &json!({ "error": "cron job not found" }))
    }
}

async fn handle_cron_history(
    query: Option<&str>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let needle = query_param(query, "needle");
    let tuples = ctx.state.store.query_tuples("cron_history", None, now_ms()).await.unwrap_or_default();
    let rows: Vec<Value> = tuples
        .into_iter()
        .map(|t| t.payload)
        .filter(|p| needle.is_empty() || p.get("jobId").and_then(Value::as_str) == Some(needle.as_str()))
        .collect();
    json_response(StatusCode::OK, &json!({ "history": rows }))
}

async fn handle_cron_update(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let needle = body.get("needle").or_else(|| body.get("id")).and_then(Value::as_str).unwrap_or("");
    let tuples = ctx.state.store.query_tuples("cron_jobs", None, now_ms()).await.unwrap_or_default();
    if let Some(t) = tuples.into_iter().find(|t| t.id == needle || t.payload.get("id").and_then(Value::as_str) == Some(needle)) {
        let mut payload = t.payload;
        if let Some(obj) = payload.as_object_mut() {
            for k in ["name", "schedule", "prompt", "enabled"] {
                if let Some(v) = body.get(k)
                    && !v.is_null()
                {
                    obj.insert(k.to_owned(), v.clone());
                }
            }
        }
        let _ = web_api::upsert_tuple(&ctx.state.store, "cron_jobs", "jobs", t.id, payload.clone()).await;
        json_response(StatusCode::OK, &payload)
    } else {
        json_response(StatusCode::NOT_FOUND, &json!({ "error": "cron job not found" }))
    }
}

async fn handle_cron_run(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let needle = body.get("needle").or_else(|| body.get("id")).and_then(Value::as_str).unwrap_or("");
    let run_id = format!("cronrun-{}", Uuid::new_v4());
    let entry = json!({
        "id": run_id,
        "jobId": needle,
        "status": "triggered",
        "ts_ms": now_ms(),
    });
    let _ = web_api::upsert_tuple(&ctx.state.store, "cron_history", "history", run_id, entry.clone()).await;
    json_response(StatusCode::OK, &entry)
}

async fn handle_bot_update(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("botId").or_else(|| body.get("id")).and_then(Value::as_str).unwrap_or("");
    let tuples = ctx.state.store.query_tuples("bots", None, now_ms()).await.unwrap_or_default();
    if let Some(t) = tuples.into_iter().find(|t| t.id == id || t.payload.get("id").and_then(Value::as_str) == Some(id)) {
        let mut payload = t.payload;
        if let Some(obj) = payload.as_object_mut() {
            for k in ["name", "role", "soul", "state", "activity"] {
                if let Some(v) = body.get(k)
                    && !v.is_null()
                {
                    obj.insert(k.to_owned(), v.clone());
                }
            }
        }
        let _ = web_api::upsert_tuple(&ctx.state.store, "bots", "bots", t.id, payload.clone()).await;
        json_response(StatusCode::OK, &payload)
    } else {
        json_response(StatusCode::NOT_FOUND, &json!({ "error": "bot not found" }))
    }
}

async fn handle_hive_remove_member(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let member = body.get("member").and_then(Value::as_str).unwrap_or("");
    let tuples = ctx.state.store.query_tuples("hives", None, now_ms()).await.unwrap_or_default();
    if let Some(t) = tuples.into_iter().find(|t| t.id == format!("hive-{name}") || t.payload.get("name").and_then(Value::as_str) == Some(name)) {
        let mut payload = t.payload;
        if let Some(arr) = payload.get_mut("members").and_then(Value::as_array_mut) {
            arr.retain(|m| m.as_str() != Some(member));
        }
        let _ = web_api::upsert_tuple(&ctx.state.store, "hives", "hives", t.id, payload.clone()).await;
        json_response(StatusCode::OK, &payload)
    } else {
        json_response(StatusCode::NOT_FOUND, &json!({ "error": "hive not found" }))
    }
}

async fn handle_session_meta(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let sid = body.get("sessionId").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if sid.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "sessionId required" }));
    }
    let id = format!("smeta-{sid}");
    let existing = ctx.state.store.query_tuples("session_meta", None, now_ms()).await.unwrap_or_default()
        .into_iter()
        .find(|t| t.id == id)
        .map(|t| t.payload)
        .unwrap_or_else(|| json!({ "sessionId": sid }));
    let mut obj = existing.as_object().cloned().unwrap_or_default();
    for k in ["title", "archived"] {
        if let Some(v) = body.get(k)
            && !v.is_null()
        {
            obj.insert(k.to_owned(), v.clone());
        }
    }
    let payload = Value::Object(obj);
    let _ = web_api::upsert_tuple(&ctx.state.store, "session_meta", "meta", id, payload.clone()).await;
    json_response(StatusCode::OK, &payload)
}

async fn handle_sessions_archived(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if let Some(r) = require_owner_resp(is_owner) {
        return r;
    }
    let tuples = ctx.state.store.query_tuples("session_meta", None, now_ms()).await.unwrap_or_default();
    let archived: Vec<Value> = tuples
        .into_iter()
        .map(|t| t.payload)
        .filter(|p| p.get("archived").and_then(Value::as_bool) == Some(true))
        .map(|p| {
            let sid = p.get("sessionId").and_then(Value::as_str).unwrap_or("");
            json!({
                "id": sid,
                "title": p.get("title").and_then(Value::as_str).unwrap_or(sid),
            })
        })
        .collect();
    json_response(StatusCode::OK, &json!({ "sessions": archived }))
}

async fn handle_artifacts_list(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let mut out = Vec::new();
    let root = &ctx.state.workspace_root;
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    if let Ok(mut rd) = tokio::fs::read_dir(root).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            if out.len() >= 200 {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            if meta.is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(&canon_root)
                    .unwrap_or(&entry.path())
                    .to_string_lossy()
                    .into_owned();
                let ext = entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let kind = if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg") {
                    "image"
                } else {
                    "file"
                };
                out.push(json!({
                    "name": name,
                    "path": rel,
                    "kind": kind,
                    "size": meta.len(),
                }));
            }
        }
    }
    json_response(StatusCode::OK, &json!({ "artifacts": out }))
}

async fn handle_memory_save(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let key = body.get("key").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if key.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "memory key is required" }));
    }
    let scope = body.get("scope").and_then(Value::as_str).unwrap_or("user");
    let value = body.get("value").and_then(Value::as_str).unwrap_or("");
    let id = format!("mem-{key}");
    let payload = json!({
        "id": id,
        "key": key,
        "scope": scope,
        "value": value,
        "updated_ms": now_ms(),
    });
    match put_space_tuple(&ctx.state.store, "memory", "memory", id, payload.clone()).await {
        Ok(()) => json_response(StatusCode::OK, &payload),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn handle_memory_delete(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let key = body.get("key").and_then(Value::as_str).unwrap_or("").trim();
    let id = if key.starts_with("mem-") {
        key.to_owned()
    } else {
        format!("mem-{key}")
    };
    let _ = ctx.state.store.delete_tuple(&id).await;
    let _ = ctx.state.store.delete_tuple(key).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_task_complete(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if id.is_empty() {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "task id required" }));
    }
    let payload = json!({ "id": id, "status": "completed", "completed": true, "updated_ms": now_ms() });
    match put_space_tuple(&ctx.state.store, "tasks", "tasks", id, payload).await {
        Ok(()) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn handle_cron_create(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = format!("cron-{}", Uuid::new_v4());
    let name = body.get("name").and_then(Value::as_str).unwrap_or("Scheduled job");
    let schedule = body.get("schedule").and_then(Value::as_str).unwrap_or("0 9 * * *");
    let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let payload = json!({
        "id": id,
        "name": name,
        "schedule": schedule,
        "prompt": prompt,
        "enabled": enabled,
        "created_ms": now_ms(),
    });
    match put_space_tuple(&ctx.state.store, "cron_jobs", "jobs", id, payload.clone()).await {
        Ok(()) => json_response(StatusCode::OK, &payload),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn handle_cron_toggle(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    if let Ok(tuples) = ctx.state.store.query_tuples("cron_jobs", None, now_ms()).await
        && let Some(t) = tuples.into_iter().find(|t| t.id == id || t.payload.get("id").and_then(Value::as_str) == Some(id.as_str()))
    {
        let mut payload = t.payload;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("enabled".to_owned(), Value::Bool(enabled));
        }
        let _ = put_space_tuple(&ctx.state.store, "cron_jobs", "jobs", t.id, payload).await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_cron_delete(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
    let _ = ctx.state.store.delete_tuple(id).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_bot_create(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("Bot").trim();
    let role = body.get("role").and_then(Value::as_str).unwrap_or("assistant");
    let id = format!("bot-{}", Uuid::new_v4());
    let payload = json!({
        "id": id,
        "name": name,
        "role": role,
        "activity": "standby",
        "active": false,
    });
    match put_space_tuple(&ctx.state.store, "bots", "bots", id, payload.clone()).await {
        Ok(()) => json_response(StatusCode::OK, &payload),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn handle_bot_delete(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("botId").or_else(|| body.get("id")).and_then(Value::as_str).unwrap_or("").trim();
    let _ = ctx.state.store.delete_tuple(id).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_hive_create(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("hive").trim();
    let id = format!("hive-{name}");
    let payload = json!({
        "id": id,
        "name": name,
        "members": body.get("members").cloned().unwrap_or_else(|| json!([])),
        "active": false,
    });
    match put_space_tuple(&ctx.state.store, "hives", "hives", id, payload.clone()).await {
        Ok(()) => json_response(StatusCode::OK, &payload),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn handle_hive_delete(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let name = body.get("name").or_else(|| body.get("id")).and_then(Value::as_str).unwrap_or("").trim();
    let _ = ctx.state.store.delete_tuple(&format!("hive-{name}")).await;
    let _ = ctx.state.store.delete_tuple(name).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_approval_rule_add(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = format!("rule-{}", Uuid::new_v4());
    let payload = json!({
        "id": id,
        "verb": body.get("verb").and_then(Value::as_str).unwrap_or("*"),
        "resource": body.get("resource").and_then(Value::as_str).unwrap_or("*"),
        "created_ms": now_ms(),
    });
    match put_space_tuple(&ctx.state.store, "approval_rules", "rules", id, payload.clone()).await {
        Ok(()) => json_response(StatusCode::OK, &payload),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn handle_approval_rule_remove(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let body = match read_json_body_owner(req, is_owner).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
    let _ = ctx.state.store.delete_tuple(id).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn handle_inbox_get(ctx: &ServerContext, is_owner: bool) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let inbox = ctx.state.agent_inbox.read().await;
    let untold = inbox.untold_news();
    let total = inbox.items().len();
    json_response(
        StatusCode::OK,
        &json!({
            "untold": untold,
            "total": total,
        }),
    )
}

#[derive(Debug, Deserialize)]
struct InboxAckRequest {
    ids: Vec<String>,
}

async fn handle_inbox_ack(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let body = match read_json_body::<InboxAckRequest>(req, ctx.state.config.max_body_bytes).await {
        Ok(body) => body,
        Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
    };
    let mut inbox = ctx.state.agent_inbox.write().await;
    let id_refs: Vec<&str> = body.ids.iter().map(String::as_str).collect();
    inbox.mark_told(&id_refs);
    let remaining = inbox.untold_news().len();
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "acked": body.ids.len(),
            "untold_remaining": remaining,
        }),
    )
}

async fn handle_tuple_space(
    ctx: &ServerContext,
    is_owner: bool,
    space: &str,
    response_key: &str,
    exclude_deleted: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    match ctx.state.store.query_tuples(space, None, now_ms()).await {
        Ok(tuples) => {
            let items: Vec<Value> = tuples
                .into_iter()
                .map(|t| t.payload)
                .filter(|payload| {
                    !exclude_deleted
                        || payload.get("deleted").and_then(Value::as_bool) != Some(true)
                })
                .collect();
            let mut body = serde_json::Map::new();
            body.insert(response_key.to_owned(), Value::Array(items));
            json_response(StatusCode::OK, &Value::Object(body))
        }
        Err(err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": err.to_string() }),
        ),
    }
}

fn handle_health(ctx: &ServerContext) -> Response<GatewayBody> {
    let belief_version = ctx.state.belief.load().version;
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "belief_version": belief_version,
        }),
    )
}

async fn handle_submit(req: Request<Incoming>, ctx: &ServerContext) -> Response<GatewayBody> {
    let mut body = match read_json_body::<Submission>(req, ctx.state.config.max_body_bytes).await {
        Ok(sub) => sub,
        Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
    };

    // The generic surface never resolves approvals/awakeables and never shuts
    // the coordinator down; those need the owner endpoint below.
    if matches!(
        body.op,
        Op::Approve { .. } | Op::ResolveAwakeable { .. } | Op::AnswerAskUser { .. } | Op::Shutdown
    ) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "control operation requires POST /v2/approvals/resolve" }),
        );
    }
    // The gateway is not a lease issuer: a client-supplied lease is dropped so
    // the coordinator default (or a server-minted channel lease) applies.
    body.lease = None;

    let id = body.id.clone();
    let session_id = body.session_id.clone();
    let epoch = body.epoch;

    if ctx.state.submit_tx.send(body).await.is_err() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "submission channel closed" }),
        );
    }

    json_response(
        StatusCode::ACCEPTED,
        &json!({
            "accepted": true,
            "id": id,
            "session_id": session_id,
            "epoch": epoch,
        }),
    )
}

/// Owner-only resolution of approvals, awakeables, and ask-user answers.
/// Bearer-configured deployments only: unauthenticated loopback mode can
/// submit prompts but can never settle trust decisions for a session.
async fn handle_owner_resolve(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let mut body = match read_json_body::<Submission>(req, ctx.state.config.max_body_bytes).await {
        Ok(sub) => sub,
        Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
    };
    if !matches!(
        body.op,
        Op::Approve { .. } | Op::ResolveAwakeable { .. } | Op::AnswerAskUser { .. }
    ) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "only approve/resolve operations are accepted here" }),
        );
    }
    body.lease = None;
    let id = body.id.clone();
    let session_id = body.session_id.clone();
    let epoch = body.epoch;
    if ctx.state.submit_tx.send(body).await.is_err() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "submission channel closed" }),
        );
    }
    json_response(
        StatusCode::ACCEPTED,
        &json!({
            "accepted": true,
            "id": id,
            "session_id": session_id,
            "epoch": epoch,
        }),
    )
}

fn handle_events(
    query: Option<&str>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    let session_filter = query.and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            if percent_decode_query(k) != "session_id" {
                return None;
            }
            let decoded = percent_decode_query(v);
            (!decoded.is_empty()).then_some(decoded)
        })
    });

    if session_filter.is_none() && !is_owner {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "session_id query parameter required" }),
        );
    }

    let rx = ctx.state.bus.subscribe();
    let body = SseEventBody::new(rx, ctx.cancel.clone(), session_filter, !is_owner).boxed_unsync();

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(body)
        .unwrap_or_else(|_| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "failed to build sse response" }),
            )
        })
}

fn handle_agent_card() -> Response<GatewayBody> {
    json_response(
        StatusCode::OK,
        &json!({
            "name": "vikram",
            "description": "Vikram durable System 1/System 2 agent runtime",
            "version": env!("CARGO_PKG_VERSION"),
            "capabilities": {
                "streaming": true,
                "pushNotifications": false,
                "stateTransitionHistory": true,
            },
            "endpoints": {
                "a2a": "/a2a",
                "mcp": "/mcp",
                "events": "/v2/events",
                "submit": "/v2/submit",
                "approvals": "/v2/approvals/resolve",
                "health": "/health",
            }
        }),
    )
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

async fn handle_a2a(req: Request<Incoming>, ctx: &ServerContext) -> Response<GatewayBody> {
    let rpc = match read_jsonrpc_request(req, ctx.state.config.max_body_bytes).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    let id = rpc.id.unwrap_or(Value::Null);
    if rpc.jsonrpc.as_deref() != Some("2.0") {
        return jsonrpc_error(id, -32600, "invalid request: jsonrpc must be \"2.0\"");
    }

    match rpc.method.as_str() {
        "message/send" | "tasks/send" => handle_a2a_send(id, &rpc.params, ctx).await,
        "tasks/get" => handle_a2a_get(id, &rpc.params, ctx).await,
        "tasks/list" => handle_a2a_list(id, &rpc.params, ctx).await,
        "tasks/cancel" => handle_a2a_cancel(id, &rpc.params, ctx).await,
        other => jsonrpc_error(id, -32601, &format!("method not found: {other}")),
    }
}

fn is_terminal_a2a_state(state: A2aTaskState) -> bool {
    matches!(
        state,
        A2aTaskState::Completed | A2aTaskState::Canceled | A2aTaskState::Failed
    )
}

async fn run_a2a_event_tracker(
    mut rx: broadcast::Receiver<Event>,
    a2a_tasks: Arc<Mutex<HashMap<String, A2aTaskStatus>>>,
    cancel: CancellationToken,
) {
    loop {
        let recv_res = tokio::select! {
            _ = cancel.cancelled() => break,
            res = rx.recv() => res,
        };

        let event = match recv_res {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(skipped, "A2A event tracker lagged behind EventBus");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };

        let mut tasks = a2a_tasks.lock().await;
        let ts = now_ms();
        for task in tasks.values_mut() {
            if task.session_id != event.session_id || is_terminal_a2a_state(task.state) {
                continue;
            }
            match &event.msg {
                EventMsg::TurnStarted | EventMsg::StepStarted { .. } => {
                    if task.state == A2aTaskState::Submitted {
                        task.state = A2aTaskState::Working;
                        task.message = Some("task working".to_owned());
                        task.updated_ms = ts;
                    }
                }
                EventMsg::TurnFinished { outcome, .. } => {
                    let (next_state, msg) = match outcome {
                        TurnOutcome::Completed => {
                            (A2aTaskState::Completed, "task completed".to_owned())
                        }
                        TurnOutcome::Cancelled => {
                            (A2aTaskState::Canceled, "task canceled".to_owned())
                        }
                        TurnOutcome::BudgetExhausted { reason } => {
                            (A2aTaskState::Failed, format!("budget exhausted: {reason}"))
                        }
                        TurnOutcome::Refused => (A2aTaskState::Failed, "task refused".to_owned()),
                        TurnOutcome::Failed { error } => (A2aTaskState::Failed, error.clone()),
                    };
                    task.state = next_state;
                    task.message = Some(msg);
                    task.updated_ms = ts;
                }
                _ => {}
            }
        }
    }
}

async fn handle_a2a_send(id: Value, params: &Value, ctx: &ServerContext) -> Response<GatewayBody> {
    let task_id = params
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("a2a-{}", Uuid::new_v4()));
    let session_id = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .or_else(|| params.get("contextId"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| task_id.clone());

    let Some(text) = extract_a2a_text(params) else {
        return jsonrpc_error(
            id,
            -32602,
            "missing text in params.message.parts or params.text",
        );
    };

    let sub = Submission {
        id: format!("sub-{}", Uuid::new_v4()),
        session_id: session_id.clone(),
        epoch: 0,
        lease: None,
        op: Op::UserPrompt {
            text,
            delivery: DeliveryMode::Queue,
        },
    };

    if ctx.state.submit_tx.send(sub).await.is_err() {
        return jsonrpc_error(id, -32000, "submission channel closed");
    }

    let ts = now_ms();
    let status = A2aTaskStatus {
        task_id: task_id.clone(),
        session_id: session_id.clone(),
        state: A2aTaskState::Submitted,
        message: Some("task submitted".to_owned()),
        created_ms: ts,
        updated_ms: ts,
    };

    {
        let mut tasks = ctx.state.a2a_tasks.lock().await;
        tasks.insert(task_id.clone(), status.clone());
    }

    jsonrpc_result(id, a2a_task_payload(&status))
}

async fn handle_a2a_get(id: Value, params: &Value, ctx: &ServerContext) -> Response<GatewayBody> {
    let Some(task_id) = params
        .get("id")
        .or_else(|| params.get("task_id"))
        .and_then(|v| v.as_str())
    else {
        return jsonrpc_error(id, -32602, "missing string field `id`");
    };

    let tasks = ctx.state.a2a_tasks.lock().await;
    let Some(status) = tasks.get(task_id) else {
        return jsonrpc_error(id, -32004, &format!("task `{task_id}` not found"));
    };

    jsonrpc_result(id, a2a_task_payload(status))
}

async fn handle_a2a_list(id: Value, params: &Value, ctx: &ServerContext) -> Response<GatewayBody> {
    let session_filter = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(|v| v.as_str());

    let tasks = ctx.state.a2a_tasks.lock().await;
    let mut matching: Vec<&A2aTaskStatus> = tasks
        .values()
        .filter(|t| session_filter.is_none_or(|s| t.session_id == s))
        .collect();
    matching.sort_by(|a, b| {
        a.created_ms
            .cmp(&b.created_ms)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });

    let payload: Vec<Value> = matching.into_iter().map(a2a_task_payload).collect();
    jsonrpc_result(id, json!({ "tasks": payload }))
}

async fn handle_a2a_cancel(
    id: Value,
    params: &Value,
    ctx: &ServerContext,
) -> Response<GatewayBody> {
    let Some(task_id) = params
        .get("id")
        .or_else(|| params.get("task_id"))
        .and_then(|v| v.as_str())
    else {
        return jsonrpc_error(id, -32602, "missing string field `id`");
    };

    let session_id = {
        let tasks = ctx.state.a2a_tasks.lock().await;
        let Some(existing) = tasks.get(task_id) else {
            return jsonrpc_error(id, -32004, &format!("task `{task_id}` not found"));
        };
        if is_terminal_a2a_state(existing.state) {
            return jsonrpc_error(
                id,
                -32002,
                &format!("task `{task_id}` is already in terminal state"),
            );
        }
        existing.session_id.clone()
    };

    let sub = Submission {
        id: format!("sub-{}", Uuid::new_v4()),
        session_id,
        epoch: 0,
        lease: None,
        op: Op::Interrupt,
    };
    if ctx.state.submit_tx.send(sub).await.is_err() {
        return jsonrpc_error(id, -32000, "submission channel closed");
    }

    let updated = {
        let mut tasks = ctx.state.a2a_tasks.lock().await;
        let Some(task) = tasks.get_mut(task_id) else {
            return jsonrpc_error(id, -32004, &format!("task `{task_id}` not found"));
        };
        if is_terminal_a2a_state(task.state) {
            return jsonrpc_error(
                id,
                -32002,
                &format!("task `{task_id}` is already in terminal state"),
            );
        }
        task.state = A2aTaskState::Canceled;
        task.message = Some("task canceled".to_owned());
        task.updated_ms = now_ms();
        task.clone()
    };

    jsonrpc_result(id, a2a_task_payload(&updated))
}

fn a2a_task_payload(task: &A2aTaskStatus) -> Value {
    json!({
        "id": task.task_id,
        "sessionId": task.session_id,
        "status": {
            "state": task.state,
            "message": task.message,
        },
        "task": task,
    })
}

fn extract_a2a_text(params: &Value) -> Option<String> {
    if let Some(msg) = params.get("message") {
        if let Some(parts) = msg.get("parts").and_then(|p| p.as_array()) {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
                .collect();
            if !texts.is_empty() {
                return Some(texts.join("\n"));
            }
        }
        if let Some(text) = msg.get("text").and_then(|t| t.as_str()) {
            return Some(text.to_owned());
        }
    }
    params
        .get("text")
        .and_then(|t| t.as_str())
        .map(str::to_owned)
}

async fn handle_mcp(req: Request<Incoming>, ctx: &ServerContext) -> Response<GatewayBody> {
    let rpc = match read_jsonrpc_request(req, ctx.state.config.max_body_bytes).await {
        Ok(r) => r,
        Err(resp) => return *resp,
    };

    let is_notification = rpc.id.is_none();
    let id = rpc.id.unwrap_or(Value::Null);
    if rpc.jsonrpc.as_deref() != Some("2.0") {
        return jsonrpc_error(id, -32600, "invalid request: jsonrpc must be \"2.0\"");
    }

    let base_lease = ctx
        .state
        .mcp_lease
        .as_ref()
        .unwrap_or(&ctx.state.root_lease);

    match rpc.method.as_str() {
        "initialize" => jsonrpc_result(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {
                    "tools": { "listChanged": false },
                },
                "serverInfo": {
                    "name": "vikram-gateway-v2",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        ),
        "notifications/initialized" => {
            if is_notification {
                empty_response(StatusCode::ACCEPTED)
            } else {
                jsonrpc_result(id, Value::Null)
            }
        }
        "tools/list" => {
            let tools: Vec<Value> = ctx
                .state
                .registry
                .active_tool_specs()
                .into_iter()
                .filter(|spec| base_lease.allows_tool(&spec.name))
                .map(|spec| {
                    json!({
                        "name": spec.name,
                        "description": spec.description,
                        "inputSchema": spec.input_schema,
                    })
                })
                .collect();
            jsonrpc_result(id, json!({ "tools": tools }))
        }
        "tools/call" => handle_mcp_tool_call(id, &rpc.params, ctx).await,
        other => jsonrpc_error(id, -32601, &format!("method not found: {other}")),
    }
}

async fn handle_mcp_tool_call(
    id: Value,
    params: &Value,
    ctx: &ServerContext,
) -> Response<GatewayBody> {
    let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
        return jsonrpc_error(id, -32602, "missing string field `name`");
    };

    let base_lease = ctx
        .state
        .mcp_lease
        .as_ref()
        .unwrap_or(&ctx.state.root_lease);

    if base_lease.is_expired(now_ms()) {
        return jsonrpc_error(id, -32003, "capability lease expired");
    }
    if !base_lease.allows_tool(tool_name) {
        return jsonrpc_error(
            id,
            -32003,
            &format!("tool `{tool_name}` denied by capability lease"),
        );
    }

    let Some(tool) = ctx.state.registry.get(tool_name) else {
        return jsonrpc_error(id, -32602, &format!("unknown tool `{tool_name}`"));
    };

    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let is_default_read_only = ctx.state.mcp_lease.is_none();
    if is_default_read_only && tool.effect_class(&arguments) == ToolEffectClass::Mutating {
        return jsonrpc_error(
            id,
            -32003,
            &format!("mutating tool `{tool_name}` denied under read-only MCP lease"),
        );
    }

    let scoped_tools = HashSet::from([tool_name.to_owned()]);
    let req_roots: Option<&[PathBuf]> = if is_default_read_only {
        Some(&[])
    } else {
        None
    };
    let req_network = if is_default_read_only {
        false
    } else {
        base_lease.allow_network
    };
    let attenuated_lease = match base_lease.narrow(
        Some(&scoped_tools),
        req_roots,
        req_network,
        base_lease.expires_at_ms,
        0,
    ) {
        Ok(lease) => lease,
        Err(err) => return jsonrpc_error(id, -32003, &err.to_string()),
    };

    let session_id = params
        .get("_meta")
        .and_then(|m| m.get("session_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("mcp-default")
        .to_owned();

    let tool_ctx = ToolContext {
        session_id,
        step_seq: 0,
        workspace_root: ctx.state.workspace_root.clone(),
        cancel: ctx.cancel.child_token(),
        store: ctx.state.store.clone(),
        locks: ctx.locks.clone(),
        stamps: ctx.stamps.clone(),
        lease: attenuated_lease,
        pre_approved: false,
    };

    match tool.execute(arguments, tool_ctx).await {
        Ok(output) => jsonrpc_result(
            id,
            json!({
                "content": [
                    { "type": "text", "text": output.text }
                ],
                "isError": output.is_error,
            }),
        ),
        Err(ToolError::CapabilityDenied(msg)) => jsonrpc_error(id, -32003, &msg),
        Err(ToolError::InvalidArguments(msg)) => jsonrpc_error(id, -32602, &msg),
        Err(err) => jsonrpc_result(
            id,
            json!({
                "content": [
                    { "type": "text", "text": err.to_string() }
                ],
                "isError": true,
            }),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct NodeRegisterRequest {
    node_id: String,
    pubkey_b64: String,
}

#[derive(Debug, Deserialize)]
struct NodeChallengeRequest {
    node_id: String,
}

#[derive(Debug, Deserialize)]
struct NodeVerifyRequest {
    node_id: String,
    nonce: String,
    sig_b64: String,
}

async fn handle_nodes_register(
    req: Request<Incoming>,
    ctx: &ServerContext,
) -> Response<GatewayBody> {
    let body =
        match read_json_body::<NodeRegisterRequest>(req, ctx.state.config.max_body_bytes).await {
            Ok(v) => v,
            Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
        };

    match ctx
        .state
        .node_registry
        .register_node(&body.node_id, &body.pubkey_b64)
    {
        Ok(()) => {
            let record = ctx.state.node_registry.get_node(&body.node_id);
            json_response(
                StatusCode::OK,
                &json!({
                    "registered": true,
                    "node": record,
                }),
            )
        }
        Err(GatewayError::NodeAuth(msg)) if msg.contains("already paired") => {
            json_response(StatusCode::CONFLICT, &json!({ "error": msg }))
        }
        Err(err) => json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_nodes_challenge(
    req: Request<Incoming>,
    ctx: &ServerContext,
) -> Response<GatewayBody> {
    let body =
        match read_json_body::<NodeChallengeRequest>(req, ctx.state.config.max_body_bytes).await {
            Ok(v) => v,
            Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
        };

    match ctx.state.node_registry.issue_challenge(&body.node_id) {
        Ok(nonce) => json_response(
            StatusCode::OK,
            &json!({
                "node_id": body.node_id,
                "nonce": nonce,
            }),
        ),
        Err(GatewayError::NotFound(msg)) => {
            json_response(StatusCode::NOT_FOUND, &json!({ "error": msg }))
        }
        Err(err) => json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": err.to_string() }),
        ),
    }
}

async fn handle_nodes_verify(req: Request<Incoming>, ctx: &ServerContext) -> Response<GatewayBody> {
    let body = match read_json_body::<NodeVerifyRequest>(req, ctx.state.config.max_body_bytes).await
    {
        Ok(v) => v,
        Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
    };

    if ctx
        .state
        .node_registry
        .verify_challenge(&body.node_id, &body.nonce, &body.sig_b64)
    {
        json_response(
            StatusCode::OK,
            &json!({
                "verified": true,
                "paired": true,
                "node_id": body.node_id,
            }),
        )
    } else {
        json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "verified": false,
                "paired": false,
                "error": "challenge verification failed",
            }),
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum WebhookPlatform {
    Telegram,
    Slack,
    Discord,
    Generic,
}

async fn handle_webhook(
    platform: WebhookPlatform,
    req: Request<Incoming>,
    ctx: &ServerContext,
) -> Response<GatewayBody> {
    let headers = req.headers().clone();
    let body = match read_body_bytes(req, ctx.state.config.max_body_bytes).await {
        Ok(b) => b,
        Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
    };

    let outcome = match platform {
        WebhookPlatform::Telegram => {
            verify_telegram_webhook(&headers, &body, &ctx.state.webhook_secrets)
        }
        WebhookPlatform::Slack => {
            verify_slack_webhook(&headers, &body, &ctx.state.webhook_secrets, now_ms() / 1000)
        }
        WebhookPlatform::Discord => {
            verify_discord_webhook(&headers, &body, &ctx.state.webhook_secrets)
        }
        WebhookPlatform::Generic => {
            verify_generic_webhook(&headers, &body, &ctx.state.webhook_secrets)
        }
    };

    match outcome {
        InboundWebhookOutcome::Challenge(payload) => json_response(StatusCode::OK, &payload),
        InboundWebhookOutcome::Ignored => {
            json_response(StatusCode::OK, &json!({ "ignored": true }))
        }
        InboundWebhookOutcome::Unauthorized(msg) => {
            json_response(StatusCode::UNAUTHORIZED, &json!({ "error": msg }))
        }
        InboundWebhookOutcome::BadRequest(msg) => {
            json_response(StatusCode::BAD_REQUEST, &json!({ "error": msg }))
        }
        InboundWebhookOutcome::Route(msg) => {
            route_and_submit_inbound(msg, ctx, StatusCode::OK).await
        }
    }
}

async fn handle_channels_inbound(
    req: Request<Incoming>,
    ctx: &ServerContext,
    is_owner: bool,
) -> Response<GatewayBody> {
    // A caller must never mint a channel lease by claiming a sender identity:
    // verified webhooks keep their own signed path into the same router.
    if !is_owner {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "owner bearer token required" }),
        );
    }
    let msg = match read_json_body::<InboundMessage>(req, ctx.state.config.max_body_bytes).await {
        Ok(v) => v,
        Err((status, msg)) => return json_response(status, &json!({ "error": msg })),
    };
    route_and_submit_inbound(msg, ctx, StatusCode::ACCEPTED).await
}

async fn route_and_submit_inbound(
    msg: InboundMessage,
    ctx: &ServerContext,
    success_status: StatusCode,
) -> Response<GatewayBody> {
    let role = ctx
        .state
        .channel_router
        .policy()
        .role_for(&msg.channel, &msg.sender_id);
    let (submission, lease) = match ctx
        .state
        .channel_router
        .route_inbound(msg, &ctx.state.root_lease)
    {
        Ok(pair) => pair,
        Err(GatewayError::InvalidRequest(err)) => {
            return json_response(StatusCode::BAD_REQUEST, &json!({ "error": err }));
        }
        Err(
            GatewayError::CapabilityDenied(err)
            | GatewayError::Kernel(KernelError::InvalidCapability(err)),
        ) => {
            return json_response(StatusCode::FORBIDDEN, &json!({ "error": err }));
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": err.to_string() }),
            );
        }
    };

    let id = submission.id.clone();
    let session_id = submission.session_id.clone();
    let epoch = submission.epoch;
    if ctx.state.submit_tx.send(submission).await.is_err() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "submission channel closed" }),
        );
    }

    json_response(
        success_status,
        &json!({
            "accepted": true,
            "id": id,
            "session_id": session_id,
            "epoch": epoch,
            "role": role,
            "lease_id": lease.lease_id,
            "allow_network": lease.allow_network,
            "writable_roots": lease.writable_roots,
            "allowed_tools": lease.allowed_tools,
        }),
    )
}

async fn read_body_bytes(
    req: Request<Incoming>,
    max_body_bytes: usize,
) -> std::result::Result<Bytes, (StatusCode, String)> {
    if let Some(content_len) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && content_len > max_body_bytes
    {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds maximum size".to_owned(),
        ));
    }

    let collected = Limited::new(req.into_body(), max_body_bytes)
        .collect()
        .await
        .map_err(|err| {
            if err.is::<LengthLimitError>() {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body exceeds maximum size".to_owned(),
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    format!("failed to read body: {err}"),
                )
            }
        })?
        .to_bytes();

    Ok(collected)
}

async fn read_json_body<T: serde::de::DeserializeOwned>(
    req: Request<Incoming>,
    max_body_bytes: usize,
) -> std::result::Result<T, (StatusCode, String)> {
    require_json_content_type(&req)?;
    let collected = read_body_bytes(req, max_body_bytes).await?;
    serde_json::from_slice::<T>(&collected)
        .map_err(|err| (StatusCode::BAD_REQUEST, format!("invalid json body: {err}")))
}

async fn read_jsonrpc_request(
    req: Request<Incoming>,
    max_body_bytes: usize,
) -> std::result::Result<JsonRpcRequest, Box<Response<GatewayBody>>> {
    if let Err((status, msg)) = require_json_content_type(&req) {
        return Err(Box::new(json_response(status, &json!({ "error": msg }))));
    }
    let collected = read_body_bytes(req, max_body_bytes)
        .await
        .map_err(|(status, msg)| Box::new(json_response(status, &json!({ "error": msg }))))?;

    let val: Value = serde_json::from_slice(&collected).map_err(|err| {
        Box::new(jsonrpc_error(
            Value::Null,
            -32700,
            &format!("parse error: {err}"),
        ))
    })?;

    let req_id = val.get("id").cloned().unwrap_or(Value::Null);
    serde_json::from_value::<JsonRpcRequest>(val).map_err(|err| {
        Box::new(jsonrpc_error(
            req_id,
            -32600,
            &format!("invalid request: {err}"),
        ))
    })
}

fn percent_decode_query(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn html_response(status: StatusCode, html: &'static str) -> Response<GatewayBody> {
    let body = Full::new(Bytes::from_static(html.as_bytes()))
        .map_err(|never| match never {})
        .boxed_unsync();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(body)
        .expect("valid static response headers")
}

fn bytes_response(
    status: StatusCode,
    content_type: &'static str,
    bytes: Vec<u8>,
) -> Response<GatewayBody> {
    let body = Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed_unsync();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(body)
        .expect("valid static response headers")
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<GatewayBody> {
    let bytes = serde_json::to_vec(payload)
        .unwrap_or_else(|_| br#"{"error":"serialization failed"}"#.to_vec());
    let body = Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed_unsync();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .expect("valid static response headers")
}

fn empty_response(status: StatusCode) -> Response<GatewayBody> {
    let body = Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed_unsync();
    Response::builder()
        .status(status)
        .body(body)
        .expect("valid static response status")
}

fn jsonrpc_result(id: Value, result: Value) -> Response<GatewayBody> {
    json_response(
        StatusCode::OK,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Response<GatewayBody> {
    json_response(
        StatusCode::OK,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        }),
    )
}

type SseRecvFuture = Pin<
    Box<
        dyn Future<
                Output = Option<(
                    broadcast::Receiver<Event>,
                    std::result::Result<Event, broadcast::error::RecvError>,
                )>,
            > + Send,
    >,
>;

struct SseEventBody {
    rx: Option<broadcast::Receiver<Event>>,
    cancel: CancellationToken,
    session_filter: Option<String>,
    hide_sensitive: bool,
    fut: Option<SseRecvFuture>,
}

impl SseEventBody {
    fn new(
        rx: broadcast::Receiver<Event>,
        cancel: CancellationToken,
        session_filter: Option<String>,
        hide_sensitive: bool,
    ) -> Self {
        Self {
            rx: Some(rx),
            cancel,
            session_filter,
            hide_sensitive,
            fut: None,
        }
    }
}

impl Body for SseEventBody {
    type Data = Bytes;
    type Error = GatewayError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        loop {
            if self.cancel.is_cancelled() {
                self.fut = None;
                self.rx = None;
                return Poll::Ready(None);
            }

            if self.fut.is_none() {
                let Some(mut rx) = self.rx.take() else {
                    return Poll::Ready(None);
                };
                let cancel = self.cancel.clone();
                self.fut = Some(Box::pin(async move {
                    tokio::select! {
                        _ = cancel.cancelled() => None,
                        res = rx.recv() => Some((rx, res)),
                    }
                }));
            }

            let fut = self.fut.as_mut().expect("future initialized above");
            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    self.fut = None;
                    return Poll::Ready(None);
                }
                Poll::Ready(Some((rx, recv_res))) => {
                    self.fut = None;
                    match recv_res {
                        Ok(event) => {
                            self.rx = Some(rx);
                            if let Some(filter) = &self.session_filter
                                && &event.session_id != filter
                            {
                                continue;
                            }
                            if self.hide_sensitive
                                && matches!(
                                    &event.msg,
                                    EventMsg::AwakeableSuspended { .. }
                                        | EventMsg::AwakeableResolved { .. }
                                        | EventMsg::ApprovalRequested { .. }
                                        | EventMsg::AskUserRequested { .. }
                                )
                            {
                                continue;
                            }
                            let json = serde_json::to_string(&event)?;
                            let frame = Bytes::from(format!("data: {json}\n\n"));
                            return Poll::Ready(Some(Ok(Frame::data(frame))));
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            self.rx = Some(rx);
                            warn!(skipped, "SSE subscriber lagged behind EventBus");
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Poll::Ready(None);
                        }
                    }
                }
            }
        }
    }
}
