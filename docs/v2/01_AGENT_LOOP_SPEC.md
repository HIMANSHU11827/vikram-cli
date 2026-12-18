# VIKRAM-OS v2: Phase 1 Agent Loop & Kernel Specification

> **Status:** **Historical target specification** (written before implementation). The
> pseudocode below keeps the original design rationale; names and shapes differ from the
> as-built code. The authoritative description of what exists today is
> [`00_ARCHITECTURE_A_TO_Z.md`](00_ARCHITECTURE_A_TO_Z.md); the index of all v2 docs is
> [`README.md`](README.md).  
> **Target Rust Edition / Toolchain:** Edition `2024`, `rust-version = "1.89"` (aligned with root `Cargo.toml`)  
> **Workspace Dependencies:** `arc-swap = "1.9"`, `tokio-util = "0.7"`, `sha2 = "0.11"`, `uuid = "1"` (`v4`), `tracing = "0.1"`, `rusqlite = "0.41"`, `tokio = "1.54"`

---

## 0. As-built mapping (target name → real code)

| Target spec concept | As-built symbol / file |
|---|---|
| `ProviderRequest` / `ProviderBlock` | `CompletionRequest` (`vikram-loop/src/provider.rs`: `session_id`, `prefix`, `transcript`, `volatile_suffix`, `tools`, `max_output_tokens`, `reasoning`) |
| `Provider::stream` returning a channel | `Provider::stream(req, cancel) -> Result<ProviderStream, ProviderError>` with an owned `ProviderStreamHandle` (`provider.rs`, doc 20) |
| `Tool` trait (`descriptor`, `concurrency_class`, `resource_keys`, `required_capability`, `execute`) | `Tool` trait (`name`, `description`, `input_schema`, `effect_class`, `execute`) + `ToolEffectClass { PureRead, IdempotentDryRun, Mutating }` (`tool.rs`) |
| `ResourceLockTable` | `PathLockTable` + `FileStampTracker` (`locks.rs`) |
| `ApprovalGate` | `SessionApprovals`, `approval_broker.rs`, `permissions.rs` (7 postures + two-tier floor) |
| `RunCoordinator` / `SessionRunCoordinator` | `SessionCoordinator` (`coordinator.rs`) with `wake` doorbell and cancel token |
| `TurnPhase` / `StepTransition::{ContinueNextStep, ContinueWithNudge, CompactAndRetry, Finish}` | `run_turn_with_approvals` state machine; `StepTransition::{NextStep, RecoverOverflow, ContinueTruncated, VetoAndContinue, Terminate}` (`turn.rs`) |
| `TurnState { phase, dirty_files, verified_since_last_edit }` | `TurnState` (`turn.rs`) with `policy: TurnPolicyState` (`unverified_edits`, `recently_edited_files`, `has_verified_pass`, `task_class`, `active_plan`, `active_goal`, `veto_*`, `stuck_guidance`, `extra_notes`, `reminder_policy`, `stuck_detector`, `verification_provenance`) |
| `StopChain` four gates (`UnverifiedEditsGate`, `UnverifiedClaimGate`, `SteerPendingGate`, `AcceptGate`) | `StopChain` / `StopGate` in `policy.rs` (verification gates incl. skipped-is-a-veto, announcement/monologue/claims checks, plan-incomplete, `GoalIncomplete`, plus `LoopHook::on_stop` and optional `CompletionCritic`) |
| `StuckDetector` basic shapes | `StuckDetector` with 8 shapes + `SafetyTelemetry` (docs 15, 16) |
| `LcmManager::{fold_span, lcm_expand}` | `LcmManager` (`context.rs`) folding/deterministic excerpt summaries + `lcm.expand` / `lcm.describe` / `lcm.grep` builtins |
| Not in this spec originally | `goal.rs` durable goal contract (doc 19), `intent.rs` task classifier (doc 33), provider stream silence timeout, `model_context_window` budget (docs 21, 23), append-only transcript tables in kernel (doc 27) |
| Not implemented from this spec | `arc_swap`-backed belief exists; `ConcurrencyClass` enum does not (effect classes drive concurrency); `PASTE` speculation, background cache-warm compaction, and a process-global-free dedicated read pool are not present |

---

## 1. Hard Architectural Invariants (Non-Negotiable)

Before any code in `vikram-kernel` or `vikram-loop` merges, CI and architecture tests enforce five strict invariants:

1. **Zero `OnceLock` Process Globals:** No `static ... OnceLock<Mutex<...>>` registries for session evidence, scopes, pending attachments, plans, file locks, or extensions. Every piece of state is owned by a `SessionCoordinator` instance, the `SharedBeliefStore`, or the SQLite `KernelStore`.
2. **Zero Blocking SQLite on Tokio Workers:** All `rusqlite::Connection` access runs exclusively on a single dedicated OS writer thread (`vikram-kernel-db`) communicating over bounded `tokio::sync::mpsc` + `oneshot` reply channels (with optional dedicated read-only connection pool on `spawn_blocking` only for heavy cold queries). Async tasks never hold `Mutex<Connection>`.
3. **Zero 50ms Polling Loops:** All cancellation, inbox wakeups, approval decisions, and awakeables use `tokio_util::sync::CancellationToken`, `tokio::sync::Notify`, or `oneshot`/`watch` channels. Zero `sleep(50ms)` polling loops anywhere in `vikram-kernel` or `vikram-loop`.
4. **Usage Attached Strictly to `Finished`:** `Provider` implementations **never** expose a shared mutable `last_usage()` method. Exact `TokenUsage` is carried inline in `ProviderEvent::Finished { stop_reason, usage }`.
5. **Immutable `L0` Prefix:** `ContextAssembler` + `PromptCacheGuard` guarantee that system prompt, core tool contracts, and pinned workspace rules (`L0`) are byte-identical across turns of a session. Volatile state (`UNVERIFIED_TREE_LINE`, timestamps, GUM signals, active plan diffs) is placed **strictly after** the transcript in the suffix.

---

## 2. Crate 1: `vikram-kernel` (Durable Substrate & Contracts)

`vikram-kernel` is the zero-business-logic foundation shared by all planes.

### 2.1 `vikram-kernel/src/protocol.rs`

Defines the canonical command (`Submission` / `Op`) and event (`Event` / `EventMsg`) wire contract between clients/presence (`Plane 1`), reasoner (`Plane 2`), and gateway (`MCP`/`ACP`/`A2A`).

```rust
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type SessionId = String;
pub type TurnId = String;
pub type CallId = String;

/// How an incoming submission interacts with an active turn on the same session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// Queue behind any active turn and drain in FIFO order.
    Enqueue,
    /// Inject at the next step boundary of the currently running turn.
    Steer,
    /// Append as a follow-up prompt only if the active turn completes without error.
    FollowUp,
    /// Immediately cancel the active turn epoch and start/settle.
    Interrupt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowForSession,
    AllowPattern { pattern: String },
    Deny { reason: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub id: Uuid,
    pub session_id: SessionId,
    pub mode: DeliveryMode,
    /// Monotonic epoch expected by the caller (guards against stale Steer/Approval races).
    pub expected_epoch: Option<u64>,
    pub op: Op,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    UserInput {
        text: String,
        attachments: Vec<String>, // Artifact IDs
    },
    Steer {
        text: String,
    },
    Approval {
        call_id: CallId,
        decision: ApprovalDecision,
    },
    AwakeableResolve {
        awakeable_id: String,
        payload: serde_json::Value,
    },
    Interrupt {
        reason: String,
    },
    CompactNow {
        target_ratio: Option<f32>,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub reasoning_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Interrupted { reason: String },
    BudgetExhausted { steps_taken: u32, reason: String },
    ContextOverflow { detail: String },
    Failed { error: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub session_id: SessionId,
    pub turn_id: Option<TurnId>,
    pub epoch: u64,
    pub timestamp_ms: u64,
    pub msg: EventMsg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventMsg {
    TurnStarted {
        submission_id: Uuid,
    },
    TextDelta {
        step: u32,
        delta: String,
    },
    ReasoningDelta {
        step: u32,
        delta: String,
    },
    ToolQueued {
        call_id: CallId,
        tool: String,
        concurrent_safe: bool,
    },
    ToolStarted {
        call_id: CallId,
        tool: String,
    },
    ToolProgress {
        call_id: CallId,
        chunk: String,
    },
    ToolCompleted {
        call_id: CallId,
        tool: String,
        ok: bool,
        receipt_hash: String,
        artifact_id: Option<String>,
    },
    ApprovalRequested {
        call_id: CallId,
        tool: String,
        summary: String,
    },
    CompactionPerformed {
        node_id: String,
        tokens_before: u64,
        tokens_after: u64,
    },
    VerificationNudge {
        step: u32,
        reason: String,
    },
    TurnFinished {
        outcome: TurnOutcome,
        usage: TokenUsage,
    },
}
```

### 2.2 `vikram-kernel/src/belief.rs`

Lock-free MVCC snapshot store enabling Plane 1 ("Talker") and UI clients to read session state in `<1us` with zero SQLite or coordinator mutex contention.

```rust
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use crate::protocol::{SessionId, TokenUsage, TurnId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    StreamingModel,
    ExecutingTools,
    AwaitingApproval,
    Verifying,
    Compacting,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBelief {
    pub session_id: SessionId,
    pub state: SessionState,
    pub active_turn: Option<TurnId>,
    pub epoch: u64,
    pub active_goal: Option<String>,
    pub running_tools: Vec<String>,
    pub pending_approvals: Vec<String>,
    pub unverified_edits: bool,
    pub cumulative_usage: TokenUsage,
    pub last_summary_hint: Option<String>,
    pub updated_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeliefSnapshot {
    pub global_epoch: u64,
    pub sessions: BTreeMap<SessionId, SessionBelief>,
}

/// Wait-free read / RCU write snapshot store backed by `arc-swap`.
pub struct SharedBeliefStore {
    inner: ArcSwap<BeliefSnapshot>,
}

impl SharedBeliefStore {
    pub fn new() -> Self { ... }
    /// Wait-free O(1) read for Plane 1 Talker, Pet, and Status UI.
    pub fn load(&self) -> arc_swap::Guard<Arc<BeliefSnapshot>> { ... }
    /// Atomic read-copy-update advancing `global_epoch` monotonically.
    pub fn update_session(&self, session_id: &str, f: impl FnOnce(&mut SessionBelief)) -> u64 { ... }
    /// Bump epoch only (used by Plane 0 barge-in to invalidate stale frames immediately).
    pub fn bump_epoch(&self, session_id: &str) -> u64 { ... }
}
```

### 2.3 `vikram-kernel/src/capability.rs`

Implements **IntentCap** cryptographic/structural capability attenuation and SHA-256 `ToolReceipt` provenance.

```rust
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CapAction {
    FsRead,
    FsWrite,
    NetFetch,
    ProcessExec,
    LlmCall,
    TeamSpawn,
    MemoryWrite,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityLease {
    pub lease_id: Uuid,
    pub parent_lease_id: Option<Uuid>,
    pub session_id: String,
    pub allowed_actions: BTreeSet<CapAction>,
    pub path_prefixes: Vec<PathBuf>,
    pub net_domains: Vec<String>,
    pub max_tool_calls: u32,
    pub expires_at_ms: u64,
    /// HMAC/SHA-256 digest over canonical lease fields binding provenance.
    pub digest: String,
}

impl CapabilityLease {
    /// Monotonically attenuates `self` by intersecting with `requested`.
    /// Child leases can NEVER widen actions, path prefixes, domains, budget, or expiry.
    pub fn narrow(&self, requested: &CapabilityRequest) -> Result<CapabilityLease, CapabilityError> {
        ...
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReceipt {
    pub receipt_id: Uuid,
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub lease_id: Uuid,
    pub args_sha256: String,
    pub output_sha256: String,
    pub exit_ok: bool,
    pub duration_ms: u64,
    pub recorded_ms: u64,
}

impl ToolReceipt {
    pub fn hash_bytes(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }
}
```

### 2.4 `vikram-kernel/src/store.rs`

Dedicated **SQLite WAL writer thread actor** communicating over a bounded `tokio::sync::mpsc::Sender<WriteCmd>`. On startup, sets `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;`.

#### Canonical 7-Table Schema

| Table | Purpose | Key Columns & Indexes |
|---|---|---|
| `journal_events` | Append-only durable event log | `seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, turn_id TEXT, epoch INTEGER NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_ms INTEGER NOT NULL` (`INDEX idx_journal_session_seq`) |
| `effect_log` | Idempotent tool/side-effect receipts | `idempotency_key TEXT PRIMARY KEY, session_id TEXT NOT NULL, turn_id TEXT NOT NULL, tool_name TEXT NOT NULL, lease_id TEXT NOT NULL, args_sha256 TEXT NOT NULL, output_sha256 TEXT NOT NULL, status TEXT NOT NULL, result_json TEXT, created_ms INTEGER NOT NULL` |
| `inbox_items` | Durable per-session submission queue | `id TEXT PRIMARY KEY, session_id TEXT NOT NULL, mode TEXT NOT NULL, op_json TEXT NOT NULL, enqueued_seq INTEGER NOT NULL, status TEXT NOT NULL, wake_on_restart INTEGER NOT NULL, created_ms INTEGER NOT NULL` (`INDEX idx_inbox_pending`) |
| `awakeables` | Durable suspend/resume promises (approvals, subagents, webhooks) | `id TEXT PRIMARY KEY, session_id TEXT NOT NULL, turn_id TEXT NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL, payload_json TEXT, created_ms INTEGER NOT NULL, resolved_ms INTEGER` |
| `lcm_nodes` | `L1` Lossless Context Management DAG nodes | `node_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, kind TEXT NOT NULL, parent_ids_json TEXT NOT NULL, child_ids_json TEXT NOT NULL, token_count INTEGER NOT NULL, content TEXT NOT NULL, span_start_seq INTEGER NOT NULL, span_end_seq INTEGER NOT NULL, created_ms INTEGER NOT NULL` |
| `artifacts` | Content-addressed large outputs, diffs, attachments | `artifact_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, sha256 TEXT NOT NULL, media_type TEXT NOT NULL, byte_len INTEGER NOT NULL, storage_path TEXT NOT NULL, created_ms INTEGER NOT NULL` |
| `blackboard_tuples` | Typed multi-agent shared tuple space (`vikram-teams`) | `tuple_id TEXT PRIMARY KEY, team_id TEXT NOT NULL, kind TEXT NOT NULL, key TEXT NOT NULL, owner_agent TEXT NOT NULL, payload_json TEXT NOT NULL, version INTEGER NOT NULL, expires_ms INTEGER, updated_ms INTEGER NOT NULL` |

```rust
/// Async handle to the dedicated single-writer SQLite WAL thread.
#[derive(Clone)]
pub struct KernelStore {
    write_tx: tokio::sync::mpsc::Sender<WriteRequest>,
    read_pool: ReadPoolHandle, // Separate read-only WAL connections via spawn_blocking
}

impl KernelStore {
    pub fn open(db_path: &std::path::Path, queue_capacity: usize) -> Result<Self, StoreError> { ... }
    pub async fn append_journal_and_effect(&self, event: NewJournalEvent, effect: Option<EffectRecord>) -> Result<u64, StoreError> { ... }
    pub async fn enqueue_inbox(&self, item: NewInboxItem) -> Result<u64, StoreError> { ... }
    pub async fn claim_next_inbox(&self, session_id: &str, allowed_modes: &[DeliveryMode]) -> Result<Option<InboxRow>, StoreError> { ... }
    pub async fn create_awakeable(&self, row: NewAwakeable) -> Result<(), StoreError> { ... }
    pub async fn resolve_awakeable(&self, id: &str, payload: serde_json::Value) -> Result<(), StoreError> { ... }
    pub async fn put_lcm_node(&self, node: LcmNode) -> Result<(), StoreError> { ... }
    pub async fn expand_lcm_node(&self, node_id: &str) -> Result<Vec<LcmNode>, StoreError> { ... }
    pub async fn put_artifact(&self, artifact: NewArtifact) -> Result<String, StoreError> { ... }
    pub async fn write_tuple(&self, tuple: BlackboardTuple) -> Result<u64, StoreError> { ... }
}
```

### 2.5 `vikram-kernel/src/bus.rs`

Durable `EventBus` bridging `KernelStore` persistence with live `tokio::sync::broadcast` subscribers and replay-from-`seq` cursors.

```rust
#[derive(Clone)]
pub struct EventBus {
    store: KernelStore,
    live_tx: tokio::sync::broadcast::Sender<Event>,
}

impl EventBus {
    pub fn new(store: KernelStore, channel_capacity: usize) -> Self { ... }
    /// Persists to `journal_events` FIRST on the WAL writer thread, then fans out to subscribers.
    pub async fn publish(&self, session_id: &str, turn_id: Option<&str>, epoch: u64, msg: EventMsg) -> Result<Event, StoreError> { ... }
    /// Subscribe to live events + optionally replay missed events where `seq > after_seq`.
    pub async fn subscribe_from(&self, session_id: &str, after_seq: Option<u64>) -> Result<EventStream, StoreError> { ... }
}
```

---

## 3. Crate 2: `vikram-loop` (System 2 Durable Execution Engine)

### 3.1 `vikram-loop/src/provider.rs`

Pure canonical IR streaming interface. Notice: **no `last_usage()` method exists on `Provider`**.

```rust
#[derive(Clone, Debug)]
pub struct ProviderRequest {
    pub model: String,
    pub stable_prefix: Vec<PromptBlock>,   // L0 — marked cache_control: ephemeral
    pub history_blocks: Vec<PromptBlock>,  // L1 LCM nodes + transcript
    pub volatile_suffix: Vec<PromptBlock>, // Post-transcript suffix (never breaks L0)
    pub tools: Vec<ToolDescriptor>,
    pub max_output_tokens: u32,
}

#[derive(Clone, Debug)]
pub enum ProviderEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallStart { index: usize, call_id: String, name: String },
    ToolCallArgsDelta { index: usize, json_delta: String },
    ToolCallReady(ToolCall),
    Finished {
        stop_reason: StopReason,
        usage: TokenUsage, // Exact per-response usage; never shared mutable state
    },
}

#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    async fn stream(
        &self,
        req: ProviderRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<ProviderEvent, ProviderError>>, ProviderError>;
}
```

### 3.2 `vikram-loop/src/tool.rs`

Defines tool metadata, concurrency safety declarations, capability requirements, and async execution.

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConcurrencyClass {
    /// Safe to start immediately during streaming alongside other concurrent-safe tools.
    ConcurrentSafe,
    /// Requires exclusive access to declared resource locks (e.g., file paths, git index).
    ExclusiveByResource,
    /// Must run completely alone across the session (e.g., workspace mutation / shell write).
    ExclusiveGlobal,
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub workspace_root: std::path::PathBuf,
    pub lease: CapabilityLease,
    pub cancel: tokio_util::sync::CancellationToken,
    pub store: KernelStore,
    pub progress_tx: tokio::sync::mpsc::Sender<String>,
}

#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn descriptor(&self) -> ToolDescriptor;
    fn concurrency_class(&self, args: &serde_json::Value) -> ConcurrencyClass;
    fn resource_keys(&self, args: &serde_json::Value) -> Vec<ResourceKey>;
    fn required_capability(&self, args: &serde_json::Value) -> CapabilityRequest;
    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> Result<ToolOutput, ToolError>;
}
```

### 3.3 `vikram-loop/src/locks.rs`

Per-session **async resource conflict lock manager** (replaces v1's global `OnceLock<Mutex<HashMap<PathBuf, ...>>>`).

```rust
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKey {
    Path(std::path::PathBuf), // Canonicalized workspace path
    GitIndex,
    NetworkHost(String),
    GlobalWorkspace,
}

/// Owned per-SessionCoordinator (never a process global).
pub struct ResourceLockTable {
    locks: tokio::sync::Mutex<std::collections::HashMap<ResourceKey, std::sync::Arc<tokio::sync::RwLock<()>>>>,
}

impl ResourceLockTable {
    /// Acquires sorted locks (deadlock-free canonical order) for read or write access.
    pub async fn acquire(&self, keys: &[(ResourceKey, LockMode)], cancel: &CancellationToken) -> Result<LockGuard, LockError> { ... }
}
```

### 3.4 `vikram-loop/src/streaming_executor.rs`

Inspired by `claude-code`'s `StreamingToolExecutor`, rewritten in idiomatic lock-free/Tokio Rust with capability leases and sibling Bash abort.

```rust
pub struct StreamingToolExecutor {
    registry: Arc<ToolRegistry>,
    locks: Arc<ResourceLockTable>,
    approvals: Arc<ApprovalGate>,
    parent_lease: CapabilityLease,
    turn_cancel: CancellationToken,
    /// Child token fired whenever a Bash/process tool fails, killing sibling shells immediately
    /// without aborting the parent turn.
    sibling_bash_cancel: CancellationToken,
    tracked: Vec<TrackedToolHandle>,
}

impl StreamingToolExecutor {
    /// Called immediately as `ProviderEvent::ToolCallReady` arrives mid-stream.
    pub async fn enqueue_streaming(&mut self, call: ToolCall, ctx_base: &TurnExecContext) -> Result<(), LoopError> { ... }
    /// Drains any remaining tools after `ProviderEvent::Finished` and yields receipts in original call order.
    pub async fn finish_in_order(self) -> Result<Vec<ExecutedToolResult>, LoopError> { ... }
    /// Aborts all queued/running tools on turn interrupt or stream fallback.
    pub async fn discard_all(self) { ... }
}
```

#### ASCII Flow: `StreamingToolExecutor` Lane & Sibling Bash Abort

```
Provider Stream ─► ToolCallReady(fs.read A) ──► [ConcurrentSafe?] ──YES──► Spawn immediately (Shared lock A)
       │                                                                       │
       ├─────────► ToolCallReady(shell.run X) ─► [Sibling Bash?] ──► Bind sibling_bash_cancel
       │                                                                       │
       ├─────────► ToolCallReady(shell.run Y) ─► [Sibling Bash?] ──► Bind sibling_bash_cancel
       │                                                                       │
       ├─────────► ToolCallReady(fs.edit A)  ──► [Exclusive?] ─────► Queue until fs.read A drops lock
       │                                                                       │
       ▼                                                                       ▼
  Stream Finished ◄──────────────────(If shell.run X errors)──► sibling_bash_cancel.cancel()
       │                                                        └─► kills shell.run Y immediately;
       ▼                                                            turn_cancel stays ALIVE!
  finish_in_order() ─► yields [receipt(A), receipt(X), receipt(Y:aborted), receipt(edit A)]
```

### 3.5 `vikram-loop/src/context.rs` (`PromptCacheGuard`, `LcmManager`, `ContextAssembler`)

Enforces KV-cache prefix immutability and lossless DAG folding/expansion.

```rust
pub struct PromptCacheGuard {
    pinned_prefix_sha256: Option<String>,
}

impl PromptCacheGuard {
    /// Verifies `L0` prefix hash matches across turns of a session; logs/emits diagnostic on mismatch.
    pub fn verify_prefix_immutable(&mut self, stable_prefix: &[PromptBlock]) -> CachePrefixStatus { ... }
}

pub struct LcmManager {
    store: KernelStore,
}

impl LcmManager {
    /// Folds contiguous transcript spans into an `L1` summary node while preserving raw span pointers.
    pub async fn fold_span(&self, session_id: &str, span: &[TranscriptEntry], summary: &str) -> Result<LcmNode, LoopError> { ... }
    /// Deterministically expands a summarized `node_id` back to exact child nodes / raw journal entries.
    pub async fn lcm_expand(&self, node_id: &str, max_tokens: usize) -> Result<Vec<TranscriptEntry>, LoopError> { ... }
}

pub struct ContextAssembler;
impl ContextAssembler {
    /// Produces [L0 Immutable Prefix] + [L1 LCM + Transcript] + [Volatile Suffix (unverified_edits, GUM, time)].
    pub async fn assemble(&self, input: AssembleInput<'_>) -> Result<ProviderRequest, LoopError> { ... }
}
```

#### ASCII Diagram: `L1` LCM Summary DAG Fold & `lcm_expand`

```
[Raw Journal Spans (L3)]
  seq 10..25   seq 26..42   seq 43..60   seq 61..75
      \           /            \            /
       v         v              v          v
    [LeafNode N1]            [LeafNode N2]         <-- L1 stored in `lcm_nodes`
           \                      /
            \                    /
             v                  v
               [SummaryNode N3]                    <-- Active in context window
                      |
       (Model calls `lcm_expand(N3)` when detail needed)
                      |
                      v
       Returns [LeafNode N1, LeafNode N2] or raw seq 10..75 bounded by max_tokens
```

### 3.6 `vikram-loop/src/policy.rs` (`StuckDetector`, `StopChain`, `VerifyRunner`)

* **`StuckDetector`:** Pure per-turn state machine detecting repeated identical failing tool calls (`(tool_name, args_sha256, error_kind)`), oscillating edits, and step-budget exhaustion.
* **`VerifyRunner`:** Tracks dirty workspace files per `TurnState` (in-memory + journaled, **never** in a `OnceLock` global) and executes the configured verification runner before completion.
* **`StopChain`:** Deterministic chain of exit gates evaluated when the model stops emitting tool calls:
  1. `UnverifiedEditsGate` — if workspace files were modified and no verification passed in this turn, inject `VerificationNudge` into the next step instead of finishing.
  2. `UnverifiedClaimGate` — if response asserts tests/builds passed without a `ToolReceipt` for `verify`/`test`/`build`, force verification or honest retraction.
  3. `SteerPendingGate` — if `inbox_items` contains a `Steer` submission, drain and continue before completing.
  4. `AcceptGate` — otherwise yield `TurnOutcome::Completed`.

### 3.7 `vikram-loop/src/step.rs` & `vikram-loop/src/turn.rs` (`TurnState`, `StepTransition`)

Cleanly separates single-step execution (`step.rs`) from the turn state machine (`turn.rs`).

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnPhase {
    Ingesting,
    AssemblingContext,
    StreamingResponse,
    DrainingTools,
    EvaluatingStopChain,
    Settling,
    Terminal,
}

pub enum StepTransition {
    ContinueNextStep,
    ContinueWithNudge { prompt: String },
    CompactAndRetry { target_ratio: f32 },
    Finish(TurnOutcome),
}

pub struct TurnState {
    pub session_id: String,
    pub turn_id: String,
    pub epoch: u64,
    pub phase: TurnPhase,
    pub step: u32,
    pub max_steps: u32,
    pub dirty_files: std::collections::BTreeSet<std::path::PathBuf>,
    pub verified_since_last_edit: bool,
    pub cumulative_usage: TokenUsage,
}
```

#### ASCII State-Transition Diagram: `TurnLoop` State Machine

```
                      [Idle / Inbox Wake]
                              |
                              v
                        (Ingesting) ──[Invalid/Denied]──► (Settling) ─► [Terminal]
                              |
                              v
                  +──► (AssemblingContext) ◄─────────────────────────+
                  |           |                                      |
                  |           v                                      |
                  |    (StreamingResponse) ──► StreamingToolExecutor |
                  |           |                   (parallel safe)    |
                  |           v                                      |
                  |     (DrainingTools)                              |
                  |           |                                      |
                  |   [Tool calls emitted?]                          |
                  |     |-- YES ──► StepTransition::ContinueNextStep-+
                  |     |-- NO  ──► (EvaluatingStopChain)            |
                  |                    |-- UnverifiedEdits / Steer ──+
                  |                    |-- Overflow ─► CompactAndRetry
                  |                    |-- Pass / Interrupt / Budget ─► (Settling)
                  |                                                          |
                  +───────────────(Cancel Token -> immediate Settling)───────v
                                                                        [Terminal]
                                                       (Publish Finished + Usage + ArcSwap)
```

### 3.8 `vikram-loop/src/coordinator.rs` (`SessionCoordinator`)

Ported directly from `opencode-anomaly`'s `SessionRunCoordinator` doorbell pattern into Tokio:

* **One active worker task per `SessionId`** (different sessions run fully concurrently).
* **`wake(session_id, submission)`**: Persists to `inbox_items` in `KernelStore`. If idle, spawns the session actor task; if active, rings the `pending_wake: Notify` doorbell so the active loop drains the newly arrived item before returning to `Idle` (closing the check-then-park race).
* **`interrupt(session_id, reason)`**: Atomically bumps `SharedBeliefStore::bump_epoch(session_id)`, cancels the turn's `CancellationToken` (instant wakeup, **zero 50ms polling**), and clears pending wakeups.
* **`await_idle(session_id)`**: Zero-polling `watch::Receiver<bool>` awaiting active drain completion.
