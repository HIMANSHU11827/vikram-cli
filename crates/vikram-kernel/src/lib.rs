//! `vikram-kernel`: durable WAL-backed execution substrate, event bus, belief state, and
//! capability attenuation for the Vikram runtime.

pub mod belief;
pub mod bus;
pub mod capability;
pub mod command_template;
pub mod pricing;
pub mod protocol;
pub mod redact;
pub mod store;

pub use belief::{
    BeliefSnapshot, MAX_RECENT_OUTCOMES, OutcomeSummary, PendingAwakeable, SessionBelief,
    SessionState, SharedBeliefStore,
};
pub use bus::EventBus;
pub use capability::{CapabilityLease, ToolReceipt};
pub use command_template::{
    CommandModelSelection, expand_command_template, has_shell_interpolation,
    parse_command_arguments,
};
pub use pricing::{TokenPrice, estimate_cost_usd, parse_pricing_map};
pub use protocol::{
    ActivityState, ApprovalDecision, DeliveryMode, EntityActivityEvent, EntityType, Event,
    EventMsg, ImageAttachment, Op, RegistryChangeKind, Submission, TokenUsage, TurnOutcome,
    activity_for_tool, classify_session_entity,
};
pub use redact::{redact_json_value, redact_secrets};
pub use store::{
    AwakeableRecord, BlackboardTuple, InboxItem, KernelStore, LcmNodeRecord, SessionSummary,
    TaskRecord, TranscriptEntry, TranscriptEntryKind,
};
pub use vikram_contracts::journal::{EffectEntry, EffectRegistration, EffectState};

use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KernelError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("kernel store actor has shut down")]
    StoreClosed,

    #[error("invalid capability: {0}")]
    InvalidCapability(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid state: {0}")]
    InvalidState(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error(transparent)]
    Contract(#[from] vikram_contracts::VikramError),
}

pub type Result<T> = std::result::Result<T, KernelError>;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
