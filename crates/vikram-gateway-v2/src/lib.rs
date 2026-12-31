//! `vikram-gateway-v2`: protocol-first async HTTP/SSE, MCP, ACP, A2A,
//! Channel Adapter ABI, and Ed25519 Device Node Pairing edge.

pub mod acp;
pub mod adapters;
pub mod channels;
pub mod cron_gateway;
pub mod platforms;
pub mod server;
pub mod web_api;
pub mod web_ui;

pub use acp::{AcpHandler, AcpSession};
pub use adapters::{InboundWebhookOutcome, WebhookSecrets};
pub use channels::{
    ChannelAdapter, ChannelKind, ChannelPolicy, ChannelRouter, InboundMessage, NodeRecord,
    NodeRegistry, OutboundMessage, SenderRole,
};
pub use server::{
    A2aTaskState, A2aTaskStatus, GatewayAuth, GatewayConfig, GatewayHandle, GatewayServer,
    GatewayState, McpPool, PooledMcpServer,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),

    #[error("loop error: {0}")]
    Loop(#[from] vikram_loop::LoopError),

    #[error("tool error: {0}")]
    Tool(#[from] vikram_loop::ToolError),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("http error: {0}")]
    Http(#[from] http::Error),

    #[error("hyper error: {0}")]
    Hyper(#[from] hyper::Error),

    #[error("capability denied: {0}")]
    CapabilityDenied(String),

    #[error("invalid request: {0}")]
    InvalidRequest(String),

    #[error("channel send failed: {0}")]
    ChannelSendFailed(String),

    #[error("node authentication failed: {0}")]
    NodeAuth(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("authentication required: {0}")]
    AuthRequired(String),
}

pub type Result<T> = std::result::Result<T, GatewayError>;
