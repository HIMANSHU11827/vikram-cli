//! `vikram-hive`: Unified 3-tier multi-agent engine built on `vikram-loop`:
//! 1. Ephemeral **Subagents** (`subagent`)
//! 2. Permanent, reusable specialist **Bots** (`bot`)
//! 3. Collaborative **Hives** (`hive`) coordinated with a dependency DAG (`dag`),
//!    TTL-backed path leases (`leases`), isolated `git worktree` checkouts (`worktree`),
//!    serialized verification-gated merges (`integrator`), and read-only adversarial review (`verifier`).

pub mod actor;
pub mod bot;
pub mod dag;
pub mod hive;
pub mod inbox;
pub mod integrator;
pub mod leases;
pub mod process;
pub mod read_cache;
pub mod subagent;
pub mod verifier;
pub mod worktree;

use std::path::PathBuf;
use thiserror::Error;

pub(crate) const NEVER_EXPIRES_MS: u64 = i64::MAX as u64;

/// Errors returned by `vikram-hive`.
#[derive(Debug, Error)]
pub enum HiveError {
    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),

    #[error("loop error: {0}")]
    Loop(#[from] vikram_loop::LoopError),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("cycle detected in task graph: {0}")]
    CycleDetected(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("path lease conflict on `{}` held by `{holder}` until {expires_ms}ms", path.display())]
    LeaseConflict {
        path: PathBuf,
        holder: String,
        expires_ms: u64,
    },

    #[error("git command `{command}` failed: {stderr}")]
    Git { command: String, stderr: String },

    #[error("sandbox refused `{command}`: {reason}")]
    SandboxRefused { command: String, reason: String },

    #[error("merge conflict on branch `{branch}`: {detail}")]
    MergeConflict { branch: String, detail: String },

    #[error("workspace verification failed for branch `{branch}`: {reason}")]
    VerificationFailed { branch: String, reason: String },

    #[error("dirty workspace: {0}")]
    DirtyWorkspace(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("operation cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, HiveError>;

pub use actor::{
    DEFAULT_DISCOVERY_TTL_MS, MISSION_DISCOVERY_SPACE, MissionActor, MissionRole, MissionSpec,
};
pub use bot::{BotDefinition, BotListTool, BotRegistry, BotRunTool, BotRunner};
pub use dag::{HiveTask, TaskGraph, TaskStatus};
pub use hive::{
    HiveDefinition, HiveMember, HiveMemberKind, HiveMessage, HiveMessageTool, HiveMissionReport,
    HiveOrchestrator, HiveRegistry, HiveStatusTool, HiveTaskReport, SubagentSpawnTool,
};
pub use inbox::{AgentInbox, AgentNewsItem, AgentNewsKind};
pub use integrator::{CommandWorkspaceCheck, MergeOutcome, SerialMergeIntegrator, WorkspaceCheck};
pub use leases::{PathLease, PathLeaseRegistry};
pub use process::{
    BoundedCommandError, BoundedCommandOutput, DEFAULT_COMMAND_TIMEOUT, MAX_COMMAND_OUTPUT_BYTES,
    run_bounded_command,
};
pub use read_cache::{BlackboardReadCache, BlackboardReadCacheStats, READ_CACHE_SPACE};
pub use subagent::{SubagentResult, SubagentRunner, SubagentSpec};
pub use verifier::{AdversarialVerifier, LoopCritic, VERIFIER_READONLY_TOOLS, Verdict};
pub use worktree::{GitWorktreeManager, WorktreeHandle};
