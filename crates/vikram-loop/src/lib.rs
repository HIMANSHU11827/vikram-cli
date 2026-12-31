//! `vikram-loop`: System 2 durable agent execution engine with streaming tool execution,
//! prompt-cache prefix guard, lossless context management, and scoped coordination.

pub(crate) mod approval_broker;
pub mod ask_user;
pub mod context;
pub mod coordinator;
pub mod decider;
pub mod goal;
pub mod intent;
pub mod locks;
pub mod lookahead;
pub mod permissions;
pub use permissions::{
    PermissionLayers, PermissionPolicy, PermissionPosture, PermissionRule, RuleEffect,
    SavedPermissionStore,
};
pub mod policy;
pub mod provider;
pub mod roamies_route;
pub mod schema;
pub mod stall;
pub mod step;
pub mod streaming_executor;
pub mod tool;
pub mod turn;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoopError {
    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),

    #[error("provider error: {0}")]
    Provider(#[from] provider::ProviderError),

    #[error("tool error: {0}")]
    Tool(#[from] tool::ToolError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("turn cancelled")]
    Cancelled,

    #[error("turn timeout: {0}")]
    Timeout(String),

    #[error("invalid state: {0}")]
    InvalidState(String),

    #[error("coordinator shut down")]
    CoordinatorClosed,
}

pub use ask_user::{AskUserTool, PendingQuestionRegistry};
pub use context::{
    CacheBreak, ContextAssembler, DeterministicSummarizer, LcmManager, PromptCacheGuard,
    Summarizer, VolatileContext, load_instruction_ladder,
};
pub use coordinator::{CoordinatorConfig, SessionCoordinator};
pub use decider::{
    DecisionAnswer, DecisionContext, DecisionQuestion, DecisionQuestionKind, FastDecider,
    LocalHeuristicDecider, ProviderBackedDecider,
};
pub use intent::{
    IntentAssessment, TaskClass, classify_intent, classify_intent_for, classify_task,
};
pub use locks::{FileStamp, FileStampTracker, PathLockTable};
pub use lookahead::{
    AnomalyKind, LookaheadStep, LookaheadVerdict, OutputAnomaly, classify_output_anomalies,
    evaluate_two_step_branch,
};
pub use policy::{
    ClaimGuardOutcome, CompletionCritic, CriticRequest, CriticVerdict, GoalCheckRunner,
    HookDecision, LoopHook, StopChain, StopDecision, StopGate, StuckDetector, StuckShape,
    StuckSignal, TurnPolicyConfig, TurnPolicyState, VerifyResult, VerifyRunner, admits_failure,
    check_claim_vs_execution, claims_action, is_question_prompt,
};
pub use provider::{
    ChatMessage, CompletionRequest, ImageAttachment, Provider, ProviderError, ProviderEvent,
    ProviderStream, ReasoningMode, RequestOptions, Role, ScriptedItem, ScriptedProvider,
    ScriptedResponse, StopReason, ToolCall, ToolChoice, ToolSpec, fork_cache_aligned_prefix,
    sanitize_companion_transcript, transcript_without_images,
};
pub use schema::validate as validate_json_schema;
pub use stall::{StallMonitor, StallReason, TurnTelemetry};
pub use step::{
    StepOutcome, StepParams, StepPermissionConfig, run_step, run_step_with_options,
    run_step_with_options_and_permissions,
};
pub use streaming_executor::{DEFAULT_MAX_CONCURRENCY, ExecutedToolResult, StreamingToolExecutor};
pub use tool::{
    LcmDescribeTool, LcmExpandTool, LcmGrepTool, SessionApprovals, Tool, ToolContext,
    ToolEffectClass, ToolError, ToolOutput, ToolRegistry, ToolRegistryEdit, ToolSnapshot,
    ToolSnapshotPolicy, ToolSource, ToolsSearchTool,
};
pub use turn::{
    StepTransition, TurnContext, TurnResult, TurnState, run_turn, run_turn_with_approvals,
};
