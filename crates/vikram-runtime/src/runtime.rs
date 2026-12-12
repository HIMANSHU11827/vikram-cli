//! Runtime facade.
//!
//! `Runtime` owns the process-wide state; `RuntimeHandle` is the cheap clone every view and task
//! holds. The handle exposes observations and explicit controls only — there is no method that
//! stops work as a side effect of changing what is on screen.

// The runtime's construction and control surfaces mirror the storage rows they map to; the long
// parameter lists are the row fields, and grouping them would hide which field is which.
#![allow(clippy::too_many_arguments)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, oneshot};
use vikram_contracts::journal::JournalSink;
use vikram_contracts::{
    ActionKind, ApprovalId, BotId, Decision, Message, PermissionMode, PermissionRequest, Posture,
    RecordKind, Role, SessionId, TurnId,
};
use vikram_policy::{CapabilityScope, Conventions, MandatoryFloor, Policy, ResourcePattern, Rule};
use vikram_store::Store;

use crate::bots::{BotManager, ManagedBot, TaskManager};
use crate::bus::EventBus;
use crate::config::{Config, McpConfig, ModeAvailability, database_path, ensure_home};
use crate::error::{Result, RuntimeError};
use crate::hive_roster::{HiveRoster, HiveRosterManager};
use crate::mcp::McpRegistry;
use crate::plugins::PluginRegistry;
use crate::provider::Provider;
use crate::rules::RuleBook;
use crate::session::SessionRuntime;
use crate::skills::{Skill, SkillRegistry};
use crate::tickets::TicketManager;
use crate::titling;
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{
    ApprovalPrompt, BackgroundTask, BotSnapshot, BotState, HiveRosterSnapshot, Metrics,
    NoticeLevel, RuntimeEvent, RuntimeStatus, SessionSnapshot, SessionSummary, StateSnapshot,
    TaskState, now_ms,
};
use crate::workspace::WorkspaceManager;
use vikram_mcp::visibility::VisibilityManager;

pub(crate) struct PendingApproval {
    pub prompt: ApprovalPrompt,
    pub respond: oneshot::Sender<bool>,
}

/// An `ask_user` question waiting on the operator. The turn loop holds the receiver; answering
/// through [`RuntimeHandle::answer_question`] resolves it, exactly like an approval.
pub(crate) type PendingQuestion = oneshot::Sender<String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotControl {
    Pause,
    Resume,
    Stop,
}

/// One message waiting behind a running turn, as [`RuntimeHandle::pending_list`] reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingMessage {
    /// Stable handle for the management calls: `"steer"` or `"q<index>"`.
    pub target: String,
    /// True for the steer row, false for a queued follow-up.
    pub steer: bool,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingTarget {
    Steer,
    Queue(usize),
}

fn pending_index(target: &str) -> Option<PendingTarget> {
    if target == "steer" {
        return Some(PendingTarget::Steer);
    }
    target
        .strip_prefix('q')
        .and_then(|rest| rest.parse::<usize>().ok())
        .map(PendingTarget::Queue)
}

/// How often the runtime re-checks its own evolution store. Each tick runs only the
/// read-only `mapek.monitor()`/`analyze()` probes; the mutating plan/execute half of
/// MAPE-K stays operator-driven.
const SELF_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Self-check ticks between improvement-opportunity scans — roughly daily at the
/// hourly cadence.
const SELF_CHECK_OPPORTUNITY_EVERY: u64 = 24;
/// `engine_records` namespace/id holding the last scheduled-cycle timestamp — the durable
/// dedup that keeps `evolution.auto_cycle` to one MAPE-K cycle per interval across restarts.
const EVOLUTION_CYCLE_NAMESPACE: &str = "runtime.evolution_cycle";
const EVOLUTION_CYCLE_ID: &str = "last";
/// Adaptation triggers evaluated per scheduled cycle — bounded so one noisy
/// metrics window cannot fan out into a strategy storm.
const ADAPTATIONS_PER_CYCLE: usize = 3;
/// `engine_records` namespace benchmarks persist under (mirrors the private
/// `self_evaluation::BENCHMARK_NAMESPACE` the CLI reads the same way).
const BENCHMARK_NAMESPACE: &str = "self_evaluation.benchmark";
const HOUR_MS: u64 = 60 * 60 * 1000;
/// How long the append-only side tables (`hive_messages`, `ticket_events`, `usage`,
/// `file_changes`) and orphaned journal rows stay. Nothing that reads them looks that far back,
/// and the journal's compaction-covered prefix is pruned regardless of age.
const RETAIN_SIDE_TABLES_MS: u64 = 30 * 24 * HOUR_MS;
/// How much of a compaction summary is kept as a cross-session recap. Enough to remember what the
/// work was, short enough that a hundred of them do not crowd out the memory budget.
const RECAP_CHARS: usize = 600;
/// How many active sessions boot brings back into memory. Boot used to replay the whole journal of
/// every session the store held, so launch cost grew with all the history the operator had ever
/// made. The sessions here are the ones most recently used, which is what an operator resumes from;
/// anything older stays durable and is replayed by
/// [`RuntimeHandle::open_session`] when it is actually opened.
const BOOT_SESSION_LIMIT: usize = 20;
/// How many of a session's most recent journal records boot replays, before cutting back to a turn
/// boundary. A session whose journal is longer than this loses only its oldest turns in memory; the
/// journal itself is untouched, and a fold or an export still sees everything.
const BOOT_JOURNAL_LIMIT: usize = 4_000;
/// The boot query asks for one row more than it will load, so it can say whether anything was left
/// out without a second `COUNT(*)` over the whole table.
const BOOT_SESSION_PROBE: usize = BOOT_SESSION_LIMIT + 1;
/// How many of a hive's most recent lessons ride along in each participant's
/// system context on `hive_run`.
const HIVE_LESSON_CONTEXT: usize = 3;

/// Hive group-chat concerns (canonical: `hive_chat::HiveManager` over
/// `vikram-store`). Extracted from the god struct so hive construction
/// and helpers live together; `RuntimeInner::hive` is the field.
pub(crate) struct HiveState {
    pub manager: crate::HiveManager,
}

/// Ticket concerns (canonical: `tickets::TicketManager` over
/// `vikram-store`). Extracted alongside [`HiveState`].
pub(crate) struct TicketState {
    pub manager: TicketManager,
}

/// Thin wrappers that mirror [`crate::HiveManager`] for callers holding the runtime rather than the
/// manager. Some are only reachable through that manager today; they are kept as the complete
/// surface so the runtime never has to be widened later.
#[allow(dead_code)]
impl HiveState {
    pub fn store(&self) -> Arc<Store> {
        self.manager.store()
    }

    pub fn create(
        &self,
        owner: vikram_contracts::UserId,
        profile: Option<vikram_contracts::ProfileId>,
        name: &str,
        objective: &str,
        policy: &str,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::HiveRow, String> {
        self.manager
            .create(owner, profile, name, objective, policy, now_ms)
    }

    pub fn list(&self) -> std::result::Result<Vec<vikram_store::HiveRow>, String> {
        self.manager.list()
    }

    pub fn list_by_user(
        &self,
        user: &vikram_contracts::UserId,
    ) -> std::result::Result<Vec<vikram_store::HiveRow>, String> {
        self.manager.list_by_user(user)
    }

    pub fn get(
        &self,
        id: &vikram_contracts::HiveId,
    ) -> std::result::Result<Option<vikram_store::HiveRow>, String> {
        self.manager.get(id)
    }

    pub fn delete(&self, id: &vikram_contracts::HiveId) -> std::result::Result<(), String> {
        self.manager.delete(id)
    }

    pub fn set_session(
        &self,
        id: &vikram_contracts::HiveId,
        session: Option<&vikram_contracts::SessionId>,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.set_session(id, session, now_ms)
    }

    pub fn update_state(
        &self,
        id: &vikram_contracts::HiveId,
        state: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.update_state(id, state, now_ms)
    }

    pub fn add_participant(
        &self,
        hive: &vikram_contracts::HiveId,
        entity: &vikram_contracts::EntityId,
        kind: vikram_store::EntityKind,
        role: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager
            .add_participant(hive, entity, kind, role, now_ms)
    }

    pub fn remove_participant(
        &self,
        hive: &vikram_contracts::HiveId,
        entity: &vikram_contracts::EntityId,
    ) -> std::result::Result<(), String> {
        self.manager.remove_participant(hive, entity)
    }

    pub fn participants(
        &self,
        hive: &vikram_contracts::HiveId,
    ) -> std::result::Result<Vec<vikram_store::HiveParticipantRow>, String> {
        self.manager.participants(hive)
    }

    pub fn append_message(
        &self,
        hive: &vikram_contracts::HiveId,
        sender: &str,
        sender_kind: &str,
        content: &str,
        task_ref: Option<&str>,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::HiveMessageRow, String> {
        self.manager
            .append_message(hive, sender, sender_kind, content, task_ref, now_ms)
    }

    pub fn messages(
        &self,
        hive: &vikram_contracts::HiveId,
    ) -> std::result::Result<Vec<vikram_store::HiveMessageRow>, String> {
        self.manager.messages(hive)
    }
}

/// Thin wrappers that mirror [`crate::TicketManager`] for callers holding the runtime rather than
/// the manager.
#[allow(dead_code)]
impl TicketState {
    pub fn store(&self) -> Arc<Store> {
        self.manager.store()
    }

    pub fn create(
        &self,
        owner_key: &str,
        owner_kind: &str,
        kind: &str,
        title: &str,
        request: &str,
        description: &str,
        strategy: Option<&str>,
        parent_ticket: Option<vikram_contracts::TicketId>,
        hive_id: Option<vikram_contracts::HiveId>,
        session_id: Option<vikram_contracts::SessionId>,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::TicketRow, String> {
        self.manager.create(
            owner_key,
            owner_kind,
            kind,
            title,
            request,
            description,
            strategy,
            parent_ticket,
            hive_id,
            session_id,
            now_ms,
        )
    }

    pub fn get(
        &self,
        id: &vikram_contracts::TicketId,
    ) -> std::result::Result<Option<vikram_store::TicketRow>, String> {
        self.manager.get(id)
    }

    pub fn list(&self) -> std::result::Result<Vec<vikram_store::TicketRow>, String> {
        self.manager.list()
    }

    pub fn list_by_owner(
        &self,
        owner_key: &str,
    ) -> std::result::Result<Vec<vikram_store::TicketRow>, String> {
        self.manager.list_by_owner(owner_key)
    }

    pub fn list_by_kind(
        &self,
        kind: &str,
    ) -> std::result::Result<Vec<vikram_store::TicketRow>, String> {
        self.manager.list_by_kind(kind)
    }

    pub fn list_by_status(
        &self,
        status: &str,
    ) -> std::result::Result<Vec<vikram_store::TicketRow>, String> {
        self.manager.list_by_status(status)
    }

    pub fn children(
        &self,
        parent: &vikram_contracts::TicketId,
    ) -> std::result::Result<Vec<vikram_store::TicketRow>, String> {
        self.manager.children(parent)
    }

    pub fn search(&self, query: &str) -> std::result::Result<Vec<vikram_store::TicketRow>, String> {
        self.manager.search(query)
    }

    pub fn update(&self, row: &vikram_store::TicketRow) -> std::result::Result<(), String> {
        self.manager.update(row)
    }

    pub fn set_status(
        &self,
        id: &vikram_contracts::TicketId,
        status: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.set_status(id, status, actor, now_ms)
    }

    pub fn close(
        &self,
        id: &vikram_contracts::TicketId,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.close(id, actor, now_ms)
    }

    pub fn reopen(
        &self,
        id: &vikram_contracts::TicketId,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.reopen(id, actor, now_ms)
    }

    pub fn cancel(
        &self,
        id: &vikram_contracts::TicketId,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.cancel(id, actor, now_ms)
    }

    pub fn set_result(
        &self,
        id: &vikram_contracts::TicketId,
        result: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.set_result(id, result, actor, now_ms)
    }

    pub fn set_failure(
        &self,
        id: &vikram_contracts::TicketId,
        reason: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.set_failure(id, reason, actor, now_ms)
    }

    pub fn delete(&self, id: &vikram_contracts::TicketId) -> std::result::Result<(), String> {
        self.manager.delete(id)
    }

    pub fn add_participant(
        &self,
        row: &vikram_store::TicketParticipantRow,
    ) -> std::result::Result<(), String> {
        self.manager.add_participant(row)
    }

    pub fn remove_participant(
        &self,
        ticket: &vikram_contracts::TicketId,
        key: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.remove_participant(ticket, key, actor, now_ms)
    }

    pub fn participants(
        &self,
        ticket: &vikram_contracts::TicketId,
    ) -> std::result::Result<Vec<vikram_store::TicketParticipantRow>, String> {
        self.manager.participants(ticket)
    }

    pub fn participant(
        &self,
        ticket: &vikram_contracts::TicketId,
        key: &str,
    ) -> std::result::Result<Option<vikram_store::TicketParticipantRow>, String> {
        self.manager.participant(ticket, key)
    }

    pub fn is_participant(&self, ticket: &vikram_contracts::TicketId, key: &str) -> bool {
        self.manager.is_participant(ticket, key)
    }

    pub fn can_read(&self, ticket: &vikram_contracts::TicketId, key: &str) -> bool {
        self.manager.can_read(ticket, key)
    }

    pub fn can_write(&self, ticket: &vikram_contracts::TicketId, key: &str) -> bool {
        self.manager.can_write(ticket, key)
    }

    pub fn can_admin(&self, ticket: &vikram_contracts::TicketId, key: &str) -> bool {
        self.manager.can_admin(ticket, key)
    }

    pub fn is_owner(&self, ticket: &vikram_store::TicketRow, key: &str) -> bool {
        self.manager.is_owner(ticket, key)
    }

    pub fn post_message(
        &self,
        ticket: &vikram_contracts::TicketId,
        author_key: &str,
        author_kind: &str,
        content: &str,
        visibility: &str,
        task_ref: Option<&str>,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::TicketMessageRow, String> {
        self.manager.post_message(
            ticket,
            author_key,
            author_kind,
            content,
            visibility,
            task_ref,
            now_ms,
        )
    }

    pub fn messages_for(
        &self,
        ticket: &vikram_contracts::TicketId,
        viewer_key: &str,
    ) -> std::result::Result<Vec<vikram_store::TicketMessageRow>, String> {
        self.manager.messages_for(ticket, viewer_key)
    }

    pub fn create_assignment(
        &self,
        ticket: &vikram_contracts::TicketId,
        assignee_key: &str,
        assignee_kind: &str,
        entity_id: Option<vikram_contracts::EntityId>,
        title: &str,
        description: &str,
        strategy: Option<&str>,
        parent_assignment: Option<vikram_contracts::AssignmentId>,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::AssignmentRow, String> {
        self.manager.create_assignment(
            ticket,
            assignee_key,
            assignee_kind,
            entity_id,
            title,
            description,
            strategy,
            parent_assignment,
            now_ms,
        )
    }

    pub fn get_assignment(
        &self,
        id: &vikram_contracts::AssignmentId,
    ) -> std::result::Result<Option<vikram_store::AssignmentRow>, String> {
        self.manager.get_assignment(id)
    }

    pub fn assignments(
        &self,
        ticket: &vikram_contracts::TicketId,
    ) -> std::result::Result<Vec<vikram_store::AssignmentRow>, String> {
        self.manager.assignments(ticket)
    }

    pub fn assignments_for(
        &self,
        assignee_key: &str,
    ) -> std::result::Result<Vec<vikram_store::AssignmentRow>, String> {
        self.manager.assignments_for(assignee_key)
    }

    pub fn update_assignment_status(
        &self,
        id: &vikram_contracts::AssignmentId,
        status: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager
            .update_assignment_status(id, status, actor, now_ms)
    }

    pub fn complete_assignment(
        &self,
        id: &vikram_contracts::AssignmentId,
        result: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.complete_assignment(id, result, actor, now_ms)
    }

    pub fn fail_assignment(
        &self,
        id: &vikram_contracts::AssignmentId,
        error: &str,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.fail_assignment(id, error, actor, now_ms)
    }

    pub fn cancel_assignment(
        &self,
        id: &vikram_contracts::AssignmentId,
        actor: &str,
        now_ms: u64,
    ) -> std::result::Result<(), String> {
        self.manager.cancel_assignment(id, actor, now_ms)
    }

    pub fn record_event(
        &self,
        ticket: &vikram_contracts::TicketId,
        kind: &str,
        actor_key: Option<&str>,
        payload: serde_json::Value,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::TicketEventRow, String> {
        self.manager
            .record_event(ticket, kind, actor_key, payload, now_ms)
    }

    pub fn events(
        &self,
        ticket: &vikram_contracts::TicketId,
    ) -> std::result::Result<Vec<vikram_store::TicketEventRow>, String> {
        self.manager.events(ticket)
    }

    pub fn create_hive_ticket(
        &self,
        hive_id: &vikram_contracts::HiveId,
        owner_key: &str,
        title: &str,
        request: &str,
        strategy: &str,
        member_keys: &[(String, String)],
        now_ms: u64,
    ) -> std::result::Result<vikram_store::TicketRow, String> {
        self.manager.create_hive_ticket(
            hive_id,
            owner_key,
            title,
            request,
            strategy,
            member_keys,
            now_ms,
        )
    }

    pub fn create_bot_ticket(
        &self,
        bot_key: &str,
        title: &str,
        request: &str,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::TicketRow, String> {
        self.manager
            .create_bot_ticket(bot_key, title, request, now_ms)
    }

    pub fn create_subagent_assignment(
        &self,
        ticket: &vikram_contracts::TicketId,
        assignee_key: &str,
        assignee_kind: &str,
        entity_id: Option<vikram_contracts::EntityId>,
        title: &str,
        description: &str,
        now_ms: u64,
    ) -> std::result::Result<vikram_store::AssignmentRow, String> {
        self.manager.create_subagent_assignment(
            ticket,
            assignee_key,
            assignee_kind,
            entity_id,
            title,
            description,
            now_ms,
        )
    }
}

/// Learning/evolution concerns.
///
/// * `surface` — `learning::LearningManager` (JSON): the approval queue,
///   policies and audit log. Approval surface only.
/// * `evolution` — `vikram_evolution::EvolutionEngine` (SQLite): the
///   single source of truth for durable learning data. Invoked on boot
///   (recovery + drain) and on every tool-bearing turn finish
///   (`learning::on_turn_end`).
///
/// `RuntimeInner::evolution()` / `::learning()` delegate here, so new
/// learning state should be added to this struct, not to `RuntimeInner`.
pub(crate) struct LearningState {
    pub surface: crate::LearningManager,
    pub evolution: std::sync::Mutex<vikram_evolution::EvolutionEngine>,
}

/// How much of one tool result the transcript may carry.
///
/// The configured ceiling is tuned for chatty tools, but `fs.read`, search,
/// diffs and verification output are the evidence an edit is made from: cutting
/// a 2,000-line read to ~75 head + ~75 tail leaves the model editing text it
/// never saw. Those tools keep at least their own advertised budget.
fn result_ceiling(call: &str, configured: usize) -> usize {
    const EVIDENCE_CEILING: usize = 20_000;
    if matches!(call, "fs.read" | "git.diff" | "verify" | "code.review")
        || call.starts_with("search.")
    {
        configured.max(EVIDENCE_CEILING)
    } else {
        configured
    }
}

#[cfg(test)]
mod result_ceiling_tests {
    use super::result_ceiling;

    #[test]
    fn evidence_tools_keep_their_own_budget() {
        assert_eq!(result_ceiling("fs.read", 6_000), 20_000);
        assert_eq!(result_ceiling("search.text", 6_000), 20_000);
        assert_eq!(result_ceiling("git.diff", 6_000), 20_000);
        assert_eq!(result_ceiling("verify", 6_000), 20_000);
        assert_eq!(result_ceiling("shell.run", 6_000), 6_000);
        assert_eq!(result_ceiling("fs.read", 30_000), 30_000);
    }
}

pub(crate) struct RuntimeInner {
    pub config: std::sync::RwLock<Config>,
    pub store: Store,
    pub memory: crate::MemoryStore,
    /// The memory backend `config.memory_provider` selected at boot. Lifecycle events fan out to
    /// its providers; a mutex because an external provider may register after boot.
    pub memory_providers: Mutex<crate::MemoryProviderManager>,
    pub context: Arc<crate::context::ContextLoader>,
    pub hive: HiveState,
    pub learning: LearningState,
    pub tickets: TicketState,
    /// Vikram-native dialectic user modelling: derives preferences/habits/goals from
    /// conversation turns (heuristic, local, deterministic) and supplies the supplement
    /// layer of the turn prefix.
    pub dialectic: crate::dialectic::DialecticEngine,
    pub bus: EventBus,
    pub tools: ToolRegistry,
    pub provider: std::sync::RwLock<Option<Arc<dyn Provider>>>,
    pub sessions: Mutex<Vec<Arc<SessionRuntime>>>,
    pub bots: BotManager,
    pub tasks: TaskManager,
    pub rosters: HiveRosterManager,
    /// Spawned workers: the orchestrator's team registry. Every worker session is looked up
    /// here at turn end, so the handoff and retry decisions live with the records.
    pub workers: crate::orchestrator::WorkerRegistry,
    // `tickets` field lives above (grouped with hive/learning extraction);
    // removed duplicate declaration here.
    pub mcp: std::sync::Arc<std::sync::Mutex<McpRegistry>>,
    pub mcp_visibility: std::sync::Arc<std::sync::Mutex<VisibilityManager>>,
    pub plugins: Mutex<PluginRegistry>,
    /// The hook chain built from the loaded plugins. Rebuilt after every plugin mutation, so
    /// disabling a plugin removes its hooks without restarting the runtime.
    pub hooks: std::sync::RwLock<crate::hooks::HookRegistry>,
    /// The turn pipeline's stage registry: named, ordered, replaceable steps the turn loop
    /// dispatches through. Every [`crate::pipeline::StagePoint`] has a builtin default; a
    /// `register_stage` call adds or overrides a native handler by priority.
    pub stages: std::sync::Arc<crate::pipeline::StageRegistry>,
    /// The runtime's executor handle, captured at boot. Lifecycle stage dispatch is synchronous
    /// and drives handler futures through it on a helper thread — see
    /// [`crate::pipeline::StageRegistry::run_blocking`].
    pub executor: tokio::runtime::Handle,
    pub skills: std::sync::Mutex<SkillRegistry>,
    /// The persona-aware catalogue the prompt injects, cached across provider steps and
    /// rediscovered only when the skill roots' metadata fingerprint changes.
    pub skill_catalog_cache: std::sync::Mutex<Option<crate::skills::SkillCatalogCache>>,
    /// Selector output per turn, keyed by turn id, so every provider step of a turn reuses
    /// one activation decision instead of rescoring the request text.
    pub skill_activations: std::sync::Mutex<HashMap<String, crate::skills::SkillActivationCache>>,
    /// Code-index context computed for a turn, keyed by turn id. Retrieval reads the workspace and
    /// does not change because the model made a tool call, so every provider step of one turn
    /// reuses the first result instead of rescanning the tree per round.
    pub turn_codeindex: std::sync::Mutex<HashMap<String, Option<String>>>,
    // `evolution` field moved into `LearningState` (see `learning` above).
    pub workspace: WorkspaceManager,
    pub approvals: Mutex<HashMap<ApprovalId, PendingApproval>>,
    /// `ask_user` requests awaiting an operator answer, keyed by request id.
    pub questions: Mutex<HashMap<String, PendingQuestion>>,
    /// The posture in force right now: how the runtime treats a request the rules only prompted for.
    pub mode: Mutex<PermissionMode>,
    /// The model in force right now. Live because `/model` picks one: the provider object is built
    /// once from the endpoint and the key, while the name is a field of every request, so choosing
    /// a model is a decision the runtime can take at any moment without rebuilding anything.
    pub model: Mutex<String>,
    /// Which postures the layers above this runtime refuse to let it take.
    pub availability: ModeAvailability,
    /// Permissions a human granted once and asked to keep.
    pub rules: Mutex<RuleBook>,
    pub workspace_root: PathBuf,
    pub started_ms: u64,
    pub last_turn_ms: Mutex<Option<u64>>,
    pub last_tokens_per_sec: Mutex<Option<f64>>,
    /// Learning reviews this runtime has started and not finished. A one-shot process that exits
    /// without waiting for these drops a review it already paid for.
    pub review_tasks: Arc<AtomicU64>,
    /// Set once the periodic self-check task is spawned; a second
    /// [`RuntimeInner::spawn_self_check`] call is refused so the check can never double-schedule.
    pub self_check_scheduled: AtomicBool,
    /// Workers whose current run was started by boot restore, not by a deliberate
    /// `worker.resume`: a failed turn lands them back in partial instead of the retry-and-reassign
    /// ladder, which unattended would keep spawning sessions for as long as the model is
    /// unreachable. Process-local on purpose — a deliberate resume keeps the ordinary ladder.
    pub boot_resumed: Mutex<HashSet<crate::orchestrator::WorkerId>>,
    /// Self-check ticks completed, for tests and diagnostics.
    pub self_check_ticks: AtomicU64,
    /// Set when the runtime begins shutting down. Long-lived boot tasks poll it so a dropped
    /// runtime does not leave them holding its stores.
    pub shutdown: AtomicBool,
    /// Wakes the self-check loop out of its interval wait when `shutdown` is set.
    pub shutdown_notify: tokio::sync::Notify,
    /// Monotonic sequence for `RuntimeEvent::Activity`; ids derive from it so a consumer can order
    /// the stream without relying on arrival order.
    pub activity_seq: AtomicU64,
    /// The endpoint's `/models` listing as last fetched, shared by every session because it
    /// describes the server rather than the conversation. Model routing validates a learned
    /// model against it; the entry expires so a model the endpoint adds later is not locked out
    /// for the life of the process, and a failed listing is remembered briefly so an endpoint
    /// that cannot answer is not re-asked every turn.
    pub served_models: Mutex<Option<ServedModels>>,
    /// Speculative compaction summaries keyed by session. `maybe_speculate_fold` starts the
    /// provider round-trip as a turn ends; `prepare_context_with_model` collects the result at
    /// the next safe boundary instead of blocking on a fresh one. An entry is taken — never
    /// reused — because `apply_warm_fold` re-validates the transcript it would splice into.
    pub warm_folds:
        Mutex<HashMap<SessionId, tokio::task::JoinHandle<Option<crate::compaction::WarmFold>>>>,
}

/// One cached answer to "what does this endpoint serve". `models: None` records a listing that
/// could not be read, which routing treats as unverifiable rather than as an empty list.
#[derive(Debug)]
pub(crate) struct ServedModels {
    pub base_url: String,
    pub models: Option<Vec<String>>,
    pub fetched: std::time::Instant,
}

impl RuntimeInner {
    /// The turn pipeline's stage registry.
    pub fn stages(&self) -> &Arc<crate::pipeline::StageRegistry> {
        &self.stages
    }

    /// Register a native stage handler. Higher `priority` wins dispatch for the point; the
    /// builtin default runs only while nothing is registered. Process plugins register stages
    /// through `components.stages` and are rebuilt by [`Self::reload_plugin_stages`].
    pub fn register_stage(
        &self,
        point: crate::pipeline::StagePoint,
        handler: Arc<dyn crate::pipeline::StageHandler>,
        priority: i32,
    ) {
        self.stages.register(point, handler, priority);
    }

    /// Rebuild the process-plugin stage registrations from the loaded plugin set and return the
    /// declarations that were refused. Called at boot and after every plugin mutation, so a
    /// disabled plugin's stage handler stops dispatching on the next turn.
    pub(crate) fn reload_plugin_stages(&self) -> Vec<crate::pipeline::StageRejection> {
        let plugins = self.plugins.lock().unwrap_or_else(|e| {
            eprintln!("vikram: plugins lock mutex poisoned; recovering");
            e.into_inner()
        });
        self.stages.reload_plugin_stages(&plugins)
    }

    /// Dispatch one hook context through the chain. Blocking work (a process hook) happens on the
    /// caller's thread, which is why call sites use `spawn_blocking`.
    pub fn dispatch_hook(&self, ctx: &crate::hooks::HookContext) -> crate::hooks::HookOutcome {
        self.hooks
            .read()
            .unwrap_or_else(|e| {
                eprintln!("vikram: hooks lock mutex poisoned; recovering");
                e.into_inner()
            })
            .dispatch(ctx)
    }

    /// Journal what a dispatched hook outcome did, the same record the turn loop's `run_hook`
    /// writes. Callers that already ran [`Self::dispatch_hook`] use this; synchronous lifecycle
    /// sites use [`Self::dispatch_hook_journaled`].
    pub(crate) fn journal_hook(
        &self,
        session: &SessionId,
        point: &str,
        outcome: &crate::hooks::HookOutcome,
    ) {
        if outcome.applied.is_empty() {
            return;
        }
        self.journal(
            session,
            RecordKind::Hook,
            serde_json::json!({
                "point": point,
                "applied": outcome
                    .applied
                    .iter()
                    .map(|entry| serde_json::json!({
                        "plugin": entry.plugin,
                        "effect": entry.effect,
                    }))
                    .collect::<Vec<_>>(),
            }),
        );
    }

    /// Dispatch a hook from synchronous runtime code — session lifecycle and delegation run on
    /// paths with no async boundary to move a process hook onto, so the caller's thread blocks
    /// for at most `HOOK_TIMEOUT` per hook, the bound every dispatch already has.
    pub(crate) fn dispatch_hook_journaled(
        &self,
        session: &SessionId,
        ctx: &crate::hooks::HookContext,
    ) -> crate::hooks::HookOutcome {
        let point = ctx.point.as_str().to_owned();
        let outcome = self.dispatch_hook(ctx);
        self.journal_hook(session, &point, &outcome);
        outcome
    }
}

/// Run one lifecycle stage from a synchronous store path and apply the v1 veto policy.
///
/// Lifecycle stages observe store operations that already have honest failure semantics, so a
/// handler error is published as an event and never fails the operation. [`StageOutcome::Refused`]
/// vetoes only where `vetoable` — today that is `session_lifecycle`/`create` alone; everywhere
/// else a refusal is surfaced as a warning and the operation proceeds unchanged. `Err(reason)`
/// is returned only for an honored veto.
/// Whether a journal record opens a turn — a user message. Used to cut a replayed window back to
/// something a model can read: a window that starts on a tool result whose call is outside it, or
/// on an answer whose question is, is not a transcript.
fn is_turn_opening(record: &vikram_contracts::JournalRecord) -> bool {
    record.kind == RecordKind::Message
        && record
            .payload
            .get("message")
            .and_then(|raw| serde_json::from_value::<Message>(raw.clone()).ok())
            .is_some_and(|message| message.role == Role::User)
}

/// The journal window boot replays for one session: its newest `limit` records, cut back to the
/// first turn opening so a rehydrated transcript never begins mid-turn. A journal shorter than the
/// window replays exactly as it always did, and a window with no boundary in it — a single turn with
/// more records than the whole window — falls back to the full journal rather than handing the
/// runtime a suffix it cannot interpret.
fn replay_boot_transcript(
    store: &vikram_store::Store,
    session: &SessionId,
    limit: usize,
) -> vikram_store::Result<Vec<vikram_contracts::JournalRecord>> {
    let tail = store.replay_messages_tail(session, limit)?;
    if tail.is_empty() || tail.first().map(|record| record.seq) == Some(1) {
        return Ok(tail);
    }
    match tail.iter().position(is_turn_opening) {
        Some(start) => Ok(tail[start..].to_vec()),
        None => store.replay_messages(session),
    }
}

/// Put a stored session's transcript back on its runtime, receipts included.
///
/// Journal replay restores the conversation without re-applying any effect: the journal is a
/// record, not a queue. The turn durations ride along because a receipt outlives the process that
/// measured it and the journal is the only place that outlives the process.
fn hydrate_transcript(session: &SessionRuntime, records: Vec<vikram_contracts::JournalRecord>) {
    // Verification evidence rides the same journal: rebuild the bounded ledger before the
    // transcript projection consumes the records. `replay_transcript` ignores the kind.
    crate::turn::replay_verify_evidence(&session.id, &records);
    // A declared delegation category is journaled as a status record at spawn; recover it here
    // so a session restored after a restart still categorizes its experiences by declaration.
    // The marker sits at the journal's head, so a bounded tail replay can miss it — that
    // degrades to the tool-derived category, never to a wrong one.
    if let Some(category) = records.iter().find_map(|record| {
        if record.kind != RecordKind::Status {
            return None;
        }
        record
            .payload
            .get("delegation_category")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    }) {
        session.set_declared_category(Some(category));
    }
    if records.is_empty() {
        return;
    }
    let (messages, durations) = crate::compaction::replay_transcript(
        records
            .into_iter()
            .map(|record| (record.seq, record.ts_ms, record.kind, record.payload)),
    );
    *session.messages.lock().unwrap_or_else(|e| {
        eprintln!("vikram: runtime messages lock mutex poisoned; recovering");
        e.into_inner()
    }) = messages;
    *session.turn_times.lock().unwrap_or_else(|e| {
        eprintln!("vikram: runtime turn times lock mutex poisoned; recovering");
        e.into_inner()
    }) = durations;
}

fn dispatch_lifecycle_stage(
    inner: &Arc<RuntimeInner>,
    point: crate::pipeline::StagePoint,
    session: &Arc<SessionRuntime>,
    request_text: &str,
    payload: crate::pipeline::StagePayload,
    vetoable: bool,
) -> std::result::Result<(), String> {
    match crate::pipeline::run_lifecycle_stage(inner, point, session, request_text, payload) {
        Ok(crate::pipeline::StageOutcome::Done) => Ok(()),
        // `Pass` is resolved inside the registry's handler chain and never reaches a caller;
        // surface it as an event rather than failing the store operation.
        Ok(crate::pipeline::StageOutcome::Pass) => {
            inner.emit(RuntimeEvent::Error {
                text: format!(
                    "the `{}` stage passed without a handler resolving it",
                    point.as_str()
                ),
            });
            Ok(())
        }
        Ok(crate::pipeline::StageOutcome::Refused(reason)) if vetoable => Err(reason),
        Ok(crate::pipeline::StageOutcome::Refused(reason)) => {
            inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "the `{}` stage refused, but this operation only observes: {reason}",
                    point.as_str()
                ),
            });
            Ok(())
        }
        Err(err) => {
            inner.emit(RuntimeEvent::Error {
                text: err.to_string(),
            });
            Ok(())
        }
    }
}

/// Keeps that count honest even if the review task panics.
struct LearningGuard(Arc<AtomicU64>);

impl Drop for LearningGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A source of the message count a memory nudge is keyed on. Keeps `memory_nudge_due` usable
/// with a session handle, an `Arc` to one, or a session id that has to be looked up.
pub(crate) trait MemoryNudgeSession {
    fn message_count(&self, inner: &RuntimeInner) -> usize;
}

impl MemoryNudgeSession for crate::session::SessionRuntime {
    fn message_count(&self, _inner: &RuntimeInner) -> usize {
        self.messages().len()
    }
}

impl MemoryNudgeSession for std::sync::Arc<crate::session::SessionRuntime> {
    fn message_count(&self, _inner: &RuntimeInner) -> usize {
        self.messages().len()
    }
}

impl MemoryNudgeSession for vikram_contracts::SessionId {
    fn message_count(&self, inner: &RuntimeInner) -> usize {
        inner.session(self).map(|s| s.messages().len()).unwrap_or(0)
    }
}

impl RuntimeInner {
    pub fn emit(&self, event: RuntimeEvent) {
        self.bus.publish(event);
    }

    /// Publish a structured activity against the session it belongs to. The event carries no
    /// position in the transcript — the interface files it under that session's activity rows.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_activity(
        &self,
        session: &SessionId,
        kind: crate::types::ActivityKind,
        summary: impl Into<String>,
        bot: Option<BotId>,
        parent_agent: Option<BotId>,
        ok: bool,
    ) {
        let seq = self.activity_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.emit(RuntimeEvent::Activity(crate::types::ActivityEvent {
            id: format!("activity-{seq}"),
            kind,
            bot,
            parent_agent,
            session: session.clone(),
            turn: None,
            call: None,
            summary: summary.into(),
            resource: None,
            content: None,
            detail: None,
            exit_code: None,
            ok,
            duration_ms: None,
            metadata: None,
            seq,
        }));
    }

    pub fn session(&self, id: &SessionId) -> Option<Arc<SessionRuntime>> {
        self.sessions
            .lock()
            .expect("sessions lock")
            .iter()
            .find(|s| s.id == *id)
            .cloned()
    }

    pub fn session_list(&self) -> Vec<Arc<SessionRuntime>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime sessions lock mutex poisoned; recovering");
                e.into_inner()
            })
            .clone()
    }

    pub fn memory_providers(&self) -> std::sync::MutexGuard<'_, crate::MemoryProviderManager> {
        self.memory_providers.lock().unwrap_or_else(|e| {
            eprintln!("vikram: memory providers lock mutex poisoned; recovering");
            e.into_inner()
        })
    }

    pub fn publish_session(&self, session: &SessionRuntime) {
        self.emit(RuntimeEvent::SessionUpdated(session.snapshot()));
    }

    pub fn publish_bot(&self, bot: &ManagedBot) {
        self.emit(RuntimeEvent::BotChanged(bot.snapshot()));
    }

    pub fn touch(&self, session: &SessionRuntime) {
        let _ = self
            .store
            .touch_session(&session.id, session.updated_ms.load(Ordering::Relaxed));
    }

    /// Whether this session has crossed a memory-nudge boundary: its message count is a positive
    /// multiple of the configured `memory_nudge_interval`. A zero interval never nudges.
    pub fn memory_nudge_due<S: MemoryNudgeSession>(&self, session: &S) -> bool {
        let interval = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .memory_nudge_interval;
        if interval == 0 {
            return false;
        }
        let count = session.message_count(self) as u64;
        count > 0 && count.is_multiple_of(interval)
    }

    /// The evaluator for this runtime: the operator's saved rules first, then the built-in
    /// conventions, under a floor neither tier can widen.
    pub fn policy(&self) -> Policy {
        self.policy_for_root(&self.workspace_root)
    }

    /// The same evaluator with a different floor root. A session bound to another project must
    /// be judged against that project, not against the directory the process happened to boot in,
    /// or its writes would be denied as escapes from a tree it is not in.
    pub fn policy_for_root(&self, workspace_root: &Path) -> Policy {
        let saved = self
            .rules
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime rules lock mutex poisoned; recovering");
                e.into_inner()
            })
            .snapshot();
        let config = self.config.read().unwrap_or_else(|e| e.into_inner());
        builtin_policy(&config, workspace_root, self.mode(), saved)
    }

    pub fn mode(&self) -> PermissionMode {
        *self.mode.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime mode lock mutex poisoned; recovering");
            e.into_inner()
        })
    }

    /// The model name every request is built with. Live, because the interface can pick one at any
    /// moment; the provider object owns the endpoint and the key, not the choice.
    pub fn model(&self) -> String {
        self.model
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime model lock mutex poisoned; recovering");
                e.into_inner()
            })
            .clone()
    }

    /// The model the selected main agent declares for itself, if it declares one. A persona that
    /// names a model runs on it; a machine with no persona selected keeps the global setting.
    pub fn persona_model(&self) -> Option<String> {
        let identity = self.store.get_active_identity().ok()?;
        let entity = self
            .store
            .get_entity(identity.main_agent.as_ref()?)
            .ok()??;
        let model = entity.model?;
        let model = model.trim();
        if model.is_empty() {
            None
        } else {
            Some(model.to_owned())
        }
    }

    /// The selected persona as a skill folder: its slug and which family it belongs to, so the
    /// turn can look in `<home>/agents/<slug>/skills` as well as the shared directories.
    pub fn active_persona_skills(&self) -> Option<(String, vikram_skills::PersonaKind)> {
        let identity = self.store.get_active_identity().ok()?;
        let entity = self
            .store
            .get_entity(identity.main_agent.as_ref()?)
            .ok()??;
        let kind = match entity.kind {
            vikram_store::EntityKind::MainAgent => vikram_skills::PersonaKind::MainAgent,
            vikram_store::EntityKind::Agent => vikram_skills::PersonaKind::Agent,
            vikram_store::EntityKind::Bot => vikram_skills::PersonaKind::Bot,
        };
        let slug = entity.slug.trim();
        if slug.is_empty() {
            return None;
        }
        Some((slug.to_owned(), kind))
    }

    /// The persona-aware skill catalogue for the prompt. Provider steps share one cached
    /// discovery: the registry is rebuilt only when the skill roots' metadata fingerprint
    /// changes, and `changed` tells the caller to emit `SkillsChanged` exactly then.
    pub(crate) fn skill_catalog(
        &self,
        persona: Option<(&str, vikram_skills::PersonaKind)>,
    ) -> crate::skills::SkillCatalog {
        let home = crate::config::vikram_home();
        let key = persona.map(|(slug, kind)| (slug.to_owned(), kind));
        let persona_ref = key.as_ref().map(|(slug, kind)| (slug.as_str(), *kind));
        let fingerprint = vikram_skills::discovery::fingerprint_for_workspace(
            &self.workspace_root,
            &home,
            persona_ref,
        );
        let mut guard = self.skill_catalog_cache.lock().unwrap_or_else(|e| {
            eprintln!("vikram: skill catalog lock mutex poisoned; recovering");
            e.into_inner()
        });
        if let Some(cached) = guard.as_ref()
            && cached.workspace_root == self.workspace_root
            && cached.persona == key
            && cached.fingerprint == fingerprint
        {
            return crate::skills::SkillCatalog {
                registry: Arc::clone(&cached.registry),
                fingerprint,
                changed: false,
            };
        }
        let registry = Arc::new(SkillRegistry::for_workspace_and_persona(
            &self.workspace_root,
            &home,
            persona_ref,
        ));
        *guard = Some(crate::skills::SkillCatalogCache {
            workspace_root: self.workspace_root.clone(),
            persona: key,
            fingerprint,
            registry: Arc::clone(&registry),
        });
        crate::skills::SkillCatalog {
            registry,
            fingerprint,
            changed: true,
        }
    }

    /// The selector's activation plan for one turn, computed once and reused by every
    /// provider step. Keyed by turn id and invalidated with the catalog fingerprint, so a
    /// mid-turn skill change reselects on the next step.
    pub(crate) fn skill_activation(
        &self,
        turn: &str,
        request_text: &str,
        fingerprint: u64,
        registry: &SkillRegistry,
    ) -> crate::skills::SkillActivation {
        let mut guard = self.skill_activations.lock().unwrap_or_else(|e| {
            eprintln!("vikram: skill activations lock mutex poisoned; recovering");
            e.into_inner()
        });
        if let Some(cached) = guard.get(turn)
            && cached.fingerprint == fingerprint
        {
            return cached.activation.clone();
        }
        let activation = registry.activation_for(request_text);
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(
            turn.to_owned(),
            crate::skills::SkillActivationCache {
                fingerprint,
                activation: activation.clone(),
            },
        );
        activation
    }

    /// The code-index context already computed for `turn`, if any step of it ran retrieval.
    pub(crate) fn cached_turn_codeindex(&self, turn: &str) -> Option<Option<String>> {
        self.turn_codeindex
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(turn)
            .cloned()
    }

    /// Remember one turn's retrieval result. Empty (`None`) is remembered too: a turn whose query
    /// found nothing must not rescan the tree on every step to learn that again.
    pub(crate) fn cache_turn_codeindex(&self, turn: &str, text: Option<String>) {
        let mut guard = self
            .turn_codeindex
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(turn.to_owned(), text);
    }

    /// The model a session starts on: the selected persona's own model when it declares one, and
    /// the global setting otherwise. Resolved once, at creation, so a persona selected mid-session
    /// never rewrites the endpoint a live conversation is already talking to.
    pub fn default_model(&self) -> String {
        self.persona_model().unwrap_or_else(|| self.model())
    }

    /// The next job the daemon has scheduled, as one line, when its tables exist.
    ///
    /// The scheduler lives in another process and shares this database; a machine that never
    /// scheduled anything has no table at all, which is not worth reporting. Best-effort throughout:
    /// a lookahead is a courtesy, and losing it must never make opening a session look like a fault.
    pub fn next_scheduled_job(&self) -> Option<String> {
        let path = crate::config::database_path();
        if !path.exists() {
            return None;
        }
        let conn = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        let (name, next): (String, i64) = conn
            .query_row(
                "SELECT name, next_run_ms FROM daemon_jobs \
                 WHERE enabled = 1 AND next_run_ms IS NOT NULL \
                 ORDER BY next_run_ms ASC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()?;
        Some(format!(
            "{name} {}",
            relative_time(next.max(0) as u64, now_ms())
        ))
    }

    /// The whole decision for one request, in one place: the evaluator answers what the rules say,
    /// then the posture in force decides what to do with a prompt. Both entry points — the turn
    /// loop and the kernel dispatch — go through this, so a view cannot invent its own gate.
    pub fn judge(&self, request: &PermissionRequest) -> Decision {
        self.judge_at_depth(request, 0)
    }

    /// The same decision, evaluated at a delegation depth. The mandatory floor's
    /// `max_delegation_depth` veto only exists in the depth-aware path, so a session that is
    /// already deep must be judged here — `judge` alone would let it keep delegating.
    pub fn judge_at_depth(&self, request: &PermissionRequest, depth: u32) -> Decision {
        self.judge_scoped(request, &CapabilityScope::unrestricted(), depth)
    }

    /// The whole decision under one session's capability envelope. `Deny` is final in
    /// `PermissionMode::resolve`, so no posture — not even `bypass` — can widen a scope denial,
    /// and both gate entry points come through here, so a view cannot invent its own answer.
    pub fn judge_scoped(
        &self,
        request: &PermissionRequest,
        scope: &CapabilityScope,
        depth: u32,
    ) -> Decision {
        self.judge_scoped_at_root(request, scope, depth, &self.workspace_root)
    }

    /// The same decision anchored to a session's own root: the execute-path check and the floor
    /// both use `workspace_root`, so a session bound to another project is judged against the tree
    /// it actually works in rather than the boot directory.
    pub fn judge_scoped_at_root(
        &self,
        request: &PermissionRequest,
        scope: &CapabilityScope,
        depth: u32,
        workspace_root: &Path,
    ) -> Decision {
        // A scope can only be enforced on what a request names. `Execute` verbs name a command,
        // not a path, so they are read here — before the tiers, so neither an operator allow rule
        // nor a posture can widen a scope a worker's brief earned.
        if let Some(reason) = crate::exec_scope::escape(scope, request, workspace_root) {
            return Decision::Deny { reason };
        }
        let policy = self.policy_for_root(workspace_root);
        let raw = policy.evaluate_scoped(request, scope, depth);
        let listed = policy.has_allow(request);
        let root = workspace_root.to_string_lossy().into_owned();
        self.mode().resolve(
            raw,
            request,
            Posture {
                workspace_root: Some(&root),
                listed,
            },
        )
    }

    /// Move to a posture, refused by the layers above this runtime if it is not available.
    pub fn set_mode(&self, mode: PermissionMode) -> Result<()> {
        if let Some((rule, layer)) = self.availability.refusal(mode) {
            return Err(RuntimeError::Denied(format!(
                "mode `{mode}` is refused by {layer}: `{rule}`"
            )));
        }
        *self.mode.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime mode lock mutex poisoned; recovering");
            e.into_inner()
        }) = mode;
        Ok(())
    }

    /// Register an `ask_user` request and hand back the receiver the turn loop blocks on.
    /// Registering before the event is emitted means an answer can never arrive early and be lost.
    pub fn open_question(&self, request_id: &str) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        self.questions
            .lock()
            .expect("questions lock")
            .insert(request_id.to_owned(), tx);
        rx
    }

    /// Drop a question that was answered elsewhere or abandoned by a cancelled turn.
    pub fn close_question(&self, request_id: &str) {
        self.questions
            .lock()
            .expect("questions lock")
            .remove(request_id);
    }

    pub fn journal(&self, session: &SessionId, kind: RecordKind, payload: serde_json::Value) {
        // Committed conversation text is mirrored into the FTS index so `session.search` can find
        // what was said, not just what a session was titled. Tool, status and compaction records
        // stay out: they are noise in a prose search.
        let transcript = if kind == RecordKind::Message {
            payload
                .get("message")
                .and_then(|raw| serde_json::from_value::<Message>(raw.clone()).ok())
                .map(|message| message.text_body())
                .filter(|text| !text.trim().is_empty())
        } else {
            None
        };
        let record = vikram_contracts::NewRecord::new(session.clone(), kind, payload).at(now_ms());
        match self.store.journal().append(&record) {
            Ok(_) => {
                if let Some(text) = transcript {
                    let _ = self.store.index_session_text(session, &text);
                }
            }
            Err(err) => self.emit(RuntimeEvent::Error {
                text: format!("journal append failed: {err}"),
            }),
        }
    }

    pub fn metrics(&self) -> Metrics {
        let sessions = self.session_list();
        // One session is the one the operator is looking at; the meter reports the largest live
        // transcript rather than an average of everything that exists.
        let status = self.context_status();
        let context_used = status.as_ref().map(|s| s.used).unwrap_or(0);
        let context_window = status.as_ref().map(|s| s.window);
        let context_measured = status.as_ref().is_some_and(|s| s.measured);
        let limit_assumed = status
            .as_ref()
            .is_some_and(|s| s.limits_source == crate::context_engine::LimitsSource::Assumed);
        let compactions: u64 = sessions.iter().map(|s| s.folds()).sum();
        let context_window = context_window.or(self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context_window);
        let turn_elapsed_ms = sessions
            .iter()
            .filter_map(|s| s.turn_elapsed_ms(now_ms()))
            .max()
            .or(*self.last_turn_ms.lock().unwrap_or_else(|e| {
                eprintln!("vikram: runtime turn metric mutex poisoned; recovering");
                e.into_inner()
            }));
        let mcp = self.mcp.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime mcp lock mutex poisoned; recovering");
            e.into_inner()
        });
        let plugins = self.plugins.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime plugins lock mutex poisoned; recovering");
            e.into_inner()
        });
        // One guard, one acquisition: `skills_discovered` and `skills_loaded` both read this
        // registry, and locking it twice inside the struct literal deadlocks because the first
        // temporary guard is not dropped until the whole expression ends.
        let (skills_discovered, skills_loaded) = {
            let skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
            (
                skills.count(),
                skills.skills().iter().filter(|s| s.loaded).count(),
            )
        };
        Metrics {
            model: {
                let live = self.model();
                if live.is_empty() {
                    sessions.iter().find_map(|s| s.model())
                } else {
                    Some(live)
                }
            },
            // The sidebar names the endpoint the operator chose, not the dialect we speak to it:
            // `openai-compat` is true of a dozen providers and answers no question anyone asks.
            provider: {
                let config = self.config.read().unwrap_or_else(|e| e.into_inner());
                let name = crate::providers::display_name(&config.provider, &config.base_url);
                (!name.is_empty()).then_some(name)
            },
            context_used,
            context_window,
            context_measured,
            context_limit_assumed: limit_assumed,
            context_compactions: compactions,
            context_usable: status.as_ref().map(|s| s.usable).unwrap_or(0),
            turn_elapsed_ms,
            elapsed_ms: now_ms().saturating_sub(self.started_ms),
            tokens_per_sec: *self.last_tokens_per_sec.lock().unwrap_or_else(|e| {
                eprintln!("vikram: runtime tps metric mutex poisoned; recovering");
                e.into_inner()
            }),
            background_tasks: self.tasks.running_count(),
            mcp_connected: mcp.connected_count(),
            mcp_configured: mcp.configured_count(),
            plugins_loaded: plugins.loaded(),
            plugins_installed: plugins.installed(),
            bots_active: self.bots.active_count(),
            skills_discovered,
            skills_loaded,
            thinking: self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .thinking,
        }
    }

    pub fn publish_metrics(&self) {
        self.emit(RuntimeEvent::Metrics(self.metrics()));
    }

    /// Publish a live figure while a turn is still streaming.
    ///
    /// `finish` writes the authoritative rate when the turn ends; without this the meter shows the
    /// previous turn's rate until then, which reads as a stale number rather than a live one.
    pub fn note_stream_progress(&self, elapsed: std::time::Duration, output_tokens: u64) {
        let rate = if output_tokens > 0 && !elapsed.is_zero() {
            Some(output_tokens as f64 / elapsed.as_secs_f64())
        } else {
            None
        };
        *self
            .last_tokens_per_sec
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = rate;
        self.publish_metrics();
    }

    /// The fixed cost of a request: tool schemas plus the system messages built for this turn.
    ///
    /// The prefix is measured with the session's estimator and the schemas with the pinned one the
    /// admission ceiling uses, so the number the operator sees and the number the gate bound on are
    /// the same figure; a session's learned ratio never moves the schema half.
    fn request_overhead(
        &self,
        estimator: &crate::context_engine::TokenEstimator,
        prefix: &[Message],
    ) -> u64 {
        self.tool_schema_tokens(estimator) + estimator.estimate_messages(prefix)
    }

    /// What the tool declarations cost in every request, on their own. Surfaced separately because
    /// it is the one part of the overhead an operator can actually shrink, by disabling a server.
    ///
    /// The session estimator is accepted but not consulted: a schema block is priced by the one
    /// owner at the top of the calibration clamp, so the number an operator sees here is the same
    /// number the admission ceiling bound on. Letting the learned ratio move it would make the
    /// budget disagree with the gate again.
    pub fn tool_schema_tokens(&self, _estimator: &crate::context_engine::TokenEstimator) -> u64 {
        crate::context_engine::tool_schema_tokens(&self.tools.specs_for_mode(self.mode()))
    }

    /// Whether a provider failure is the recoverable "you sent me too much" kind.
    pub(crate) fn context_limit_error(&self, text: &str) -> bool {
        let lower = text.to_lowercase();
        [
            "context_length_exceeded",
            "context length",
            "maximum context",
            "context window",
            "too many tokens",
            "prompt is too long",
            "input is too long",
            "reduce the length",
            "exceeds the model",
            "exceeds available",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    }

    /// The dialectic supplement (layer 2) for this turn's prefix, or nothing at all.
    /// Layer 1 is [`Self::retrieved_memory_detailed`] (base context); layer 2 is the user model
    /// derived heuristically from earlier turns. Both are host-assembled, budgeted, and
    /// labelled so the context meter can price them separately.
    pub fn dialectic_supplement(&self) -> Option<String> {
        self.dialectic.supplement()
    }

    /// The operator's durable memory files (MEMORY.md + USER.md) as one labelled block, or
    /// nothing when both are empty. Captured once per process by [`MemoryFile::snapshot`], so
    /// the prefix stays byte-stable across turns and a provider's prompt cache survives.
    pub fn memory_snapshot(&self) -> Option<String> {
        let block = self.memory_providers().build_system_prompt();
        if block.trim().is_empty() {
            None
        } else {
            Some(block)
        }
    }

    /// One line about the machine this runs on, read from the host profile the evolution probes
    /// keep. Re-read from the store on every call so a reading a self-check pass refreshed is
    /// what the next turn's prompt shows: the row is one small SQLite read at a once-per-turn
    /// call site, and the line only moves when a pass overwrites the row, so a provider's
    /// prompt cache is spent at most once per refresh interval, not per turn.
    pub fn machine_line(&self) -> Option<String> {
        let engine = self
            .learning
            .evolution
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let profile = engine.mapek.host_profile().ok()?;
        vikram_evolution::mapek::describe_host_profile(&profile)
    }

    /// Let the next prompt pick up a memory-file write made after the process started.
    pub fn refresh_memory_snapshot(&self) {
        self.memory_providers().refresh_snapshots();
    }

    /// Observe the just-finished user turn for the dialectic user model and persist any new
    /// insights. Runs on the configured cadence; local and deterministic, so it costs no
    /// model tokens. Returns the insights this observation produced so the caller can close
    /// loops the supplement alone cannot (a recurring-request suggestion becomes a staged
    /// skill proposal).
    pub fn observe_dialectic_turn(&self, user_text: &str) -> Vec<crate::dialectic::Insight> {
        let insights = self.dialectic.observe_turn(user_text);
        if insights.is_empty() {
            return insights;
        }
        let identity = self.store.get_active_identity().unwrap_or_else(|e| {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("identity unreadable, keeping the shared user model: {e}"),
            });
            Default::default()
        });
        let _ = self.dialectic.persist_for_identity(&self.memory, &identity);
        insights
    }

    /// Relevant long-term memory for this turn, inside the configured budget, or nothing at all.
    ///
    /// Terms come from the most recent instruction rather than the whole transcript, because the
    /// thing worth remembering is what the agent is being asked about now. Also returns the
    /// `scope:key` labels of the entries actually injected, so the learning pipeline can
    /// attribute a turn's outcome to the memories the model saw; entries trimmed by the
    /// budget are not listed.
    pub fn retrieved_memory_detailed(
        &self,
        session: &Arc<SessionRuntime>,
    ) -> Option<(String, Vec<String>)> {
        if !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .memory_retrieval
        {
            return None;
        }
        let estimator = session.estimator();
        let budget_tokens = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .memory_budget_tokens;
        let mut block = String::new();
        let mut injected: Vec<String> = Vec::new();
        let mut spent = 0u64;
        let transcript = session.messages();
        let query = transcript
            .iter()
            .rev()
            .find(|m| m.role == vikram_contracts::Role::User)
            .map(|m| m.text_body())
            .unwrap_or_default();
        if !query.trim().is_empty() {
            let terms = Self::retrieval_terms(&query);
            // A conversation may draw on shared `global` notes and its own; nothing else in the
            // shared table. Entity/user-scoped recall waits until the host assigns those scopes.
            let scopes = vec!["global".to_owned(), session.id.as_str().to_owned()];
            // Hybrid recall: BM25 (FTS5) + token overlap + recency/importance, MMR-reranked.
            // No local query embedding is available to the runtime (no cloud API is used), so
            // the cosine signal is skipped unless a future embedder supplies one.
            let opts = crate::HybridOptions::default();
            if let Ok(scored) = self.memory.hybrid_recall(&terms, &scopes, 8, &opts) {
                let mut entries: Vec<(String, String, String)> = scored
                    .into_iter()
                    .map(|s| (s.scope, s.key, s.value))
                    .collect();
                // Also pull free-form notes from MEMORY.md / USER.md (Hermes-style).
                let home = crate::config::vikram_home();
                let mf = crate::memory_files::memory_file(&home);
                let uf = crate::memory_files::user_file(&home);
                // Entries already carried by the frozen snapshot are not repeated: the block is
                // in every prompt, so a keyword match on it would only spend budget twice.
                let snapshot = self.memory_snapshot().unwrap_or_default();
                for (scope, e) in [("memory", mf), ("user", uf)] {
                    for entry in e.load() {
                        let lower = entry.to_lowercase();
                        if terms.iter().any(|t| lower.contains(&t.to_lowercase()))
                            && !snapshot.contains(entry.trim())
                        {
                            entries.push((scope.to_owned(), scope.to_owned(), entry));
                        }
                    }
                }
                // Reflection auto-apply writes correction-derived facts to the evolution
                // engine's layered memory under `agent:<id>` — a second store nothing else
                // reads. Same budget and same section; a value already injected above is
                // not repeated (auto-apply can land the same correction in both stores).
                let agent_id = session
                    .bot()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "main".to_owned());
                let engine = self.learning.evolution.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
                    e.into_inner()
                });
                // An empty query recalls the scope's most recent live entries: correction
                // memories are few and agent-scoped, so recency is the relevance signal.
                if let Ok(hits) = engine
                    .memory
                    .recall(Some(&format!("agent:{agent_id}")), "", 4)
                {
                    let mut known: std::collections::HashSet<String> = entries
                        .iter()
                        .map(|(_, _, value)| value.trim().to_owned())
                        .collect();
                    for hit in hits {
                        let value = hit.value.trim();
                        if value.is_empty() || !known.insert(value.to_owned()) {
                            continue;
                        }
                        entries.push(("evolution".to_owned(), hit.key.clone(), hit.value.clone()));
                    }
                }
                drop(engine);
                if !entries.is_empty() {
                    let mut memory_block = String::from(
                        "Relevant memory (durable notes from earlier sessions; may be stale, verify before relying on it):\n",
                    );
                    let mut memory_spent = estimator.estimate_text(&memory_block);
                    let mut used = 0usize;
                    for (scope, key, value) in entries {
                        let line = format!("- [{scope}] {key}: {value}\n");
                        let cost = estimator.estimate_text(&line);
                        if memory_spent + cost > budget_tokens {
                            break;
                        }
                        memory_spent += cost;
                        used += 1;
                        // File-shelf entries carry the shelf name as both scope and key.
                        let label = if key == scope {
                            format!("recall:{scope}:file")
                        } else {
                            format!("recall:{scope}:{key}")
                        };
                        injected.push(label);
                        memory_block.push_str(&line);
                    }
                    if used > 0 {
                        block.push_str(&memory_block);
                        spent = memory_spent;
                    }
                }
            }
            // An external memory provider's prefetch is the recall half of the extension
            // point: `queue_prefetch_all` warmed it at turn start and this is where its answer
            // lands, labelled apart from the builtin recall above so the model (and the
            // experience records behind `injected`) can tell the two stores apart.
            let provider_recall = self
                .memory_providers()
                .prefetch_external(&query, session.id.as_str());
            if !provider_recall.trim().is_empty() {
                let section = format!(
                    "External memory provider recall (a registered memory provider's own retrieval; may be stale, verify before relying on it):\n{provider_recall}\n"
                );
                let cost = estimator.estimate_text(&section);
                if spent + cost <= budget_tokens {
                    block.push_str(&section);
                    spent += cost;
                    injected.push("provider:external".to_owned());
                }
            }
        }
        // Experiences are write-mostly without this: the last few outcomes for this agent,
        // budgeted against whatever the memory lines left.
        let experience_lines = self.recent_experiences(session);
        if !experience_lines.is_empty() {
            let section = format!(
                "Recent experience (what earlier turns for this agent did; outcomes, not guarantees):\n{}\n",
                experience_lines.join("\n")
            );
            let cost = estimator.estimate_text(&section);
            if spent + cost <= budget_tokens {
                block.push_str(&section);
                spent += cost;
            }
        }
        // Standing relationships are small and always relevant: the head of the relation table
        // with its facts, against whatever budget the memory and experience lines left.
        let relations = self.known_relations();
        if !relations.is_empty() {
            let section = format!("{relations}\n");
            let cost = estimator.estimate_text(&section);
            if spent + cost <= budget_tokens {
                block.push_str(&section);
            }
        }
        if block.is_empty() {
            None
        } else {
            Some((block, injected))
        }
    }

    /// The active identity's relationship context — names, closeness, last-seen and recorded
    /// facts — or nothing when there is no active identity or no relations.
    fn known_relations(&self) -> String {
        let identity = self.store.get_active_identity().unwrap_or_default();
        let (Some(user), Some(profile)) = (identity.user, identity.profile) else {
            return String::new();
        };
        self.store
            .relation_context(&user, &profile, 10, crate::types::now_ms())
            .unwrap_or_default()
    }

    /// The last few experiences recorded for this session's agent, as compact outcome lines,
    /// or nothing when the evolution store has none to offer.
    fn recent_experiences(&self, session: &Arc<SessionRuntime>) -> Vec<String> {
        let agent_id = session
            .bot()
            .map(|id| id.to_string())
            .unwrap_or_else(|| "main".to_owned());
        let engine = self.learning.evolution.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
            e.into_inner()
        });
        let Ok(experiences) = engine.experience.list(Some(&agent_id), 3) else {
            return Vec::new();
        };
        drop(engine);
        experiences
            .iter()
            .map(|exp| {
                let request: String = exp.user_request.chars().take(120).collect();
                let mut line = format!(
                    "- {}: {request} -> {}",
                    exp.task_category,
                    exp.outcome.as_str()
                );
                if let Some(error) = exp.errors.first() {
                    let error: String = error.chars().take(120).collect();
                    line.push_str(&format!(" ({error})"));
                }
                line
            })
            .collect()
    }

    /// The instructions this conversation runs under: the active entity's own files when there is
    /// one, and always the workspace's `AGENTS.md`. Bounded by `context.project_budget_tokens`, so
    /// a large set of Markdown files cannot quietly eat the window a transcript needs.
    pub fn project_context(&self) -> Option<String> {
        let identity = self.store.get_active_identity().unwrap_or_default();
        let bundle = match identity
            .main_agent
            .as_ref()
            .and_then(|id| self.store.get_entity(id).ok().flatten())
        {
            Some(entity) => self.context.load_agent_or_bot(&entity),
            None => self.context.load_project(),
        };
        let text = bundle.render();
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    /// Content words worth matching on, longest first, capped so one broad instruction cannot
    /// pull in the entire memory table.
    pub(crate) fn retrieval_terms(query: &str) -> Vec<String> {
        const STOP: &[&str] = &[
            "the", "and", "with", "that", "this", "from", "have", "has", "are", "was", "were",
            "will", "would", "could", "should", "about", "into", "your", "you", "for", "not",
            "but", "can", "did", "does", "just", "please", "make", "them", "they", "their",
            "there", "then", "than", "here", "what", "when", "where", "which", "while", "all",
            "any", "some", "more", "most", "other", "each", "per", "use", "using", "used",
        ];
        let mut terms: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|word| word.len() >= 4 && !STOP.contains(word))
            .map(str::to_owned)
            .collect();
        terms.sort_by_key(|word| std::cmp::Reverse(word.len()));
        terms.dedup();
        terms.truncate(8);
        terms
    }

    /// This session's budget, resolved from the model it is actually talking to.
    pub fn context_budget(
        &self,
        session: &SessionRuntime,
        prefix: &[Message],
    ) -> crate::context_engine::ContextBudget {
        let estimator = session.estimator();
        let advertised = self
            .provider
            .read()
            .expect("provider lock")
            .as_ref()
            .and_then(|p| p.context_window());
        let limits = crate::context_engine::ModelLimits::resolve_with_margin(
            &self.model(),
            self.config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context_window,
            advertised,
            self.config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context
                .safety_margin_percent,
        );
        let budget = crate::context_engine::ContextBudget::new(
            limits,
            self.request_overhead(&estimator, prefix),
            self.config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .max_output_tokens
                .map(u64::from),
        );
        // A measured baseline only describes the model that produced it: after a model switch the
        // old figure would price the new model's prompt with the old model's tokenizer.
        match session.anchor() {
            Some(anchor) if anchor.model == self.model() => budget.with_anchor(anchor),
            _ => budget,
        }
    }

    /// Enforce the budget before a request is built, and return the transcript that may be sent.
    ///
    /// Two moves, in this order: fold the older conversation into a summary, then digest oversized
    /// tool results in the tail if folding alone left us over. Both are journaled and both are
    /// announced, because a context that quietly changed shape is a context nobody can reason about.
    /// The inputs every context decision needs: the session's estimator, the budget for this
    /// request, and the compaction policy from config.
    fn context_plan(
        &self,
        session: &Arc<SessionRuntime>,
        prefix: &[Message],
    ) -> (
        crate::context_engine::TokenEstimator,
        crate::context_engine::ContextBudget,
        crate::compaction::CompactionPolicy,
    ) {
        let estimator = session.estimator();
        let budget = self.context_budget(session, prefix);
        let policy = crate::compaction::CompactionPolicy::from_config(
            &self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context,
        );
        (estimator, budget, policy)
    }

    /// Dispatch one hook point from async runtime code. A process hook may block for up to
    /// `HOOK_TIMEOUT`, so the dispatch rides the blocking pool exactly like the turn loop's
    /// `run_hook`; the outcome is journaled under the point's name either way.
    async fn point_hook(
        self: &Arc<Self>,
        session: &Arc<SessionRuntime>,
        turn: &TurnId,
        point: crate::hooks::HookPoint,
        details: serde_json::Value,
    ) -> crate::hooks::HookOutcome {
        let ctx = crate::hooks::HookContext::new(point)
            .with_session(session.id.as_str())
            .with_turn(turn.as_str())
            .with_workspace(self.workspace_root.display().to_string())
            .with_model(self.model())
            .with_details(details);
        let point_name = point.as_str();
        let runtime = Arc::clone(self);
        let outcome = match tokio::task::spawn_blocking(move || runtime.dispatch_hook(&ctx)).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("a plugin hook could not be dispatched: {err}"),
                });
                crate::hooks::HookOutcome::default()
            }
        };
        self.journal_hook(&session.id, point_name, &outcome);
        outcome
    }

    /// Build the transcript to send, folding the old span with the model as its author.
    ///
    /// A fold is the one place the runtime rewrites its own history, so a keyword classifier is a
    /// poor author when a model is available: it loses the reasons behind a decision. This asks the
    /// model under an explicit retention instruction and falls back to the deterministic fold —
    /// announcing which path ran — when the answer is unusable.
    pub async fn prepare_context_with_model(
        self: &Arc<Self>,
        session: &Arc<SessionRuntime>,
        prefix: &[Message],
        turn: &TurnId,
    ) -> (Vec<Message>, crate::context_engine::ContextBudget) {
        use crate::compaction::should_compact;

        let (estimator, budget, policy) = self.context_plan(session, prefix);
        let mut transcript = session.messages();

        if self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .auto_compact
            && should_compact(&estimator, &transcript, &budget, &policy)
        {
            let pre_compact = self
                .point_hook(
                    session,
                    turn,
                    crate::hooks::HookPoint::PreCompact,
                    serde_json::json!({
                        "trigger": "auto",
                        "messages": transcript.len(),
                        "estimated_tokens": estimator.estimate_messages(&transcript),
                    }),
                )
                .await;
            if let Some(denied) = &pre_compact.effect.deny {
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("auto-compact vetoed by plugin: {denied}"),
                });
                let transcript = self.prune_tail(session, transcript, &estimator, &budget, &policy);
                return (transcript, budget);
            }
            let mut folded_report = None;
            let mut folded_now = false;
            // A fold speculated when the last turn ended is usually already answered: applying it
            // splices the summary over the same prefix it covered and keeps whatever the tail has
            // grown since. `apply_warm_fold` refuses a transcript that moved underneath it, and a
            // missing or invalid warm fold falls through to the inline path unchanged.
            let warm = self.take_warm_fold(&session.id).await;
            if let Some(outcome) = warm.and_then(|warm| {
                let through_seq = self
                    .store
                    .journal()
                    .last_seq(&session.id)
                    .ok()
                    .flatten()
                    .unwrap_or(0);
                crate::compaction::apply_warm_fold(
                    &estimator,
                    &transcript,
                    &budget,
                    through_seq,
                    &warm,
                )
            }) {
                let length_before = transcript.len();
                if let Some(folded) = self.apply_fold(
                    &session.id,
                    &outcome.messages,
                    &outcome.report,
                    length_before,
                ) {
                    folded_report = Some(outcome.report);
                    folded_now = true;
                    transcript = folded;
                }
            }
            if !folded_now {
                match self
                    .fold_once_with_model(&session.id, &transcript, &estimator, &budget, &policy)
                    .await
                {
                    Some((folded, report)) => {
                        folded_report = Some(report);
                        folded_now = true;
                        transcript = folded;
                    }
                    None => {
                        if let Some((folded, report)) =
                            self.fold_once(&session.id, &transcript, &estimator, &budget, &policy)
                        {
                            folded_report = Some(report);
                            folded_now = true;
                            transcript = folded;
                        }
                    }
                }
            }
            if folded_now {
                self.point_hook(
                    session,
                    turn,
                    crate::hooks::HookPoint::PostCompact,
                    serde_json::json!({
                        "trigger": "auto",
                        "messages": transcript.len(),
                        "report": folded_report.map(|report| serde_json::json!({
                            "folded": report.folded,
                            "kept": report.kept,
                            "before_tokens": report.before_tokens,
                            "after_tokens": report.after_tokens,
                        })),
                    }),
                )
                .await;
            }
        }

        let transcript = self.prune_tail(session, transcript, &estimator, &budget, &policy);
        (transcript, budget)
    }

    /// Digest oversized tool results in the tail, and complain loudly when compaction is off and
    /// the transcript is over budget. Folding happens before this: this is the cheaper second move.
    fn prune_tail(
        &self,
        session: &Arc<SessionRuntime>,
        mut transcript: Vec<Message>,
        estimator: &crate::context_engine::TokenEstimator,
        budget: &crate::context_engine::ContextBudget,
        policy: &crate::compaction::CompactionPolicy,
    ) -> Vec<Message> {
        use crate::compaction::prune_transcript;

        let usable = budget.usable_input();

        if transcript.len() > policy.keep_recent
            && let Some((pruned, replaced)) =
                prune_transcript(estimator, budget, &transcript, policy.tool_output_ceiling)
        {
            let saved = estimator
                .estimate_messages(&transcript)
                .saturating_sub(estimator.estimate_messages(&pruned));
            session.replace_messages(pruned.clone(), now_ms());
            self.emit(RuntimeEvent::ContextPruned {
                session: session.id.clone(),
                replaced,
                saved_tokens: saved,
            });
            transcript = pruned;
        }

        if !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .auto_compact
            && usable > 0
        {
            let used = crate::compaction::active_context_tokens(estimator, &transcript, budget);
            if used > usable {
                // Compaction is off, so the only honest move left is to say so rather than send a
                // request the provider will reject.
                self.emit(RuntimeEvent::Error {
                    text: format!(
                        "context is {used} tokens over a {usable}-token budget and auto-compaction is disabled"
                    ),
                });
            }
        }

        transcript
    }

    /// `/compact`: fold now, whether or not the meter has reached the trigger.
    pub fn compact_now(&self, session: &SessionId) -> Option<crate::compaction::CompactionReport> {
        let live = self.session(session)?;
        let estimator = live.estimator();
        let budget = self.context_budget(&live, &[]);
        let policy = crate::compaction::CompactionPolicy::from_config(
            &self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context,
        );
        let transcript = live.messages();
        let base = || {
            crate::hooks::HookContext::new(crate::hooks::HookPoint::PreCompact)
                .with_session(session.as_str())
                .with_workspace(self.workspace_root.display().to_string())
                .with_model(self.model())
        };
        let pre_compact = self.dispatch_hook_journaled(
            session,
            &base().with_details(serde_json::json!({
                "trigger": "manual",
                "messages": transcript.len(),
            })),
        );
        if let Some(denied) = &pre_compact.effect.deny {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("compact vetoed by plugin: {denied}"),
            });
            return None;
        }
        let folded = self.fold_once(session, &transcript, &estimator, &budget, &policy);
        if let Some((_, report)) = &folded {
            self.dispatch_hook_journaled(
                session,
                &crate::hooks::HookContext::new(crate::hooks::HookPoint::PostCompact)
                    .with_session(session.as_str())
                    .with_workspace(self.workspace_root.display().to_string())
                    .with_model(self.model())
                    .with_details(serde_json::json!({
                        "trigger": "manual",
                        "report": {
                            "folded": report.folded,
                            "kept": report.kept,
                            "before_tokens": report.before_tokens,
                            "after_tokens": report.after_tokens,
                        },
                    })),
            );
        }
        folded.map(|(_, report)| report)
    }

    /// Fold the transcript once, journal the marker, publish the result, and hand back what to send.
    ///
    /// `None` means nothing was folded: the span was too short, the relief too small, a cut would
    /// have split a tool call from its result, or this exact fold has already happened. The same
    /// routine serves the automatic trigger and `/compact`, so a manual fold is journalled,
    /// announced and guarded exactly like an automatic one.
    fn fold_once(
        &self,
        session: &SessionId,
        transcript: &[Message],
        estimator: &crate::context_engine::TokenEstimator,
        budget: &crate::context_engine::ContextBudget,
        policy: &crate::compaction::CompactionPolicy,
    ) -> Option<(Vec<Message>, crate::compaction::CompactionReport)> {
        let through_seq = self
            .store
            .journal()
            .last_seq(session)
            .ok()
            .flatten()
            .unwrap_or(0);
        let length_before = transcript.len();
        let (folded, report) =
            crate::compaction::compact(estimator, transcript, budget, policy, through_seq)?;
        let folded = self.apply_fold(session, &folded, &report, length_before)?;
        Some((folded, report))
    }

    /// Fold with the model writing the summary body.
    ///
    /// `None` means no fold happened at all (no provider, no journal, or the session refused a
    /// second fold) — not that the model's answer was unusable. An unusable answer still folds,
    /// deterministically, and says so.
    async fn fold_once_with_model(
        &self,
        session: &SessionId,
        transcript: &[Message],
        estimator: &crate::context_engine::TokenEstimator,
        budget: &crate::context_engine::ContextBudget,
        policy: &crate::compaction::CompactionPolicy,
    ) -> Option<(Vec<Message>, crate::compaction::CompactionReport)> {
        use crate::compaction::{FoldSource, compact_with_summarizer};

        let provider = self
            .provider
            .read()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
                e.into_inner()
            })
            .clone()?;
        let through_seq = self
            .store
            .journal()
            .last_seq(session)
            .ok()
            .flatten()
            .unwrap_or(0);
        let length_before = transcript.len();
        let model = provider.model().to_owned();

        let outcome = compact_with_summarizer(
            estimator,
            transcript,
            budget,
            policy,
            through_seq,
            |request| {
                let provider = Arc::clone(&provider);
                let model = model.clone();
                async move {
                    let prompt = format!("{}\n\n{}", request.instruction, request.transcript);
                    let completion = crate::provider::CompletionRequest {
                        model,
                        prefix_len: 1,
                        messages: vec![Message::user(prompt)],
                        tools: Vec::new(),
                        max_output_tokens: Some(
                            u32::try_from(request.max_tokens).unwrap_or(u32::MAX),
                        ),
                        cache_key: None,
                        effort: None,
                    };
                    collect_completion(&provider, completion, SUMMARY_TIMEOUT).await
                }
            },
        )
        .await?;

        if outcome.source == FoldSource::Deterministic
            && let Some(reason) = &outcome.fallback_reason
        {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "compaction: the model summary was unusable ({reason}); folded deterministically"
                ),
            });
        }
        let folded = self.apply_fold(session, &outcome.messages, &outcome.report, length_before)?;
        Some((folded, outcome.report))
    }

    /// Journal a fold, swap the live transcript, announce it. `None` refuses a duplicate fold.
    fn apply_fold(
        &self,
        session: &SessionId,
        folded: &[Message],
        report: &crate::compaction::CompactionReport,
        length_before: usize,
    ) -> Option<Vec<Message>> {
        let live = self.session(session)?;
        if !live.note_compaction(length_before) {
            return None;
        }
        let summary = folded.first()?.clone();
        self.journal_compaction(session, &summary, report);
        live.replace_messages(folded.to_vec(), now_ms());
        self.emit(RuntimeEvent::ContextCompacted {
            session: session.clone(),
            folded: report.folded,
            kept: report.kept,
            before_tokens: report.before_tokens,
            after_tokens: report.after_tokens,
            through_seq: report.through_seq,
        });
        Some(folded.to_vec())
    }

    /// Collect the fold speculated when this session's last turn ended, if one was started.
    /// Awaiting a finished handle costs nothing; one still in flight waits exactly as long as
    /// the inline summarizer call it replaces would have.
    async fn take_warm_fold(&self, session: &SessionId) -> Option<crate::compaction::WarmFold> {
        let handle = self
            .warm_folds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session)?;
        match handle.await {
            Ok(fold) => fold,
            Err(err) => {
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("a speculative compaction summary was lost: {err}"),
                });
                None
            }
        }
    }

    /// Start the summarizer half of a fold in the background once the transcript has crossed the
    /// compaction trigger, so the next `prepare_context_with_model` finds the round-trip already
    /// done. The budget is priced with an empty prefix — the tool schemas, the bulk of the
    /// overhead, are always counted — which can only err toward speculating a little early or a
    /// little late, never toward an invalid fold: `apply_warm_fold` re-checks everything against
    /// the real budget and transcript at apply time.
    pub(crate) fn maybe_speculate_fold(&self, session: &Arc<SessionRuntime>) {
        // The same gate `prepare_context_with_model` applies: speculating for a session whose
        // operator turned auto-compaction off would spend a provider call on a fold that can
        // never be applied.
        if !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .auto_compact
        {
            return;
        }
        let transcript = session.messages();
        let estimator = session.estimator();
        let budget = self.context_budget(session, &[]);
        let policy = crate::compaction::CompactionPolicy::from_config(
            &self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context,
        );
        if !crate::compaction::should_compact(&estimator, &transcript, &budget, &policy) {
            return;
        }
        {
            let folds = self.warm_folds.lock().unwrap_or_else(|e| e.into_inner());
            if folds.contains_key(&session.id) {
                return;
            }
        }
        let Some(provider) = self
            .provider
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return;
        };
        let model = provider.model().to_owned();
        let handle = self.executor.spawn(async move {
            crate::compaction::speculate_fold(
                &estimator,
                &transcript,
                &budget,
                &policy,
                |request| {
                    let provider = Arc::clone(&provider);
                    let model = model.clone();
                    async move {
                        let prompt = format!("{}\n\n{}", request.instruction, request.transcript);
                        let completion = crate::provider::CompletionRequest {
                            model,
                            prefix_len: 1,
                            messages: vec![Message::user(prompt)],
                            tools: Vec::new(),
                            max_output_tokens: Some(
                                u32::try_from(request.max_tokens).unwrap_or(u32::MAX),
                            ),
                            cache_key: None,
                            effort: None,
                        };
                        collect_completion(&provider, completion, SUMMARY_TIMEOUT).await
                    }
                },
            )
            .await
        });
        self.warm_folds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.id.clone(), handle);
    }

    /// Append the compaction marker. The summary is stored with the number of messages it folded,
    /// which is the forget range a replay needs to rebuild this exact transcript.
    fn journal_compaction(
        &self,
        session: &SessionId,
        summary: &Message,
        report: &crate::compaction::CompactionReport,
    ) {
        let payload = serde_json::json!({
            crate::compaction::COMPACTION_SUMMARY_KEY: summary,
            crate::compaction::COMPACTION_THROUGH_KEY: report.through_seq,
            crate::compaction::COMPACTION_FOLDED_KEY: report.folded,
            "before_tokens": report.before_tokens,
            "after_tokens": report.after_tokens,
        });
        self.journal(session, RecordKind::Compaction, payload);
        // Only after the marker is durable may the store prune the prefix it covers; a failure
        // here just means the journal keeps its folded originals a little longer.
        if let Err(err) = self
            .store
            .note_session_compaction(session, report.through_seq)
        {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("could not record the compaction prune point: {err}"),
            });
        }
        self.remember_session_recap(session, summary);
    }

    /// Keep the fold's summary in long-term memory, so the next session is not born blank.
    ///
    /// One recallable line per session, overwritten on every later fold of that session rather than
    /// accumulating. Best-effort by design: the fold is already durable, and losing a recap must not
    /// make a compaction look like it failed.
    fn remember_session_recap(&self, session: &SessionId, summary: &Message) {
        let body = summary.text_body();
        let body = body.trim();
        if body.is_empty() {
            return;
        }
        let title = self
            .session(session)
            .map(|live| live.title())
            .unwrap_or_default();
        let title = title.trim();
        let recap: String = body.chars().take(RECAP_CHARS).collect();
        let value = if title.is_empty() {
            recap
        } else {
            format!("{title} — {recap}")
        };
        let key = format!("session recap {session}");
        if let Err(err) = self
            .memory
            .save_with_embedding(&key, &value, "global", 0.6, None)
        {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("could not keep the session recap: {err}"),
            });
        }
    }

    /// The live context figure for the interface: the busiest session, with the provenance of both
    /// the number and the limit attached.
    ///
    /// `used` comes from the session's calibrated estimator plus, when the provider has
    /// reported usage, the measured anchor — never a `len()/4` heuristic. When neither a
    /// provider measurement nor a calibrated estimator is available the estimate is still
    /// produced by `context_engine` (character-based, documented there) rather than a
    /// byte-count shortcut here.
    pub fn context_status(&self) -> Option<crate::context_engine::ContextStatus> {
        let session = self
            .session_list()
            .into_iter()
            .max_by_key(|s| s.messages().len())?;
        let budget = self.context_budget(&session, &[]);
        let estimator = session.estimator();
        let transcript = session.messages();
        let used = crate::compaction::active_context_tokens(&estimator, &transcript, &budget);
        let measured = session.anchor().is_some();
        Some(crate::context_engine::ContextStatus::new(
            &budget, used, measured,
        ))
    }

    pub fn tool_context(&self) -> ToolContext {
        ToolContext::new(
            self.workspace_root.clone(),
            &self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .security
                .sandbox,
        )
    }

    /// The root a session's tools, policy and checkpoints use. An explicitly selected project
    /// wins; otherwise the session keeps the directory it was opened in, and only a session with
    /// neither falls back to the runtime's boot root. The store is read on demand so a
    /// `project select` from another process takes effect without a restart.
    pub fn session_root(&self, session: &SessionId) -> PathBuf {
        if let Ok(Some(row)) = self.store.get_session(session) {
            if let Some(project_id) = &row.project_id
                && let Ok(Some(project)) = self.store.get_project(project_id)
                && project.path.is_dir()
            {
                return project.path;
            }
            if row.cwd.is_dir() {
                return row.cwd;
            }
        }
        if let Some(live) = self.session(session) {
            let cwd = live.cwd();
            if cwd.is_dir() {
                return cwd;
            }
        }
        self.workspace_root.clone()
    }

    /// Mirror a durable `project select`/`disconnect` into the live session's displayed cwd. The
    /// store stays authoritative; this only keeps the status bar and the live snapshot from naming
    /// a directory the session no longer works in.
    pub fn sync_session_root(&self, session: &SessionId) {
        let root = self.session_root(session);
        if let Some(live) = self.session(session)
            && live.cwd() != root
        {
            live.set_cwd(&root, now_ms());
        }
    }

    /// A context that can reach this session's spool, so `output.read` resolves the handles the
    /// digests in this transcript advertise and nothing else.
    pub fn tool_context_for(&self, session: &SessionId) -> ToolContext {
        let mut context = self.tool_context();
        context.workspace_root = self.session_root(session);
        context.spill = crate::spill::Spill::for_session(self.workspace.home(), session);
        context.session = Some(session.clone());
        // Which bot is speaking, if any. A bot's notes belong to that bot, and to it alone.
        context.bot = self
            .session(session)
            .and_then(|live| live.bot())
            .map(|bot| bot.to_string());
        context
    }

    /// Worker records still unfinished anywhere below `session` in the delegation tree. A child
    /// that spawned workers of its own is not actually done when its own turn ends: the parent
    /// deserves to know the tree is still moving, the way OpenCode's subagent completion reports
    /// outstanding descendants instead of declaring the branch finished.
    fn outstanding_workers_below(
        &self,
        session: &SessionId,
    ) -> Vec<crate::orchestrator::WorkerRecord> {
        let records = self.workers.list();
        let parent_of: std::collections::HashMap<SessionId, SessionId> = records
            .iter()
            .map(|record| (record.session.clone(), record.parent.clone()))
            .collect();
        records
            .into_iter()
            .filter(|record| {
                if record.status.settled() {
                    return false;
                }
                // Walk the worker-session parent chain upward: a hit on `session` means this
                // worker hangs somewhere below the agent that just reported.
                let mut current = record.parent.clone();
                for _ in 0..32 {
                    if current == *session {
                        return true;
                    }
                    match parent_of.get(&current) {
                        Some(next) => current = next.clone(),
                        None => break,
                    }
                }
                false
            })
            .collect()
    }

    /// Deliver a delegated agent's bounded answer to the session that asked for it.
    ///
    /// The child's transcript stays its own; what the parent receives is the final statement, fitted
    /// to `context.delegation_budget_tokens` and journaled so it survives a restart of either session.
    /// `self: &Arc<Self>` because the `agent_lifecycle` stage's context holds the runtime as
    /// an `Arc`; the turn loop already calls through one.
    pub fn deliver_delegation(self: &Arc<Self>, parent: &SessionId, child: &SessionRuntime) {
        // The child's live `Arc` is captured before the reap below can drop it from the live
        // set; the `agent_lifecycle` stage observes through it at the end.
        let child_live = self.session(&child.id);
        let mut delivered = false;
        if let Some(parent_session) = self.session(parent) {
            let budget = self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context
                .delegation_budget_tokens;
            if let Some(answer) =
                crate::compaction::delegation_answer(&child.estimator(), &child.messages(), budget)
            {
                let mut text = format!(
                    "[VIKRAM delegation result] {} said:\n{answer}",
                    child.title()
                );
                let outstanding = self.outstanding_workers_below(&child.id);
                if !outstanding.is_empty() {
                    text.push_str("\n\nStill running below this agent:");
                    for record in &outstanding {
                        text.push_str(&format!("\n- {} ({})", record.id, record.status.as_str()));
                    }
                    text.push_str(
                        "\nTheir results arrive as their own delegation messages; do not wait on them here.",
                    );
                }
                let message = vikram_contracts::Message::text(
                    vikram_contracts::Role::System,
                    text,
                    vikram_contracts::Trust::Host,
                );
                parent_session.push_message(message.clone(), now_ms());
                self.journal(
                    parent,
                    RecordKind::Message,
                    serde_json::json!({"message": message}),
                );
                self.emit(RuntimeEvent::MessageCommitted {
                    session: parent.clone(),
                    message,
                });
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Info,
                    text: format!("{} answered", child.title()),
                });
                self.emit_activity(
                    parent,
                    crate::types::ActivityKind::Delegated,
                    format!("{} answered", child.title()),
                    child.bot(),
                    parent_session.bot(),
                    true,
                );
                self.publish_metrics();
                delivered = true;
            }
        }
        // A delegated session is one-shot: its answer has been handed over (or there was no
        // parent left to hand it to), so it is closed rather than left live forever — startup
        // only rehydrates `active` rows, and `closed` keeps the transcript browsable. Only a
        // real delegation (`depth > 0`) is reaped: a fork also carries `parent_session` but is
        // an ordinary conversation the operator keeps. A queued follow-up keeps it alive.
        if child.depth() > 0 && child.queue_len() == 0 {
            let _ = self.store.set_session_status(&child.id, "closed", now_ms());
            self.sessions
                .lock()
                .expect("sessions lock")
                .retain(|s| s.id != child.id);
            self.emit(RuntimeEvent::SessionClosed(child.id.clone()));
            self.dispatch_hook_journaled(
                &child.id,
                &crate::hooks::HookContext::new(crate::hooks::HookPoint::SessionEnd)
                    .with_session(child.id.as_str())
                    .with_workspace(self.workspace_root.display().to_string())
                    .with_model(self.model())
                    .with_text(child.title())
                    .with_details(serde_json::json!({"title": child.title()})),
            );
            self.publish_metrics();
        }
        self.dispatch_hook_journaled(
            &child.id,
            &crate::hooks::HookContext::new(crate::hooks::HookPoint::DelegationEnd)
                .with_session(child.id.as_str())
                .with_workspace(self.workspace_root.display().to_string())
                .with_model(self.model())
                .with_text(child.title())
                .with_details(serde_json::json!({
                    "parent": parent.as_str(),
                    "bot": child.bot().map(|bot| bot.to_string()),
                })),
        );
        // Stage: agent_lifecycle — observe-only. The answer is already durable in the parent's
        // transcript (or there was none to deliver); the reap above may have dropped the child
        // from the live set, which is why its `Arc` was captured at entry.
        if let Some(child_live) = child_live {
            let _ = dispatch_lifecycle_stage(
                self,
                crate::pipeline::StagePoint::AgentLifecycle,
                &child_live,
                &child.title(),
                crate::pipeline::StagePayload::AgentLifecycle(
                    crate::pipeline::AgentLifecyclePayload {
                        op: crate::pipeline::AgentLifecycleOp::Deliver,
                        agent: child.bot(),
                        parent: parent.clone(),
                        session: child.id.clone(),
                        task: String::new(),
                        delivered,
                    },
                ),
                false,
            );
        }
    }

    /// Digest a result the transcript cannot carry, keeping the full text addressable.
    ///
    /// The ceiling is `context.tool_output_ceiling`, so the operator's budget knob decides when a
    /// result is too big; the spooled text is what `output.read` serves back.
    pub fn spool_output_for_tool(
        &self,
        session: &SessionId,
        call_id: &str,
        tool_name: &str,
        content: String,
    ) -> String {
        use crate::compaction::{digest_spooled_output, digest_tool_output};
        let configured = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .tool_output_ceiling as usize;
        let ceiling = result_ceiling(tool_name, configured);
        let chars = content.chars().count();
        if chars <= ceiling {
            return content;
        }
        // Persist first: the handle is part of the digest's *first* line, and a marker that names
        // an unwritten copy would be a promise with nothing behind it.
        match crate::spill::Spill::for_session(self.workspace.home(), session)
            .write(call_id, &content)
        {
            Some(handle) => digest_spooled_output(&content, ceiling, &handle),
            None => format!(
                "{}\n\n[{} characters elided; no spool was available for this session]",
                digest_tool_output(&content, ceiling),
                chars - ceiling
            ),
        }
    }

    pub fn tools(&self) -> &crate::tools::ToolRegistry {
        &self.tools
    }

    /// `self: &Arc<Self>` because the `session_lifecycle` stage's context holds the runtime as
    /// an `Arc`; every caller already has one.
    pub fn create_session(self: &Arc<Self>, title: Option<String>) -> Result<Arc<SessionRuntime>> {
        let now = now_ms();
        // A session starts life named only when the caller actually named it. Otherwise it carries
        // the placeholder and stays `pending`, which is what lets the first real message earn it a
        // title. The old code derived a name from the session's position in the list, so identity
        // and label were tangled: deleting a session renumbered the ones behind it.
        let supplied = title.filter(|t| !t.trim().is_empty() && !titling::is_placeholder(t));
        let title = supplied
            .clone()
            .unwrap_or_else(|| titling::NEW_SESSION.to_owned());
        let model = self.default_model();
        let mut row = self
            .store
            .create_session(
                &title,
                &self.workspace_root,
                if model.is_empty() { None } else { Some(&model) },
                now,
            )
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        if supplied.is_none() {
            self.store
                .mark_session_title_pending(&row.id, vikram_store::TITLE_GENERIC)
                .map_err(|e| RuntimeError::Store(e.to_string()))?;
            row.title_source = vikram_store::TITLE_GENERIC.to_owned();
            row.title_status = vikram_store::TITLE_PENDING.to_owned();
        }
        // Stamp the ownership now so user/profile deletion cascades reach this session too.
        let identity = self.store.get_active_identity().unwrap_or_default();
        if let Some(user) = identity.user {
            self.store
                .set_session_user(&row.id, &user)
                .map_err(|e| RuntimeError::Store(e.to_string()))?;
        }
        if let Some(profile) = identity.profile {
            self.store
                .set_session_profile(&row.id, &profile)
                .map_err(|e| RuntimeError::Store(e.to_string()))?;
        }
        let session = Arc::new(SessionRuntime::from_row(row));
        // A session-start hook may refuse the session before it ever goes live; a refused row is
        // closed in the store so a restart does not resurrect it.
        let start = self.dispatch_hook_journaled(
            &session.id,
            &crate::hooks::HookContext::new(crate::hooks::HookPoint::SessionStart)
                .with_session(session.id.as_str())
                .with_workspace(self.workspace_root.display().to_string())
                .with_model(self.model())
                .with_text(session.title())
                .with_details(serde_json::json!({"title": session.title()})),
        );
        if let Some(reason) = &start.effect.deny {
            let _ = self.store.set_session_status(&session.id, "closed", now);
            return Err(RuntimeError::InvalidState(format!(
                "a plugin refused this session: {reason}"
            )));
        }
        // Stage: session_lifecycle — `create` is the one lifecycle operation a stage may veto.
        // The dispatch runs after the row and its runtime exist but before the session joins
        // the live set, so a refusal closes the row exactly like the hook denial above.
        if let Err(reason) = dispatch_lifecycle_stage(
            self,
            crate::pipeline::StagePoint::SessionLifecycle,
            &session,
            &session.title(),
            crate::pipeline::StagePayload::SessionLifecycle(
                crate::pipeline::SessionLifecyclePayload {
                    op: crate::pipeline::SessionLifecycleOp::Create,
                    session: session.id.clone(),
                    title: session.title(),
                },
            ),
            true,
        ) {
            let _ = self.store.set_session_status(&session.id, "closed", now);
            return Err(RuntimeError::InvalidState(format!(
                "a stage refused this session: {reason}"
            )));
        }
        self.sessions
            .lock()
            .expect("sessions lock")
            .push(Arc::clone(&session));
        self.memory_providers().initialize_all(session.id.as_str());
        self.emit(RuntimeEvent::SessionCreated(session.snapshot()));
        Ok(session)
    }

    pub fn status(&self) -> RuntimeStatus {
        let busy = self.session_list().iter().any(|s| s.is_busy()) || self.bots.active_count() > 0;
        if self
            .provider
            .read()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
                e.into_inner()
            })
            .is_none()
        {
            RuntimeStatus::Error("model not configured".into())
        } else if busy {
            RuntimeStatus::Active
        } else {
            RuntimeStatus::Idle
        }
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let mut sessions: Vec<SessionSnapshot> =
            self.session_list().iter().map(|s| s.snapshot()).collect();
        sessions.sort_by_key(|s| s.created_ms);
        StateSnapshot {
            status: self.status(),
            metrics: self.metrics(),
            sessions,
            bots: self.bots.snapshots(),
            rosters: self
                .rosters
                .list()
                .into_iter()
                .map(|t| HiveRosterSnapshot {
                    id: t.id.clone(),
                    name: t.name.clone(),
                    members: t.members.clone(),
                    session: None,
                    paused: false,
                    working: false,
                })
                .collect(),
            tasks: self.tasks.list(),
            workers: self
                .workers
                .list()
                .into_iter()
                .map(|record| crate::types::WorkerSnapshot {
                    id: record.id.as_str().to_owned(),
                    session: record.session.as_str().to_owned(),
                    parent: record.parent.as_str().to_owned(),
                    status: record.status.as_str().to_owned(),
                    attempts: record.attempts,
                    objective: record.brief.objective.trim().chars().take(120).collect(),
                    artifact: record.artifact.clone(),
                    notes_waiting: record.notes.len(),
                })
                .collect(),
            approvals: self
                .approvals
                .lock()
                .expect("approvals lock")
                .values()
                .map(|p| p.prompt.clone())
                .collect(),
            skills: crate::skills::SkillRegistry::for_workspace(&self.workspace_root)
                .skills()
                .into_iter()
                .map(|s| s.name)
                .collect(),
            workspace_root: self.workspace_root.clone(),
            mode: self.mode(),
        }
    }

    pub fn task_snapshot(&self, task: &BackgroundTask) {
        self.emit(RuntimeEvent::TaskChanged(task.clone()));
    }
}

#[derive(Clone)]
pub struct RuntimeHandle {
    pub(crate) inner: Arc<RuntimeInner>,
}

pub struct Runtime {
    handle: RuntimeHandle,
}

/// What one self-check found. Carried out of the blocking store read so the
/// notices are emitted on the async side.
pub(crate) struct SelfCheckReport {
    pub status: vikram_evolution::HealthStatus,
    pub issues: Vec<vikram_evolution::mapek::Issue>,
    pub opportunities: Vec<vikram_evolution::self_improvement::ImprovementOpportunity>,
    /// Why the opportunity scan returned what it did (empty evidence, or a
    /// summary of the evidence used). `None` when no scan ran.
    pub opportunity_note: Option<String>,
    /// Improvement executions the scan recorded for the top opportunity
    /// (analysis-only surfacing). 0 when no scan ran or nothing new qualified.
    pub improvement_executions: usize,
}

impl RuntimeInner {
    /// Mark the runtime as shutting down and wake the periodic self-check out of its interval
    /// wait. Returns `true` only for the first call; the flag itself is idempotent.
    pub(crate) fn begin_shutdown(&self) -> bool {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.shutdown_notify.notify_one();
        true
    }

    /// Boot the periodic self-check: one task, one interval, findings surface as
    /// [`RuntimeEvent::Notice`]s. The first tick fires immediately. Returns `false`
    /// when a check is already scheduled, so callers cannot double-schedule it.
    pub(crate) fn spawn_self_check(self: &Arc<Self>, interval: std::time::Duration) -> bool {
        if self.self_check_scheduled.swap(true, Ordering::SeqCst) {
            return false;
        }
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut tick: u64 = 0;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = inner.shutdown_notify.notified() => break,
                }
                if inner.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                tick += 1;
                inner.self_check_ticks.fetch_add(1, Ordering::SeqCst);
                inner
                    .self_check_tick(tick.is_multiple_of(SELF_CHECK_OPPORTUNITY_EVERY))
                    .await;
            }
        });
        true
    }

    async fn self_check_tick(self: &Arc<Self>, scan_opportunities: bool) {
        match self.run_self_check(scan_opportunities).await {
            Ok(report) => self.emit_self_check(report),
            Err(err) => self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("evolution self-check failed: {err}"),
            }),
        }
        self.maybe_run_evolution_cycle().await;
    }

    /// The opt-in half of scheduled evolution: when `evolution.auto_cycle` is set, run one
    /// bounded MAPE-K cycle per `cycle_interval_hours` on the self-check schedule — the same
    /// `mapek.run_cycle` `vikram evolution cycle` runs, minus the prompt. Proposals it records
    /// still pass the ordinary approval gates; nothing is auto-approved. Failures surface as
    /// Warn notices and never fail the tick.
    async fn maybe_run_evolution_cycle(self: &Arc<Self>) {
        let (auto_cycle, interval_hours, auto_benchmark) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            (
                cfg.evolution.auto_cycle,
                cfg.evolution.cycle_interval_hours,
                cfg.evolution.auto_benchmark,
            )
        };
        if !auto_cycle {
            return;
        }
        let interval_ms = interval_hours.saturating_mul(HOUR_MS);
        let worker = Arc::clone(self);
        let outcome = tokio::task::spawn_blocking(move || {
            worker.run_evolution_cycle_once(interval_ms, auto_benchmark)
        })
        .await;
        match outcome {
            Ok(Ok(Some(text))) => self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text,
            }),
            Ok(Ok(None)) => {}
            Ok(Err(err)) => self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("scheduled evolution cycle failed: {err}"),
            }),
            Err(err) => self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("scheduled evolution cycle task failed: {err}"),
            }),
        }
    }

    /// One scheduled-cycle decision on the blocking pool, like the self-check: read the
    /// durable last-run stamp, skip while the interval has not elapsed, otherwise run the
    /// cycle (and every recorded benchmark when `auto_benchmark` is set) and stamp the
    /// record. All of it is synchronous store work.
    fn run_evolution_cycle_once(
        &self,
        interval_ms: u64,
        auto_benchmark: bool,
    ) -> std::result::Result<Option<String>, String> {
        let mut engine = self
            .learning
            .evolution
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = vikram_evolution::now_ms();
        let last_run = engine
            .store
            .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
            .and_then(|(_, payload)| payload.get("last_run_ms").and_then(|v| v.as_u64()));
        if let Some(last) = last_run
            && now.saturating_sub(last) < interval_ms
        {
            return Ok(None);
        }

        let cycle = engine.mapek.run_cycle().map_err(|e| e.to_string())?;

        let mut benchmarks_run = 0usize;
        let mut benchmarks_failed = 0usize;
        if auto_benchmark {
            for (id, payload) in engine
                .store
                .list_engine_records(BENCHMARK_NAMESPACE)
                .map_err(|e| e.to_string())?
            {
                // A record that does not decode, or a benchmark the engine did not load at
                // boot, is a failed run — counted, never fatal to the cycle.
                let known =
                    serde_json::from_value::<vikram_evolution::EvaluationBenchmark>(payload)
                        .is_ok()
                        && engine.self_evaluation.run_benchmark(&id).is_ok();
                if known {
                    benchmarks_run += 1;
                } else {
                    benchmarks_failed += 1;
                }
            }
        }

        // Self-adaptation rides the same opt-in cadence: detect opportunities
        // from recorded metrics, pick the best strategy within the risk
        // ceiling, and apply it. Actions the engine cannot carry out persist
        // `record_issue` proposals for operator review; `ConsolidateMemory`
        // is the one that mutates real state. A failure here must not sink a
        // cycle that already ran, so errors are counted, not propagated.
        let mut adaptations_run = 0usize;
        let mut adaptation_proposals = 0usize;
        if let Ok(triggers) = engine.self_adaptation.detect_adaptation_opportunities() {
            let constraints = vikram_evolution::AdaptationConstraints {
                max_risk: vikram_evolution::RiskLevel::Medium,
                max_cost_tokens: None,
                require_improvement: false,
            };
            for trigger in triggers.iter().take(ADAPTATIONS_PER_CYCLE) {
                let Ok(strategies) = engine.self_adaptation.generate_strategies(trigger) else {
                    continue;
                };
                let Ok(Some(strategy)) = engine
                    .self_adaptation
                    .select_strategy(&strategies, &constraints)
                else {
                    continue;
                };
                if let Ok(result) = engine.self_adaptation.apply_adaptation(&strategy) {
                    adaptations_run += 1;
                    adaptation_proposals += result.review_proposal_ids.len();
                }
            }
        }

        // The self-model refreshes on the same cadence: `inspect_runtime`
        // persists a versioned snapshot of store-derived state, so
        // `get_self_model`/capability checks read this cycle's picture after
        // a restart instead of nothing at all. A failure is counted, not
        // propagated — the cycle's real work already ran.
        let self_model_version = engine
            .self_awareness
            .inspect_runtime()
            .map(|model| model.version)
            .unwrap_or(0);

        // The stamp is the dedup: if it cannot be persisted the next tick would run again,
        // so a failed write is an error, not a silent double-cycle risk.
        engine
            .store
            .save_engine_record(
                EVOLUTION_CYCLE_NAMESPACE,
                EVOLUTION_CYCLE_ID,
                &serde_json::json!({
                    "last_run_ms": now,
                    "cycle_number": cycle.cycle_number,
                    "execution_success": cycle.execution_success,
                    "benchmarks_run": benchmarks_run,
                    "benchmarks_failed": benchmarks_failed,
                    "adaptations_run": adaptations_run,
                    "adaptation_proposals": adaptation_proposals,
                    "self_model_version": self_model_version,
                }),
            )
            .map_err(|e| e.to_string())?;

        // Durable trail for `vikram evolution`; telemetry must not fail the cycle.
        let _ = engine.store.save_event(&vikram_evolution::LearningEvent {
            id: vikram_evolution::gen_id("cycle"),
            timestamp_ms: vikram_evolution::now_ms(),
            agent_id: "scheduler".to_owned(),
            kind: "evolution_cycle".to_owned(),
            summary: format!(
                "scheduled cycle {} complete (plan {}), {} action(s) remediated",
                cycle.cycle_number, cycle.plan_id, cycle.remediated_actions
            ),
            payload: serde_json::json!({
                "cycle_number": cycle.cycle_number,
                "plan_id": cycle.plan_id,
                "execution_success": cycle.execution_success,
                "failure_reason": cycle.failure_reason.as_deref(),
                "benchmarks_run": benchmarks_run,
                "benchmarks_failed": benchmarks_failed,
                "adaptations_run": adaptations_run,
                "adaptation_proposals": adaptation_proposals,
            }),
        });

        let mut text = format!(
            "evolution scheduled cycle {} complete (plan {}): {} action(s) remediated, {} recorded for review",
            cycle.cycle_number, cycle.plan_id, cycle.remediated_actions, cycle.recorded_for_review
        );
        if let Some(reason) = &cycle.failure_reason {
            text.push_str(&format!("; incomplete: {reason}"));
        }
        if auto_benchmark {
            text.push_str(&format!(
                "; {benchmarks_run} benchmark(s) run, {benchmarks_failed} failed"
            ));
        }
        if adaptations_run > 0 {
            text.push_str(&format!(
                "; {adaptations_run} adaptation(s) applied, {adaptation_proposals} action(s) recorded for review"
            ));
        }
        Ok(Some(text))
    }

    /// One self-check: `mapek.monitor()` + `mapek.analyze()` probe the store and the host,
    /// and `self_improvement.identify_improvement_opportunities()` is a scan that stores
    /// nothing — neither acts on what it finds. The monitor does persist a baseline row per
    /// host reading it can take (the default route, the mounted filesystem's fill, the count
    /// of failed services), so a later change can be reported as a transition rather than a
    /// state; those rows are telemetry, not a remedy. The mutating
    /// `plan`/`execute`/`run_cycle` half of MAPE-K is deliberately not run on a
    /// timer. All of it is synchronous store work, so it runs on the blocking
    /// pool like the boot recovery drain.
    pub(crate) async fn run_self_check(
        self: &Arc<Self>,
        scan_opportunities: bool,
    ) -> std::result::Result<SelfCheckReport, String> {
        let worker = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut engine = worker
                .learning
                .evolution
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // The endpoint probe is (re)applied from the operator's config
            // every pass, so a config edit takes effect on the next check;
            // an unchanged configuration is a no-op inside the loop.
            let endpoint_probe = worker
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .evolution
                .endpoint_probe
                .clone();
            engine.mapek.configure_endpoint_probe(endpoint_probe);
            // The integrity watch is (re)applied from the operator's config
            // the same way: a config edit takes effect on the next check,
            // and `None` or an empty list runs no probe at all.
            let integrity_watch = worker
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .evolution
                .integrity_watch
                .clone();
            engine.mapek.configure_integrity_watch(integrity_watch);
            let data = engine.mapek.monitor().map_err(|e| e.to_string())?;
            let analysis = engine.mapek.analyze(&data).map_err(|e| e.to_string())?;
            let opportunities = if scan_opportunities {
                engine
                    .self_improvement
                    .identify_improvement_opportunities()
                    .map_err(|e| e.to_string())?
            } else {
                Vec::new()
            };
            // The scan's top opportunity is acted on, bounded to one per
            // check. An AnalysisReport opportunity is executed for real —
            // `execute_improvement` re-reads the store and records each
            // step's actual output. Anything requiring a real change is only
            // surfaced by the self-check notice, and the tracked execution
            // says exactly that rather than pretending an automated change
            // ran. `track_improvement` persists it; the step description
            // doubles as the dedup key so a still-failing category is not
            // re-recorded on every scan (the analysis report's final step
            // carries the same description).
            let mut improvement_executions = 0usize;
            if scan_opportunities {
                let prioritized = engine.self_improvement.prioritize_improvements(&opportunities);
                if let Some(top) = prioritized.first() {
                    let seen = engine
                        .self_improvement
                        .get_improvement_history()
                        .iter()
                        .any(|e| e.steps.iter().any(|s| s.description == top.description));
                    if !seen {
                        match &top.action {
                            vikram_evolution::self_improvement::OpportunityAction::AnalysisReport {
                                ..
                            } => {
                                if engine
                                    .self_improvement
                                    .execute_improvement(top)
                                    .is_ok()
                                {
                                    improvement_executions = 1;
                                }
                            }
                            vikram_evolution::self_improvement::OpportunityAction::RequiresChange => {
                                let now = vikram_evolution::now_ms();
                                let execution = vikram_evolution::ImprovementExecution {
                                    id: vikram_evolution::gen_id("exec"),
                                    opportunity_id: top.id.clone(),
                                    steps: vec![
                                        vikram_evolution::self_improvement::ImprovementStep {
                                            description: top.description.clone(),
                                            status:
                                                vikram_evolution::self_improvement::StepStatus::Completed,
                                            output: Some(format!(
                                                "self-check surfaced the opportunity; evidence: {}",
                                                top.evidence.join("; ")
                                            )),
                                        },
                                    ],
                                    status: vikram_evolution::ExecutionStatus::Completed,
                                    started_ms: now,
                                    completed_ms: Some(now),
                                    outcome: Some(
                                        "analysis-only: reported via self-check notice; no automated change applied"
                                            .to_owned(),
                                    ),
                                };
                                if engine
                                    .self_improvement
                                    .track_improvement(execution)
                                    .is_ok()
                                {
                                    improvement_executions = 1;
                                }
                            }
                        }
                    }
                }
            }
            let opportunity_note = if scan_opportunities {
                engine
                    .self_improvement
                    .last_opportunity_note()
                    .map(str::to_owned)
            } else {
                None
            };
            // Housekeeping the append-only tables need a clock for: side-table retention and the
            // journal's safe prune (orphans and compaction-covered rows past the age floor).
            // The hourly tick is the only clock this process has, so a session that never restarts
            // is no longer the case where these tables grow without bound.
            let now = vikram_evolution::now_ms();
            let housekeeping = (|| {
                let side = worker
                    .store
                    .prune_retention(now, RETAIN_SIDE_TABLES_MS)?;
                let journal = worker.store.prune_journal(now, RETAIN_SIDE_TABLES_MS)?;
                Ok::<_, vikram_store::StoreError>((side, journal))
            })();
            // The curator ages what was learned but never used again. It runs on the same hourly
            // tick so a memory that stopped earning its place leaves the prompt without the operator
            // having to remember to prune anything.
            let curated = engine.curator.sweep(now, None);
            // A durable trail for `vikram evolution`; telemetry must not fail the check.
            let _ = engine.store.save_event(&vikram_evolution::LearningEvent {
                id: vikram_evolution::gen_id("selfcheck"),
                timestamp_ms: vikram_evolution::now_ms(),
                agent_id: "self-check".to_owned(),
                kind: "self_check".to_owned(),
                summary: format!(
                    "self-check: health {:?}, {} issue(s), {} opportunity scan result(s)",
                    data.runtime_health.overall_status,
                    analysis.issues.len(),
                    opportunities.len()
                ),
                payload: serde_json::json!({
                    "status": format!("{:?}", data.runtime_health.overall_status),
                    "issues": analysis
                        .issues
                        .iter()
                        .map(|i| format!("{}: {}", i.component, i.description))
                        .collect::<Vec<_>>(),
                    "opportunities": opportunities.len(),
                    "improvement_executions": improvement_executions,
                    "housekeeping": match &housekeeping {
                        Ok((side, journal)) => serde_json::json!({
                            "side_table_rows": side,
                            "journal_rows": journal.deleted,
                            "journal_kept_sessions": journal.kept_sessions,
                        }),
                        Err(e) => serde_json::json!({"error": e.to_string()}),
                    },
                    "curator": match &curated {
                        Ok(sweep) => serde_json::json!({
                            "staled": sweep.staled,
                            "archived": sweep.archived,
                            "reactivated": sweep.reactivated,
                        }),
                        Err(e) => serde_json::json!({"error": e.to_string()}),
                    },
                }),
            });
            Ok(SelfCheckReport {
                status: data.runtime_health.overall_status,
                issues: analysis.issues,
                opportunities,
                opportunity_note,
                improvement_executions,
            })
        })
        .await
        .map_err(|e| format!("self-check task failed: {e}"))?
    }

    fn emit_self_check(&self, report: SelfCheckReport) {
        match report.status {
            vikram_evolution::HealthStatus::Unhealthy
            | vikram_evolution::HealthStatus::Critical => {
                let detail = report
                    .issues
                    .iter()
                    .take(3)
                    .map(|i| format!("{}: {}", i.component, i.description))
                    .collect::<Vec<_>>()
                    .join("; ");
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!(
                        "evolution self-check: runtime health {:?} — {detail}",
                        report.status
                    ),
                });
            }
            vikram_evolution::HealthStatus::Degraded => self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: "evolution self-check: runtime health degraded".to_owned(),
            }),
            // Healthy needs no announcement; Unknown means the store has too
            // little recorded activity to judge — unverified, not well.
            vikram_evolution::HealthStatus::Healthy | vikram_evolution::HealthStatus::Unknown => {}
        }
        if !report.opportunities.is_empty() {
            let top = &report.opportunities[0];
            let mut text = format!(
                "evolution self-check: {} improvement opportunit{} — top: {}",
                report.opportunities.len(),
                if report.opportunities.len() == 1 {
                    "y"
                } else {
                    "ies"
                },
                top.description
            );
            if report.improvement_executions > 0 {
                text.push_str(&format!(
                    "; tracked {} improvement execution(s)",
                    report.improvement_executions
                ));
            }
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text,
            });
        } else if let Some(note) = &report.opportunity_note {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("evolution self-check: {note}"),
            });
        }
    }

    /// The paid half of the growth pipeline: ask the model what in this conversation is worth
    /// keeping, then hand every answer to the same gate a heuristic proposal goes through. A
    /// model's output is content, never a decision — it cannot widen a permission, and a disabled
    /// policy drops it here exactly as it drops one the runtime derived by itself.
    pub(crate) fn spawn_learning_review(
        self: &Arc<Self>,
        session: SessionId,
        snapshot_text: String,
    ) {
        let inner = Arc::clone(self);
        inner.review_tasks.fetch_add(1, Ordering::SeqCst);
        let guard = LearningGuard(Arc::clone(&inner.review_tasks));
        tokio::spawn(async move {
            let _guard = guard;
            if inner.learning.surface.policy_memory() == crate::LearningPolicy::Disabled
                && inner.learning.surface.policy_skill() == crate::LearningPolicy::Disabled
            {
                return;
            }
            let provider = match inner
                .provider
                .read()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
                    e.into_inner()
                })
                .clone()
            {
                Some(p) => p,
                None => return,
            };
            let request = crate::provider::CompletionRequest {
                model: inner.model(),
                prefix_len: 1,
                messages: vec![vikram_contracts::Message::user(format!(
                    "{}\n\nConversation:\n{}",
                    inner.learning.surface.review_prompt(),
                    snapshot_text
                ))],
                tools: Vec::new(),
                max_output_tokens: inner
                    .config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .max_output_tokens,
                cache_key: None,
                effort: None,
            };
            use futures_util::StreamExt;
            let mut stream = provider.stream(request);
            let mut collected = String::new();
            // Same discipline as the turn loop: a hung or silent endpoint must not park this
            // review (and `wait_for_learning` behind it) forever. Silence is measured from the
            // last event that produced text, on the configured cap.
            let silence_cap = std::time::Duration::from_secs(
                inner
                    .config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .stream_silence_secs,
            );
            let mut last_progress = std::time::Instant::now();
            loop {
                let item = match tokio::time::timeout(
                    std::time::Duration::from_millis(250),
                    stream.next(),
                )
                .await
                {
                    Ok(Some(item)) => Some(item),
                    Ok(None) => break,
                    Err(_) => None,
                };
                if last_progress.elapsed() >= silence_cap {
                    break;
                }
                let Some(item) = item else { continue };
                match item {
                    Ok(crate::provider::ProviderEvent::TextDelta(t)) => {
                        if !t.is_empty() {
                            last_progress = std::time::Instant::now();
                            collected.push_str(&t);
                        }
                    }
                    Ok(crate::provider::ProviderEvent::Finished { .. }) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            let trimmed = collected.trim();
            if trimmed.is_empty() || trimmed == "Nothing to save." {
                return;
            }
            let json_str = trimmed
                .trim_start_matches("```json")
                .trim_start_matches("```")
                .trim_end_matches("```")
                .trim();
            let Ok(proposals) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) else {
                return;
            };
            for proposal in proposals {
                let field = |name: &str, fallback: &str| -> String {
                    proposal
                        .get(name)
                        .and_then(|v| v.as_str())
                        .unwrap_or(fallback)
                        .to_owned()
                };
                let content = field("content", "");
                if content.trim().is_empty() {
                    continue;
                }
                let after = content.clone();
                crate::learning::apply_or_stage(
                    &inner,
                    crate::LearningProposal {
                        id: crate::learning::new_proposal_id(),
                        session: session.clone(),
                        kind: field("kind", "memory"),
                        target: field("target", "memory"),
                        action: field("action", "add"),
                        key: field("key", ""),
                        content,
                        reason: field("reason", ""),
                        status: "pending".to_owned(),
                        created_ms: crate::types::now_ms(),
                        before: None,
                        after: Some(after),
                    },
                );
            }
        });
    }
}

impl RuntimeInner {
    /// Name a session after what it is actually about, once, without the operator waiting on it.
    ///
    /// Three things gate it, and each exists because a naive version went wrong somewhere else:
    /// provenance (a title a human typed is theirs, not ours to replace), the pending flag (one
    /// attempt per session, so a ten-message conversation is not ten model calls), and the claim
    /// (two messages arriving at once still produce one title). When there is nothing worth naming
    /// yet — a session opened with "hi" — the claim is handed back so a later message can name it.
    pub(crate) fn maybe_title_session(self: &Arc<Self>, session: &Arc<SessionRuntime>) {
        if !session.accepts_derived_title() {
            return;
        }
        if session.title_status() != vikram_store::TITLE_PENDING {
            return;
        }
        if !session.claim_titling() {
            return;
        }
        let Some(seed) = titling::seed(&session.messages()) else {
            session.release_titling();
            return;
        };
        self.spawn_titling(Arc::clone(session), seed);
    }

    /// Run the naming request in the background. Reuses the learning review's task counter: a
    /// one-shot process that exits before this lands has paid for a title and thrown it away, and
    /// headless runs already wait on that counter before shutting down.
    pub(crate) fn spawn_titling(self: &Arc<Self>, session: Arc<SessionRuntime>, seed: String) {
        let inner = Arc::clone(self);
        inner.review_tasks.fetch_add(1, Ordering::SeqCst);
        let guard = LearningGuard(Arc::clone(&inner.review_tasks));
        tokio::spawn(async move {
            let _guard = guard;
            // Bound here, not in the `match`: a read guard held as the match scrutinee lives through
            // the await below, and that makes the future non-`Send`.
            let provider = inner
                .provider
                .read()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
                    e.into_inner()
                })
                .clone();
            let derived = match provider {
                Some(provider) => {
                    let request = crate::provider::CompletionRequest {
                        model: inner.title_model(),
                        prefix_len: 1,
                        messages: vec![vikram_contracts::Message::user(titling::prompt(&seed))],
                        tools: Vec::new(),
                        // A title is a few words. The cap is what keeps this a cheap call.
                        max_output_tokens: Some(24),
                        cache_key: None,
                        effort: None,
                    };
                    let raw = inner.collect_title(&provider, request).await;
                    // Whatever the model said is checked, and if it was unusable the session is
                    // named from its own words rather than left anonymous.
                    titling::sanitize(&raw).or_else(|| titling::sanitize(&titling::fallback(&seed)))
                }
                // No model configured is not a failure to report, it is the ordinary offline case:
                // name the session from its own words instead.
                None => titling::sanitize(&titling::fallback(&seed)),
            };
            match derived {
                Some(title) => inner.apply_derived_title(&session, &title),
                None => {
                    session.set_title_status(vikram_store::TITLE_FAILED);
                    let _ = inner
                        .store
                        .set_session_title_status(&session.id, vikram_store::TITLE_FAILED);
                    inner.publish_session(&session);
                }
            }
        });
    }

    /// Drain a naming stream to text. Returns whatever came out, usable or not; [`titling::sanitize`]
    /// is the one that decides.
    async fn collect_title(
        &self,
        provider: &Arc<dyn Provider>,
        request: crate::provider::CompletionRequest,
    ) -> String {
        use futures_util::StreamExt;
        // A slow or hung endpoint must not hold a process open: naming is worth a second, not a turn.
        let drain = async {
            let mut stream = provider.stream(request);
            let mut collected = String::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(crate::provider::ProviderEvent::TextDelta(t)) => collected.push_str(&t),
                    Ok(crate::provider::ProviderEvent::Finished { .. }) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            collected
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), drain)
            .await
            .unwrap_or_default()
    }

    /// Store the derived name — but only if the session still has no name of its own. The store
    /// re-checks provenance in its `WHERE`, so a rename that landed while the model was answering
    /// wins: this returns quietly and the operator's title survives.
    pub(crate) fn apply_derived_title(
        self: &Arc<Self>,
        session: &Arc<SessionRuntime>,
        title: &str,
    ) {
        if !session.accepts_derived_title() {
            return;
        }
        let now = now_ms();
        match self.store.set_session_auto_title(&session.id, title, now) {
            Ok(true) => {
                session.set_title(title, now);
                session.set_title_source(vikram_store::TITLE_AUTO);
                session.set_title_status(vikram_store::TITLE_READY);
                self.publish_session(session);
            }
            Ok(false) => {
                session.set_title_source(vikram_store::TITLE_MANUAL);
            }
            Err(_) => {}
        }
    }

    /// The cheap model used for naming, if one is configured. Naming a session is not worth the
    /// price of the reasoning model the operator is chatting with.
    fn title_model(&self) -> String {
        if !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .title_model
            .trim()
            .is_empty()
        {
            return self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .title_model
                .trim()
                .to_owned();
        }
        self.model()
    }
}

/// The built-in permission table and its floor, shared by every surface that evaluates a
/// request: [`Runtime::policy`] for a session, and `mcp serve`, which has no runtime and no one
/// to answer a prompt. One table means a posture change lands everywhere instead of drifting
/// between a session and the tools it serves.
///
/// `mode` is the live posture, not `config.mode`. It is kept on the signature because sessions
/// change posture mid-run, but it no longer decides the network conventions: a read runs quietly
/// in every posture and a write still prompts (which an unattended run answers with "no").
pub fn builtin_policy(
    config: &Config,
    workspace_root: &Path,
    mode: PermissionMode,
    saved: Vec<Rule>,
) -> Policy {
    let root = workspace_root.to_string_lossy().into_owned();
    let floor = MandatoryFloor {
        workspace_root: Some(root.clone()),
        // VIKRAM's own session workspaces under its home are host-declared writable so a
        // session can own its generated files. Fixed here, never from rules or model content.
        extra_write_roots: vec![
            crate::config::vikram_home()
                .join("sessions")
                .to_string_lossy()
                .into_owned(),
        ],
        ..MandatoryFloor::default()
    };
    let execute_rule = if config.security.ask_for_every_command {
        Rule::ask(
            ActionKind::Execute,
            ResourcePattern::Any,
            "commands run with your authority; `security.ask_for_every_command` is set",
        )
    } else {
        Rule::allow(ActionKind::Execute, ResourcePattern::Any)
    };
    // A read-only network call changes nothing outside this machine, so it runs quietly in
    // every posture — a headless run must still be able to search and browse. A network write
    // (upload, publish, authenticate) is not a read: it falls through to the prompt rule below,
    // and a posture with nobody to answer the prompt refuses it.
    let _ = mode;
    let conventions = Conventions {
        allow_network_read: true,
        allow_push: config.security.allow_push,
    };
    let mut defaults = vec![
        Rule::allow(ActionKind::Read, ResourcePattern::Any),
        Rule::allow(ActionKind::Write, ResourcePattern::Subtree(root)),
        // Commands run: a coding assistant that cannot build or test is an assistant that
        // cannot do the job it was given. The denylist in the evaluator is what keeps a
        // command whose effect leaves the workspace from riding along on this allowance.
        execute_rule,
        Rule::allow(ActionKind::Delegate, ResourcePattern::Any),
        // Network stays a prompt, except for the read-only fetches the conventions allow
        // above it. The message names the rule and what would run quietly, so a refused
        // model knows which of the two it hit.
        Rule::ask(
            ActionKind::Network,
            ResourcePattern::Any,
            "network writes match the network-write denylist; only read-only fetches \
             (search, browser navigation) run quietly",
        ),
    ];
    // `readOnlyHint` is the remote server's claim about itself, not something this process
    // verified, so an MCP call is never quiet because the server labelled it a read. An operator
    // rule for the call — or `bypass` — is the only thing that makes it run unattended.
    defaults.push(
        Rule::ask(
            ActionKind::Execute,
            ResourcePattern::Any,
            "MCP tools run on a remote server whose declared hints are unverified; \
             approve it or save a rule for the server",
        )
        .with_verb_prefix("mcp.call"),
    );
    // A commit can run a repository-supplied hook (`pre-commit`), which is arbitrary code with
    // this process's authority. The hook is legitimate tooling, so the tool keeps the environment
    // it needs — and the call is a prompt because that code is the operator's to read.
    for verb in crate::tools::git::HOOK_RUNNING_TOOL_VERBS {
        defaults.push(
            Rule::ask(
                ActionKind::Execute,
                ResourcePattern::Any,
                "a git commit runs repository-supplied hooks: unverified code that would \
                 run with your authority",
            )
            .with_verb_prefix(*verb),
        );
    }
    let mut merged = HashMap::new();
    for (key, value) in &config.tool_permissions {
        merged.insert(key.clone(), value.clone());
    }
    for (key, value) in &config.security.tool_permissions {
        merged.insert(key.clone(), value.clone());
    }
    Policy::with_defaults(saved, defaults, floor)
        .with_conventions(conventions)
        .with_tool_permissions(merged)
}

impl Runtime {
    pub async fn start(config: Config) -> Result<Self> {
        Self::boot(config, None, SELF_CHECK_INTERVAL).await
    }

    /// Boot with a provider the caller supplies instead of the one configuration builds. Only the
    /// turn loop's tests use it: a scripted stream is the only way to prove the order in which a
    /// turn publishes speech, tool rows and tool results without a network.
    #[cfg(test)]
    pub(crate) async fn start_with_provider(
        config: Config,
        provider: Arc<dyn Provider>,
    ) -> Result<Self> {
        Self::boot(config, Some(provider), SELF_CHECK_INTERVAL).await
    }

    /// Boot with a self-check interval short enough for a test to observe ticks.
    #[cfg(test)]
    pub(crate) async fn start_with_self_check_interval(
        config: Config,
        interval: std::time::Duration,
    ) -> Result<Self> {
        Self::boot(config, None, interval).await
    }

    async fn boot(
        config: Config,
        provider_override: Option<Arc<dyn Provider>>,
        self_check_interval: std::time::Duration,
    ) -> Result<Self> {
        ensure_home()?;
        let store =
            Store::open(&database_path()).map_err(|e| RuntimeError::Store(e.to_string()))?;
        let memory = crate::MemoryStore::open(database_path())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        let workspace_root = config
            .workspace_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        // The root is the project a VCS checkout owns, not whichever subdirectory the process was
        // launched from: tools and the policy floor must cover the whole tree, the way an editor
        // opened on a subdirectory still edits the repository.
        let workspace_root = crate::workspace::detect_project_root(&workspace_root);
        let mut rules = RuleBook::open();
        rules.set_workspace_root(Some(workspace_root.clone()));

        let context = Arc::new(
            crate::context::ContextLoader::new(
                crate::config::vikram_home(),
                workspace_root.clone(),
            )
            .with_budget(config.context.project_budget_tokens),
        );

        let hive = crate::HiveManager::new(std::sync::Arc::new(store.clone()));
        let tickets = crate::TicketManager::new(std::sync::Arc::new(store.clone()));
        let learning =
            crate::LearningManager::open(Some(crate::config::vikram_home().join("learning.json")));
        let dialectic = crate::dialectic::DialecticEngine::new(config.context.dialectic.clone());

        let bots = BotManager::new();
        match store.list_bots() {
            Ok(rows) => {
                for row in rows {
                    bots.add(Arc::new(ManagedBot::from_profile(row.into())));
                }
            }
            Err(err) => return Err(RuntimeError::Store(err.to_string())),
        }
        let provider = match provider_override {
            Some(provider) => Some(provider),
            None => crate::provider::for_config(&config)?,
        };
        let memory_providers = Mutex::new(crate::MemoryProviderManager::from_config(
            &config,
            memory.clone(),
        )?);

        // Visibility state persists next to the MCP config so `toggle_mcp_visibility`
        // and `set_exposed_tools` survive restarts; the manager loads existing
        // entries from this path at startup.
        let mcp = McpRegistry::load(McpConfig::load().into_specs());
        let mcp_visibility_path =
            crate::config::mcp_config_path().with_file_name("mcp-visibility.json");
        let mcp_visibility = VisibilityManager::with_persist_path(mcp_visibility_path);
        let plugins = PluginRegistry::from_default_dir();
        let hooks = std::sync::RwLock::new(crate::hooks::HookRegistry::from_plugins(&plugins));
        let stages = std::sync::Arc::new(crate::pipeline::StageRegistry::new());
        let skills = std::sync::Mutex::new(SkillRegistry::for_workspace(&workspace_root));
        let evolution_skills_root = crate::config::vikram_home().join("skills");
        if let Err(e) = std::fs::create_dir_all(&evolution_skills_root) {
            eprintln!(
                "vikram: evolution skills dir {}: {e}",
                evolution_skills_root.display()
            );
        }
        let evolution_db = crate::config::vikram_home().join("evolution.db");
        let mut evolution_fallback: Option<String> = None;
        let evolution = match vikram_evolution::EvolutionEngine::open(
            evolution_db.clone(),
            evolution_skills_root,
        ) {
            Ok(engine) => engine,
            Err(e) => {
                let reason = e.to_string();
                eprintln!(
                    "vikram: evolution store at {} failed ({reason}); running on in-memory fallback — evolution history will not persist",
                    evolution_db.display()
                );
                evolution_fallback = Some(reason);
                match vikram_evolution::EvolutionEngine::open_in_memory(
                    crate::config::vikram_home().join("skills"),
                ) {
                    Ok(engine) => engine,
                    Err(inner) => {
                        return Err(RuntimeError::Store(format!(
                            "evolution in-memory fallback failed: {inner}"
                        )));
                    }
                }
            }
        };

        // The layers above this runtime can refuse a posture; a config that asked for one of those
        // starts on the most permissive thing still available rather than failing to boot.
        let availability = ModeAvailability::resolve(&config.security);
        let mode = if availability.permits(config.mode) {
            config.mode
        } else {
            availability.fallback_mode()
        };

        let model_name = config.model.clone();

        let workspace = WorkspaceManager::new(store.clone(), crate::config::vikram_home());

        let inner = Arc::new(RuntimeInner {
            config: std::sync::RwLock::new(config),
            store,
            memory,
            memory_providers,
            context,
            hive: HiveState { manager: hive },
            tickets: TicketState { manager: tickets },
            learning: LearningState {
                surface: learning,
                evolution: Mutex::new(evolution),
            },
            dialectic,
            bus: EventBus::new(),
            tools: ToolRegistry::with_plugins(&workspace_root),
            provider: std::sync::RwLock::new(provider),
            sessions: Mutex::new(Vec::new()),
            bots,
            tasks: TaskManager::new(),
            rosters: HiveRosterManager::load(),
            workers: crate::orchestrator::WorkerRegistry::new(),
            mcp: Arc::new(Mutex::new(mcp)),
            mcp_visibility: std::sync::Arc::new(Mutex::new(mcp_visibility)),
            plugins: Mutex::new(plugins),
            hooks,
            stages,
            executor: tokio::runtime::Handle::current(),
            skills,
            skill_catalog_cache: Mutex::new(None),
            skill_activations: Mutex::new(HashMap::new()),
            turn_codeindex: Mutex::new(HashMap::new()),
            workspace,
            approvals: Mutex::new(HashMap::new()),
            questions: Mutex::new(HashMap::new()),
            mode: Mutex::new(mode),
            model: Mutex::new(model_name),
            availability,
            rules: Mutex::new(rules),
            workspace_root,
            started_ms: now_ms(),
            last_turn_ms: Mutex::new(None),
            last_tokens_per_sec: Mutex::new(None),
            review_tasks: Arc::new(AtomicU64::new(0)),
            self_check_scheduled: AtomicBool::new(false),
            boot_resumed: Mutex::new(HashSet::new()),
            self_check_ticks: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            shutdown_notify: tokio::sync::Notify::new(),
            activity_seq: AtomicU64::new(0),
            served_models: Mutex::new(None),
            warm_folds: Mutex::new(HashMap::new()),
        });

        // Contract negotiation is enforced at boot, not at the first call that needed it: the
        // policy the runtime will build and the journal it writes through must both declare a
        // contract this host speaks, or boot refuses with ContractIncompatible.
        {
            let boot_config = inner.config.read().unwrap_or_else(|e| e.into_inner());
            let boot_policy = builtin_policy(
                &boot_config,
                &inner.workspace_root,
                inner.mode(),
                inner
                    .rules
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .snapshot(),
            );
            drop(boot_config);
            vikram_contracts::Versioned::contract(&boot_policy)
                .satisfied_by(vikram_contracts::HOST_CONTRACT)?;
            inner
                .store
                .journal()
                .contract()
                .satisfied_by(vikram_contracts::HOST_CONTRACT)?;
        }

        // An external memory provider's declared tools become ordinary registered tools. Each
        // call resolves its name back through the provider manager, which knows which provider
        // owns it; a name a builtin already owns is skipped rather than allowed to shadow it.
        // Registration happens here rather than inside `with_plugins` because the provider set
        // is a boot input, and `add_external` after boot registers the provider but not its
        // tools — a documented limitation of the programmatic seam.
        {
            let schemas = inner.memory_providers().tool_schemas();
            for schema in &schemas {
                let Some(name) = schema.get("name").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let provider = inner
                    .memory_providers()
                    .provider_for_tool(name)
                    .unwrap_or_default();
                let Some(tool) = crate::tools::MemoryProviderTool::from_schema(schema, &provider)
                else {
                    continue;
                };
                if inner.tools.contains(name) {
                    eprintln!(
                        "vikram: memory provider tool `{name}` collides with a registered tool; skipped"
                    );
                    continue;
                }
                inner.tools.register(Box::new(tool));
            }
        }

        if let Some(reason) = evolution_fallback {
            inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "evolution store unavailable ({reason}); running on in-memory fallback — evolution history will not persist"
                ),
            });
        }

        // The learning engines may change how they learn, and nothing else: this is the only live
        // configuration surface they are given, and it refuses every other key.
        {
            let mut engine = inner
                .learning
                .evolution
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let surface = Arc::new(crate::config_surface::RuntimeConfigSurface::new(
                inner.clone(),
            ));
            engine.self_config.attach_surface(surface.clone());
            // Self-recovery shares the same surface: a config rollback or a
            // snapshot's config capture can never exceed what self_config may
            // write. The workspace root lets snapshot capture record the real
            // git HEAD; source restore itself stays intent-only.
            engine.self_recovery.attach_surface(surface);
            engine
                .self_recovery
                .attach_workspace_root(inner.workspace_root.clone());
        }

        // Plugins declaring `components.stages` become stage handlers, competing with native
        // registrations by manifest priority; each still wraps the builtin default.
        for rejection in inner.reload_plugin_stages() {
            inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "plugin `{}` stage refused: {}",
                    rejection.plugin, rejection.reason
                ),
            });
        }

        // Reload previously derived dialectic insights so the user model survives restarts —
        // scoped to the account this interface left selected, never the whole machine's.
        // Best-effort: a fresh store simply means an empty model.
        let identity = inner.store.get_active_identity().unwrap_or_default();
        let _ = inner.dialectic.load_for_identity(&inner.memory, &identity);

        // Workers that were mid-flight when the process died come back as records, not as running
        // turns. Without this a delegated task is silently lost; with it the parent can see what was
        // interrupted and resume the ones that stalled at a partial result.
        match inner.load_workers() {
            Ok(0) => {}
            Ok(count) => inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("{count} delegated worker(s) restored from the last run"),
            }),
            Err(err) => inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("could not restore delegated workers: {err}"),
            }),
        }

        // Rehydrate durable sessions. Journal replay restores the conversation without re-applying
        // any effect: the journal is a record, not a queue.
        //
        // Bounded on both axes. Boot is the one path that pays for all the history the operator ever
        // made, and it used to pay it in full: every active session, every record. The sessions
        // replayed here are the ones most recently used, and each is read from a bounded window;
        // everything older is still on disk and is replayed when it is opened.
        let mut rows = inner
            .store
            .list_recent_sessions_page(Some(BOOT_SESSION_PROBE), 0)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        let capped = rows.len() > BOOT_SESSION_LIMIT;
        rows.truncate(BOOT_SESSION_LIMIT);
        // A delegated worker that was mid-turn comes back as a record and is resumed below through
        // its session, so that session is loaded even when it falls outside the boot window: a
        // worker's continuation must not depend on how recently a human looked at it.
        for record in inner.workers.list() {
            if rows.iter().any(|row| row.id == record.session) {
                continue;
            }
            if let Ok(Some(row)) = inner.store.get_session(&record.session) {
                rows.push(row);
            }
        }
        // The live set has always been built in creation order; the cap changes which sessions are
        // in it, not the order anything iterating it sees.
        rows.sort_by_key(|row| row.created_ms);
        if capped {
            inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!(
                    "restored the {BOOT_SESSION_LIMIT} most recently used sessions; older ones \
                     load when they are opened"
                ),
            });
        }
        for row in rows {
            let session = Arc::new(SessionRuntime::from_row(row));
            if let Ok(Some((parent, depth))) = inner.store.session_lineage(&session.id) {
                session.set_parent(Some(parent));
                session.set_depth(depth);
            }
            let records =
                match replay_boot_transcript(&inner.store, &session.id, BOOT_JOURNAL_LIMIT) {
                    Ok(records) => records,
                    Err(err) => {
                        inner.emit(RuntimeEvent::Notice {
                            level: NoticeLevel::Warn,
                            text: format!("could not replay the transcript: {err}"),
                        });
                        Vec::new()
                    }
                };
            hydrate_transcript(&session, records);
            inner.memory_providers().initialize_all(session.id.as_str());
            inner
                .sessions
                .lock()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: runtime sessions lock mutex poisoned; recovering");
                    e.into_inner()
                })
                .push(Arc::clone(&session));
            // Stage: session_lifecycle — boot rehydration is the `load` operation. Observe-only:
            // a stage failure is reported, never allowed to keep a stored session from loading.
            let _ = dispatch_lifecycle_stage(
                &inner,
                crate::pipeline::StagePoint::SessionLifecycle,
                &session,
                &session.title(),
                crate::pipeline::StagePayload::SessionLifecycle(
                    crate::pipeline::SessionLifecyclePayload {
                        op: crate::pipeline::SessionLifecycleOp::Load,
                        session: session.id.clone(),
                        title: session.title(),
                    },
                ),
                false,
            );
        }

        // The partial workers restored above only become turns now that the sessions they run in
        // are back: the same launch `worker.resume` uses, so a restored worker continues its task
        // instead of sitting as a row until someone pokes it. A worker that cannot run (its
        // session or its model is gone) is reported here, never allowed to fail the boot.
        inner.resume_restored_workers();

        // Bootstrap a default user/profile/identity if none exist, so multi-user isolation has a
        // starting account without assuming a single global user.
        if inner
            .store
            .list_users()
            .map(|u| u.is_empty())
            .unwrap_or(true)
        {
            let now = now_ms();
            if let Ok(user) = inner.store.create_user("default", now)
                && let Ok(profile) = inner.store.create_profile(&user.id, "default", now)
            {
                let _ = inner
                    .store
                    .set_active_identity(&vikram_store::ActiveIdentity {
                        user: Some(user.id),
                        profile: Some(profile.id),
                        main_agent: None,
                    });
            }
        }

        if inner.session_list().is_empty() {
            inner.create_session(None)?;
        }

        let handle = RuntimeHandle {
            inner: Arc::clone(&inner),
        };

        // Reflection jobs queued before a crash are durable; drain them off the boot path so a
        // backlog cannot hold the first frame. Idempotent, so every boot runs it.
        let recovery = Arc::clone(&inner);
        tokio::spawn(async move {
            let worker = Arc::clone(&recovery);
            let drained = tokio::task::spawn_blocking(move || {
                let engine = worker
                    .learning
                    .evolution
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                engine.recover_and_process()
            })
            .await;
            match drained {
                Ok(Ok((recovered, processed))) => {
                    if recovered + processed > 0 {
                        recovery.emit(RuntimeEvent::Notice {
                            level: NoticeLevel::Info,
                            text: format!(
                                "evolution: recovered {recovered} interrupted reflection job(s), drained {processed}"
                            ),
                        });
                    }
                }
                Ok(Err(err)) => recovery.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("evolution job recovery failed: {err}"),
                }),
                Err(err) => recovery.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("evolution job recovery task failed: {err}"),
                }),
            }
        });

        // The periodic self-check watches the same store the turn-end pipeline writes; it only
        // ever reads (monitor/analyze/opportunity scan) and reports findings as Notices.
        inner.spawn_self_check(self_check_interval);

        // MCP probing and plugin discovery are independent of the UI's first frame.
        let mcp_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            let configured = {
                let registry = mcp_inner.mcp.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime mcp lock mutex poisoned; recovering");
                    e.into_inner()
                });
                registry.configured_count()
            };
            let registry = {
                let mut guard = mcp_inner.mcp.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime mcp lock mutex poisoned; recovering");
                    e.into_inner()
                });
                guard.take()
            };
            // `connect_all` is Err when any configured server failed; the
            // registry still holds the servers that connected and every
            // ServerState carries its own error. Surface both the aggregate
            // and the per-server failures, and register visibility entries
            // for every configured server so they are listed even when down.
            let (registry, result) = crate::mcp::connect_all(registry).await;
            let connected = registry.connected_count();
            let tool_count = registry.tools_count();
            let tool_defs = registry.tool_defs();
            let server_states = registry.servers().to_vec();
            {
                let mut guard = mcp_inner.mcp.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime mcp lock mutex poisoned; recovering");
                    e.into_inner()
                });
                *guard = registry;
            }
            for state in &server_states {
                if let Ok(mut manager) = mcp_inner.mcp_visibility.lock() {
                    manager.register(state.name.clone());
                }
            }
            for def in tool_defs {
                // A server the operator marked Private keeps its tools out of the model's
                // tool list entirely; `McpTool::run` re-checks so a mid-session toggle also
                // takes effect.
                let exposed = mcp_inner
                    .mcp_visibility
                    .lock()
                    .map(|m| m.is_public(&def.server))
                    .unwrap_or(false);
                if !exposed {
                    continue;
                }
                let mcp_tool = McpTool {
                    server: def.server,
                    tool: def.name,
                    description: def.description,
                    schema: def.input_schema,
                    annotations: def.annotations,
                    registry: Arc::clone(&mcp_inner.mcp),
                    visibility: std::sync::Arc::clone(&mcp_inner.mcp_visibility),
                };
                mcp_inner.tools.register(Box::new(mcp_tool));
            }
            // The wire protocol's non-tool half — resources, prompts, server listing — is only
            // reachable if something exposes it; `mcp.access` is that door.
            if configured > 0 {
                mcp_inner
                    .tools
                    .register(Box::new(crate::tools::mcp::McpAccess {
                        registry: Arc::clone(&mcp_inner.mcp),
                        visibility: Arc::clone(&mcp_inner.mcp_visibility),
                    }));
            }
            if let Err(err) = result {
                for state in &server_states {
                    if let Some(server_err) = &state.error {
                        eprintln!("vikram: MCP server `{}` failed: {server_err}", state.name);
                    }
                }
                mcp_inner.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("MCP discovery: {err}"),
                });
            }
            mcp_inner.emit(RuntimeEvent::McpChanged {
                configured,
                connected,
                tools: tool_count,
            });
            mcp_inner.publish_metrics();
        });

        let (installed, loaded) = {
            let plugins = inner.plugins.lock().unwrap_or_else(|e| {
                eprintln!("vikram: runtime plugins mutex poisoned; recovering");
                e.into_inner()
            });
            (plugins.installed(), plugins.loaded())
        };
        inner.emit(RuntimeEvent::PluginsChanged { installed, loaded });
        inner.emit(RuntimeEvent::Status(inner.status()));
        inner.publish_metrics();

        Ok(Self { handle })
    }

    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }
}

impl RuntimeHandle {
    /// Register a native stage handler on the running pipeline. See
    /// [`RuntimeInner::register_stage`].
    pub fn register_stage(
        &self,
        point: crate::pipeline::StagePoint,
        handler: Arc<dyn crate::pipeline::StageHandler>,
        priority: i32,
    ) {
        self.inner.register_stage(point, handler, priority);
    }

    pub fn tool_context(&self) -> ToolContext {
        self.inner.tool_context()
    }

    pub fn context(&self) -> Arc<crate::context::ContextLoader> {
        Arc::clone(&self.inner.context)
    }

    pub fn active_identity(&self) -> vikram_store::ActiveIdentity {
        self.inner.store.get_active_identity().unwrap_or_default()
    }

    pub fn set_active_identity(&self, identity: &vikram_store::ActiveIdentity) -> Result<()> {
        self.inner
            .store
            .set_active_identity(identity)
            .map_err(|e| RuntimeError::Store(e.to_string()))
    }

    pub fn learning(&self) -> &crate::LearningManager {
        &self.inner.learning.surface
    }

    /// Whether the runtime is still working out what a finished turn taught it.
    pub fn learning_busy(&self) -> bool {
        self.inner.review_tasks.load(Ordering::SeqCst) > 0
    }

    /// Wait for in-flight learning to land, up to the deadline; `true` means it settled. The result
    /// is staged either way — this only decides whether the caller sees it before exiting.
    pub async fn wait_for_learning(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.learning_busy() {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        true
    }

    pub fn trigger_learning_review(&self, session: &SessionId, snapshot_text: &str) {
        self.inner
            .spawn_learning_review(session.clone(), snapshot_text.to_owned());
    }

    pub fn tools(&self) -> &crate::tools::ToolRegistry {
        self.inner.tools()
    }

    /// The configuration this process is running with. Re-read from disk with [`Self::reload_config`].
    pub fn config(&self) -> Config {
        self.inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Re-read the configuration from disk and update the running copy. Rebuilds the provider when
    /// the model, endpoint, key, or provider kind changed.
    pub fn reload_config(&self) -> Result<()> {
        let new_config = Config::load()?;
        let old = self.inner.config.read().unwrap_or_else(|e| e.into_inner());
        let needs_rebuild = old.model != new_config.model
            || old.provider != new_config.provider
            || old.base_url != new_config.base_url
            || old.api_key_env != new_config.api_key_env
            || old.context_window != new_config.context_window
            || old.api_key() != new_config.api_key()
            || old.fallback_model != new_config.fallback_model
            || old.memory_provider != new_config.memory_provider;
        let memory_provider_changed = old.memory_provider != new_config.memory_provider;
        // Drop the read guard before taking the write lock.
        drop(old);

        *self.inner.model.lock().unwrap_or_else(|e| e.into_inner()) = new_config.model.clone();
        *self.inner.config.write().unwrap_or_else(|e| e.into_inner()) = new_config.clone();

        if needs_rebuild {
            let mut provider_slot = self.inner.provider.write().unwrap_or_else(|e| {
                eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
                e.into_inner()
            });
            let built = crate::provider::for_config(&new_config);
            match built {
                Ok(Some(provider)) => {
                    *provider_slot = Some(provider);
                }
                Ok(None) => {
                    *provider_slot = None;
                }
                Err(err) => {
                    // A bad key/endpoint must not silently drop the provider — the next turn
                    // would fail with "no provider" and no hint why.
                    *provider_slot = None;
                    self.inner.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: format!("provider reload failed: {err}"),
                    });
                }
            }
            if memory_provider_changed {
                match crate::MemoryProviderManager::from_config(
                    &new_config,
                    self.inner.memory.clone(),
                ) {
                    Ok(manager) => {
                        self.inner.memory_providers().shutdown_all();
                        *self.inner.memory_providers() = manager;
                    }
                    Err(err) => {
                        self.inner.emit(RuntimeEvent::Notice {
                            level: NoticeLevel::Warn,
                            text: format!("memory provider reload failed: {err}"),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Re-scan the skill directories and replace the skill registry. Returns the new count.
    pub fn reload_skills(&self) -> usize {
        let reg = SkillRegistry::for_workspace(&self.inner.workspace_root);
        let count = reg.count();
        *self.inner.skills.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime skills lock mutex poisoned; recovering");
            e.into_inner()
        }) = reg;
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: count,
            loaded: 0,
        });
        count
    }

    /// Flip one MCP server between private and public and return the new state as a label. The
    /// decision lives here because the runtime owns the manager and the file it persists to; an
    /// interface that flipped a copy would report a change that never happened.
    pub fn toggle_mcp_visibility(&self, server: &str) -> Result<String> {
        use vikram_mcp::visibility::Visibility;
        let mut manager = self.inner.mcp_visibility.lock().map_err(|_| {
            crate::error::RuntimeError::InvalidState("mcp visibility is locked".into())
        })?;
        let current = manager
            .get(server)
            .map(|entry| entry.visibility.clone())
            .unwrap_or_default();
        let next = match current {
            Visibility::Public => Visibility::Private,
            Visibility::Private => Visibility::Public,
        };
        manager.set_visibility(server, next.clone());
        Ok(next.label().to_owned())
    }

    /// The MCP servers this process knows about, as `(name, visibility label, exposed tools)`.
    pub fn mcp_servers(&self) -> Vec<(String, String, usize)> {
        let Ok(manager) = self.inner.mcp_visibility.lock() else {
            return Vec::new();
        };
        let mut servers: Vec<(String, String, usize)> = manager
            .list()
            .into_iter()
            .map(|entry| {
                (
                    entry.server_name.clone(),
                    entry.visibility.label().to_owned(),
                    entry.exposed_tools.len(),
                )
            })
            .collect();
        servers.sort_by(|a, b| a.0.cmp(&b.0));
        servers
    }

    pub fn workspace(&self) -> &WorkspaceManager {
        &self.inner.workspace
    }
    pub fn evolution(&self) -> std::sync::MutexGuard<'_, vikram_evolution::EvolutionEngine> {
        self.inner.learning.evolution.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
            e.into_inner()
        })
    }
    pub fn events(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.inner.bus.subscribe()
    }

    /// Publish an event on this runtime's bus, exactly as the runtime publishes its own. For
    /// embedders that drive work on the handle (the hub server starting a hive run, say) and
    /// need attached surfaces to see it happen without reaching into the runtime's internals.
    pub fn emit(&self, event: RuntimeEvent) {
        self.inner.emit(event);
    }

    pub fn snapshot(&self) -> StateSnapshot {
        self.inner.snapshot()
    }

    pub fn status(&self) -> RuntimeStatus {
        self.inner.status()
    }

    /// The posture in force for this process.
    pub fn mode(&self) -> PermissionMode {
        self.inner.mode()
    }

    /// The postures this runtime is allowed to take, in interface order.
    pub fn modes(&self) -> Vec<PermissionMode> {
        self.inner.availability.available()
    }

    /// Switch posture, and record it. A posture refused by a layer above this runtime is an error
    /// naming that layer, never a silent step down to something else.
    pub fn set_mode(&self, session: &SessionId, mode: PermissionMode) -> Result<()> {
        self.set_mode_ephemeral(session, mode)?;
        // A posture the operator picked is a standing choice, not a per-turn one. It is written
        // down the same way the model is, so a restart starts on what they chose instead of on the
        // default. The file is re-read first: the running copy predates any model chosen since
        // boot, and saving that copy would quietly undo it.
        let mut config = crate::config::Config::load()?;
        config.mode = mode;
        config.save()?;
        Ok(())
    }

    /// Change the posture for this process only. A surface that has no human at it — a pipe, a
    /// gateway — must refuse instead of prompting, but that adaptation belongs to *that run*.
    /// Writing it down would silently change the next interactive session's posture, which is how
    /// a `vikram chat` check made the TUI start on `unattended`.
    pub fn set_mode_ephemeral(&self, session: &SessionId, mode: PermissionMode) -> Result<()> {
        let previous = self.inner.mode();
        self.inner.set_mode(mode)?;
        if previous != mode {
            self.inner.journal(
                session,
                RecordKind::Policy,
                serde_json::json!({
                    "decision": "mode",
                    "from": previous.as_str(),
                    "to": mode.as_str(),
                    "scope": "run",
                }),
            );
            self.inner.emit(RuntimeEvent::ModeChanged {
                session: session.clone(),
                previous,
                mode,
            });
        }
        Ok(())
    }

    /// The durable allow-list, in saved order.
    pub fn allow_list(&self) -> Vec<Rule> {
        self.inner
            .rules
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime rules lock mutex poisoned; recovering");
                e.into_inner()
            })
            .snapshot()
    }

    /// Keep an approval past this request. Refused when a layer forbids keeping permissions at all.
    pub fn allow(&self, session: &SessionId, amendment: &str) -> Result<()> {
        if let Some((rule, layer)) = self.inner.availability.always_allow_refusal() {
            return Err(RuntimeError::Denied(format!(
                "approvals cannot be saved: {layer} sets `{rule}`"
            )));
        }
        let saved = self
            .inner
            .rules
            .lock()
            .expect("rules lock")
            .add_amendment(amendment)?;
        self.inner.journal(
            session,
            RecordKind::Policy,
            serde_json::json!({
                "decision": "allow-list",
                "rule": amendment,
                "saved": saved,
            }),
        );
        self.inner.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Info,
            text: if saved {
                format!("saved to the allow-list: {amendment}")
            } else {
                "already on the allow-list".to_owned()
            },
        });
        Ok(())
    }

    /// Drop the allow-list entry at `index` in [`Self::allow_list`].
    pub fn unallow(&self, index: usize) -> Result<Rule> {
        self.inner
            .rules
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime rules lock mutex poisoned; recovering");
                e.into_inner()
            })
            .remove(index)
    }

    /// Queue if a turn is running; otherwise start one immediately.
    /// Put a message into a session that already exists, the way a delegation result arrives: the
    /// transcript, the journal and the event stream all get it, and no model turn starts.
    ///
    /// This is how work that finished outside a conversation — a scheduled job's report, a bot's
    /// answer — lands back in one without pretending the operator typed it. It refuses a session
    /// this runtime does not hold, because a message written into a copy nobody is reading is not
    /// a delivery.
    pub fn post_message(&self, session: &SessionId, text: String) -> Result<()> {
        let Some(target) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        let message = vikram_contracts::Message::text(
            vikram_contracts::Role::System,
            text,
            vikram_contracts::Trust::Host,
        );
        target.push_message(message.clone(), crate::types::now_ms());
        self.inner.journal(
            session,
            RecordKind::Message,
            serde_json::json!({"message": message}),
        );
        self.inner.emit(RuntimeEvent::MessageCommitted {
            session: session.clone(),
            message,
        });
        Ok(())
    }

    pub fn submit(&self, session: &SessionId, text: String) -> Result<()> {
        self.submit_message(session, Message::user(text))
    }

    /// Declare (or clear, with `None`) the shell check a session's turns must pass before a
    /// `Completed` answer is delivered — the session-level counterpart of a worker brief's
    /// `verify_command`. The check runs through the same sandboxed path `shell.run` uses, once
    /// per turn at most [`crate::turn`] decides to ask for it; a failure is handed back to the
    /// model with the output, bounded so a check that can never pass cannot trap the turn.
    pub fn set_verify_command(&self, session: &SessionId, command: Option<String>) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        session.set_verify_command(command);
        Ok(())
    }

    /// Custom slash commands visible to this runtime: project `.vikram/commands/*.md` over user
    /// `$VIKRAM_HOME/commands/*.md`.
    pub fn custom_commands(&self) -> Vec<crate::custom_commands::CustomCommand> {
        crate::custom_commands::discover(&self.inner.workspace_root, &crate::config::vikram_home())
    }

    /// Expand `/<name> <args>` into the prompt it stands for, or `None` when no such command
    /// exists. The caller submits the result through the same path as a typed message.
    pub fn expand_custom_command(&self, name: &str, args: &str) -> Option<String> {
        self.custom_commands()
            .into_iter()
            .find(|command| command.name == name)
            .map(|command| crate::custom_commands::expand(&command, args))
    }

    /// Submit a turn the caller has already built, which is the only way an image reaches a model:
    /// [`Self::submit`] can only carry text.
    ///
    /// The queue behind a busy session is text-only, so images are supported on an idle session
    /// only for now. A queued message that carries images is refused rather than silently stripped:
    /// the turn would otherwise run without the attachment the operator meant it to have.
    pub fn submit_message(&self, session: &SessionId, message: Message) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        if session.is_busy() {
            if message.images().next().is_some() {
                return Err(RuntimeError::InvalidState(
                    "images cannot be queued behind a running turn; wait for it to finish".into(),
                ));
            }
            let Some(depth) = session.enqueue(message.text_body()) else {
                return Err(RuntimeError::InvalidState(format!(
                    "the follow-up queue is full ({} waiting); let the turn finish or cancel it first",
                    SessionRuntime::MAX_QUEUED_FOLLOW_UPS
                )));
            };
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("queued ({depth} waiting)"),
            });
            self.inner.publish_session(&session);
            return Ok(());
        }
        crate::turn::spawn_turn(Arc::clone(&self.inner), session, message, None);
        Ok(())
    }

    /// Run a command the operator typed at the `!` prompt. It is gated, approved and journaled by
    /// the same path a model-issued tool call takes; the only difference is provenance — this one
    /// is authored by the human at the keyboard, so it carries `Trust::User`.
    ///
    /// Returns as soon as the command is accepted. The `$ command` line, any approval prompt and
    /// the output all arrive on the event stream, so the interface never blocks on the process.
    pub fn run_user_command(&self, session: &SessionId, command: String) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        if command.trim().is_empty() {
            return Err(RuntimeError::InvalidState("no command to run".into()));
        }
        let inner = Arc::clone(&self.inner);
        let session_id = session.id.clone();
        inner.emit(RuntimeEvent::MessageCommitted {
            session: session_id.clone(),
            message: Message::system(format!("$ {command}")),
        });
        let call =
            vikram_contracts::ToolCall::new("shell.run", serde_json::json!({ "command": command }));
        tokio::spawn(async move {
            let (content, ok) = crate::turn::run_operator_tool(&inner, &session, &call).await;
            // A command that produced no output needs no transcript line; a refusal always does.
            if !ok || !content.trim().is_empty() {
                let text = if ok {
                    content
                } else {
                    format!("error: {content}")
                };
                inner.emit(RuntimeEvent::MessageCommitted {
                    session: session_id,
                    message: Message::system(text),
                });
            }
        });
        Ok(())
    }

    /// Choose the model every later request carries, and keep the choice: the live name, the
    /// session row, `$VIKRAM_HOME/config.json` and the journal all move together, so a restart
    /// starts on the model that was picked rather than on the one that happened to be configured.
    pub fn set_model(&self, session: &SessionId, model: String) -> Result<()> {
        let model = model.trim().to_owned();
        if model.is_empty() {
            return Err(RuntimeError::InvalidState(
                "a model name cannot be empty".into(),
            ));
        }
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        let now = now_ms();
        *self.inner.model.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime model lock mutex poisoned; recovering");
            e.into_inner()
        }) = model.clone();
        session.set_model(Some(model.clone()), now);
        self.inner
            .store
            .set_session_model(&session.id, Some(&model), now)
            .map_err(|err| RuntimeError::Store(err.to_string()))?;

        let mut config = self
            .inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        config.model = model.clone();
        config.save()?;

        self.inner.journal(
            &session.id,
            RecordKind::Status,
            serde_json::json!({ "model": model, "set_by": "command" }),
        );
        self.inner.publish_session(&session);
        self.inner.publish_metrics();

        // A provider that was never built at boot (no key yet, e.g.) can still come up now: the
        // operator naming a model here is exactly the moment the endpoint is known. A live
        // provider built for a *different* model must also be rebuilt: its requests carry
        // the model it was constructed with, so keeping it would silently ignore the choice.
        let mut provider_slot = self.inner.provider.write().unwrap_or_else(|e| {
            eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
            e.into_inner()
        });
        let needs_rebuild = match provider_slot.as_ref() {
            None => true,
            Some(p) => p.model() != model,
        };
        if needs_rebuild {
            let built = crate::provider::for_config(&config);
            match built {
                Ok(Some(provider)) => {
                    *provider_slot = Some(provider);
                    self.inner.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Info,
                        text: format!("provider connected for `{model}`; turns can start now"),
                    });
                }
                _ => {
                    drop(provider_slot);
                    self.inner.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: format!(
                            "model set to `{model}`; no endpoint is configured yet, so a turn cannot start"
                        ),
                    });
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Point this process at another endpoint, live.
    ///
    /// The choice is written to `$VIKRAM_HOME/config.json` and the provider is rebuilt from it, so
    /// the next turn costs no restart. A key the new endpoint has not been given yet is not a
    /// failure: the switch is kept and the notice names the variable that is still empty.
    pub fn set_provider(
        &self,
        base_url: String,
        api_key_env: String,
        provider: String,
    ) -> Result<()> {
        let base_url = base_url.trim().to_owned();
        if base_url.is_empty() {
            return Err(RuntimeError::InvalidState(
                "an endpoint cannot be empty".into(),
            ));
        }
        let api_key_env = api_key_env.trim().to_owned();
        if api_key_env.is_empty() {
            return Err(RuntimeError::InvalidState(
                "a key variable cannot be empty".into(),
            ));
        }
        // Start from the configuration this process is actually running with, the way `set_model`
        // does: the model may have been chosen live from a config file that does not exist yet, and
        // saving a fresh read would quietly drop it.
        let mut config = self.config();
        config.base_url = base_url.clone();
        config.api_key_env = api_key_env.clone();
        config.provider = if provider.trim().is_empty() {
            "openai".to_owned()
        } else {
            provider.trim().to_owned()
        };
        config.save()?;
        self.reload_config()?;

        let key_state = if self.config().api_key().is_some() {
            format!("${api_key_env} is set")
        } else {
            format!("${api_key_env} is empty — add it to $VIKRAM_HOME/.env")
        };
        let (level, text) = if self.inner.provider.read().expect("provider lock").is_some() {
            (
                NoticeLevel::Info,
                format!("endpoint now {base_url} ({key_state})"),
            )
        } else {
            (
                NoticeLevel::Warn,
                format!("endpoint saved as {base_url}, but no provider could start: {key_state}"),
            )
        };
        self.inner.emit(RuntimeEvent::Notice { level, text });
        self.inner.publish_metrics();
        Ok(())
    }

    /// Read the endpoint's own model list without holding up the interface: the answer arrives as
    /// [`RuntimeEvent::ModelsListed`], including when the endpoint refuses or cannot be reached.
    pub fn refresh_models(&self) {
        let inner = Arc::clone(&self.inner);
        let base_url = inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .base_url
            .clone();
        let api_key = inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .api_key();
        tokio::spawn(async move {
            let outcome = if base_url.trim().is_empty() {
                Err("no endpoint is configured (`base_url`)".to_owned())
            } else {
                match api_key {
                    // The listing is a read of the operator's own endpoint, so it needs the key the
                    // config names — a local server accepts any bearer token, but the variable is
                    // still what says which key to send.
                    None => Err(format!(
                        "no key found: `${}` is empty",
                        inner
                            .config
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .api_key_env
                    )),
                    Some(key) => {
                        // A listing that fails on the wire is retried once: the first attempt is
                        // often a cold TLS handshake, and an empty panel is a worse answer than a
                        // second try that costs a fraction of a second.
                        let mut attempt = 0u32;
                        loop {
                            match crate::openai::list_models(&base_url, &key).await {
                                Err(err) if attempt == 0 && err.starts_with("could not reach") => {
                                    attempt += 1;
                                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                                }
                                outcome => break outcome,
                            }
                        }
                    }
                }
            };
            let (models, error) = match outcome {
                Ok(models) => (models, None),
                Err(err) => (Vec::new(), Some(err)),
            };
            inner.emit(RuntimeEvent::ModelsListed { models, error });
        });
    }

    pub fn queue(&self, session: &SessionId, text: String) -> Result<()> {
        // Submitting is the honest implementation of "send this": it enqueues behind a running turn
        // and starts one when nothing is running. Enqueueing unconditionally — which is what this
        // did — stranded the text on an idle session forever, because the queue is only drained at
        // the end of a turn and no turn was ever going to end.
        self.submit(session, text)
    }

    /// Steer a running turn: inject an instruction at the next safe point (between tool calls).
    /// If no turn is running, falls back to a normal submit.
    pub fn steer(&self, session: &SessionId, text: String) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        if session.is_busy() {
            session.steer(text);
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: "steered".into(),
            });
            self.inner.publish_session(&session);
            Ok(())
        } else {
            self.submit(&session.id, text)
        }
    }

    /// Everything waiting behind the running turn: the pending steer first, then the queue in run
    /// order. `target` is the stable handle the management calls take — `"steer"` or `"q<index>"`.
    pub fn pending_list(&self, session: &SessionId) -> Result<Vec<PendingMessage>> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        let mut items = Vec::new();
        if let Some(text) = session.pending_steer() {
            items.push(PendingMessage {
                target: "steer".into(),
                steer: true,
                text,
            });
        }
        for (index, text) in session.queue_items().into_iter().enumerate() {
            items.push(PendingMessage {
                target: format!("q{index}"),
                steer: false,
                text,
            });
        }
        Ok(items)
    }

    /// Rewrite a pending message. `target` is `"steer"` or `"q<index>"` from [`Self::pending_list`].
    pub fn pending_update(&self, session: &SessionId, target: &str, text: String) -> Result<()> {
        let session = self.pending_session(session)?;
        let ok = match pending_index(target) {
            Some(PendingTarget::Steer) => {
                session.steer(text);
                true
            }
            Some(PendingTarget::Queue(index)) => session.update_queue(index, text),
            None => false,
        };
        if ok {
            self.inner.publish_session(&session);
            Ok(())
        } else {
            Err(RuntimeError::InvalidState(format!(
                "no pending message `{target}`"
            )))
        }
    }

    /// Drop a pending message without running it.
    pub fn pending_remove(&self, session: &SessionId, target: &str) -> Result<()> {
        let session = self.pending_session(session)?;
        let ok = match pending_index(target) {
            Some(PendingTarget::Steer) => {
                session.clear_steer();
                true
            }
            Some(PendingTarget::Queue(index)) => session.remove_queue(index).is_some(),
            None => false,
        };
        if ok {
            self.inner.publish_session(&session);
            Ok(())
        } else {
            Err(RuntimeError::InvalidState(format!(
                "no pending message `{target}`"
            )))
        }
    }

    /// Reorder a queued message by `delta` positions; the steer row does not move.
    pub fn pending_move(&self, session: &SessionId, target: &str, delta: isize) -> Result<()> {
        let session = self.pending_session(session)?;
        let ok = match pending_index(target) {
            Some(PendingTarget::Queue(index)) => {
                let to = index as isize + delta;
                session.move_queue(index, to.max(0) as usize)
            }
            _ => false,
        };
        if ok {
            self.inner.publish_session(&session);
            Ok(())
        } else {
            Err(RuntimeError::InvalidState(format!(
                "cannot move `{target}`"
            )))
        }
    }

    /// Flip a message between steer and queue: the steer demotes to the back of the queue, a queued
    /// message promotes to steer (any steer already waiting drops back into the queue first).
    pub fn pending_flip(&self, session: &SessionId, target: &str) -> Result<()> {
        let session = self.pending_session(session)?;
        let ok = match pending_index(target) {
            Some(PendingTarget::Steer) => {
                session.steer_to_queue();
                true
            }
            Some(PendingTarget::Queue(index)) => session.queue_to_steer(index),
            None => false,
        };
        if ok {
            self.inner.publish_session(&session);
            Ok(())
        } else {
            Err(RuntimeError::InvalidState(format!(
                "cannot flip `{target}`"
            )))
        }
    }

    fn pending_session(&self, id: &SessionId) -> Result<Arc<SessionRuntime>> {
        self.inner
            .session(id)
            .ok_or_else(|| RuntimeError::SessionNotFound(id.clone()))
    }

    pub fn cancel(&self, session: &SessionId) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        session.cancel_handle().cancel();
        self.inner.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Warn,
            text: "cancelling".into(),
        });
        Ok(())
    }

    /// Attach the operator's feedback to this session's most recent recorded experience.
    /// `/feedback <text>` — the field has been stored since experiences existed but nothing
    /// wrote it; this is the writer. Feedback lands on the newest experience whose metadata
    /// names this session, so a `/feedback` right after a turn annotates that turn.
    pub fn record_feedback(&self, session: &SessionId, text: &str) -> Result<String> {
        let sess = self
            .inner
            .session(session)
            .ok_or_else(|| RuntimeError::SessionNotFound(session.clone()))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(RuntimeError::InvalidState(
                "feedback needs text — `/feedback <what was wrong or right>`".into(),
            ));
        }
        let agent_id = sess
            .bot()
            .map(|id| id.to_string())
            .unwrap_or_else(|| "main".to_owned());
        let engine = self
            .inner
            .learning
            .evolution
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let experiences = engine
            .experience
            .list(Some(&agent_id), 100)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        // Newest first; the first row naming this session is the turn the operator means.
        let target = experiences
            .iter()
            .find(|exp| {
                exp.metadata.get("session").and_then(|value| value.as_str())
                    == Some(session.as_str())
            })
            .ok_or_else(|| {
                RuntimeError::InvalidState(
                    "no recorded turn in this session to attach feedback to".into(),
                )
            })?;
        let id = target.id.clone();
        let request: String = target.user_request.chars().take(80).collect();
        engine
            .experience
            .set_feedback(&id, Some(text))
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        // Feedback lands after the turn-end reflection already ran, so reflect the annotated
        // row now: the operator's verdict becomes a proposal the learning policy can apply or
        // stage, instead of sitting unread until some unrelated re-reflection.
        let auto_memory =
            self.inner.learning.surface.policy_memory() == crate::learning::LearningPolicy::Auto;
        if let Ok(proposals) = engine.reflection.reflect_now(&id, &agent_id, auto_memory) {
            for proposal in proposals {
                if let Some(mapped) = crate::learning::proposal_from_evolution(&proposal, session) {
                    crate::learning::apply_or_stage(&self.inner, mapped);
                }
            }
        }
        Ok(format!("feedback recorded on {id} — \"{request}\""))
    }

    /// Fold this conversation now. `/compact`.
    pub fn compact_now(&self, session: &SessionId) -> Result<crate::compaction::CompactionReport> {
        if self.inner.session(session).is_none() {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        }
        self.inner
            .compact_now(session)
            .ok_or_else(|| RuntimeError::InvalidState("nothing to fold: the span is shorter than the minimum this policy allows, or an earlier fold already covered it".into()))
            .inspect(|_| self.inner.publish_metrics())
    }

    pub fn create_session(&self, title: Option<String>) -> Result<SessionId> {
        let session = self.inner.create_session(title)?;
        self.inner.publish_metrics();
        // Whoever opened the session is about to be told what happens next, so a scheduled job does
        // not have to be remembered by the person who set it.
        if let Some(next) = self.inner.next_scheduled_job() {
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("next scheduled: {next}"),
            });
        }
        // What the agent's own recorded turns did next, when they agree often enough to say it.
        let agent_id = session
            .bot()
            .map(|id| id.to_string())
            .unwrap_or_else(|| "main".to_owned());
        if let Some(text) = crate::learning::likely_next_step_notice(&self.inner, &agent_id) {
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text,
            });
        }
        Ok(session.id.clone())
    }

    /// Name a session by hand. This is the operator's own title and it is permanent: provenance
    /// moves to `manual`, and automatic naming is barred from this session from here on — including
    /// after a restart, because the flag is stored with the row. An empty title is refused rather
    /// than silently reverting to a placeholder.
    pub fn rename_session(&self, session: &SessionId, title: String) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        let title = titling::clip(title.trim(), titling::MAX_TITLE_CHARS);
        if title.chars().filter(|c| !c.is_whitespace()).count() < 2 {
            return Err(RuntimeError::InvalidState(
                "a session title needs at least two characters".into(),
            ));
        }
        session.set_title(&title, now_ms());
        session.set_title_source(vikram_store::TITLE_MANUAL);
        session.set_title_status(vikram_store::TITLE_READY);
        self.inner
            .store
            .rename_session(&session.id, &title, now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.inner.publish_session(&session);
        Ok(())
    }

    /// Throw away the current name and derive a fresh one from the conversation. `/retitle`.
    ///
    /// `force` is what makes this usable on a session the operator renamed earlier: it clears the
    /// `manual` bar, because asking for a regenerated title *is* the consent to let naming write
    /// again. Without it this only works on sessions that never got a name.
    pub fn retitle_session(&self, session: &SessionId, force: bool) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        if !force && !session.accepts_derived_title() {
            return Err(RuntimeError::InvalidState(
                "this title was set by hand; renaming is how you change it".into(),
            ));
        }
        let Some(seed) = titling::seed(&session.messages()) else {
            return Err(RuntimeError::InvalidState(
                "nothing to name this session after yet".into(),
            ));
        };
        session.set_title_source(vikram_store::TITLE_GENERIC);
        session.set_title_status(vikram_store::TITLE_PENDING);
        session.release_titling();
        self.inner
            .store
            .mark_session_title_pending(&session.id, vikram_store::TITLE_GENERIC)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.inner.publish_session(&session);
        session.claim_titling();
        self.inner.spawn_titling(session, seed);
        Ok(())
    }

    /// Close a tab. The session stops running and leaves the live set, but nothing is deleted: the
    /// tab was a view onto a transcript, and the transcript lives in the store. A closed session
    /// comes back whole through [`Self::open_session`]. Only [`Self::delete_session`] destroys one.
    pub fn close_session(&self, session: &SessionId) -> Result<()> {
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        // Stage: session_lifecycle — close observes while the session is still live; the
        // transcript stays in the store either way, so a refusal cannot veto this.
        let _ = dispatch_lifecycle_stage(
            &self.inner,
            crate::pipeline::StagePoint::SessionLifecycle,
            &session,
            &session.title(),
            crate::pipeline::StagePayload::SessionLifecycle(
                crate::pipeline::SessionLifecyclePayload {
                    op: crate::pipeline::SessionLifecycleOp::Close,
                    session: session.id.clone(),
                    title: session.title(),
                },
            ),
            false,
        );
        session.cancel_handle().cancel();
        self.inner
            .sessions
            .lock()
            .expect("sessions lock")
            .retain(|s| s.id != session.id);
        // The close has to reach the store, or it only lasts until the process exits: startup
        // rehydrates every row that is still `active`, so a tab the operator dismissed came back on
        // the next launch. Nothing is deleted here — the row and its transcript stay, and
        // `open_session` flips it back to `active` when it is reopened.
        self.inner
            .store
            .set_session_status(&session.id, "closed", now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.inner
            .emit(RuntimeEvent::SessionClosed(session.id.clone()));
        self.inner.dispatch_hook_journaled(
            &session.id,
            &crate::hooks::HookContext::new(crate::hooks::HookPoint::SessionEnd)
                .with_session(session.id.as_str())
                .with_workspace(self.inner.workspace_root.display().to_string())
                .with_model(self.inner.model())
                .with_text(session.title())
                .with_details(serde_json::json!({"title": session.title()})),
        );
        self.inner.memory_providers().on_session_end(
            session
                .messages()
                .iter()
                .filter_map(|m| serde_json::to_value(m).ok())
                .collect(),
        );
        self.inner.publish_metrics();
        Ok(())
    }

    /// Destroy a session and everything journalled against it. Deliberately separate from closing a
    /// tab, so that the destructive path cannot be reached by clicking the wrong cell.
    pub fn delete_session(&self, session: &SessionId) -> Result<()> {
        if let Some(live) = self.inner.session(session) {
            live.cancel_handle().cancel();
        }
        let title = self
            .inner
            .session(session)
            .map(|live| live.title())
            .or_else(|| {
                self.inner
                    .store
                    .get_session(session)
                    .ok()
                    .flatten()
                    .map(|row| row.title)
            })
            .unwrap_or_default();
        let ended_messages = self
            .inner
            .session(session)
            .map(|live| live.messages())
            .unwrap_or_default();
        // Stage: session_lifecycle — delete observes before the store row goes. A stored-only
        // session gets a runtime built from its row for the context; it is never pushed live.
        let lifecycle_session = self.inner.session(session).or_else(|| {
            self.inner
                .store
                .get_session(session)
                .ok()
                .flatten()
                .map(|row| Arc::new(SessionRuntime::from_row(row)))
        });
        if let Some(lifecycle_session) = lifecycle_session {
            let _ = dispatch_lifecycle_stage(
                &self.inner,
                crate::pipeline::StagePoint::SessionLifecycle,
                &lifecycle_session,
                &lifecycle_session.title(),
                crate::pipeline::StagePayload::SessionLifecycle(
                    crate::pipeline::SessionLifecyclePayload {
                        op: crate::pipeline::SessionLifecycleOp::Delete,
                        session: session.clone(),
                        title: lifecycle_session.title(),
                    },
                ),
                false,
            );
        }
        self.inner
            .store
            .delete_session(session)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        // The row is gone; reclaim the managed directory unless a surviving session (a fork
        // inherits the source's workspace_path) still resolves inside it.
        self.inner.workspace.remove_session_dir(session);
        self.inner
            .sessions
            .lock()
            .expect("sessions lock")
            .retain(|s| &s.id != session);
        self.inner
            .emit(RuntimeEvent::SessionClosed(session.clone()));
        self.inner.dispatch_hook_journaled(
            session,
            &crate::hooks::HookContext::new(crate::hooks::HookPoint::SessionEnd)
                .with_session(session.as_str())
                .with_workspace(self.inner.workspace_root.display().to_string())
                .with_model(self.inner.model())
                .with_text(&title)
                .with_details(serde_json::json!({"title": title, "deleted": true})),
        );
        self.inner.memory_providers().on_session_end(
            ended_messages
                .iter()
                .filter_map(|m| serde_json::to_value(m).ok())
                .collect(),
        );
        self.inner.publish_metrics();
        Ok(())
    }

    /// Bring a stored session back into the live set with its transcript replayed. The same work the
    /// startup pass does for every row, done for one: build the runtime from the row, replay the
    /// journal, then announce it so any open view can pick it up.
    pub fn open_session(&self, session: &SessionId) -> Result<SessionId> {
        if let Some(live) = self.inner.session(session) {
            return Ok(live.id.clone());
        }
        let row = self
            .inner
            .store
            .get_session(session)
            .map_err(|e| RuntimeError::Store(e.to_string()))?
            .ok_or_else(|| RuntimeError::SessionNotFound(session.clone()))?;
        // Reopening a dismissed tab puts it back on the active list, so the next launch and the CLI
        // listings see it again instead of treating it as still closed.
        self.inner
            .store
            .set_session_status(&row.id, "active", now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        let live = Arc::new(SessionRuntime::from_row(row));
        if let Ok(Some((parent, depth))) = self.inner.store.session_lineage(&live.id) {
            live.set_parent(Some(parent));
            live.set_depth(depth);
        }
        let records = match self.inner.store.replay_messages(&live.id) {
            Ok(records) => records,
            Err(err) => {
                self.inner.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("could not replay the transcript: {err}"),
                });
                Vec::new()
            }
        };
        hydrate_transcript(&live, records);
        self.inner
            .sessions
            .lock()
            .expect("sessions lock")
            .push(Arc::clone(&live));
        self.inner
            .memory_providers()
            .initialize_all(live.id.as_str());
        self.inner
            .emit(RuntimeEvent::SessionUpdated(live.snapshot()));
        // Stage: session_lifecycle — open observes the session now live; nothing left to veto.
        let _ = dispatch_lifecycle_stage(
            &self.inner,
            crate::pipeline::StagePoint::SessionLifecycle,
            &live,
            &live.title(),
            crate::pipeline::StagePayload::SessionLifecycle(
                crate::pipeline::SessionLifecyclePayload {
                    op: crate::pipeline::SessionLifecycleOp::Open,
                    session: live.id.clone(),
                    title: live.title(),
                },
            ),
            false,
        );
        self.inner.publish_metrics();
        Ok(live.id.clone())
    }

    /// The conversation the journal still holds for `session`, with no context fold applied.
    ///
    /// This is the transcript the operator read, not the window the model is sent: a fold replaces
    /// old messages only in the request, and their journal rows remain until retention. `/history`
    /// is the surface for it, so a compacted conversation does not become unreadable.
    pub fn history(&self, session: &SessionId) -> Result<Vec<Message>> {
        let exists = self
            .inner
            .store
            .get_session(session)
            .map_err(|e| RuntimeError::Store(e.to_string()))?
            .is_some();
        if !exists {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        }
        let records = self
            .inner
            .store
            .replay_messages(session)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        let (messages, _) = crate::compaction::replay_transcript(
            records
                .into_iter()
                .filter(|record| record.kind != RecordKind::Compaction)
                .map(|record| (record.seq, record.ts_ms, record.kind, record.payload)),
        );
        Ok(messages)
    }

    /// Every session the store knows, live ones first. Built from both halves because a closed tab is
    /// not a deleted session: the live set says what is running, the store says what exists.
    pub fn session_catalogue(&self) -> Vec<SessionSummary> {
        let live = self.inner.session_list();
        let mut rows = Vec::with_capacity(live.len());
        for session in &live {
            rows.push(SessionSummary {
                id: session.id.clone(),
                title: session.title.lock().map(|t| t.clone()).unwrap_or_default(),
                model: session.model.lock().ok().and_then(|m| m.clone()),
                messages: session.messages.lock().map(|m| m.len()).unwrap_or(0),
                open: true,
                updated_ms: session.updated_ms.load(Ordering::Relaxed),
            });
        }
        if let Ok(stored) = self.inner.store.browse_sessions() {
            for (row, count) in stored {
                if rows.iter().any(|s| s.id == row.id) {
                    continue;
                }
                rows.push(SessionSummary {
                    id: row.id,
                    title: row.title,
                    model: row.model,
                    messages: count as usize,
                    open: false,
                    updated_ms: row.updated_ms,
                });
            }
        }
        rows
    }

    /// Fork a session: a new session that continues from the source's transcript. The journal
    /// is copied, the source is recorded as the fork's parent, and the new session is loaded
    /// live so the operator can keep talking to it immediately.
    pub fn fork_session(&self, session: &SessionId) -> Result<SessionId> {
        if self.inner.session(session).is_none() {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        }
        let fork = self
            .inner
            .store
            .fork_session(session, now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?
            .ok_or_else(|| RuntimeError::SessionNotFound(session.clone()))?;
        // Load the fork live, with the same transcript a restart would replay for it.
        let row = self
            .inner
            .store
            .get_session(&fork.id)
            .map_err(|e| RuntimeError::Store(e.to_string()))?
            .ok_or_else(|| RuntimeError::SessionNotFound(fork.id.clone()))?;
        let live = Arc::new(SessionRuntime::from_row(row));
        let records = match self.inner.store.replay_messages(&live.id) {
            Ok(records) => records,
            Err(err) => {
                self.inner.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("could not replay the transcript: {err}"),
                });
                Vec::new()
            }
        };
        hydrate_transcript(&live, records);
        self.inner
            .sessions
            .lock()
            .expect("sessions lock")
            .push(Arc::clone(&live));
        // A fork continues the source's conversation, so it resolves the same shared memory
        // shelves. Binding happens on every recall anyway; doing it here as well means the fork
        // is already scoped before anything can read it.
        crate::learning::bind_session_memory_scopes(&self.inner, &live);
        self.inner
            .emit(RuntimeEvent::SessionCreated(live.snapshot()));
        // Stage: session_lifecycle — a fork is a create the operator named differently; the
        // stage observes it like `open`, with no veto.
        let _ = dispatch_lifecycle_stage(
            &self.inner,
            crate::pipeline::StagePoint::SessionLifecycle,
            &live,
            &live.title(),
            crate::pipeline::StagePayload::SessionLifecycle(
                crate::pipeline::SessionLifecyclePayload {
                    op: crate::pipeline::SessionLifecycleOp::Fork,
                    session: live.id.clone(),
                    title: live.title(),
                },
            ),
            false,
        );
        self.inner.publish_metrics();
        Ok(live.id.clone())
    }

    /// Export a session as text: JSON for machines, Markdown for people. Reads the store, so
    /// a session this process is not holding can still be exported exactly.
    pub fn export_session(
        &self,
        session: &SessionId,
        format: vikram_store::ExportFormat,
    ) -> Result<String> {
        self.inner
            .store
            .export_session_text(session, format, now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?
            .ok_or_else(|| RuntimeError::SessionNotFound(session.clone()))
    }

    /// Sessions whose journal ends mid-work, as the store reports them.
    pub fn interrupted_sessions(&self) -> Result<Vec<vikram_store::InterruptedSession>> {
        self.inner
            .store
            .list_interrupted_sessions()
            .map_err(|e| RuntimeError::Store(e.to_string()))
    }

    /// Recover one interrupted session: complete its pending tool calls in the journal so the
    /// transcript is whole again. Returns the calls that were answered.
    pub fn recover_session(
        &self,
        session: &SessionId,
    ) -> Result<Vec<vikram_contracts::ToolCallId>> {
        let answered = self
            .inner
            .store
            .recover_interrupted_session(session, now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        // Rebuild the live transcript from the journal if this session is loaded, so the
        // recovery is visible immediately rather than on the next restart.
        if let Some(live) = self.inner.session(session) {
            let records = match self.inner.store.replay_messages(&live.id) {
                Ok(records) => records,
                Err(err) => {
                    self.inner.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: format!("could not replay the transcript: {err}"),
                    });
                    Vec::new()
                }
            };
            if records.is_empty() {
                return Ok(answered);
            }
            let messages = crate::compaction::project_from_journal(
                records
                    .into_iter()
                    .map(|record| (record.seq, record.kind, record.payload)),
            );
            *live.messages.lock().unwrap_or_else(|e| {
                eprintln!("vikram: runtime messages lock mutex poisoned; recovering");
                e.into_inner()
            }) = messages;
            self.inner.publish_session(&live);
        }
        Ok(answered)
    }

    pub fn spawn_agent(&self, profile: BotId, task: String, session: SessionId) -> Result<()> {
        self.spawn_agent_with_category(profile, task, session, None)
    }

    /// `spawn_agent` with the task category the delegating call declared. The declaration is
    /// journaled on the child session so a restored session recovers it, and the turn's
    /// recorded experience carries it as `task_category` — the label `score_agents` routes by —
    /// instead of the post-hoc tool-derived one. `None` (or `"general"`) means undeclared.
    pub fn spawn_agent_with_category(
        &self,
        profile: BotId,
        task: String,
        session: SessionId,
        declared_category: Option<String>,
    ) -> Result<()> {
        let Some(agent) = self.inner.bots.get(&profile) else {
            return Err(RuntimeError::AgentNotFound(profile.to_string()));
        };
        let Some(parent) = self.inner.session(&session) else {
            return Err(RuntimeError::SessionNotFound(session));
        };
        // The floor already refuses a Delegate *action* past the limit; this refuses the spawn
        // itself, so a deep chain cannot be built by a path that skipped the gate.
        let depth = parent.depth() + 1;
        let limit = self.inner.policy().max_delegation_depth();
        if depth > limit {
            return Err(RuntimeError::InvalidState(format!(
                "delegation depth {depth} exceeds the limit of {limit}"
            )));
        }
        // One run per bot. A second spawn while the first is still working would replace the
        // session, task and cancel token underneath it, and both turns would answer as the same
        // bot. Everything below is synchronous, so this check cannot be raced mid-spawn.
        let running = agent.state().is_active()
            || agent.is_paused()
            || agent
                .session
                .lock()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: bot session lock mutex poisoned; recovering");
                    e.into_inner()
                })
                .clone()
                .and_then(|id| self.inner.session(&id))
                .is_some_and(|session| session.is_busy());
        if running {
            return Err(RuntimeError::InvalidState(format!(
                "{} already has a run in flight",
                agent.profile.name
            )));
        }
        // A delegation hook may refuse the spawn before a session exists for it; everything above
        // is a check that costs nothing, so a denial here is cheap and clean.
        let delegation = self.inner.dispatch_hook_journaled(
            &parent.id,
            &crate::hooks::HookContext::new(crate::hooks::HookPoint::DelegationStart)
                .with_session(parent.id.as_str())
                .with_workspace(self.inner.workspace_root.display().to_string())
                .with_model(self.inner.model())
                .with_text(task.as_str())
                .with_details(serde_json::json!({
                    "bot": profile.to_string(),
                    "task": task.as_str(),
                    "depth": depth,
                })),
        );
        if let Some(reason) = &delegation.effect.deny {
            return Err(RuntimeError::InvalidState(format!(
                "a plugin refused this delegation: {reason}"
            )));
        }
        // A delegated session is named for the agent that owns it and the work it was given, so the
        // tab reads "Arun — Security Review". The identity stays in the label because two bots
        // working on the same task must never look like one session.
        let subject = titling::sanitize(&titling::fallback(&task))
            .unwrap_or_else(|| titling::clip(&task, 28));
        let title = format!("{} — {}", agent.profile.name, subject);
        let agent_session = self.inner.create_session(Some(title.clone()))?;
        agent_session.set_bot(Some(profile.clone()), now_ms());
        agent_session.set_parent(Some(parent.id.clone()));
        agent_session.set_depth(depth);
        // A delegated agent inherits the parent's capability envelope. Without this a
        // worker whose brief permits `bot.run`/`hive.delegate` spawned an unrestricted
        // child (all tools, whole-workspace file scope), widening the parent's scope
        // through delegation. `None` stays `None`: an unscoped operator session was
        // never narrowed to begin with.
        let inherited_scope = parent.capability_scope();
        if !inherited_scope.is_unrestricted() {
            agent_session.set_capability_scope(Some(inherited_scope));
        }
        let _ = self
            .inner
            .store
            .set_session_bot(&agent_session.id, Some(&profile), now_ms());
        self.inner
            .store
            .set_session_lineage(&agent_session.id, Some(&parent.id), depth)?;
        // The declared category has no sessions column, so it rides the journal as a status
        // record — the same durable slot `hydrate_transcript` already scans for verify
        // evidence. Written before the brief so replay order matches spawn order.
        if let Some(category) = declared_category {
            let category: String = category.trim().chars().take(64).collect();
            if !category.is_empty() {
                agent_session.set_declared_category(Some(category.clone()));
                self.inner.journal(
                    &agent_session.id,
                    RecordKind::Status,
                    serde_json::json!({"delegation_category": category}),
                );
            }
        }
        // What crosses the boundary is a brief, not the parent's transcript: the live instruction
        // plus the decisions, files and open errors, inside the delegation budget.
        let brief = crate::compaction::delegation_brief(
            &agent_session.estimator(),
            &parent.messages(),
            self.inner
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context
                .delegation_budget_tokens,
        );
        if let Some(brief) = brief {
            let message = vikram_contracts::Message::text(
                vikram_contracts::Role::System,
                brief,
                vikram_contracts::Trust::Host,
            );
            agent_session.push_message(message.clone(), now_ms());
            self.inner.journal(
                &agent_session.id,
                RecordKind::Message,
                serde_json::json!({"message": message}),
            );
        }
        agent.set_task(Some(task.clone()));
        agent.set_state(BotState::Thinking);
        agent.set_session(Some(agent_session.id.clone()));
        *agent.paused.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime pause mutex poisoned; recovering");
            e.into_inner()
        }) = false;
        *agent.cancel.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime cancel mutex poisoned; recovering");
            e.into_inner()
        }) = vikram_contracts::CancellationToken::new();
        let bg = self.inner.tasks.start(
            format!("bot: {}", agent.profile.name),
            agent_session.id.clone(),
        );
        self.inner.publish_bot(&agent);
        self.inner.task_snapshot(&bg);
        self.inner
            .emit(RuntimeEvent::SessionCreated(agent_session.snapshot()));
        // The delegation belongs to the session that asked for it: without this row the parent's
        // transcript shows a child tab appear and an answer arrive with nothing between.
        self.inner.emit_activity(
            &parent.id,
            crate::types::ActivityKind::Delegated,
            title.clone(),
            Some(profile.clone()),
            parent.bot(),
            true,
        );
        self.inner.publish_metrics();

        // Stage: agent_lifecycle — the spawn is already durable (session, lineage, bot state);
        // the stage observes it as the delegated turn is about to start.
        let _ = dispatch_lifecycle_stage(
            &self.inner,
            crate::pipeline::StagePoint::AgentLifecycle,
            &agent_session,
            &task,
            crate::pipeline::StagePayload::AgentLifecycle(crate::pipeline::AgentLifecyclePayload {
                op: crate::pipeline::AgentLifecycleOp::Spawn,
                agent: Some(profile.clone()),
                parent: parent.id.clone(),
                session: agent_session.id.clone(),
                task: task.clone(),
                delivered: false,
            }),
            false,
        );

        crate::turn::spawn_turn(
            Arc::clone(&self.inner),
            agent_session,
            Message::user(task),
            Some(crate::turn::AgentRun {
                agent,
                task_id: bg.id.clone(),
            }),
        );
        Ok(())
    }

    pub fn control_bot(&self, id: &BotId, control: BotControl) -> Result<()> {
        let Some(agent) = self.inner.bots.get(id) else {
            return Err(RuntimeError::AgentNotFound(id.to_string()));
        };
        match control {
            BotControl::Pause => {
                *agent.paused.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime pause mutex poisoned; recovering");
                    e.into_inner()
                }) = true;
                agent.set_state(BotState::Paused);
                self.inner.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Info,
                    text: format!("{} paused", agent.profile.name),
                });
            }
            BotControl::Resume => {
                *agent.paused.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime pause mutex poisoned; recovering");
                    e.into_inner()
                }) = false;
                if agent.state() == BotState::Paused {
                    agent.set_state(BotState::Running);
                }
            }
            BotControl::Stop => {
                agent.cancel_handle().cancel();
                // The turn snapshots the *session's* token, not the bot's, so cancelling only
                // the bot token stopped nothing. Cancel the session the run is actually in.
                let session_id = agent
                    .session
                    .lock()
                    .unwrap_or_else(|e| {
                        eprintln!("vikram: bot session lock mutex poisoned; recovering");
                        e.into_inner()
                    })
                    .clone();
                if let Some(session) = session_id.and_then(|id| self.inner.session(&id)) {
                    session.cancel_handle().cancel();
                }
                agent.set_state(BotState::Stopped);
                self.inner.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("{} stopped", agent.profile.name),
                });
            }
        }
        self.inner.publish_bot(&agent);
        self.inner.publish_metrics();
        Ok(())
    }

    pub fn answer_approval(&self, approval: &ApprovalId, allow: bool, persist: bool) -> Result<()> {
        let pending = self
            .inner
            .approvals
            .lock()
            .expect("approvals lock")
            .remove(approval);
        let Some(pending) = pending else {
            return Err(RuntimeError::InvalidState(
                "approval is no longer pending".into(),
            ));
        };
        if persist {
            // Keep exactly the scope the prompt proposed. Nothing here widens a permission: the
            // saved rule is an operator-tier rule, still under the mandatory floor. Denying this
            // call while saving the rule is a real answer: settle this one as a refusal, and stop
            // asking about the same shape of request next time.
            match pending.prompt.amendment.as_deref() {
                Some(amendment) => self.allow(&pending.prompt.session, amendment)?,
                None => self.inner.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!(
                        "this approval cannot be saved: `{}` has no scope proposal",
                        pending.prompt.verb
                    ),
                }),
            }
        }
        let _ = pending.respond.send(allow);
        self.inner.emit(RuntimeEvent::ApprovalResolved {
            approval: approval.clone(),
            allowed: allow,
        });
        Ok(())
    }

    /// Answer a pending `ask_user` question. The sender is removed before it is used, so a request
    /// can be answered exactly once; the waiting turn then resumes with the answer.
    pub fn answer_question(&self, request_id: &str, answer: String) -> Result<()> {
        let sender = self
            .inner
            .questions
            .lock()
            .expect("questions lock")
            .remove(request_id);
        let Some(sender) = sender else {
            return Err(RuntimeError::InvalidState(
                "question is no longer pending".into(),
            ));
        };
        let _ = sender.send(answer.clone());
        self.inner.emit(RuntimeEvent::UserAnswerResolved {
            request_id: request_id.to_owned(),
            answer,
        });
        Ok(())
    }

    /// Abandon a pending `ask_user` question. Dropping the sender resolves the turn's wait as a
    /// cancellation, so the call fails honestly instead of blocking on an answer nobody will give.
    pub fn dismiss_question(&self, request_id: &str) {
        self.inner.close_question(request_id);
        self.inner.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Warn,
            text: "question dismissed".into(),
        });
    }

    pub fn bot_snapshots(&self) -> Vec<BotSnapshot> {
        self.inner.bots.snapshots()
    }

    /// Create a bot profile, persist it, and register it with the manager — the same path the
    /// store loader takes on startup, so a bot made here survives a restart.
    pub fn bot_create(&self, name: &str, role: &str, description: &str) -> Result<BotId> {
        let row = vikram_store::BotRow {
            id: BotId::generate(),
            name: name.to_owned(),
            role: role.to_owned(),
            description: description.to_owned(),
            icon: None,
            created_ms: now_ms(),
            soul: String::new(),
        };
        self.inner.store.save_bot(&row)?;
        let bot = Arc::new(ManagedBot::from_profile(row.into()));
        self.inner.bots.add(bot.clone());
        self.inner.publish_bot(&bot);
        Ok(bot.profile.id.clone())
    }

    /// Rename a bot profile. The store row is the source of truth; the live `ManagedBot` is
    /// rebuilt from it, which resets transient runtime state (task, progress, unread) — the
    /// profile itself, including its id, is preserved.
    pub fn bot_rename(&self, id: &BotId, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(RuntimeError::InvalidState("a bot needs a name".into()));
        }
        let rows = self.inner.store.list_bots()?;
        let Some(mut row) = rows.into_iter().find(|row| row.id == *id) else {
            return Err(RuntimeError::AgentNotFound(id.to_string()));
        };
        row.name = name.to_owned();
        self.inner.store.save_bot(&row)?;
        self.inner.bots.remove(id);
        let bot = Arc::new(ManagedBot::from_profile(row.into()));
        self.inner.bots.add(bot.clone());
        self.inner.publish_bot(&bot);
        Ok(())
    }

    /// The conversation a bot owns.
    ///
    /// Pressing a bot's row means "talk to it", so the row asks for a chat and gets one: the live
    /// session when the bot is running, the newest stored session it already worked in, and — for a
    /// bot that has never run — a fresh session named after it. The old path opened a spawn prompt
    /// instead, which turned "open my chat" into "answer a question first".
    pub fn bot_chat(&self, id: &BotId) -> Result<SessionId> {
        let Some(bot) = self.inner.bots.get(id) else {
            return Err(RuntimeError::AgentNotFound(id.to_string()));
        };
        let name = bot.profile.name.clone();
        let live = {
            let guard = bot.session.lock().unwrap_or_else(|e| {
                eprintln!("vikram: bot session lock mutex poisoned; recovering");
                e.into_inner()
            });
            guard.clone()
        };
        if let Some(session) = live {
            return self.open_session(&session);
        }
        if let Some(session) = self
            .inner
            .store
            .session_for_bot(id)
            .map_err(|e| RuntimeError::Store(e.to_string()))?
        {
            let opened = self.open_session(&session)?;
            *bot.session.lock().unwrap_or_else(|e| {
                eprintln!("vikram: bot session lock mutex poisoned; recovering");
                e.into_inner()
            }) = Some(opened.clone());
            return Ok(opened);
        }
        let session = self.create_session(Some(name))?;
        self.inner
            .store
            .set_session_bot(&session, Some(id), now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        if let Some(live) = self.inner.session(&session) {
            live.set_bot(Some(id.clone()), now_ms());
        }
        *bot.session.lock().unwrap_or_else(|e| {
            eprintln!("vikram: bot session lock mutex poisoned; recovering");
            e.into_inner()
        }) = Some(session.clone());
        Ok(session)
    }

    /// Start a fresh conversation with a bot, leaving the older ones where they are.
    ///
    /// Opening a bot gives back the conversation it already has, because continuity is the point of
    /// a bot. But a conversation can go stale or start badly, and the operator then needs a clean
    /// page without deleting history first. This makes one and points the bot at it.
    pub fn bot_new_chat(&self, id: &BotId) -> Result<SessionId> {
        let Some(bot) = self.inner.bots.get(id) else {
            return Err(RuntimeError::AgentNotFound(id.to_string()));
        };
        let name = bot.profile.name.clone();
        let session = self.create_session(Some(name))?;
        self.inner
            .store
            .set_session_bot(&session, Some(id), now_ms())
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        if let Some(live) = self.inner.session(&session) {
            live.set_bot(Some(id.clone()), now_ms());
        }
        *bot.session.lock().unwrap_or_else(|e| {
            eprintln!("vikram: bot session lock mutex poisoned; recovering");
            e.into_inner()
        }) = Some(session.clone());
        Ok(session)
    }

    /// Set the tags a bot wears, comma separated, or clear them with an empty string.
    ///
    /// Tags are the operator's words for what the bot is, so nothing is invented here: `assistant`
    /// used to be written into every new profile whether or not anyone asked for it. The list is
    /// normalised on the way in — split, trimmed, duplicates dropped, joined with `", "` — so the
    /// store never holds `coder,,coder ` for the panel to render as three chips.
    pub fn bot_set_role(&self, id: &BotId, role: &str) -> Result<()> {
        let mut tags: Vec<&str> = Vec::new();
        for tag in role.split(',') {
            let tag = tag.trim();
            if tag.is_empty() || tags.iter().any(|seen| seen.eq_ignore_ascii_case(tag)) {
                continue;
            }
            tags.push(tag);
        }
        let role = tags.join(", ");
        let rows = self.inner.store.list_bots()?;
        let Some(mut row) = rows.into_iter().find(|row| row.id == *id) else {
            return Err(RuntimeError::AgentNotFound(id.to_string()));
        };
        row.role = role;
        self.inner.store.save_bot(&row)?;
        self.inner.bots.remove(id);
        let bot = Arc::new(ManagedBot::from_profile(row.into()));
        self.inner.bots.add(bot.clone());
        self.inner.publish_bot(&bot);
        Ok(())
    }

    /// Replace the standing instructions a bot carries — its `soul.md`.
    ///
    /// The text is stored verbatim (trimmed) and goes into the bot's system preamble on every turn
    /// in its own session, so the bot behaves the way the operator asked long after the message that
    /// asked for it has scrolled away. An empty string clears them: nothing is assumed.
    pub fn bot_set_soul(&self, id: &BotId, soul: &str) -> Result<()> {
        let rows = self.inner.store.list_bots()?;
        let Some(mut row) = rows.into_iter().find(|row| row.id == *id) else {
            return Err(RuntimeError::AgentNotFound(id.to_string()));
        };
        row.soul = soul.trim().to_owned();
        self.inner.store.save_bot(&row)?;
        self.inner.bots.remove(id);
        let bot = Arc::new(ManagedBot::from_profile(row.into()));
        self.inner.bots.add(bot.clone());
        self.inner.publish_bot(&bot);
        Ok(())
    }

    /// Delete a bot profile and drop its managed instance.
    pub fn bot_delete(&self, id: &BotId) -> Result<()> {
        self.inner.store.delete_bot(id)?;
        self.inner.bots.remove(id);
        Ok(())
    }

    /// Installed plugins as `(id, name, state)` for pickers. State is `loaded`, `disabled` or
    /// `error` — the same labels the `vikram plugins` CLI prints.
    pub fn plugin_states(&self) -> Vec<(String, String, String)> {
        let registry = self.inner.plugins.lock().unwrap_or_else(|e| {
            eprintln!("vikram: plugins lock mutex poisoned; recovering");
            e.into_inner()
        });
        registry
            .plugins()
            .iter()
            .map(|plugin| {
                let state = if let Some(err) = &plugin.error {
                    format!("error: {err}")
                } else if plugin.loaded {
                    "loaded".to_owned()
                } else {
                    "disabled".to_owned()
                };
                (plugin.id(), plugin.name.clone(), state)
            })
            .collect()
    }

    fn plugin_mutate(
        &self,
        op: impl FnOnce(&mut PluginRegistry) -> std::result::Result<(), String>,
    ) -> Result<()> {
        let mut registry = self.inner.plugins.lock().unwrap_or_else(|e| {
            eprintln!("vikram: plugins lock mutex poisoned; recovering");
            e.into_inner()
        });
        op(&mut registry).map_err(RuntimeError::Store)?;
        let installed = registry.installed();
        let loaded = registry.plugins().iter().filter(|p| p.loaded).count();
        drop(registry);
        self.reload_hooks();
        self.inner
            .emit(RuntimeEvent::PluginsChanged { installed, loaded });
        Ok(())
    }

    /// Rebuild the hook chain from the loaded plugins.
    ///
    /// Called after every install/uninstall/enable/disable, so a disabled plugin's hooks stop
    /// running on the next dispatch rather than at the next restart.
    fn reload_hooks(&self) {
        let plugins = self.inner.plugins.lock().unwrap_or_else(|e| {
            eprintln!("vikram: plugins lock mutex poisoned; recovering");
            e.into_inner()
        });
        let fresh = crate::hooks::HookRegistry::from_plugins(&plugins);
        let active = fresh.hooks().len();
        let rejected = fresh.rejected().to_vec();
        drop(plugins);
        *self.inner.hooks.write().unwrap_or_else(|e| {
            eprintln!("vikram: hooks lock mutex poisoned; recovering");
            e.into_inner()
        }) = fresh;
        for rejection in rejected {
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "plugin `{}` hook refused: {}",
                    rejection.plugin, rejection.reason
                ),
            });
        }
        // Plugin stage handlers are rebuilt on the same trigger, so a disabled plugin's stage
        // stops dispatching here rather than at the next restart.
        for rejection in self.inner.reload_plugin_stages() {
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "plugin `{}` stage refused: {}",
                    rejection.plugin, rejection.reason
                ),
            });
        }
        if active == 0 {
            self.inner.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: "no plugin hooks are active".to_owned(),
            });
        }
    }

    /// The active hook contributions, in execution order.
    pub fn plugin_hooks(&self) -> Vec<crate::hooks::HookInfo> {
        self.inner
            .hooks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entries()
            .to_vec()
    }

    /// Hooks a manifest asked for but did not have the permissions (or the spelling) to register.
    pub fn plugin_hook_rejections(&self) -> Vec<crate::hooks::HookRejection> {
        self.inner
            .hooks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rejected()
            .to_vec()
    }

    pub fn plugin_install(&self, path: &std::path::Path) -> Result<String> {
        let registry = self.inner.plugins.lock().unwrap_or_else(|e| {
            eprintln!("vikram: plugins lock mutex poisoned; recovering");
            e.into_inner()
        });
        let id = registry.install(path).map_err(RuntimeError::Store)?;
        let installed = registry.installed();
        let loaded = registry.plugins().iter().filter(|p| p.loaded).count();
        drop(registry);
        self.reload_hooks();
        self.inner
            .emit(RuntimeEvent::PluginsChanged { installed, loaded });
        Ok(id)
    }

    pub fn plugin_uninstall(&self, id: &str) -> Result<()> {
        self.plugin_mutate(|registry| registry.uninstall(id))
    }

    pub fn plugin_set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.plugin_mutate(|registry| {
            if enabled {
                registry.enable(id)
            } else {
                registry.disable(id)
            }
        })
    }

    pub fn tasks(&self) -> Vec<BackgroundTask> {
        self.inner.tasks.list()
    }

    pub fn complete_task(&self, id: &str, state: TaskState) {
        if let Some(task) = self.inner.tasks.finish(id, state) {
            self.inner.task_snapshot(&task);
        }
    }

    pub fn hive_roster_create(&self, name: impl Into<String>) -> crate::error::Result<()> {
        self.inner
            .rosters
            .create(name.into())
            .map_err(RuntimeError::InvalidState)?;
        self.inner
            .rosters
            .save()
            .map_err(RuntimeError::InvalidState)?;
        Ok(())
    }

    pub fn hive_roster_list(&self) -> Vec<HiveRoster> {
        self.inner.rosters.list()
    }

    pub fn hive_roster_get(&self, name: impl Into<String>) -> Option<HiveRoster> {
        self.inner.rosters.get(name.into())
    }

    pub fn hive_roster_add_member(
        &self,
        roster: impl Into<String>,
        bot: BotId,
    ) -> crate::error::Result<()> {
        self.inner
            .rosters
            .add_member(roster.into(), bot)
            .map_err(RuntimeError::InvalidState)?;
        self.inner
            .rosters
            .save()
            .map_err(RuntimeError::InvalidState)?;
        Ok(())
    }

    pub fn hive_roster_remove_member(
        &self,
        roster: impl Into<String>,
        bot: BotId,
    ) -> crate::error::Result<()> {
        self.inner
            .rosters
            .remove_member(roster.into(), bot)
            .map_err(RuntimeError::InvalidState)?;
        self.inner
            .rosters
            .save()
            .map_err(RuntimeError::InvalidState)?;
        Ok(())
    }

    pub fn hive_roster_delete(&self, name: impl Into<String>) -> crate::error::Result<()> {
        self.inner
            .rosters
            .delete(name.into())
            .map_err(RuntimeError::InvalidState)?;
        self.inner
            .rosters
            .save()
            .map_err(RuntimeError::InvalidState)?;
        Ok(())
    }

    pub fn hive_roster_delegate(
        &self,
        roster: impl Into<String>,
        task: impl Into<String>,
        assigned_to: Option<BotId>,
    ) -> crate::error::Result<()> {
        self.inner
            .rosters
            .delegate_task(roster.into(), task.into(), assigned_to)
            .map_err(RuntimeError::InvalidState)?;
        self.inner
            .rosters
            .save()
            .map_err(RuntimeError::InvalidState)?;
        Ok(())
    }

    // ---- hive group chat -------------------------------------------------

    pub fn hive_create(
        &self,
        owner: vikram_contracts::UserId,
        profile: Option<vikram_contracts::ProfileId>,
        name: impl Into<String>,
        objective: impl Into<String>,
        policy: impl Into<String>,
    ) -> Result<vikram_contracts::HiveId> {
        let now = now_ms();
        let row = self
            .inner
            .hive
            .create(
                owner,
                profile,
                &name.into(),
                &objective.into(),
                &policy.into(),
                now,
            )
            .map_err(RuntimeError::InvalidState)?;
        Ok(row.id)
    }

    pub fn hive_list(&self) -> Result<Vec<vikram_store::HiveRow>> {
        self.inner
            .hive
            .manager
            .list()
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_list_by_user(
        &self,
        user: &vikram_contracts::UserId,
    ) -> Result<Vec<vikram_store::HiveRow>> {
        self.inner
            .hive
            .list_by_user(user)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_get(&self, id: &vikram_contracts::HiveId) -> Result<Option<vikram_store::HiveRow>> {
        self.inner
            .hive
            .manager
            .get(id)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_delete(&self, id: &vikram_contracts::HiveId) -> Result<()> {
        self.inner
            .hive
            .delete(id)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_add_participant(
        &self,
        hive: &vikram_contracts::HiveId,
        entity: &vikram_contracts::EntityId,
        kind: vikram_store::EntityKind,
        role: impl Into<String>,
    ) -> Result<()> {
        self.inner
            .hive
            .add_participant(hive, entity, kind, &role.into(), now_ms())
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_remove_participant(
        &self,
        hive: &vikram_contracts::HiveId,
        entity: &vikram_contracts::EntityId,
    ) -> Result<()> {
        self.inner
            .hive
            .remove_participant(hive, entity)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_participants(
        &self,
        hive: &vikram_contracts::HiveId,
    ) -> Result<Vec<vikram_store::HiveParticipantRow>> {
        self.inner
            .hive
            .participants(hive)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_append_message(
        &self,
        hive: &vikram_contracts::HiveId,
        sender: &str,
        sender_kind: &str,
        content: &str,
        task_ref: Option<&str>,
    ) -> Result<vikram_store::HiveMessageRow> {
        self.inner
            .hive
            .append_message(hive, sender, sender_kind, content, task_ref, now_ms())
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_messages(
        &self,
        hive: &vikram_contracts::HiveId,
    ) -> Result<Vec<vikram_store::HiveMessageRow>> {
        self.inner
            .hive
            .messages(hive)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn hive_set_session(
        &self,
        hive: &vikram_contracts::HiveId,
        session: Option<&vikram_contracts::SessionId>,
    ) -> Result<()> {
        self.inner
            .hive
            .set_session(hive, session, now_ms())
            .map_err(RuntimeError::InvalidState)
    }

    // ---- unified ticket system ------------------------------------------

    pub fn tickets(&self) -> &TicketManager {
        &self.inner.tickets.manager
    }

    pub async fn hive_run(
        &self,
        hive: &vikram_contracts::HiveId,
        initial: &str,
        parallel: bool,
    ) -> Result<Vec<vikram_store::HiveMessageRow>> {
        self.inner
            .hive
            .manager
            .ensure_runnable(hive)
            .map_err(RuntimeError::InvalidState)?;
        // One run per hive at a time: concurrent calls would otherwise interleave their
        // transcript appends into a single shared log.
        let _run_claim = self
            .inner
            .hive
            .manager
            .claim_run(hive)
            .map_err(RuntimeError::InvalidState)?;

        let now = now_ms();
        self.inner
            .hive
            .append_message(hive, "vikram", "main_agent", initial, None, now)
            .map_err(RuntimeError::InvalidState)?;

        let participants = self
            .inner
            .hive
            .participants(hive)
            .map_err(RuntimeError::InvalidState)?;
        let mut entities: Vec<vikram_store::EntityRow> = Vec::new();
        for p in &participants {
            if let Ok(Some(e)) = self.inner.store.get_entity(&p.entity) {
                entities.push(e);
            }
        }

        let provider = self
            .inner
            .provider
            .read()
            .expect("provider lock")
            .clone()
            .ok_or_else(|| RuntimeError::InvalidState("no provider configured".into()))?;
        let model = self.inner.model();

        // Shared transcript snapshot taken before this run (used by the parallel mode so every
        // participant sees the same starting context).
        let base_msgs = self
            .inner
            .hive
            .messages(hive)
            .map_err(RuntimeError::InvalidState)?;

        // Lessons earlier runs of *this* hive recorded ride along in each
        // participant's system context. `task_id` carries the hive id, so the
        // filter is the scope: nothing recorded for another hive can leak in.
        // A store/lock failure just means no lessons this run.
        let past_lessons: Vec<(String, String)> = {
            let engine = self
                .inner
                .learning
                .evolution
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            engine
                .hive
                .list()
                .map(|lessons| {
                    lessons
                        .into_iter()
                        .filter(|l| l.task_id == hive.as_str())
                        .take(HIVE_LESSON_CONTEXT)
                        .map(|l| (l.outcome, l.lesson))
                        .collect()
                })
                .unwrap_or_default()
        };

        // The shelf every participant of this hive may recall. Participants hold no
        // session id, so the session-keyed scope binding cannot reach them; the run
        // names `hive:<id>` explicitly instead. `None` only for a hive id that
        // sanitizes to nothing, which cannot happen for a generated id.
        let hive_memory_scope = crate::memory::hive_scope(hive.as_str());

        // Shared hive context files — `HIVE.md` (base/workspace charter) and
        // `TEAM.md` (this hive's roster notes, under the hive's entity-style
        // dir) — ride in every participant's system text alongside its own
        // entity files. Rendered once: the charter is identical for all. Only
        // the hive sections are kept; the entity bundle already carries the
        // project AGENTS.md ladder.
        let hive_context_text = {
            let hive_dir = self.inner.store.get_hive(hive).ok().flatten().map(|row| {
                self.inner
                    .context
                    .entity_dir("hives", hive.as_str(), Some(&row.owner_user))
            });
            let bundle = self.inner.context.load_hive(hive_dir.as_deref());
            let filtered = crate::context::ContextBundle {
                sections: bundle
                    .sections
                    .into_iter()
                    .filter(|s| {
                        matches!(
                            s.file,
                            crate::context::ContextFile::Hive
                                | crate::context::ContextFile::HiveRoster
                        )
                    })
                    .collect(),
                ..Default::default()
            };
            filtered.render()
        };

        // Helper: collect one participant's response given a transcript snapshot.
        async fn collect_one(
            inner: &Arc<RuntimeInner>,
            provider: &Arc<dyn Provider>,
            model: &str,
            ent: &vikram_store::EntityRow,
            msgs: &[vikram_store::HiveMessageRow],
            lessons: &[(String, String)],
            hive_memory_scope: Option<&str>,
            hive_context: &str,
        ) -> String {
            let ctx = inner.context.load_agent_or_bot(ent);
            let mut system_text = ctx.render();
            if !hive_context.trim().is_empty() {
                system_text.push_str("\n\n");
                system_text.push_str(hive_context.trim());
            }
            if !lessons.is_empty() {
                system_text.push_str("\n\nLessons from earlier runs of this hive:\n");
                for (outcome, lesson) in lessons {
                    system_text.push_str(&format!("- {lesson} (outcome: {outcome})\n"));
                }
            }
            // A hive turn is shared context, and authorising a share is not the same as emptying
            // the log into the prompt: the participant answers from the most recent exchange that
            // fits its budget, and nothing it was not party to.
            let budget_tokens = inner
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context
                .hive_budget_tokens;
            let estimator = crate::context_engine::TokenEstimator::default();
            // Recall the team's shared shelf: `global` plus this hive's `hive:<id>`
            // scope, matched against the operator's prompt. Recall-only — a run
            // writes nothing here, so a participant's private notes can surface to
            // the team without the team writing into anyone's shelf. The block is
            // capped by the same memory budget a session's retrieval uses, and it
            // lands inside `system_text` before `spent` is measured, so it prices
            // against the hive budget like everything else the participant reads.
            if let Some(hscope) = hive_memory_scope {
                let query = msgs
                    .iter()
                    .rev()
                    .find(|m| m.sender == "vikram")
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                let terms = RuntimeInner::retrieval_terms(&query);
                if !terms.is_empty() {
                    let scopes = vec!["global".to_owned(), hscope.to_owned()];
                    if let Ok(scored) = inner.memory.hybrid_recall(
                        &terms,
                        &scopes,
                        6,
                        &crate::HybridOptions::default(),
                    ) {
                        let mem_budget = inner
                            .config
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .context
                            .memory_budget_tokens;
                        let mut body = String::new();
                        let mut mem_spent = 0u64;
                        for s in scored {
                            let line = format!("- [{}] {}: {}\n", s.scope, s.key, s.value);
                            let cost = estimator.estimate_text(&line);
                            if mem_spent + cost > mem_budget {
                                break;
                            }
                            mem_spent += cost;
                            body.push_str(&line);
                        }
                        if !body.is_empty() {
                            system_text.push_str(
                                "Shared hive memory (durable notes the team may recall; may be stale, verify before relying on it):\n",
                            );
                            system_text.push_str(&body);
                        }
                    }
                }
            }
            let mut spent = estimator.estimate_text(&system_text);
            let mut kept: Vec<&vikram_store::HiveMessageRow> = Vec::new();
            for m in msgs.iter().rev() {
                let cost = estimator.estimate_text(&m.content) + 4;
                if !kept.is_empty() && spent + cost > budget_tokens {
                    break;
                }
                spent += cost;
                kept.push(m);
            }
            kept.reverse();
            let mut request_messages: Vec<vikram_contracts::Message> = Vec::new();
            if !system_text.trim().is_empty() {
                request_messages.push(vikram_contracts::Message::system(system_text));
            }
            for m in kept {
                let own = m.sender == ent.name || m.sender == ent.slug;
                let role = if own {
                    vikram_contracts::Role::Assistant
                } else {
                    vikram_contracts::Role::User
                };
                // Only the operator's prompt — relayed as `vikram` — is user-trusted.
                // Peer participants speak through their own models, so their words
                // carry model trust and can never read as user instruction.
                let trust = if own || m.sender == "vikram" {
                    vikram_contracts::Trust::User
                } else {
                    vikram_contracts::Trust::Model
                };
                request_messages.push(vikram_contracts::Message::text(
                    role,
                    m.content.clone(),
                    trust,
                ));
            }
            let request = crate::provider::CompletionRequest {
                model: model.to_owned(),
                prefix_len: 0,
                messages: request_messages,
                tools: Vec::new(),
                max_output_tokens: inner
                    .config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .max_output_tokens,
                cache_key: None,
                effort: None,
            };
            let mut stream = provider.stream(request);
            let mut collected = String::new();
            use futures_util::StreamExt;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(crate::provider::ProviderEvent::TextDelta(t)) => collected.push_str(&t),
                    Ok(crate::provider::ProviderEvent::Finished { .. }) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            collected
        }

        let mut responded = 0usize;
        if parallel {
            // Issue all participant requests concurrently, then append responses in order.
            let mut handles = Vec::new();
            for ent in &entities {
                let inner = Arc::clone(&self.inner);
                let provider = Arc::clone(&provider);
                let model = model.clone();
                let ent = ent.clone();
                let msgs = base_msgs.clone();
                let lessons = past_lessons.clone();
                let hscope = hive_memory_scope.clone();
                let hctx = hive_context_text.clone();
                handles.push(tokio::spawn(async move {
                    collect_one(
                        &inner,
                        &provider,
                        &model,
                        &ent,
                        &msgs,
                        &lessons,
                        hscope.as_deref(),
                        &hctx,
                    )
                    .await
                }));
            }
            let mut responses: Vec<String> = Vec::new();
            for h in handles {
                responses.push(h.await.unwrap_or_default());
            }
            for (ent, resp) in entities.iter().zip(responses.iter()) {
                if !resp.trim().is_empty() {
                    responded += 1;
                    let ts = now_ms();
                    self.inner
                        .hive
                        .append_message(hive, &ent.name, ent.kind.as_str(), resp, None, ts)
                        .map_err(RuntimeError::InvalidState)?;
                }
            }
        } else {
            // Sequential: each participant sees prior responses.
            for ent in &entities {
                let msgs = self
                    .inner
                    .hive
                    .messages(hive)
                    .map_err(RuntimeError::InvalidState)?;
                let resp = collect_one(
                    &self.inner,
                    &provider,
                    &model,
                    ent,
                    &msgs,
                    &past_lessons,
                    hive_memory_scope.as_deref(),
                    &hive_context_text,
                )
                .await;
                if !resp.trim().is_empty() {
                    responded += 1;
                    let ts = now_ms();
                    self.inner
                        .hive
                        .append_message(hive, &ent.name, ent.kind.as_str(), &resp, None, ts)
                        .map_err(RuntimeError::InvalidState)?;
                }
            }
        }

        // A finished run is the honest trigger for hive learning: the lesson
        // records what actually happened — who was asked, how many answered —
        // and `task_id` scopes it to this hive so later runs of the same hive
        // see it and no other hive does. A lesson-write failure must not fail
        // a run that already produced its transcript.
        let agents: Vec<String> = entities.iter().map(|e| e.name.clone()).collect();
        let lesson = format!(
            "{} of {} participant(s) produced a response",
            responded,
            entities.len()
        );
        let pattern = format!(
            "hive_run:{}",
            if parallel { "parallel" } else { "sequential" }
        );
        let outcome = if responded > 0 {
            "success"
        } else {
            "no_responses"
        };
        {
            let engine = self
                .inner
                .learning
                .evolution
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _ = engine
                .hive
                .record(hive.as_str(), agents, outcome, &lesson, &pattern);
        }

        self.inner
            .hive
            .messages(hive)
            .map_err(RuntimeError::InvalidState)
    }

    pub fn memory_save<K, V, S>(&self, key: K, value: V, scope: S) -> Result<()>
    where
        K: AsRef<str>,
        V: AsRef<str>,
        S: AsRef<str>,
    {
        let (key, value, scope) = (key.as_ref(), value.as_ref(), scope.as_ref());
        self.inner
            .memory
            .save(key, value, scope)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.inner
            .memory_providers()
            .on_memory_write("save", key, value);
        Ok(())
    }

    pub fn memory_search<Q, S>(&self, query: Q, scope: S) -> Result<Vec<(String, String)>>
    where
        Q: AsRef<str>,
        S: AsRef<str>,
    {
        self.inner.memory.search(query, scope)
    }

    pub fn memory_list<S>(&self, scope: S) -> Result<Vec<(String, String)>>
    where
        S: AsRef<str>,
    {
        self.inner.memory.list(scope)
    }

    /// Every remembered key, as `(scope, key, value)`. The panel lists them all because a scope the
    /// operator cannot see is a scope they cannot ask about.
    pub fn memory_list_all(&self) -> Result<Vec<(String, String, String)>> {
        self.inner.memory.list_all()
    }

    pub fn memory_delete<K, S>(&self, key: K, scope: S) -> Result<bool>
    where
        K: AsRef<str>,
        S: AsRef<str>,
    {
        let (key, scope) = (key.as_ref(), scope.as_ref());
        let deleted = self
            .inner
            .memory
            .delete(key, scope)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        if deleted {
            self.inner
                .memory_providers()
                .on_memory_write("delete", key, "");
        }
        Ok(deleted)
    }

    /// The memory backend manager this runtime booted with: which provider
    /// `config.memory_provider` selected, and where an external one registers.
    pub fn memory_providers(&self) -> std::sync::MutexGuard<'_, crate::MemoryProviderManager> {
        self.inner.memory_providers()
    }

    pub fn skill_list(&self) -> Vec<Skill> {
        self.inner
            .skills
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime skills lock mutex poisoned; recovering");
                e.into_inner()
            })
            .list()
    }

    pub fn skill_get(&self, name: &str) -> Option<Skill> {
        self.inner
            .skills
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime skills lock mutex poisoned; recovering");
                e.into_inner()
            })
            .get(name)
    }

    pub fn skill_count(&self) -> usize {
        self.inner
            .skills
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime skills lock mutex poisoned; recovering");
                e.into_inner()
            })
            .count()
    }

    /// Enable a skill by name (removes it from the disabled list). Re-discovers afterwards.
    pub fn skill_enable(&self, name: &str) -> Result<()> {
        let mgr = vikram_skills::Manager::new();
        mgr.enable(name)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.rescan_skills();
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: self.skill_count(),
            loaded: 0,
        });
        Ok(())
    }

    /// Disable a skill by name (adds it to the disabled list). Re-discovers afterwards.
    pub fn skill_disable(&self, name: &str) -> Result<()> {
        let mgr = vikram_skills::Manager::new();
        mgr.disable(name)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.rescan_skills();
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: self.skill_count(),
            loaded: 0,
        });
        Ok(())
    }

    /// Delete a skill (moves it to trash). Re-discovers afterwards.
    pub fn skill_delete(&self, name: &str) -> Result<()> {
        let mgr = vikram_skills::Manager::new();
        mgr.delete(name)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.rescan_skills();
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: self.skill_count(),
            loaded: 0,
        });
        Ok(())
    }

    /// Create a new skill with name + description + body. Re-discovers afterwards.
    pub fn skill_create(&self, name: &str, description: &str, body: &str) -> Result<()> {
        let mgr = vikram_skills::Manager::new();
        mgr.create(name, description, body)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.rescan_skills();
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: self.skill_count(),
            loaded: 0,
        });
        Ok(())
    }

    /// Rename a skill by copying its directory to the new name and removing the old one, so every
    /// file the skill ships survives. Re-discovers afterwards.
    pub fn skill_rename(&self, name: &str, new_name: &str) -> Result<()> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err(RuntimeError::InvalidState("a skill needs a name".into()));
        }
        let dir = {
            let skills = self.inner.skills.lock().unwrap_or_else(|e| {
                eprintln!("vikram: runtime skills lock mutex poisoned; recovering");
                e.into_inner()
            });
            skills
                .get(name)
                .and_then(|skill| skill.path.parent().map(|p| p.to_path_buf()))
                .ok_or_else(|| RuntimeError::InvalidState(format!("no skill `{name}`")))?
        };
        let mgr = vikram_skills::Manager::new();
        mgr.create_from(new_name, &dir)
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        if let Err(e) = mgr.delete(name) {
            // Roll back the copy so a failed rename does not leave a shadowing duplicate.
            let _ = mgr.delete(new_name);
            return Err(RuntimeError::Store(e.to_string()));
        }
        self.rescan_skills();
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: self.skill_count(),
            loaded: 0,
        });
        Ok(())
    }

    /// Import a skill from a directory path. Re-discovers afterwards.
    pub fn skill_import(&self, path: &str) -> Result<()> {
        let mgr = vikram_skills::Manager::new();
        mgr.import(std::path::Path::new(path))
            .map_err(|e| RuntimeError::Store(e.to_string()))?;
        self.rescan_skills();
        self.inner.emit(RuntimeEvent::SkillsChanged {
            discovered: self.skill_count(),
            loaded: 0,
        });
        Ok(())
    }

    fn rescan_skills(&self) {
        let reg = SkillRegistry::for_workspace(&self.inner.workspace_root);
        *self.inner.skills.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime skills lock mutex poisoned; recovering");
            e.into_inner()
        }) = reg;
    }

    pub fn shutdown(&self) {
        self.inner.begin_shutdown();
        self.inner
            .emit(RuntimeEvent::Status(RuntimeStatus::Stopping));
        for session in self.inner.session_list() {
            session.cancel_handle().cancel();
        }
        for agent in self.inner.bots.list() {
            agent.cancel_handle().cancel();
        }
        self.inner.emit(RuntimeEvent::Shutdown);
    }
}

impl Runtime {
    pub fn shutdown(&self) {
        self.handle.shutdown();
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // A backstop, not the shutdown path: a caller that dropped the runtime without calling
        // `shutdown` still stops the self-check, so a short-lived runtime (one daemon job) cannot
        // leave the task holding its stores. Non-blocking on purpose.
        self.handle.inner.begin_shutdown();
    }
}

/// How long a fold may wait on the model before the deterministic fold takes over.
const SUMMARY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Drain a non-tool completion to text, bounded by `timeout`, reporting why it failed.
///
/// Unlike the title collector, a failure here must be distinguishable from an empty answer: the
/// fold needs to know when to fall back, and the operator needs to know it happened.
async fn collect_completion(
    provider: &Arc<dyn Provider>,
    request: crate::provider::CompletionRequest,
    timeout: std::time::Duration,
) -> std::result::Result<String, String> {
    use futures_util::StreamExt;

    let drain = async {
        let mut stream = provider.stream(request);
        let mut collected = String::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(crate::provider::ProviderEvent::TextDelta(t)) => collected.push_str(&t),
                Ok(crate::provider::ProviderEvent::Finished { .. }) => break,
                Ok(_) => {}
                Err(err) => return Err(err.to_string()),
            }
        }
        Ok(collected)
    };
    match tokio::time::timeout(timeout, drain).await {
        Ok(result) => result,
        Err(_) => Err(format!("no answer within {}s", timeout.as_secs())),
    }
}

/// A wait in words, rounded to the unit that matters at that distance: a job three hours away is not
/// more informative for being expressed in minutes.
fn relative_time(at: u64, now: u64) -> String {
    if at <= now {
        return "is due now".to_owned();
    }
    let minutes = (at - now).div_ceil(60_000);
    match minutes {
        0..=1 => "in a minute".to_owned(),
        2..=59 => format!("in {minutes} minutes"),
        _ => {
            let hours = minutes / 60;
            if hours < 24 {
                format!("in {hours} hour{}", if hours == 1 { "" } else { "s" })
            } else {
                let days = hours / 24;
                format!("in {days} day{}", if days == 1 { "" } else { "s" })
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::await_holding_lock,
    reason = "isolated_home guards process-global env vars; releasing it at an await would let a concurrent test repoint VIKRAM_HOME mid-run"
)]
mod tests {
    use super::*;
    use crate::config::Config;
    use vikram_contracts::{Block, Role, SideEffect, Trust};

    /// `VIKRAM_HOME` and the security switches are process-global, so a test that points the home at
    /// a temporary directory holds the shared guard for its whole body.
    fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
        guard
    }

    fn config_for(dir: &std::path::Path) -> Config {
        Config {
            model: "test-model".into(),
            workspace_root: Some(dir.to_path_buf()),
            ..Config::default()
        }
    }

    /// The opt-in posture where every typed command goes to the human. The approval tests are
    /// about the prompt and about what a saved answer does to the next one, so they have to ask
    /// for it; the default posture runs ordinary commands and is covered separately.
    fn config_that_asks_for_every_command(dir: &std::path::Path) -> Config {
        Config {
            security: crate::config::SecurityConfig {
                ask_for_every_command: true,
                ..Default::default()
            },
            ..config_for(dir)
        }
    }

    #[tokio::test]
    async fn a_selected_project_moves_the_tool_root_and_the_policy_floor() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let boot = dir.path().join("boot");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&boot).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let runtime = Runtime::start(config_for(&boot)).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("project".into())).unwrap();
        let inner = &handle.inner;

        // A fresh session works where it was opened.
        let boot_root = std::fs::canonicalize(&boot).unwrap();
        assert_eq!(inner.session_root(&session), boot_root);
        assert_eq!(inner.tool_context_for(&session).workspace_root, boot_root);

        // Binding a project moves the session, its tool context and its policy floor together.
        inner.workspace.select_project(&session, &project).unwrap();
        inner.sync_session_root(&session);
        let project_root = std::fs::canonicalize(&project).unwrap();
        assert_eq!(inner.session_root(&session), project_root);
        assert_eq!(
            inner.tool_context_for(&session).workspace_root,
            project_root
        );
        assert_eq!(inner.session(&session).unwrap().cwd(), project_root);

        let request = PermissionRequest::new(
            ActionKind::Write,
            "fs.write",
            project_root.join("notes.md").to_string_lossy(),
            SideEffect::LocalMutation,
            Trust::Model,
        );
        // Judged against the boot directory the write is an escape; judged against the project
        // the session was moved to, it is the ordinary workspace write it looks like.
        assert!(matches!(
            inner.judge(&request),
            Decision::Deny { reason } if reason.contains("outside")
        ));
        assert!(
            inner
                .judge_scoped_at_root(&request, &CapabilityScope::unrestricted(), 0, &project_root,)
                .is_allowed(),
            "the selected project's own tree must be writable"
        );
    }

    #[tokio::test]
    async fn startup_creates_a_session_and_reports_real_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = config_for(dir.path());
        let runtime = Runtime::start(config).await.unwrap();
        let snapshot = runtime.handle().snapshot();
        assert_eq!(snapshot.sessions.len(), 1);
        assert_eq!(snapshot.bots.len(), 0);
        assert_eq!(snapshot.metrics.bots_active, 0);
        assert_eq!(snapshot.metrics.background_tasks, 0);
        assert!(snapshot.metrics.model.is_some());
    }

    #[tokio::test]
    async fn queueing_on_an_idle_session_starts_the_turn_instead_of_stranding_it() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.snapshot().sessions[0].id.clone();

        handle
            .queue(&id, "hello".into())
            .expect("the text is accepted");

        assert_eq!(
            handle.snapshot().sessions[0].queued,
            0,
            "a queue nothing drains must never be where an idle session's message ends up"
        );
    }

    #[tokio::test]
    async fn an_endpoint_switch_is_saved_and_keeps_the_model_that_was_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        handle
            .set_provider(
                "https://openrouter.ai/api/v1".into(),
                "VIKRAM_TEST_OPENROUTER_KEY".into(),
                "openai".into(),
            )
            .expect("a new endpoint is a config edit, not a refusal");

        let saved = Config::load().unwrap();
        assert_eq!(saved.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(saved.api_key_env, "VIKRAM_TEST_OPENROUTER_KEY");
        assert_eq!(
            handle.config().model,
            "test-model",
            "changing where the requests go must not change which model they name"
        );
        assert!(
            handle.config().api_key().is_none(),
            "the switch is kept even when the new variable holds no key yet"
        );
    }

    #[tokio::test]
    async fn an_empty_endpoint_is_refused_rather_than_written() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let before = handle.config().base_url;

        assert!(
            handle
                .set_provider("   ".into(), "SOME_KEY".into(), "openai".into())
                .is_err()
        );
        assert_eq!(handle.config().base_url, before);
    }

    #[tokio::test]
    async fn a_session_start_names_the_next_scheduled_job() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let mut events = handle.events();

        let next = now_ms() + 3 * 60 * 60 * 1000;
        let conn = rusqlite::Connection::open(crate::config::database_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS daemon_jobs (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, schedule TEXT NOT NULL,
                 enabled INTEGER NOT NULL, next_run_ms INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO daemon_jobs (id, name, schedule, enabled, next_run_ms)
                 VALUES ('job-1', 'nightly-learning', 'every 24h', 1, ?1)",
            [next as i64],
        )
        .unwrap();
        drop(conn);

        handle.create_session(Some("Lookahead".into())).unwrap();
        let mut said = String::new();
        while let Ok(event) = events.try_recv() {
            if let RuntimeEvent::Notice { text, .. } = event {
                said.push_str(&text);
            }
        }
        assert!(
            said.contains("nightly-learning"),
            "the job is named: {said}"
        );
        assert!(
            said.contains("hour"),
            "and its distance is in words: {said}"
        );
    }

    #[tokio::test]
    async fn a_session_start_names_the_likely_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        fn completed_turn(
            category: &str,
            tools: &[&str],
            timestamp_ms: u64,
        ) -> vikram_evolution::Experience {
            vikram_evolution::Experience {
                id: String::new(),
                timestamp_ms,
                agent_id: "main".to_owned(),
                project_id: Some("project-1".to_owned()),
                task_category: category.to_owned(),
                user_request: format!("{category} turn"),
                outcome: vikram_evolution::ExperienceOutcome::Success,
                tools_used: tools.iter().map(|tool| (*tool).to_owned()).collect(),
                errors: Vec::new(),
                corrections: Vec::new(),
                feedback: None,
                reusable: true,
                sensitivity: vikram_evolution::Sensitivity::Private,
                metadata: serde_json::json!({}),
            }
        }

        {
            let engine = handle.evolution();
            let base = now_ms();
            for index in 0..3u64 {
                engine
                    .experience
                    .record(completed_turn("edit", &["edit"], base + index * 10))
                    .expect("experience records");
                engine
                    .experience
                    .record(completed_turn("test", &["verify"], base + index * 10 + 1))
                    .expect("experience records");
            }
            engine
                .experience
                .record(completed_turn("edit", &["edit"], base + 100))
                .expect("experience records");
        }

        let mut events = handle.events();
        handle.create_session(Some("Lookahead".into())).unwrap();
        let mut said = String::new();
        while let Ok(event) = events.try_recv() {
            if let RuntimeEvent::Notice { text, .. } = event {
                said.push_str(&text);
            }
        }
        assert!(said.contains("likely next step"), "{said}");
        assert!(said.contains("`verify`"), "the tool is named: {said}");
        assert!(
            said.contains("3 of the last 3"),
            "the occasions behind it are counted: {said}"
        );
    }

    #[tokio::test]
    async fn a_new_session_does_not_quote_unfinished_work_from_last_time() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        handle
            .evolution()
            .experience
            .record(vikram_evolution::Experience {
                id: "exp-unfinished".to_owned(),
                timestamp_ms: now_ms(),
                agent_id: "main".to_owned(),
                project_id: Some("project-1".to_owned()),
                task_category: "shell".to_owned(),
                user_request: "In ONE assistant message, make exactly two independent calls"
                    .to_owned(),
                outcome: vikram_evolution::ExperienceOutcome::Failure,
                tools_used: vec!["shell.run".to_owned()],
                errors: vec!["the command failed".to_owned()],
                corrections: Vec::new(),
                feedback: None,
                reusable: false,
                sensitivity: vikram_evolution::Sensitivity::Private,
                metadata: serde_json::json!({}),
            })
            .expect("experience records");

        let mut events = handle.events();
        handle.create_session(Some("Fresh".into())).unwrap();
        let mut said = String::new();
        while let Ok(event) = events.try_recv() {
            if let RuntimeEvent::Notice { text, .. } = event {
                said.push_str(&text);
            }
        }
        assert!(
            !said.contains("last time:"),
            "a fresh session must not open on a quoted old request: {said}"
        );
        assert!(
            !said.contains("In ONE assistant message"),
            "no old request text belongs in a new session's notices: {said}"
        );
    }

    #[tokio::test]
    async fn a_session_can_be_created_renamed_and_closed() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.create_session(Some("Research".into())).unwrap();
        handle.rename_session(&id, "Research 2".into()).unwrap();
        assert!(
            handle
                .snapshot()
                .sessions
                .iter()
                .any(|s| s.title == "Research 2")
        );
        handle.close_session(&id).unwrap();
        assert!(!handle.snapshot().sessions.iter().any(|s| s.id == id));
    }

    /// A memory provider that only counts the lifecycle events the runtime fans out, so a test can
    /// prove the seam is live without depending on what any real backend does with them.
    struct RecordingMemoryProvider {
        session_ends: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        memory_writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::MemoryProvider for RecordingMemoryProvider {
        fn name(&self) -> &str {
            "recorder"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn initialize(&self, _session_id: &str) {}
        fn on_session_end(&self, _messages: Vec<serde_json::Value>) {
            self.session_ends
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn on_memory_write(&self, _action: &str, _target: &str, _content: &str) {
            self.memory_writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn boot_builds_the_memory_provider_the_config_names() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        assert!(
            handle.memory_providers().get_provider("builtin").is_some(),
            "the default config must boot the builtin memory provider"
        );
    }

    #[tokio::test]
    async fn an_unknown_memory_provider_fails_boot_instead_of_falling_back() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = Config {
            memory_provider: "bogus".into(),
            ..config_for(dir.path())
        };
        let err = Runtime::start(config)
            .await
            .err()
            .expect("an unknown memory provider must fail boot");
        assert!(
            err.to_string().contains("unknown memory provider"),
            "unexpected boot error: {err}"
        );
    }

    #[tokio::test]
    async fn session_close_and_memory_writes_reach_registered_providers() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session_ends = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let memory_writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        handle
            .memory_providers()
            .add_external(Box::new(RecordingMemoryProvider {
                session_ends: std::sync::Arc::clone(&session_ends),
                memory_writes: std::sync::Arc::clone(&memory_writes),
            }))
            .expect("no external memory provider is registered yet");

        let id = handle.snapshot().sessions[0].id.clone();
        handle.close_session(&id).unwrap();
        assert_eq!(
            session_ends.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "closing a session must notify memory providers once"
        );

        handle.memory_save("k", "v", "global").unwrap();
        handle.memory_delete("k", "global").unwrap();
        assert_eq!(
            memory_writes.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a save and a successful delete are the two memory writes"
        );
    }

    /// An external memory provider that proves the whole extension point end to end: it is
    /// warmed at turn start, answers the recall stage under its own label, and serves the one
    /// tool it declares.
    struct ExtMemoryProvider {
        queued: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        prefetched: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tool_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::MemoryProvider for ExtMemoryProvider {
        fn name(&self) -> &str {
            "extmem"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn initialize(&self, _session_id: &str) {}
        fn prefetch(&self, _query: &str, _session_id: &str) -> String {
            self.prefetched
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            "extmem recall: the deployment runbook lives in the external store".to_owned()
        }
        fn queue_prefetch(&self, _query: &str, _session_id: &str) {
            self.queued
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn get_tool_schemas(&self) -> Vec<serde_json::Value> {
            vec![serde_json::json!({
                "name": "extmem_search",
                "description": "Search the external memory store.",
                "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
            })]
        }
        fn handle_tool_call(&self, tool_name: &str, _args: &serde_json::Value) -> String {
            self.tool_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            serde_json::json!({"ok": true, "tool": tool_name}).to_string()
        }
    }

    fn ext_memory_provider() -> (
        ExtMemoryProvider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let queued = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prefetched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            ExtMemoryProvider {
                queued: std::sync::Arc::clone(&queued),
                prefetched: std::sync::Arc::clone(&prefetched),
                tool_calls: std::sync::Arc::clone(&tool_calls),
            },
            queued,
            prefetched,
            tool_calls,
        )
    }

    #[tokio::test]
    async fn turn_start_warms_external_memory_providers() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let (provider, queued, ..) = ext_memory_provider();
        handle
            .memory_providers()
            .add_external(Box::new(provider))
            .expect("no external memory provider is registered yet");

        let id = handle.snapshot().sessions[0].id.clone();
        handle.submit(&id, "how do I deploy".into()).unwrap();
        settle(&handle, &id, 1).await;

        assert!(
            queued.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the turn must queue a prefetch for the external provider"
        );
    }

    #[tokio::test]
    async fn external_provider_prefetch_merges_into_recall_under_its_own_label() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (provider, ..) = ext_memory_provider();
        handle
            .memory_providers()
            .add_external(Box::new(provider))
            .expect("no external memory provider is registered yet");
        let (_id, session) = seeded_session(&handle, "how do I deploy the service");

        let (block, injected) = handle
            .inner
            .retrieved_memory_detailed(&session)
            .expect("the external provider's recall produces a memory block");
        assert!(block.contains("External memory provider recall"), "{block}");
        assert!(block.contains("deployment runbook"), "{block}");
        assert!(
            injected.iter().any(|label| label == "provider:external"),
            "{injected:?}"
        );
    }

    #[tokio::test]
    async fn a_provider_tool_call_routes_back_through_the_manager() {
        use crate::tools::Tool as _;

        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (provider, .., tool_calls) = ext_memory_provider();
        handle
            .memory_providers()
            .add_external(Box::new(provider))
            .expect("no external memory provider is registered yet");

        // `add_external` after boot registers the provider but not its tools (the schemas are
        // only collected at boot), so the dispatcher is registered here the way boot does it.
        let schema = handle
            .memory_providers()
            .tool_schemas()
            .into_iter()
            .next()
            .expect("the provider declared a tool");
        let provider_name = handle
            .memory_providers()
            .provider_for_tool("extmem_search")
            .expect("the manager knows which provider owns the tool");
        let tool = crate::tools::MemoryProviderTool::from_schema(&schema, &provider_name)
            .expect("a usable schema");
        assert_eq!(tool.spec().name, "extmem_search");
        handle.inner.tools.register(Box::new(tool));

        let ctx = ToolContext {
            runtime: Some(Arc::clone(&handle.inner)),
            ..Default::default()
        };
        let registered = handle
            .inner
            .tools
            .get("extmem_search")
            .expect("the dispatcher is registered");
        let out = registered
            .run(&serde_json::json!({"q": "deploy"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("extmem_search"), "{}", out.content);
        assert_eq!(tool_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn history_keeps_the_messages_a_fold_removed_from_the_model_window() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.create_session(Some("History".into())).unwrap();
        let journal = handle.inner.store.journal();
        journal
            .append(
                &vikram_contracts::NewRecord::new(
                    id.clone(),
                    RecordKind::Message,
                    serde_json::json!({"message": Message::user("first question")}),
                )
                .at(1_000),
            )
            .unwrap();
        journal
            .append(
                &vikram_contracts::NewRecord::new(
                    id.clone(),
                    RecordKind::Message,
                    serde_json::json!({"message": Message::text(
                        vikram_contracts::Role::Assistant,
                        "first answer",
                        vikram_contracts::Trust::Model
                    )}),
                )
                .at(1_001),
            )
            .unwrap();
        journal
            .append(
                &vikram_contracts::NewRecord::new(
                    id.clone(),
                    RecordKind::Compaction,
                    serde_json::json!({
                        "summary": Message::system(
                            "[VIKRAM context summary] 2 earlier messages folded; the 0 most \
                             recent are verbatim below. Originals are durable in the journal \
                             through seq 2 and can be re-read."
                        ),
                        "through_seq": 2,
                        "folded_messages": 2,
                    }),
                )
                .at(1_002),
            )
            .unwrap();

        let history = handle.history(&id).unwrap();
        let text = history
            .iter()
            .map(Message::text_body)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("first question"), "{text}");
        assert!(text.contains("first answer"), "{text}");
        assert!(
            !text.contains("context summary"),
            "history is the conversation, not the model's checkpoint: {text}"
        );
    }

    #[tokio::test]
    async fn a_closed_tab_keeps_its_transcript_and_reopens_from_the_catalogue() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let id = handle.create_session(Some("Closed work".into())).unwrap();

        handle.close_session(&id).unwrap();

        // The tab is gone, the conversation is not.
        assert!(!handle.snapshot().sessions.iter().any(|s| s.id == id));
        let closed = handle
            .session_catalogue()
            .into_iter()
            .find(|entry| entry.id == id)
            .expect("a closed session stays in the catalogue");
        assert!(!closed.open, "a closed session must not claim to be open");

        handle.open_session(&id).unwrap();
        let reopened = handle
            .session_catalogue()
            .into_iter()
            .find(|entry| entry.id == id)
            .expect("the reopened session is catalogued");
        assert!(reopened.open, "the reopened session must be open");
        assert!(handle.snapshot().sessions.iter().any(|s| s.id == id));

        handle.delete_session(&id).unwrap();
        assert!(
            !handle
                .session_catalogue()
                .iter()
                .any(|entry| entry.id == id),
            "delete is the one path that removes the record"
        );
    }

    #[tokio::test]
    async fn submitting_without_a_provider_fails_visibly_instead_of_faking_output() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = Config {
            model: String::new(),
            workspace_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let runtime = Runtime::start(config).await.unwrap();
        let handle = runtime.handle();
        let mut events = handle.events();
        let id = handle.snapshot().sessions[0].id.clone();
        handle.submit(&id, "hello".into()).unwrap();
        let mut saw_error = false;
        for _ in 0..20 {
            match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
                Ok(Ok(RuntimeEvent::Error { text })) => {
                    assert!(text.contains("model"));
                    saw_error = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_error, "unconfigured provider must surface an error");
    }

    #[tokio::test]
    async fn a_pending_question_is_answered_once_through_the_handle() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let mut events = handle.events();

        // What the turn loop does before it blocks: register, then wait.
        let receiver = handle.inner.open_question("ask-test-1");
        handle
            .answer_question("ask-test-1", "the answer".into())
            .unwrap();
        assert_eq!(receiver.await.unwrap(), "the answer");
        // The sender is consumed, so a second answer is refused instead of silently dropped.
        assert!(
            handle
                .answer_question("ask-test-1", "again".into())
                .is_err()
        );

        let mut resolved = false;
        for _ in 0..20 {
            match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
                Ok(Ok(RuntimeEvent::UserAnswerResolved { request_id, answer })) => {
                    assert_eq!(request_id, "ask-test-1");
                    assert_eq!(answer, "the answer");
                    resolved = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(resolved, "the answer must be published as an event");
    }

    #[tokio::test]
    async fn a_posture_changes_what_a_prompt_becomes_and_never_what_a_refusal_is() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("posture".into())).unwrap();
        let inner = &handle.inner;
        let request = |action: ActionKind, resource: &str, effect: SideEffect| {
            PermissionRequest::new(action, "shell.run", resource, effect, Trust::Model)
        };

        assert_eq!(
            handle.mode(),
            PermissionMode::AcceptEdits,
            "the default auto-approves workspace writes"
        );
        // `git push` is on the command denylist, so it is a structural prompt: it carries no
        // amendment, and no posture — bypass included — answers it on the operator's behalf.
        let command = request(
            ActionKind::Execute,
            "git push origin main",
            SideEffect::ExternalChange,
        );
        assert!(
            matches!(inner.judge(&command), Decision::RequireApproval { .. }),
            "ask leaves the prompt alone"
        );

        // bypass stops prompting; it does not reach past a refusal.
        handle.set_mode(&session, PermissionMode::Bypass).unwrap();
        assert!(
            matches!(
                inner.judge(&command),
                Decision::RequireApproval {
                    amendment: None,
                    ..
                }
            ),
            "bypass cannot answer a structural prompt"
        );
        // A prompt an approval could have turned into a saved rule is the kind bypass ends.
        let upload = PermissionRequest::new(
            ActionKind::Network,
            "web.upload",
            "https://example.com/release",
            SideEffect::ExternalChange,
            Trust::Model,
        );
        assert!(
            inner.judge(&upload).is_allowed(),
            "bypass stops the prompts it is allowed to answer"
        );
        let outside = request(
            ActionKind::Write,
            "/home/someone/.ssh/authorized_keys",
            SideEffect::LocalMutation,
        );
        assert!(
            matches!(inner.judge(&outside), Decision::Deny { .. }),
            "a bypass posture is still not a floor override"
        );
        let self_grant = request(ActionKind::Admin, "grant.scope", SideEffect::ExternalChange);
        assert!(
            matches!(inner.judge(&self_grant), Decision::Deny { .. }),
            "model output cannot grant itself authority, in any posture"
        );

        // plan refuses mutations the rules would have allowed.
        handle.set_mode(&session, PermissionMode::Plan).unwrap();
        let inside_write = request(
            ActionKind::Write,
            &format!("{}/notes.md", dir.path().display()),
            SideEffect::LocalMutation,
        );
        assert!(
            matches!(inner.judge(&inside_write), Decision::Deny { reason } if reason.contains("read-only")),
            "plan is enforcement, not a preference"
        );

        // unattended refuses a prompt without ever emitting it.
        handle
            .set_mode(&session, PermissionMode::Unattended)
            .unwrap();
        assert!(
            matches!(inner.judge(&command), Decision::Deny { reason } if reason.contains("do not retry")),
            "a headless posture answers its own prompts with no"
        );
    }

    #[tokio::test]
    async fn a_default_install_can_build_and_test_but_not_erase_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("posture".into())).unwrap();
        let inner = &handle.inner;
        let command = |resource: &str| {
            PermissionRequest::new(
                ActionKind::Execute,
                "shell.run",
                resource,
                SideEffect::LocalMutation,
                Trust::Model,
            )
        };

        assert_eq!(
            handle.mode(),
            PermissionMode::AcceptEdits,
            "the default auto-approves workspace writes"
        );
        for verb in ["cargo test -p vikram-policy", "cargo build", "git status"] {
            assert!(
                matches!(inner.judge(&command(verb)), Decision::Allow),
                "`{verb}` must run on a fresh install"
            );
        }
        for (verb, remedy) in [
            ("rm -rf /", "delete inside the workspace instead"),
            ("rm -rf ~", "delete inside the workspace instead"),
            ("git push origin main", "set `security.allow_push`"),
        ] {
            match inner.judge(&command(verb)) {
                Decision::RequireApproval { reason, .. } => {
                    assert!(
                        reason.contains("denylist"),
                        "`{verb}` must name the rule: {reason}"
                    );
                    assert!(
                        reason.contains(remedy),
                        "`{verb}` must name the way out: {reason}"
                    );
                }
                other => panic!("`{verb}` must ask, got {other:?}"),
            }
        }

        // The same commands headless: the workspace ones run, the denylisted ones are refused
        // with the reason instead of silently vanishing.
        handle
            .set_mode(&session, PermissionMode::Unattended)
            .unwrap();
        assert!(
            matches!(inner.judge(&command("cargo test")), Decision::Allow),
            "a headless run must be able to run the tests it was asked to fix"
        );
        match inner.judge(&command("rm -rf /")) {
            Decision::Deny { reason } => {
                assert!(reason.contains("destructive-delete"), "{reason}")
            }
            other => panic!("a denylisted delete must stay denied headless, got {other:?}"),
        }
        match inner.judge(&command("git push origin main")) {
            Decision::Deny { reason } => {
                assert!(reason.contains("network-write"), "{reason}");
                assert!(reason.contains("security.allow_push"), "{reason}");
            }
            other => panic!("a push must stay denied headless, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn allow_push_opens_the_one_hatch_the_denylist_names() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = Config {
            security: crate::config::SecurityConfig {
                allow_push: true,
                ..Default::default()
            },
            ..config_for(dir.path())
        };
        let runtime = Runtime::start(config).await.unwrap();
        let inner = &runtime.handle().inner;
        let push = PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            "git push origin main",
            SideEffect::ExternalChange,
            Trust::Model,
        );
        assert!(
            inner.judge(&push).is_allowed(),
            "security.allow_push must actually allow the push"
        );
        // It opens `git push`, not the rest of the denylist.
        let erase = PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            "rm -rf /",
            SideEffect::LocalMutation,
            Trust::Model,
        );
        assert!(matches!(
            inner.judge(&erase),
            Decision::RequireApproval { .. }
        ));
    }

    #[tokio::test]
    async fn ask_for_every_command_restores_the_pre_fix_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = Config {
            security: crate::config::SecurityConfig {
                ask_for_every_command: true,
                ..Default::default()
            },
            ..config_for(dir.path())
        };
        let runtime = Runtime::start(config).await.unwrap();
        let inner = &runtime.handle().inner;
        let test = PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            "cargo test",
            SideEffect::LocalMutation,
            Trust::Model,
        );
        match inner.judge(&test) {
            Decision::RequireApproval { reason, .. } => {
                assert!(reason.contains("ask_for_every_command"), "{reason}")
            }
            other => panic!("the flag must restore the old prompt, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_only_network_runs_even_when_the_posture_cannot_answer_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("net".into())).unwrap();
        let inner = &handle.inner;
        let network = |verb: &str| {
            PermissionRequest::new(
                ActionKind::Network,
                verb,
                "https://example.com",
                SideEffect::None,
                Trust::Model,
            )
        };
        assert!(
            matches!(inner.judge(&network("web.search")), Decision::Allow),
            "a search is a read"
        );
        handle
            .set_mode(&session, PermissionMode::Unattended)
            .unwrap();
        // A headless run still reads: searching and browsing change nothing outside the machine,
        // so there is no compromise to ask a human about.
        for verb in ["web.search", "browser.open", "browser.fetch", "research"] {
            assert!(
                matches!(inner.judge(&network(verb)), Decision::Allow),
                "`{verb}` is a read and must survive the headless posture"
            );
        }
        // A write is not a read: with nobody to answer the prompt, it stays refused.
        for verb in ["web.upload", "api.publish"] {
            match inner.judge(&network(verb)) {
                Decision::Deny { reason } => assert!(
                    reason.contains("network-write"),
                    "`{verb}` must name the rule headless: {reason}"
                ),
                other => panic!("`{verb}` must stay denied headless, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn allow_list_mode_runs_only_what_a_human_kept() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("listed".into())).unwrap();
        let inner = &handle.inner;
        handle
            .set_mode(&session, PermissionMode::AllowList)
            .unwrap();

        let read_target = format!("{}/hosts", dir.path().display());
        let read = PermissionRequest::new(
            ActionKind::Read,
            "fs.read",
            &read_target,
            SideEffect::None,
            Trust::Model,
        );
        // The evaluator allows reads; this posture will not run one until it is listed.
        assert!(inner.policy().evaluate(&read).is_allowed());
        match inner.judge(&read) {
            Decision::RequireApproval { reason, amendment } => {
                assert!(reason.contains("not on the list"), "{reason}");
                let proposal = amendment.expect("the prompt proposes what to save");
                handle.allow(&session, &proposal).unwrap();
            }
            other => panic!("an unlisted read must ask, got {other:?}"),
        }
        assert!(
            inner.judge(&read).is_allowed(),
            "keeping the approval ends the prompt"
        );
    }

    /// The invariant the retired kernel enforced at issue time (`ApprovalBroker::issue` refused a
    /// policy-side auto-approval): a decision nobody was asked about cannot become a saved
    /// permission, and an approval id nobody was given cannot be answered at all.
    #[tokio::test]
    async fn a_decision_the_runtime_made_alone_saves_no_permission() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("unasked".into())).unwrap();
        handle
            .set_mode(&session, PermissionMode::Bypass)
            .expect("bypass is available here");

        let command = PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            "cargo test",
            SideEffect::LocalMutation,
            Trust::Model,
        );
        assert!(
            handle.inner.judge(&command).is_allowed(),
            "the posture resolves it without asking"
        );
        assert!(
            handle.snapshot().approvals.is_empty(),
            "and nothing becomes pending: an auto-approval is not an approval"
        );

        let forged = vikram_contracts::ApprovalId::generate();
        let err = handle
            .answer_approval(&forged, true, true)
            .expect_err("an id that was never issued cannot be answered");
        assert!(
            err.to_string().contains("no longer pending"),
            "the refusal says why: {err}"
        );
        assert!(
            handle.allow_list().is_empty(),
            "the allow-list is unchanged: {:?}",
            handle.allow_list()
        );
    }

    #[tokio::test]
    async fn a_layer_above_the_runtime_can_refuse_a_posture_and_saving() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = Config {
            security: crate::config::SecurityConfig {
                disable_bypass: true,
                disable_always_allow: true,
                ..Default::default()
            },
            ..config_for(dir.path())
        };
        let runtime = Runtime::start(config).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("locked".into())).unwrap();

        let err = handle
            .set_mode(&session, PermissionMode::Bypass)
            .expect_err("disable_bypass refuses it");
        assert!(
            err.to_string().contains("disable_bypass"),
            "the refusal names the rule: {err}"
        );
        assert_eq!(
            handle.mode(),
            PermissionMode::AcceptEdits,
            "a refusal changes nothing"
        );
        assert!(
            !handle.modes().contains(&PermissionMode::Bypass),
            "and it is not offered either"
        );

        let saved = handle
            .allow(&session, "allow execute shell.run resource=cargo test *")
            .expect_err("disable_always_allow forbids keeping permissions");
        assert!(
            saved.to_string().contains("disable_always_allow"),
            "{saved}"
        );
        assert!(handle.allow_list().is_empty());
    }

    #[tokio::test]
    async fn a_start_mode_that_is_refused_falls_back_instead_of_failing_to_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let config = Config {
            mode: PermissionMode::Bypass,
            security: crate::config::SecurityConfig {
                disable_bypass: true,
                ..Default::default()
            },
            ..config_for(dir.path())
        };
        let runtime = Runtime::start(config).await.unwrap();
        assert_eq!(
            runtime.handle().mode(),
            PermissionMode::Ask,
            "a forbidden start posture is not silently used"
        );
        assert_eq!(runtime.handle().snapshot().mode, PermissionMode::Ask);
    }

    #[tokio::test]
    async fn a_kept_approval_becomes_a_rule_that_cannot_reach_further() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("keep".into())).unwrap();
        let inner = &handle.inner;

        let execute = |command: &str| {
            PermissionRequest::new(
                ActionKind::Execute,
                "shell.run",
                command,
                SideEffect::LocalMutation,
                Trust::Model,
            )
        };
        let cargo = execute("cargo");
        assert!(
            !inner.policy().has_allow(&cargo),
            "nothing is listed before a human keeps it"
        );

        handle
            .allow(&session, "allow execute shell.run resource=cargo *")
            .unwrap();
        assert!(inner.policy().has_allow(&cargo));
        assert!(
            !inner.policy().has_allow(&execute("rm -rf /")),
            "a kept approval covers the command it was given, not the shell"
        );
        assert_eq!(handle.allow_list().len(), 1);

        // A line claiming more than any approval granted is not an entry.
        assert!(
            handle
                .allow(&session, "allow execute shell.run resource=*")
                .is_err(),
            "the whole verb is not a saved approval"
        );
        assert_eq!(handle.allow_list().len(), 1);

        handle.unallow(0).unwrap();
        assert!(!inner.policy().has_allow(&cargo));
        assert!(handle.unallow(0).is_err());
    }

    #[tokio::test]
    async fn a_typed_command_beside_a_running_turn_leaves_that_turn_alone() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        handle.set_mode(&session, PermissionMode::Bypass).unwrap();
        let live = handle.inner.session(&session).unwrap();
        live.set_turn(crate::types::TurnState::Streaming);

        let mut rec = Recorder::new(&handle);
        handle
            .run_user_command(&session, "echo beside-a-turn".into())
            .unwrap();
        assert!(
            rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("beside-a-turn")))
                .await,
            "the command still runs while a turn is in flight"
        );
        assert_eq!(
            live.turn(),
            crate::types::TurnState::Streaming,
            "a side command must not claim to own the state of a turn already running"
        );
    }

    /// The other half of the same rule: a `!` on an *idle* session borrows the turn state while
    /// it runs and must hand `Idle` back. It used to leave `Tooling`/`WaitingApproval` set with
    /// nothing to clear it, so `is_busy` stayed true forever and every later submit queued
    /// behind a turn that did not exist.
    #[tokio::test]
    async fn a_typed_command_on_an_idle_session_returns_the_turn_state() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _provider) = named_runtime(dir.path(), "still here").await;
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        let live = handle.inner.session(&session).unwrap();

        let mut rec = Recorder::new(&handle);
        handle
            .run_user_command(&session, "echo idle-side-command".into())
            .unwrap();
        assert!(
            rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("idle-side-command")))
                .await,
            "the command ran to completion"
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while live.turn() != crate::types::TurnState::Idle {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the borrowed turn state was never handed back: {:?}",
                live.turn()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!live.is_busy(), "the session must not stay wedged");

        // And the session still takes a real turn afterwards — the queue is not stuck either.
        handle.submit(&session, "are you there".into()).unwrap();
        settle(&handle, &session, 1).await;
    }

    #[tokio::test]
    async fn choosing_a_model_moves_the_live_choice_and_everything_that_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();

        handle
            .set_model(&session, "qwen2.5-coder:32b".into())
            .unwrap();

        // The name a turn is built with, the row the session was stored under, and the file a
        // restart reads are one decision, not three places that can disagree.
        assert_eq!(handle.inner.model(), "qwen2.5-coder:32b");
        assert_eq!(
            handle.snapshot().metrics.model.as_deref(),
            Some("qwen2.5-coder:32b")
        );
        let saved: Config = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("home").join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.model, "qwen2.5-coder:32b");
        assert_eq!(
            handle.snapshot().sessions[0].model.as_deref(),
            Some("qwen2.5-coder:32b"),
            "the session row carries the model it is on"
        );
    }

    #[tokio::test]
    async fn choosing_a_posture_is_remembered_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();

        handle
            .set_mode(&session, PermissionMode::AcceptEdits)
            .unwrap();

        // The live posture, the one a view draws, and the file a restart reads are one decision.
        assert_eq!(handle.inner.mode(), PermissionMode::AcceptEdits);
        assert_eq!(handle.snapshot().mode, PermissionMode::AcceptEdits);
        let saved: Config = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("home").join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved.mode,
            PermissionMode::AcceptEdits,
            "a restart starts on the posture the operator picked, not on the default"
        );
    }

    #[tokio::test]
    async fn a_blank_model_name_is_refused_instead_of_becoming_the_choice() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();

        assert!(handle.set_model(&session, "   ".into()).is_err());
        assert_eq!(handle.inner.model(), "test-model");
    }

    #[tokio::test]
    async fn hive_create_participants_messages_work() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        let user = handle.inner.store.create_user("U", now_ms()).unwrap();
        let hive_id = handle
            .hive_create(
                user.id.clone(),
                None,
                "Forge".to_string(),
                "build".to_string(),
                "cooperative".to_string(),
            )
            .unwrap();
        let ent = vikram_store::EntityRow {
            id: vikram_contracts::EntityId::generate(),
            owner_user: None,
            kind: vikram_store::EntityKind::Agent,
            name: "Rudra".into(),
            slug: "rudra".into(),
            title: "Senior Developer".into(),
            role: "coder".into(),
            specialization: "rust,testing".into(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".into(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        handle.inner.store.save_entity(&ent).unwrap();
        handle
            .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
            .unwrap();
        assert_eq!(handle.hive_participants(&hive_id).unwrap().len(), 1);
        handle
            .hive_append_message(&hive_id, "rudra", "agent", "hello", None)
            .unwrap();
        assert_eq!(handle.hive_messages(&hive_id).unwrap().len(), 1);
        handle.hive_delete(&hive_id).unwrap();
        assert!(handle.hive_get(&hive_id).unwrap().is_none());
    }

    #[tokio::test]
    async fn hive_run_marks_peer_output_as_model_trust_not_user() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "ack").await;
        let handle = runtime.handle();

        let user = handle.inner.store.create_user("U", now_ms()).unwrap();
        let hive_id = handle
            .hive_create(
                user.id.clone(),
                None,
                "Forge".to_string(),
                "build".to_string(),
                "cooperative".to_string(),
            )
            .unwrap();
        for (name, slug) in [("Rudra", "rudra"), ("Meera", "meera")] {
            let ent = vikram_store::EntityRow {
                id: vikram_contracts::EntityId::generate(),
                owner_user: None,
                kind: vikram_store::EntityKind::Agent,
                name: name.into(),
                slug: slug.into(),
                title: String::new(),
                role: String::new(),
                specialization: String::new(),
                description: String::new(),
                icon: None,
                model: None,
                profile_id: None,
                status: "active".into(),
                created_ms: now_ms(),
                updated_ms: now_ms(),
            };
            handle.inner.store.save_entity(&ent).unwrap();
            handle
                .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
                .unwrap();
        }

        handle
            .hive_run(&hive_id, "initial prompt", false)
            .await
            .unwrap();

        let requests = provider.asked();
        let hive_requests: Vec<_> = requests
            .iter()
            .filter(|msgs| msgs.iter().any(|m| m.text_body() == "initial prompt"))
            .collect();
        assert_eq!(hive_requests.len(), 2, "one request per participant");
        // The second participant's request carries the first participant's reply;
        // only that request can contain an `ack` transcript line.
        let second = hive_requests
            .iter()
            .find(|msgs| msgs.iter().any(|m| m.text_body() == "ack"))
            .expect("a later participant sees the earlier reply");
        let peer = second
            .iter()
            .find(|m| m.text_body() == "ack")
            .expect("the peer reply is in the transcript");
        assert_eq!(peer.role, vikram_contracts::Role::User);
        assert_eq!(
            peer.blocks.iter().find_map(|b| match b {
                Block::Text { trust, .. } => Some(*trust),
                _ => None,
            }),
            Some(Trust::Model),
            "another participant's model output must not carry user trust"
        );
        let prompt = second
            .iter()
            .find(|m| m.text_body() == "initial prompt")
            .expect("the relayed operator prompt is in the transcript");
        assert_eq!(
            prompt.blocks.iter().find_map(|b| match b {
                Block::Text { trust, .. } => Some(*trust),
                _ => None,
            }),
            Some(Trust::User),
            "the operator's own prompt stays user-trusted"
        );
    }

    #[tokio::test]
    async fn hive_run_injects_hive_and_team_context_files() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "ack").await;
        let handle = runtime.handle();

        let user = handle.inner.store.create_user("U", now_ms()).unwrap();
        let hive_id = handle
            .hive_create(
                user.id.clone(),
                None,
                "Forge".to_string(),
                "build".to_string(),
                "cooperative".to_string(),
            )
            .unwrap();
        let ent = vikram_store::EntityRow {
            id: vikram_contracts::EntityId::generate(),
            owner_user: None,
            kind: vikram_store::EntityKind::Agent,
            name: "Rudra".into(),
            slug: "rudra".into(),
            title: String::new(),
            role: String::new(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".into(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        handle.inner.store.save_entity(&ent).unwrap();
        handle
            .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
            .unwrap();

        std::fs::write(dir.path().join("HIVE.md"), "HIVE-CHARTER-MARKER").unwrap();
        let hive_dir = handle
            .inner
            .context
            .entity_dir("hives", hive_id.as_str(), Some(&user.id));
        std::fs::create_dir_all(&hive_dir).unwrap();
        std::fs::write(hive_dir.join("TEAM.md"), "TEAM-ROSTER-MARKER").unwrap();

        handle
            .hive_run(&hive_id, "initial prompt", false)
            .await
            .unwrap();

        let system_texts: Vec<String> = provider
            .asked()
            .iter()
            .flat_map(|msgs| msgs.iter())
            .filter(|m| m.role == vikram_contracts::Role::System)
            .map(|m| m.text_body())
            .collect();
        assert!(
            system_texts
                .iter()
                .any(|t| t.contains("HIVE-CHARTER-MARKER")),
            "HIVE.md must reach the participant's system context"
        );
        assert!(
            system_texts
                .iter()
                .any(|t| t.contains("TEAM-ROSTER-MARKER")),
            "TEAM.md must reach the participant's system context"
        );
    }

    #[tokio::test]
    async fn hive_run_records_a_lesson_scoped_to_its_hive() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "ack").await;
        let handle = runtime.handle();
        let user = handle.inner.store.create_user("U", now_ms()).unwrap();

        let mut hives = Vec::new();
        for (hive_name, bot, prompt) in [
            ("Alpha", "AlphaBot", "prompt-alpha"),
            ("Beta", "BetaBot", "prompt-beta"),
        ] {
            let hive_id = handle
                .hive_create(
                    user.id.clone(),
                    None,
                    hive_name.to_string(),
                    "objective".to_string(),
                    "cooperative".to_string(),
                )
                .unwrap();
            let ent = vikram_store::EntityRow {
                id: vikram_contracts::EntityId::generate(),
                owner_user: None,
                kind: vikram_store::EntityKind::Agent,
                name: bot.to_string(),
                slug: bot.to_lowercase(),
                title: String::new(),
                role: String::new(),
                specialization: String::new(),
                description: String::new(),
                icon: None,
                model: None,
                profile_id: None,
                status: "active".to_string(),
                created_ms: now_ms(),
                updated_ms: now_ms(),
            };
            handle.inner.store.save_entity(&ent).unwrap();
            handle
                .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
                .unwrap();
            hives.push((hive_id, prompt.to_string()));
        }
        let (alpha, _) = &hives[0];
        let (beta, beta_prompt) = &hives[1];

        // A lesson recorded for Alpha must reach Alpha's next run and no other hive's.
        handle
            .evolution()
            .hive
            .record(
                alpha.as_str(),
                vec!["AlphaBot".to_string()],
                "success",
                "UNIQUE-LESSON-MARKER",
                "test",
            )
            .unwrap();

        handle.hive_run(beta, beta_prompt, false).await.unwrap();
        let beta_requests: Vec<_> = provider
            .asked()
            .into_iter()
            .filter(|msgs| msgs.iter().any(|m| m.text_body().contains(beta_prompt)))
            .collect();
        assert!(!beta_requests.is_empty(), "Beta's run reached the provider");
        assert!(
            beta_requests.iter().all(|msgs| {
                msgs.iter()
                    .all(|m| !m.text_body().contains("UNIQUE-LESSON-MARKER"))
            }),
            "a lesson scoped to Alpha must not leak into Beta's context"
        );

        handle.hive_run(alpha, "prompt-alpha", false).await.unwrap();
        let alpha_requests: Vec<_> = provider
            .asked()
            .into_iter()
            .filter(|msgs| msgs.iter().any(|m| m.text_body().contains("prompt-alpha")))
            .collect();
        assert!(
            alpha_requests.iter().any(|msgs| {
                msgs.iter()
                    .any(|m| m.text_body().contains("UNIQUE-LESSON-MARKER"))
            }),
            "Alpha's own past lesson must reach its next run"
        );

        let lessons = handle.evolution().hive.list().unwrap();
        let alpha_lessons: Vec<_> = lessons
            .iter()
            .filter(|l| l.task_id == alpha.as_str())
            .collect();
        assert_eq!(alpha_lessons.len(), 2, "manual lesson + the run's own");
        let beta_lessons: Vec<_> = lessons
            .iter()
            .filter(|l| l.task_id == beta.as_str())
            .collect();
        assert_eq!(beta_lessons.len(), 1);
        let run_lesson = beta_lessons[0];
        assert_eq!(run_lesson.outcome, "success");
        assert_eq!(run_lesson.agents, vec!["BetaBot".to_string()]);
        assert!(run_lesson.lesson.contains("1 of 1 participant(s)"));
        assert_eq!(run_lesson.pattern, "hive_run:sequential");
    }

    #[tokio::test]
    async fn hive_run_recalls_only_its_own_hive_shelf() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "ack").await;
        let handle = runtime.handle();
        let user = handle.inner.store.create_user("U", now_ms()).unwrap();

        let mut hives = Vec::new();
        for (hive_name, bot) in [("Alpha", "AlphaBot"), ("Beta", "BetaBot")] {
            let hive_id = handle
                .hive_create(
                    user.id.clone(),
                    None,
                    hive_name.to_string(),
                    "objective".to_string(),
                    "cooperative".to_string(),
                )
                .unwrap();
            let ent = vikram_store::EntityRow {
                id: vikram_contracts::EntityId::generate(),
                owner_user: None,
                kind: vikram_store::EntityKind::Agent,
                name: bot.to_string(),
                slug: bot.to_lowercase(),
                title: String::new(),
                role: String::new(),
                specialization: String::new(),
                description: String::new(),
                icon: None,
                model: None,
                profile_id: None,
                status: "active".to_string(),
                created_ms: now_ms(),
                updated_ms: now_ms(),
            };
            handle.inner.store.save_entity(&ent).unwrap();
            handle
                .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
                .unwrap();
            hives.push(hive_id);
        }
        let (alpha, beta) = (&hives[0], &hives[1]);

        // Host-written shared knowledge on each hive's shelf; the value carries a
        // query term so hybrid recall can match it.
        handle
            .memory_save(
                "deploy-runbook",
                "ALPHA-HIVE-MARKER deployment checklist: rotate staging credentials",
                format!("hive:{}", alpha.as_str()),
            )
            .unwrap();
        handle
            .memory_save(
                "deploy-runbook",
                "BETA-HIVE-MARKER deployment checklist: different note",
                format!("hive:{}", beta.as_str()),
            )
            .unwrap();
        // A session-scoped note with the same terms must never surface in a hive.
        handle
            .memory_save(
                "deploy-runbook",
                "SESSION-ONLY-MARKER deployment checklist private note",
                "ses-private",
            )
            .unwrap();

        handle
            .hive_run(alpha, "review the deployment checklist", false)
            .await
            .unwrap();
        handle
            .hive_run(beta, "review the deployment checklist", false)
            .await
            .unwrap();

        let requests = provider.asked();
        assert_eq!(requests.len(), 2, "one request per single-participant run");
        let system_text = |msgs: &[Message]| {
            msgs.iter()
                .find(|m| m.role == vikram_contracts::Role::System)
                .map(|m| m.text_body())
                .unwrap_or_default()
        };
        let alpha_ctx = requests
            .iter()
            .map(|r| system_text(r))
            .find(|t| t.contains("ALPHA-HIVE-MARKER"))
            .expect("Alpha's participant must recall Alpha's hive shelf");
        assert!(
            !alpha_ctx.contains("BETA-HIVE-MARKER") && !alpha_ctx.contains("SESSION-ONLY-MARKER"),
            "Alpha must not see Beta's shelf or a session's private note"
        );
        let beta_ctx = requests
            .iter()
            .map(|r| system_text(r))
            .find(|t| t.contains("BETA-HIVE-MARKER"))
            .expect("Beta's participant recalls Beta's shelf");
        assert!(
            !beta_ctx.contains("ALPHA-HIVE-MARKER") && !beta_ctx.contains("SESSION-ONLY-MARKER"),
            "Beta must not see Alpha's shelf or a session's private note"
        );
    }

    #[tokio::test]
    async fn context_loader_scaffolds_and_reads() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let handle = Runtime::start(config_for(dir.path()))
            .await
            .unwrap()
            .handle();
        let base = crate::config::vikram_home();
        let ctx = handle.context();
        let entity_dir = base.join("agents").join("rudra");
        ctx.scaffold_entity(&entity_dir, "Rudra", "agent", "Senior Developer")
            .unwrap();
        assert!(entity_dir.join("SOUL.md").exists());
        let bundle = ctx.load_agent("rudra", None, Some("task ctx"));
        assert!(!bundle.sections.is_empty());
        assert!(bundle.render().contains("SOUL"));
    }

    /// What the runtime published about a command. The `$ command` line, the outcome and any
    /// approval all arrive on the event stream, because the command itself runs on its own task.
    struct Recorder {
        events: broadcast::Receiver<RuntimeEvent>,
        texts: Vec<String>,
        approvals: Vec<ApprovalId>,
    }

    impl Recorder {
        fn new(handle: &RuntimeHandle) -> Self {
            Self {
                events: handle.events(),
                texts: Vec::new(),
                approvals: Vec::new(),
            }
        }

        /// Drain until `stop` is satisfied or five seconds pass, so a test waits on the evidence it
        /// asserts rather than on a fixed sleep.
        async fn wait_until(&mut self, stop: impl Fn(&[String], &[ApprovalId]) -> bool) -> bool {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while !stop(&self.texts, &self.approvals) {
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                let Ok(Ok(event)) =
                    tokio::time::timeout(std::time::Duration::from_millis(100), self.events.recv())
                        .await
                else {
                    continue;
                };
                match event {
                    RuntimeEvent::MessageCommitted { message, .. } => {
                        if let Some(Block::Text { text, .. }) = message.blocks.first() {
                            self.texts.push(text.clone());
                        }
                    }
                    RuntimeEvent::ApprovalRequested(prompt) => self.approvals.push(prompt.approval),
                    _ => {}
                }
            }
            true
        }
    }

    #[tokio::test]
    async fn a_typed_command_stops_at_the_prompt_and_then_really_runs() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_that_asks_for_every_command(dir.path()))
            .await
            .unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        let mut rec = Recorder::new(&handle);

        handle
            .run_user_command(&session, "touch before-approval".into())
            .unwrap();

        assert!(
            rec.wait_until(|_, approvals| !approvals.is_empty()).await,
            "`ask` mode must put a typed command to the human"
        );
        assert!(
            !dir.path().join("before-approval").exists(),
            "a command that is still awaiting approval must not have run"
        );

        let approval = rec.approvals[0].clone();
        handle.answer_approval(&approval, true, false).unwrap();
        assert!(
            rec.wait_until(|_, _| dir.path().join("before-approval").exists())
                .await,
            "answering yes has to run the command for real, not report that it did"
        );
    }

    /// The default posture after the permission fix: an ordinary command inside the workspace is
    /// not a decision the human has to make. Only hazard shapes and out-of-workspace writes are.
    #[tokio::test]
    async fn an_ordinary_command_runs_in_ask_mode_without_a_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        let mut rec = Recorder::new(&handle);

        handle
            .run_user_command(&session, "touch ran-unprompted".into())
            .unwrap();

        assert!(
            rec.wait_until(|_, _| dir.path().join("ran-unprompted").exists())
                .await,
            "an ordinary command must run instead of waiting for the human"
        );
        assert!(
            rec.approvals.is_empty(),
            "asking for every command is opt-in; the default posture runs it"
        );
    }

    #[tokio::test]
    async fn a_saved_deny_rule_refuses_a_typed_command_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        handle
            .allow(&session, "deny execute shell.run resource=touch *")
            .unwrap();

        let mut rec = Recorder::new(&handle);
        handle
            .run_user_command(&session, "touch refused".into())
            .unwrap();

        assert!(
            rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("permission denied")))
                .await,
            "the refusal has to reach the transcript, not vanish into a task"
        );
        assert!(
            rec.approvals.is_empty(),
            "a refusal is not something to approve around"
        );
        assert!(!dir.path().join("refused").exists());
    }

    #[tokio::test]
    async fn the_posture_in_force_decides_what_a_typed_command_costs() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();

        handle.set_mode(&session, PermissionMode::Plan).unwrap();
        let mut rec = Recorder::new(&handle);
        handle
            .run_user_command(&session, "touch in-plan".into())
            .unwrap();
        assert!(
            rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("plan mode is read-only")))
                .await,
            "plan is read-only for the human's own commands too"
        );
        assert!(rec.approvals.is_empty(), "plan refuses, it does not ask");
        assert!(!dir.path().join("in-plan").exists());

        handle.set_mode(&session, PermissionMode::Bypass).unwrap();
        let mut rec = Recorder::new(&handle);
        handle
            .run_user_command(&session, "touch in-bypass".into())
            .unwrap();
        assert!(
            rec.wait_until(|_, _| dir.path().join("in-bypass").exists())
                .await,
            "`bypass` means the typed command runs without a prompt"
        );
        assert!(rec.approvals.is_empty());
    }

    #[tokio::test]
    async fn keeping_a_typed_command_on_the_list_stops_the_next_one_asking() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_that_asks_for_every_command(dir.path()))
            .await
            .unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        let mut rec = Recorder::new(&handle);

        handle
            .run_user_command(&session, "touch kept-1".into())
            .unwrap();
        assert!(
            rec.wait_until(|_, approvals| !approvals.is_empty()).await,
            "the first one asks"
        );
        let approval = rec.approvals[0].clone();
        handle.answer_approval(&approval, true, true).unwrap();
        assert!(
            rec.wait_until(|_, _| dir.path().join("kept-1").exists())
                .await,
            "keeping it still has to run this one"
        );
        assert_eq!(
            handle
                .allow_list()
                .iter()
                .filter(|rule| rule.verb_prefix.as_deref() == Some("shell.run"))
                .count(),
            1,
            "the kept shape is a rule on the shell verb, not on the whole machine"
        );

        handle
            .run_user_command(&session, "touch kept-2".into())
            .unwrap();
        assert!(
            rec.wait_until(|_, _| dir.path().join("kept-2").exists())
                .await,
            "the same shape must not ask twice"
        );
        assert_eq!(
            rec.approvals.len(),
            1,
            "a kept command is on the list; nothing re-prompts"
        );
    }

    #[tokio::test]
    async fn adding_to_the_list_without_approving_refuses_this_one_and_saves_the_rule() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_that_asks_for_every_command(dir.path()))
            .await
            .unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        let mut rec = Recorder::new(&handle);

        handle
            .run_user_command(&session, "touch remembered-1".into())
            .unwrap();
        assert!(
            rec.wait_until(|_, approvals| !approvals.is_empty()).await,
            "the first one asks"
        );
        let approval = rec.approvals[0].clone();
        handle.answer_approval(&approval, false, true).unwrap();
        assert!(
            !dir.path().join("remembered-1").exists(),
            "saving the rule must not run the command it refused"
        );
        assert_eq!(
            handle
                .allow_list()
                .iter()
                .filter(|rule| rule.verb_prefix.as_deref() == Some("shell.run"))
                .count(),
            1,
            "the rule is saved anyway, so the next shape stops asking"
        );

        handle
            .run_user_command(&session, "touch remembered-2".into())
            .unwrap();
        assert!(
            rec.wait_until(|_, _| dir.path().join("remembered-2").exists())
                .await,
            "the saved rule lets the next one through"
        );
        assert_eq!(rec.approvals.len(), 1, "and it does not ask again");
    }

    /// A provider that answers every request with the same text. Naming races the turn for the
    /// provider, so a script popping one batch per call would only prove whichever request won.
    /// A constant answer proves the naming path whatever the order, and `asked()` shows what was
    /// actually put in front of the model.
    struct NamingProvider {
        answer: String,
        requests: Mutex<Vec<Vec<Message>>>,
    }

    impl NamingProvider {
        fn new(answer: &str) -> Arc<Self> {
            Arc::new(Self {
                answer: answer.to_owned(),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn asked(&self) -> Vec<Vec<Message>> {
            self.requests
                .lock()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: runtime requests lock mutex poisoned; recovering");
                    e.into_inner()
                })
                .clone()
        }

        /// Whether naming itself was ever asked — the turn's own request is not a naming call.
        fn named(&self) -> bool {
            self.naming_calls() > 0
        }

        /// How many times the model was asked to name a session.
        fn naming_calls(&self) -> usize {
            self.asked()
                .iter()
                .filter(|msgs| {
                    msgs.iter()
                        .any(|m| m.text_body().contains("Write a short title"))
                })
                .count()
        }
    }

    impl Provider for NamingProvider {
        fn name(&self) -> &str {
            "naming"
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn context_window(&self) -> Option<u64> {
            Some(8192)
        }

        fn stream(
            &self,
            request: crate::provider::CompletionRequest,
        ) -> crate::provider::ProviderStream {
            self.requests
                .lock()
                .expect("requests lock")
                .push(request.messages);
            let events = vec![
                crate::provider::ProviderEvent::TextDelta(self.answer.clone()),
                crate::provider::ProviderEvent::Finished {
                    input_tokens: None,
                    output_tokens: Some(1),
                },
            ];
            Box::pin(futures_util::stream::iter(
                events
                    .into_iter()
                    .map(Ok::<_, vikram_contracts::VikramError>),
            ))
        }
    }

    fn title_of(handle: &RuntimeHandle, id: &SessionId) -> (String, String, String) {
        let view = handle
            .snapshot()
            .sessions
            .iter()
            .find(|s| s.id == *id)
            .expect("session is in the snapshot")
            .clone();
        (view.title, view.title_source, view.title_status)
    }

    /// Wait until a submitted turn has genuinely run: the model answered, the turn closed, and no
    /// background naming task is still outstanding. Waiting on the task counter alone is not enough —
    /// it reads zero before the turn has even been scheduled, so a test could assert against a state
    /// the runtime had not reached yet and pass for the wrong reason.
    async fn settle(handle: &RuntimeHandle, id: &SessionId, answers: usize) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let view = handle
                .snapshot()
                .sessions
                .iter()
                .find(|s| s.id == *id)
                .cloned()
                .expect("session is in the snapshot");
            let answered = view
                .messages
                .iter()
                .filter(|m| matches!(m.role, vikram_contracts::Role::Assistant))
                .count();
            // A turn is over when nothing is running and the session has recorded how the last one
            // ended. `turn` alone cannot say it: it is `Idle` both before a turn starts and after
            // every kind of ending. A stale `Completed` from an earlier turn is ruled out by the
            // answer count — a completed turn always added the reply being waited for — and a turn
            // that never reached a model is the one case where no reply arrives at all.
            let settled = view.turn == crate::types::TurnState::Idle
                && match view.outcome {
                    Some(crate::types::TurnOutcome::Completed) => answered >= answers,
                    Some(_) => true,
                    None => false,
                };
            if settled && !handle.learning_busy() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the turn never settled for {id}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn named_runtime(dir: &std::path::Path, answer: &str) -> (Runtime, Arc<NamingProvider>) {
        let provider = NamingProvider::new(answer);
        let runtime = Runtime::start_with_provider(
            config_for(dir),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the naming provider");
        (runtime, provider)
    }

    #[tokio::test]
    async fn a_new_session_is_anonymous_and_awaits_its_first_message() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        let (title, source, status) = title_of(&handle, &id);
        assert_eq!(
            title,
            titling::NEW_SESSION,
            "a brand new session is a placeholder"
        );
        assert_eq!(source, vikram_store::TITLE_GENERIC);
        assert_eq!(status, vikram_store::TITLE_PENDING);
    }

    #[tokio::test]
    async fn the_first_real_message_earns_a_title_and_it_is_written_to_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        handle
            .submit(&id, "build jwt authentication in rust".into())
            .unwrap();
        settle(&handle, &id, 1).await;
        let (title, source, status) = title_of(&handle, &id);
        assert_eq!(title, "Rust JWT Authentication");
        assert_eq!(source, vikram_store::TITLE_AUTO);
        assert_eq!(status, vikram_store::TITLE_READY);
        assert!(provider.named(), "the model was asked to name the session");

        // Durable: the same name is what a fresh reader of the database finds.
        let store = vikram_store::Store::open(&database_path()).unwrap();
        let row = store.get_session(&id).unwrap().expect("session row");
        assert_eq!(row.title, "Rust JWT Authentication");
        assert_eq!(row.title_source, vikram_store::TITLE_AUTO);
    }

    #[tokio::test]
    async fn a_greeting_names_nothing_and_leaves_the_session_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "Login Page Bug Fix").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        handle.submit(&id, "hi".into()).unwrap();
        settle(&handle, &id, 1).await;
        let (title, _, status) = title_of(&handle, &id);
        assert_eq!(title, titling::NEW_SESSION, "\"hi\" is not a topic");
        assert_eq!(status, vikram_store::TITLE_PENDING);
        assert!(
            !provider.named(),
            "no model request spent naming a greeting"
        );

        // The attempt was handed back, so the next message still names it.
        handle
            .submit(&id, "fix the login page after deploy".into())
            .unwrap();
        settle(&handle, &id, 2).await;
        assert_eq!(title_of(&handle, &id).0, "Login Page Bug Fix");
    }

    #[tokio::test]
    async fn continuing_the_conversation_does_not_rename_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        handle
            .submit(&id, "build jwt authentication in rust".into())
            .unwrap();
        settle(&handle, &id, 1).await;
        assert_eq!(title_of(&handle, &id).0, "Rust JWT Authentication");

        let naming_calls = provider.naming_calls();
        for (turn, message) in ["now add refresh tokens", "and write tests for it"]
            .iter()
            .enumerate()
        {
            handle.submit(&id, (*message).into()).unwrap();
            settle(&handle, &id, turn + 2).await;
        }
        assert_eq!(
            title_of(&handle, &id).0,
            "Rust JWT Authentication",
            "the title is derived once, not on every message"
        );
        assert_eq!(
            provider.naming_calls(),
            naming_calls,
            "the two extra turns asked for answers, never for another title"
        );
    }

    /// The image surface is only real if a submitted message's attachment reaches the request. The
    /// assertion is made against every request the model was asked, because naming races the turn
    /// for the provider and a script would only prove whichever one won.
    #[tokio::test]
    async fn a_submitted_message_carries_its_images_into_the_provider_request() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "Window Review").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        let image = vikram_contracts::ImageSource::data("image/png", "iVBORw0KGgo=");
        handle
            .submit_message(
                &id,
                Message::user_with_images("what is wrong with this window?", vec![image.clone()]),
            )
            .unwrap();
        settle(&handle, &id, 1).await;

        let sent = provider
            .asked()
            .into_iter()
            .find(|messages| messages.iter().any(|m| m.images().next().is_some()))
            .expect("the turn's request carried the attachment");
        let user = sent
            .iter()
            .find(|message| message.role == vikram_contracts::Role::User)
            .expect("the user turn travels with it");
        assert!(
            user.blocks.iter().any(|block| matches!(
                block,
                Block::Image { source, trust } if *source == image && *trust == Trust::External
            )),
            "the image block is in the request: {:?}",
            user.blocks
        );
        assert_eq!(user.text_body(), "what is wrong with this window?");
    }

    /// The queue behind a running turn is text-only, so images are supported on an idle session
    /// only: a busy one refuses them rather than running the turn without its attachment.
    #[tokio::test]
    async fn a_message_with_an_image_is_refused_while_the_session_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _provider) = named_runtime(dir.path(), "Window Review").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        let session = handle.inner.session(&id).expect("the session exists");

        session.set_turn(crate::types::TurnState::Streaming);
        let image = vikram_contracts::ImageSource::url("https://example.test/a.png");
        assert!(
            handle
                .submit_message(&id, Message::user_with_images("look", vec![image]))
                .is_err(),
            "an attachment cannot ride a text-only queue"
        );

        handle.submit(&id, "look at the tests".into()).unwrap();
        assert_eq!(
            session.queue_len(),
            1,
            "text is still queued behind the turn"
        );
    }

    #[tokio::test]
    async fn a_title_the_operator_chose_is_never_replaced_by_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        handle
            .rename_session(&id, "Auth sprint — week 3".into())
            .unwrap();
        assert_eq!(title_of(&handle, &id).1, vikram_store::TITLE_MANUAL);

        handle
            .submit(&id, "build jwt authentication in rust".into())
            .unwrap();
        settle(&handle, &id, 1).await;

        let (title, source, _) = title_of(&handle, &id);
        assert_eq!(
            title, "Auth sprint — week 3",
            "a human's title outranks the model's"
        );
        assert_eq!(source, vikram_store::TITLE_MANUAL);
        assert!(!provider.named(), "and it is not even asked for");

        // The bar is stored, not just remembered: a fresh store read still says manual.
        let store = vikram_store::Store::open(&database_path()).unwrap();
        assert_eq!(
            store.get_session(&id).unwrap().unwrap().title_source,
            vikram_store::TITLE_MANUAL
        );
    }

    #[tokio::test]
    async fn renaming_to_nothing_is_refused_instead_of_reverting_to_a_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        assert!(
            handle.rename_session(&id, "   ".into()).is_err(),
            "an empty rename cannot silently un-name a session"
        );
        assert_eq!(title_of(&handle, &id).0, titling::NEW_SESSION);
    }

    #[tokio::test]
    async fn retitle_asks_for_a_fresh_name_and_refuses_a_untitled_session() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "Hermes Self-Evolution").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();

        // Nothing to name it after yet.
        assert!(
            handle.retitle_session(&id, true).is_err(),
            "an empty conversation cannot be retitled"
        );

        handle
            .submit(&id, "research hermes self evolution".into())
            .unwrap();
        settle(&handle, &id, 1).await;
        assert_eq!(title_of(&handle, &id).0, "Hermes Self-Evolution");

        // A hand-written title is protected until the operator explicitly hands it back.
        handle.rename_session(&id, "My research".into()).unwrap();
        assert!(
            handle.retitle_session(&id, false).is_err(),
            "regenerating over a manual title needs the explicit opt-in"
        );
        handle.retitle_session(&id, true).unwrap();
        settle(&handle, &id, 1).await;
        assert_eq!(
            title_of(&handle, &id).0,
            "Hermes Self-Evolution",
            "with consent, naming runs again"
        );
        assert!(provider.named());
    }

    #[tokio::test]
    async fn with_no_model_the_session_is_still_named_from_its_own_request() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // No provider configured at all: this is the offline path, and it must not leave
        // "Session 7" behind.
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        handle
            .submit(&id, "build a minecraft hosting website with prices".into())
            .unwrap();
        settle(&handle, &id, 1).await;
        let (title, source, _) = title_of(&handle, &id);
        assert!(!titling::is_placeholder(&title), "got {title:?}");
        assert!(
            title.to_lowercase().contains("minecraft"),
            "the fallback still says what the session is about: {title:?}"
        );
        assert_eq!(source, vikram_store::TITLE_AUTO);
    }

    #[tokio::test]
    async fn a_model_that_ignores_the_instructions_is_not_stored_as_a_title() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // The model answered with exactly the kind of nothing the prompt forbids.
        let (runtime, _) = named_runtime(dir.path(), "General Chat").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        handle.submit(&id, "compare AI coding bots".into()).unwrap();
        settle(&handle, &id, 1).await;
        let (title, _, status) = title_of(&handle, &id);
        assert_ne!(title, "General Chat", "a forbidden title is refused");
        assert!(!titling::is_placeholder(&title));
        assert_eq!(status, vikram_store::TITLE_READY, "the fallback named it");
    }

    #[tokio::test]
    async fn closing_a_session_never_renumbers_or_renames_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _) = named_runtime(dir.path(), "Rust JWT Authentication").await;
        let handle = runtime.handle();
        let first = handle.create_session(Some("Alpha work".into())).unwrap();
        let second = handle.create_session(Some("Beta work".into())).unwrap();
        let third = handle.create_session(Some("Gamma work".into())).unwrap();

        handle.close_session(&second).unwrap();

        let titles: Vec<(String, String)> = handle
            .snapshot()
            .sessions
            .iter()
            .map(|s| (s.title.clone(), s.id.to_string()))
            .collect();
        assert!(
            !titles.iter().any(|(_, id)| *id == second.to_string()),
            "the closed session left the list"
        );
        // The runtime opens a session of its own at boot, so the survivors are looked up by the
        // identity they were given rather than counted.
        for (id, title) in [(&first, "Alpha work"), (&third, "Gamma work")] {
            assert_eq!(
                titles
                    .iter()
                    .find(|(_, listed)| *listed == id.to_string())
                    .map(|(title, _)| title.clone()),
                Some(title.to_owned()),
                "closing a different session never moves this one's name or id"
            );
        }

        // A session made after the deletion does not inherit the freed slot's name.
        let fourth = handle.create_session(None).unwrap();
        assert_eq!(title_of(&handle, &fourth).0, titling::NEW_SESSION);
        assert_ne!(fourth, second, "an identity is never handed out twice");
    }

    #[tokio::test]
    async fn titles_and_provenance_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _) = named_runtime(dir.path(), "Minecraft Hosting Website").await;
        let handle = runtime.handle();
        let auto = handle.create_session(None).unwrap();
        handle
            .submit(
                &auto,
                "i need a site for my minecraft server hosting".into(),
            )
            .unwrap();
        settle(&handle, &auto, 1).await;
        let manual = handle.create_session(None).unwrap();
        handle
            .rename_session(&manual, "Quarterly review".into())
            .unwrap();
        drop(runtime);

        // Reopen the same home exactly the way a fresh `vikram` process does.
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let sessions = handle.snapshot().sessions;
        let reopened_auto = sessions
            .iter()
            .find(|s| s.id == auto)
            .expect("auto session restored");
        let reopened_manual = sessions
            .iter()
            .find(|s| s.id == manual)
            .expect("manual session restored");
        assert_eq!(reopened_auto.title, "Minecraft Hosting Website");
        assert_eq!(reopened_auto.title_source, vikram_store::TITLE_AUTO);
        assert_eq!(reopened_manual.title, "Quarterly review");
        assert_eq!(reopened_manual.title_source, vikram_store::TITLE_MANUAL);

        // And the restored manual title is still protected from naming.
        handle
            .submit(&manual, "more messages about something else".into())
            .unwrap();
        settle(&handle, &manual, 1).await;
        assert_eq!(title_of(&handle, &manual).0, "Quarterly review");
    }

    #[tokio::test]
    async fn reload_config_picks_up_a_changed_model_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(Config {
            workspace_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        })
        .await
        .unwrap();
        let handle = runtime.handle();

        let cfg = Config {
            model: "reloaded-model".into(),
            workspace_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        cfg.save().unwrap();

        handle.reload_config().unwrap();
        assert_eq!(handle.config().model, "reloaded-model");
    }

    #[tokio::test]
    async fn a_headless_mode_change_is_not_saved_as_the_standing_choice() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("headless".into())).unwrap();

        handle
            .set_mode_ephemeral(&session, PermissionMode::Unattended)
            .unwrap();
        assert_eq!(handle.mode(), PermissionMode::Unattended);
        assert_eq!(
            Config::load().unwrap().mode,
            PermissionMode::AcceptEdits,
            "a posture chosen because this run has no human must not become the next \
             interactive start's posture"
        );

        handle.set_mode(&session, PermissionMode::Plan).unwrap();
        assert_eq!(
            Config::load().unwrap().mode,
            PermissionMode::Plan,
            "a posture the operator chose is still written down"
        );
    }

    #[tokio::test]
    async fn reload_skills_rescans_and_reports_the_new_count() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(Config {
            workspace_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        })
        .await
        .unwrap();
        let handle = runtime.handle();

        let skill_dir = dir.path().join("skills").join("alpha");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: desc\n---\nbody",
        )
        .unwrap();

        let before = handle.skill_count();
        let reloaded = handle.reload_skills();
        assert!(reloaded > before, "reloaded={reloaded} before={before}");
        assert!(handle.skill_list().iter().any(|s| s.name == "alpha"));
    }

    /// A provider that accepts the request and then says nothing — a turn against it stays in
    /// flight until something cancels it, which is exactly what the bot-control tests need.
    struct HangingProvider;

    impl Provider for HangingProvider {
        fn name(&self) -> &str {
            "hanging"
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn context_window(&self) -> Option<u64> {
            Some(8192)
        }

        fn stream(
            &self,
            _request: crate::provider::CompletionRequest,
        ) -> crate::provider::ProviderStream {
            Box::pin(futures_util::stream::pending::<
                std::result::Result<crate::provider::ProviderEvent, vikram_contracts::VikramError>,
            >())
        }
    }

    /// Wait until the bot's delegated session is actually mid-turn.
    async fn bot_turn_busy(handle: &RuntimeHandle, bot: &BotId) -> SessionId {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let agent = handle.inner.bots.get(bot).expect("bot is registered");
            if let Some(id) = agent
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                && let Some(session) = handle.inner.session(&id)
                && session.is_busy()
            {
                return id;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the delegated turn never started");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn stopping_a_bot_cancels_the_turn_it_is_actually_running() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime =
            Runtime::start_with_provider(config_for(dir.path()), Arc::new(HangingProvider))
                .await
                .unwrap();
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let bot = handle
            .bot_create("Stopbot", "tester", "stops things")
            .unwrap();
        handle
            .spawn_agent(bot.clone(), "watch the build".into(), parent.clone())
            .unwrap();
        let child = bot_turn_busy(&handle, &bot).await;
        let mut events = handle.events();

        // A second spawn while the first runs must be refused, not raced.
        assert!(
            handle
                .spawn_agent(bot.clone(), "again".into(), parent.clone())
                .is_err(),
            "one run per bot"
        );

        handle.control_bot(&bot, BotControl::Stop).unwrap();

        // `Stopped` is set synchronously by the control call; what proves the stop reached the
        // turn is the turn itself ending Cancelled.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut ended = None;
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok(event)) =
                tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await
            else {
                continue;
            };
            if let RuntimeEvent::TurnFinished { state, outcome, .. } = event {
                ended = Some((state, outcome));
                break;
            }
        }
        assert_eq!(
            ended,
            Some((
                crate::types::TurnState::Idle,
                crate::types::TurnOutcome::Cancelled
            )),
            "the in-flight turn observed the stop, and the session is idle afterwards"
        );
        let agent = handle.inner.bots.get(&bot).expect("bot is registered");
        assert_eq!(agent.state(), BotState::Stopped);
        // The reaped child may already be gone from the live set; if it is still there its turn
        // must not still be streaming.
        if let Some(session) = handle.inner.session(&child) {
            assert_ne!(session.turn(), crate::types::TurnState::Streaming);
        }
    }

    #[tokio::test]
    async fn a_delegated_session_is_closed_once_it_has_answered() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _provider) = named_runtime(dir.path(), "the audit is clean").await;
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let bot = handle
            .bot_create("Auditbot", "auditor", "audits things")
            .unwrap();
        handle
            .spawn_agent(bot.clone(), "audit the code".into(), parent)
            .unwrap();
        // `spawn_agent` records the child session synchronously; a fast turn may already be
        // done, so there is nothing to wait for but the reap itself.
        let child = {
            let agent = handle.inner.bots.get(&bot).expect("bot is registered");
            agent
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .expect("the delegated session is recorded")
        };

        // Wait for the delegated turn to finish and the child to be reaped.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if handle.inner.session(&child).is_none() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the delegated session was never reaped");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let store = vikram_store::Store::open(&database_path()).unwrap();
        let row = store.get_session(&child).unwrap().expect("row survives");
        assert_eq!(row.status, "closed", "closed, not deleted");
    }

    #[tokio::test]
    async fn a_declared_delegation_category_reaches_the_child_session_and_its_journal() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, _provider) = named_runtime(dir.path(), "done").await;
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let declared_bot = handle
            .bot_create("Categorized", "auditor", "audits things")
            .unwrap();
        handle
            .spawn_agent_with_category(
                declared_bot.clone(),
                "audit the code".into(),
                parent.clone(),
                Some("security".into()),
            )
            .unwrap();
        let plain_bot = handle
            .bot_create("Plain", "auditor", "audits things")
            .unwrap();
        handle
            .spawn_agent(plain_bot.clone(), "audit the code".into(), parent)
            .unwrap();

        let child_of = |bot: &BotId| {
            let agent = handle.inner.bots.get(bot).expect("bot is registered");
            agent
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .expect("the delegated session is recorded")
        };
        let declared_child = child_of(&declared_bot);
        let plain_child = child_of(&plain_bot);

        assert_eq!(
            handle
                .inner
                .session(&declared_child)
                .and_then(|s| s.declared_category())
                .as_deref(),
            Some("security")
        );
        assert_eq!(
            handle
                .inner
                .session(&plain_child)
                .and_then(|s| s.declared_category()),
            None,
            "an undeclared spawn stamps nothing"
        );

        // The durable half: the marker is a status record the journal replay can recover.
        let store = handle.inner.store.clone();
        let records = store.replay_messages(&declared_child).unwrap();
        assert!(records.iter().any(|record| {
            record.kind == RecordKind::Status
                && record
                    .payload
                    .get("delegation_category")
                    .and_then(|value| value.as_str())
                    == Some("security")
        }));
        let records = store.replay_messages(&plain_child).unwrap();
        assert!(!records.iter().any(|record| {
            record.kind == RecordKind::Status && record.payload.get("delegation_category").is_some()
        }));
    }

    #[test]
    fn hydrating_a_session_recovers_its_journaled_delegation_category() {
        let session = SessionRuntime::from_row(vikram_store::SessionRow {
            id: SessionId::generate(),
            title: "child".to_owned(),
            cwd: std::path::PathBuf::from("/tmp"),
            model: None,
            bot: None,
            created_ms: 0,
            updated_ms: 0,
            status: "active".to_owned(),
            project_id: None,
            title_source: "generic".to_owned(),
            title_status: "ready".to_owned(),
            parent_session: None,
            forked_from: None,
        });
        assert_eq!(session.declared_category(), None);
        let records = vec![vikram_contracts::JournalRecord {
            seq: 1,
            session: session.id.clone(),
            ts_ms: 0,
            kind: RecordKind::Status,
            effect: None,
            payload: serde_json::json!({"delegation_category": "coding"}),
        }];
        hydrate_transcript(&session, records);
        assert_eq!(session.declared_category().as_deref(), Some("coding"));
    }

    fn seeded_session(
        handle: &RuntimeHandle,
        text: &str,
    ) -> (SessionId, std::sync::Arc<crate::session::SessionRuntime>) {
        let id = handle.snapshot().sessions[0].id.clone();
        let session = handle.inner.session(&id).expect("session is live");
        session.push_message(vikram_contracts::Message::user(text), 1);
        (id, session)
    }

    fn remember_correction(handle: &RuntimeHandle, scope: &str, value: &str) {
        let engine = handle.evolution();
        engine
            .memory
            .remember(
                vikram_evolution::MemoryLayer::User,
                scope,
                &format!("correction-test-{}", value.len()),
                value,
                vikram_evolution::KnowledgeStatus::UserStated,
                0.9,
                None,
                "test",
            )
            .expect("evolution memory accepts the entry");
    }

    #[tokio::test]
    async fn retrieved_memory_surfaces_evolution_layered_memories() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (_id, session) = seeded_session(&handle, "check the deployment checklist again");
        remember_correction(&handle, "agent:main", "always run migrations before deploy");
        // A different agent's scope must never leak into this session's recall.
        remember_correction(&handle, "agent:other", "other agent secret note");

        let block = handle
            .inner
            .retrieved_memory_detailed(&session)
            .map(|(text, _)| text)
            .expect("the seeded correction produces a memory block");
        assert!(block.contains("always run migrations before deploy"));
        assert!(block.contains("[evolution]"));
        assert!(!block.contains("other agent secret note"));
    }

    #[tokio::test]
    async fn retrieved_memory_does_not_double_inject_a_correction_in_both_stores() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (id, session) = seeded_session(&handle, "check the deployment checklist again");
        let shared = "deployment checklist says run migrations first";
        handle
            .inner
            .memory
            .save("deploy-notes", shared, id.as_str())
            .expect("memory store accepts the entry");
        remember_correction(&handle, "agent:main", shared);

        let block = handle
            .inner
            .retrieved_memory_detailed(&session)
            .map(|(text, _)| text)
            .expect("the shared correction produces a memory block");
        assert_eq!(
            block.matches(shared).count(),
            1,
            "the same correction text must be injected once, not once per store"
        );
    }

    #[tokio::test]
    async fn retrieved_memory_respects_the_shared_memory_budget() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (_id, session) = seeded_session(&handle, "check the deployment checklist again");
        remember_correction(&handle, "agent:main", "always run migrations before deploy");
        handle
            .inner
            .config
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .memory_budget_tokens = 1;

        let block = handle
            .inner
            .retrieved_memory_detailed(&session)
            .map(|(text, _)| text);
        assert!(
            block
                .map(|b| !b.contains("always run migrations before deploy"))
                .unwrap_or(true),
            "a one-token budget cannot fit even the section header"
        );
    }

    #[tokio::test]
    async fn retrieved_memory_survives_the_in_memory_evolution_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // A directory where evolution.db belongs makes the durable open fail, so the
        // runtime falls back to an in-memory engine — recall must still be safe.
        std::fs::create_dir_all(dir.path().join("home").join("evolution.db")).unwrap();
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (_id, session) = seeded_session(&handle, "check the deployment checklist again");
        remember_correction(&handle, "agent:main", "always run migrations before deploy");

        let block = handle
            .inner
            .retrieved_memory_detailed(&session)
            .map(|(text, _)| text)
            .expect("the in-memory engine still answers recall");
        assert!(block.contains("always run migrations before deploy"));
    }

    #[tokio::test]
    async fn retrieved_memory_surfaces_known_relations_for_the_active_identity_only() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (_id, session) = seeded_session(&handle, "what should I get mom for her birthday");

        let store = vikram_store::Store::open(&database_path()).unwrap();
        let identity = store.get_active_identity().unwrap();
        let user = identity.user.expect("bootstrapped user");
        let profile = identity.profile.expect("bootstrapped profile");
        store
            .upsert_relation(&user, &profile, "person", "Mom", now_ms())
            .unwrap();
        store
            .upsert_relation(&user, &profile, "project", "Vikram CLI", now_ms())
            .unwrap();
        let mom = store
            .get_relation(&user, &profile, "person", "Mom")
            .unwrap()
            .expect("mom was saved");
        store
            .set_relation_fact(&mom.id, "allergic_to", "shellfish", 1.0, "told", now_ms())
            .unwrap();
        // A different user's relation must never reach this identity's recall.
        let other = store.create_user("mallory", now_ms()).unwrap();
        let other_profile = store
            .create_profile(&other.id, "default", now_ms())
            .unwrap();
        store
            .upsert_relation(&other.id, &other_profile.id, "person", "Eve", now_ms())
            .unwrap();

        let block = handle
            .inner
            .retrieved_memory_detailed(&session)
            .map(|(text, _)| text)
            .expect("known relations produce a memory block");
        assert!(block.contains("Mom"), "{block}");
        assert!(block.contains("Vikram CLI"), "{block}");
        assert!(block.contains("allergic_to: shellfish"), "{block}");
        assert!(!block.contains("Eve"), "{block}");
    }

    #[tokio::test]
    async fn a_committed_message_becomes_searchable_by_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let (id, _session) = seeded_session(&handle, "morning, what is on today");
        handle.inner.journal(
            &id,
            RecordKind::Message,
            serde_json::json!({
                "message": Message::user("the harbour crane is rated for four tonnes")
            }),
        );
        handle.inner.journal(
            &id,
            RecordKind::Status,
            serde_json::json!({"text": "harbour thinking"}),
        );

        let store = vikram_store::Store::open(&database_path()).unwrap();
        let hits = store
            .search_session_text_filtered("harbour", None, None, None, None, 0, 10)
            .unwrap();
        let found: Vec<String> = hits.iter().map(|(s, _)| s.to_string()).collect();
        assert_eq!(found, vec![id.to_string()], "{hits:?}");
        let status_hits = store
            .search_session_text_filtered("thinking", None, None, None, None, 0, 10)
            .unwrap();
        assert!(status_hits.is_empty(), "{status_hits:?}");
    }

    #[tokio::test]
    async fn a_fold_leaves_a_recap_that_outlives_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.snapshot().sessions[0].id.clone();
        let session = handle.inner.session(&id).expect("session is live");
        for i in 0..40_u64 {
            session.push_message(
                Message::user(format!(
                    "step {i}: rerun the harbour crane calibration and verify the load charts"
                )),
                i + 1,
            );
        }
        handle.compact_now(&id).expect("a long transcript folds");

        let key = format!("session recap {id}");
        let recap = handle
            .inner
            .memory
            .get(&key, "global")
            .unwrap()
            .expect("the fold is remembered outside the session");
        assert!(recap.contains("VIKRAM context summary"), "{recap}");
    }

    fn failing_experience(i: usize) -> vikram_evolution::Experience {
        vikram_evolution::Experience {
            id: String::new(),
            timestamp_ms: 0,
            agent_id: "main".to_owned(),
            project_id: None,
            task_category: "build".to_owned(),
            user_request: format!("failing request {i}"),
            outcome: vikram_evolution::ExperienceOutcome::Failure,
            tools_used: vec!["shell".to_owned()],
            errors: vec!["boom".to_owned()],
            corrections: Vec::new(),
            feedback: None,
            reusable: false,
            sensitivity: vikram_evolution::Sensitivity::Private,
            metadata: serde_json::json!({}),
        }
    }

    #[tokio::test]
    async fn a_refreshed_profile_shows_in_the_next_machine_line() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        // Boot spawns a self-check whose first tick fires immediately and whose pass
        // rewrites the profile row; saving a synthetic row before that refresh finishes
        // would have the pass overwrite it mid-test. Its store event is written after
        // the refresh, so seeing one means no other pass runs for an hour.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let events = handle
                .evolution()
                .store
                .list_events(Some("self-check"), 10)
                .unwrap_or_default();
            if events.iter().any(|e| e.kind == "self_check") {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the startup self-check never refreshed the profile row");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let first = handle
            .inner
            .machine_line()
            .expect("the probes can read this host");

        // Figures this host cannot produce, so the two lines cannot match by accident.
        let refreshed = vikram_evolution::mapek::HostProfile {
            cpus: 1,
            memory_total_bytes: 5 * 1024 * 1024 * 1024,
            disk_total_bytes: 9 * 1024 * 1024 * 1024,
            disk_free_bytes: 3 * 1024 * 1024 * 1024,
            failed_services: Some(7),
            default_route: false,
            captured_ms: 1_000,
        };
        handle
            .evolution()
            .mapek
            .store()
            .save_engine_record(
                "mapek.host",
                "profile",
                &serde_json::to_value(&refreshed).unwrap(),
            )
            .expect("the refreshed profile row is saved");

        let second = handle
            .inner
            .machine_line()
            .expect("the refreshed profile is readable");

        assert_ne!(
            second, first,
            "a refreshed profile must not read as the process-start one"
        );
        assert!(second.contains("1 CPUs"), "{second}");
        assert!(second.contains("7 failed services"), "{second}");
    }

    #[tokio::test]
    async fn self_check_reports_unverified_health_on_a_fresh_store() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        let report = handle
            .inner
            .run_self_check(true)
            .await
            .expect("a fresh store still answers the read-only probes");
        assert_eq!(report.status, vikram_evolution::HealthStatus::Unknown);
        assert!(
            report.opportunities.is_empty(),
            "no fabricated opportunities on an empty store"
        );
        assert!(
            report
                .opportunity_note
                .as_deref()
                .is_some_and(|n| n.contains("no improvement opportunities")),
            "the scan explains why the list is empty"
        );
    }

    #[tokio::test]
    async fn self_check_surfaces_recorded_failures_as_a_warn_notice() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        {
            let engine = handle.evolution();
            for i in 0..vikram_evolution::MIN_SAMPLE {
                engine
                    .experience
                    .record(failing_experience(i))
                    .expect("experience records");
            }
        }
        let mut events = handle.events();

        let report = handle
            .inner
            .run_self_check(true)
            .await
            .expect("recorded failures are still readable");
        assert_eq!(report.status, vikram_evolution::HealthStatus::Unhealthy);
        assert!(
            !report.opportunities.is_empty(),
            "failing 'build' experiences must produce an opportunity"
        );

        handle.inner.emit_self_check(report);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut warn = None;
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok(event)) =
                tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await
            else {
                continue;
            };
            if let RuntimeEvent::Notice { level, text } = event
                && level == NoticeLevel::Warn
                && text.contains("self-check")
            {
                warn = Some(text);
                break;
            }
        }
        assert!(
            warn.is_some(),
            "unhealthy findings must surface as a Warn notice"
        );
    }

    #[tokio::test]
    async fn self_check_tracks_an_execution_for_the_top_opportunity() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        {
            let engine = handle.evolution();
            for i in 0..vikram_evolution::MIN_SAMPLE {
                engine
                    .experience
                    .record(failing_experience(i))
                    .expect("experience records");
            }
        }

        let report = handle
            .inner
            .run_self_check(true)
            .await
            .expect("recorded failures are still readable");
        assert_eq!(report.improvement_executions, 1);
        assert!(!report.opportunities.is_empty());
        {
            let engine = handle.evolution();
            let history = engine.self_improvement.get_improvement_history();
            assert_eq!(history.len(), 1, "the scan tracked one execution");
            let execution = &history[0];
            assert!(
                report
                    .opportunities
                    .iter()
                    .any(|o| o.id == execution.opportunity_id),
                "the execution links back to a scanned opportunity"
            );
            assert_eq!(
                execution.status,
                vikram_evolution::ExecutionStatus::Completed
            );
            assert!(
                execution.steps.len() > 1,
                "an analysis report records the steps it actually ran"
            );
            assert!(
                execution.steps.iter().all(|s| s.output.is_some()),
                "every executed step carries the output its work produced"
            );
            assert!(
                execution
                    .outcome
                    .as_deref()
                    .unwrap_or_default()
                    .contains("no automated change applied"),
                "the record must not claim an automated change ran"
            );
        }

        // A second scan over the same evidence must not duplicate the record.
        let report = handle
            .inner
            .run_self_check(true)
            .await
            .expect("the check is repeatable");
        assert_eq!(report.improvement_executions, 0);
        assert_eq!(
            handle
                .evolution()
                .self_improvement
                .get_improvement_history()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn self_check_interval_fires_and_cannot_be_scheduled_twice() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start_with_self_check_interval(
            config_for(dir.path()),
            std::time::Duration::from_millis(15),
        )
        .await
        .unwrap();
        let handle = runtime.handle();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        while handle.inner.self_check_ticks.load(Ordering::SeqCst) < 3 {
            if tokio::time::Instant::now() >= deadline {
                panic!("the self-check interval never fired");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !handle
                .inner
                .spawn_self_check(std::time::Duration::from_millis(1)),
            "boot already scheduled the check; a second spawn must be refused"
        );

        // The durable trail proves a tick actually ran the store probes, not just the counter.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let events = handle
                .evolution()
                .store
                .list_events(Some("self-check"), 10)
                .unwrap_or_default();
            if events.iter().any(|e| e.kind == "self_check") {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("no self_check event reached the evolution store");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn shutdown_stops_the_self_check_loop() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start_with_self_check_interval(
            config_for(dir.path()),
            std::time::Duration::from_millis(10),
        )
        .await
        .unwrap();
        let handle = runtime.handle();

        wait_for_ticks(&handle, 1).await;
        runtime.shutdown();
        assert!(handle.inner.shutdown.load(Ordering::SeqCst));

        // A tick already in flight may finish, but the interval must never start another one.
        // Waiting before sampling keeps a tick that passed the flag check just before shutdown
        // from making the comparison race.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let stopped_at = handle.inner.self_check_ticks.load(Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            handle.inner.self_check_ticks.load(Ordering::SeqCst),
            stopped_at,
            "the self-check kept ticking after shutdown"
        );
    }

    #[tokio::test]
    async fn self_check_recovers_a_poisoned_evolution_lock() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();

        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = handle.evolution();
            panic!("poison the evolution lock on purpose");
        }))
        .is_err();
        assert!(poisoned, "the test must actually poison the mutex");

        let report = handle
            .inner
            .run_self_check(false)
            .await
            .expect("a poisoned lock is recovered, not a check failure");
        assert_eq!(report.status, vikram_evolution::HealthStatus::Unknown);
        assert!(report.opportunity_note.is_none(), "no scan was asked for");
    }

    fn mapek_cycle_count(handle: &RuntimeHandle) -> u64 {
        handle
            .evolution()
            .store
            .list_engine_records("mapek.state")
            .unwrap_or_default()
            .into_iter()
            .find(|(id, _)| id == "state")
            .and_then(|(_, payload)| payload.get("cycle_count").and_then(|v| v.as_u64()))
            .unwrap_or(0)
    }

    fn cycle_stamp(handle: &RuntimeHandle) -> Option<u64> {
        handle
            .evolution()
            .store
            .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
            .unwrap_or_default()
            .into_iter()
            .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
            .and_then(|(_, payload)| payload.get("last_run_ms").and_then(|v| v.as_u64()))
    }

    async fn wait_for_ticks(handle: &RuntimeHandle, ticks: u64) {
        // A tick now probes the host (routing table, a connect to the gateway, df, systemctl), so one
        // tick can take seconds. The deadline is generous on purpose: this asserts that ticks happen,
        // not how fast the host answers.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        while handle.inner.self_check_ticks.load(Ordering::SeqCst) < ticks {
            if tokio::time::Instant::now() >= deadline {
                panic!("the self-check interval never fired");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn scheduled_evolution_cycle_never_runs_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start_with_self_check_interval(
            config_for(dir.path()),
            std::time::Duration::from_millis(15),
        )
        .await
        .unwrap();
        let handle = runtime.handle();

        wait_for_ticks(&handle, 5).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(mapek_cycle_count(&handle), 0, "auto_cycle defaults off");
        assert!(cycle_stamp(&handle).is_none());
    }

    #[tokio::test]
    async fn scheduled_evolution_cycle_runs_once_per_interval() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let mut config = config_for(dir.path());
        config.evolution.auto_cycle = true;
        config.evolution.cycle_interval_hours = 24;
        let runtime =
            Runtime::start_with_self_check_interval(config, std::time::Duration::from_millis(15))
                .await
                .unwrap();
        let handle = runtime.handle();

        // The first tick has no stamp, so it is due; every later tick inside the
        // 24h interval must dedup against the durable record.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while mapek_cycle_count(&handle) == 0 {
            if tokio::time::Instant::now() >= deadline {
                panic!("the scheduled cycle never ran");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        wait_for_ticks(&handle, 6).await;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            mapek_cycle_count(&handle),
            1,
            "ticks inside the interval must not re-run the cycle"
        );
        assert!(cycle_stamp(&handle).is_some());
        {
            let engine = handle.evolution();
            let payload = engine
                .store
                .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
                .unwrap()
                .into_iter()
                .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
                .map(|(_, payload)| payload)
                .expect("the cycle stamp");
            assert!(
                payload.get("adaptations_run").is_some(),
                "the scheduled cycle records its self-adaptation pass"
            );
            assert!(
                payload
                    .get("self_model_version")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|v| v >= 1),
                "the scheduled cycle refreshes the persisted self-model"
            );
        }

        // Age the stamp past the interval: the next tick is due again, once.
        {
            let engine = handle.evolution();
            let stale = vikram_evolution::now_ms() - 25 * HOUR_MS;
            engine
                .store
                .save_engine_record(
                    EVOLUTION_CYCLE_NAMESPACE,
                    EVOLUTION_CYCLE_ID,
                    &serde_json::json!({ "last_run_ms": stale }),
                )
                .unwrap();
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while mapek_cycle_count(&handle) < 2 {
            if tokio::time::Instant::now() >= deadline {
                panic!("an elapsed interval never re-ran the cycle");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(mapek_cycle_count(&handle), 2);
    }

    #[tokio::test]
    async fn scheduled_cycle_benchmark_failures_do_not_fail_the_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let mut config = config_for(dir.path());
        config.evolution.auto_cycle = true;
        config.evolution.auto_benchmark = true;
        config.evolution.cycle_interval_hours = 0;
        let runtime =
            Runtime::start_with_self_check_interval(config, std::time::Duration::from_millis(15))
                .await
                .unwrap();
        let handle = runtime.handle();

        // A decodable benchmark record the engine did not load at boot: the run
        // fails inside `run_benchmark`, which must be counted, not fatal.
        {
            let engine = handle.evolution();
            let benchmark = vikram_evolution::EvaluationBenchmark {
                id: "bench-unknown".to_owned(),
                name: "unknown".to_owned(),
                description: "recorded after boot".to_owned(),
                task_type: "build".to_owned(),
                expected_metrics: vikram_evolution::PerformanceMetrics {
                    task_completion_rate: 0.0,
                    task_correctness: 0.0,
                    tool_success_rate: 0.0,
                    model_performance: 0.0,
                    agent_performance: 0.0,
                    execution_time_ms: 0,
                    token_consumption: 0,
                    resource_consumption: 0.0,
                    failure_rate: 0.0,
                    recovery_rate: 0.0,
                    regression_rate: 0.0,
                    user_corrections: 0,
                    skill_effectiveness: 0.0,
                },
                created_ms: 0,
            };
            engine
                .store
                .save_engine_record(
                    BENCHMARK_NAMESPACE,
                    "bench-unknown",
                    &serde_json::to_value(&benchmark).unwrap(),
                )
                .unwrap();
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let record = handle
                .evolution()
                .store
                .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
                .unwrap_or_default()
                .into_iter()
                .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
                .map(|(_, payload)| payload);
            if let Some(payload) = record
                && payload.get("benchmarks_failed").and_then(|v| v.as_u64()) == Some(1)
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the scheduled cycle never recorded its benchmark outcome");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // `interval_hours = 0` makes every tick due, so more than one cycle may have run;
        // the stamp itself proves at least one completed past its benchmarks.
        assert!(mapek_cycle_count(&handle) >= 1, "the cycle still completed");
    }

    #[tokio::test]
    async fn a_fork_replays_the_source_transcript_including_image_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.create_session(Some("with images".into())).unwrap();

        let message = Message {
            role: vikram_contracts::Role::User,
            blocks: vec![
                Block::Text {
                    text: "what is in this screenshot".into(),
                    trust: Trust::User,
                },
                Block::Image {
                    source: vikram_contracts::ImageSource::data("image/png", "aGVsbG8="),
                    trust: Trust::External,
                },
            ],
        };
        handle.inner.journal(
            &id,
            RecordKind::Message,
            serde_json::json!({"message": message}),
        );

        let fork = handle.fork_session(&id).unwrap();
        assert_ne!(fork, id);
        let live = handle.inner.session(&fork).expect("the fork is live");
        let messages = live.messages();
        assert_eq!(messages.len(), 1, "the fork replays the copied journal");
        assert!(
            matches!(messages[0].blocks[1], Block::Image { .. }),
            "image blocks survive the journal copy and replay"
        );

        // The copied journal keeps the source's seqs, so the fork's next append continues
        // after them instead of colliding.
        let appended = handle
            .inner
            .store
            .journal()
            .append(
                &vikram_contracts::NewRecord::new(
                    fork.clone(),
                    RecordKind::Message,
                    serde_json::json!({"message": message}),
                )
                .at(2),
            )
            .unwrap();
        assert!(
            matches!(appended, vikram_contracts::Appended::Written(2)),
            "the fork's journal re-sequences after the copied prefix"
        );
    }

    #[tokio::test]
    async fn a_fork_is_bound_to_the_same_shared_memory_scopes() {
        fn fnv1a(bytes: &[u8]) -> u64 {
            let mut h = 0xcbf29ce484222325u64;
            for b in bytes {
                h ^= *b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            h
        }
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.create_session(Some("scoped".into())).unwrap();
        let fork = handle.fork_session(&id).unwrap();

        // No project row is attached, so the workspace shelf is named by the cwd hash — the
        // same derivation `learning::project_memory_scope` uses.
        let cwd = handle
            .inner
            .session(&fork)
            .unwrap()
            .cwd()
            .to_string_lossy()
            .into_owned();
        let shelf =
            crate::memory::project_scope(&format!("ws-{:016x}", fnv1a(cwd.as_bytes()))).unwrap();
        handle
            .inner
            .memory
            .save("forknote", "a fact on the project shelf", &shelf)
            .unwrap();

        let terms = vec!["forknote".to_owned()];
        let hits = handle
            .inner
            .memory
            .recall_terms(&terms, &[fork.as_str().to_owned()], 8)
            .unwrap();
        assert!(
            hits.iter()
                .any(|(scope, key, _)| scope == &shelf && key == "forknote"),
            "the fork recalls the project shelf its source would resolve to"
        );

        let other = handle.create_session(Some("unrelated".into())).unwrap();
        assert!(
            handle
                .inner
                .memory
                .recall_terms(&terms, &[other.as_str().to_owned()], 8)
                .unwrap()
                .is_empty(),
            "an unbound session cannot see the shelf"
        );
    }

    #[tokio::test]
    async fn a_fork_does_not_inherit_the_source_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let id = handle.create_session(Some("edited".into())).unwrap();

        handle
            .inner
            .store
            .record_file_change(&vikram_store::FileChangeRow {
                id: "fc-1".into(),
                session: id.clone(),
                bot: None,
                path: dir.path().join("a.txt"),
                operation: "modify".into(),
                checksum_before: None,
                checksum_after: None,
                size: None,
                checkpoint_path: None,
                ts_ms: 1,
            })
            .unwrap();

        let fork = handle.fork_session(&id).unwrap();
        assert_eq!(
            handle.inner.store.list_file_changes(&fork).unwrap().len(),
            0,
            "file changes belong to the session that made them, not the fork"
        );
        assert_eq!(
            handle.inner.store.list_file_changes(&id).unwrap().len(),
            1,
            "the source keeps its own change log"
        );
    }
    /// The fold is the runtime rewriting its own history, so which author wrote it has to be
    /// observable: a model that answers becomes the summary body, and the live transcript is what
    /// the next request sees.
    #[tokio::test]
    async fn the_model_writes_the_fold_body() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (runtime, provider) = named_runtime(dir.path(), "SUMMARY-AUTHORED-BY-THE-MODEL").await;
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        let live = handle.inner.session(&id).expect("the session exists");
        let estimator = live.estimator();
        let budget = handle.inner.context_budget(&live, &[]);
        let policy = crate::compaction::CompactionPolicy::from_config(
            &handle
                .inner
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .context,
        );
        let transcript: Vec<Message> = (0..40)
            .map(|i| {
                Message::user(format!(
                    "step {i}: read crates/vikram-runtime/src/turn.rs and note how the loop \
                     assembles context before every provider call, because the fold has to keep \
                     the reason this mattered to the session that is still running"
                ))
            })
            .collect();

        let (folded, report) = handle
            .inner
            .fold_once_with_model(&id, &transcript, &estimator, &budget, &policy)
            .await
            .expect("the model answered, so the fold happened");
        let summary = folded.first().expect("a fold starts with its summary");
        assert!(
            summary
                .text_body()
                .contains("SUMMARY-AUTHORED-BY-THE-MODEL"),
            "the model wrote the body, got {:?}",
            summary.text_body()
        );
        assert!(
            !provider.asked().is_empty(),
            "the summarizer was actually asked"
        );
        assert_eq!(report.folded, transcript.len() - report.kept);
        assert!(
            handle.inner.session(&id).unwrap().messages().len() < transcript.len(),
            "the live transcript was replaced by the fold"
        );
    }

    #[test]
    fn an_mcp_call_or_a_hook_running_commit_reaches_the_operator_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(dir.path());
        let policy = builtin_policy(&config, dir.path(), PermissionMode::Ask, Vec::new());
        let requests = [
            PermissionRequest::new(
                ActionKind::Execute,
                "mcp.call",
                "remote.search",
                SideEffect::ExternalChange,
                Trust::Model,
            ),
            PermissionRequest::new(
                ActionKind::Execute,
                "mcp.call",
                "remote.drop",
                SideEffect::Destructive,
                Trust::Model,
            ),
            PermissionRequest::new(
                ActionKind::Execute,
                "git_commit",
                "git_commit all-files (git add -A)",
                SideEffect::Destructive,
                Trust::Model,
            ),
        ];
        for (req, needle) in [
            (&requests[0], "unverified"),
            (&requests[1], "unverified"),
            (&requests[2], "hook"),
        ] {
            match policy.evaluate(req) {
                Decision::RequireApproval { reason, .. } => assert!(
                    reason.contains(needle),
                    "`{}` must say why it asks ({needle}): {reason}",
                    req.verb
                ),
                other => panic!(
                    "`{}` on `{}` must ask, got {other:?}",
                    req.verb, req.resource
                ),
            }
        }

        // `bypass` is the operator deciding for themselves; it is the only posture that turns the
        // prompt into permission, so a remote hint never has to be believed.
        let mcp = &requests[0];
        let posture = Posture {
            workspace_root: Some(dir.path().to_str().unwrap()),
            listed: policy.has_allow(mcp),
        };
        assert_eq!(
            PermissionMode::Bypass.resolve(policy.evaluate(mcp), mcp, posture),
            Decision::Allow
        );

        // An explicit rule the operator wrote is the other way the call stops asking.
        let listed = builtin_policy(
            &config,
            dir.path(),
            PermissionMode::Ask,
            vec![Rule::allow_scoped(
                ActionKind::Execute,
                "mcp.call",
                ResourcePattern::Any,
            )],
        );
        assert!(matches!(listed.evaluate(mcp), Decision::Allow));
    }

    // ---- what boot reads ---------------------------------------------------------------

    /// A journal window that starts in the middle of a turn is not a transcript: it opens on a
    /// result whose call is not there, or on an answer whose question is gone. The window is cut
    /// back to the first message boundary instead.
    #[tokio::test]
    async fn the_boot_journal_window_starts_at_a_message_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let session = handle.snapshot().sessions[0].id.clone();
        for (line, role) in [
            ("first", Role::User),
            ("a1", Role::Assistant),
            ("second", Role::User),
            ("a2", Role::Assistant),
            ("third", Role::User),
            ("a3", Role::Assistant),
        ] {
            handle.inner.journal(
                &session,
                RecordKind::Message,
                serde_json::json!({"message": Message::text(role, line, Trust::Host)}),
            );
        }

        let whole = replay_boot_transcript(&handle.inner.store, &session, 6).unwrap();
        assert_eq!(
            whole.len(),
            6,
            "a journal that fits the window replays whole"
        );
        assert_eq!(whole[0].seq, 1);

        let window = replay_boot_transcript(&handle.inner.store, &session, 3).unwrap();
        assert_eq!(
            window.len(),
            2,
            "the window is cut to the last whole turn: {:?}",
            window.iter().map(|r| r.seq).collect::<Vec<_>>()
        );
        assert!(
            is_turn_opening(&window[0]),
            "the first record boot reads is the question, not an answer to one it cannot see"
        );

        let orphaned = replay_boot_transcript(&handle.inner.store, &session, 1).unwrap();
        assert_eq!(
            orphaned.len(),
            6,
            "a window with no boundary in it falls back to the whole journal rather than \
             replaying a suffix nothing can make sense of"
        );
    }

    /// Boot used to replay every session's whole journal in one pass, so a year of conversations
    /// was read on every launch. Only the most recently used sessions are live; the rest are still
    /// there and come back through `open_session`.
    #[tokio::test]
    async fn boot_replays_only_the_most_recently_used_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let mut created = Vec::new();
        for index in 0..(BOOT_SESSION_LIMIT + 2) {
            let id = handle
                .create_session(Some(format!("session {index}")))
                .unwrap();
            handle.submit(&id, format!("message {index}")).unwrap();
            created.push(id);
        }
        for id in &created {
            settle(&handle, id, 1).await;
        }
        drop(runtime);

        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let live: Vec<String> = handle
            .snapshot()
            .sessions
            .iter()
            .map(|session| session.id.to_string())
            .collect();
        assert_eq!(
            live.len(),
            BOOT_SESSION_LIMIT,
            "boot caps what it replays: {live:?}"
        );
        // Which session falls outside the window is a tie between sessions created in the same
        // millisecond, so the test asserts the property that matters — something was left out and
        // is still reachable — rather than naming the loser.
        let left_out = created
            .iter()
            .find(|id| !live.contains(&id.to_string()))
            .expect("the cap left more sessions than it loaded")
            .clone();
        assert!(
            handle.inner.store.get_session(&left_out).unwrap().is_some(),
            "the session boot did not replay is still on disk, not gone"
        );

        handle
            .open_session(&left_out)
            .expect("a session outside the boot window opens on demand");
        let reopened = handle
            .snapshot()
            .sessions
            .iter()
            .find(|session| session.id == left_out)
            .expect("the session is live again")
            .clone();
        assert!(
            reopened
                .messages
                .iter()
                .any(|message| message.text_body().starts_with("message ")),
            "opening it replays the transcript boot left on disk: {:?}",
            reopened
                .messages
                .iter()
                .map(Message::text_body)
                .collect::<Vec<_>>()
        );
    }

    /// How many provider requests carried the compaction summarizer instruction.
    fn summary_calls(provider: &NamingProvider) -> usize {
        provider
            .asked()
            .iter()
            .filter(|msgs| {
                msgs.iter()
                    .any(|m| m.text_body().contains("Summarise the conversation"))
            })
            .count()
    }

    #[tokio::test]
    async fn a_fold_speculated_at_turn_end_is_applied_by_the_next_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let mut config = config_for(dir.path());
        // A wide window keeps the tool-schema overhead from swallowing the usable budget, and an
        // absolute ceiling this small makes any modest transcript fold-worthy, so the test does
        // not have to grow a real budget's worth of messages.
        config.context_window = Some(200_000);
        config.context.auto_compact_limit = Some(200);
        let provider = NamingProvider::new("the speculated summary body");
        let runtime =
            Runtime::start_with_provider(config, Arc::clone(&provider) as Arc<dyn Provider>)
                .await
                .expect("runtime boots with the naming provider");
        let handle = runtime.handle();
        let id = handle.create_session(None).unwrap();
        let live = handle.inner.session(&id).unwrap();
        for i in 0..30 {
            live.push_message(
                Message::user(format!("filler message {i} with enough words to estimate")),
                now_ms(),
            );
        }

        // What `finish` does at the end of every turn.
        handle.inner.maybe_speculate_fold(&live);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let finished = handle
                .inner
                .warm_folds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .map(|handle| handle.is_finished())
                .unwrap_or(true);
            if finished {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the speculative fold never finished"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            summary_calls(&provider),
            1,
            "the speculation made exactly one summarizer round-trip"
        );

        // The next context build collects it: no second provider call, and the fold lands.
        let turn = TurnId::new("turn-after-speculation");
        let (transcript, _) = handle
            .inner
            .prepare_context_with_model(&live, &[], &turn)
            .await;
        assert!(
            transcript.len() < 30,
            "the transcript folded: {} messages remain",
            transcript.len()
        );
        assert!(crate::compaction::is_compaction_summary(&transcript[0]));
        assert!(
            transcript[0]
                .text_body()
                .contains("the speculated summary body"),
            "the warm fold carried the provider's own summary: {}",
            transcript[0].text_body()
        );
        assert!(
            handle
                .inner
                .warm_folds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .is_none(),
            "a consumed warm fold is never applied twice"
        );
        assert_eq!(
            summary_calls(&provider),
            1,
            "the apply path did not pay for a second summarizer call"
        );
    }
}
