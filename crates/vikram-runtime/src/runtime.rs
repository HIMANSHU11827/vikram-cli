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
    ActionKind, ApprovalId, Block, BotId, Decision, Message, PermissionMode, PermissionRequest,
    Posture, RecordKind, Role, SessionId, TurnId,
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

/// Patch only selected top-level keys in the user's global config file.
///
/// Runtime mutations (`mode`, `model`, provider endpoints) must not serialize the
/// whole in-memory [`Config`]: it also carries caller-supplied or project-layer
/// values such as `workspace_root`, which must not leak into the global file.
pub(crate) fn persist_global_config_update(
    apply: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<()> {
    let path = crate::config::config_path();
    if cfg!(test)
        && std::env::var_os("VIKRAM_HOME").is_none()
        && std::env::var_os("VIKRAM_ALLOW_REAL_HOME").is_none()
    {
        return Err(RuntimeError::Config {
            path,
            reason: "a test tried to write the real config; set VIKRAM_HOME to a temp dir \
                     (or VIKRAM_ALLOW_REAL_HOME=1 if that is genuinely intended)"
                .into(),
        });
    }
    let mut document = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| crate::config_jsonc::parse_jsonc(&raw).ok())
        .and_then(|value| match value {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    apply(&mut document);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| RuntimeError::Config {
            path: parent.to_path_buf(),
            reason: e.to_string(),
        })?;
    }
    let body = serde_json::to_string_pretty(&serde_json::Value::Object(document))
        .expect("config update is serializable");
    std::fs::write(&path, body).map_err(|e| RuntimeError::Config {
        path: path.clone(),
        reason: e.to_string(),
    })?;
    Ok(())
}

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
/// How long a computed skill-root fingerprint is memoized before the roots are
/// walked again. Staleness bound: a skill added, removed or edited within this
/// window is invisible to the catalogue until the first check after it
/// expires, so it appears on a later provider round (at most ~30s later;
/// turns are multi-second, and the walk this avoids is a full stat sweep of
/// every skill root that otherwise lands whole on one round per window) —
/// the pre-existing catalogue cache already tolerates mtime-granularity
/// misses of the same kind.
const SKILL_FINGERPRINT_TTL: std::time::Duration = std::time::Duration::from_secs(30);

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

#[cfg(test)]
#[allow(
    clippy::await_holding_lock,
    reason = "isolated_home guards process-global env vars; releasing it at an await would let a concurrent test repoint VIKRAM_HOME mid-run"
)]
mod skill_fingerprint_ttl_tests {
    use super::*;
    use crate::config::Config;

    /// `VIKRAM_HOME` is process-global, so a test that points the home at a
    /// temporary directory holds the shared guard for its whole body (the
    /// same helper `runtime::tests` uses).
    fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
        guard
    }

    #[tokio::test]
    async fn a_skill_added_within_the_ttl_waits_for_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = Config {
            model: "test-model".into(),
            workspace_root: Some(workspace),
            ..Config::default()
        };
        let runtime = Runtime::start(config).await.unwrap();
        let inner = Arc::clone(&runtime.handle().inner);

        let t0 = std::time::Instant::now();
        let first = inner.skill_catalog_at(None, t0);
        assert!(first.changed, "the first call discovers the catalogue");

        // A skill appears under a project root after the check.
        let skill_dir = inner.workspace_root.join("skills").join("beta");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: beta\ndescription: Beta skill\n---\n# beta\nBody.\n",
        )
        .unwrap();

        // Within the TTL the memoized fingerprint stands: same catalogue, no
        // rediscovery, and the new skill is not in it yet.
        let within = inner.skill_catalog_at(
            None,
            t0 + SKILL_FINGERPRINT_TTL - std::time::Duration::from_secs(1),
        );
        assert!(!within.changed);
        assert_eq!(within.fingerprint, first.fingerprint);
        assert!(Arc::ptr_eq(&within.registry, &first.registry));
        assert!(
            !within.registry.list().iter().any(|s| s.name == "beta"),
            "a skill added within the TTL is not advertised yet"
        );

        // After the TTL the roots are walked again and the catalogue reflects
        // the change.
        let after = inner.skill_catalog_at(
            None,
            t0 + SKILL_FINGERPRINT_TTL + std::time::Duration::from_secs(1),
        );
        assert!(after.changed);
        assert_ne!(after.fingerprint, first.fingerprint);
        assert!(!Arc::ptr_eq(&after.registry, &first.registry));
        assert!(
            after.registry.list().iter().any(|s| s.name == "beta"),
            "a later round sees the skill added during the previous TTL window"
        );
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
    /// Memoized [`RuntimeInner::session_root`] resolutions, keyed by session. A resolution is
    /// two store reads plus `is_dir` stats, and the turn loop asks for the root per provider
    /// round and per tool call, so the value is resolved once and reused until
    /// [`RuntimeInner::sync_session_root`] — the turn-start refresh — drops it. Cleared
    /// wholesale past the same bound the sibling turn caches use, so it cannot grow over a
    /// long-lived process; a clear only costs one re-resolution per live session.
    pub session_roots: Mutex<HashMap<SessionId, PathBuf>>,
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
    /// The last skill-root fingerprint and when it was computed, memoized for
    /// [`SKILL_FINGERPRINT_TTL`] so provider steps do not re-walk every root on
    /// every call only to learn the catalogue cache is still valid.
    pub skill_fingerprint_memo: std::sync::Mutex<Option<SkillFingerprintMemo>>,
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

/// One memoized skill-root fingerprint, keyed by the workspace and persona it
/// was computed for: a different persona walks different roots, so a memo for
/// one can never answer for another.
pub(crate) struct SkillFingerprintMemo {
    workspace_root: PathBuf,
    persona: Option<(String, vikram_skills::PersonaKind)>,
    fingerprint: u64,
    checked_at: std::time::Instant,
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

/// How a replayed transcript ended, judged on the repaired tail the model will see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResumeTail {
    Completed,
    InterruptedPrompt,
    InterruptedTurn,
}

impl ResumeTail {
    fn as_str(self) -> &'static str {
        match self {
            ResumeTail::Completed => "completed",
            ResumeTail::InterruptedPrompt => "interrupted_prompt",
            ResumeTail::InterruptedTurn => "interrupted_turn",
        }
    }
}

const INTERRUPTED_TURN_CONTINUATION: &str = "Previous turn was interrupted mid-work; its last \
    tool results are above. Continue the task, but confirm before repeating any side-effecting \
    (non-idempotent) step — one may already have completed before the interruption.";

/// Classify the tail of an already-repaired transcript. Repair happens before this sees the
/// messages on both resume paths: the store's `recover_interrupted_session` journals a synthetic
/// result per orphaned call, and `replay_transcript` appends the same synthetic result for a
/// call the journal never answered, so either way an orphaned call arrives here as a trailing
/// tool result rather than a dangling call.
fn classify_resume_tail(messages: &[Message]) -> ResumeTail {
    let Some(last) = messages.last() else {
        return ResumeTail::Completed;
    };
    if last
        .blocks
        .iter()
        .any(|block| matches!(block, Block::ToolResult { .. }))
    {
        return ResumeTail::InterruptedTurn;
    }
    if last.role == Role::User {
        return ResumeTail::InterruptedPrompt;
    }
    ResumeTail::Completed
}

/// Journal and surface one resume classification. The turn continuation itself is pushed by
/// [`hydrate_transcript`]; a prompt gets only the notice, never a fabricated user message.
fn apply_resume_tail(
    inner: &RuntimeInner,
    session: &SessionRuntime,
    tail: ResumeTail,
    already_recorded: bool,
) {
    if already_recorded {
        return;
    }
    let text = match tail {
        ResumeTail::Completed => return,
        ResumeTail::InterruptedPrompt => format!(
            "session {} was interrupted before its last prompt was answered; send it again to \
             continue",
            session.id
        ),
        ResumeTail::InterruptedTurn => format!(
            "session {} was interrupted mid-turn; its last tool results are in the transcript \
             with a note to confirm before repeating side-effecting steps",
            session.id
        ),
    };
    inner.journal(
        &session.id,
        RecordKind::Status,
        serde_json::json!({"kind": tail.as_str(), "source": "resume_hydrate"}),
    );
    inner.emit(RuntimeEvent::Notice {
        level: NoticeLevel::Warn,
        text,
    });
}

/// Put a stored session's transcript back on its runtime, receipts included.
///
/// Journal replay restores the conversation without re-applying any effect: the journal is a
/// record, not a queue. The turn durations ride along because a receipt outlives the process that
/// measured it and the journal is the only place that outlives the process.
///
/// Returns the repaired tail's classification and whether that same classification is already
/// journaled after the last message-bearing record, so a restart that changes nothing does not
/// journal it again. An interrupted turn gains the continuation note in the live transcript
/// only — never as a journaled message — mirroring the ephemeral instruction pattern the turn
/// loop uses for its nudges.
fn hydrate_transcript(
    session: &SessionRuntime,
    records: Vec<vikram_contracts::JournalRecord>,
    home: &std::path::Path,
) -> (ResumeTail, bool) {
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
        return (ResumeTail::Completed, false);
    }
    let prior_tail_kind = records
        .iter()
        .rposition(|record| {
            matches!(
                record.kind,
                RecordKind::Message | RecordKind::ToolCall | RecordKind::ToolResult
            )
        })
        .and_then(|at| {
            records[at + 1..].iter().find_map(|record| {
                if record.kind != RecordKind::Status {
                    return None;
                }
                record
                    .payload
                    .get("kind")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            })
        });
    // The latest resume checkpoint rides finish records (Status, or Cancellation
    // for a cancelled turn); it is applied after the replay below knows the
    // transcript length it must be checked against.
    let checkpoint = records.iter().rev().find_map(|record| {
        if record.kind != RecordKind::Status && record.kind != RecordKind::Cancellation {
            return None;
        }
        record.payload.get("session_checkpoint").cloned()
    });
    let (messages, durations) = crate::compaction::replay_transcript_with_spill(
        records
            .into_iter()
            .map(|record| (record.seq, record.ts_ms, record.kind, record.payload)),
        &session.spill(home),
    );
    let tail = classify_resume_tail(&messages);
    *session.messages.lock().unwrap_or_else(|e| {
        eprintln!("vikram: runtime messages lock mutex poisoned; recovering");
        e.into_inner()
    }) = messages;
    *session.turn_times.lock().unwrap_or_else(|e| {
        eprintln!("vikram: runtime turn times lock mutex poisoned; recovering");
        e.into_inner()
    }) = durations;
    if let Some(checkpoint) = &checkpoint {
        // Applies only when the replayed transcript is at least as long as the
        // anchor counted; a fold-shortened replay keeps today's defaults.
        session.apply_session_checkpoint(checkpoint, session.message_count());
    }
    if tail == ResumeTail::InterruptedTurn {
        let mut guard = session.messages.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime messages lock mutex poisoned; recovering");
            e.into_inner()
        });
        let already_noted = guard.last().is_some_and(|message| {
            message.role == Role::System && message.text_body() == INTERRUPTED_TURN_CONTINUATION
        });
        if !already_noted {
            guard.push(Message::system(INTERRUPTED_TURN_CONTINUATION));
        }
    }
    (tail, prior_tail_kind.as_deref() == Some(tail.as_str()))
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
        crate::session::SessionRuntime::message_count(self)
    }
}

impl MemoryNudgeSession for std::sync::Arc<crate::session::SessionRuntime> {
    fn message_count(&self, _inner: &RuntimeInner) -> usize {
        crate::session::SessionRuntime::message_count(self)
    }
}

impl MemoryNudgeSession for vikram_contracts::SessionId {
    fn message_count(&self, inner: &RuntimeInner) -> usize {
        inner
            .session(self)
            .map(|s| crate::session::SessionRuntime::message_count(&s))
            .unwrap_or(0)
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
        self.skill_catalog_at(persona, std::time::Instant::now())
    }

    /// [`Self::skill_catalog`] at an explicit instant, so the fingerprint
    /// memo's TTL is testable without sleeping. Within
    /// [`SKILL_FINGERPRINT_TTL`] of the last check for this workspace and
    /// persona the memoized fingerprint stands and the roots are not walked;
    /// the catalogue cache below then hits exactly as it did when the walk
    /// ran every call.
    pub(crate) fn skill_catalog_at(
        &self,
        persona: Option<(&str, vikram_skills::PersonaKind)>,
        now: std::time::Instant,
    ) -> crate::skills::SkillCatalog {
        let home = crate::config::vikram_home();
        let key = persona.map(|(slug, kind)| (slug.to_owned(), kind));
        let persona_ref = key.as_ref().map(|(slug, kind)| (slug.as_str(), *kind));
        let fingerprint = {
            let memo = self.skill_fingerprint_memo.lock().unwrap_or_else(|e| {
                eprintln!("vikram: skill fingerprint memo lock mutex poisoned; recovering");
                e.into_inner()
            });
            match memo.as_ref() {
                Some(memo)
                    if memo.workspace_root == self.workspace_root
                        && memo.persona == key
                        && now
                            .checked_duration_since(memo.checked_at)
                            .is_some_and(|age| age < SKILL_FINGERPRINT_TTL) =>
                {
                    memo.fingerprint
                }
                _ => {
                    drop(memo);
                    let fingerprint = vikram_skills::discovery::fingerprint_for_workspace(
                        &self.workspace_root,
                        &home,
                        persona_ref,
                    );
                    let mut memo = self.skill_fingerprint_memo.lock().unwrap_or_else(|e| {
                        eprintln!("vikram: skill fingerprint memo lock mutex poisoned; recovering");
                        e.into_inner()
                    });
                    *memo = Some(SkillFingerprintMemo {
                        workspace_root: self.workspace_root.clone(),
                        persona: key.clone(),
                        fingerprint,
                        checked_at: now,
                    });
                    fingerprint
                }
            }
        };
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
    // Retained for callers that have not priced the transcript themselves; the turn
    // loop uses the with-estimates entry point below.
    #[allow(dead_code)]
    pub async fn prepare_context_with_model(
        self: &Arc<Self>,
        session: &Arc<SessionRuntime>,
        prefix: &[Message],
        turn: &TurnId,
    ) -> (Vec<Message>, crate::context_engine::ContextBudget) {
        let estimator = session.estimator();
        let estimates: Vec<u64> = session.transcript_estimates(&estimator);
        // The plain entry point has no use for prepare's unchanged flag, so it stops here.
        let (transcript, budget, _unchanged) = self
            .prepare_context_with_model_with_estimates(session, prefix, turn, &estimates)
            .await;
        (transcript, budget)
    }

    /// [`Self::prepare_context_with_model`] from per-message transcript estimates the
    /// caller already computed this round (`estimates[i]` is the estimate for the
    /// `session.messages()[i]` it priced, with the session's own estimator — the same
    /// estimator `context_plan` resolves inside, so the figures are identical). The
    /// per-round turn loop passes its estimates here so the compaction decision, the
    /// pre-compact hook payload and the prune entry check do not each re-price the
    /// transcript. A slice whose length does not match the transcript read here is
    /// not trusted and falls back to estimating from that transcript; once a fold (or
    /// a prune) rewrites the transcript, the pre-fold figures are dropped and the
    /// rewritten transcript is priced again — folds are rare, so that recompute is
    /// confined to fold rounds.
    ///
    /// The third return value is `unchanged`: true exactly when the returned transcript is
    /// the one read on entry — no fold was spliced in and no prune digest was applied. A
    /// caller that priced that transcript on entry can then reuse its figures for the
    /// returned transcript instead of pricing it a second time.
    pub async fn prepare_context_with_model_with_estimates(
        self: &Arc<Self>,
        session: &Arc<SessionRuntime>,
        prefix: &[Message],
        turn: &TurnId,
        estimates: &[u64],
    ) -> (Vec<Message>, crate::context_engine::ContextBudget, bool) {
        use crate::compaction::should_compact_with_estimates;

        let (estimator, budget, policy) = self.context_plan(session, prefix);
        let mut transcript = session.messages();
        // Only figures aligned with the transcript just read may be reused; anything
        // else (a stale or foreign slice) falls back to pricing `transcript` itself.
        let mut transcript_estimates: Option<&[u64]> =
            (estimates.len() == transcript.len()).then_some(estimates);
        let mut folded_applied = false;
        let mut microcompacted_applied = false;

        let auto_compact = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .auto_compact;

        if auto_compact {
            // Clearing old tool results is free next to a summarizer round-trip, so it runs at a
            // lower mark than the fold and often keeps the session under the fold trigger
            // outright. A session below the mark keeps every result it ever received.
            if crate::compaction::should_microcompact_with_estimates(
                &estimator,
                &transcript,
                transcript_estimates.unwrap_or(&[]),
                &budget,
                crate::compaction::MICROCOMPACT_TRIGGER,
            ) && let Some((compacted, cleared)) = crate::compaction::microcompact_with_spill(
                &transcript,
                crate::compaction::MICROCOMPACT_KEEP_RESULTS,
                &session.spill(self.workspace.home()),
            ) {
                let before = match transcript_estimates {
                    Some(estimates) => estimates.iter().sum::<u64>(),
                    None => estimator.estimate_messages(&transcript),
                };
                let saved = before.saturating_sub(estimator.estimate_messages(&compacted));
                session.replace_messages(compacted.clone(), now_ms());
                self.emit(RuntimeEvent::ContextPruned {
                    session: session.id.clone(),
                    replaced: cleared,
                    saved_tokens: saved,
                });
                transcript = compacted;
                // Cleared rows were rewritten in place, so the caller's figures no longer
                // price the transcript that goes to the fold check below.
                transcript_estimates = None;
                microcompacted_applied = true;
            }

            if should_compact_with_estimates(
                &estimator,
                &transcript,
                transcript_estimates.unwrap_or(&[]),
                &budget,
                &policy,
            ) {
                let pre_compact = self
                    .point_hook(
                        session,
                        turn,
                        crate::hooks::HookPoint::PreCompact,
                        serde_json::json!({
                            "trigger": "auto",
                            "messages": transcript.len(),
                            // The pre-fold total: `estimate_messages` is a pure sum of the
                            // per-message estimates, so the caller's figures (when aligned)
                            // give the identical number without re-pricing the transcript.
                            "estimated_tokens": match transcript_estimates {
                                Some(estimates) => estimates.iter().sum::<u64>(),
                                None => estimator.estimate_messages(&transcript),
                            },
                        }),
                    )
                    .await;
                if let Some(denied) = &pre_compact.effect.deny {
                    self.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: format!("auto-compact vetoed by plugin: {denied}"),
                    });
                    let (transcript, pruned_applied) = self.prune_tail(
                        session,
                        transcript,
                        &estimator,
                        &budget,
                        &policy,
                        transcript_estimates,
                    );
                    return (
                        transcript,
                        budget,
                        !microcompacted_applied && !pruned_applied,
                    );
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
                        .fold_once_with_model(
                            &session.id,
                            &transcript,
                            &estimator,
                            &budget,
                            &policy,
                        )
                        .await
                    {
                        Some((folded, report)) => {
                            folded_report = Some(report);
                            folded_now = true;
                            transcript = folded;
                        }
                        None => {
                            if let Some((folded, report)) = self.fold_once(
                                &session.id,
                                &transcript,
                                &estimator,
                                &budget,
                                &policy,
                            ) {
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
                    // The transcript was rewritten by the fold, so the pre-fold figures no
                    // longer price it; downstream pricing recomputes from the folded
                    // transcript instead (fold rounds are rare).
                    transcript_estimates = None;
                }
                folded_applied = folded_now;
            }
        }

        let (transcript, pruned_applied) = self.prune_tail(
            session,
            transcript,
            &estimator,
            &budget,
            &policy,
            transcript_estimates,
        );
        (
            transcript,
            budget,
            !folded_applied && !microcompacted_applied && !pruned_applied,
        )
    }

    /// Digest oversized tool results in the tail, and complain loudly when compaction is off and
    /// the transcript is over budget. Folding happens before this: this is the cheaper second move.
    /// Returns the transcript and whether a prune digest was applied to it.
    fn prune_tail(
        &self,
        session: &Arc<SessionRuntime>,
        mut transcript: Vec<Message>,
        estimator: &crate::context_engine::TokenEstimator,
        budget: &crate::context_engine::ContextBudget,
        policy: &crate::compaction::CompactionPolicy,
        estimates: Option<&[u64]>,
    ) -> (Vec<Message>, bool) {
        use crate::compaction::{
            prune_transcript_with_estimates_and_spill, prune_transcript_with_spill,
        };

        let usable = budget.usable_input();
        // Defensive alignment, mirroring `active_context_tokens_with_estimates`: a
        // slice that does not price this exact transcript is dropped, not trusted.
        let mut estimates = estimates.filter(|estimates| estimates.len() == transcript.len());
        let mut pruned_applied = false;

        if transcript.len() > policy.keep_recent
            && let Some((pruned, replaced)) = match estimates {
                Some(estimates) => prune_transcript_with_estimates_and_spill(
                    estimator,
                    budget,
                    &transcript,
                    estimates,
                    policy.tool_output_ceiling,
                    &session.spill(self.workspace.home()),
                ),
                None => prune_transcript_with_spill(
                    estimator,
                    budget,
                    &transcript,
                    policy.tool_output_ceiling,
                    &session.spill(self.workspace.home()),
                ),
            }
        {
            let before = match estimates {
                Some(estimates) => estimates.iter().sum::<u64>(),
                None => estimator.estimate_messages(&transcript),
            };
            let saved = before.saturating_sub(estimator.estimate_messages(&pruned));
            session.replace_messages(pruned.clone(), now_ms());
            self.emit(RuntimeEvent::ContextPruned {
                session: session.id.clone(),
                replaced,
                saved_tokens: saved,
            });
            transcript = pruned;
            pruned_applied = true;
            // Digests rewrote some messages in place (same length, new pricing), so
            // the entry figures no longer price the transcript below.
            estimates = None;
        }

        if !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .auto_compact
            && usable > 0
        {
            let used = match estimates {
                Some(estimates) => crate::compaction::active_context_tokens_with_estimates(
                    estimator,
                    &transcript,
                    estimates,
                    budget,
                ),
                None => crate::compaction::active_context_tokens(estimator, &transcript, budget),
            };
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

        (transcript, pruned_applied)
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
        // The live configured model, not the provider object's boot-time name:
        // a provider built under an older config would otherwise summarise with
        // a model the endpoint dropped long after the switch (a mid-turn 400).
        let model = self.model();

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
        // Re-attach bounded slices of the folded span's most recent files, in memory
        // only: a new fold replaces any previous attachment, and an empty build clears it.
        let base = self.session_root(session);
        let attachment = crate::session::PostFoldAttachment::build(&report.recent_files, &base)
            .or_else(|| {
                let cwd = live.cwd();
                if cwd != base {
                    crate::session::PostFoldAttachment::build(&report.recent_files, &cwd)
                } else {
                    None
                }
            });
        live.set_post_fold(attachment);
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
        // Live configured model, as in `fold_once_with_model` — never the
        // provider object's boot-time snapshot.
        let model = self.model();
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
    /// The recap lands on the owning user's shelf (`user:<id>` — the shared shelf the
    /// `memory_scopes` binding grants this session, resolved from the binding first and then
    /// the active identity, mirroring `learning::shared_memory_scopes`), falling back to this
    /// session's own scope when no user can be resolved. Never `global`: every session recalls
    /// `global`, so a recap there would leak one user's session summary into every other
    /// user's context. The project shelf is not used either — it is shared by workspace
    /// regardless of user, so it could reintroduce the same cross-user leak.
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
        let scope = self
            .memory
            .session_scopes(session.as_str())
            .ok()
            .and_then(|(user, _project)| user)
            .or_else(|| {
                self.store
                    .get_active_identity()
                    .ok()
                    .and_then(|identity| identity.user)
                    .and_then(|id| crate::memory::user_scope(id.as_str()))
            })
            .unwrap_or_else(|| session.as_str().to_owned());
        if let Err(err) = self
            .memory
            .save_with_embedding(&key, &value, &scope, 0.6, None)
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
            .max_by_key(|s| crate::session::SessionRuntime::message_count(s))?;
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
    /// neither falls back to the runtime's boot root.
    ///
    /// The resolution — two store reads plus `is_dir` stats — is memoized per session (see
    /// `session_roots`), because the turn loop asks for the root on every provider round and
    /// tool call. The memo is dropped by [`Self::sync_session_root`], which the turn loop runs
    /// before a turn's first provider step specifically so a `project select` from another
    /// process (the CLI's `vikram project select` writes the same store from a separate
    /// process; `WorkspaceManager` holds no reference back to this runtime, so that boundary
    /// is the only invalidation point there is) takes effect without a restart. The root
    /// therefore cannot move mid-turn, and a select made between turns is honoured from the
    /// next turn on.
    pub fn session_root(&self, session: &SessionId) -> PathBuf {
        {
            let memo = self.session_roots.lock().unwrap_or_else(|e| {
                eprintln!("vikram: session roots lock mutex poisoned; recovering");
                e.into_inner()
            });
            if let Some(root) = memo.get(session) {
                return root.clone();
            }
        }
        let root = self.resolve_session_root(session);
        let mut memo = self.session_roots.lock().unwrap_or_else(|e| {
            eprintln!("vikram: session roots lock mutex poisoned; recovering");
            e.into_inner()
        });
        if memo.len() >= 64 {
            memo.clear();
        }
        memo.insert(session.clone(), root.clone());
        root
    }

    /// Drop one session's memoized root, so the next [`Self::session_root`] re-reads the store.
    /// Called by [`Self::sync_session_root`] and when a session leaves the live set.
    pub(crate) fn forget_session_root(&self, session: &SessionId) {
        self.session_roots
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: session roots lock mutex poisoned; recovering");
                e.into_inner()
            })
            .remove(session);
    }

    /// The uncached resolution behind [`Self::session_root`]: the durable project binding
    /// first, then the stored cwd, then the live session's cwd, then the boot root — each
    /// candidate only while it still names a directory.
    fn resolve_session_root(&self, session: &SessionId) -> PathBuf {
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
    /// a directory the session no longer works in. It is also the refresh point for the
    /// `session_roots` memo: run before a turn's first provider step, it drops the memoized
    /// root so the resolution below re-reads the store — the one boundary at which a select
    /// made by another process becomes visible.
    pub fn sync_session_root(&self, session: &SessionId) {
        self.forget_session_root(session);
        let root = self.session_root(session);
        if let Some(live) = self.session(session)
            && live.cwd() != root
        {
            live.set_cwd(&root, now_ms());
        }
    }

    /// A context that can reach this session's spool, so `output.read` resolves the handles the
    /// digests in this transcript advertise and nothing else. It also carries the live runtime:
    /// a session-bound context is never a direct CLI call, and the paths built straight from this
    /// constructor (a declared verify check) judge through it instead of a fallback. The
    /// session-less [`Self::tool_context`] stays runtime-free.
    pub fn tool_context_for(self: &Arc<Self>, session: &SessionId) -> ToolContext {
        let mut context = self.tool_context();
        context.runtime = Some(Arc::clone(self));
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
    /// The framing follows `outcome`: a completed child is a delegation result, any other outcome
    /// is labelled incomplete at the head of the same message, so a partial text is never handed
    /// over dressed as a finished answer.
    /// `self: &Arc<Self>` because the `agent_lifecycle` stage's context holds the runtime as
    /// an `Arc`; the turn loop already calls through one.
    pub fn deliver_delegation(
        self: &Arc<Self>,
        parent: &SessionId,
        child: &SessionRuntime,
        outcome: crate::types::TurnOutcome,
    ) {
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
                let title = child.title();
                let mut text = if outcome.is_complete() {
                    format!("[VIKRAM delegation result] {title} said:\n{answer}")
                } else {
                    format!(
                        "[VIKRAM delegation incomplete] {title} did not complete ({}): {}. Any \
                         text below is partial and must not be treated as a finished result:\n{answer}",
                        outcome.as_str(),
                        outcome.note().unwrap_or("the turn did not complete")
                    )
                };
                if let Some(plan) = crate::tools::plan_for(parent) {
                    let total = plan.steps.len();
                    if total > 0 {
                        let done = plan
                            .steps
                            .iter()
                            .filter(|step| step.status == crate::tools::PlanStatus::Done)
                            .count();
                        text.push_str(&format!("\n\nparent plan: {done}/{total} steps done"));
                    }
                }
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
                let announcement = if outcome.is_complete() {
                    format!("{title} answered")
                } else {
                    format!("{title} did not complete ({})", outcome.as_str())
                };
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Info,
                    text: announcement.clone(),
                });
                self.emit_activity(
                    parent,
                    crate::types::ActivityKind::Delegated,
                    announcement,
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
            self.forget_session_root(&child.id);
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
        let spill = crate::spill::Spill::for_session(self.workspace.home(), session);
        match spill.write(call_id, &content) {
            Some(handle) => {
                let preview = digest_spooled_output(&content, ceiling, &handle);
                // Freeze the first preview verbatim: later digests/replays at other
                // ceilings reuse it instead of re-cutting (cache-stable resume).
                let _ = spill.record_decision(call_id, &preview, Some(&handle), Some(ceiling));
                preview
            }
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

    /// The delegated workers as interface rows — the `workers` field of
    /// [`Self::snapshot`], without cloning any session transcript to get it.
    pub fn worker_snapshots(&self) -> Vec<crate::types::WorkerSnapshot> {
        self.workers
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
            .collect()
    }

    /// The pending approvals as interface rows — the `approvals` field of
    /// [`Self::snapshot`], without cloning any session transcript to get it.
    pub fn approvals(&self) -> Vec<ApprovalPrompt> {
        self.approvals
            .lock()
            .expect("approvals lock")
            .values()
            .map(|p| p.prompt.clone())
            .collect()
    }

    /// How many sessions are live right now, without cloning any transcript
    /// the way [`Self::snapshot`] does to count them.
    pub fn session_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime sessions lock mutex poisoned; recovering");
                e.into_inner()
            })
            .len()
    }

    /// The workspace root the runtime confines tools to — the
    /// `workspace_root` field of [`Self::snapshot`].
    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root.clone()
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
            workers: self.worker_snapshots(),
            approvals: self.approvals(),
            skills: {
                let persona = self.active_persona_skills();
                self.skill_catalog(persona.as_ref().map(|(slug, kind)| (slug.as_str(), *kind)))
                    .registry
                    .skills()
                    .into_iter()
                    .map(|s| s.name)
                    .collect()
            },
            workspace_root: self.workspace_root(),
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
            session_roots: Mutex::new(HashMap::new()),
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
            skill_fingerprint_memo: Mutex::new(None),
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
            let (resume_tail, resume_recorded) =
                hydrate_transcript(&session, records, inner.workspace.home());
            apply_resume_tail(&inner, &session, resume_tail, resume_recorded);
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

    /// The runtime's meters, without cloning every live session's transcript
    /// the way [`Self::snapshot`] does to reach them.
    pub fn metrics(&self) -> Metrics {
        self.inner.metrics()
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
        // A posture the operator picked is a standing choice, not a per-turn one. Patch only the
        // `mode` key: re-saving a whole merged config would write project-layer or
        // caller-supplied values (such as `workspace_root`) into the global file, and
        // re-reading it would undo a live model choice.
        persist_global_config_update(|doc| {
            doc.insert(
                "mode".to_owned(),
                serde_json::to_value(mode).expect("permission mode serializes"),
            );
        })?;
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
        self.submit_message_with_model(session, Message::user(text), None)
    }

    /// Submit one turn pinned to `model` for that turn alone. Unlike [`Self::set_model`] this
    /// moves nothing standing: the runtime's live model, the session's stored model and the
    /// saved config all stay, and the next submit picks its model as it always did. The turn's
    /// usage and finish record still name the pin, because they name the model that served it.
    /// A pin queued behind a running turn rides the queue with its text.
    pub fn submit_with_model(
        &self,
        session: &SessionId,
        text: String,
        model: Option<String>,
    ) -> Result<()> {
        self.submit_message_with_model(session, Message::user(text), model)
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
        self.submit_message_with_model(session, message, None)
    }

    /// [`Self::submit_message`] with a model pinned to this one turn; see [`Self::submit_with_model`].
    pub fn submit_message_with_model(
        &self,
        session: &SessionId,
        message: Message,
        model: Option<String>,
    ) -> Result<()> {
        let model = model.map(|model| model.trim().to_owned());
        if matches!(&model, Some(model) if model.is_empty()) {
            return Err(RuntimeError::InvalidState(
                "a model name cannot be empty".into(),
            ));
        }
        let Some(session) = self.inner.session(session) else {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        };
        if session.is_busy() {
            if message.images().next().is_some() {
                return Err(RuntimeError::InvalidState(
                    "images cannot be queued behind a running turn; wait for it to finish".into(),
                ));
            }
            let Some(depth) = session.enqueue_with_model(message.text_body(), model) else {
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
        crate::turn::spawn_turn(Arc::clone(&self.inner), session, message, None, model);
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
        persist_global_config_update(|doc| {
            doc.insert("model".to_owned(), serde_json::Value::String(model.clone()));
        })?;
        // Keep the in-process config copy in step with the file just written, so
        // readers of `inner.config` (title model, served-list base, pricing) see
        // the switch now instead of at some later reload.
        *self.inner.config.write().unwrap_or_else(|e| e.into_inner()) = config.clone();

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
        let kind = if provider.trim().is_empty() {
            "openai".to_owned()
        } else {
            provider.trim().to_owned()
        };
        // An empty key variable is the keyless-local sentinel, honest only for the
        // openai-compatible kind: Ollama, LM Studio and friends take no bearer token, while
        // the anthropic kind cannot be built without one.
        if api_key_env.is_empty() && kind != "openai" {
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
        config.provider = kind.clone();
        // Activating an endpoint is also adding it: the switch is kept in the providers
        // list (materializing a legacy single-provider file on this first provider edit),
        // so `/models` keeps reading this endpoint's models after the next switch away.
        // The model in force is deliberately not touched — `/provider` activates,
        // `/models` chooses.
        config.upsert_provider(crate::config::ConfiguredProvider {
            name: crate::providers::display_name(&kind, &base_url),
            provider: kind.clone(),
            base_url: base_url.clone(),
            api_key_env: api_key_env.clone(),
            // Empty keeps any default the listed entry already carries; activation must
            // not overwrite one endpoint's suggestion with another endpoint's model.
            model: String::new(),
            context_window: None,
        });
        persist_global_config_update(|doc| {
            // Reload below re-reads the global file. Persist the model in force so
            // switching endpoints cannot drop a model that was only held in memory
            // (for example one supplied by the boot config rather than the file).
            doc.insert(
                "model".to_owned(),
                serde_json::Value::String(config.model.clone()),
            );
            doc.insert(
                "base_url".to_owned(),
                serde_json::Value::String(config.base_url.clone()),
            );
            doc.insert(
                "api_key_env".to_owned(),
                serde_json::Value::String(config.api_key_env.clone()),
            );
            doc.insert(
                "provider".to_owned(),
                serde_json::Value::String(config.provider.clone()),
            );
            doc.insert(
                "providers".to_owned(),
                serde_json::to_value(&config.providers).expect("providers serialize"),
            );
        })?;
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

    /// Add a provider to the configured list, without activating it and without touching
    /// the model in force. `/provider`'s catalogue rows land here; `/models` then reads
    /// this endpoint's models alongside every other added provider's, and choosing one of
    /// them is what switches.
    pub fn add_provider(&self, provider: crate::config::ConfiguredProvider) -> Result<()> {
        let mut config = self.config();
        config.upsert_provider(provider);
        persist_global_config_update(|doc| {
            doc.insert(
                "model".to_owned(),
                serde_json::Value::String(config.model.clone()),
            );
            doc.insert(
                "providers".to_owned(),
                serde_json::to_value(&config.providers).expect("providers serialize"),
            );
        })?;
        self.reload_config()
    }

    /// Remove a provider from the configured list. Refuses the active provider (see
    /// [`crate::config::Config::remove_provider`]) so the listing can never claim an
    /// endpoint is gone while the process still runs on it.
    pub fn remove_provider(&self, name: &str) -> Result<()> {
        let mut config = self.config();
        match config.remove_provider(name) {
            Ok(true) => {
                persist_global_config_update(|doc| {
                    doc.insert(
                        "model".to_owned(),
                        serde_json::Value::String(config.model.clone()),
                    );
                    doc.insert(
                        "providers".to_owned(),
                        serde_json::to_value(&config.providers).expect("providers serialize"),
                    );
                })?;
                self.reload_config()
            }
            Ok(false) => Err(RuntimeError::InvalidState(format!(
                "no configured provider `{name}`"
            ))),
            Err(error) => Err(RuntimeError::InvalidState(error)),
        }
    }

    /// Choose a model on another provider: switch the endpoint and the model together.
    ///
    /// This is `/models`' selection path. The endpoint triple is upserted into the
    /// providers list and made active, then the choice goes through [`Self::set_model`]
    /// so the session row, the journal and the persisted config move the same way a
    /// same-endpoint switch moves them. One gap `set_model` cannot see: it skips the
    /// provider rebuild when the live provider already carries this model name — right
    /// within one endpoint, wrong across two that happen to share a name. When the
    /// endpoint changed, the provider is rebuilt from the switched config here regardless,
    /// and a rebuild that cannot start (no key yet) drops the stale slot rather than
    /// leaving the old endpoint answering under the new name.
    pub fn set_model_with_provider(
        &self,
        session: &SessionId,
        provider: crate::config::ConfiguredProvider,
        model: String,
    ) -> Result<()> {
        let model = model.trim().to_owned();
        if model.is_empty() {
            return Err(RuntimeError::InvalidState(
                "a model name cannot be empty".into(),
            ));
        }
        if self.inner.session(session).is_none() {
            return Err(RuntimeError::SessionNotFound(session.clone()));
        }
        let provider = provider.normalized();
        if provider.base_url.is_empty() {
            return Err(RuntimeError::InvalidState(
                "a provider without an endpoint cannot serve a model".into(),
            ));
        }
        let before = self.config();
        let endpoint_changed = before.provider != provider.provider
            || before.base_url.trim_end_matches('/') != provider.base_url
            || before.api_key_env != provider.api_key_env;
        let rebuild_by_model = {
            let slot = self
                .inner
                .provider
                .read()
                .unwrap_or_else(|e| e.into_inner());
            match slot.as_ref() {
                None => true,
                Some(live) => live.model() != model,
            }
        };

        let mut config = before.clone();
        config.activate_provider(&provider);
        if endpoint_changed {
            config.upsert_provider(provider.clone());
        }
        config.model = model.clone();
        persist_global_config_update(|doc| {
            doc.insert(
                "base_url".to_owned(),
                serde_json::Value::String(config.base_url.clone()),
            );
            doc.insert(
                "api_key_env".to_owned(),
                serde_json::Value::String(config.api_key_env.clone()),
            );
            doc.insert(
                "provider".to_owned(),
                serde_json::Value::String(config.provider.clone()),
            );
            doc.insert(
                "model".to_owned(),
                serde_json::Value::String(config.model.clone()),
            );
            doc.insert(
                "providers".to_owned(),
                serde_json::to_value(&config.providers).expect("providers serialize"),
            );
        })?;
        *self.inner.config.write().unwrap_or_else(|e| e.into_inner()) = config;

        self.set_model(session, model.clone())?;

        if endpoint_changed && !rebuild_by_model {
            let current = self.config();
            let built = crate::provider::for_config(&current);
            let mut slot = self.inner.provider.write().unwrap_or_else(|e| {
                eprintln!("vikram: runtime provider lock rwlock poisoned; recovering");
                e.into_inner()
            });
            match built {
                Ok(Some(live)) => {
                    *slot = Some(live);
                    self.inner.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Info,
                        text: format!("provider connected for `{model}`; turns can start now"),
                    });
                }
                _ => {
                    *slot = None;
                    self.inner.emit(RuntimeEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: format!(
                            "model set to `{model}` on {}; no provider could start there yet",
                            provider.name
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Read every configured provider's model list and fold them into one aggregate.
    ///
    /// Providers are asked in parallel; each answer — models or its own failure — arrives
    /// as its tagged row of the single [`RuntimeEvent::ModelsListed`] the surfaces already
    /// handle, so one endpoint refusing never blanks the others. A successful listing is
    /// cached per provider for two minutes (the same trust window `served_models` gives
    /// the active endpoint's list); failures are not cached, so reopening `/models`
    /// retries the provider that could not answer.
    pub fn refresh_models_all(&self) {
        let providers = self.config().configured_providers();
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            const TTL: std::time::Duration = std::time::Duration::from_secs(120);
            type ListingCache = std::sync::Mutex<
                std::collections::HashMap<String, (std::time::Instant, Vec<String>)>,
            >;
            static CACHE: std::sync::OnceLock<ListingCache> = std::sync::OnceLock::new();
            let cache =
                CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));

            let listings = futures_util::future::join_all(providers.iter().map(|provider| {
                let cache_key = format!(
                    "{}\u{1e}{}\u{1e}{}",
                    provider.provider, provider.base_url, provider.api_key_env
                );
                let cached = cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&cache_key)
                    .filter(|(fetched, _)| fetched.elapsed() < TTL)
                    .map(|(_, models)| models.clone());
                async move {
                    if let Some(models) = cached {
                        return (provider.clone(), Ok(models));
                    }
                    let listing_base = if provider.provider == "anthropic" {
                        format!("{}/v1", provider.base_url)
                    } else {
                        provider.base_url.clone()
                    };
                    let keyless =
                        provider.api_key_env.trim().is_empty() && provider.provider != "anthropic";
                    let result = if provider.base_url.trim().is_empty() {
                        Err("no endpoint is configured (`base_url`)".to_owned())
                    } else {
                        match crate::config::Config::key_for_env(&provider.api_key_env)
                            .or_else(|| keyless.then(String::new))
                        {
                            None => Err(format!(
                                "no key found: `${}` is empty",
                                provider.api_key_env
                            )),
                            Some(key) => {
                                let mut attempt = 0u32;
                                loop {
                                    match crate::openai::list_models(&listing_base, &key).await {
                                        Err(err)
                                            if attempt == 0
                                                && err.starts_with("could not reach") =>
                                        {
                                            attempt += 1;
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                400,
                                            ))
                                            .await;
                                        }
                                        outcome => break outcome,
                                    }
                                }
                            }
                        }
                    };
                    if let Ok(models) = &result {
                        cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(cache_key, (std::time::Instant::now(), models.clone()));
                    }
                    (provider.clone(), result)
                }
            }))
            .await;
            let listings: Vec<crate::providers::ProviderModelListing> = listings
                .into_iter()
                .map(
                    |(provider, result)| crate::providers::ProviderModelListing {
                        provider,
                        result,
                    },
                )
                .collect();
            let models = crate::providers::aggregate_model_listings(&listings);
            inner.emit(RuntimeEvent::ModelsListed {
                models,
                error: None,
            });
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
            // No "steered" notice here: the instruction is only pending, not yet seen by the
            // model. The turn emits the notice when it actually injects the steer at a safe
            // point, and the session publish already puts the waiting row on screen.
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
                session.replace_steer(text);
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
        self.inner.forget_session_root(&session.id);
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
        self.inner.forget_session_root(session);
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
        let (resume_tail, resume_recorded) =
            hydrate_transcript(&live, records, self.inner.workspace.home());
        apply_resume_tail(&self.inner, &live, resume_tail, resume_recorded);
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
        // A fork replays the source's journal, so it takes the live continuation note for a
        // mid-turn tail but journals no classification of its own: the source's resume already
        // recorded it, and the copied journal's next append must continue its seqs.
        let _ = hydrate_transcript(&live, records, self.inner.workspace.home());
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
        // Structured acceptance evidence, the same shape a worker brief carries:
        // the parent's unfinished plan steps as acceptance criteria and its
        // declared verify command, when either exists. Bounded per step/step count.
        let mut structured = String::new();
        if let Some(plan) = crate::tools::plan_for(&parent.id) {
            let unfinished: Vec<String> = plan
                .steps
                .iter()
                .filter(|step| step.status != crate::tools::PlanStatus::Done)
                .take(10)
                .map(|step| step.text.chars().take(200).collect())
                .collect();
            if !unfinished.is_empty() {
                structured.push_str("\n\nAcceptance criteria (parent plan, unfinished steps):");
                for step in &unfinished {
                    structured.push_str(&format!("\n- {step}"));
                }
            }
        }
        if let Some(verify) = parent.verify_command().filter(|v| !v.trim().is_empty()) {
            structured.push_str(&format!(
                "\n\nVerify command: {}",
                verify.chars().take(300).collect::<String>()
            ));
        }
        let brief = match (brief, structured.is_empty()) {
            (Some(brief), false) => Some(format!("{brief}{structured}")),
            (Some(brief), true) => Some(brief),
            (None, false) => Some(format!("[VIKRAM delegation brief]{structured}")),
            (None, true) => None,
        };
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
            None,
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

    /// The delegated workers as interface rows, without cloning any session
    /// transcript the way [`Self::snapshot`] does to reach them.
    pub fn worker_snapshots(&self) -> Vec<crate::types::WorkerSnapshot> {
        self.inner.worker_snapshots()
    }

    /// The pending approvals alone — the `approvals` field of
    /// [`Self::snapshot`], without cloning any session transcript.
    pub fn approvals(&self) -> Vec<ApprovalPrompt> {
        self.inner.approvals()
    }

    /// How many sessions are live right now, without cloning any transcript.
    pub fn session_count(&self) -> usize {
        self.inner.session_count()
    }

    /// The workspace root the runtime confines tools to — the
    /// `workspace_root` field of [`Self::snapshot`].
    pub fn workspace_root(&self) -> PathBuf {
        self.inner.workspace_root()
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
        // Cancelling live turns is Drop's alone, not `begin_shutdown`'s: that flag is the soft
        // half of shutdown (it only stops the self-check), and `RuntimeHandle::shutdown` layers
        // the session cancels on top of it when shutdown is the caller's intent. Drop mirrors
        // those cancels — without the status events — because a dropped runtime's turns would
        // otherwise keep running as zombies holding `Arc<RuntimeInner>` (a tool parked in
        // `spawn_blocking` settles its turn as cancelled at the next dispatch poll instead of
        // outliving the runtime that owned it). Every lock taken here already recovers from
        // poisoning (`session_list`, `BotManager::list`, `cancel_handle`) and `cancel()` is an
        // atomic store, so this cannot panic while unwinding. `RuntimeHandle` deliberately has
        // no `Drop`: it is cloned freely, and losing one clone must not cancel anyone's turn.
        for session in self.handle.inner.session_list() {
            session.cancel_handle().cancel();
        }
        for agent in self.handle.inner.bots.list() {
            agent.cancel_handle().cancel();
        }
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

mod memory_recall;
#[cfg(test)]
#[allow(
    clippy::await_holding_lock,
    reason = "isolated_home guards process-global env vars; releasing it at an await would let a concurrent test repoint VIKRAM_HOME mid-run"
)]
mod tests;

#[cfg(test)]
mod direct_accessor_tests {
    use super::*;

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn direct_accessors_report_pending_approvals_sessions_and_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let runtime = Runtime::start(crate::config::Config {
            model: "test-model".into(),
            workspace_root: Some(dir.path().to_path_buf()),
            ..crate::config::Config::default()
        })
        .await
        .unwrap();
        let handle = runtime.handle();

        assert!(handle.approvals().is_empty());
        assert_eq!(handle.session_count(), 1);
        assert_eq!(handle.workspace_root(), handle.inner.workspace_root());
        assert_eq!(
            handle.workspace_root(),
            handle.snapshot().workspace_root,
            "the direct accessor carries the snapshot's own field"
        );

        let prompt = ApprovalPrompt {
            approval: ApprovalId::new("apr_direct"),
            session: SessionId::new("ses_direct"),
            verb: "fs.write".into(),
            resource: "notes.md".into(),
            reason: "test".into(),
            amendment: None,
            preview: None,
        };
        let (respond, _receiver) = oneshot::channel();
        handle
            .inner
            .approvals
            .lock()
            .expect("approvals lock")
            .insert(
                prompt.approval.clone(),
                PendingApproval {
                    prompt: prompt.clone(),
                    respond,
                },
            );

        assert_eq!(
            handle.approvals(),
            vec![prompt],
            "only the pending approval is reported"
        );
        assert_eq!(handle.approvals(), handle.snapshot().approvals);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn set_model_with_provider_switches_endpoint_and_model_together() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let runtime = Runtime::start(crate::config::Config {
            model: "test-model".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key_env: "OPENAI_API_KEY".into(),
            workspace_root: Some(dir.path().to_path_buf()),
            ..crate::config::Config::default()
        })
        .await
        .unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("switch probe".into())).unwrap();

        handle
            .set_model_with_provider(
                &session,
                crate::config::ConfiguredProvider {
                    name: "NVIDIA NIM".to_owned(),
                    provider: "openai".to_owned(),
                    base_url: "https://integrate.api.nvidia.com/v1".to_owned(),
                    api_key_env: "NVIDIA_API_KEY".to_owned(),
                    model: "z-ai/glm-5.3-flash".to_owned(),
                    context_window: None,
                },
                "nvidia/nemotron-3.5-super-vl-120b-a12b".into(),
            )
            .unwrap();

        assert_eq!(
            handle.inner.model(),
            "nvidia/nemotron-3.5-super-vl-120b-a12b"
        );
        let live = handle.config();
        assert_eq!(live.base_url, "https://integrate.api.nvidia.com/v1");
        assert_eq!(live.api_key_env, "NVIDIA_API_KEY");
        assert_eq!(live.provider, "openai");
        assert_eq!(live.model, "nvidia/nemotron-3.5-super-vl-120b-a12b");
        assert!(
            live.providers
                .iter()
                .any(|entry| entry.name == "NVIDIA NIM"),
            "the switched-to provider stays configured: {:?}",
            live.providers
        );
        let saved = crate::config::Config::load().unwrap();
        assert_eq!(saved.base_url, live.base_url);
        assert_eq!(saved.model, live.model);
        assert_eq!(saved.providers, live.providers);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn global_config_writes_patch_only_changed_keys() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::lock_security_env();
        let home = dir.path().join("home");
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
        std::fs::create_dir_all(&home).unwrap();
        let config_path = home.join("config.json");
        std::fs::write(&config_path, r#"{"fallback_model":"keep-me"}"#).unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let runtime = Runtime::start(crate::config::Config {
            model: "test-model".into(),
            workspace_root: Some(workspace),
            ..crate::config::Config::default()
        })
        .await
        .unwrap();
        let handle = runtime.handle();
        let session = handle.create_session(Some("persist probe".into())).unwrap();

        handle.set_mode(&session, PermissionMode::Plan).unwrap();
        handle.set_model(&session, "test-model-2".into()).unwrap();

        let document: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(
            document.get("fallback_model"),
            Some(&serde_json::json!("keep-me")),
            "unrelated keys in the global config survive runtime mutations"
        );
        assert_eq!(
            document.get("model"),
            Some(&serde_json::json!("test-model-2"))
        );
        assert!(document.get("mode").is_some(), "mode is persisted");
        assert!(
            document.get("workspace_root").is_none(),
            "a caller-supplied workspace root must not leak into the global config"
        );
    }
}
