//! Durable state.
//!
//! Two tables carry the runtime: `journal` is the append-only execution substrate, and `sessions`
//! / `bots` are the metadata an interface lists. Journal appends and their idempotency marker are
//! written in one transaction, which is what makes crash recovery safe.

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use vikram_contracts::error::{Result as ContractResult, VikramError};
use vikram_contracts::{
    Appended, AssignmentId, BotId, ContractDecl, EffectId, EntityId, HiveId, HiveMessageId,
    JournalRecord, JournalSink, NewRecord, ProfileId, ProjectId, RecordKind, RelationId, SessionId,
    TicketEventId, TicketId, TicketMessageId, UserId,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("corrupt data: {0}")]
    Parse(String),
    #[error("contract: {0}")]
    Vikram(#[from] VikramError),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: SessionId,
    pub title: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub bot: Option<BotId>,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// `active` or `archived`. Archived sessions are kept, hidden from default listings.
    pub status: String,
    /// Optional project association. `None` means a session workspace is used.
    pub project_id: Option<ProjectId>,
    /// Who owns the title: `generic` (still the placeholder), `auto` (derived from the
    /// conversation) or `manual` (the operator named it). A `manual` title is never overwritten.
    pub title_source: String,
    /// `pending` until a title has been derived, `ready` once it has, `failed` when derivation was
    /// tried and refused — the last two stop the runtime from re-asking on every message.
    pub title_status: String,
    /// The session this one was forked from, when it is a fork. `None` for an original session.
    /// This is the parent link `fork_session` writes; `duplicate_session` keeps the source's
    /// own parent so a copy of a fork stays in the same lineage.
    #[serde(default)]
    pub parent_session: Option<SessionId>,
    /// `fork` when this session was created by `fork_session`, empty otherwise. Kept separate
    /// from `parent_session` so the lineage column stays purely about delegation.
    #[serde(default)]
    pub forked_from: Option<SessionId>,
}

/// `title_source` values.
pub const TITLE_GENERIC: &str = "generic";
pub const TITLE_AUTO: &str = "auto";
pub const TITLE_MANUAL: &str = "manual";

/// `title_status` values.
pub const TITLE_PENDING: &str = "pending";
pub const TITLE_READY: &str = "ready";
pub const TITLE_FAILED: &str = "failed";

/// The fixed title a presence session is created with. It is operator-visible in session
/// listings and never auto-derived: `title_source` stays `manual`, and the `presence_sessions`
/// row — not the title — is what marks the session as the designated presence conversation.
pub const PRESENCE_SESSION_TITLE: &str = "Presence";

/// The projection every session read uses. Appending a column here keeps the six `SELECT` sites
/// and [`map_session_row`] in step; the positional reader below depends on this exact order.
const SESSION_COLS: &str = "id, title, cwd, model, bot_id, created_ms, updated_ms, status, \
                            project_id, title_source, title_status, parent_session, forked_from";

/// How a session's conversation is exported. `Json` is the machine-readable transcript;
/// `Markdown` is the human-readable one. Both are pure views over the journal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    #[default]
    Json,
    Markdown,
}

impl ExportFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "json" => Some(Self::Json),
            "markdown" | "md" => Some(Self::Markdown),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Markdown => "markdown",
        }
    }
}

/// One `presence_sessions` row: which identity scope a presence session belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceBinding {
    pub user: Option<UserId>,
    pub profile: Option<ProfileId>,
    pub session: SessionId,
    pub created_ms: u64,
}

/// What a crash left behind: a session whose journal ends in the middle of something.
/// `pending_calls` are tool calls the journal recorded but never answered — the call was
/// issued and its result never arrived, which is exactly what a crash between the two
/// journal appends looks like.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedSession {
    /// The session that did not finish cleanly.
    pub id: SessionId,
    /// Tool calls journalled without a matching result, in journal order.
    pub pending_calls: Vec<vikram_contracts::ToolCallId>,
    /// `tool_preview` belongs to the first pending call; `None` when there is none.
    pub tool_preview: Option<String>,
    /// The sequence number of the last record the journal holds for this session.
    pub last_seq: u64,
    /// Time of the last record, in milliseconds since the epoch.
    pub last_ts_ms: u64,
}

/// The shape of one exported session in JSON: the metadata row plus the journal it replays to.
/// `PartialEq` only — `JournalRecord` carries a JSON payload, so this type has no `Eq`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionExport {
    /// The stored session row.
    pub session: SessionRow,
    /// The journal in sequence order; replaying it rebuilds the transcript.
    pub journal: Vec<JournalRecord>,
    /// The usage ledger for the session, or empty when nothing has been accounted yet.
    #[serde(default)]
    pub usage: Vec<UsageRow>,
    /// Wall-clock time the export was produced.
    pub exported_ms: u64,
}

/// A project directory Vikram manages. `path` is the real location; internal projects live under
/// `projects/`, external projects keep their original path and are never copied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRow {
    pub id: ProjectId,
    pub name: String,
    pub path: PathBuf,
    /// `active` while the directory exists, `missing` when it moved away.
    pub status: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// A person, project, place, organisation or pet with a standing relationship to the user.
/// `kind` is free text so a profile can extend the vocabulary without a migration; `closeness`
/// belongs to the caller and is only clamped here so ordering stays meaningful.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationRow {
    pub id: RelationId,
    pub user: UserId,
    pub profile: ProfileId,
    pub kind: String,
    pub name: String,
    pub aliases: Vec<String>,
    /// -100 (adversarial) to 100 (immediate family); 0 when nothing is known.
    pub closeness: i32,
    pub notes: String,
    pub last_seen_ms: Option<u64>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// One durable assertion about a relation. `source` records how it was learned, so context
/// assembly can prefer what the user said over what Vikram inferred.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RelationFactRow {
    pub relation: RelationId,
    pub key: String,
    pub value: String,
    pub confidence: f64,
    pub source: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

fn relation_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RelationRow> {
    let aliases: String = r.get(5)?;
    Ok(RelationRow {
        id: RelationId::new(r.get::<_, String>(0)?),
        user: UserId::new(r.get::<_, String>(1)?),
        profile: ProfileId::new(r.get::<_, String>(2)?),
        kind: r.get(3)?,
        name: r.get(4)?,
        aliases: serde_json::from_str(&aliases).unwrap_or_default(),
        closeness: r.get::<_, i64>(6)? as i32,
        notes: r.get(7)?,
        last_seen_ms: r.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        created_ms: r.get::<_, i64>(9)? as u64,
        updated_ms: r.get::<_, i64>(10)? as u64,
    })
}

/// Normalize a tag list into the stored form: every entry may itself be comma-separated, and the
/// result is trimmed, lowercased, empties dropped and duplicates removed in first-seen order.
fn normalize_session_tags(tags: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tags.iter()
        .flat_map(|tag| tag.split(','))
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty() && seen.insert(tag.clone()))
        .collect()
}

/// Read the comma-separated `sessions.tags` column back as a normalized list.
fn split_session_tags(raw: &str) -> Vec<String> {
    normalize_session_tags(&[raw.to_owned()])
}

fn humanize_age(now_ms: u64, then_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(then_ms) / 1000;
    match seconds {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86_399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

/// The working-directory mode a session runs in: its own lazily created workspace, or a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWorkspaceRow {
    pub session: SessionId,
    /// `session` or `project`.
    pub mode: String,
    /// Lazily created workspace root for `session` mode.
    pub workspace_path: Option<PathBuf>,
    pub project_id: Option<ProjectId>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// A file a session or agent produced or registered. The path is the source of truth; the row only
/// indexes it so a gallery can list it without copying data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRow {
    pub id: String,
    pub session: SessionId,
    pub project_id: Option<ProjectId>,
    pub bot: Option<BotId>,
    pub name: String,
    pub path: PathBuf,
    /// `source` | `image` | `pdf` | `document` | `data` | `other`.
    pub kind: String,
    pub mime: Option<String>,
    pub size: u64,
    pub checksum: Option<String>,
    /// Message or tool call this file came from, when known.
    pub source: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// One artifact that no longer matches the filesystem: the path vanished, or its size changed
/// since the row was recorded. `reason` is operator-readable and names the mismatch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactIssue {
    pub artifact_id: String,
    pub path: PathBuf,
    pub reason: String,
}

/// One tracked filesystem change made during a session, with an optional checkpoint to restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeRow {
    pub id: String,
    pub session: SessionId,
    pub bot: Option<BotId>,
    pub path: PathBuf,
    /// `create` | `modify` | `delete`.
    pub operation: String,
    pub checksum_before: Option<String>,
    pub checksum_after: Option<String>,
    pub size: Option<u64>,
    /// Managed copy of the original content for recovery, when a checkpoint was taken.
    pub checkpoint_path: Option<PathBuf>,
    pub ts_ms: u64,
}

/// One accounting entry: what a single provider exchange cost. `measured` distinguishes a figure
/// the provider actually reported from one the estimator produced, so the ledger never presents an
/// estimate as a bill. `id` is assigned by SQLite and is `0` before the row is stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    pub id: i64,
    pub session: SessionId,
    pub ts_ms: u64,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub measured: bool,
    /// Prompt tokens served from the provider cache. `0` for rows written before this column
    /// existed and for providers that report no cache figures.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Prompt tokens written to the provider cache. `0` under the same conditions as
    /// [`Self::cache_read_tokens`].
    #[serde(default)]
    pub cache_write_tokens: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub requests: u64,
    pub measured_requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotRow {
    pub id: BotId,
    pub name: String,
    pub role: String,
    pub description: String,
    pub icon: Option<String>,
    pub created_ms: u64,
    /// The operator's standing instructions for this bot — its soul. Kept with the row so the bot
    /// is still itself after a restart, and handed back for editing from the panel.
    pub soul: String,
}

/// A human. Accounts never share private data; the id is the boundary every other table hangs off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRow {
    pub id: UserId,
    pub name: String,
    /// `owner` or `user`. The web login uses it to pick the account's starting permission posture.
    pub role: String,
    /// Whether a web password is set. The hash itself never leaves the store.
    pub has_password: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// A user plus the verifier the web login needs. Kept apart from [`UserRow`] so listing users never
/// loads a hash and every caller that touches one is obvious.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserCredential {
    pub user: UserRow,
    pub password_salt: String,
    pub password_hash: String,
    pub password_iters: u32,
}

/// One working context of a user. Profiles of the same user are separate on purpose: preferences,
/// memory and conversations belong to the profile, never to the account as a whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRow {
    pub id: ProfileId,
    pub user: UserId,
    pub name: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// Which of the three kinds of AI entity a row is. Stored as a string, so a row written by an older
/// build is still readable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntityKind {
    MainAgent,
    Agent,
    Bot,
}

impl EntityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MainAgent => "main_agent",
            Self::Agent => "agent",
            Self::Bot => "bot",
        }
    }

    /// The directory the entity's context files live under, relative to the workspace.
    pub fn folder(self) -> &'static str {
        match self {
            Self::MainAgent => "main-agents",
            Self::Agent => "agents",
            Self::Bot => "bots",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "main_agent" | "main-agent" | "mainagent" => Ok(Self::MainAgent),
            "agent" => Ok(Self::Agent),
            "bot" => Ok(Self::Bot),
            _ => Err(StoreError::Parse(format!("unknown entity kind `{value}`"))),
        }
    }
}

impl std::fmt::Display for EntityKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One AI entity. `owner_user` is `None` for a shared definition — reusable by any account, but
/// every account's conversations and memory for it stay its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityRow {
    pub id: EntityId,
    pub owner_user: Option<UserId>,
    pub kind: EntityKind,
    pub name: String,
    /// Directory name under [`EntityKind::folder`], e.g. `rudra` or `coding-bot`.
    pub slug: String,
    /// Customizable responsibility/title (e.g. "Lead Coder"). Descriptive metadata, not a permission.
    pub title: String,
    pub role: String,
    /// Optional expertise/specialization. May hold multiple comma-separated values.
    pub specialization: String,
    pub description: String,
    pub icon: Option<String>,
    pub model: Option<String>,
    pub profile_id: Option<ProfileId>,
    /// active | inactive | unavailable
    pub status: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// The identity the interface last had selected. One row, or none before anything is chosen.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveIdentity {
    pub user: Option<UserId>,
    pub profile: Option<ProfileId>,
    pub main_agent: Option<EntityId>,
}

/// One Hive group chat. `session_id` is the conversation its transcript is journalled into.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveRow {
    pub id: HiveId,
    pub owner_user: UserId,
    pub profile_id: Option<ProfileId>,
    pub name: String,
    pub objective: String,
    pub session_id: Option<SessionId>,
    pub state: String,
    pub policy: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveParticipantRow {
    pub hive: HiveId,
    pub entity: EntityId,
    pub kind: EntityKind,
    pub role: String,
    pub joined_ms: u64,
}

/// One message in a Hive. The sender's id *and* kind travel with it, so a transcript can name who
/// spoke without a second lookup and without guessing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveMessageRow {
    pub id: HiveMessageId,
    pub hive: HiveId,
    pub sender: String,
    pub sender_kind: String,
    pub content: String,
    pub task_ref: Option<String>,
    pub ts_ms: u64,
}

// ---- unified ticket system rows ----------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRow {
    pub id: TicketId,
    pub owner_key: String,
    pub owner_kind: String,
    pub title: String,
    pub description: String,
    pub request: String,
    pub kind: String,
    pub status: String,
    pub parent_ticket: Option<TicketId>,
    pub hive_id: Option<HiveId>,
    pub session_id: Option<SessionId>,
    pub strategy: Option<String>,
    pub result: Option<String>,
    pub failure_reason: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub closed_ms: Option<u64>,
    pub priority: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketParticipantRow {
    pub ticket: TicketId,
    pub participant_key: String,
    pub participant_kind: String,
    pub entity_id: Option<EntityId>,
    pub user_id: Option<UserId>,
    pub role: String,
    pub can_read: bool,
    pub can_write: bool,
    pub can_admin: bool,
    pub joined_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketMessageRow {
    pub id: TicketMessageId,
    pub ticket: TicketId,
    pub author_key: String,
    pub author_kind: String,
    pub content: String,
    pub visibility: String,
    pub ts_ms: u64,
    pub task_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentRow {
    pub id: AssignmentId,
    pub ticket: TicketId,
    pub parent_assignment: Option<AssignmentId>,
    pub assignee_key: String,
    pub assignee_kind: String,
    pub entity_id: Option<EntityId>,
    pub title: String,
    pub description: String,
    pub status: String,
    pub strategy: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub completed_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketEventRow {
    pub id: TicketEventId,
    pub ticket: TicketId,
    pub ts_ms: u64,
    pub kind: String,
    pub actor_key: Option<String>,
    pub payload: serde_json::Value,
}

/// Identifier for one kanban card. Same `<kind>-<nanos>-<seq>` shape as the contract id
/// newtypes; it lives here because the board is store-owned state, not a wire contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KanbanCardId(String);

impl KanbanCardId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn generate() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(format!("kanban-{nanos:020}-{seq:06}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for KanbanCardId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// `status` values for [`KanbanCardRow`]. `todo` is reserved for work that is not yet
/// claimable (e.g. gated on a parent card); `ready` is the only status a claim can take.
pub const KANBAN_TODO: &str = "todo";
pub const KANBAN_READY: &str = "ready";
pub const KANBAN_RUNNING: &str = "running";
pub const KANBAN_REVIEW: &str = "review";
pub const KANBAN_DONE: &str = "done";
pub const KANBAN_FAILED: &str = "failed";

/// One durable kanban card. `assignee` is the worker/bot the card is intended for — a soft
/// hint the claim enforces — while `session_id` records which session actually claimed it.
/// `attempts` counts claims, so a card that keeps failing is visible without a separate ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KanbanCardRow {
    pub id: KanbanCardId,
    pub title: String,
    pub description: String,
    pub status: String,
    pub assignee: Option<String>,
    pub session_id: Option<SessionId>,
    /// Higher claims the card sooner in listings; `0` is normal priority.
    pub priority: i64,
    /// Worker notes appended by `kanban.update`; newline-separated, oldest first.
    pub notes: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// Comma-separated [`KanbanCardId`]s this card waits on; empty means none. A `todo` card
    /// is promoted to `ready` only when every id here names a card whose status is `done` —
    /// a missing or unfinished dependency keeps it blocked, and only `done` ever unblocks.
    pub depends_on: String,
}

impl KanbanCardRow {
    /// The dependency ids as a list: trimmed, empties dropped, order kept.
    pub fn dependency_ids(&self) -> Vec<String> {
        self.depends_on
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// Normalize a `depends_on` argument into the stored comma-separated form: entries are
/// trimmed, empties and duplicates dropped, and a card can never depend on itself (that
/// would block it forever — `done` is the only status that unblocks, and a card cannot be
/// done before it runs).
pub fn normalize_depends_on(raw: &str, self_id: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    raw.split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != self_id && seen.insert(*id))
        .collect::<Vec<_>>()
        .join(",")
}

/// A spawned orchestrator worker, durable across restarts. `session`, `parent` and `status` are
/// columns so a boot can list the workers a crashed run left behind; `record` is the serialized
/// `WorkerRecord` the runtime reconstructs, so this crate stays ignorant of the runtime's types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerRow {
    pub id: String,
    pub session: String,
    pub parent: String,
    pub status: String,
    pub attempts: u32,
    pub record: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// Recommended retention window for append-only side tables (hive messages, ticket events, usage,
/// file changes). The journal is exempt from this sweep: `read_after` cursors, crash recovery and
/// compaction replay all depend on it. [`Store::prune_journal`] is the only journal
/// prune: it removes rows no session can reach, plus prefixes a compaction marker covers.
pub const RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Largest serialized journal payload an append accepts. The journal keeps whole tool results and
/// model messages, so this bounds one record rather than the table; overflow is a caller bug and is
/// refused instead of silently writing a multi-megabyte row.
pub const MAX_JOURNAL_PAYLOAD_BYTES: usize = 1_048_576;

/// What [`Store::prune_journal`] removed and what it deliberately kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JournalPruneReport {
    /// Journal rows deleted: entries whose `session` has no `sessions` row and whose `ts_ms` is
    /// older than the cutoff (unreachable), plus entries older than the cutoff and at or below a
    /// session's `session_compaction.prunable_through_seq` (covered by a journalled compaction
    /// marker).
    pub deleted: u64,
    /// Rows kept because their session still exists and no compaction marker covers them.
    /// Archived sessions keep their journal too — unarchiving resumes the same transcript.
    pub kept_sessions: u64,
    /// Orphaned rows younger than the cutoff: unreachable like `deleted`, but too fresh to touch.
    pub kept_recent_orphans: u64,
}

/// One connection guarded by a mutex. The runtime is single-process; contention is limited to
/// journal appends and the occasional metadata write, both sub-millisecond.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    /// Open an existing database for reporting only. No schema migration, no retention pruning and
    /// no create: a missing file is an error, and every write fails with SQLite's read-only error.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.pragma_update(None, "busy_timeout", 5_000).ok();
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let _ = conn.execute_batch("PRAGMA optimize;");
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        // Two vikram processes share this file: a TUI left open in one terminal and a command in
        // another. WAL lets them read together, but a write still needs the lock, and the default
        // zero timeout turns that into an instant SQLITE_BUSY — which looks like a frozen turn.
        conn.pragma_update(None, "busy_timeout", 5_000).ok();
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        migrate(&conn)?;
        // Best-effort statistics refresh after migrations have settled the schema.
        let _ = conn.execute_batch("PRAGMA optimize;");
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        // Retention is best-effort at open: a failed prune must never keep the store from booting.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let _ = store.prune_retention(now_ms, RETENTION_MS);
        let _ = store.prune_journal(now_ms, RETENTION_MS);
        Ok(store)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn journal(&self) -> SqliteJournal {
        SqliteJournal {
            conn: Arc::clone(&self.conn),
        }
    }

    // ---- sessions -------------------------------------------------------

    pub fn create_session(
        &self,
        title: &str,
        cwd: &Path,
        model: Option<&str>,
        now_ms: u64,
    ) -> Result<SessionRow> {
        // A caller that names the session at creation owns that name: nothing later derives over it.
        self.create_session_with_title(title, cwd, model, now_ms, TITLE_AUTO, TITLE_READY)
    }

    pub fn create_session_with_title(
        &self,
        title: &str,
        cwd: &Path,
        model: Option<&str>,
        now_ms: u64,
        title_source: &str,
        title_status: &str,
    ) -> Result<SessionRow> {
        let row = SessionRow {
            id: SessionId::generate(),
            title: title.to_owned(),
            cwd: cwd.to_path_buf(),
            model: model.map(str::to_owned),
            bot: None,
            created_ms: now_ms,
            updated_ms: now_ms,
            status: "active".to_owned(),
            project_id: None,
            title_source: title_source.to_owned(),
            title_status: title_status.to_owned(),
            parent_session: None,
            forked_from: None,
        };
        self.lock().execute(
            "INSERT INTO sessions (id, title, cwd, model, bot_id, created_ms, updated_ms, status, project_id, title_source, title_status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', NULL, ?8, ?9)",
            params![
                row.id.as_str(),
                row.title,
                row.cwd.to_string_lossy(),
                row.model,
                row.bot.as_ref().map(|b| b.as_str().to_owned()),
                row.created_ms as i64,
                row.updated_ms as i64,
                row.title_source,
                row.title_status
            ],
        )?;
        Ok(row)
    }

    /// Link a session to the user that owns it. Without this, deleting a user leaves orphaned
    /// sessions behind because the cascade has nothing to match.
    pub fn set_session_user(&self, session: &SessionId, user: &UserId) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET user_id = ?2 WHERE id = ?1",
            params![session.as_str(), user.as_str()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "session {}",
                session.as_str()
            )));
        }
        Ok(())
    }

    /// Link a session to a profile, e.g. when the operator switched profiles.
    pub fn set_session_profile(&self, session: &SessionId, profile: &ProfileId) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET profile_id = ?2 WHERE id = ?1",
            params![session.as_str(), profile.as_str()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "session {}",
                session.as_str()
            )));
        }
        Ok(())
    }

    /// Replace a session's tags. Tags are normalized before storage: each entry is trimmed and
    /// lowercased, empty entries and duplicates are dropped, and the result is stored as one
    /// comma-separated list. `NotFound` when the session does not exist.
    pub fn set_session_tags(&self, id: &SessionId, tags: &[String], now_ms: u64) -> Result<()> {
        let normalized = normalize_session_tags(tags);
        let changed = self.lock().execute(
            "UPDATE sessions SET tags = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), normalized.join(","), now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    /// A session's normalized tags, in stored order. Empty when it has none; `NotFound`
    /// when the session does not exist. Tags stay out of [`SessionRow`] on purpose: external
    /// crates construct that struct literally, and adding a field here would break every one of
    /// those constructors for a value only the tag-aware views need.
    pub fn session_tags(&self, id: &SessionId) -> Result<Vec<String>> {
        let stored: Option<String> = self
            .lock()
            .query_row(
                "SELECT tags FROM sessions WHERE id = ?1",
                params![id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        match stored {
            Some(raw) => Ok(split_session_tags(&raw)),
            None => Err(StoreError::NotFound(format!("session {}", id.as_str()))),
        }
    }

    /// Every session carrying `tag`, newest activity first. The match is an exact,
    /// case-insensitive tag comparison — `rust` never matches `trust`.
    pub fn list_sessions_with_tag(&self, tag: &str) -> Result<Vec<SessionRow>> {
        let tag = tag.trim().to_lowercase();
        if tag.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock();
        // Delimiting both sides makes this an exact-tag membership test without LIKE's
        // wildcard semantics; stored tags never contain commas because normalization splits them.
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions \
             WHERE instr(',' || tags || ',', ',' || ?1 || ',') > 0 \
             ORDER BY updated_ms DESC, created_ms DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![tag], map_session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Record the session that delegated this one, and how deep the chain goes. Depth is stored
    /// rather than walked so the delegation gate can be checked without loading the lineage.
    pub fn set_session_lineage(
        &self,
        session: &SessionId,
        parent: Option<&SessionId>,
        depth: u32,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET parent_session = ?2, delegation_depth = ?3 WHERE id = ?1",
            params![session.as_str(), parent.map(|p| p.as_str()), depth as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "session {}",
                session.as_str()
            )));
        }
        Ok(())
    }

    pub fn session_lineage(&self, session: &SessionId) -> Result<Option<(SessionId, u32)>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT parent_session, delegation_depth FROM sessions WHERE id = ?1")?;
        let found = stmt
            .query_map(params![session.as_str()], |row| {
                let parent: Option<String> = row.get(0)?;
                let depth: i64 = row.get(1)?;
                Ok(parent.map(|p| (SessionId::new(p), depth.max(0) as u32)))
            })?
            .next()
            .and_then(|r| r.ok())
            .flatten();
        Ok(found)
    }

    /// Every session carrying delegation lineage — `delegation_depth > 0` — paired with its
    /// depth. Forks share the `parent_session` column but never this depth, so they stay out
    /// of the delegation graph projection this feeds.
    pub fn sessions_with_lineage(&self) -> Result<Vec<(SessionRow, u32)>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SESSION_COLS}, delegation_depth FROM sessions \
             WHERE delegation_depth > 0 ORDER BY created_ms ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], |row| {
                let session = map_session_row(row)?;
                let depth = row.get::<_, i64>(13)?;
                Ok((session, depth.max(0) as u32))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRow>> {
        self.list_sessions_page(None, 0)
    }

    /// Bounded variant of [`Self::list_sessions`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_sessions_page(
        &self,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<SessionRow>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions WHERE status = 'active' ORDER BY created_ms ASC LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                map_session_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Active sessions ordered by most recent activity — the order the session list uses, so a
    /// conversation the operator just had floats to the top instead of hiding under its birth date.
    pub fn list_recent_sessions(&self) -> Result<Vec<SessionRow>> {
        self.list_recent_sessions_page(None, 0)
    }

    /// Bounded variant of [`Self::list_recent_sessions`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_recent_sessions_page(
        &self,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<SessionRow>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions WHERE status = 'active' ORDER BY updated_ms DESC LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                map_session_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every session including archived ones, newest first.
    pub fn list_all_sessions(&self) -> Result<Vec<SessionRow>> {
        self.list_all_sessions_page(None, 0)
    }

    /// Bounded variant of [`Self::list_all_sessions`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_all_sessions_page(
        &self,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<SessionRow>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions ORDER BY updated_ms DESC LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                map_session_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_session(&self, id: &SessionId) -> Result<Option<SessionRow>> {
        let conn = self.lock();
        let sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?1");
        conn.query_row(&sql, params![id.as_str()], map_session_row)
            .optional()
            .map_err(Into::into)
    }

    /// Sessions matching a term in their title, working directory, or journaled conversation text.
    /// Message content lives in the journal rather than the `sessions` row, so it is reached with an
    /// `EXISTS` rather than a join — a transcript with twenty matches must still list one session.
    pub fn search_sessions(&self, query: &str, include_archived: bool) -> Result<Vec<SessionRow>> {
        self.search_sessions_page(query, include_archived, None, 0)
    }

    /// Bounded variant of [`Self::search_sessions`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn search_sessions_page(
        &self,
        query: &str,
        include_archived: bool,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<SessionRow>> {
        let query = query.trim();
        if query.is_empty() {
            return if include_archived {
                self.list_all_sessions_page(limit, offset)
            } else {
                self.list_recent_sessions_page(limit, offset)
            };
        }
        let conn = self.lock();
        let like = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let status = if include_archived {
            String::new()
        } else {
            "AND status = 'active'".to_owned()
        };
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions \
             WHERE (title LIKE ?1 ESCAPE '\\' OR cwd LIKE ?1 ESCAPE '\\' \
                    OR EXISTS (SELECT 1 FROM journal j \
                               WHERE j.session = sessions.id \
                                 AND j.payload LIKE ?2 ESCAPE '\\')) {status} \
             ORDER BY updated_ms DESC LIMIT ?3 OFFSET ?4"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![
                    like,
                    like,
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                map_session_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Index free-form text (e.g. a message or tool result) for a session into the FTS5 table.
    pub fn index_session_text(&self, session: &SessionId, content: &str) -> Result<()> {
        let conn = self.lock();
        // Best-effort: ignore if FTS5 unavailable.
        let _ = conn.execute(
            "INSERT INTO session_fts(session, content) VALUES (?1, ?2)",
            params![session.to_string(), content],
        );
        Ok(())
    }

    /// The (user, profile) a session was stamped with at creation. `None` for either dimension
    /// means the session predates identity stamping — it is unscoped, the same convention
    /// `entities.profile_id IS NULL` follows for machine-wide rows.
    pub fn session_ownership(&self, id: &SessionId) -> Result<(Option<UserId>, Option<ProfileId>)> {
        let conn = self.lock();
        conn.query_row(
            "SELECT user_id, profile_id FROM sessions WHERE id = ?1",
            params![id.as_str()],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.map(UserId::new),
                    r.get::<_, Option<String>>(1)?.map(ProfileId::new),
                ))
            },
        )
        .optional()
        .map_err(Into::into)
        .map(|row| row.unwrap_or((None, None)))
    }

    /// FTS5-backed session message search with optional agent/project/owner/time filters, joining
    /// `session_fts` to `sessions`. A `None` filter disables that dimension; a `Some` filter admits
    /// sessions stamped with that owner *or* left unscoped (`NULL`), matching how unscoped entities
    /// stay machine-wide. `since_ms == 0` disables the time filter.
    #[allow(clippy::too_many_arguments)]
    pub fn search_session_text_filtered(
        &self,
        query: &str,
        bot_filter: Option<&BotId>,
        project_filter: Option<&ProjectId>,
        user_filter: Option<&UserId>,
        profile_filter: Option<&ProfileId>,
        since_ms: u64,
        limit: usize,
    ) -> Result<Vec<(SessionId, String)>> {
        let conn = self.lock();
        let mut out = Vec::new();
        let sql = "SELECT session_fts.session, snippet(session_fts, 1, '[', ']', '…', 12) \
                   FROM session_fts JOIN sessions s ON s.id = session_fts.session \
                   WHERE session_fts MATCH ?1 \
                     AND (?2 IS NULL OR s.bot_id = ?2) \
                     AND (?3 IS NULL OR s.project_id = ?3) \
                     AND (?4 IS NULL OR s.user_id IS NULL OR s.user_id = ?4) \
                     AND (?5 IS NULL OR s.profile_id IS NULL OR s.profile_id = ?5) \
                     AND (?6 = 0 OR s.updated_ms >= ?6) \
                   ORDER BY rank LIMIT ?7";
        let agent = bot_filter.map(|a| a.as_str().to_owned());
        let project = project_filter.map(|p| p.as_str().to_owned());
        let user = user_filter.map(|u| u.as_str().to_owned());
        let profile = profile_filter.map(|p| p.as_str().to_owned());
        if let Ok(mut stmt) = conn.prepare(sql)
            && let Ok(rows) = stmt.query_map(
                params![
                    query,
                    agent,
                    project,
                    user,
                    profile,
                    since_ms as i64,
                    limit as i64
                ],
                |r| {
                    Ok((
                        SessionId::new(r.get::<_, String>(0)?),
                        r.get::<_, String>(1)?,
                    ))
                },
            )
        {
            for r in rows.flatten() {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Recent sessions (by updated_ms) with a count of their indexed FTS rows.
    ///
    /// A closed tab is still a session with a transcript: it is what the operator dismissed, not
    /// what they deleted. So this listing keeps `closed` rows — the catalogue uses it to offer them
    /// back — and excludes only `archived`, which is the deliberate retirement.
    pub fn browse_sessions(&self) -> Result<Vec<(SessionRow, u64)>> {
        self.browse_sessions_page(None, 0)
    }

    /// Bounded variant of [`Self::browse_sessions`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn browse_sessions_page(
        &self,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<(SessionRow, u64)>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions WHERE status <> 'archived' \
             ORDER BY updated_ms DESC LIMIT ?1 OFFSET ?2"
        );
        let sessions: Vec<SessionRow> = {
            let mut stmt = conn.prepare(&sql)?;

            stmt.query_map(
                params![
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                map_session_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM session_fts WHERE session = ?1",
                    params![s.id.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            out.push((s, count as u64));
        }
        Ok(out)
    }

    pub fn set_session_status(&self, id: &SessionId, status: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET status = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), status, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_session_project(
        &self,
        id: &SessionId,
        project: Option<&ProjectId>,
        now_ms: u64,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET project_id = ?2, updated_ms = ?3 WHERE id = ?1",
            params![
                id.as_str(),
                project.map(|p| p.as_str().to_owned()),
                now_ms as i64
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    /// Move a session's working directory. The runtime derives a session's project root — and so
    /// the policy floor and the directory its tools run in — from this row, which is why a
    /// `project select` must persist here rather than only in the live session.
    pub fn set_session_cwd(&self, id: &SessionId, cwd: &Path, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET cwd = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), cwd.to_string_lossy(), now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    /// Duplicate a session's metadata (not its files or its journal). The copy starts with the
    /// same title suffix. A copy of a fork shares the source's parent, so it stays in the same
    /// lineage rather than becoming a fork of its source.
    pub fn duplicate_session(&self, id: &SessionId, now_ms: u64) -> Result<Option<SessionRow>> {
        let src = match self.get_session(id)? {
            Some(s) => s,
            None => return Ok(None),
        };
        let copy = SessionRow {
            id: SessionId::generate(),
            title: format!("{} (copy)", src.title),
            cwd: src.cwd.clone(),
            model: src.model.clone(),
            bot: src.bot.clone(),
            created_ms: now_ms,
            updated_ms: now_ms,
            status: "active".to_owned(),
            project_id: src.project_id.clone(),
            // A copy of a named session is still a named session: the operator's title carries over,
            // so `manual` provenance carries over with it and automatic naming stays away.
            title_source: src.title_source.clone(),
            title_status: TITLE_READY.to_owned(),
            parent_session: src.parent_session.clone(),
            forked_from: src.forked_from.clone(),
        };
        self.lock().execute(
            "INSERT INTO sessions (id, title, cwd, model, bot_id, created_ms, updated_ms, status, project_id, title_source, title_status, parent_session, forked_from, user_id, profile_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, ?9, ?10, ?11, ?12, (SELECT user_id FROM sessions WHERE id = ?13), (SELECT profile_id FROM sessions WHERE id = ?13))",
            params![
                copy.id.as_str(),
                copy.title,
                copy.cwd.to_string_lossy(),
                copy.model,
                copy.bot.as_ref().map(|b| b.as_str().to_owned()),
                copy.created_ms as i64,
                copy.updated_ms as i64,
                copy.project_id.as_ref().map(|p| p.as_str().to_owned()),
                copy.title_source,
                copy.title_status,
                copy.parent_session.as_ref().map(|p| p.as_str().to_owned()),
                copy.forked_from.as_ref().map(|p| p.as_str().to_owned()),
                src.id.as_str(),
            ],
        )?;
        Ok(Some(copy))
    }

    /// Fork a session: a new session that continues *from* the source's conversation. Unlike
    /// [`Self::duplicate_session`], the fork carries the journal with it — plus the artifact
    /// index entries, which point at the same files — and the fork points back at its source
    /// via `forked_from` / `parent_session` so the lineage is queryable.
    /// One transaction: the new row and every copied journal row commit together, or neither.
    pub fn fork_session(&self, id: &SessionId, now_ms: u64) -> Result<Option<SessionRow>> {
        let src = match self.get_session(id)? {
            Some(s) => s,
            None => return Ok(None),
        };
        let fork = SessionRow {
            id: SessionId::generate(),
            title: format!("{} (fork)", src.title),
            cwd: src.cwd.clone(),
            model: src.model.clone(),
            bot: src.bot.clone(),
            created_ms: now_ms,
            updated_ms: now_ms,
            status: "active".to_owned(),
            project_id: src.project_id.clone(),
            title_source: src.title_source.clone(),
            title_status: TITLE_READY.to_owned(),
            parent_session: Some(id.clone()),
            forked_from: Some(id.clone()),
        };
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO sessions (id, title, cwd, model, bot_id, created_ms, updated_ms, status, project_id, title_source, title_status, parent_session, forked_from, user_id, profile_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', ?8, ?9, ?10, ?11, ?12, (SELECT user_id FROM sessions WHERE id = ?13), (SELECT profile_id FROM sessions WHERE id = ?13))",
            params![
                fork.id.as_str(),
                fork.title,
                fork.cwd.to_string_lossy(),
                fork.model,
                fork.bot.as_ref().map(|b| b.as_str().to_owned()),
                fork.created_ms as i64,
                fork.updated_ms as i64,
                fork.project_id.as_ref().map(|p| p.as_str().to_owned()),
                fork.title_source,
                fork.title_status,
                fork.parent_session.as_ref().map(|p| p.as_str().to_owned()),
                fork.forked_from.as_ref().map(|p| p.as_str().to_owned()),
                id.as_str(),
            ],
        )?;
        // Copy the journal verbatim: same seq, same effect ids, same payloads. Effect ids
        // stay unique per session because the idempotency guard keys on (session, effect).
        tx.execute(
            "INSERT INTO journal (session, seq, ts_ms, kind, effect, payload)
             SELECT ?2, seq, ts_ms, kind, effect, payload FROM journal WHERE session = ?1 ORDER BY seq ASC",
            params![id.as_str(), fork.id.as_str()],
        )?;
        // The copied journal carries the same compaction coverage, so the fork inherits the
        // prune authorization too — `prune_journal` may drop the same covered prefix there.
        tx.execute(
            "INSERT INTO session_compaction (session, prunable_through_seq)
             SELECT ?2, prunable_through_seq FROM session_compaction WHERE session = ?1",
            params![id.as_str(), fork.id.as_str()],
        )?;
        // The fork inherits the conversation, so its search index, workspace binding and usage
        // history move with it. FTS5 is best-effort like everywhere else it is touched.
        let _ = tx.execute(
            "INSERT INTO session_fts (session, content)
             SELECT ?2, content FROM session_fts WHERE session = ?1",
            params![id.as_str(), fork.id.as_str()],
        );
        tx.execute(
            "INSERT INTO session_workspaces (session, mode, workspace_path, project_id, created_ms, updated_ms)
             SELECT ?2, mode, workspace_path, project_id, created_ms, updated_ms
             FROM session_workspaces WHERE session = ?1",
            params![id.as_str(), fork.id.as_str()],
        )?;
        tx.execute(
            "INSERT INTO usage (session, ts_ms, model, prompt_tokens, completion_tokens, total_tokens, measured, cache_read_tokens, cache_write_tokens)
             SELECT ?2, ts_ms, model, prompt_tokens, completion_tokens, total_tokens, measured, COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0)
             FROM usage WHERE session = ?1",
            params![id.as_str(), fork.id.as_str()],
        )?;
        // Artifact index entries are per-session, so the fork gets its own copies of the
        // source's rows. The files stay shared paths — nothing is duplicated on disk, and the
        // source keeps its own entries untouched.
        tx.execute(
            "INSERT INTO artifacts (id, session, project_id, bot_id, name, path, kind, mime, size, checksum, source, created_ms, updated_ms)
             SELECT ?2 || ':' || id, ?2, project_id, bot_id, name, path, kind, mime, size, checksum, source, created_ms, updated_ms
             FROM artifacts WHERE session = ?1",
            params![id.as_str(), fork.id.as_str()],
        )?;
        tx.commit()?;
        Ok(Some(fork))
    }

    /// Build the serializable export of a session: its metadata, its journal and its usage.
    /// `None` when the session does not exist.
    pub fn export_session(&self, id: &SessionId, now_ms: u64) -> Result<Option<SessionExport>> {
        let session = match self.get_session(id)? {
            Some(s) => s,
            None => return Ok(None),
        };
        Ok(Some(SessionExport {
            session,
            journal: self.replay_messages(id)?,
            usage: self.list_usage(id)?,
            exported_ms: now_ms,
        }))
    }

    /// Render a session as JSON or Markdown. The text is the export; callers write it to a
    /// file or stdout. `None` when the session does not exist.
    pub fn export_session_text(
        &self,
        id: &SessionId,
        format: ExportFormat,
        now_ms: u64,
    ) -> Result<Option<String>> {
        let export = match self.export_session(id, now_ms)? {
            Some(e) => e,
            None => return Ok(None),
        };
        Ok(Some(match format {
            ExportFormat::Json => serde_json::to_string_pretty(&export)?,
            ExportFormat::Markdown => render_session_markdown(&export),
        }))
    }

    /// Every session whose journal ends mid-work: tool calls recorded but never answered.
    /// Sessions whose last operation was a tool result, or whose journal is empty, are not
    /// interrupted and are not returned.
    ///
    /// The candidate scan is SQL over `journal.kind`/`payload` — a session is a candidate when
    /// a `tool_call` record's `call` id has no matching `tool_result` (top-level `call`, or a
    /// `tool_result` block inside a journaled `message`). Only candidates are replayed, so a
    /// store with no pending work never materializes a journal; the replay below remains the
    /// authority on the exact pending set.
    pub fn list_interrupted_sessions(&self) -> Result<Vec<InterruptedSession>> {
        let ids: Vec<SessionId> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "WITH calls AS (
                    SELECT c.session AS session, json_extract(c.payload, '$.call') AS call
                    FROM journal c
                    JOIN sessions s ON s.id = c.session AND s.status = 'active'
                    WHERE c.kind = 'tool_call'
                      AND CASE WHEN json_valid(c.payload)
                               THEN CASE WHEN json_type(c.payload, '$.call') = 'text' THEN 1 ELSE 0 END
                               ELSE 0 END = 1
                 ),
                 answers AS (
                    SELECT a.session AS session, json_extract(a.payload, '$.call') AS call
                    FROM journal a
                    JOIN sessions s ON s.id = a.session AND s.status = 'active'
                    WHERE a.kind = 'tool_result'
                      AND CASE WHEN json_valid(a.payload)
                               THEN CASE WHEN json_type(a.payload, '$.call') = 'text' THEN 1 ELSE 0 END
                               ELSE 0 END = 1
                    UNION
                    SELECT a.session AS session,
                           CASE WHEN b.type = 'object' THEN json_extract(b.value, '$.call') END AS call
                    FROM journal a
                    JOIN sessions s ON s.id = a.session AND s.status = 'active',
                         json_each(
                             CASE WHEN json_valid(a.payload)
                                  THEN CASE WHEN json_type(a.payload, '$.message.blocks') = 'array'
                                            THEN a.payload ELSE '{}' END
                                  ELSE '{}' END,
                             '$.message.blocks'
                         ) AS b
                    WHERE a.kind = 'tool_result'
                      AND CASE WHEN json_valid(a.payload)
                               THEN json_extract(a.payload, '$.message.role')
                               END IN ('system', 'user', 'assistant', 'tool')
                      AND CASE WHEN b.type = 'object'
                               THEN CASE WHEN json_extract(b.value, '$.type') = 'tool_result'
                                         THEN CASE WHEN json_type(b.value, '$.call') = 'text' THEN 1 ELSE 0 END
                                         ELSE 0 END
                               ELSE 0 END = 1
                 ),
                 pending AS (
                    SELECT DISTINCT c.session AS session
                    FROM calls c
                    WHERE NOT EXISTS (
                        SELECT 1 FROM answers a
                        WHERE a.session = c.session AND a.call = c.call
                    )
                 )
                 SELECT s.id FROM sessions s
                 JOIN pending p ON p.session = s.id
                 ORDER BY s.created_ms ASC",
            )?;
            let rows = stmt.query_map([], |r| Ok(SessionId::new(r.get::<_, String>(0)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut out = Vec::new();
        for id in ids {
            let records = self.replay_messages(&id)?;
            if records.is_empty() {
                continue;
            }
            let mut pending: Vec<(vikram_contracts::ToolCallId, String)> = Vec::new();
            let mut answered = std::collections::HashSet::new();
            for record in &records {
                match record.kind {
                    RecordKind::ToolCall => {
                        if let Some(call) = record.payload.get("call").and_then(|v| v.as_str()) {
                            let preview = record
                                .payload
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool call")
                                .to_owned();
                            pending.push((vikram_contracts::ToolCallId::new(call), preview));
                        }
                    }
                    RecordKind::ToolResult => {
                        if let Some(call) = record
                            .payload
                            .get("call")
                            .and_then(|v| v.as_str())
                            .map(vikram_contracts::ToolCallId::new)
                        {
                            answered.insert(call);
                        }
                        if let Some(message) = record.payload.get("message")
                            && let Ok(msg) =
                                serde_json::from_value::<vikram_contracts::Message>(message.clone())
                        {
                            for block in &msg.blocks {
                                if let vikram_contracts::Block::ToolResult { call, .. } = block {
                                    answered.insert(call.clone());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            pending.retain(|(call, _)| !answered.contains(call));
            if pending.is_empty() {
                continue;
            }
            let last = records.last().expect("non-empty journal");
            out.push(InterruptedSession {
                pending_calls: pending.iter().map(|(call, _)| call.clone()).collect(),
                tool_preview: pending.first().map(|(_, preview)| preview.clone()),
                last_seq: last.seq,
                last_ts_ms: last.ts_ms,
                id,
            });
        }
        Ok(out)
    }

    /// Recover an interrupted session: append a synthetic tool result for every pending call,
    /// so the transcript is complete again, and journal a recovery marker. The journal gains
    /// rows, never loses any, which is what makes this safe to run more than once — a session
    /// with nothing pending is a no-op. Returns the calls that were answered.
    pub fn recover_interrupted_session(
        &self,
        id: &SessionId,
        now_ms: u64,
    ) -> Result<Vec<vikram_contracts::ToolCallId>> {
        let interrupted = self
            .list_interrupted_sessions()?
            .into_iter()
            .find(|s| s.id == *id);
        let Some(interrupted) = interrupted else {
            return Ok(Vec::new());
        };
        for call in &interrupted.pending_calls {
            let content = "the run ended before this call finished";
            self.journal().append(&NewRecord::new(
                id.clone(),
                RecordKind::ToolResult,
                serde_json::json!({
                    "call": call.as_str(),
                    "ok": false,
                    "content": content,
                    "message": vikram_contracts::Message::tool_result(
                        call.clone(),
                        content,
                        false
                    ),
                }),
            ))?;
        }
        self.journal().append(&NewRecord::new(
            id.clone(),
            RecordKind::Status,
            serde_json::json!({
                "recovery": "interrupted_session",
                "answered": interrupted.pending_calls.len(),
                "tool": interrupted.tool_preview,
            }),
        ))?;
        self.touch_session(id, now_ms)?;
        Ok(interrupted.pending_calls)
    }

    /// The operator named this session. A manual title is the one thing automatic naming may never
    /// touch, so the provenance moves to `manual` here and stays there.
    pub fn rename_session(&self, id: &SessionId, title: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET title = ?2, updated_ms = ?3, title_source = 'manual', title_status = 'ready' WHERE id = ?1",
            params![id.as_str(), title, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    /// Adopt a derived title, but only while the session has no name of its own. The `WHERE` is the
    /// whole guarantee: a manually renamed session returns `false` and keeps its title, so two
    /// writers cannot race the operator's own choice.
    pub fn set_session_auto_title(&self, id: &SessionId, title: &str, now_ms: u64) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE sessions SET title = ?2, updated_ms = ?3, title_source = 'auto', title_status = 'ready'
             WHERE id = ?1 AND title_source != 'manual'",
            params![id.as_str(), title, now_ms as i64],
        )?;
        Ok(changed > 0)
    }

    /// Record how title derivation went without changing the name.
    pub fn set_session_title_status(&self, id: &SessionId, status: &str) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET title_status = ?2 WHERE id = ?1",
            params![id.as_str(), status],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    /// Mark a session as needing a derived name — how `/retitle` asks for a fresh one, and how a
    /// manual title can be handed back to the automatic path.
    pub fn mark_session_title_pending(&self, id: &SessionId, source: &str) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET title_source = ?2, title_status = 'pending' WHERE id = ?1",
            params![id.as_str(), source],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_session_model(
        &self,
        id: &SessionId,
        model: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET model = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), model, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    /// The newest session a bot worked in, if it ever did.
    ///
    /// Every session row already carries `bot_id`; this is the read side of it, so pressing a bot
    /// can land in the conversation it owns instead of asking the operator to spawn it again.
    pub fn session_for_bot(&self, bot: &BotId) -> Result<Option<SessionId>> {
        let conn = self.lock();
        let mut found = None;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id FROM sessions WHERE bot_id = ?1 AND status <> 'archived' \
             ORDER BY updated_ms DESC LIMIT 1",
        ) && let Ok(id) = stmt.query_row(params![bot.as_str()], |r| r.get::<_, String>(0))
        {
            found = Some(SessionId::new(id));
        }
        Ok(found)
    }

    pub fn set_session_bot(&self, id: &SessionId, bot: Option<&BotId>, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE sessions SET bot_id = ?2, updated_ms = ?3 WHERE id = ?1",
            params![
                id.as_str(),
                bot.map(|b| b.as_str().to_owned()),
                now_ms as i64
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        Ok(())
    }

    // ---- presence session -------------------------------------------------
    //
    // The presence session is the one designated conversation every surface resolves "talk to
    // Vikram" to (docs/always-on.md §4.1). The binding lives in `presence_sessions`, keyed by the
    // identity scope — user and profile, with an absent dimension folded to the empty string the
    // same way the entity slug index does — so one scope never inherits another's conversation.

    /// The recorded presence session for `identity`'s scope, without creating anything.
    pub fn presence_session_id(&self, identity: &ActiveIdentity) -> Result<Option<SessionId>> {
        let (user, profile) = Self::presence_scope(identity);
        let conn = self.lock();
        let id = conn
            .query_row(
                "SELECT session_id FROM presence_sessions WHERE user_id = ?1 AND profile_id = ?2",
                params![user, profile],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(id.map(SessionId::new))
    }

    /// Every recorded presence binding, for inspection and for Phase C's per-scope fan-out.
    pub fn presence_bindings(&self) -> Result<Vec<PresenceBinding>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT user_id, profile_id, session_id, created_ms FROM presence_sessions \
             ORDER BY created_ms ASC",
        )?;
        let opt = |value: String| (!value.is_empty()).then_some(value);
        let rows = stmt
            .query_map([], |row| {
                Ok(PresenceBinding {
                    user: opt(row.get::<_, String>(0)?).map(UserId::new),
                    profile: opt(row.get::<_, String>(1)?).map(ProfileId::new),
                    session: SessionId::new(row.get::<_, String>(2)?),
                    created_ms: row.get::<_, i64>(3)?.max(0) as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Whether `id` is recorded as some identity scope's presence session.
    pub fn is_presence_session(&self, id: &SessionId) -> Result<bool> {
        let conn = self.lock();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM presence_sessions WHERE session_id = ?1",
            params![id.as_str()],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Resolve the presence session for `identity`, creating and stamping it on first use.
    ///
    /// The returned row is a real session — journaled, listed, forkable — but its
    /// [`PRESENCE_SESSION_TITLE`] and `manual` title source keep it from ever being renamed by
    /// auto-titling, and the `presence_sessions` row is what marks it as *the* presence
    /// conversation rather than just a session named "Presence". A binding whose session row was
    /// deleted is rebound to a fresh session, so a stale id cannot swallow the next resolution.
    pub fn presence_session(
        &self,
        identity: &ActiveIdentity,
        cwd: &Path,
        model: Option<&str>,
        now_ms: u64,
    ) -> Result<SessionRow> {
        if let Some(id) = self.presence_session_id(identity)?
            && let Some(row) = self.get_session(&id)?
        {
            return Ok(row);
        }
        let row = self.create_session_with_title(
            PRESENCE_SESSION_TITLE,
            cwd,
            model,
            now_ms,
            TITLE_MANUAL,
            TITLE_READY,
        )?;
        // Stamp the ownership like any other session so user/profile deletion cascades reach it.
        if let Some(user) = &identity.user {
            self.set_session_user(&row.id, user)?;
        }
        if let Some(profile) = &identity.profile {
            self.set_session_profile(&row.id, profile)?;
        }
        let (user, profile) = Self::presence_scope(identity);
        self.lock().execute(
            "INSERT INTO presence_sessions (user_id, profile_id, session_id, created_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id, profile_id) DO UPDATE
             SET session_id = excluded.session_id, created_ms = excluded.created_ms",
            params![user, profile, row.id.as_str(), now_ms as i64],
        )?;
        Ok(row)
    }

    /// The (user, profile) scope key `presence_sessions` stores, absent dimensions folded to "".
    fn presence_scope(identity: &ActiveIdentity) -> (String, String) {
        (
            identity
                .user
                .as_ref()
                .map(|u| u.as_str().to_owned())
                .unwrap_or_default(),
            identity
                .profile
                .as_ref()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_default(),
        )
    }

    pub fn touch_session(&self, id: &SessionId, now_ms: u64) -> Result<()> {
        self.lock().execute(
            "UPDATE sessions SET updated_ms = ?2 WHERE id = ?1",
            params![id.as_str(), now_ms as i64],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, id: &SessionId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM journal WHERE session = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM session_compaction WHERE session = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE hive_sessions SET session_id = NULL WHERE session_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE tickets SET session_id = NULL WHERE session_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM session_workspaces WHERE session = ?1",
            params![id.as_str()],
        )?;
        // A deleted presence session leaves its scope unbound; the next resolution creates a
        // fresh one rather than reviving a pointer to a row that is gone.
        tx.execute(
            "DELETE FROM presence_sessions WHERE session_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM artifacts WHERE session = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM file_changes WHERE session = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM session_plans WHERE session = ?1",
            params![id.as_str()],
        )?;
        tx.execute("DELETE FROM usage WHERE session = ?1", params![id.as_str()])?;
        // Workers spawned by this session have nowhere to report back once it is gone; leaving
        // the rows would offer a resume that can never land.
        tx.execute(
            "DELETE FROM workers WHERE session = ?1",
            params![id.as_str()],
        )?;
        // FTS5 is best-effort: the table may not exist where the virtual table is unavailable.
        let _ = tx.execute(
            "DELETE FROM session_fts WHERE session = ?1",
            params![id.as_str()],
        );
        tx.execute(
            "UPDATE sessions SET parent_session = NULL WHERE parent_session = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE sessions SET forked_from = NULL WHERE forked_from = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM sessions WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("session {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    // ---- projects -------------------------------------------------------

    pub fn create_project(&self, name: &str, path: &Path, now_ms: u64) -> Result<ProjectRow> {
        let id = ProjectId::generate();
        self.lock().execute(
            "INSERT INTO projects (id, name, path, status, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, 'active', ?4, ?5)
             ON CONFLICT(path) DO UPDATE SET name = excluded.name, updated_ms = excluded.updated_ms",
            params![id.as_str(), name, path.to_string_lossy(), now_ms as i64, now_ms as i64],
        )?;
        // Re-read the stored row so the returned id matches the persisted one on conflict.
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, path, status, created_ms, updated_ms FROM projects WHERE path = ?1",
        )?;
        let row = stmt.query_row(params![path.to_string_lossy()], |r| {
            Ok(ProjectRow {
                id: ProjectId::new(r.get::<_, String>(0)?),
                name: r.get(1)?,
                path: PathBuf::from(r.get::<_, String>(2)?),
                status: r.get(3)?,
                created_ms: r.get::<_, i64>(4)? as u64,
                updated_ms: r.get::<_, i64>(5)? as u64,
            })
        })?;
        Ok(row)
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, path, status, created_ms, updated_ms FROM projects ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ProjectRow {
                    id: ProjectId::new(r.get::<_, String>(0)?),
                    name: r.get(1)?,
                    path: PathBuf::from(r.get::<_, String>(2)?),
                    status: r.get(3)?,
                    created_ms: r.get::<_, i64>(4)? as u64,
                    updated_ms: r.get::<_, i64>(5)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_project(&self, id: &ProjectId) -> Result<Option<ProjectRow>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, name, path, status, created_ms, updated_ms FROM projects WHERE id = ?1",
            params![id.as_str()],
            |r| {
                Ok(ProjectRow {
                    id: ProjectId::new(r.get::<_, String>(0)?),
                    name: r.get(1)?,
                    path: PathBuf::from(r.get::<_, String>(2)?),
                    status: r.get(3)?,
                    created_ms: r.get::<_, i64>(4)? as u64,
                    updated_ms: r.get::<_, i64>(5)? as u64,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn find_project_by_path(&self, path: &Path) -> Result<Option<ProjectRow>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, name, path, status, created_ms, updated_ms FROM projects WHERE path = ?1",
            params![path.to_string_lossy()],
            |r| {
                Ok(ProjectRow {
                    id: ProjectId::new(r.get::<_, String>(0)?),
                    name: r.get(1)?,
                    path: PathBuf::from(r.get::<_, String>(2)?),
                    status: r.get(3)?,
                    created_ms: r.get::<_, i64>(4)? as u64,
                    updated_ms: r.get::<_, i64>(5)? as u64,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn set_project_status(&self, id: &ProjectId, status: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE projects SET status = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), status, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("project {}", id.as_str())));
        }
        Ok(())
    }

    pub fn delete_project(&self, id: &ProjectId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        // Detach dependents rather than leaving dangling references: sessions keep
        // existing, only their project link is cleared.
        tx.execute(
            "UPDATE sessions SET project_id = NULL WHERE project_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE session_workspaces SET project_id = NULL WHERE project_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE artifacts SET project_id = NULL WHERE project_id = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM projects WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("project {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    // ---- relationships -------------------------------------------------

    /// Insert or refresh a relation's identity. Names match case-insensitively inside
    /// (user, profile, kind); an existing row keeps its closeness, notes, aliases and facts.
    pub fn upsert_relation(
        &self,
        user: &UserId,
        profile: &ProfileId,
        kind: &str,
        name: &str,
        now_ms: u64,
    ) -> Result<RelationRow> {
        let kind = kind.trim().to_lowercase();
        let name = name.trim();
        if kind.is_empty() || name.is_empty() {
            return Err(StoreError::Parse(
                "relation kind and name are required".into(),
            ));
        }
        let id = RelationId::generate();
        self.lock().execute(
            "INSERT INTO relations (id, user, profile, kind, name, aliases, closeness, notes,
                                    last_seen_ms, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, '[]', 0, '', NULL, ?6, ?7)
             ON CONFLICT DO UPDATE SET updated_ms = excluded.updated_ms",
            params![
                id.as_str(),
                user.as_str(),
                profile.as_str(),
                kind,
                name,
                now_ms as i64,
                now_ms as i64
            ],
        )?;
        self.get_relation(user, profile, &kind, name)?
            .ok_or_else(|| StoreError::NotFound(format!("relation {name}")))
    }

    pub fn get_relation(
        &self,
        user: &UserId,
        profile: &ProfileId,
        kind: &str,
        name: &str,
    ) -> Result<Option<RelationRow>> {
        let kind = kind.trim().to_lowercase();
        let needle = name.trim();
        if kind.is_empty() || needle.is_empty() {
            return Ok(None);
        }
        let conn = self.lock();
        let exact = conn
            .query_row(
                "SELECT id, user, profile, kind, name, aliases, closeness, notes,
                        last_seen_ms, created_ms, updated_ms
                 FROM relations
                 WHERE user = ?1 AND profile = ?2 AND kind = ?3 AND lower(name) = lower(?4)",
                params![user.as_str(), profile.as_str(), kind, needle],
                relation_from_row,
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let needle_lower = needle.to_lowercase();
        let mut stmt = conn.prepare(
            "SELECT id, user, profile, kind, name, aliases, closeness, notes,
                    last_seen_ms, created_ms, updated_ms
             FROM relations
             WHERE user = ?1 AND profile = ?2 AND kind = ?3
             ORDER BY closeness DESC, last_seen_ms DESC NULLS LAST, lower(name) ASC",
        )?;
        let rows = stmt
            .query_map(
                params![user.as_str(), profile.as_str(), kind],
                relation_from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().find(|row| {
            row.aliases
                .iter()
                .any(|alias| alias.trim().to_lowercase() == needle_lower)
        }))
    }

    /// Closest first, then most recently seen, then alphabetical. Context assembly takes the
    /// head of this list, so the ordering is what decides who Vikram thinks about by default.
    pub fn list_relations(&self, user: &UserId, profile: &ProfileId) -> Result<Vec<RelationRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, user, profile, kind, name, aliases, closeness, notes,
                    last_seen_ms, created_ms, updated_ms
             FROM relations
             WHERE user = ?1 AND profile = ?2
             ORDER BY closeness DESC, last_seen_ms DESC NULLS LAST, lower(name) ASC",
        )?;
        let rows = stmt
            .query_map(params![user.as_str(), profile.as_str()], relation_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn touch_relation(&self, id: &RelationId, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE relations SET last_seen_ms = ?2, updated_ms = ?2 WHERE id = ?1",
            params![id.as_str(), now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("relation {}", id.as_str())));
        }
        Ok(())
    }

    /// Set how close a relation is. Clamped to -100..=100 so a caller cannot poison ordering.
    pub fn set_relation_closeness(
        &self,
        id: &RelationId,
        closeness: i32,
        now_ms: u64,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE relations SET closeness = ?2, updated_ms = ?3 WHERE id = ?1",
            params![
                id.as_str(),
                closeness.clamp(-100, 100) as i64,
                now_ms as i64
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("relation {}", id.as_str())));
        }
        Ok(())
    }

    /// Replace the alias list. Aliases are how "mom" resolves to the stored name later.
    pub fn set_relation_aliases(
        &self,
        id: &RelationId,
        aliases: &[String],
        now_ms: u64,
    ) -> Result<()> {
        let encoded = serde_json::to_string(aliases)?;
        let changed = self.lock().execute(
            "UPDATE relations SET aliases = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), encoded, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("relation {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_relation_notes(&self, id: &RelationId, notes: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE relations SET notes = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), notes.trim(), now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("relation {}", id.as_str())));
        }
        Ok(())
    }

    /// Record one assertion about a relation. `source` is `observed`, `told` or `inferred`;
    /// anything else is rejected so downstream code can trust the column.
    pub fn set_relation_fact(
        &self,
        relation: &RelationId,
        key: &str,
        value: &str,
        confidence: f64,
        source: &str,
        now_ms: u64,
    ) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            return Err(StoreError::Parse("relation fact key is required".into()));
        }
        if !matches!(source, "observed" | "told" | "inferred") {
            return Err(StoreError::Parse(format!(
                "unknown relation fact source: {source}"
            )));
        }
        let exists = self.lock().query_row(
            "SELECT 1 FROM relations WHERE id = ?1",
            params![relation.as_str()],
            |r| r.get::<_, i64>(0),
        );
        if exists.optional()?.is_none() {
            return Err(StoreError::NotFound(format!(
                "relation {}",
                relation.as_str()
            )));
        }
        self.lock().execute(
            "INSERT INTO relation_facts
                (relation, key, value, confidence, source, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(relation, key) DO UPDATE SET
                value = excluded.value,
                confidence = excluded.confidence,
                source = excluded.source,
                updated_ms = excluded.updated_ms",
            params![
                relation.as_str(),
                key,
                value,
                confidence.clamp(0.0, 1.0),
                source,
                now_ms as i64
            ],
        )?;
        Ok(())
    }

    pub fn relation_facts(&self, relation: &RelationId) -> Result<Vec<RelationFactRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT relation, key, value, confidence, source, created_ms, updated_ms
             FROM relation_facts WHERE relation = ?1
             ORDER BY updated_ms DESC, key ASC",
        )?;
        let rows = stmt
            .query_map(params![relation.as_str()], |r| {
                Ok(RelationFactRow {
                    relation: RelationId::new(r.get::<_, String>(0)?),
                    key: r.get(1)?,
                    value: r.get(2)?,
                    confidence: r.get(3)?,
                    source: r.get(4)?,
                    created_ms: r.get::<_, i64>(5)? as u64,
                    updated_ms: r.get::<_, i64>(6)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_relation_fact(&self, relation: &RelationId, key: &str) -> Result<bool> {
        let key = key.trim();
        if key.is_empty() {
            return Err(StoreError::Parse("relation fact key is required".into()));
        }
        let deleted = self.lock().execute(
            "DELETE FROM relation_facts WHERE relation = ?1 AND key = ?2",
            params![relation.as_str(), key],
        )?;
        Ok(deleted > 0)
    }

    pub fn delete_relation(&self, id: &RelationId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM relation_facts WHERE relation = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM relations WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("relation {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    /// Render the head of the relationship table as a compact prompt block. Empty when the
    /// profile knows nobody, so callers can concatenate without a special case.
    pub fn relation_context(
        &self,
        user: &UserId,
        profile: &ProfileId,
        max_relations: usize,
        now_ms: u64,
    ) -> Result<String> {
        let mut out = String::new();
        for relation in self
            .list_relations(user, profile)?
            .into_iter()
            .take(max_relations)
        {
            let seen = match relation.last_seen_ms {
                Some(ts) => format!(", last seen {}", humanize_age(now_ms, ts)),
                None => String::new(),
            };
            let aliases = if relation.aliases.is_empty() {
                String::new()
            } else {
                format!(", aka {}", relation.aliases.join(", "))
            };
            out.push_str(&format!(
                "\n- {} — {} (closeness {}{}){}",
                relation.name, relation.kind, relation.closeness, seen, aliases
            ));
            for fact in self.relation_facts(&relation.id)?.into_iter().take(6) {
                let inferred = if fact.source == "inferred" {
                    " (inferred)"
                } else {
                    ""
                };
                // Same 30-day half-life the `relation` tool applies on read: stored confidence
                // is never rewritten, so age discounts it here rather than losing the fact.
                const HALF_LIFE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
                let halvings = now_ms.saturating_sub(fact.updated_ms) / HALF_LIFE_MS;
                let effective = fact.confidence * 0.5f64.powi(halvings.min(20) as i32);
                let stale = if effective < fact.confidence {
                    format!(" (confidence {effective:.2})")
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "\n  - {}: {}{}{}",
                    fact.key, fact.value, inferred, stale
                ));
            }
        }
        if out.is_empty() {
            return Ok(String::new());
        }
        Ok(format!("## People and projects the user knows{out}"))
    }

    // ---- session workspaces --------------------------------------------

    pub fn set_session_workspace(
        &self,
        session: &SessionId,
        mode: &str,
        workspace_path: Option<&Path>,
        project_id: Option<&ProjectId>,
        now_ms: u64,
    ) -> Result<()> {
        // The upsert would happily materialize a row for a session that does not exist —
        // there are no foreign keys, so check first.
        if self.get_session(session)?.is_none() {
            return Err(StoreError::NotFound(format!(
                "session {}",
                session.as_str()
            )));
        }
        self.lock().execute(
            "INSERT INTO session_workspaces (session, mode, workspace_path, project_id, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(session) DO UPDATE SET mode = excluded.mode, workspace_path = excluded.workspace_path,
               project_id = excluded.project_id, updated_ms = excluded.updated_ms",
            params![
                session.as_str(),
                mode,
                workspace_path.map(|p| p.to_string_lossy().to_string()),
                project_id.map(|p| p.as_str().to_owned()),
                now_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_session_workspace(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionWorkspaceRow>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT session, mode, workspace_path, project_id, created_ms, updated_ms
             FROM session_workspaces WHERE session = ?1",
            params![session.as_str()],
            |r| {
                Ok(SessionWorkspaceRow {
                    session: SessionId::new(r.get::<_, String>(0)?),
                    mode: r.get(1)?,
                    workspace_path: r.get::<_, Option<String>>(2)?.map(PathBuf::from),
                    project_id: r.get::<_, Option<String>>(3)?.map(ProjectId::new),
                    created_ms: r.get::<_, i64>(4)? as u64,
                    updated_ms: r.get::<_, i64>(5)? as u64,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Every live session→workspace binding as `(session, path)`. A fork inherits the source's
    /// `workspace_path` verbatim, so deleting a session's managed directory is only safe once no
    /// surviving binding still resolves inside it — this is how callers ask that question.
    pub fn session_workspace_paths(&self) -> Result<Vec<(SessionId, PathBuf)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT session, workspace_path FROM session_workspaces WHERE workspace_path IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    SessionId::new(r.get::<_, String>(0)?),
                    PathBuf::from(r.get::<_, String>(1)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- session plans ---------------------------------------------------

    /// Replace a session's stored plan. `steps` is the JSON checklist the runtime serializes;
    /// the store keeps it opaque so the plan's shape stays the runtime's business.
    pub fn set_session_plan(
        &self,
        session: &SessionId,
        revision: u64,
        steps: &str,
        now_ms: u64,
    ) -> Result<()> {
        let conn = self.lock();
        // Like `set_session_workspace`, a plan for a session that does not exist is a caller
        // bug, not a row to keep: the upsert would otherwise orphan `session_plans` forever.
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            params![session.as_str()],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(StoreError::NotFound(format!(
                "session {}",
                session.as_str()
            )));
        }
        conn.execute(
            "INSERT INTO session_plans (session, revision, steps, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session) DO UPDATE SET revision = excluded.revision,
               steps = excluded.steps, updated_ms = excluded.updated_ms",
            params![session.as_str(), revision as i64, steps, now_ms as i64],
        )?;
        Ok(())
    }

    /// The stored plan as `(revision, steps_json)`, or `None` when the session never wrote one.
    pub fn session_plan(&self, session: &SessionId) -> Result<Option<(u64, String)>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT revision, steps FROM session_plans WHERE session = ?1",
            params![session.as_str()],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    // ---- artifacts ------------------------------------------------------

    /// Register an artifact and return the row id that now holds it. A session that already has an
    /// artifact with the same checksum and kind is updated in place, so a worker that reports the
    /// same result twice does not create a second index entry. A `None` checksum never dedupes:
    /// unknown content must not collapse unrelated files together.
    pub fn register_artifact(&self, row: &ArtifactRow) -> Result<String> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<String> = match row.checksum.as_deref() {
            Some(checksum) => tx
                .query_row(
                    "SELECT id FROM artifacts WHERE session = ?1 AND checksum = ?2 AND kind = ?3 LIMIT 1",
                    params![row.session.as_str(), checksum, row.kind],
                    |r| r.get(0),
                )
                .optional()?,
            None => None,
        };
        if let Some(id) = existing {
            tx.execute(
                "UPDATE artifacts SET project_id = ?2, bot_id = ?3, name = ?4, path = ?5,
                   mime = ?6, size = ?7, source = ?8, updated_ms = ?9 WHERE id = ?1",
                params![
                    id,
                    row.project_id.as_ref().map(|p| p.as_str().to_owned()),
                    row.bot.as_ref().map(|b| b.as_str().to_owned()),
                    row.name,
                    row.path.to_string_lossy(),
                    row.mime,
                    row.size as i64,
                    row.source,
                    row.updated_ms as i64,
                ],
            )?;
            tx.commit()?;
            return Ok(id);
        }
        tx.execute(
            "INSERT INTO artifacts (id, session, project_id, bot_id, name, path, kind, mime, size, checksum, source, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(path, session) DO UPDATE SET name = excluded.name,
               kind = excluded.kind, mime = excluded.mime, size = excluded.size,
               checksum = excluded.checksum, source = excluded.source, updated_ms = excluded.updated_ms",
            params![
                row.id,
                row.session.as_str(),
                row.project_id.as_ref().map(|p| p.as_str().to_owned()),
                row.bot.as_ref().map(|b| b.as_str().to_owned()),
                row.name,
                row.path.to_string_lossy(),
                row.kind,
                row.mime,
                row.size as i64,
                row.checksum,
                row.source,
                row.created_ms as i64,
                row.updated_ms as i64,
            ],
        )?;
        // A path conflict updates the row already at that path, so the id to return is the one the
        // database holds rather than the id the caller proposed.
        let id: String = tx.query_row(
            "SELECT id FROM artifacts WHERE path = ?1 AND session = ?2",
            params![row.path.to_string_lossy(), row.session.as_str()],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// List artifacts; `session` filters to one session, `None` lists across all sessions.
    pub fn list_artifacts(&self, session: Option<&SessionId>) -> Result<Vec<ArtifactRow>> {
        self.list_artifacts_page(session, None, 0)
    }

    /// Bounded variant of [`Self::list_artifacts`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_artifacts_page(
        &self,
        session: Option<&SessionId>,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<ArtifactRow>> {
        let conn = self.lock();
        let limit_i64 = limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1);
        let offset_i64 = offset.min(i64::MAX as usize) as i64;
        let (sql, args): (&str, Vec<String>) = match session {
            Some(s) => (
                "SELECT id, session, project_id, bot_id, name, path, kind, mime, size, checksum, source, created_ms, updated_ms
                 FROM artifacts WHERE session = ?1 ORDER BY created_ms DESC LIMIT ?2 OFFSET ?3",
                vec![s.as_str().to_owned()],
            ),
            None => (
                "SELECT id, session, project_id, bot_id, name, path, kind, mime, size, checksum, source, created_ms, updated_ms
                 FROM artifacts ORDER BY created_ms DESC LIMIT ?1 OFFSET ?2",
                vec![],
            ),
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = if args.is_empty() {
            stmt.query_map(params![limit_i64, offset_i64], map_artifact)?
        } else {
            stmt.query_map(params![args[0], limit_i64, offset_i64], map_artifact)?
        };
        let out = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(out)
    }

    pub fn remove_artifact(&self, id: &str) -> Result<bool> {
        let n = self
            .lock()
            .execute("DELETE FROM artifacts WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// One artifact by its id, across sessions. A worker's result is consumed through this — the
    /// orchestrator holds a reference, not the content, so reading it back starts here.
    pub fn get_artifact(&self, id: &str) -> Result<Option<ArtifactRow>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, session, project_id, bot_id, name, path, kind, mime, size, checksum, source, created_ms, updated_ms
             FROM artifacts WHERE id = ?1",
            params![id],
            map_artifact,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Compare a session's artifact rows with the filesystem. Only a cheap `metadata` call is made:
    /// a vanished path is reported as missing, a size mismatch as changed, and a file is never
    /// opened, so verifying a large artifact index stays cheap.
    pub fn verify_artifacts(&self, session: &SessionId) -> Result<Vec<ArtifactIssue>> {
        let mut issues = Vec::new();
        for row in self.list_artifacts(Some(session))? {
            let reason = match std::fs::metadata(&row.path) {
                Ok(meta) => {
                    let size = meta.len();
                    if size == row.size {
                        continue;
                    }
                    format!("size changed: recorded {}, found {size}", row.size)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => "missing".to_owned(),
                Err(err) => format!("unreadable: {err}"),
            };
            issues.push(ArtifactIssue {
                artifact_id: row.id,
                path: row.path,
                reason,
            });
        }
        Ok(issues)
    }

    // ---- file changes ---------------------------------------------------

    pub fn record_file_change(&self, row: &FileChangeRow) -> Result<()> {
        self.lock().execute(
            "INSERT INTO file_changes (id, session, bot_id, path, operation, checksum_before, checksum_after, size, checkpoint_path, ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.id,
                row.session.as_str(),
                row.bot.as_ref().map(|b| b.as_str().to_owned()),
                row.path.to_string_lossy(),
                row.operation,
                row.checksum_before,
                row.checksum_after,
                row.size.map(|s| s as i64),
                row.checkpoint_path.as_ref().map(|p| p.to_string_lossy().to_string()),
                row.ts_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_file_changes(&self, session: &SessionId) -> Result<Vec<FileChangeRow>> {
        self.list_file_changes_page(session, None, 0)
    }

    /// Bounded variant of [`Self::list_file_changes`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_file_changes_page(
        &self,
        session: &SessionId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<FileChangeRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session, bot_id, path, operation, checksum_before, checksum_after, size, checkpoint_path, ts_ms
             FROM file_changes WHERE session = ?1 ORDER BY ts_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    session.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                |r| {
                    Ok(FileChangeRow {
                        id: r.get(0)?,
                        session: SessionId::new(r.get::<_, String>(1)?),
                        bot: r.get::<_, Option<String>>(2)?.map(BotId::new),
                        path: PathBuf::from(r.get::<_, String>(3)?),
                        operation: r.get(4)?,
                        checksum_before: r.get(5)?,
                        checksum_after: r.get(6)?,
                        size: r.get::<_, Option<i64>>(7)?.map(|s| s as u64),
                        checkpoint_path: r.get::<_, Option<String>>(8)?.map(PathBuf::from),
                        ts_ms: r.get::<_, i64>(9)? as u64,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- usage ----------------------------------------------------------

    pub fn record_usage(&self, row: &UsageRow) -> Result<()> {
        self.lock().execute(
            "INSERT INTO usage (session, ts_ms, model, prompt_tokens, completion_tokens, total_tokens, measured, cache_read_tokens, cache_write_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.session.as_str(),
                row.ts_ms as i64,
                row.model,
                row.prompt_tokens as i64,
                row.completion_tokens as i64,
                row.total_tokens as i64,
                row.measured as i64,
                row.cache_read_tokens as i64,
                row.cache_write_tokens as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_usage(&self, session: &SessionId) -> Result<Vec<UsageRow>> {
        self.list_usage_page(session, None, 0)
    }

    /// Bounded variant of [`Self::list_usage`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_usage_page(
        &self,
        session: &SessionId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<UsageRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session, ts_ms, model, prompt_tokens, completion_tokens, total_tokens, measured,
                    COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0)
             FROM usage WHERE session = ?1 ORDER BY ts_ms ASC, id ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    session.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                |r| {
                    Ok(UsageRow {
                        id: r.get(0)?,
                        session: SessionId::new(r.get::<_, String>(1)?),
                        ts_ms: r.get::<_, i64>(2)? as u64,
                        model: r.get(3)?,
                        prompt_tokens: r.get::<_, i64>(4)? as u64,
                        completion_tokens: r.get::<_, i64>(5)? as u64,
                        total_tokens: r.get::<_, i64>(6)? as u64,
                        measured: r.get::<_, i64>(7)? != 0,
                        cache_read_tokens: r.get::<_, i64>(8)? as u64,
                        cache_write_tokens: r.get::<_, i64>(9)? as u64,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn usage_totals(&self, session: &SessionId) -> Result<UsageTotals> {
        let conn = self.lock();
        let totals = conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(measured), 0),
                    COALESCE(SUM(prompt_tokens), 0),
                    COALESCE(SUM(completion_tokens), 0),
                    COALESCE(SUM(total_tokens), 0),
                    COALESCE(SUM(COALESCE(cache_read_tokens, 0)), 0),
                    COALESCE(SUM(COALESCE(cache_write_tokens, 0)), 0)
             FROM usage WHERE session = ?1",
            params![session.as_str()],
            |r| {
                Ok(UsageTotals {
                    requests: r.get::<_, i64>(0)? as u64,
                    measured_requests: r.get::<_, i64>(1)? as u64,
                    prompt_tokens: r.get::<_, i64>(2)? as u64,
                    completion_tokens: r.get::<_, i64>(3)? as u64,
                    total_tokens: r.get::<_, i64>(4)? as u64,
                    cache_read_tokens: r.get::<_, i64>(5)? as u64,
                    cache_write_tokens: r.get::<_, i64>(6)? as u64,
                })
            },
        )?;
        Ok(totals)
    }

    /// Account-wide totals, for the monitoring view that spans every session.
    pub fn usage_grand_totals(&self) -> Result<UsageTotals> {
        let conn = self.lock();
        let totals = conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(measured), 0),
                    COALESCE(SUM(prompt_tokens), 0),
                    COALESCE(SUM(completion_tokens), 0),
                    COALESCE(SUM(total_tokens), 0),
                    COALESCE(SUM(COALESCE(cache_read_tokens, 0)), 0),
                    COALESCE(SUM(COALESCE(cache_write_tokens, 0)), 0)
             FROM usage",
            [],
            |r| {
                Ok(UsageTotals {
                    requests: r.get::<_, i64>(0)? as u64,
                    measured_requests: r.get::<_, i64>(1)? as u64,
                    prompt_tokens: r.get::<_, i64>(2)? as u64,
                    completion_tokens: r.get::<_, i64>(3)? as u64,
                    total_tokens: r.get::<_, i64>(4)? as u64,
                    cache_read_tokens: r.get::<_, i64>(5)? as u64,
                    cache_write_tokens: r.get::<_, i64>(6)? as u64,
                })
            },
        )?;
        Ok(totals)
    }

    // ---- bots ----------------------------------------------------------

    pub fn save_bot(&self, row: &BotRow) -> Result<()> {
        self.lock().execute(
            "INSERT INTO bots (id, name, role, description, icon, created_ms, soul)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name, role = excluded.role,
               description = excluded.description, icon = excluded.icon,
               soul = excluded.soul",
            params![
                row.id.as_str(),
                row.name,
                row.role,
                row.description,
                row.icon,
                row.created_ms as i64,
                row.soul
            ],
        )?;
        Ok(())
    }

    pub fn list_bots(&self) -> Result<Vec<BotRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, role, description, icon, created_ms, soul FROM bots \
             ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(BotRow {
                    id: BotId::new(row.get::<_, String>(0)?),
                    name: row.get(1)?,
                    role: row.get(2)?,
                    description: row.get(3)?,
                    icon: row.get(4)?,
                    created_ms: row.get::<_, i64>(5)? as u64,
                    soul: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_bot(&self, id: &BotId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        // Detach dependents rather than leaving dangling bot references, the same way
        // delete_project clears project links: sessions keep existing, only their bot link is gone.
        tx.execute(
            "UPDATE sessions SET bot_id = NULL WHERE bot_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE artifacts SET bot_id = NULL WHERE bot_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE file_changes SET bot_id = NULL WHERE bot_id = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM bots WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("bot {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    // ---- users ----------------------------------------------------------

    pub fn create_user(&self, name: &str, now_ms: u64) -> Result<UserRow> {
        self.create_user_with_role(name, "user", now_ms)
    }

    /// Create a user with the role the web login should honour. Existing callers keep the plain
    /// [`create_user`](Self::create_user), which is a `user`.
    pub fn create_user_with_role(&self, name: &str, role: &str, now_ms: u64) -> Result<UserRow> {
        let row = UserRow {
            id: UserId::generate(),
            name: name.to_owned(),
            role: role.to_owned(),
            has_password: false,
            created_ms: now_ms,
            updated_ms: now_ms,
        };
        self.lock().execute(
            "INSERT INTO users (id, name, role, created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                row.id.as_str(),
                row.name,
                row.role,
                row.created_ms as i64,
                row.updated_ms as i64
            ],
        )?;
        Ok(row)
    }

    /// The user named `name` and the verifier to check a password against, if that user can log in.
    /// Duplicate names are refused when a password is set, so the oldest row is the account.
    pub fn find_user_credential(&self, name: &str) -> Result<Option<UserCredential>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, role, created_ms, updated_ms, password_salt, password_hash, \
             password_iters FROM users WHERE name = ?1 AND password_hash IS NOT NULL \
             ORDER BY created_ms ASC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![name])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let salt: Option<String> = row.get(5)?;
        let hash: Option<String> = row.get(6)?;
        let iterations: Option<i64> = row.get(7)?;
        let (Some(password_salt), Some(password_hash), Some(password_iters)) =
            (salt, hash, iterations)
        else {
            return Ok(None);
        };
        Ok(Some(UserCredential {
            user: UserRow {
                id: UserId::new(row.get::<_, String>(0)?),
                name: row.get(1)?,
                role: row.get(2)?,
                has_password: true,
                created_ms: row.get::<_, i64>(3)? as u64,
                updated_ms: row.get::<_, i64>(4)? as u64,
            },
            password_salt,
            password_hash,
            password_iters: password_iters.max(1) as u32,
        }))
    }

    /// The oldest user with this name, password or not. Used to resolve "id or name" on the CLI.
    pub fn find_user_by_name(&self, name: &str) -> Result<Option<UserRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, role, password_hash IS NOT NULL, created_ms, updated_ms \
             FROM users WHERE name = ?1 ORDER BY created_ms ASC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![name])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(UserRow {
            id: UserId::new(row.get::<_, String>(0)?),
            name: row.get(1)?,
            role: row.get(2)?,
            has_password: row.get::<_, i64>(3)? != 0,
            created_ms: row.get::<_, i64>(4)? as u64,
            updated_ms: row.get::<_, i64>(5)? as u64,
        }))
    }

    pub fn set_user_role(&self, id: &UserId, role: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE users SET role = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), role, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("user {}", id.as_str())));
        }
        Ok(())
    }

    /// Store a password verifier. `role` is changed only when given, so a password reset does not
    /// silently demote an owner.
    pub fn set_user_password(
        &self,
        id: &UserId,
        salt: &str,
        hash: &str,
        iterations: u32,
        role: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE users SET password_salt = ?2, password_hash = ?3, password_iters = ?4, \
             role = COALESCE(?5, role), updated_ms = ?6 WHERE id = ?1",
            params![
                id.as_str(),
                salt,
                hash,
                iterations as i64,
                role,
                now_ms as i64
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("user {}", id.as_str())));
        }
        Ok(())
    }

    /// Whether another account already logs in under `name`. Two users may share a display name,
    /// but two *accounts* cannot: the login form has nothing else to disambiguate them.
    pub fn name_taken_by_another_account(&self, name: &str, id: &UserId) -> Result<bool> {
        let taken: i64 = self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE name = ?1 AND id <> ?2 \
             AND password_hash IS NOT NULL)",
            params![name, id.as_str()],
            |row| row.get(0),
        )?;
        Ok(taken != 0)
    }

    pub fn has_web_accounts(&self) -> Result<bool> {
        let exists: i64 = self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE password_hash IS NOT NULL)",
            [],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    pub fn list_users(&self) -> Result<Vec<UserRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, role, password_hash IS NOT NULL, created_ms, updated_ms \
             FROM users ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(UserRow {
                    id: UserId::new(row.get::<_, String>(0)?),
                    name: row.get(1)?,
                    role: row.get(2)?,
                    has_password: row.get::<_, i64>(3)? != 0,
                    created_ms: row.get::<_, i64>(4)? as u64,
                    updated_ms: row.get::<_, i64>(5)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_user(&self, id: &UserId) -> Result<Option<UserRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, role, password_hash IS NOT NULL, created_ms, updated_ms \
                 FROM users WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(UserRow {
                id: UserId::new(row.get::<_, String>(0)?),
                name: row.get(1)?,
                role: row.get(2)?,
                has_password: row.get::<_, i64>(3)? != 0,
                created_ms: row.get::<_, i64>(4)? as u64,
                updated_ms: row.get::<_, i64>(5)? as u64,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn update_user(&self, id: &UserId, name: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE users SET name = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), name, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("user {}", id.as_str())));
        }
        Ok(())
    }

    pub fn delete_user(&self, id: &UserId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        // Cascade: profiles, sessions (with journals), entities owned by this user.
        // Profiles
        let profile_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM profiles WHERE user_id = ?1")?;

            stmt.query_map(params![id.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for pid in &profile_ids {
            // Cascade sessions belonging to this profile.
            let prof_session_ids: Vec<String> = {
                let mut stmt = tx.prepare("SELECT id FROM sessions WHERE profile_id = ?1")?;
                stmt.query_map(params![pid], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for sid in &prof_session_ids {
                tx.execute("DELETE FROM journal WHERE session = ?1", params![sid])?;
                tx.execute(
                    "DELETE FROM session_compaction WHERE session = ?1",
                    params![sid],
                )?;
                tx.execute(
                    "UPDATE hive_sessions SET session_id = NULL WHERE session_id = ?1",
                    params![sid],
                )?;
                tx.execute(
                    "UPDATE tickets SET session_id = NULL WHERE session_id = ?1",
                    params![sid],
                )?;
                tx.execute(
                    "DELETE FROM session_workspaces WHERE session = ?1",
                    params![sid],
                )?;
                tx.execute("DELETE FROM artifacts WHERE session = ?1", params![sid])?;
                tx.execute("DELETE FROM file_changes WHERE session = ?1", params![sid])?;
                tx.execute("DELETE FROM session_plans WHERE session = ?1", params![sid])?;
                tx.execute("DELETE FROM usage WHERE session = ?1", params![sid])?;
                // FTS5 is best-effort: the table may not exist where the virtual table is unavailable.
                let _ = tx.execute("DELETE FROM session_fts WHERE session = ?1", params![sid]);
                tx.execute(
                    "UPDATE sessions SET parent_session = NULL WHERE parent_session = ?1",
                    params![sid],
                )?;
                tx.execute(
                    "UPDATE sessions SET forked_from = NULL WHERE forked_from = ?1",
                    params![sid],
                )?;
                tx.execute("DELETE FROM sessions WHERE id = ?1", params![sid])?;
                tx.execute(
                    "DELETE FROM workers WHERE session = ?1 OR parent = ?1",
                    params![sid],
                )?;
            }
            // Cascade hive sessions belonging to this profile.
            let prof_hive_ids: Vec<String> = {
                let mut stmt = tx.prepare("SELECT id FROM hive_sessions WHERE profile_id = ?1")?;
                stmt.query_map(params![pid], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for hid in &prof_hive_ids {
                tx.execute("DELETE FROM hive_messages WHERE hive = ?1", params![hid])?;
                tx.execute(
                    "DELETE FROM hive_participants WHERE hive = ?1",
                    params![hid],
                )?;
                tx.execute(
                    "UPDATE tickets SET hive_id = NULL WHERE hive_id = ?1",
                    params![hid],
                )?;
                tx.execute("DELETE FROM hive_sessions WHERE id = ?1", params![hid])?;
            }
            tx.execute(
                // Private entities die with their profile. Nulling the owner promoted
                // them to machine-wide rows, so another profile inherited the deleted
                // user's agents (soul text, model, role).
                "DELETE FROM entities WHERE profile_id = ?1",
                params![pid],
            )?;
            tx.execute(
                "DELETE FROM relation_facts WHERE relation IN (SELECT id FROM relations WHERE profile = ?1)",
                params![pid],
            )?;
            tx.execute("DELETE FROM relations WHERE profile = ?1", params![pid])?;
            tx.execute(
                "UPDATE active_identity SET profile_id = NULL WHERE profile_id = ?1",
                params![pid],
            )?;
            tx.execute("DELETE FROM profiles WHERE id = ?1", params![pid])?;
        }
        // Hive sessions owned by this user
        let hive_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM hive_sessions WHERE owner_user = ?1")?;

            stmt.query_map(params![id.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for hid in &hive_ids {
            tx.execute("DELETE FROM hive_messages WHERE hive = ?1", params![hid])?;
            tx.execute(
                "DELETE FROM hive_participants WHERE hive = ?1",
                params![hid],
            )?;
            tx.execute(
                "UPDATE tickets SET hive_id = NULL WHERE hive_id = ?1",
                params![hid],
            )?;
            tx.execute("DELETE FROM hive_sessions WHERE id = ?1", params![hid])?;
        }
        // Entities owned by this user (keep shared ones with NULL owner). Their references in
        // hives/tickets/assignments/active_identity must detach exactly like `delete_entity`.
        let owned_entity_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM entities WHERE owner_user = ?1")?;
            stmt.query_map(params![id.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for eid in &owned_entity_ids {
            tx.execute(
                "DELETE FROM hive_participants WHERE entity = ?1",
                params![eid],
            )?;
            tx.execute(
                "UPDATE ticket_participants SET entity_id = NULL WHERE entity_id = ?1",
                params![eid],
            )?;
            tx.execute(
                "UPDATE assignments SET entity_id = NULL WHERE entity_id = ?1",
                params![eid],
            )?;
            tx.execute(
                "UPDATE active_identity SET main_agent = NULL WHERE main_agent = ?1",
                params![eid],
            )?;
        }
        tx.execute(
            "DELETE FROM entities WHERE owner_user = ?1",
            params![id.as_str()],
        )?;
        // Sessions belonging to this user (via user_id column)
        let session_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM sessions WHERE user_id = ?1")?;

            stmt.query_map(params![id.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for sid in &session_ids {
            tx.execute("DELETE FROM journal WHERE session = ?1", params![sid])?;
            tx.execute(
                "DELETE FROM session_compaction WHERE session = ?1",
                params![sid],
            )?;
            tx.execute(
                "UPDATE hive_sessions SET session_id = NULL WHERE session_id = ?1",
                params![sid],
            )?;
            tx.execute(
                "UPDATE tickets SET session_id = NULL WHERE session_id = ?1",
                params![sid],
            )?;
            tx.execute(
                "DELETE FROM session_workspaces WHERE session = ?1",
                params![sid],
            )?;
            tx.execute("DELETE FROM artifacts WHERE session = ?1", params![sid])?;
            tx.execute("DELETE FROM file_changes WHERE session = ?1", params![sid])?;
            tx.execute("DELETE FROM session_plans WHERE session = ?1", params![sid])?;
            tx.execute("DELETE FROM usage WHERE session = ?1", params![sid])?;
            // Same orphan rule as `delete_session`: workers of a deleted session must not be
            // resumed on the next boot.
            tx.execute("DELETE FROM workers WHERE session = ?1", params![sid])?;
            // FTS5 is best-effort: the table may not exist where the virtual table is unavailable.
            let _ = tx.execute("DELETE FROM session_fts WHERE session = ?1", params![sid]);
            tx.execute(
                "UPDATE sessions SET parent_session = NULL WHERE parent_session = ?1",
                params![sid],
            )?;
            tx.execute(
                "UPDATE sessions SET forked_from = NULL WHERE forked_from = ?1",
                params![sid],
            )?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", params![sid])?;
        }
        tx.execute(
            "UPDATE ticket_participants SET user_id = NULL WHERE user_id = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM users WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("user {}", id.as_str())));
        }
        // Fix active_identity if it pointed at this user
        tx.execute(
            "UPDATE active_identity SET user_id = NULL, profile_id = NULL, main_agent = NULL WHERE user_id = ?1",
            params![id.as_str()],
        )?;
        // A presence binding follows its session: drop any left pointing at a row this cascade
        // removed, so the scope's next resolution creates a fresh conversation.
        tx.execute(
            "DELETE FROM presence_sessions WHERE session_id NOT IN (SELECT id FROM sessions)",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- profiles -------------------------------------------------------

    pub fn create_profile(&self, user: &UserId, name: &str, now_ms: u64) -> Result<ProfileRow> {
        let row = ProfileRow {
            id: ProfileId::generate(),
            user: user.clone(),
            name: name.to_owned(),
            created_ms: now_ms,
            updated_ms: now_ms,
        };
        self.lock().execute(
            "INSERT INTO profiles (id, user_id, name, created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![row.id.as_str(), row.user.as_str(), row.name, row.created_ms as i64, row.updated_ms as i64],
        )?;
        Ok(row)
    }

    pub fn list_profiles(&self) -> Result<Vec<ProfileRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, user_id, name, created_ms, updated_ms FROM profiles ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ProfileRow {
                    id: ProfileId::new(row.get::<_, String>(0)?),
                    user: UserId::new(row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    created_ms: row.get::<_, i64>(3)? as u64,
                    updated_ms: row.get::<_, i64>(4)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_profiles_by_user(&self, user: &UserId) -> Result<Vec<ProfileRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, user_id, name, created_ms, updated_ms FROM profiles WHERE user_id = ?1 ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![user.as_str()], |row| {
                Ok(ProfileRow {
                    id: ProfileId::new(row.get::<_, String>(0)?),
                    user: UserId::new(row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    created_ms: row.get::<_, i64>(3)? as u64,
                    updated_ms: row.get::<_, i64>(4)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_profile(&self, id: &ProfileId) -> Result<Option<ProfileRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, user_id, name, created_ms, updated_ms FROM profiles WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(ProfileRow {
                id: ProfileId::new(row.get::<_, String>(0)?),
                user: UserId::new(row.get::<_, String>(1)?),
                name: row.get(2)?,
                created_ms: row.get::<_, i64>(3)? as u64,
                updated_ms: row.get::<_, i64>(4)? as u64,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn update_profile(&self, id: &ProfileId, name: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE profiles SET name = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), name, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("profile {}", id.as_str())));
        }
        Ok(())
    }

    pub fn delete_profile(&self, id: &ProfileId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        // Sessions belonging to this profile
        let session_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM sessions WHERE profile_id = ?1")?;

            stmt.query_map(params![id.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for sid in &session_ids {
            tx.execute("DELETE FROM journal WHERE session = ?1", params![sid])?;
            tx.execute(
                "DELETE FROM session_compaction WHERE session = ?1",
                params![sid],
            )?;
            tx.execute(
                "UPDATE hive_sessions SET session_id = NULL WHERE session_id = ?1",
                params![sid],
            )?;
            tx.execute(
                "UPDATE tickets SET session_id = NULL WHERE session_id = ?1",
                params![sid],
            )?;
            tx.execute(
                "DELETE FROM session_workspaces WHERE session = ?1",
                params![sid],
            )?;
            tx.execute("DELETE FROM artifacts WHERE session = ?1", params![sid])?;
            tx.execute("DELETE FROM file_changes WHERE session = ?1", params![sid])?;
            tx.execute("DELETE FROM session_plans WHERE session = ?1", params![sid])?;
            tx.execute("DELETE FROM usage WHERE session = ?1", params![sid])?;
            // Same orphan rule as `delete_session`: a worker row whose session is gone would be
            // offered for resume on the next boot with nowhere to report back.
            tx.execute("DELETE FROM workers WHERE session = ?1", params![sid])?;
            // FTS5 is best-effort: the table may not exist where the virtual table is unavailable.
            let _ = tx.execute("DELETE FROM session_fts WHERE session = ?1", params![sid]);
            tx.execute(
                "UPDATE sessions SET parent_session = NULL WHERE parent_session = ?1",
                params![sid],
            )?;
            tx.execute(
                "UPDATE sessions SET forked_from = NULL WHERE forked_from = ?1",
                params![sid],
            )?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", params![sid])?;
        }
        // Private entities die with their profile rather than becoming shared rows.
        tx.execute(
            "DELETE FROM entities WHERE profile_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM relation_facts WHERE relation IN (SELECT id FROM relations WHERE profile = ?1)",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM relations WHERE profile = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE active_identity SET profile_id = NULL WHERE profile_id = ?1",
            params![id.as_str()],
        )?;
        // Hive sessions belonging to this profile
        let hive_ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM hive_sessions WHERE profile_id = ?1")?;

            stmt.query_map(params![id.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for hid in &hive_ids {
            tx.execute("DELETE FROM hive_messages WHERE hive = ?1", params![hid])?;
            tx.execute(
                "DELETE FROM hive_participants WHERE hive = ?1",
                params![hid],
            )?;
            tx.execute(
                "UPDATE tickets SET hive_id = NULL WHERE hive_id = ?1",
                params![hid],
            )?;
            tx.execute("DELETE FROM hive_sessions WHERE id = ?1", params![hid])?;
        }
        let deleted = tx.execute("DELETE FROM profiles WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("profile {}", id.as_str())));
        }
        // Same dangling-binding sweep as `delete_user`: a presence session whose row is gone
        // must not keep its scope bound to a dead id.
        tx.execute(
            "DELETE FROM presence_sessions WHERE session_id NOT IN (SELECT id FROM sessions)",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- entities -------------------------------------------------------

    pub fn save_entity(&self, row: &EntityRow) -> Result<()> {
        self.lock().execute(
            "INSERT INTO entities (id, owner_user, kind, name, slug, title, role, specialization, description, icon, model, profile_id, status, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
               owner_user = excluded.owner_user, kind = excluded.kind, name = excluded.name,
               slug = excluded.slug, title = excluded.title, role = excluded.role,
               specialization = excluded.specialization, description = excluded.description,
               icon = excluded.icon, model = excluded.model, profile_id = excluded.profile_id,
               status = excluded.status, updated_ms = excluded.updated_ms",
            params![
                row.id.as_str(),
                row.owner_user.as_ref().map(|u| u.as_str().to_owned()),
                row.kind.as_str(),
                row.name,
                row.slug,
                row.title,
                row.role,
                row.specialization,
                row.description,
                row.icon,
                row.model,
                row.profile_id.as_ref().map(|p| p.as_str().to_owned()),
                row.status,
                row.created_ms as i64,
                row.updated_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_entities(&self) -> Result<Vec<EntityRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, kind, name, slug, title, role, specialization, description, icon, model, profile_id, status, created_ms, updated_ms
             FROM entities ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], parse_entity_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_entities_by_kind(&self, kind: EntityKind) -> Result<Vec<EntityRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, kind, name, slug, title, role, specialization, description, icon, model, profile_id, status, created_ms, updated_ms
             FROM entities WHERE kind = ?1 ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![kind.as_str()], parse_entity_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// What one profile can invoke: the entities it owns plus the shared machine-wide ones.
    /// `entities.profile_id IS NULL` marks a definition that belongs to the machine rather than
    /// to a single profile, so it stays visible to every profile.
    pub fn list_entities_for_profile(&self, profile: &ProfileId) -> Result<Vec<EntityRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, kind, name, slug, title, role, specialization, description, icon, model, profile_id, status, created_ms, updated_ms
             FROM entities WHERE profile_id = ?1 OR profile_id IS NULL ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![profile.as_str()], parse_entity_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_entity(&self, id: &EntityId) -> Result<Option<EntityRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, kind, name, slug, title, role, specialization, description, icon, model, profile_id, status, created_ms, updated_ms
             FROM entities WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(parse_entity_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn delete_entity(&self, id: &EntityId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM hive_participants WHERE entity = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE ticket_participants SET entity_id = NULL WHERE entity_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE assignments SET entity_id = NULL WHERE entity_id = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE active_identity SET main_agent = NULL WHERE main_agent = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM entities WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("entity {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    // ---- active identity -------------------------------------------------

    pub fn get_active_identity(&self) -> Result<ActiveIdentity> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT user_id, profile_id, main_agent FROM active_identity WHERE singleton = 1",
        )?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Ok(ActiveIdentity {
                user: row.get::<_, Option<String>>(0)?.map(UserId::new),
                profile: row.get::<_, Option<String>>(1)?.map(ProfileId::new),
                main_agent: row.get::<_, Option<String>>(2)?.map(EntityId::new),
            })
        } else {
            Ok(ActiveIdentity::default())
        }
    }

    pub fn set_active_identity(&self, identity: &ActiveIdentity) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO active_identity (singleton, user_id, profile_id, main_agent)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(singleton) DO UPDATE SET
               user_id = excluded.user_id, profile_id = excluded.profile_id, main_agent = excluded.main_agent",
            params![
                identity.user.as_ref().map(|u| u.as_str().to_owned()),
                identity.profile.as_ref().map(|p| p.as_str().to_owned()),
                identity.main_agent.as_ref().map(|e| e.as_str().to_owned()),
            ],
        )?;
        Ok(())
    }

    // ---- hive sessions ---------------------------------------------------

    pub fn create_hive(&self, row: &HiveRow) -> Result<HiveRow> {
        self.lock().execute(
            "INSERT INTO hive_sessions (id, owner_user, profile_id, name, objective, session_id, state, policy, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.id.as_str(),
                row.owner_user.as_str(),
                row.profile_id.as_ref().map(|p| p.as_str().to_owned()),
                row.name,
                row.objective,
                row.session_id.as_ref().map(|s| s.as_str().to_owned()),
                row.state,
                row.policy,
                row.created_ms as i64,
                row.updated_ms as i64,
            ],
        )?;
        Ok(row.clone())
    }

    pub fn list_hives(&self) -> Result<Vec<HiveRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, profile_id, name, objective, session_id, state, policy, created_ms, updated_ms
             FROM hive_sessions ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], parse_hive_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_hives_by_user(&self, user: &UserId) -> Result<Vec<HiveRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, profile_id, name, objective, session_id, state, policy, created_ms, updated_ms
             FROM hive_sessions WHERE owner_user = ?1 ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![user.as_str()], parse_hive_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_hive(&self, id: &HiveId) -> Result<Option<HiveRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_user, profile_id, name, objective, session_id, state, policy, created_ms, updated_ms
             FROM hive_sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(parse_hive_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn update_hive(&self, row: &HiveRow) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE hive_sessions SET owner_user = ?2, profile_id = ?3, name = ?4, objective = ?5, session_id = ?6, state = ?7, policy = ?8, updated_ms = ?9 WHERE id = ?1",
            params![
                row.id.as_str(),
                row.owner_user.as_str(),
                row.profile_id.as_ref().map(|p| p.as_str().to_owned()),
                row.name,
                row.objective,
                row.session_id.as_ref().map(|s| s.as_str().to_owned()),
                row.state,
                row.policy,
                row.updated_ms as i64,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("hive {}", row.id.as_str())));
        }
        Ok(())
    }

    pub fn delete_hive(&self, id: &HiveId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM hive_messages WHERE hive = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM hive_participants WHERE hive = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE tickets SET hive_id = NULL WHERE hive_id = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute(
            "DELETE FROM hive_sessions WHERE id = ?1",
            params![id.as_str()],
        )?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("hive {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_hive_session(
        &self,
        id: &HiveId,
        session: Option<&SessionId>,
        now_ms: u64,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE hive_sessions SET session_id = ?2, updated_ms = ?3 WHERE id = ?1",
            params![
                id.as_str(),
                session.map(|s| s.as_str().to_owned()),
                now_ms as i64
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("hive {}", id.as_str())));
        }
        Ok(())
    }

    // ---- hive participants ----------------------------------------------

    pub fn add_hive_participant(&self, row: &HiveParticipantRow) -> Result<()> {
        self.lock().execute(
            "INSERT OR IGNORE INTO hive_participants (hive, entity, kind, role, joined_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                row.hive.as_str(),
                row.entity.as_str(),
                row.kind.as_str(),
                row.role,
                row.joined_ms as i64
            ],
        )?;
        Ok(())
    }

    pub fn remove_hive_participant(&self, hive: &HiveId, entity: &EntityId) -> Result<()> {
        self.lock().execute(
            "DELETE FROM hive_participants WHERE hive = ?1 AND entity = ?2",
            params![hive.as_str(), entity.as_str()],
        )?;
        Ok(())
    }

    pub fn list_hive_participants(&self, hive: &HiveId) -> Result<Vec<HiveParticipantRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT hive, entity, kind, role, joined_ms FROM hive_participants WHERE hive = ?1 ORDER BY joined_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![hive.as_str()], parse_hive_participant_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every participant row across all hives, oldest join first — the read path for graph
    /// projections that need `member_of` edges without knowing the hive ids.
    pub fn list_all_hive_participants(&self) -> Result<Vec<HiveParticipantRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT hive, entity, kind, role, joined_ms FROM hive_participants ORDER BY joined_ms ASC",
        )?;
        let rows = stmt
            .query_map([], parse_hive_participant_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- hive messages --------------------------------------------------

    pub fn append_hive_message(&self, row: &HiveMessageRow) -> Result<HiveMessageRow> {
        self.lock().execute(
            "INSERT INTO hive_messages (id, hive, sender, sender_kind, content, task_ref, ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                row.id.as_str(),
                row.hive.as_str(),
                row.sender,
                row.sender_kind,
                row.content,
                row.task_ref,
                row.ts_ms as i64,
            ],
        )?;
        Ok(row.clone())
    }

    pub fn list_hive_messages(&self, hive: &HiveId) -> Result<Vec<HiveMessageRow>> {
        self.list_hive_messages_page(hive, None, 0)
    }

    /// Bounded variant of [`Self::list_hive_messages`]: `limit`/`offset` map to SQL
    /// `LIMIT`/`OFFSET`, so a caller paging a long transcript never materializes all of it.
    /// `None` for `limit` reads the whole hive, same as [`Self::list_hive_messages`].
    pub fn list_hive_messages_page(
        &self,
        hive: &HiveId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<HiveMessageRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, hive, sender, sender_kind, content, task_ref, ts_ms
             FROM hive_messages WHERE hive = ?1 ORDER BY ts_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    hive.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                |row| {
                    Ok(HiveMessageRow {
                        id: HiveMessageId::new(row.get::<_, String>(0)?),
                        hive: HiveId::new(row.get::<_, String>(1)?),
                        sender: row.get(2)?,
                        sender_kind: row.get(3)?,
                        content: row.get(4)?,
                        task_ref: row.get(5)?,
                        ts_ms: row.get::<_, i64>(6)? as u64,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- tickets --------------------------------------------------------

    pub fn create_ticket(&self, row: &TicketRow) -> Result<TicketRow> {
        self.lock().execute(
            "INSERT INTO tickets (id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                row.id.as_str(),
                row.owner_key,
                row.owner_kind,
                row.title,
                row.description,
                row.request,
                row.kind,
                row.status,
                row.parent_ticket.as_ref().map(|t| t.as_str().to_owned()),
                row.hive_id.as_ref().map(|h| h.as_str().to_owned()),
                row.session_id.as_ref().map(|s| s.as_str().to_owned()),
                row.strategy,
                row.result,
                row.failure_reason,
                row.created_ms as i64,
                row.updated_ms as i64,
                row.closed_ms.map(|c| c as i64),
                row.priority,
            ],
        )?;
        Ok(row.clone())
    }

    pub fn get_ticket(&self, id: &TicketId) -> Result<Option<TicketRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(parse_ticket_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_tickets(&self) -> Result<Vec<TicketRow>> {
        self.list_tickets_page(None, 0)
    }

    /// Bounded variant of [`Self::list_tickets`]: `limit`/`offset` map to SQL
    /// `LIMIT`/`OFFSET`. `None` for `limit` reads every ticket.
    pub fn list_tickets_page(&self, limit: Option<usize>, offset: usize) -> Result<Vec<TicketRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets ORDER BY created_ms ASC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt
            .query_map(
                params![
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_ticket_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_tickets_by_owner(&self, owner_key: &str) -> Result<Vec<TicketRow>> {
        self.list_tickets_by_owner_page(owner_key, None, 0)
    }

    /// Bounded variant of [`Self::list_tickets_by_owner`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_tickets_by_owner_page(
        &self,
        owner_key: &str,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<TicketRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets WHERE owner_key = ?1 ORDER BY created_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    owner_key,
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_ticket_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_tickets_by_kind(&self, kind: &str) -> Result<Vec<TicketRow>> {
        self.list_tickets_by_kind_page(kind, None, 0)
    }

    /// Bounded variant of [`Self::list_tickets_by_kind`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_tickets_by_kind_page(
        &self,
        kind: &str,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<TicketRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets WHERE kind = ?1 ORDER BY created_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    kind,
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_ticket_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_tickets_by_status(&self, status: &str) -> Result<Vec<TicketRow>> {
        self.list_tickets_by_status_page(status, None, 0)
    }

    /// Bounded variant of [`Self::list_tickets_by_status`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_tickets_by_status_page(
        &self,
        status: &str,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<TicketRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets WHERE status = ?1 ORDER BY created_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    status,
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_ticket_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_child_tickets(&self, parent: &TicketId) -> Result<Vec<TicketRow>> {
        self.list_child_tickets_page(parent, None, 0)
    }

    /// Bounded variant of [`Self::list_child_tickets`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_child_tickets_page(
        &self,
        parent: &TicketId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<TicketRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets WHERE parent_ticket = ?1 ORDER BY created_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    parent.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_ticket_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn search_tickets(&self, query: &str) -> Result<Vec<TicketRow>> {
        let conn = self.lock();
        // Same escaping as `search_sessions_page`: a literal `%` or `_` in the query must not
        // become a LIKE wildcard that matches more than was asked for.
        let like = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let mut stmt = conn.prepare(
            "SELECT id, owner_key, owner_kind, title, description, request, kind, status, parent_ticket, hive_id, session_id, strategy, result, failure_reason, created_ms, updated_ms, closed_ms, priority
             FROM tickets WHERE title LIKE ?1 ESCAPE '\\' OR description LIKE ?1 ESCAPE '\\' OR request LIKE ?1 ESCAPE '\\' ORDER BY updated_ms DESC",
        )?;
        let rows = stmt
            .query_map(params![like], parse_ticket_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn update_ticket(&self, row: &TicketRow) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE tickets SET owner_key = ?2, owner_kind = ?3, title = ?4, description = ?5, request = ?6, kind = ?7, status = ?8, parent_ticket = ?9, hive_id = ?10, session_id = ?11, strategy = ?12, result = ?13, failure_reason = ?14, updated_ms = ?15, closed_ms = ?16, priority = ?17 WHERE id = ?1",
            params![
                row.id.as_str(),
                row.owner_key,
                row.owner_kind,
                row.title,
                row.description,
                row.request,
                row.kind,
                row.status,
                row.parent_ticket.as_ref().map(|t| t.as_str().to_owned()),
                row.hive_id.as_ref().map(|h| h.as_str().to_owned()),
                row.session_id.as_ref().map(|s| s.as_str().to_owned()),
                row.strategy,
                row.result,
                row.failure_reason,
                row.updated_ms as i64,
                row.closed_ms.map(|c| c as i64),
                row.priority,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", row.id.as_str())));
        }
        Ok(())
    }

    pub fn set_ticket_status(&self, id: &TicketId, status: &str, now_ms: u64) -> Result<()> {
        let closed = if status == "completed" || status == "failed" || status == "cancelled" {
            Some(now_ms as i64)
        } else {
            None
        };
        let changed = self.lock().execute(
            "UPDATE tickets SET status = ?2, updated_ms = ?3, closed_ms = COALESCE(?4, closed_ms) WHERE id = ?1",
            params![id.as_str(), status, now_ms as i64, closed],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_ticket_result(&self, id: &TicketId, result: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE tickets SET result = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), result, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_ticket_failure(&self, id: &TicketId, reason: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE tickets SET failure_reason = ?2, status = 'failed', updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), reason, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", id.as_str())));
        }
        Ok(())
    }

    pub fn reopen_ticket(&self, id: &TicketId, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE tickets SET status = 'reopened', closed_ms = NULL, updated_ms = ?2 WHERE id = ?1",
            params![id.as_str(), now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", id.as_str())));
        }
        Ok(())
    }

    pub fn cancel_ticket(&self, id: &TicketId, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE tickets SET status = 'cancelled', closed_ms = ?2, updated_ms = ?2 WHERE id = ?1",
            params![id.as_str(), now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", id.as_str())));
        }
        Ok(())
    }

    pub fn delete_ticket(&self, id: &TicketId) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM ticket_events WHERE ticket = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM ticket_messages WHERE ticket = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM ticket_participants WHERE ticket = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE ticket_messages SET task_ref = NULL WHERE task_ref IN (SELECT id FROM assignments WHERE ticket = ?1)",
            params![id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM assignments WHERE ticket = ?1",
            params![id.as_str()],
        )?;
        tx.execute(
            "UPDATE tickets SET parent_ticket = NULL WHERE parent_ticket = ?1",
            params![id.as_str()],
        )?;
        let deleted = tx.execute("DELETE FROM tickets WHERE id = ?1", params![id.as_str()])?;
        if deleted == 0 {
            return Err(StoreError::NotFound(format!("ticket {}", id.as_str())));
        }
        tx.commit()?;
        Ok(())
    }

    // ---- ticket participants --------------------------------------------

    pub fn add_ticket_participant(&self, row: &TicketParticipantRow) -> Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO ticket_participants (ticket, participant_key, participant_kind, entity_id, user_id, role, can_read, can_write, can_admin, joined_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.ticket.as_str(),
                row.participant_key,
                row.participant_kind,
                row.entity_id.as_ref().map(|e| e.as_str().to_owned()),
                row.user_id.as_ref().map(|u| u.as_str().to_owned()),
                row.role,
                row.can_read as i64,
                row.can_write as i64,
                row.can_admin as i64,
                row.joined_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn remove_ticket_participant(&self, ticket: &TicketId, key: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM ticket_participants WHERE ticket = ?1 AND participant_key = ?2",
            params![ticket.as_str(), key],
        )?;
        Ok(())
    }

    pub fn list_ticket_participants(&self, ticket: &TicketId) -> Result<Vec<TicketParticipantRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT ticket, participant_key, participant_kind, entity_id, user_id, role, can_read, can_write, can_admin, joined_ms
             FROM ticket_participants WHERE ticket = ?1 ORDER BY joined_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![ticket.as_str()], |r| {
                Ok(TicketParticipantRow {
                    ticket: TicketId::new(r.get::<_, String>(0)?),
                    participant_key: r.get(1)?,
                    participant_kind: r.get(2)?,
                    entity_id: r.get::<_, Option<String>>(3)?.map(EntityId::new),
                    user_id: r.get::<_, Option<String>>(4)?.map(UserId::new),
                    role: r.get(5)?,
                    can_read: r.get::<_, i64>(6)? != 0,
                    can_write: r.get::<_, i64>(7)? != 0,
                    can_admin: r.get::<_, i64>(8)? != 0,
                    joined_ms: r.get::<_, i64>(9)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_ticket_participant(
        &self,
        ticket: &TicketId,
        key: &str,
    ) -> Result<Option<TicketParticipantRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT ticket, participant_key, participant_kind, entity_id, user_id, role, can_read, can_write, can_admin, joined_ms
             FROM ticket_participants WHERE ticket = ?1 AND participant_key = ?2",
        )?;
        let mut rows = stmt.query(params![ticket.as_str(), key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(TicketParticipantRow {
                ticket: TicketId::new(row.get::<_, String>(0)?),
                participant_key: row.get(1)?,
                participant_kind: row.get(2)?,
                entity_id: row.get::<_, Option<String>>(3)?.map(EntityId::new),
                user_id: row.get::<_, Option<String>>(4)?.map(UserId::new),
                role: row.get(5)?,
                can_read: row.get::<_, i64>(6)? != 0,
                can_write: row.get::<_, i64>(7)? != 0,
                can_admin: row.get::<_, i64>(8)? != 0,
                joined_ms: row.get::<_, i64>(9)? as u64,
            }))
        } else {
            Ok(None)
        }
    }

    // ---- ticket messages -------------------------------------------------

    pub fn append_ticket_message(&self, row: &TicketMessageRow) -> Result<TicketMessageRow> {
        self.lock().execute(
            "INSERT INTO ticket_messages (id, ticket, author_key, author_kind, content, visibility, ts_ms, task_ref)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.id.as_str(),
                row.ticket.as_str(),
                row.author_key,
                row.author_kind,
                row.content,
                row.visibility,
                row.ts_ms as i64,
                row.task_ref,
            ],
        )?;
        Ok(row.clone())
    }

    pub fn list_ticket_messages(&self, ticket: &TicketId) -> Result<Vec<TicketMessageRow>> {
        self.list_ticket_messages_page(ticket, None, 0)
    }

    /// Bounded variant of [`Self::list_ticket_messages`]: `limit`/`offset` map to SQL
    /// `LIMIT`/`OFFSET`, so a caller paging a long ticket never materializes the full history.
    /// `None` for `limit` reads the whole ticket, same as [`Self::list_ticket_messages`].
    pub fn list_ticket_messages_page(
        &self,
        ticket: &TicketId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<TicketMessageRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ticket, author_key, author_kind, content, visibility, ts_ms, task_ref
             FROM ticket_messages WHERE ticket = ?1 ORDER BY ts_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    ticket.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                |r| {
                    Ok(TicketMessageRow {
                        id: TicketMessageId::new(r.get::<_, String>(0)?),
                        ticket: TicketId::new(r.get::<_, String>(1)?),
                        author_key: r.get(2)?,
                        author_kind: r.get(3)?,
                        content: r.get(4)?,
                        visibility: r.get(5)?,
                        ts_ms: r.get::<_, i64>(6)? as u64,
                        task_ref: r.get(7)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- assignments ----------------------------------------------------

    pub fn create_assignment(&self, row: &AssignmentRow) -> Result<AssignmentRow> {
        self.lock().execute(
            "INSERT INTO assignments (id, ticket, parent_assignment, assignee_key, assignee_kind, entity_id, title, description, status, strategy, result, error, created_ms, updated_ms, completed_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                row.id.as_str(),
                row.ticket.as_str(),
                row.parent_assignment.as_ref().map(|a| a.as_str().to_owned()),
                row.assignee_key,
                row.assignee_kind,
                row.entity_id.as_ref().map(|e| e.as_str().to_owned()),
                row.title,
                row.description,
                row.status,
                row.strategy,
                row.result,
                row.error,
                row.created_ms as i64,
                row.updated_ms as i64,
                row.completed_ms.map(|c| c as i64),
            ],
        )?;
        Ok(row.clone())
    }

    pub fn get_assignment(&self, id: &AssignmentId) -> Result<Option<AssignmentRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ticket, parent_assignment, assignee_key, assignee_kind, entity_id, title, description, status, strategy, result, error, created_ms, updated_ms, completed_ms
             FROM assignments WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id.as_str()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(parse_assignment_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_assignments(&self, ticket: &TicketId) -> Result<Vec<AssignmentRow>> {
        self.list_assignments_page(ticket, None, 0)
    }

    /// Bounded variant of [`Self::list_assignments`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_assignments_page(
        &self,
        ticket: &TicketId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<AssignmentRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ticket, parent_assignment, assignee_key, assignee_kind, entity_id, title, description, status, strategy, result, error, created_ms, updated_ms, completed_ms
             FROM assignments WHERE ticket = ?1 ORDER BY created_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    ticket.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_assignment_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_assignments_by_assignee(&self, key: &str) -> Result<Vec<AssignmentRow>> {
        self.list_assignments_by_assignee_page(key, None, 0)
    }

    /// Bounded variant of [`Self::list_assignments_by_assignee`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_assignments_by_assignee_page(
        &self,
        key: &str,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<AssignmentRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ticket, parent_assignment, assignee_key, assignee_kind, entity_id, title, description, status, strategy, result, error, created_ms, updated_ms, completed_ms
             FROM assignments WHERE assignee_key = ?1 ORDER BY created_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    key,
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                parse_assignment_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every assignment across all tickets, oldest first — the read path for graph
    /// projections that need `parent_assignment` edges without knowing the ticket ids.
    pub fn list_all_assignments(&self) -> Result<Vec<AssignmentRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ticket, parent_assignment, assignee_key, assignee_kind, entity_id, title, description, status, strategy, result, error, created_ms, updated_ms, completed_ms
             FROM assignments ORDER BY created_ms ASC",
        )?;
        let rows = stmt
            .query_map([], parse_assignment_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_assignment_status(
        &self,
        id: &AssignmentId,
        status: &str,
        now_ms: u64,
    ) -> Result<()> {
        let completed = if status == "completed" || status == "failed" || status == "cancelled" {
            Some(now_ms as i64)
        } else {
            None
        };
        let changed = self.lock().execute(
            "UPDATE assignments SET status = ?2, updated_ms = ?3, completed_ms = COALESCE(?4, completed_ms) WHERE id = ?1",
            params![id.as_str(), status, now_ms as i64, completed],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("assignment {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_assignment_result(
        &self,
        id: &AssignmentId,
        result: &str,
        now_ms: u64,
    ) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE assignments SET result = ?2, status = 'completed', updated_ms = ?3, completed_ms = ?3 WHERE id = ?1",
            params![id.as_str(), result, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("assignment {}", id.as_str())));
        }
        Ok(())
    }

    pub fn set_assignment_error(&self, id: &AssignmentId, error: &str, now_ms: u64) -> Result<()> {
        let changed = self.lock().execute(
            "UPDATE assignments SET error = ?2, status = 'failed', updated_ms = ?3, completed_ms = ?3 WHERE id = ?1",
            params![id.as_str(), error, now_ms as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("assignment {}", id.as_str())));
        }
        Ok(())
    }

    // ---- ticket events --------------------------------------------------

    pub fn append_ticket_event(&self, row: &TicketEventRow) -> Result<TicketEventRow> {
        self.lock().execute(
            "INSERT INTO ticket_events (id, ticket, ts_ms, kind, actor_key, payload) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                row.id.as_str(),
                row.ticket.as_str(),
                row.ts_ms as i64,
                row.kind,
                row.actor_key,
                row.payload.to_string(),
            ],
        )?;
        Ok(row.clone())
    }

    pub fn list_ticket_events(&self, ticket: &TicketId) -> Result<Vec<TicketEventRow>> {
        self.list_ticket_events_page(ticket, None, 0)
    }

    /// Bounded variant of [`Self::list_ticket_events`]; see
    /// [`Self::list_ticket_messages_page`] for the `limit`/`offset` contract.
    pub fn list_ticket_events_page(
        &self,
        ticket: &TicketId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<TicketEventRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ticket, ts_ms, kind, actor_key, payload FROM ticket_events WHERE ticket = ?1 ORDER BY ts_ms ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    ticket.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, ticket, ts_ms, kind, actor_key, payload)| {
                Some(TicketEventRow {
                    id: TicketEventId::new(id),
                    ticket: TicketId::new(ticket),
                    ts_ms: ts_ms as u64,
                    kind,
                    actor_key,
                    payload: serde_json::from_str(&payload).ok()?,
                })
            })
            .collect())
    }

    // ---- journal helpers ------------------------------------------------

    /// Load a session's conversation blocks in journal order. Used to rehydrate a session after a
    /// restart; replay never re-applies effects because the journal already records them.
    pub fn replay_messages(&self, session: &SessionId) -> Result<Vec<JournalRecord>> {
        self.replay_messages_page(session, None, 0)
    }

    /// Bounded variant of [`Self::replay_messages`]: `limit`/`offset` map to SQL
    /// `LIMIT`/`OFFSET` over `seq` order. `None` for `limit` replays the whole journal, same as
    /// [`Self::replay_messages`]. [`Self::prune_journal`] only ever removes a compaction-covered
    /// prefix or rows no `sessions` row can reach, so this is the
    /// read most likely to need a bound on long-lived sessions.
    pub fn replay_messages_page(
        &self,
        session: &SessionId,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<JournalRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT seq, session, ts_ms, kind, effect, payload FROM journal
             WHERE session = ?1 ORDER BY seq ASC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    session.as_str(),
                    limit.map(|l| l.min(i64::MAX as usize) as i64).unwrap_or(-1),
                    offset.min(i64::MAX as usize) as i64,
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(seq, session, ts_ms, kind, effect, payload)| {
                journal_record_from_raw(seq, session, ts_ms, kind, effect, payload)
            })
            .collect())
    }

    /// The most recent `limit` journal records for a session, still in ascending `seq` order —
    /// the "tail" read for transcript previews and context rebuilds that must not materialize a
    /// whole long journal. `limit` of 0 returns an empty vec; there is no unbounded form, callers
    /// wanting everything use [`Self::replay_messages`]. Compare the returned length against
    /// [`SqliteJournal::last_seq`] (or a follow-up count) to detect truncation.
    pub fn replay_messages_tail(
        &self,
        session: &SessionId,
        limit: usize,
    ) -> Result<Vec<JournalRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT seq, session, ts_ms, kind, effect, payload FROM journal
             WHERE session = ?1 ORDER BY seq DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(
                params![session.as_str(), limit.min(i64::MAX as usize) as i64],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows
            .into_iter()
            .filter_map(|(seq, session, ts_ms, kind, effect, payload)| {
                journal_record_from_raw(seq, session, ts_ms, kind, effect, payload)
            })
            .collect())
    }

    /// Record that a compaction marker covering `through_seq` is durable, authorizing
    /// [`Self::prune_journal`] to delete the journal prefix it summarizes. Call only after
    /// the marker append commits: a row here with no marker would let the prune destroy
    /// originals nothing replaces. The value never moves backwards — a later fold covers
    /// a later seq.
    pub fn note_session_compaction(&self, session: &SessionId, through_seq: u64) -> Result<()> {
        self.lock().execute(
            "INSERT INTO session_compaction (session, prunable_through_seq)
             VALUES (?1, ?2)
             ON CONFLICT(session) DO UPDATE SET
                 prunable_through_seq = MAX(prunable_through_seq, excluded.prunable_through_seq)",
            params![session.as_str(), through_seq as i64],
        )?;
        Ok(())
    }

    /// The seq up to which this session's journal prefix is covered by a compaction
    /// summary and safe to prune, when a fold has been journalled.
    pub fn prunable_through_seq(&self, session: &SessionId) -> Result<Option<u64>> {
        let conn = self.lock();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT prunable_through_seq FROM session_compaction WHERE session = ?1",
                params![session.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(seq.map(|s| s as u64))
    }

    // ---- workers ----------------------------------------------------------

    /// Write one worker row, replacing any row with the same id. A retry, a status change or a
    /// finished artifact rewrites the same row instead of appending a history of it.
    pub fn upsert_worker(&self, row: &WorkerRow) -> Result<()> {
        self.lock().execute(
            "INSERT INTO workers (id, session, parent, status, attempts, record, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 session = excluded.session,
                 parent = excluded.parent,
                 status = excluded.status,
                 attempts = excluded.attempts,
                 record = excluded.record,
                 updated_ms = excluded.updated_ms",
            params![
                row.id,
                row.session,
                row.parent,
                row.status,
                row.attempts as i64,
                row.record,
                row.created_ms as i64,
                row.updated_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_worker(&self, id: &str) -> Result<Option<WorkerRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session, parent, status, attempts, record, created_ms, updated_ms
             FROM workers WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        match rows.next()? {
            Some(row) => Ok(Some(parse_worker_row(row)?)),
            None => Ok(None),
        }
    }

    /// Every durable worker, oldest first so a boot restores them in spawn order.
    pub fn list_workers(&self) -> Result<Vec<WorkerRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session, parent, status, attempts, record, created_ms, updated_ms
             FROM workers ORDER BY created_ms, id",
        )?;
        let rows = stmt
            .query_map([], parse_worker_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- kanban ------------------------------------------------------------

    /// Write one card. The id is the caller's — `KanbanCardId::generate()` in the tool and CLI
    /// layers — so a retried create cannot duplicate a card the way an auto-id insert could.
    pub fn create_kanban_card(&self, row: &KanbanCardRow) -> Result<KanbanCardRow> {
        ensure_kanban_status(&row.status)?;
        let row = {
            let mut row = row.clone();
            row.depends_on = normalize_depends_on(&row.depends_on, row.id.as_str());
            row
        };
        let row = &row;
        self.lock().execute(
            "INSERT INTO kanban_cards (id, title, description, status, assignee, session_id, priority, notes, created_ms, updated_ms, attempts, last_error, depends_on)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                row.id.as_str(),
                row.title,
                row.description,
                row.status,
                row.assignee,
                row.session_id.as_ref().map(|s| s.as_str().to_owned()),
                row.priority,
                row.notes,
                row.created_ms as i64,
                row.updated_ms as i64,
                row.attempts as i64,
                row.last_error,
                row.depends_on,
            ],
        )?;
        Ok(row.clone())
    }

    pub fn get_kanban_card(&self, id: &KanbanCardId) -> Result<Option<KanbanCardRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {KANBAN_COLS} FROM kanban_cards WHERE id = ?1"
        ))?;
        let mut rows = stmt.query(params![id.as_str()])?;
        match rows.next()? {
            Some(row) => Ok(Some(parse_kanban_card_row(row)?)),
            None => Ok(None),
        }
    }

    /// Cards filtered by status and/or assignee; `None` leaves that filter open. Higher
    /// priority first, oldest first inside a priority.
    pub fn list_kanban_cards(
        &self,
        status: Option<&str>,
        assignee: Option<&str>,
    ) -> Result<Vec<KanbanCardRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {KANBAN_COLS} FROM kanban_cards
             WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR assignee = ?2)
             ORDER BY priority DESC, created_ms ASC"
        ))?;
        let rows = stmt
            .query_map(params![status, assignee], parse_kanban_card_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// CAS claim: `ready` → `running` in one UPDATE, so two claimants racing the same card
    /// cannot both win — the loser's UPDATE matches zero rows and reports `false`. A card
    /// assigned to someone else refuses the claim even while it sits `ready`; `assignee`
    /// doubles as the claimant identity, so an unassigned card adopts the claimant's name.
    pub fn claim_kanban_card(
        &self,
        id: &KanbanCardId,
        claimant: &str,
        session: Option<&SessionId>,
        now_ms: u64,
    ) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE kanban_cards
             SET status = 'running', assignee = ?2, session_id = ?3,
                 attempts = attempts + 1, updated_ms = ?4
             WHERE id = ?1 AND status = 'ready'
               AND (assignee IS NULL OR assignee = ?2)",
            params![
                id.as_str(),
                claimant,
                session.map(|s| s.as_str().to_owned()),
                now_ms as i64,
            ],
        )?;
        Ok(changed == 1)
    }

    /// Move a card to `status` (when given), append `notes` to its worker notes, and record
    /// `last_error`. Which transitions are legal is the callers' rule — the tool and the CLI
    /// enforce them — the store only refuses a status outside the known set. Returns the
    /// updated row, or `None` when no card has that id.
    pub fn update_kanban_card(
        &self,
        id: &KanbanCardId,
        status: Option<&str>,
        notes: Option<&str>,
        last_error: Option<&str>,
        now_ms: u64,
    ) -> Result<Option<KanbanCardRow>> {
        if let Some(status) = status {
            ensure_kanban_status(status)?;
        }
        let conn = self.lock();
        let mut row = {
            let mut stmt = conn.prepare(&format!(
                "SELECT {KANBAN_COLS} FROM kanban_cards WHERE id = ?1"
            ))?;
            let mut rows = stmt.query(params![id.as_str()])?;
            match rows.next()? {
                Some(row) => parse_kanban_card_row(row)?,
                None => return Ok(None),
            }
        };
        if let Some(status) = status {
            row.status = status.to_owned();
        }
        if let Some(notes) = notes.map(str::trim).filter(|n| !n.is_empty()) {
            if row.notes.is_empty() {
                row.notes = notes.to_owned();
            } else {
                row.notes.push('\n');
                row.notes.push_str(notes);
            }
        }
        if let Some(error) = last_error {
            row.last_error = Some(error.to_owned());
        }
        row.updated_ms = now_ms;
        conn.execute(
            "UPDATE kanban_cards SET status = ?2, notes = ?3, last_error = ?4, updated_ms = ?5
             WHERE id = ?1",
            params![
                row.id.as_str(),
                row.status,
                row.notes,
                row.last_error,
                row.updated_ms as i64,
            ],
        )?;
        Ok(Some(row))
    }

    /// Reclaim one `running` card whose last update is at or before `stale_before_ms`: it goes
    /// back to `ready` so another claim can take it, or to `failed` once `attempts` has reached
    /// `max_attempts` — a card that keeps losing its worker is a fact to surface, not a loop to
    /// run forever. The UPDATE is still a compare-and-set on `status = 'running'`, so a worker
    /// that reported in between keeps its card. Returns the reclaimed row, or `None` when the
    /// card is not stale-running (or does not exist). Pass `u64::MAX` as `stale_before_ms` to
    /// reclaim a running card regardless of age — the dead-session path uses that.
    pub fn reclaim_kanban_card(
        &self,
        id: &KanbanCardId,
        stale_before_ms: u64,
        max_attempts: u32,
        reason: &str,
        now_ms: u64,
    ) -> Result<Option<KanbanCardRow>> {
        let conn = self.lock();
        let mut row = {
            let mut stmt = conn.prepare(&format!(
                "SELECT {KANBAN_COLS} FROM kanban_cards WHERE id = ?1"
            ))?;
            let mut rows = stmt.query(params![id.as_str()])?;
            match rows.next()? {
                Some(row) => parse_kanban_card_row(row)?,
                None => return Ok(None),
            }
        };
        if row.status != KANBAN_RUNNING || row.updated_ms > stale_before_ms {
            return Ok(None);
        }
        row.status = if row.attempts >= max_attempts.max(1) {
            KANBAN_FAILED.to_owned()
        } else {
            KANBAN_READY.to_owned()
        };
        let note = format!("reclaimed: {reason}");
        if row.notes.is_empty() {
            row.notes = note;
        } else {
            row.notes.push('\n');
            row.notes.push_str(&note);
        }
        if row.status == KANBAN_FAILED {
            row.last_error = Some(format!("{reason} (attempts exhausted)"));
        }
        row.updated_ms = now_ms;
        let changed = conn.execute(
            "UPDATE kanban_cards SET status = ?2, notes = ?3, last_error = ?4, updated_ms = ?5
             WHERE id = ?1 AND status = 'running'",
            params![
                row.id.as_str(),
                row.status,
                row.notes,
                row.last_error,
                row.updated_ms as i64,
            ],
        )?;
        Ok((changed == 1).then_some(row))
    }

    /// Every `running` card stale past `stale_before_ms`, reclaimed in one pass. This is the
    /// sweep the daemon runs each tick and `vikram kanban reclaim` runs on demand; the per-card
    /// compare-and-set keeps it safe next to a live worker.
    pub fn reclaim_stale_kanban_cards(
        &self,
        stale_before_ms: u64,
        max_attempts: u32,
        now_ms: u64,
    ) -> Result<Vec<KanbanCardRow>> {
        let ids: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "SELECT id FROM kanban_cards WHERE status = 'running' AND updated_ms <= ?1",
            )?;
            stmt.query_map(params![stale_before_ms as i64], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut reclaimed = Vec::new();
        for id in ids {
            if let Some(row) = self.reclaim_kanban_card(
                &KanbanCardId::new(id),
                stale_before_ms,
                max_attempts,
                "no update past the stale window",
                now_ms,
            )? {
                reclaimed.push(row);
            }
        }
        Ok(reclaimed)
    }

    /// Return `failed` cards to `ready` while they still have claims left: `attempts` counts
    /// claims, so a card under `max_attempts` earns another turn and one at the cap stays
    /// `failed` — visible in `kanban list` rather than looping forever. This is the dispatcher's
    /// retry path for a turn that ended badly; a worker that failed its own card on purpose gets
    /// the same bounded retries.
    pub fn requeue_failed_kanban_cards(
        &self,
        max_attempts: u32,
        now_ms: u64,
    ) -> Result<Vec<KanbanCardRow>> {
        let ids: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare("SELECT id FROM kanban_cards WHERE status = 'failed' AND attempts < ?1")?;
            stmt.query_map(params![max_attempts.max(1) as i64], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut requeued = Vec::new();
        for id in ids {
            let id = KanbanCardId::new(id);
            let Some(mut row) = self.get_kanban_card(&id)? else {
                continue;
            };
            if row.status != KANBAN_FAILED || row.attempts >= max_attempts.max(1) {
                continue;
            }
            row.status = KANBAN_READY.to_owned();
            let note = "requeued for another attempt";
            if row.notes.is_empty() {
                row.notes = note.to_owned();
            } else {
                row.notes.push('\n');
                row.notes.push_str(note);
            }
            row.updated_ms = now_ms;
            let changed = self.lock().execute(
                "UPDATE kanban_cards SET status = ?2, notes = ?3, updated_ms = ?4
                 WHERE id = ?1 AND status = 'failed'",
                params![
                    row.id.as_str(),
                    row.status,
                    row.notes,
                    row.updated_ms as i64,
                ],
            )?;
            if changed == 1 {
                requeued.push(row);
            }
        }
        Ok(requeued)
    }

    /// Replace a card's `depends_on` list with the normalized form of `raw` (see
    /// [`normalize_depends_on`]). Returns the updated row, or `None` when no card has that id.
    /// Whether the edit is *allowed* — only while the card is `todo` or `ready` — is the
    /// callers' rule, same as [`Self::update_kanban_card`]'s transitions.
    pub fn set_kanban_card_dependencies(
        &self,
        id: &KanbanCardId,
        raw: &str,
        now_ms: u64,
    ) -> Result<Option<KanbanCardRow>> {
        let conn = self.lock();
        let mut row = {
            let mut stmt = conn.prepare(&format!(
                "SELECT {KANBAN_COLS} FROM kanban_cards WHERE id = ?1"
            ))?;
            let mut rows = stmt.query(params![id.as_str()])?;
            match rows.next()? {
                Some(row) => parse_kanban_card_row(row)?,
                None => return Ok(None),
            }
        };
        row.depends_on = normalize_depends_on(raw, row.id.as_str());
        row.updated_ms = now_ms;
        conn.execute(
            "UPDATE kanban_cards SET depends_on = ?2, updated_ms = ?3 WHERE id = ?1",
            params![row.id.as_str(), row.depends_on, row.updated_ms as i64],
        )?;
        Ok(Some(row))
    }

    /// Whether `card` is still waiting on its dependencies: true when any id in `depends_on`
    /// names a card that is missing or not `done`. Only `done` unblocks — `failed`,
    /// `cancelled`-style terminal states and cards still in flight all keep the card blocked,
    /// and a dependency that does not exist blocks it too rather than silently promoting.
    /// A card with no dependencies is never blocked.
    pub fn kanban_card_blocked(&self, card: &KanbanCardRow) -> Result<bool> {
        for dep in card.dependency_ids() {
            match self.get_kanban_card(&KanbanCardId::new(dep))? {
                Some(row) if row.status == KANBAN_DONE => {}
                _ => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Promote every `todo` card whose dependencies are all `done` to `ready`, in one pass.
    /// This is the dependency half of the daemon's `kanban_sweep` and what `vikram kanban`
    /// callers use to preview the same move. The UPDATE is a compare-and-set on
    /// `status = 'todo'`, so a card claimed or edited between the read and the write keeps
    /// its state. The pass is single-shot: a chain (`a` waits on `b`, `b` waits on `c`)
    /// promotes one link per call, so a dependency cycle simply never promotes — each sweep
    /// makes one bounded pass and returns, never looping on cards that cannot finish.
    pub fn promote_ready_kanban_cards(&self, now_ms: u64) -> Result<Vec<KanbanCardRow>> {
        let ids: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn.prepare("SELECT id FROM kanban_cards WHERE status = 'todo'")?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut promoted = Vec::new();
        for id in ids {
            let id = KanbanCardId::new(id);
            let Some(mut card) = self.get_kanban_card(&id)? else {
                continue;
            };
            if card.status != KANBAN_TODO || self.kanban_card_blocked(&card)? {
                continue;
            }
            card.status = KANBAN_READY.to_owned();
            card.updated_ms = now_ms;
            let changed = self.lock().execute(
                "UPDATE kanban_cards SET status = 'ready', updated_ms = ?2
                 WHERE id = ?1 AND status = 'todo'",
                params![card.id.as_str(), card.updated_ms as i64],
            )?;
            if changed == 1 {
                promoted.push(card);
            }
        }
        Ok(promoted)
    }

    /// Record which session is working a card. The daemon learns the session only after the
    /// turn ends — `run_agent` creates it — so this is a post-hoc write, not part of the claim.
    pub fn set_kanban_card_session(
        &self,
        id: &KanbanCardId,
        session: Option<&SessionId>,
    ) -> Result<bool> {
        let changed = self.lock().execute(
            "UPDATE kanban_cards SET session_id = ?2 WHERE id = ?1",
            params![id.as_str(), session.map(|s| s.as_str().to_owned())],
        )?;
        Ok(changed == 1)
    }

    // ---- retention --------------------------------------------------------

    /// Delete rows older than `max_age_ms` before `now_ms` from the append-only side tables
    /// (`hive_messages`, `ticket_events`, `usage`, `file_changes`). All four are timestamped by
    /// `ts_ms`; nothing they feed depends on rows surviving past their usefulness window. The
    /// `journal` is never touched — replay and recovery need it whole; journal pruning is
    /// [`Self::prune_journal`]'s job. Returns the total number of rows deleted.
    pub fn prune_retention(&self, now_ms: u64, max_age_ms: u64) -> Result<u64> {
        let cutoff = now_ms.saturating_sub(max_age_ms) as i64;
        let conn = self.lock();
        let mut deleted = 0u64;
        for table in ["hive_messages", "ticket_events", "usage", "file_changes"] {
            deleted += delete_before(&conn, table, cutoff)?;
        }
        Ok(deleted)
    }

    /// The safe journal prune, in two parts. Orphaned rows older than `max_age_ms` before
    /// `now_ms` are deleted: `session` has no `sessions` row, so replay, export, crash recovery
    /// and `read_after` — all keyed by a `SessionId` only `sessions` can produce — can never
    /// reach them, and the age floor keeps a late append to a just-deleted session from being
    /// swept while its runtime still holds the id.
    ///
    /// The second part is the deep prune: rows with `seq <= session_compaction.prunable_through_seq`
    /// are deleted for any session that has one, once they also pass the same age floor. That
    /// marker is written only after its compaction record commits, so every deleted row is covered
    /// by a summary the surviving marker row (always at a higher seq) replays. Waiting for the
    /// age floor is what keeps a folded conversation readable: pruning the moment a fold commits
    /// made the words vanish from view even though the operator could still scroll to them a
    /// minute earlier. Journal seqs are contiguous from 1, so the deleted prefix shows up as a gap
    /// on replay and `project_from_journal` applies the summary without draining originals that no
    /// longer exist. Everything else stays: `effect` ids still dedupe retried appends, and
    /// sessions without a compaction marker keep their whole journal.
    pub fn prune_journal(&self, now_ms: u64, max_age_ms: u64) -> Result<JournalPruneReport> {
        let cutoff = now_ms.saturating_sub(max_age_ms) as i64;
        let conn = self.lock();
        let deleted = conn.execute(
            "DELETE FROM journal
             WHERE ts_ms < ?1
               AND (
                    session NOT IN (SELECT id FROM sessions)
                    OR EXISTS (
                        SELECT 1 FROM session_compaction sc
                        WHERE sc.session = journal.session
                          AND journal.seq <= sc.prunable_through_seq
                    )
               )",
            params![cutoff],
        )? as u64;
        let kept_sessions = count_where(
            &conn,
            "SELECT COUNT(*) FROM journal WHERE session IN (SELECT id FROM sessions)",
            &[],
        )?;
        let cutoff_params: [&dyn rusqlite::ToSql; 1] = [&cutoff];
        let kept_recent_orphans = count_where(
            &conn,
            "SELECT COUNT(*) FROM journal
             WHERE ts_ms >= ?1 AND session NOT IN (SELECT id FROM sessions)",
            &cutoff_params,
        )?;
        Ok(JournalPruneReport {
            deleted,
            kept_sessions,
            kept_recent_orphans,
        })
    }
}

fn count_where(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Result<u64> {
    let count: i64 = conn.query_row(sql, params, |r| r.get(0))?;
    Ok(count as u64)
}

fn delete_before(conn: &Connection, table: &str, cutoff_ms: i64) -> Result<u64> {
    let deleted = conn.execute(
        &format!("DELETE FROM {table} WHERE ts_ms < ?1"),
        params![cutoff_ms],
    )?;
    Ok(deleted as u64)
}

fn parse_entity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntityRow> {
    let kind_str: String = row.get(2)?;
    Ok(EntityRow {
        id: EntityId::new(row.get::<_, String>(0)?),
        owner_user: row.get::<_, Option<String>>(1)?.map(UserId::new),
        kind: EntityKind::parse(&kind_str).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
        })?,
        name: row.get(3)?,
        slug: row.get(4)?,
        title: row.get(5)?,
        role: row.get(6)?,
        specialization: row.get(7)?,
        description: row.get(8)?,
        icon: row.get(9)?,
        model: row.get(10)?,
        profile_id: row.get::<_, Option<String>>(11)?.map(ProfileId::new),
        status: row.get(12)?,
        created_ms: row.get::<_, i64>(13)? as u64,
        updated_ms: row.get::<_, i64>(14)? as u64,
    })
}

fn parse_hive_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HiveRow> {
    Ok(HiveRow {
        id: HiveId::new(row.get::<_, String>(0)?),
        owner_user: UserId::new(row.get::<_, String>(1)?),
        profile_id: row.get::<_, Option<String>>(2)?.map(ProfileId::new),
        name: row.get(3)?,
        objective: row.get(4)?,
        session_id: row.get::<_, Option<String>>(5)?.map(SessionId::new),
        state: row.get(6)?,
        policy: row.get(7)?,
        created_ms: row.get::<_, i64>(8)? as u64,
        updated_ms: row.get::<_, i64>(9)? as u64,
    })
}

fn parse_hive_participant_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HiveParticipantRow> {
    Ok(HiveParticipantRow {
        hive: HiveId::new(row.get::<_, String>(0)?),
        entity: EntityId::new(row.get::<_, String>(1)?),
        kind: EntityKind::parse(&row.get::<_, String>(2)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
        })?,
        role: row.get(3)?,
        joined_ms: row.get::<_, i64>(4)? as u64,
    })
}

fn parse_worker_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkerRow> {
    Ok(WorkerRow {
        id: row.get(0)?,
        session: row.get(1)?,
        parent: row.get(2)?,
        status: row.get(3)?,
        attempts: row.get::<_, i64>(4)? as u32,
        record: row.get(5)?,
        created_ms: row.get::<_, i64>(6)? as u64,
        updated_ms: row.get::<_, i64>(7)? as u64,
    })
}

/// The projection every kanban read uses; the positional parser below depends on this order.
const KANBAN_COLS: &str = "id, title, description, status, assignee, session_id, priority, \
                            notes, created_ms, updated_ms, attempts, last_error, depends_on";

fn ensure_kanban_status(status: &str) -> Result<()> {
    if matches!(
        status,
        KANBAN_TODO | KANBAN_READY | KANBAN_RUNNING | KANBAN_REVIEW | KANBAN_DONE | KANBAN_FAILED
    ) {
        Ok(())
    } else {
        Err(StoreError::Parse(format!(
            "unknown kanban status `{status}`"
        )))
    }
}

fn parse_kanban_card_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KanbanCardRow> {
    Ok(KanbanCardRow {
        id: KanbanCardId::new(row.get::<_, String>(0)?),
        title: row.get(1)?,
        description: row.get(2)?,
        status: row.get(3)?,
        assignee: row.get(4)?,
        session_id: row.get::<_, Option<String>>(5)?.map(SessionId::new),
        priority: row.get(6)?,
        notes: row.get(7)?,
        created_ms: row.get::<_, i64>(8)? as u64,
        updated_ms: row.get::<_, i64>(9)? as u64,
        attempts: row.get::<_, i64>(10)? as u32,
        last_error: row.get(11)?,
        depends_on: row.get(12)?,
    })
}

fn parse_ticket_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TicketRow> {
    Ok(TicketRow {
        id: TicketId::new(row.get::<_, String>(0)?),
        owner_key: row.get(1)?,
        owner_kind: row.get(2)?,
        title: row.get(3)?,
        description: row.get(4)?,
        request: row.get(5)?,
        kind: row.get(6)?,
        status: row.get(7)?,
        parent_ticket: row.get::<_, Option<String>>(8)?.map(TicketId::new),
        hive_id: row.get::<_, Option<String>>(9)?.map(HiveId::new),
        session_id: row.get::<_, Option<String>>(10)?.map(SessionId::new),
        strategy: row.get(11)?,
        result: row.get(12)?,
        failure_reason: row.get(13)?,
        created_ms: row.get::<_, i64>(14)? as u64,
        updated_ms: row.get::<_, i64>(15)? as u64,
        closed_ms: row.get::<_, Option<i64>>(16)?.map(|c| c as u64),
        priority: row.get::<_, i64>(17).unwrap_or(0),
    })
}

fn parse_assignment_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AssignmentRow> {
    Ok(AssignmentRow {
        id: AssignmentId::new(row.get::<_, String>(0)?),
        ticket: TicketId::new(row.get::<_, String>(1)?),
        parent_assignment: row.get::<_, Option<String>>(2)?.map(AssignmentId::new),
        assignee_key: row.get(3)?,
        assignee_kind: row.get(4)?,
        entity_id: row.get::<_, Option<String>>(5)?.map(EntityId::new),
        title: row.get(6)?,
        description: row.get(7)?,
        status: row.get(8)?,
        strategy: row.get(9)?,
        result: row.get(10)?,
        error: row.get(11)?,
        created_ms: row.get::<_, i64>(12)? as u64,
        updated_ms: row.get::<_, i64>(13)? as u64,
        completed_ms: row.get::<_, Option<i64>>(14)?.map(|c| c as u64),
    })
}

fn kind_from_str(value: &str) -> RecordKind {
    match value {
        "message" => RecordKind::Message,
        "tool_call" => RecordKind::ToolCall,
        "tool_result" => RecordKind::ToolResult,
        "policy" => RecordKind::Policy,
        "approval" => RecordKind::Approval,
        "status" => RecordKind::Status,
        "compaction" => RecordKind::Compaction,
        "cancellation" => RecordKind::Cancellation,
        "activity" => RecordKind::Activity,
        "hook" => RecordKind::Hook,
        "verify_evidence" => RecordKind::VerifyEvidence,
        _ => RecordKind::Status,
    }
}

fn kind_to_str(kind: RecordKind) -> &'static str {
    match kind {
        RecordKind::Message => "message",
        RecordKind::ToolCall => "tool_call",
        RecordKind::ToolResult => "tool_result",
        RecordKind::Policy => "policy",
        RecordKind::Approval => "approval",
        RecordKind::Status => "status",
        RecordKind::Compaction => "compaction",
        RecordKind::Cancellation => "cancellation",
        RecordKind::Activity => "activity",
        RecordKind::Hook => "hook",
        RecordKind::VerifyEvidence => "verify_evidence",
    }
}

/// Build a [`JournalRecord`] from raw column values. Payload deserialization happens here, in
/// Rust, so one corrupt row yields `None` and is skipped instead of failing the whole read.
fn journal_record_from_raw(
    seq: i64,
    session: String,
    ts_ms: i64,
    kind: String,
    effect: Option<String>,
    payload: String,
) -> Option<JournalRecord> {
    Some(JournalRecord {
        seq: seq as u64,
        session: SessionId::new(session),
        ts_ms: ts_ms as u64,
        kind: kind_from_str(&kind),
        effect: effect.map(EffectId::new),
        payload: serde_json::from_str(&payload).ok()?,
    })
}

fn migrate(conn: &Connection) -> Result<()> {
    // The agent-profile table was renamed to `bots` (AgentId -> BotId). Existing databases
    // still carry `agents`; move it once, before the CREATE TABLE IF NOT EXISTS batch runs.
    let table_exists = |name: &str| -> Result<bool> {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |row| row.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .map_err(StoreError::from)
    };
    if table_exists("agents")? && !table_exists("bots")? {
        conn.execute("ALTER TABLE agents RENAME TO bots", [])?;
    }
    // Hive rosters live in the JSON HiveRosterManager (`hive-roster.json`); the store tables were
    // never populated in production, so they are dropped outright — including the pre-rename
    // `teams`/`team_members` names an older database may still carry.
    conn.execute_batch(
        "DROP TABLE IF EXISTS hive_roster_members;
         DROP TABLE IF EXISTS hive_rosters;
         DROP TABLE IF EXISTS team_members;
         DROP TABLE IF EXISTS teams;",
    )?;
    // agent_id -> bot_id columns (they store BotId values now).
    for table in ["sessions", "artifacts", "file_changes"] {
        let has_old: bool = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = 'agent_id'"
                ),
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if has_old {
            conn.execute(
                &format!("ALTER TABLE {table} RENAME COLUMN agent_id TO bot_id"),
                [],
            )?;
        }
    }
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sessions (
            id          TEXT PRIMARY KEY,
            title       TEXT NOT NULL,
            cwd         TEXT NOT NULL,
            model       TEXT,
            bot_id    TEXT,
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL,
            title_source TEXT NOT NULL DEFAULT 'manual',
            title_status TEXT NOT NULL DEFAULT 'ready'
        );

        CREATE TABLE IF NOT EXISTS bots (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            role        TEXT NOT NULL,
            description TEXT NOT NULL,
            icon        TEXT,
            created_ms  INTEGER NOT NULL
        );

        -- `assistant` was never a tag anyone chose: the create-bot prompt wrote it into every
        -- profile that was submitted without one, and the panel then announced it as if the bot had
        -- picked it. The fallback is gone, and this clears the word it already left behind.
        UPDATE bots SET role = '' WHERE role = 'assistant';

        CREATE TABLE IF NOT EXISTS journal (
            session  TEXT NOT NULL,
            seq      INTEGER NOT NULL,
            ts_ms    INTEGER NOT NULL,
            kind     TEXT NOT NULL,
            effect   TEXT,
            payload  TEXT NOT NULL,
            PRIMARY KEY (session, seq)
        );

        CREATE UNIQUE INDEX IF NOT EXISTS journal_effect
            ON journal(session, effect) WHERE effect IS NOT NULL;

        -- Interrupted-session detection scans only tool_call/tool_result rows across every
        -- session; without this it would read every journal payload just to skip them.
        CREATE INDEX IF NOT EXISTS journal_kind_session
            ON journal(kind, session);

        -- Deep-prune authorization: the journal seq up to which a compaction marker's
        -- summary covers the prefix. A row is written only after the marker commits, so
        -- its presence implies the marker exists; `prune_journal` deletes seq <= this.
        CREATE TABLE IF NOT EXISTS session_compaction (
            session               TEXT PRIMARY KEY,
            prunable_through_seq  INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS usage (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            session           TEXT NOT NULL,
            ts_ms             INTEGER NOT NULL,
            model             TEXT NOT NULL,
            prompt_tokens     INTEGER NOT NULL,
            completion_tokens INTEGER NOT NULL,
            total_tokens      INTEGER NOT NULL,
            measured          INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_tokens INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS usage_by_session ON usage(session, ts_ms);

        CREATE TABLE IF NOT EXISTS users (
            id             TEXT PRIMARY KEY,
            name           TEXT NOT NULL,
            role           TEXT NOT NULL DEFAULT 'user',
            password_hash  TEXT,
            password_salt  TEXT,
            password_iters INTEGER,
            created_ms     INTEGER NOT NULL,
            updated_ms     INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS profiles (
            id          TEXT PRIMARY KEY,
            user_id     TEXT NOT NULL,
            name        TEXT NOT NULL,
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS profiles_by_user ON profiles(user_id);

        -- One AI entity: a main agent, an agent or a bot. `owner_user` NULL marks a shared
        -- definition any account may invoke while keeping its own conversation and memory.
        CREATE TABLE IF NOT EXISTS entities (
            id          TEXT PRIMARY KEY,
            owner_user  TEXT,
            kind        TEXT NOT NULL,
            name        TEXT NOT NULL,
            slug        TEXT NOT NULL,
            title       TEXT NOT NULL DEFAULT '',
            role        TEXT NOT NULL,
            specialization TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL,
            icon        TEXT,
            model       TEXT,
            profile_id  TEXT,
            status      TEXT NOT NULL DEFAULT 'active',
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL
        );

        CREATE UNIQUE INDEX IF NOT EXISTS entities_slug
            ON entities(COALESCE(owner_user, ''), kind, slug, COALESCE(profile_id, ''));

        -- Exactly one row. Whichever user, profile and main agent the interface last selected,
        -- so the next start does not begin as nobody.
        CREATE TABLE IF NOT EXISTS active_identity (
            singleton   INTEGER PRIMARY KEY CHECK (singleton = 1),
            user_id     TEXT,
            profile_id  TEXT,
            main_agent  TEXT
        );

        CREATE TABLE IF NOT EXISTS hive_sessions (
            id          TEXT PRIMARY KEY,
            owner_user  TEXT NOT NULL,
            profile_id  TEXT,
            name        TEXT NOT NULL,
            objective   TEXT NOT NULL,
            session_id  TEXT,
            state       TEXT NOT NULL,
            policy      TEXT NOT NULL,
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS hive_participants (
            hive        TEXT NOT NULL,
            entity      TEXT NOT NULL,
            kind        TEXT NOT NULL,
            role        TEXT NOT NULL DEFAULT 'member',
            joined_ms   INTEGER NOT NULL,
            PRIMARY KEY (hive, entity)
        );

        CREATE TABLE IF NOT EXISTS hive_messages (
            id          TEXT PRIMARY KEY,
            hive        TEXT NOT NULL,
            sender      TEXT NOT NULL,
            sender_kind TEXT NOT NULL,
            content     TEXT NOT NULL,
            task_ref    TEXT,
            ts_ms       INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS hive_messages_by_hive
            ON hive_messages(hive, ts_ms);

        -- Session/workspace/project management. The journal stays the authoritative conversation
        -- store; these tables only add metadata, file ownership and recovery pointers.
        CREATE TABLE IF NOT EXISTS projects (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            path        TEXT NOT NULL,
            status      TEXT NOT NULL DEFAULT 'active',
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS projects_path ON projects(path);

        -- Standing relationships: who and what the user cares about, durable across sessions.
        -- Scoped by user and profile like memory, so two profiles never share a person.
        CREATE TABLE IF NOT EXISTS relations (
            id           TEXT PRIMARY KEY,
            user         TEXT NOT NULL,
            profile      TEXT NOT NULL,
            kind         TEXT NOT NULL,
            name         TEXT NOT NULL,
            aliases      TEXT NOT NULL DEFAULT '[]',
            closeness    INTEGER NOT NULL DEFAULT 0,
            notes        TEXT NOT NULL DEFAULT '',
            last_seen_ms INTEGER,
            created_ms   INTEGER NOT NULL,
            updated_ms   INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS relations_identity
            ON relations(user, profile, kind, lower(name));

        CREATE TABLE IF NOT EXISTS relation_facts (
            relation    TEXT NOT NULL,
            key         TEXT NOT NULL,
            value       TEXT NOT NULL,
            confidence  REAL NOT NULL DEFAULT 1.0,
            source      TEXT NOT NULL DEFAULT 'observed',
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL,
            PRIMARY KEY (relation, key)
        );

        CREATE TABLE IF NOT EXISTS session_workspaces (
            session         TEXT PRIMARY KEY,
            mode            TEXT NOT NULL DEFAULT 'session',
            workspace_path  TEXT,
            project_id      TEXT,
            created_ms      INTEGER NOT NULL,
            updated_ms      INTEGER NOT NULL
        );

        -- One designated presence conversation per identity scope (user+profile; the empty
        -- string folds an absent dimension the same way the entity slug index does). The row
        -- is the marker that keeps the session distinct from an ordinary chat session; the
        -- session itself is created lazily by `Store::presence_session`.
        CREATE TABLE IF NOT EXISTS presence_sessions (
            user_id     TEXT NOT NULL DEFAULT '',
            profile_id  TEXT NOT NULL DEFAULT '',
            session_id  TEXT NOT NULL,
            created_ms  INTEGER NOT NULL,
            PRIMARY KEY (user_id, profile_id)
        );
        CREATE INDEX IF NOT EXISTS presence_sessions_session
            ON presence_sessions(session_id);

        CREATE TABLE IF NOT EXISTS artifacts (
            id          TEXT PRIMARY KEY,
            session     TEXT NOT NULL,
            project_id  TEXT,
            bot_id    TEXT,
            name        TEXT NOT NULL,
            path        TEXT NOT NULL,
            kind        TEXT NOT NULL DEFAULT 'other',
            mime        TEXT,
            size        INTEGER NOT NULL DEFAULT 0,
            checksum    TEXT,
            source      TEXT,
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS artifacts_session ON artifacts(session);
        CREATE UNIQUE INDEX IF NOT EXISTS artifacts_path ON artifacts(path, session);

        CREATE TABLE IF NOT EXISTS file_changes (
            id               TEXT PRIMARY KEY,
            session          TEXT NOT NULL,
            bot_id         TEXT,
            path             TEXT NOT NULL,
            operation        TEXT NOT NULL,
            checksum_before  TEXT,
            checksum_after   TEXT,
            size             INTEGER,
            checkpoint_path  TEXT,
            ts_ms            INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS file_changes_session ON file_changes(session);
        CREATE INDEX IF NOT EXISTS file_changes_path ON file_changes(path);

        -- Unified Ticket System (one engine for Hive, bots, sub-agents).
        CREATE TABLE IF NOT EXISTS tickets (
            id              TEXT PRIMARY KEY,
            owner_key       TEXT NOT NULL,
            owner_kind      TEXT NOT NULL,
            title           TEXT NOT NULL,
            description     TEXT NOT NULL DEFAULT '',
            request         TEXT NOT NULL DEFAULT '',
            kind            TEXT NOT NULL DEFAULT 'general',
            status          TEXT NOT NULL DEFAULT 'open',
            parent_ticket   TEXT,
            hive_id         TEXT,
            session_id      TEXT,
            strategy        TEXT,
            result          TEXT,
            failure_reason  TEXT,
            created_ms      INTEGER NOT NULL,
            updated_ms      INTEGER NOT NULL,
            closed_ms       INTEGER,
            priority        INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS tickets_owner ON tickets(owner_key);
        CREATE INDEX IF NOT EXISTS tickets_kind ON tickets(kind);
        CREATE INDEX IF NOT EXISTS tickets_status ON tickets(status);
        CREATE INDEX IF NOT EXISTS tickets_parent ON tickets(parent_ticket);

        CREATE TABLE IF NOT EXISTS ticket_participants (
            ticket            TEXT NOT NULL,
            participant_key   TEXT NOT NULL,
            participant_kind  TEXT NOT NULL,
            entity_id         TEXT,
            user_id           TEXT,
            role              TEXT NOT NULL DEFAULT 'member',
            can_read          INTEGER NOT NULL DEFAULT 1,
            can_write         INTEGER NOT NULL DEFAULT 0,
            can_admin         INTEGER NOT NULL DEFAULT 0,
            joined_ms         INTEGER NOT NULL,
            PRIMARY KEY (ticket, participant_key)
        );
        CREATE INDEX IF NOT EXISTS tp_ticket ON ticket_participants(ticket);

        CREATE TABLE IF NOT EXISTS ticket_messages (
            id              TEXT PRIMARY KEY,
            ticket          TEXT NOT NULL,
            author_key      TEXT NOT NULL,
            author_kind     TEXT NOT NULL,
            content         TEXT NOT NULL,
            visibility      TEXT NOT NULL DEFAULT 'shared',
            ts_ms           INTEGER NOT NULL,
            task_ref        TEXT
        );
        CREATE INDEX IF NOT EXISTS tm_ticket ON ticket_messages(ticket, ts_ms);

        CREATE TABLE IF NOT EXISTS assignments (
            id                TEXT PRIMARY KEY,
            ticket            TEXT NOT NULL,
            parent_assignment TEXT,
            assignee_key      TEXT NOT NULL,
            assignee_kind     TEXT NOT NULL,
            entity_id         TEXT,
            title             TEXT NOT NULL,
            description       TEXT NOT NULL DEFAULT '',
            status            TEXT NOT NULL DEFAULT 'pending',
            strategy          TEXT,
            result            TEXT,
            error             TEXT,
            created_ms        INTEGER NOT NULL,
            updated_ms        INTEGER NOT NULL,
            completed_ms      INTEGER
        );
        CREATE INDEX IF NOT EXISTS asg_ticket ON assignments(ticket);
        CREATE INDEX IF NOT EXISTS asg_assignee ON assignments(assignee_key);

        CREATE TABLE IF NOT EXISTS ticket_events (
            id          TEXT PRIMARY KEY,
            ticket      TEXT NOT NULL,
            ts_ms       INTEGER NOT NULL,
            kind        TEXT NOT NULL,
            actor_key   TEXT,
            payload     TEXT NOT NULL DEFAULT '{}'
        );
        CREATE INDEX IF NOT EXISTS te_ticket ON ticket_events(ticket, ts_ms);

        -- Spawned workers survive the process that spawned them: one row per worker id, replaced
        -- on every status/attempt/artifact change, so a restart lists the partial ones and can
        -- resume them instead of losing the team.
        CREATE TABLE IF NOT EXISTS workers (
            id          TEXT PRIMARY KEY,
            session     TEXT NOT NULL,
            parent      TEXT NOT NULL,
            status      TEXT NOT NULL,
            attempts    INTEGER NOT NULL,
            record      TEXT NOT NULL,
            created_ms  INTEGER NOT NULL,
            updated_ms  INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS workers_session ON workers(session);
        CREATE INDEX IF NOT EXISTS workers_parent ON workers(parent);
        CREATE INDEX IF NOT EXISTS workers_status ON workers(status);

        -- Durable kanban board. Claims are CAS (`UPDATE ... WHERE status='ready'`), so two
        -- sessions racing one card cannot both win; `attempts`/`last_error` keep the failure
        -- accounting a dispatcher would need without a separate ledger.
        CREATE TABLE IF NOT EXISTS kanban_cards (
            id           TEXT PRIMARY KEY,
            title        TEXT NOT NULL,
            description  TEXT NOT NULL DEFAULT '',
            status       TEXT NOT NULL DEFAULT 'ready',
            assignee     TEXT,
            session_id   TEXT,
            priority     INTEGER NOT NULL DEFAULT 0,
            notes        TEXT NOT NULL DEFAULT '',
            created_ms   INTEGER NOT NULL,
            updated_ms   INTEGER NOT NULL,
            attempts     INTEGER NOT NULL DEFAULT 0,
            last_error   TEXT,
            depends_on   TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS kanban_cards_status ON kanban_cards(status);
        CREATE INDEX IF NOT EXISTS kanban_cards_assignee ON kanban_cards(assignee);

        -- The session's live plan, as `update_plan` last wrote it. The runtime keeps a
        -- process-local copy for the interface; this row is what a restart rehydrates from,
        -- so a plan survives the process that wrote it. `steps` is the JSON checklist and
        -- `revision` the write counter the in-memory copy compares against.
        CREATE TABLE IF NOT EXISTS session_plans (
            session     TEXT PRIMARY KEY,
            revision    INTEGER NOT NULL,
            steps       TEXT NOT NULL,
            updated_ms  INTEGER NOT NULL
        );
        "#,
    )?;
    // Columns added after the first release. SQLite has no `ADD COLUMN IF NOT EXISTS`, so each
    // one is checked against the live schema instead of being folded into the batch above.
    ensure_column(conn, "sessions", "user_id", "TEXT")?;
    ensure_column(conn, "sessions", "profile_id", "TEXT")?;
    // Operator tags: a comma-separated normalized list (trimmed, lowercased, deduplicated,
    // no empty entries). The default keeps every pre-tag row readable as untagged.
    ensure_column(conn, "sessions", "tags", "TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "sessions", "status", "TEXT NOT NULL DEFAULT 'active'")?;
    ensure_column(conn, "sessions", "project_id", "TEXT")?;
    // Delegation lineage: which session spawned this one, and how far from the operator it sits.
    ensure_column(conn, "sessions", "parent_session", "TEXT")?;
    ensure_column(
        conn,
        "sessions",
        "delegation_depth",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    // Fork provenance: which session this one was forked from.
    ensure_column(conn, "sessions", "forked_from", "TEXT")?;
    ensure_column(conn, "entities", "title", "TEXT NOT NULL DEFAULT ''")?;
    // The words a bot was given. `soul.md` is what the operator calls it; the row keeps the text so
    // the bot is still itself after a restart and the panel can hand it back for editing.
    ensure_column(conn, "bots", "soul", "TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "users", "role", "TEXT NOT NULL DEFAULT 'user'")?;
    ensure_column(conn, "users", "password_hash", "TEXT")?;
    ensure_column(conn, "users", "password_salt", "TEXT")?;
    ensure_column(conn, "users", "password_iters", "INTEGER")?;
    // Bots used to be spawned with a task nobody wrote, and the session took its title from that
    // task. Those sessions are not conversations anyone had, so they are archived instead of being
    // reopened every time the operator clicks the bot. Idempotent, and only touches bot sessions.
    conn.execute(
        "UPDATE sessions SET status = 'archived' \
         WHERE bot_id IS NOT NULL AND title LIKE '%Awaiting assign%'",
        [],
    )?;
    ensure_column(
        conn,
        "entities",
        "specialization",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(conn, "entities", "status", "TEXT NOT NULL DEFAULT 'active'")?;
    // Dependency-aware promotion: `todo` cards list the card ids they wait on; the daemon's
    // sweep promotes them once every dependency is `done`.
    ensure_column(
        conn,
        "kanban_cards",
        "depends_on",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // Tickets gain a priority so urgent work can be pinned/ordered. Default 0 = normal.
    ensure_column(conn, "tickets", "priority", "INTEGER NOT NULL DEFAULT 0")?;
    // Cache accounting: rows written before these columns existed read as zero cache use.
    ensure_column(
        conn,
        "usage",
        "cache_read_tokens",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "usage",
        "cache_write_tokens",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_profile_scoped_entity_index(conn)?;
    ensure_artifact_scope_index(conn)?;

    // Title provenance. The default is `manual` because a row that predates this column already had
    // its name chosen by whoever created it, and an unrecognised title must never be overwritten by
    // a guess. The classification below then moves the rows that are *known* not to be operator-
    // named: the old positional placeholders, and names the runtime derived from a truncated request.
    ensure_column(
        conn,
        "sessions",
        "title_source",
        "TEXT NOT NULL DEFAULT 'manual'",
    )?;
    ensure_column(
        conn,
        "sessions",
        "title_status",
        "TEXT NOT NULL DEFAULT 'ready'",
    )?;
    if title_migration_needed(conn)? {
        // The version is marked BEFORE classifying, and classification is best-effort: if it
        // fails partway, the next open must not re-run it, because by then the operator may have
        // renamed sessions by hand and a second pass cannot tell those names from unclassified
        // ones. Worst case of skipping is a placeholder title staying `manual` — conservative,
        // never destructive.
        mark_title_migration_done(conn)?;
        let _ = classify_legacy_titles(conn);
    }

    // Both columns are guaranteed by the `ensure_column` calls above. Recent-session listings order
    // by `updated_ms`; status-filtered ones add `status` before the same ordering.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS sessions_updated ON sessions(updated_ms DESC);
         CREATE INDEX IF NOT EXISTS sessions_status_updated ON sessions(status, updated_ms DESC);",
    )?;

    // FTS5 session message search (Hermes-shaped). Best-effort: if FTS5 is unavailable the table
    // simply isn't created and callers fall back to LIKE.
    let _ = conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS session_fts USING fts5(session UNINDEXED, content, tokenize='porter');",
    );

    Ok(())
}

/// Titles the old runtime invented from a session's position or its first truncated message.
/// Matching is deliberately narrow: an unrecognised title is left as operator-owned.
fn is_placeholder_title(title: &str) -> bool {
    let t = title.trim();
    if t.eq_ignore_ascii_case("session") || t.eq_ignore_ascii_case("new session") {
        return true;
    }
    // "Session 1", "Session 42" — the positional names `format!("Session {count}")` produced.
    if let Some(rest) = t.strip_prefix("Session ") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    false
}

/// Names the runtime derived itself: a clipped request (the `…` marker headless naming appends) or
/// a delegated session's `agent · task` label. Both may be replaced by a generated title.
fn is_derived_title(title: &str) -> bool {
    title.chars().any(|c| c == '…') || title.contains(" · ")
}

fn classify_legacy_titles(conn: &Connection) -> Result<()> {
    let rows: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT id, title FROM sessions")?;

        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (id, title) in rows {
        let (source, status) = if is_placeholder_title(&title) {
            (TITLE_GENERIC, TITLE_PENDING)
        } else if is_derived_title(&title) {
            (TITLE_AUTO, TITLE_READY)
        } else {
            continue;
        };
        conn.execute(
            "UPDATE sessions SET title_source = ?2, title_status = ?3 WHERE id = ?1",
            params![id, source, status],
        )?;
    }
    Ok(())
}

/// Bumped once the title provenance columns exist and legacy names have been classified. `PRAGMA
/// user_version` is per-database and needs no table of its own.
const TITLE_SCHEMA_VERSION: u32 = 1;

fn title_migration_needed(conn: &Connection) -> Result<bool> {
    let current: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap_or(0);
    Ok(current < TITLE_SCHEMA_VERSION)
}

fn mark_title_migration_done(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!("PRAGMA user_version = {TITLE_SCHEMA_VERSION}"))?;
    Ok(())
}

/// Widen the entity slug index to include the profile, so two accounts can each own an agent with the
/// same slug. Both `owner_user` and `profile_id` are nullable — NULL marks shared/machine-wide rows —
/// and SQLite treats NULLs as distinct in a unique index, so each is folded to the empty string and
/// "one machine-wide definition per slug" stays a real constraint. Databases that already let NULL
/// duplicates in are deduplicated first (newest row wins) or the stricter index could not be built.
/// Also indexes `profile_id` itself, because every profile-scoped listing filters on it.
fn ensure_profile_scoped_entity_index(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE INDEX IF NOT EXISTS entities_profile ON entities(profile_id);")?;
    let current: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'entities_slug'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if current
        .as_deref()
        .is_some_and(|sql| sql.contains("COALESCE(owner_user"))
    {
        return Ok(());
    }
    conn.execute_batch(
        "DELETE FROM entities WHERE id IN (
            SELECT id FROM (
                SELECT id, ROW_NUMBER() OVER (
                    PARTITION BY COALESCE(owner_user, ''), kind, slug, COALESCE(profile_id, '')
                    ORDER BY updated_ms DESC, created_ms DESC
                ) AS rn FROM entities
            ) WHERE rn > 1
         );
         DROP INDEX IF EXISTS entities_slug;
         CREATE UNIQUE INDEX entities_slug
             ON entities(COALESCE(owner_user, ''), kind, slug, COALESCE(profile_id, ''));",
    )?;
    Ok(())
}

/// Artifact index entries are per-session — a fork carries its source's rows — so uniqueness is
/// `(path, session)`, not `path` alone. Databases created under the old rule already satisfy the
/// wider one; only the index definition has to move.
fn ensure_artifact_scope_index(conn: &Connection) -> Result<()> {
    let current: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'artifacts_path'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if current
        .as_deref()
        .is_some_and(|sql| sql.contains("session"))
    {
        return Ok(());
    }
    conn.execute_batch(
        "DROP INDEX IF EXISTS artifacts_path;
         CREATE UNIQUE INDEX artifacts_path ON artifacts(path, session);",
    )?;
    Ok(())
}

/// Add `column` to `table` only when it is missing. A database created before the column existed
/// keeps its rows; a database that already has it is untouched.
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if existing.iter().any(|name| name == column) {
        return Ok(());
    }
    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
    Ok(())
}

/// [`JournalSink`] over the same connection as the metadata tables.
#[derive(Clone, Debug)]
pub struct SqliteJournal {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteJournal {
    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn render_session_markdown(export: &SessionExport) -> String {
    let session = &export.session;
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", session.title));
    out.push_str(&format!("- id: `{}`\n", session.id.as_str()));
    out.push_str(&format!("- cwd: `{}`\n", session.cwd.display()));
    if let Some(model) = &session.model {
        out.push_str(&format!("- model: `{model}`\n"));
    }
    if let Some(parent) = &session.forked_from {
        out.push_str(&format!("- forked from: `{}`\n", parent.as_str()));
    }
    out.push_str(&format!(
        "- created: {} · updated: {}\n\n",
        session.created_ms, session.updated_ms
    ));
    out.push_str("## Transcript\n\n");
    for record in &export.journal {
        match record.kind {
            RecordKind::Message => {
                if let Some(raw) = record.payload.get("message")
                    && let Ok(message) =
                        serde_json::from_value::<vikram_contracts::Message>(raw.clone())
                {
                    let label = match message.role {
                        vikram_contracts::Role::User => "user",
                        vikram_contracts::Role::Assistant => "assistant",
                        vikram_contracts::Role::System => "system",
                        vikram_contracts::Role::Tool => "tool",
                    };
                    out.push_str(&format!("### {label} (seq {})\n\n", record.seq));
                    out.push_str(&message.text_body());
                    out.push('\n');
                    for block in &message.blocks {
                        match block {
                            vikram_contracts::Block::ToolCall { call } => {
                                out.push_str(&format!(
                                    "\n- tool call `{}`: `{}`\n",
                                    call.id.as_str(),
                                    call.name
                                ));
                            }
                            vikram_contracts::Block::Image { source, .. } => {
                                out.push_str(&format!("\n- image: {}\n", image_label(source)));
                            }
                            _ => {}
                        }
                    }
                    out.push('\n');
                }
            }
            RecordKind::ToolCall => {
                if let (Some(call), Some(name)) = (
                    record.payload.get("call").and_then(|v| v.as_str()),
                    record.payload.get("name").and_then(|v| v.as_str()),
                ) {
                    out.push_str(&format!(
                        "### tool call `{call}` — {name} (seq {})\n\n",
                        record.seq
                    ));
                }
            }
            RecordKind::ToolResult => {
                if let Some(content) = record.payload.get("content").and_then(|v| v.as_str()) {
                    out.push_str(&format!(
                        "### tool result (seq {})\n\n{content}\n\n",
                        record.seq
                    ));
                } else if let Some(raw) = record.payload.get("message")
                    && let Ok(message) =
                        serde_json::from_value::<vikram_contracts::Message>(raw.clone())
                {
                    out.push_str(&format!(
                        "### tool result (seq {})\n\n{}\n\n",
                        record.seq,
                        message.text_body()
                    ));
                }
            }
            RecordKind::Compaction => {
                out.push_str(&format!("_compaction marker (seq {})_\n\n", record.seq));
            }
            RecordKind::Status => {
                if record.payload.get("recovery").is_some() {
                    out.push_str(&format!(
                        "_recovered after an interruption (seq {})_\n\n",
                        record.seq
                    ));
                }
            }
            RecordKind::Policy
            | RecordKind::Approval
            | RecordKind::Cancellation
            | RecordKind::Activity
            | RecordKind::VerifyEvidence => {}
            RecordKind::Hook => {
                let point = record
                    .payload
                    .get("point")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                out.push_str(&format!(
                    "_plugin hooks decided at `{point}` (seq {})_\n\n",
                    record.seq
                ));
            }
        }
    }
    if !export.usage.is_empty() {
        let totals: u64 = export.usage.iter().map(|u| u.total_tokens).sum();
        out.push_str(&format!(
            "## Usage\n\n{} request(s), {totals} token(s)\n",
            export.usage.len()
        ));
    }
    out
}

/// The text an image block gets in an export: a URL names itself, inline data names its media
/// type and decoded size — never the base64 payload. Mirrors the transcript label, minus the
/// cache path the TUI writes.
fn image_label(source: &vikram_contracts::ImageSource) -> String {
    match source {
        vikram_contracts::ImageSource::Url { url } => format!("{url} · linked image"),
        vikram_contracts::ImageSource::Data { media_type, data } => match base64_len(data) {
            Some(bytes) => format!("{media_type} · {}", size_bytes(bytes)),
            None => format!("{media_type} · unreadable data"),
        },
    }
}

/// Decoded length of a base64 payload without decoding it, or `None` when the payload is not
/// well-formed base64 — so an export never claims a size for bytes it cannot vouch for.
fn base64_len(data: &str) -> Option<usize> {
    let trimmed = data.trim();
    if trimmed.is_empty() || !trimmed.len().is_multiple_of(4) {
        return None;
    }
    let padding = trimmed.bytes().rev().take_while(|&b| b == b'=').count();
    if padding > 2 {
        return None;
    }
    let body = &trimmed[..trimmed.len() - padding];
    if !body
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return None;
    }
    Some(trimmed.len() / 4 * 3 - padding)
}

fn size_bytes(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let kib = bytes as f64 / KIB;
    if kib < 1024.0 {
        return format!("{kib:.1}KiB");
    }
    format!("{:.1}MiB", kib / 1024.0)
}

fn map_session_row(row: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: SessionId::new(row.get::<_, String>(0)?),
        title: row.get(1)?,
        cwd: PathBuf::from(row.get::<_, String>(2)?),
        model: row.get(3)?,
        bot: row.get::<_, Option<String>>(4)?.map(BotId::new),
        created_ms: row.get::<_, i64>(5)? as u64,
        updated_ms: row.get::<_, i64>(6)? as u64,
        status: row.get(7)?,
        project_id: row.get::<_, Option<String>>(8)?.map(ProjectId::new),
        title_source: row.get(9)?,
        title_status: row.get(10)?,
        parent_session: row.get::<_, Option<String>>(11)?.map(SessionId::new),
        forked_from: row.get::<_, Option<String>>(12)?.map(SessionId::new),
    })
}

fn map_artifact(row: &rusqlite::Row) -> rusqlite::Result<ArtifactRow> {
    Ok(ArtifactRow {
        id: row.get(0)?,
        session: SessionId::new(row.get::<_, String>(1)?),
        project_id: row.get::<_, Option<String>>(2)?.map(ProjectId::new),
        bot: row.get::<_, Option<String>>(3)?.map(BotId::new),
        name: row.get(4)?,
        path: PathBuf::from(row.get::<_, String>(5)?),
        kind: row.get(6)?,
        mime: row.get(7)?,
        size: row.get::<_, i64>(8)? as u64,
        checksum: row.get(9)?,
        source: row.get(10)?,
        created_ms: row.get::<_, i64>(11)? as u64,
        updated_ms: row.get::<_, i64>(12)? as u64,
    })
}

fn storage(err: impl std::fmt::Display) -> VikramError {
    VikramError::Storage(err.to_string())
}

impl JournalSink for SqliteJournal {
    fn contract(&self) -> ContractDecl {
        ContractDecl::new(vikram_contracts::version::JOURNAL_SINK, 1, 0)
    }

    fn append(&self, record: &NewRecord) -> ContractResult<Appended> {
        let payload = serde_json::to_string(&record.payload).map_err(storage)?;
        if payload.len() > MAX_JOURNAL_PAYLOAD_BYTES {
            return Err(storage(StoreError::InvalidState(format!(
                "journal payload for session {} is {} bytes, over the {} byte cap",
                record.session.as_str(),
                payload.len(),
                MAX_JOURNAL_PAYLOAD_BYTES
            ))));
        }
        let mut conn = self.lock();
        // The seq comes from `MAX(seq)` inside this transaction. A deferred
        // transaction takes the read lock first, so two processes can both read
        // the same max and one then fails (or loses the record) at insert. Take
        // the write lock up front.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;

        if let Some(effect) = &record.effect {
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT seq FROM journal WHERE session = ?1 AND effect = ?2",
                    params![record.session.as_str(), effect.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage)?;
            if let Some(seq) = existing {
                return Ok(Appended::AlreadyApplied(seq as u64));
            }
        }

        let next: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM journal WHERE session = ?1",
                params![record.session.as_str()],
                |row| row.get(0),
            )
            .map_err(storage)?;

        tx.execute(
            "INSERT INTO journal (session, seq, ts_ms, kind, effect, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.session.as_str(),
                next,
                record.ts_ms as i64,
                kind_to_str(record.kind),
                record.effect.as_ref().map(|e| e.as_str().to_owned()),
                payload,
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
        Ok(Appended::Written(next as u64))
    }

    fn read_after(
        &self,
        session: &SessionId,
        after: u64,
        limit: usize,
    ) -> ContractResult<Vec<JournalRecord>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT seq, session, ts_ms, kind, effect, payload FROM journal
                 WHERE session = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(
                params![session.as_str(), after as i64, limit as i64],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        Ok(rows
            .into_iter()
            .filter_map(|(seq, session, ts_ms, kind, effect, payload)| {
                journal_record_from_raw(seq, session, ts_ms, kind, effect, payload)
            })
            .collect())
    }

    fn last_seq(&self, session: &SessionId) -> ContractResult<Option<u64>> {
        let conn = self.lock();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT MAX(seq) FROM journal WHERE session = ?1",
                params![session.as_str()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        Ok(seq.map(|s| s as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker_row(id: &str, status: &str, attempts: u32) -> WorkerRow {
        WorkerRow {
            id: id.into(),
            session: format!("ses-{id}"),
            parent: "ses-parent".into(),
            status: status.into(),
            attempts,
            record: format!("{{\"id\":\"{id}\"}}"),
            created_ms: 10,
            updated_ms: 10,
        }
    }

    #[test]
    fn workers_round_trip_and_upsert_replaces_the_row() {
        let store = Store::open_in_memory().unwrap();
        store
            .upsert_worker(&worker_row("wrk-1", "running", 1))
            .unwrap();
        store
            .upsert_worker(&worker_row("wrk-2", "partial", 1))
            .unwrap();
        assert_eq!(store.list_workers().unwrap().len(), 2);

        let mut changed = worker_row("wrk-1", "partial", 2);
        changed.updated_ms = 20;
        store.upsert_worker(&changed).unwrap();

        let rows = store.list_workers().unwrap();
        assert_eq!(rows.len(), 2, "a status change replaces, never appends");
        let row = store.get_worker("wrk-1").unwrap().expect("the row exists");
        assert_eq!(row.status, "partial");
        assert_eq!(row.attempts, 2);
        assert_eq!(row.updated_ms, 20);
        assert_eq!(store.get_worker("wrk-3").unwrap(), None);
    }

    #[test]
    fn workers_survive_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        {
            let store = Store::open(&path).unwrap();
            store
                .upsert_worker(&worker_row("wrk-1", "partial", 1))
                .unwrap();
        }
        let reopened = Store::open(&path).unwrap();
        let rows = reopened.list_workers().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "wrk-1");
        assert_eq!(rows[0].status, "partial");
    }

    #[test]
    fn session_plans_round_trip_and_die_with_the_session() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("planned", Path::new("/work"), None, 1)
            .unwrap();
        assert_eq!(store.session_plan(&session.id).unwrap(), None);

        store
            .set_session_plan(&session.id, 1, "[{\"text\":\"a\"}]", 2)
            .unwrap();
        assert_eq!(
            store.session_plan(&session.id).unwrap(),
            Some((1, "[{\"text\":\"a\"}]".to_owned()))
        );

        // A replacement keeps one row, at the newer revision.
        store
            .set_session_plan(&session.id, 2, "[{\"text\":\"b\"}]", 3)
            .unwrap();
        assert_eq!(
            store.session_plan(&session.id).unwrap(),
            Some((2, "[{\"text\":\"b\"}]".to_owned()))
        );

        store.delete_session(&session.id).unwrap();
        assert_eq!(store.session_plan(&session.id).unwrap(), None);
    }

    #[test]
    fn deleting_a_user_cascades_to_sessions_stamped_with_an_owner() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("Himanshu", 1).unwrap();
        let profile = store.create_profile(&user.id, "main", 1).unwrap();
        let session = store
            .create_session("owned", Path::new("/work"), None, 2)
            .unwrap();
        store.set_session_user(&session.id, &user.id).unwrap();
        store.set_session_profile(&session.id, &profile.id).unwrap();

        store.delete_user(&user.id).unwrap();
        assert!(
            store.list_all_sessions().unwrap().is_empty(),
            "the stamped session must cascade with its owner"
        );
    }

    #[test]
    fn a_broken_session_cascade_is_reported_instead_of_committed_as_success() {
        let store = Store::open_in_memory().unwrap();
        let row = store
            .create_session("Session 1", Path::new("/work"), Some("m"), 10)
            .unwrap();
        {
            let conn = store.lock();
            conn.execute("DROP TABLE hive_sessions", []).unwrap();
        }
        let err = store
            .delete_session(&row.id)
            .expect_err("a failed cascade must not be swallowed and committed");
        assert!(
            err.to_string().contains("hive_sessions"),
            "names the table: {err}"
        );
        assert!(
            store
                .list_sessions()
                .unwrap()
                .iter()
                .any(|s| s.id == row.id),
            "the transaction rolls back, so the session is not half-deleted"
        );
    }

    #[test]
    fn legacy_roster_tables_are_dropped_when_an_old_database_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        {
            // A database written before the roster tables were removed still carries them —
            // under both their current and their pre-rename names.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE teams (id TEXT PRIMARY KEY, name TEXT NOT NULL);
                 CREATE TABLE team_members (team TEXT NOT NULL, agent TEXT NOT NULL);
                 CREATE TABLE hive_rosters (id TEXT PRIMARY KEY, name TEXT NOT NULL);
                 CREATE TABLE hive_roster_members (roster TEXT NOT NULL, bot TEXT NOT NULL);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let conn = store.lock();
        for table in [
            "teams",
            "team_members",
            "hive_rosters",
            "hive_roster_members",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    params![table],
                    |row| row.get::<_, i64>(0),
                )
                .map(|n| n > 0)
                .unwrap();
            assert!(!exists, "{table} must be dropped");
        }
    }

    #[test]
    fn a_broken_identity_clear_is_reported_when_a_user_is_deleted() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("Himanshu", 1).unwrap();
        {
            let conn = store.lock();
            conn.execute("DROP TABLE active_identity", []).unwrap();
        }
        assert!(
            store.delete_user(&user.id).is_err(),
            "a failed cascade is not a clean delete"
        );
    }

    #[test]
    fn sessions_round_trip_and_delete_cascades_the_journal() {
        let store = Store::open_in_memory().unwrap();
        let row = store
            .create_session("Session 1", Path::new("/work"), Some("m"), 10)
            .unwrap();
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed, vec![row.clone()]);

        store
            .journal()
            .append(&NewRecord::new(
                row.id.clone(),
                RecordKind::Message,
                serde_json::json!({"text": "hi"}),
            ))
            .unwrap();

        store.delete_session(&row.id).unwrap();
        assert!(store.list_sessions().unwrap().is_empty());
        assert!(
            store
                .journal()
                .read_after(&row.id, 0, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_same_effect_is_never_applied_twice() {
        let store = Store::open_in_memory().unwrap();
        let session = SessionId::generate();
        let effect = EffectId::generate();
        let record = NewRecord::new(
            session.clone(),
            RecordKind::ToolResult,
            serde_json::json!({}),
        )
        .with_effect(effect.clone());

        let first = store.journal().append(&record).unwrap();
        let second = store.journal().append(&record).unwrap();
        assert!(matches!(first, Appended::Written(1)));
        assert_eq!(second, Appended::AlreadyApplied(1));
        assert_eq!(
            store.journal().read_after(&session, 0, 10).unwrap().len(),
            1
        );
    }

    #[test]
    fn journal_seqs_are_per_session_and_monotonic() {
        let store = Store::open_in_memory().unwrap();
        let a = SessionId::generate();
        let b = SessionId::generate();
        let journal = store.journal();
        assert_eq!(
            journal
                .append(&NewRecord::new(
                    a.clone(),
                    RecordKind::Message,
                    serde_json::json!(1)
                ))
                .unwrap(),
            Appended::Written(1)
        );
        assert_eq!(
            journal
                .append(&NewRecord::new(
                    b.clone(),
                    RecordKind::Message,
                    serde_json::json!(2)
                ))
                .unwrap(),
            Appended::Written(1)
        );
        assert_eq!(
            journal
                .append(&NewRecord::new(
                    a.clone(),
                    RecordKind::Status,
                    serde_json::json!(3)
                ))
                .unwrap(),
            Appended::Written(2)
        );
        assert_eq!(journal.last_seq(&a).unwrap(), Some(2));
        assert_eq!(journal.read_after(&a, 1, 10).unwrap()[0].seq, 2);
    }

    #[test]
    fn a_corrupt_journal_payload_does_not_fail_reads() {
        let store = Store::open_in_memory().unwrap();
        let session = SessionId::generate();
        let journal = store.journal();
        journal
            .append(&NewRecord::new(
                session.clone(),
                RecordKind::Message,
                serde_json::json!({"text": "before"}),
            ))
            .unwrap();
        // Written past the sink so the append path cannot produce it: one row whose payload is
        // not JSON at all.
        store
            .lock()
            .execute(
                "INSERT INTO journal (session, seq, ts_ms, kind, effect, payload)
                 VALUES (?1, 2, 1, 'message', NULL, 'not-json{')",
                params![session.as_str()],
            )
            .unwrap();
        journal
            .append(&NewRecord::new(
                session.clone(),
                RecordKind::Status,
                serde_json::json!({"ok": true}),
            ))
            .unwrap();

        let rows = journal.read_after(&session, 0, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].seq, 1);
        assert_eq!(rows[1].seq, 3);
        assert_eq!(journal.last_seq(&session).unwrap(), Some(3));

        let replayed = store.replay_messages(&session).unwrap();
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[0].seq, 1);
        assert_eq!(replayed[1].seq, 3);
    }

    #[test]
    fn agent_profiles_persist_and_update_in_place() {
        let store = Store::open_in_memory().unwrap();
        let mut row = BotRow {
            id: BotId::generate(),
            name: "Rudra".into(),
            role: "Implementer".into(),
            description: "builds".into(),
            icon: None,
            created_ms: 1,
            soul: String::new(),
        };
        store.save_bot(&row).unwrap();
        row.description = "builds carefully".into();
        store.save_bot(&row).unwrap();
        let listed = store.list_bots().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].description, "builds carefully");

        // The standing instructions ride with the same row, so a bot is still itself after a restart.
        row.soul = "review every diff before you build".into();
        store.save_bot(&row).unwrap();
        let listed = store.list_bots().unwrap();
        assert_eq!(listed[0].soul, "review every diff before you build");
    }

    fn entity_row(slug: &str, profile: Option<ProfileId>) -> EntityRow {
        EntityRow {
            id: EntityId::generate(),
            owner_user: None,
            kind: EntityKind::Agent,
            name: slug.to_owned(),
            slug: slug.to_owned(),
            title: String::new(),
            role: "agent".into(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: profile,
            status: "active".into(),
            created_ms: 1,
            updated_ms: 1,
        }
    }

    #[test]
    fn save_entity_round_trips_the_profile_it_was_given() {
        let store = Store::open_in_memory().unwrap();
        let profile = ProfileId::new("prof-1");
        let row = entity_row("rudra", Some(profile.clone()));
        store.save_entity(&row).unwrap();

        let stored = store.get_entity(&row.id).unwrap().expect("the row exists");
        assert_eq!(stored.profile_id, Some(profile));
    }

    #[test]
    fn deleting_a_profile_deletes_its_private_entities() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("U", 1).unwrap();
        let profile = store.create_profile(&user.id, "p", 1).unwrap();
        let row = entity_row("rudra", Some(profile.id.clone()));
        store.save_entity(&row).unwrap();

        store.delete_profile(&profile.id).unwrap();

        assert!(
            store.get_entity(&row.id).unwrap().is_none(),
            "a private agent must not survive its profile"
        );
        assert!(
            store
                .list_entities_for_profile(&profile.id)
                .unwrap()
                .is_empty(),
            "it must not be re-owned as a shared entity either"
        );
    }

    #[test]
    fn two_profiles_can_each_own_an_entity_with_the_same_slug() {
        let store = Store::open_in_memory().unwrap();
        let alpha = entity_row("rudra", Some(ProfileId::new("prof-alpha")));
        let beta = entity_row("rudra", Some(ProfileId::new("prof-beta")));
        store.save_entity(&alpha).unwrap();
        store.save_entity(&beta).unwrap();
        assert_eq!(
            store
                .list_entities_for_profile(&ProfileId::new("prof-alpha"))
                .unwrap(),
            vec![alpha]
        );
    }

    #[test]
    fn a_second_machine_wide_entity_with_the_same_slug_is_refused() {
        let store = Store::open_in_memory().unwrap();
        let owned = |slug: &str| EntityRow {
            owner_user: Some(UserId::new("user-1")),
            ..entity_row(slug, None)
        };
        store.save_entity(&owned("rudra")).unwrap();
        assert!(store.save_entity(&owned("rudra")).is_err());
    }

    #[test]
    fn a_second_shared_entity_with_the_same_slug_is_refused() {
        let store = Store::open_in_memory().unwrap();
        store.save_entity(&entity_row("rudra", None)).unwrap();
        assert!(store.save_entity(&entity_row("rudra", None)).is_err());
    }

    #[test]
    fn an_entity_created_for_a_profile_is_listed_only_there() {
        let store = Store::open_in_memory().unwrap();
        let alpha = ProfileId::new("prof-alpha");
        let beta = ProfileId::new("prof-beta");
        let scoped = entity_row("alpha-only", Some(alpha.clone()));
        let shared = entity_row("machine-wide", None);
        store.save_entity(&scoped).unwrap();
        store.save_entity(&shared).unwrap();

        let alpha_rows = store.list_entities_for_profile(&alpha).unwrap();
        assert_eq!(alpha_rows.len(), 2, "its own row plus the machine-wide one");
        assert!(alpha_rows.contains(&scoped));

        let beta_rows = store.list_entities_for_profile(&beta).unwrap();
        assert_eq!(beta_rows, vec![shared.clone()]);
        assert!(
            !beta_rows.contains(&scoped),
            "a profile-owned row is not listed for another profile"
        );

        assert_eq!(
            store.list_entities().unwrap().len(),
            2,
            "the machine-wide listing still returns everything"
        );
    }

    #[test]
    fn users_profiles_entities_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let now = 10;
        let user = store.create_user("Himanshu", now).unwrap();
        let profile = store.create_profile(&user.id, "dev", now + 1).unwrap();
        assert_eq!(store.list_profiles_by_user(&user.id).unwrap().len(), 1);

        let entity = EntityRow {
            id: EntityId::generate(),
            owner_user: Some(user.id.clone()),
            kind: EntityKind::Agent,
            name: "Rudra".into(),
            slug: "rudra".into(),
            title: "Senior Developer".into(),
            role: "coder".into(),
            specialization: "rust".into(),
            description: "builds".into(),
            icon: None,
            model: None,
            profile_id: Some(profile.id.clone()),
            status: "active".into(),
            created_ms: now,
            updated_ms: now,
        };
        store.save_entity(&entity).unwrap();
        assert_eq!(
            store
                .list_entities_by_kind(EntityKind::Agent)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(store.get_entity(&entity.id).unwrap().unwrap().slug, "rudra");

        // active identity
        let ident = ActiveIdentity {
            user: Some(user.id.clone()),
            profile: Some(profile.id.clone()),
            main_agent: Some(entity.id.clone()),
        };
        store.set_active_identity(&ident).unwrap();
        assert_eq!(store.get_active_identity().unwrap(), ident);

        // delete user cascades
        store.delete_user(&user.id).unwrap();
        assert!(store.list_users().unwrap().is_empty());
        assert!(store.list_profiles().unwrap().is_empty());
        assert!(store.list_entities().unwrap().is_empty());
    }

    #[test]
    fn hive_sessions_participants_messages_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let now = 5;
        let user = store.create_user("U", now).unwrap();
        let hive_row = HiveRow {
            id: HiveId::generate(),
            owner_user: user.id.clone(),
            profile_id: None,
            name: "Forge".into(),
            objective: "build".into(),
            session_id: None,
            state: "active".into(),
            policy: "cooperative".into(),
            created_ms: now,
            updated_ms: now,
        };
        let hive = store.create_hive(&hive_row).unwrap();
        let agent_ent = EntityRow {
            id: EntityId::generate(),
            owner_user: None,
            kind: EntityKind::Agent,
            name: "Rudra".into(),
            slug: "rudra".into(),
            title: "Senior Developer".into(),
            role: "coder".into(),
            specialization: "rust".into(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".into(),
            created_ms: now,
            updated_ms: now,
        };
        store.save_entity(&agent_ent).unwrap();
        let part = HiveParticipantRow {
            hive: hive.id.clone(),
            entity: agent_ent.id.clone(),
            kind: EntityKind::Agent,
            role: "member".into(),
            joined_ms: now,
        };
        store.add_hive_participant(&part).unwrap();
        assert_eq!(store.list_hive_participants(&hive.id).unwrap().len(), 1);

        let msg = HiveMessageRow {
            id: HiveMessageId::generate(),
            hive: hive.id.clone(),
            sender: "rudra".into(),
            sender_kind: "agent".into(),
            content: "hello".into(),
            task_ref: None,
            ts_ms: now,
        };
        store.append_hive_message(&msg).unwrap();
        assert_eq!(store.list_hive_messages(&hive.id).unwrap().len(), 1);

        // delete hive cascades
        store.delete_hive(&hive.id).unwrap();
        assert!(store.list_hives().unwrap().is_empty());
        assert!(store.list_hive_participants(&hive.id).unwrap().is_empty());
        assert!(store.list_hive_messages(&hive.id).unwrap().is_empty());
    }

    #[test]
    fn delete_profile_cascades_sessions() {
        let store = Store::open_in_memory().unwrap();
        let now = 1;
        let user = store.create_user("U", now).unwrap();
        let profile = store.create_profile(&user.id, "p", now).unwrap();
        let sess = store
            .create_session("s", std::path::Path::new("/w"), None, now)
            .unwrap();
        // manually link session to profile via update? sessions table has profile_id column added.
        // Just verify profile delete doesn't panic.
        store.delete_profile(&profile.id).unwrap();
        assert!(store.get_profile(&profile.id).unwrap().is_none());
        let _ = sess;
    }

    #[test]
    fn usage_ledger_round_trips_and_separates_measured_from_estimated() {
        let store = Store::open_in_memory().unwrap();
        let sess = store
            .create_session("s", std::path::Path::new("/w"), Some("gpt"), 1)
            .unwrap();

        store
            .record_usage(&UsageRow {
                id: 0,
                session: sess.id.clone(),
                ts_ms: 10,
                model: "gpt".into(),
                prompt_tokens: 100,
                completion_tokens: 40,
                total_tokens: 140,
                measured: true,
                cache_read_tokens: 60,
                cache_write_tokens: 20,
            })
            .unwrap();
        store
            .record_usage(&UsageRow {
                id: 0,
                session: sess.id.clone(),
                ts_ms: 20,
                model: "gpt".into(),
                prompt_tokens: 30,
                completion_tokens: 10,
                total_tokens: 40,
                measured: false,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            })
            .unwrap();

        let rows = store.list_usage(&sess.id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ts_ms, 10);
        assert!(rows[0].measured);
        assert!(!rows[1].measured);
        assert_eq!(rows[0].prompt_tokens, 100);
        assert_eq!(rows[0].cache_read_tokens, 60);
        assert_eq!(rows[0].cache_write_tokens, 20);
        assert_eq!(rows[1].cache_read_tokens, 0);
        assert_eq!(rows[1].cache_write_tokens, 0);

        let totals = store.usage_totals(&sess.id).unwrap();
        assert_eq!(totals.requests, 2);
        assert_eq!(
            totals.measured_requests, 1,
            "only the reported exchange counts as measured"
        );
        assert_eq!(totals.prompt_tokens, 130);
        assert_eq!(totals.completion_tokens, 50);
        assert_eq!(totals.total_tokens, 180);
        assert_eq!(totals.cache_read_tokens, 60);
        assert_eq!(totals.cache_write_tokens, 20);
    }

    #[test]
    fn usage_grand_totals_span_sessions_and_delete_cascades() {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .create_session("a", std::path::Path::new("/w"), None, 1)
            .unwrap();
        let b = store
            .create_session("b", std::path::Path::new("/w"), None, 1)
            .unwrap();
        for (session, tokens) in [(&a.id, 500u64), (&b.id, 250u64)] {
            store
                .record_usage(&UsageRow {
                    id: 0,
                    session: session.clone(),
                    ts_ms: 1,
                    model: "m".into(),
                    prompt_tokens: tokens / 2,
                    completion_tokens: tokens - tokens / 2,
                    total_tokens: tokens,
                    measured: true,
                    cache_read_tokens: tokens / 10,
                    cache_write_tokens: tokens / 25,
                })
                .unwrap();
        }

        let grand = store.usage_grand_totals().unwrap();
        assert_eq!(grand.requests, 2);
        assert_eq!(grand.total_tokens, 750);
        assert_eq!(grand.cache_read_tokens, 75);
        assert_eq!(grand.cache_write_tokens, 30);

        store.delete_session(&a.id).unwrap();
        assert!(
            store.list_usage(&a.id).unwrap().is_empty(),
            "usage must cascade with the session"
        );
        assert_eq!(store.usage_grand_totals().unwrap().total_tokens, 250);
    }

    #[test]
    fn an_empty_ledger_reports_zero_totals() {
        let store = Store::open_in_memory().unwrap();
        let sess = store
            .create_session("s", std::path::Path::new("/w"), None, 1)
            .unwrap();
        assert_eq!(
            store.usage_totals(&sess.id).unwrap(),
            UsageTotals::default()
        );
        assert_eq!(store.usage_grand_totals().unwrap(), UsageTotals::default());
    }

    fn usage_row(session: &SessionId, ts_ms: u64) -> UsageRow {
        UsageRow {
            id: 0,
            session: session.clone(),
            ts_ms,
            model: "m".into(),
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
            measured: true,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }
    }

    fn file_change(session: &SessionId, ts_ms: u64) -> FileChangeRow {
        FileChangeRow {
            id: format!("fc-{ts_ms}"),
            session: session.clone(),
            bot: None,
            path: PathBuf::from("/w/file"),
            operation: "modify".into(),
            checksum_before: None,
            checksum_after: None,
            size: None,
            checkpoint_path: None,
            ts_ms,
        }
    }

    fn ticket_event(ticket: &TicketId, ts_ms: u64) -> TicketEventRow {
        TicketEventRow {
            id: TicketEventId::generate(),
            ticket: ticket.clone(),
            ts_ms,
            kind: "note".into(),
            actor_key: None,
            payload: serde_json::json!({}),
        }
    }

    fn hive_message(hive: &HiveId, ts_ms: u64) -> HiveMessageRow {
        HiveMessageRow {
            id: HiveMessageId::generate(),
            hive: hive.clone(),
            sender: "u".into(),
            sender_kind: "user".into(),
            content: "hi".into(),
            task_ref: None,
            ts_ms,
        }
    }

    fn seed_retention_rows(store: &Store) -> (SessionId, TicketId, HiveId) {
        let sess = store
            .create_session("s", Path::new("/w"), None, 1)
            .unwrap()
            .id;
        let ticket = TicketId::generate();
        let hive = HiveId::generate();
        let now = 1_000_000u64;
        store.record_usage(&usage_row(&sess, 100)).unwrap();
        store.record_usage(&usage_row(&sess, now)).unwrap();
        store.record_file_change(&file_change(&sess, 100)).unwrap();
        store.record_file_change(&file_change(&sess, now)).unwrap();
        store
            .append_ticket_event(&ticket_event(&ticket, 100))
            .unwrap();
        store
            .append_ticket_event(&ticket_event(&ticket, now))
            .unwrap();
        store
            .append_hive_message(&hive_message(&hive, 100))
            .unwrap();
        store
            .append_hive_message(&hive_message(&hive, now))
            .unwrap();
        (sess, ticket, hive)
    }

    #[test]
    fn prune_retention_drops_old_rows_and_keeps_recent_ones() {
        let store = Store::open_in_memory().unwrap();
        let (sess, ticket, hive) = seed_retention_rows(&store);
        let now = 1_000_000u64;

        let deleted = store.prune_retention(now, 10_000).unwrap();
        assert_eq!(deleted, 4, "one stale row per side table");
        assert_eq!(store.list_usage(&sess).unwrap().len(), 1);
        assert_eq!(store.list_usage(&sess).unwrap()[0].ts_ms, now);
        assert_eq!(store.list_file_changes(&sess).unwrap().len(), 1);
        assert_eq!(store.list_ticket_events(&ticket).unwrap().len(), 1);
        assert_eq!(store.list_hive_messages(&hive).unwrap().len(), 1);
    }

    #[test]
    fn prune_retention_leaves_everything_when_nothing_is_old() {
        let store = Store::open_in_memory().unwrap();
        seed_retention_rows(&store);
        assert_eq!(store.prune_retention(1_000_000, RETENTION_MS).unwrap(), 0);
    }

    #[test]
    fn ticket_message_page_applies_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        let ticket = TicketId::generate();
        for i in 0..5u64 {
            store
                .append_ticket_message(&TicketMessageRow {
                    id: TicketMessageId::generate(),
                    ticket: ticket.clone(),
                    author_key: "u".into(),
                    author_kind: "user".into(),
                    content: format!("m{i}"),
                    visibility: "shared".into(),
                    ts_ms: 100 + i,
                    task_ref: None,
                })
                .unwrap();
        }

        let all = store.list_ticket_messages(&ticket).unwrap();
        assert_eq!(all.len(), 5);
        let page = store
            .list_ticket_messages_page(&ticket, Some(2), 1)
            .unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].content, "m1");
        assert_eq!(page[1].content, "m2");
        let tail = store
            .list_ticket_messages_page(&ticket, Some(10), 4)
            .unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].content, "m4");
        assert!(
            store
                .list_ticket_messages_page(&ticket, Some(2), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .list_ticket_messages_page(&ticket, None, 0)
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn hive_message_page_applies_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        let hive = HiveId::generate();
        for i in 0..5u64 {
            store
                .append_hive_message(&hive_message(&hive, 100 + i))
                .unwrap();
        }

        let page = store.list_hive_messages_page(&hive, Some(2), 1).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].ts_ms, 101);
        assert_eq!(page[1].ts_ms, 102);
        assert!(
            store
                .list_hive_messages_page(&hive, Some(2), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.list_hive_messages_page(&hive, None, 0).unwrap().len(),
            5
        );
        assert_eq!(store.list_hive_messages(&hive).unwrap().len(), 5);
    }

    #[test]
    fn ticket_event_page_applies_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        let ticket = TicketId::generate();
        for i in 0..5u64 {
            store
                .append_ticket_event(&ticket_event(&ticket, 100 + i))
                .unwrap();
        }

        let page = store.list_ticket_events_page(&ticket, Some(2), 3).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].ts_ms, 103);
        assert_eq!(page[1].ts_ms, 104);
        assert!(
            store
                .list_ticket_events_page(&ticket, Some(2), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.list_ticket_events(&ticket).unwrap().len(), 5);
    }

    #[test]
    fn usage_page_applies_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("s", Path::new("/w"), None, 1)
            .unwrap()
            .id;
        for i in 0..5u64 {
            store.record_usage(&usage_row(&session, 100 + i)).unwrap();
        }

        let page = store.list_usage_page(&session, Some(2), 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].ts_ms, 102);
        assert_eq!(page[1].ts_ms, 103);
        assert!(
            store
                .list_usage_page(&session, Some(2), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.list_usage(&session).unwrap().len(), 5);
    }

    #[test]
    fn file_changes_page_applies_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("s", Path::new("/w"), None, 1)
            .unwrap()
            .id;
        for i in 0..5u64 {
            store
                .record_file_change(&file_change(&session, 100 + i))
                .unwrap();
        }

        let page = store.list_file_changes_page(&session, Some(2), 4).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].ts_ms, 104);
        assert!(
            store
                .list_file_changes_page(&session, Some(2), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.list_file_changes(&session).unwrap().len(), 5);
    }

    #[test]
    fn assignment_pages_apply_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        let ticket = TicketId::generate();
        for i in 0..5u64 {
            store
                .create_assignment(&AssignmentRow {
                    id: AssignmentId::generate(),
                    ticket: ticket.clone(),
                    parent_assignment: None,
                    assignee_key: "agent".into(),
                    assignee_kind: "agent".into(),
                    entity_id: None,
                    title: format!("a{i}"),
                    description: String::new(),
                    status: "open".into(),
                    strategy: None,
                    result: None,
                    error: None,
                    created_ms: 100 + i,
                    updated_ms: 100 + i,
                    completed_ms: None,
                })
                .unwrap();
        }

        let page = store.list_assignments_page(&ticket, Some(2), 1).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].title, "a1");
        assert_eq!(page[1].title, "a2");
        assert_eq!(store.list_assignments(&ticket).unwrap().len(), 5);

        let by_assignee = store
            .list_assignments_by_assignee_page("agent", Some(3), 2)
            .unwrap();
        assert_eq!(by_assignee.len(), 3);
        assert_eq!(by_assignee[0].title, "a2");
        assert_eq!(
            store.list_assignments_by_assignee("agent").unwrap().len(),
            5
        );
    }

    #[test]
    fn ticket_pages_apply_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..5u64 {
            store
                .create_ticket(&TicketRow {
                    id: TicketId::generate(),
                    owner_key: "u".into(),
                    owner_kind: "user".into(),
                    title: format!("t{i}"),
                    description: String::new(),
                    request: String::new(),
                    kind: "task".into(),
                    status: "open".into(),
                    parent_ticket: None,
                    hive_id: None,
                    session_id: None,
                    strategy: None,
                    result: None,
                    failure_reason: None,
                    created_ms: 100 + i,
                    updated_ms: 100 + i,
                    closed_ms: None,
                    priority: 0,
                })
                .unwrap();
        }

        let page = store.list_tickets_page(Some(2), 1).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].title, "t1");
        assert_eq!(page[1].title, "t2");
        assert!(store.list_tickets_page(Some(2), 10).unwrap().is_empty());
        assert_eq!(store.list_tickets().unwrap().len(), 5);

        let by_status = store
            .list_tickets_by_status_page("open", Some(2), 3)
            .unwrap();
        assert_eq!(by_status.len(), 2);
        assert_eq!(by_status[0].title, "t3");
        assert_eq!(store.list_tickets_by_status("open").unwrap().len(), 5);
    }

    #[test]
    fn session_pages_apply_limit_and_offset() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..5u64 {
            store
                .create_session(&format!("s{i}"), Path::new("/w"), None, 100 + i)
                .unwrap();
        }

        let page = store.list_sessions_page(Some(2), 1).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].title, "s1");
        assert_eq!(page[1].title, "s2");
        assert!(store.list_sessions_page(Some(2), 10).unwrap().is_empty());
        assert_eq!(store.list_sessions().unwrap().len(), 5);

        let recent = store.list_recent_sessions_page(Some(2), 0).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].title, "s4");
        assert_eq!(recent[1].title, "s3");
        assert_eq!(store.list_recent_sessions().unwrap().len(), 5);

        let browsed = store.browse_sessions_page(Some(3), 1).unwrap();
        assert_eq!(browsed.len(), 3);
        assert_eq!(browsed[0].0.title, "s3");
        assert_eq!(store.browse_sessions().unwrap().len(), 5);
    }

    #[test]
    fn replay_messages_page_and_tail_bound_the_journal_read() {
        let store = Store::open_in_memory().unwrap();
        let session = SessionId::generate();
        let journal = store.journal();
        for i in 0..5 {
            journal
                .append(&NewRecord::new(
                    session.clone(),
                    RecordKind::Message,
                    serde_json::json!(i),
                ))
                .unwrap();
        }

        let page = store.replay_messages_page(&session, Some(2), 1).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].seq, 2);
        assert_eq!(page[1].seq, 3);
        assert!(
            store
                .replay_messages_page(&session, Some(2), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.replay_messages(&session).unwrap().len(), 5);

        let tail = store.replay_messages_tail(&session, 2).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].seq, 4);
        assert_eq!(tail[1].seq, 5);
        assert!(store.replay_messages_tail(&session, 0).unwrap().is_empty());
        assert_eq!(store.replay_messages_tail(&session, 100).unwrap().len(), 5);
    }

    fn journal_rows(store: &Store) -> i64 {
        store
            .lock()
            .query_row("SELECT COUNT(*) FROM journal", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn prune_journal_removes_only_old_orphans_and_keeps_every_live_row() {
        let store = Store::open_in_memory().unwrap();
        let live = store
            .create_session("live", Path::new("/work"), None, 1)
            .unwrap();
        let archived = store
            .create_session("archived", Path::new("/work"), None, 1)
            .unwrap();
        store
            .set_session_status(&archived.id, "archived", 2)
            .unwrap();
        let orphan = SessionId::generate();
        let journal = store.journal();
        for (session, ts) in [
            (&live.id, 100u64),
            (&live.id, 200),
            (&archived.id, 100),
            (&orphan, 100),
            (&orphan, 900),
        ] {
            journal
                .append(
                    &NewRecord::new(
                        session.clone(),
                        RecordKind::Message,
                        serde_json::json!({"ts": ts}),
                    )
                    .at(ts),
                )
                .unwrap();
        }

        let report = store.prune_journal(1_000, 500).unwrap();
        assert_eq!(
            report.deleted, 1,
            "only the stale orphan row is unreachable"
        );
        assert_eq!(report.kept_sessions, 3);
        assert_eq!(report.kept_recent_orphans, 1);
        assert_eq!(journal_rows(&store), 4);

        // Replay still sees the whole live and archived transcripts, seqs intact.
        let live_records = store.replay_messages(&live.id).unwrap();
        assert_eq!(live_records.len(), 2);
        assert_eq!(live_records[0].seq, 1);
        assert_eq!(live_records[1].seq, 2);
        assert_eq!(store.journal().last_seq(&live.id).unwrap(), Some(2));
        assert_eq!(store.replay_messages(&archived.id).unwrap().len(), 1);
        assert_eq!(store.replay_messages(&orphan).unwrap().len(), 1);
    }

    #[test]
    fn prune_journal_never_touches_rows_a_live_session_still_replays() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("old", Path::new("/work"), None, 1)
            .unwrap();
        let journal = store.journal();
        // A compaction marker plus the folded prefix it summarizes: the prefix must survive or
        // the marker can no longer line up on replay and its summary is dropped.
        for i in 0..4u64 {
            journal
                .append(
                    &NewRecord::new(
                        session.id.clone(),
                        RecordKind::Message,
                        serde_json::json!({"i": i}),
                    )
                    .at(10 + i),
                )
                .unwrap();
        }
        journal
            .append(
                &NewRecord::new(
                    session.id.clone(),
                    RecordKind::Compaction,
                    serde_json::json!({
                        "summary": {"role": "system", "blocks": []},
                        "through_seq": 4,
                        "folded_messages": 3,
                    }),
                )
                .at(20),
            )
            .unwrap();

        // Far-future prune: age is not the safety boundary for live sessions, ownership is.
        let report = store.prune_journal(u64::MAX / 2, RETENTION_MS).unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_sessions, 5);
        let records = store.replay_messages(&session.id).unwrap();
        assert_eq!(records.len(), 5);
        assert_eq!(records[4].kind, RecordKind::Compaction);
    }

    #[test]
    fn prune_journal_drops_only_the_compaction_covered_prefix() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("folded", Path::new("/work"), None, 1)
            .unwrap();
        let plain = store
            .create_session("plain", Path::new("/work"), None, 1)
            .unwrap();
        let journal = store.journal();
        // seqs 1-4: folded originals. seq 5: the marker covering through_seq 4.
        // seqs 6-7: the kept tail.
        for i in 0..4u64 {
            journal
                .append(
                    &NewRecord::new(
                        session.id.clone(),
                        RecordKind::Message,
                        serde_json::json!({"i": i}),
                    )
                    .at(100 + i),
                )
                .unwrap();
        }
        journal
            .append(
                &NewRecord::new(
                    session.id.clone(),
                    RecordKind::Compaction,
                    serde_json::json!({
                        "summary": {"role": "system", "blocks": []},
                        "through_seq": 4,
                        "folded_messages": 3,
                    }),
                )
                .at(200),
            )
            .unwrap();
        for i in 0..2u64 {
            journal
                .append(
                    &NewRecord::new(
                        session.id.clone(),
                        RecordKind::Message,
                        serde_json::json!({"tail": i}),
                    )
                    .at(300 + i),
                )
                .unwrap();
        }
        for i in 0..2u64 {
            journal
                .append(
                    &NewRecord::new(
                        plain.id.clone(),
                        RecordKind::Message,
                        serde_json::json!({"i": i}),
                    )
                    .at(100 + i),
                )
                .unwrap();
        }

        // Without the note the marker alone authorizes nothing.
        let report = store.prune_journal(1_000_000, 1).unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(store.replay_messages(&session.id).unwrap().len(), 7);

        store.note_session_compaction(&session.id, 4).unwrap();
        assert_eq!(store.prunable_through_seq(&session.id).unwrap(), Some(4));
        assert_eq!(store.prunable_through_seq(&plain.id).unwrap(), None);

        let report = store.prune_journal(1_000_000, 1).unwrap();
        assert_eq!(report.deleted, 4, "only the covered prefix goes");
        let records = store.replay_messages(&session.id).unwrap();
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![5, 6, 7]
        );
        assert_eq!(records[0].kind, RecordKind::Compaction);
        assert_eq!(store.replay_messages(&plain.id).unwrap().len(), 2);

        // A second, earlier note cannot move the prune point backwards.
        store.note_session_compaction(&session.id, 2).unwrap();
        assert_eq!(store.prunable_through_seq(&session.id).unwrap(), Some(4));
        let report = store.prune_journal(1_000_000, 1).unwrap();
        assert_eq!(report.deleted, 0, "nothing left inside the covered span");
    }

    #[test]
    fn a_folded_prefix_stays_readable_until_the_age_floor() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("folded", Path::new("/work"), None, 1)
            .unwrap();
        let journal = store.journal();
        for i in 0..6u64 {
            journal
                .append(
                    &NewRecord::new(
                        session.id.clone(),
                        RecordKind::Message,
                        serde_json::json!({"i": i}),
                    )
                    .at(1_000 + i),
                )
                .unwrap();
        }
        store.note_session_compaction(&session.id, 4).unwrap();

        // The fold is fresh: the retention window has not passed, so nothing is deleted and the
        // operator can still read the messages the model stopped being sent.
        let report = store.prune_journal(1_000, 500).unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(store.replay_messages(&session.id).unwrap().len(), 6);

        // Once the covered rows are older than the window, the deep prune still bounds the table.
        let report = store.prune_journal(2_000, 500).unwrap();
        assert_eq!(report.deleted, 4, "only the covered prefix ages out");
        assert_eq!(
            store
                .replay_messages(&session.id)
                .unwrap()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            vec![5, 6]
        );
    }

    #[test]
    fn session_compaction_dies_with_its_session_and_forks_with_its_journal() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("folded", Path::new("/work"), None, 1)
            .unwrap();
        let journal = store.journal();
        journal
            .append(
                &NewRecord::new(
                    session.id.clone(),
                    RecordKind::Message,
                    serde_json::json!({"i": 0}),
                )
                .at(1),
            )
            .unwrap();
        store.note_session_compaction(&session.id, 1).unwrap();

        let fork = store.fork_session(&session.id, 2).unwrap().unwrap();
        assert_eq!(
            store.prunable_through_seq(&fork.id).unwrap(),
            Some(1),
            "the fork's copied journal carries the same coverage"
        );

        store.delete_session(&session.id).unwrap();
        assert_eq!(store.prunable_through_seq(&session.id).unwrap(), None);
        assert_eq!(store.prunable_through_seq(&fork.id).unwrap(), Some(1));
    }

    fn artifact_row(id: &str, session: &SessionId, path: &str) -> ArtifactRow {
        ArtifactRow {
            id: id.into(),
            session: session.clone(),
            project_id: None,
            bot: None,
            name: "result.md".into(),
            path: PathBuf::from(path),
            kind: "data".into(),
            mime: Some("text/markdown".into()),
            size: 12,
            checksum: None,
            source: Some("worker".into()),
            created_ms: 1,
            updated_ms: 1,
        }
    }

    #[test]
    fn a_fork_carries_the_source_artifact_index() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("with artifact", Path::new("/work"), None, 1)
            .unwrap();
        store
            .register_artifact(&artifact_row("art-1", &session.id, "/work/result.md"))
            .unwrap();

        let fork = store.fork_session(&session.id, 2).unwrap().unwrap();
        let fork_rows = store.list_artifacts(Some(&fork.id)).unwrap();
        assert_eq!(fork_rows.len(), 1, "the fork sees the inherited artifact");
        assert_eq!(fork_rows[0].session, fork.id);
        assert_eq!(fork_rows[0].path, PathBuf::from("/work/result.md"));
        assert_ne!(
            fork_rows[0].id, "art-1",
            "the copy gets its own id so both sessions keep a row"
        );

        let source_rows = store.list_artifacts(Some(&session.id)).unwrap();
        assert_eq!(source_rows.len(), 1);
        assert_eq!(source_rows[0].id, "art-1", "the source keeps its own entry");

        // Registering the same path for the fork updates the fork's row, not the source's.
        let mut again = artifact_row("art-2", &fork.id, "/work/result.md");
        again.name = "renamed.md".into();
        again.updated_ms = 9;
        store.register_artifact(&again).unwrap();
        let fork_rows = store.list_artifacts(Some(&fork.id)).unwrap();
        assert_eq!(fork_rows.len(), 1, "same path + same session upserts");
        assert_eq!(fork_rows[0].name, "renamed.md");
        assert_eq!(fork_rows[0].updated_ms, 9);
        let source_rows = store.list_artifacts(Some(&session.id)).unwrap();
        assert_eq!(source_rows[0].name, "result.md");
    }

    #[test]
    fn the_same_path_can_be_indexed_under_two_sessions() {
        let store = Store::open_in_memory().unwrap();
        let a = store
            .create_session("a", Path::new("/work"), None, 1)
            .unwrap();
        let b = store
            .create_session("b", Path::new("/work"), None, 1)
            .unwrap();
        store
            .register_artifact(&artifact_row("art-a", &a.id, "/work/shared.md"))
            .unwrap();
        store
            .register_artifact(&artifact_row("art-b", &b.id, "/work/shared.md"))
            .unwrap();
        assert_eq!(store.list_artifacts(Some(&a.id)).unwrap().len(), 1);
        assert_eq!(store.list_artifacts(Some(&b.id)).unwrap().len(), 1);
        assert_eq!(store.list_artifacts(None).unwrap().len(), 2);
    }

    #[test]
    fn verify_artifacts_reports_missing_and_resized_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("artifacts", Path::new("/work"), None, 1)
            .unwrap();
        let ok_path = dir.path().join("ok.txt");
        let missing_path = dir.path().join("missing.txt");
        let resized_path = dir.path().join("resized.txt");
        std::fs::write(&ok_path, "hello").unwrap();
        std::fs::write(&missing_path, "hello").unwrap();
        std::fs::write(&resized_path, "hello").unwrap();

        for (id, path, size) in [
            ("art-ok", &ok_path, 5),
            ("art-missing", &missing_path, 5),
            ("art-resized", &resized_path, 5),
        ] {
            let mut row = artifact_row(id, &session.id, &path.to_string_lossy());
            row.size = size;
            store.register_artifact(&row).unwrap();
        }
        std::fs::remove_file(&missing_path).unwrap();
        std::fs::write(&resized_path, "hello world").unwrap();

        let issues = store.verify_artifacts(&session.id).unwrap();
        assert_eq!(issues.len(), 2, "the unchanged artifact is not reported");
        let missing = issues
            .iter()
            .find(|i| i.artifact_id == "art-missing")
            .expect("the removed file is reported");
        assert_eq!(missing.reason, "missing");
        let resized = issues
            .iter()
            .find(|i| i.artifact_id == "art-resized")
            .expect("the changed file is reported");
        assert!(
            resized.reason.contains("size changed") && resized.reason.contains("11"),
            "{}",
            resized.reason
        );
        assert!(
            store
                .verify_artifacts(&SessionId::new("ses-unknown"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn re_registering_the_same_checksum_and_kind_updates_one_row() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("dedupe", Path::new("/work"), None, 1)
            .unwrap();
        let mut first = artifact_row("art-1", &session.id, "/work/a.md");
        first.checksum = Some("same".into());
        first.kind = "document".into();
        let mut second = artifact_row("art-2", &session.id, "/work/b.md");
        second.checksum = Some("same".into());
        second.kind = "document".into();
        second.updated_ms = 9;

        let id = store.register_artifact(&first).unwrap();
        assert_eq!(id, "art-1");
        let id = store.register_artifact(&second).unwrap();
        assert_eq!(id, "art-1", "the existing row and id are kept");

        let rows = store.list_artifacts(Some(&session.id)).unwrap();
        assert_eq!(rows.len(), 1, "the duplicate did not add a row");
        assert_eq!(rows[0].path, PathBuf::from("/work/b.md"));
        assert_eq!(rows[0].updated_ms, 9);
    }

    #[test]
    fn read_only_store_reports_but_refuses_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let created = {
            let store = Store::open(&path).unwrap();
            store
                .create_session("reports", Path::new("/work"), None, 7)
                .unwrap()
        };

        let store = Store::open_read_only(&path).unwrap();
        assert_eq!(store.get_session(&created.id).unwrap(), Some(created));
        assert_eq!(store.list_sessions().unwrap().len(), 1);

        assert!(
            store
                .create_session("write", Path::new("/work"), None, 8)
                .is_err(),
            "a read-only store must refuse a write"
        );
        assert_eq!(
            store.list_sessions().unwrap().len(),
            1,
            "the refused write left no row behind"
        );
    }

    #[test]
    fn an_oversized_journal_payload_is_refused() {
        let store = Store::open_in_memory().unwrap();
        let session = SessionId::generate();
        let journal = store.journal();

        let big = NewRecord::new(
            session.clone(),
            RecordKind::ToolResult,
            serde_json::json!({ "text": "x".repeat(MAX_JOURNAL_PAYLOAD_BYTES) }),
        );
        let err = journal
            .append(&big)
            .expect_err("the payload exceeds the cap");
        let text = err.to_string();
        assert!(
            text.contains(session.as_str()) && text.contains("1048576"),
            "names the session and cap: {text}"
        );
        assert_eq!(
            journal.last_seq(&session).unwrap(),
            None,
            "the refused record was not inserted"
        );

        let normal = NewRecord::new(
            session.clone(),
            RecordKind::Message,
            serde_json::json!({ "text": "within the cap" }),
        );
        assert_eq!(journal.append(&normal).unwrap(), Appended::Written(1));
        assert_eq!(journal.last_seq(&session).unwrap(), Some(1));
    }

    #[test]
    fn a_recent_session_query_uses_the_updated_index() {
        let store = Store::open_in_memory().unwrap();
        let conn = store.lock();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM sessions WHERE status = 'active'
                 ORDER BY updated_ms DESC LIMIT 10",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let plan = plan.join("\n");
        assert!(
            plan.contains("USING INDEX") || plan.contains("USING COVERING INDEX"),
            "the recent-session query must not scan the table: {plan}"
        );
    }

    #[test]
    fn prune_journal_on_an_empty_store_is_a_noop() {
        let store = Store::open_in_memory().unwrap();
        let report = store.prune_journal(1_000_000, RETENTION_MS).unwrap();
        assert_eq!(report, JournalPruneReport::default());
    }

    #[test]
    fn interrupted_detection_only_flags_sessions_with_unanswered_calls() {
        let store = Store::open_in_memory().unwrap();

        // Answered through a journaled `message` block only: the tool_result record carries no
        // top-level `call`, so the candidate scan must look inside `message.blocks` too.
        let answered = store
            .create_session("Answered", Path::new("/work"), None, 1)
            .unwrap();
        let done = vikram_contracts::ToolCallId::new("call-done-1");
        store
            .journal()
            .append(&NewRecord::new(
                answered.id.clone(),
                RecordKind::ToolCall,
                serde_json::json!({"call": done.as_str(), "name": "shell.run"}),
            ))
            .unwrap();
        store
            .journal()
            .append(&NewRecord::new(
                answered.id.clone(),
                RecordKind::ToolResult,
                serde_json::json!({
                    "message": vikram_contracts::Message::tool_result(done, "finished", true),
                }),
            ))
            .unwrap();

        // Archived sessions keep their journal but are never recovery candidates.
        let archived = store
            .create_session("Archived mid-tool", Path::new("/work"), None, 2)
            .unwrap();
        store
            .journal()
            .append(&NewRecord::new(
                archived.id.clone(),
                RecordKind::ToolCall,
                serde_json::json!({"call": "call-archived", "name": "shell.run"}),
            ))
            .unwrap();
        store
            .set_session_status(&archived.id, "archived", 3)
            .unwrap();

        // Two pending calls in one session still surface as a single interrupted session.
        let crashed = store
            .create_session("Crashed", Path::new("/work"), None, 4)
            .unwrap();
        store
            .journal()
            .append(&NewRecord::new(
                crashed.id.clone(),
                RecordKind::ToolCall,
                serde_json::json!({"call": "call-a", "name": "shell.run"}),
            ))
            .unwrap();
        store
            .journal()
            .append(&NewRecord::new(
                crashed.id.clone(),
                RecordKind::ToolCall,
                serde_json::json!({"call": "call-b", "name": "fs.read"}),
            ))
            .unwrap();

        let interrupted = store.list_interrupted_sessions().unwrap();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].id, crashed.id);
        assert_eq!(interrupted[0].pending_calls.len(), 2);
        assert_eq!(interrupted[0].tool_preview.as_deref(), Some("shell.run"));
    }

    #[test]
    fn relations_upsert_case_insensitively_and_keep_state() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let profile = ProfileId::new("prof-1");

        let first = store
            .upsert_relation(&user, &profile, "Person", "Priya", 1_000)
            .unwrap();
        assert_eq!(first.kind, "person");
        store.set_relation_closeness(&first.id, 250, 1_100).unwrap();
        store
            .set_relation_fact(&first.id, "sister", "yes", 1.0, "told", 1_200)
            .unwrap();

        let again = store
            .upsert_relation(&user, &profile, "person", "  priya ", 2_000)
            .unwrap();
        assert_eq!(again.id, first.id);
        assert_eq!(again.name, "Priya");
        assert_eq!(again.closeness, 100, "closeness is clamped to 100");
        assert_eq!(again.updated_ms, 2_000);
        assert_eq!(store.relation_facts(&again.id).unwrap().len(), 1);
    }

    #[test]
    fn relations_do_not_leak_between_profiles() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let work = ProfileId::new("prof-work");
        let home = ProfileId::new("prof-home");

        store
            .upsert_relation(&user, &work, "person", "Sam", 1)
            .unwrap();
        store
            .upsert_relation(&user, &home, "person", "Sam", 2)
            .unwrap();

        let work_rows = store.list_relations(&user, &work).unwrap();
        let home_rows = store.list_relations(&user, &home).unwrap();
        assert_eq!(work_rows.len(), 1);
        assert_eq!(home_rows.len(), 1);
        assert_ne!(work_rows[0].id, home_rows[0].id);
    }

    #[test]
    fn relation_context_lists_closest_first_and_marks_inferred() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let profile = ProfileId::new("prof-1");

        store
            .upsert_relation(&user, &profile, "person", "Rao", 1_000)
            .unwrap();
        let priya = store
            .upsert_relation(&user, &profile, "person", "Priya", 1_000)
            .unwrap();
        store.set_relation_closeness(&priya.id, 90, 1_000).unwrap();
        store.touch_relation(&priya.id, 3_600_000).unwrap();
        store
            .set_relation_fact(&priya.id, "sister", "yes", 1.0, "told", 1_000)
            .unwrap();
        store
            .set_relation_fact(&priya.id, "likes", "filter coffee", 0.6, "inferred", 2_000)
            .unwrap();

        let block = store
            .relation_context(&user, &profile, 10, 7_200_000)
            .unwrap();
        assert!(block.starts_with("## People and projects the user knows"));
        assert!(
            block.find("Priya").unwrap() < block.find("Rao").unwrap(),
            "closest relation comes first"
        );
        assert!(block.contains("- Priya — person (closeness 90, last seen 1h ago)"));
        assert!(block.contains("  - likes: filter coffee (inferred)"));
        assert!(block.contains("  - sister: yes"));
        assert!(
            store
                .relation_context(&user, &profile, 0, 7_200_000)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn deleting_a_relation_removes_its_facts() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let profile = ProfileId::new("prof-1");
        let rel = store
            .upsert_relation(&user, &profile, "project", "Vikram", 1)
            .unwrap();
        store
            .set_relation_fact(&rel.id, "status", "active", 1.0, "observed", 1)
            .unwrap();

        store.delete_relation(&rel.id).unwrap();
        assert!(
            store
                .get_relation(&user, &profile, "project", "Vikram")
                .unwrap()
                .is_none()
        );
        assert!(store.relation_facts(&rel.id).unwrap().is_empty());
        assert!(matches!(
            store.delete_relation(&rel.id),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn relation_facts_reject_unknown_sources() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let profile = ProfileId::new("prof-1");
        let rel = store
            .upsert_relation(&user, &profile, "person", "Priya", 1)
            .unwrap();

        assert!(matches!(
            store.set_relation_fact(&rel.id, "mood", "tired", 0.5, "guessed", 2),
            Err(StoreError::Parse(_))
        ));
        assert!(store.relation_facts(&rel.id).unwrap().is_empty());
    }

    #[test]
    fn get_relation_resolves_aliases_case_insensitively() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let profile = ProfileId::new("prof-1");

        let sunita = store
            .upsert_relation(&user, &profile, "person", "Sunita", 1)
            .unwrap();
        store
            .set_relation_aliases(&sunita.id, &["Mom".into(), "Amma".into()], 2)
            .unwrap();

        let by_alias = store
            .get_relation(&user, &profile, "person", "mom")
            .unwrap()
            .expect("alias must resolve");
        assert_eq!(by_alias.id, sunita.id);
        assert_eq!(by_alias.name, "Sunita");

        let by_upper_alias = store
            .get_relation(&user, &profile, "PERSON", "AMMA")
            .unwrap()
            .expect("case-insensitive alias must resolve");
        assert_eq!(by_upper_alias.id, sunita.id);

        assert!(
            store
                .get_relation(&user, &profile, "person", "mo")
                .unwrap()
                .is_none(),
            "partial substring must not match alias"
        );
        assert!(
            store
                .get_relation(&user, &profile, "project", "mom")
                .unwrap()
                .is_none(),
            "wrong kind must not match alias"
        );

        // Exact canonical name match wins over alias match.
        let mom = store
            .upsert_relation(&user, &profile, "person", "Mom", 3)
            .unwrap();
        let resolved = store
            .get_relation(&user, &profile, "person", "mom")
            .unwrap()
            .unwrap();
        assert_eq!(resolved.id, mom.id);
    }

    #[test]
    fn relation_notes_and_delete_fact_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let user = UserId::new("user-1");
        let profile = ProfileId::new("prof-1");

        let rel = store
            .upsert_relation(&user, &profile, "person", "Sunita", 1)
            .unwrap();
        store
            .set_relation_notes(&rel.id, "Calls on Sunday evenings", 2)
            .unwrap();
        let loaded = store
            .get_relation(&user, &profile, "person", "Sunita")
            .unwrap()
            .unwrap();
        assert_eq!(loaded.notes, "Calls on Sunday evenings");

        store
            .set_relation_fact(&rel.id, "tea", "masala chai", 1.0, "told", 3)
            .unwrap();
        store
            .set_relation_fact(&rel.id, "city", "Pune", 1.0, "told", 4)
            .unwrap();

        assert!(store.delete_relation_fact(&rel.id, "tea").unwrap());
        assert!(!store.delete_relation_fact(&rel.id, "tea").unwrap());
        let remaining = store.relation_facts(&rel.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key, "city");
    }

    #[test]
    fn markdown_export_names_image_blocks_without_dumping_bytes() {
        let store = Store::open_in_memory().unwrap();
        let row = store
            .create_session("Session 1", Path::new("/work"), None, 10)
            .unwrap();
        let message = vikram_contracts::Message::user_with_images(
            "what is this?",
            vec![
                vikram_contracts::ImageSource::url("https://example.test/shot.png"),
                vikram_contracts::ImageSource::data("image/png", "QUJD"),
            ],
        );
        store
            .journal()
            .append(&NewRecord::new(
                row.id.clone(),
                RecordKind::Message,
                serde_json::json!({"message": message}),
            ))
            .unwrap();

        let markdown = store
            .export_session_text(&row.id, ExportFormat::Markdown, 20)
            .unwrap()
            .unwrap();
        assert!(markdown.contains("what is this?"), "{markdown}");
        assert!(
            markdown.contains("- image: https://example.test/shot.png · linked image"),
            "{markdown}"
        );
        assert!(markdown.contains("- image: image/png · 3B"), "{markdown}");
        assert!(
            !markdown.contains("QUJD"),
            "base64 payload must not be dumped into the export"
        );
    }

    #[test]
    fn json_export_round_trips_image_blocks_and_markdown_bounds_large_ones() {
        let store = Store::open_in_memory().unwrap();
        let row = store
            .create_session("Session 1", Path::new("/work"), None, 10)
            .unwrap();
        // 900 KiB of base64: under the journal payload cap, but still too large for an honest
        // markdown export to inline instead of naming the image.
        let big = "A".repeat(900 * 1024);
        let message = vikram_contracts::Message::user_with_images(
            "look",
            vec![
                vikram_contracts::ImageSource::data("image/png", big.clone()),
                vikram_contracts::ImageSource::data("image/png", "!!!not-base64!!!"),
            ],
        );
        store
            .journal()
            .append(&NewRecord::new(
                row.id.clone(),
                RecordKind::Message,
                serde_json::json!({"message": message}),
            ))
            .unwrap();

        let json = store
            .export_session_text(&row.id, ExportFormat::Json, 20)
            .unwrap()
            .unwrap();
        let export: SessionExport = serde_json::from_str(&json).unwrap();
        let record = export.journal.first().expect("one record");
        let decoded: vikram_contracts::Message =
            serde_json::from_value(record.payload["message"].clone()).unwrap();
        assert_eq!(
            decoded.images().count(),
            2,
            "image blocks survive JSON export"
        );

        let markdown = store
            .export_session_text(&row.id, ExportFormat::Markdown, 20)
            .unwrap()
            .unwrap();
        assert!(markdown.contains("image/png · 675.0KiB"), "{markdown}");
        assert!(
            markdown.contains("image/png · unreadable data"),
            "{markdown}"
        );
        assert!(
            markdown.len() < big.len() / 2,
            "markdown names the image; it does not carry the payload"
        );
    }

    #[test]
    fn base64_len_counts_decoded_bytes_or_refuses() {
        assert_eq!(base64_len("QUJD"), Some(3));
        assert_eq!(base64_len("TQ=="), Some(1));
        assert_eq!(base64_len("TWE="), Some(2));
        assert_eq!(base64_len(""), None);
        assert_eq!(base64_len("QUJ"), None);
        assert_eq!(base64_len("QU===JD"), None);
        assert_eq!(base64_len("QUJD\n"), Some(3));
        assert_eq!(base64_len("!!!!"), None);
    }

    #[test]
    fn an_artifact_round_trips_by_id_across_sessions() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("with artifact", Path::new("/work"), None, 1)
            .unwrap();
        let row = ArtifactRow {
            id: "art-1".into(),
            session: session.id.clone(),
            project_id: None,
            bot: None,
            name: "result.md".into(),
            path: PathBuf::from("/work/result.md"),
            kind: "data".into(),
            mime: Some("text/markdown".into()),
            size: 12,
            checksum: None,
            source: Some("worker".into()),
            created_ms: 1,
            updated_ms: 1,
        };
        store.register_artifact(&row).unwrap();
        let back = store.get_artifact("art-1").unwrap().expect("found by id");
        assert_eq!(back, row);
        assert_eq!(
            store.get_artifact("art-missing").unwrap(),
            None,
            "an unknown id is absent, not an error"
        );
        assert!(store.remove_artifact("art-1").unwrap());
        assert_eq!(store.get_artifact("art-1").unwrap(), None);
    }

    fn kanban_card(id: &str, title: &str, status: &str) -> KanbanCardRow {
        KanbanCardRow {
            id: KanbanCardId::new(id),
            title: title.into(),
            description: String::new(),
            status: status.into(),
            assignee: None,
            session_id: None,
            priority: 0,
            notes: String::new(),
            created_ms: 1,
            updated_ms: 1,
            attempts: 0,
            last_error: None,
            depends_on: String::new(),
        }
    }

    #[test]
    fn kanban_cards_round_trip_and_filter_by_status_and_assignee() {
        let store = Store::open_in_memory().unwrap();
        let mut high = kanban_card("kanban-a", "urgent fix", KANBAN_READY);
        high.priority = 5;
        high.assignee = Some("bot-a".into());
        let mut low = kanban_card("kanban-b", "later chore", KANBAN_TODO);
        low.priority = -1;
        store.create_kanban_card(&high).unwrap();
        store.create_kanban_card(&low).unwrap();

        let all = store.list_kanban_cards(None, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[0].id.as_str(),
            "kanban-a",
            "higher priority lists first"
        );

        let ready = store.list_kanban_cards(Some(KANBAN_READY), None).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].title, "urgent fix");

        let mine = store.list_kanban_cards(None, Some("bot-a")).unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].assignee.as_deref(), Some("bot-a"));

        let found = store
            .get_kanban_card(&KanbanCardId::new("kanban-b"))
            .unwrap()
            .expect("the card exists");
        assert_eq!(found.status, KANBAN_TODO);
        assert_eq!(
            store
                .get_kanban_card(&KanbanCardId::new("kanban-x"))
                .unwrap(),
            None
        );
    }

    #[test]
    fn kanban_claim_is_cas_so_only_one_claimant_wins() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-a", "race me", KANBAN_READY))
            .unwrap();
        let id = KanbanCardId::new("kanban-a");

        assert!(
            store
                .claim_kanban_card(&id, "worker-a", Some(&SessionId::new("ses-a")), 10)
                .unwrap(),
            "the first claimant wins"
        );
        assert!(
            !store
                .claim_kanban_card(&id, "worker-b", Some(&SessionId::new("ses-b")), 11)
                .unwrap(),
            "the second claimant loses the CAS"
        );

        let card = store.get_kanban_card(&id).unwrap().unwrap();
        assert_eq!(card.status, KANBAN_RUNNING);
        assert_eq!(card.assignee.as_deref(), Some("worker-a"));
        assert_eq!(card.session_id, Some(SessionId::new("ses-a")));
        assert_eq!(card.attempts, 1, "one claim, one attempt");
    }

    #[test]
    fn kanban_claim_refuses_a_card_assigned_to_someone_else() {
        let store = Store::open_in_memory().unwrap();
        let mut card = kanban_card("kanban-a", "theirs", KANBAN_READY);
        card.assignee = Some("bot-a".into());
        store.create_kanban_card(&card).unwrap();
        let id = KanbanCardId::new("kanban-a");

        assert!(
            !store.claim_kanban_card(&id, "bot-b", None, 10).unwrap(),
            "an assigned card is not free for the taking"
        );
        assert!(
            store.claim_kanban_card(&id, "bot-a", None, 11).unwrap(),
            "the assignee can still claim it"
        );
    }

    #[test]
    fn kanban_update_moves_status_appends_notes_and_records_errors() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-a", "work", KANBAN_READY))
            .unwrap();
        let id = KanbanCardId::new("kanban-a");
        store.claim_kanban_card(&id, "worker-a", None, 10).unwrap();

        let updated = store
            .update_kanban_card(&id, Some(KANBAN_REVIEW), Some("half done"), None, 20)
            .unwrap()
            .expect("the card exists");
        assert_eq!(updated.status, KANBAN_REVIEW);
        assert_eq!(updated.notes, "half done");

        let updated = store
            .update_kanban_card(
                &id,
                Some(KANBAN_FAILED),
                Some("tests still red"),
                Some("cargo test failed"),
                30,
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, KANBAN_FAILED);
        assert_eq!(updated.notes, "half done\ntests still red");
        assert_eq!(updated.last_error.as_deref(), Some("cargo test failed"));
        assert_eq!(updated.updated_ms, 30);

        assert!(
            store
                .update_kanban_card(
                    &KanbanCardId::new("kanban-x"),
                    Some(KANBAN_DONE),
                    None,
                    None,
                    40
                )
                .unwrap()
                .is_none(),
            "an unknown id updates nothing"
        );
        assert!(
            store
                .update_kanban_card(&id, Some("bogus"), None, None, 40)
                .is_err(),
            "a status outside the known set is refused"
        );
    }

    #[test]
    fn kanban_cards_survive_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        {
            let store = Store::open(&path).unwrap();
            store
                .create_kanban_card(&kanban_card("kanban-a", "durable", KANBAN_READY))
                .unwrap();
        }
        let reopened = Store::open(&path).unwrap();
        let rows = reopened.list_kanban_cards(None, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id.as_str(), "kanban-a");
        assert_eq!(rows[0].status, KANBAN_READY);
    }

    #[test]
    fn a_stale_running_card_is_reclaimed_to_ready_and_the_cap_fails_it() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-a", "crashed worker", KANBAN_READY))
            .unwrap();
        let id = KanbanCardId::new("kanban-a");
        store.claim_kanban_card(&id, "worker-a", None, 10).unwrap();

        // Fresh work is not stale: the sweep leaves it alone.
        assert!(
            store
                .reclaim_kanban_card(&id, 5, 3, "test", 12)
                .unwrap()
                .is_none(),
            "a card updated at ms 10 is not stale when the window ends at ms 5"
        );

        let reclaimed = store
            .reclaim_kanban_card(&id, 15, 3, "worker gone", 20)
            .unwrap()
            .expect("the stale card is reclaimed");
        assert_eq!(reclaimed.status, KANBAN_READY);
        assert!(reclaimed.notes.contains("reclaimed: worker gone"));
        assert_eq!(
            reclaimed.attempts, 1,
            "the claim already counted the attempt"
        );

        // Two more claims burn the cap; the third stale reclaim fails the card. The claim
        // adopts the first claimant as assignee, so the retries come from the same worker.
        store.claim_kanban_card(&id, "worker-a", None, 30).unwrap();
        store
            .reclaim_kanban_card(&id, 40, 3, "gone again", 50)
            .unwrap();
        store.claim_kanban_card(&id, "worker-a", None, 60).unwrap();
        let failed = store
            .reclaim_kanban_card(&id, 70, 3, "gone a third time", 80)
            .unwrap()
            .expect("attempts exhausted fails the card");
        assert_eq!(failed.status, KANBAN_FAILED);
        assert!(failed.last_error.is_some());
    }

    #[test]
    fn reclaim_is_a_cas_so_a_reporting_worker_keeps_its_card() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-a", "race the sweep", KANBAN_READY))
            .unwrap();
        let id = KanbanCardId::new("kanban-a");
        store.claim_kanban_card(&id, "worker-a", None, 10).unwrap();

        // The worker reports first; the reclaim's UPDATE then matches zero rows.
        store
            .update_kanban_card(&id, Some(KANBAN_REVIEW), None, None, 20)
            .unwrap();
        assert!(
            store
                .reclaim_kanban_card(&id, u64::MAX, 3, "sweep", 30)
                .unwrap()
                .is_none(),
            "a card that left `running` cannot be reclaimed"
        );
        let card = store.get_kanban_card(&id).unwrap().unwrap();
        assert_eq!(card.status, KANBAN_REVIEW);
    }

    #[test]
    fn the_stale_sweep_only_touches_running_cards_past_the_window() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-stale", "old", KANBAN_READY))
            .unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-fresh", "new", KANBAN_READY))
            .unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-done", "finished", KANBAN_DONE))
            .unwrap();
        let stale = KanbanCardId::new("kanban-stale");
        let fresh = KanbanCardId::new("kanban-fresh");
        store.claim_kanban_card(&stale, "w", None, 10).unwrap();
        store.claim_kanban_card(&fresh, "w", None, 50).unwrap();

        let reclaimed = store.reclaim_stale_kanban_cards(20, 3, 100).unwrap();
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].id.as_str(), "kanban-stale");
        assert_eq!(reclaimed[0].status, KANBAN_READY);
        assert_eq!(
            store.get_kanban_card(&fresh).unwrap().unwrap().status,
            KANBAN_RUNNING
        );
    }

    #[test]
    fn failed_cards_requeue_only_while_claims_remain() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-a", "retry me", KANBAN_READY))
            .unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-b", "spent", KANBAN_READY))
            .unwrap();
        let a = KanbanCardId::new("kanban-a");
        let b = KanbanCardId::new("kanban-b");
        store.claim_kanban_card(&a, "w", None, 10).unwrap();
        store.claim_kanban_card(&b, "w", None, 10).unwrap();
        store
            .update_kanban_card(&a, Some(KANBAN_FAILED), Some("boom"), Some("err"), 20)
            .unwrap();
        store
            .update_kanban_card(&b, Some(KANBAN_FAILED), None, Some("err"), 20)
            .unwrap();
        // Burn b's attempts to the cap: a claim only fires from `ready`, so each round
        // requeues the card by hand the way an operator retry would.
        for _ in 0..2 {
            store
                .update_kanban_card(&b, Some(KANBAN_READY), None, None, 30)
                .unwrap();
            store.claim_kanban_card(&b, "w", None, 31).unwrap();
            store
                .update_kanban_card(&b, Some(KANBAN_FAILED), None, None, 40)
                .unwrap();
        }

        let requeued = store.requeue_failed_kanban_cards(3, 100).unwrap();
        assert_eq!(requeued.len(), 1, "only the card under the cap requeues");
        assert_eq!(requeued[0].id.as_str(), "kanban-a");
        assert_eq!(requeued[0].status, KANBAN_READY);
        assert!(requeued[0].notes.contains("requeued"));
        assert_eq!(
            store.get_kanban_card(&b).unwrap().unwrap().status,
            KANBAN_FAILED,
            "a card at the attempt cap stays failed"
        );
    }

    #[test]
    fn the_claiming_session_is_recorded_after_the_fact() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_kanban_card(&kanban_card("kanban-a", "tracked", KANBAN_READY))
            .unwrap();
        let id = KanbanCardId::new("kanban-a");
        store.claim_kanban_card(&id, "daemon", None, 10).unwrap();
        assert_eq!(
            store.get_kanban_card(&id).unwrap().unwrap().session_id,
            None
        );

        assert!(
            store
                .set_kanban_card_session(&id, Some(&SessionId::new("ses-1")))
                .unwrap()
        );
        let card = store.get_kanban_card(&id).unwrap().unwrap();
        assert_eq!(card.session_id, Some(SessionId::new("ses-1")));
        assert_eq!(
            card.updated_ms, 10,
            "recording the session is not an update"
        );
    }

    #[test]
    fn a_todo_card_promotes_only_when_every_dependency_is_done() {
        let store = Store::open_in_memory().unwrap();
        let mut dep = kanban_card("kanban-dep", "the prerequisite", KANBAN_DONE);
        dep.depends_on = String::new();
        store.create_kanban_card(&dep).unwrap();
        let mut blocked = kanban_card("kanban-blocked", "still waiting", KANBAN_TODO);
        blocked.depends_on = "kanban-dep,kanban-missing".into();
        store.create_kanban_card(&blocked).unwrap();
        let mut free = kanban_card("kanban-free", "deps met", KANBAN_TODO);
        free.depends_on = "kanban-dep".into();
        store.create_kanban_card(&free).unwrap();

        // `kanban-missing` does not exist: that card stays blocked even though its other
        // dependency finished — a missing dep is a blocker, not a pass.
        let free = store
            .get_kanban_card(&KanbanCardId::new("kanban-free"))
            .unwrap()
            .unwrap();
        assert!(!store.kanban_card_blocked(&free).unwrap());
        let blocked = store
            .get_kanban_card(&KanbanCardId::new("kanban-blocked"))
            .unwrap()
            .unwrap();
        assert!(store.kanban_card_blocked(&blocked).unwrap());
        let promoted = store.promote_ready_kanban_cards(100).unwrap();
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id.as_str(), "kanban-free");
        assert_eq!(promoted[0].status, KANBAN_READY);
        assert_eq!(
            store
                .get_kanban_card(&KanbanCardId::new("kanban-blocked"))
                .unwrap()
                .unwrap()
                .status,
            KANBAN_TODO,
            "a missing dependency keeps the card todo"
        );
    }

    #[test]
    fn running_failed_and_review_dependencies_do_not_promote() {
        let store = Store::open_in_memory().unwrap();
        for (id, status) in [
            ("kanban-run", KANBAN_RUNNING),
            ("kanban-fail", KANBAN_FAILED),
            ("kanban-rev", KANBAN_REVIEW),
        ] {
            store
                .create_kanban_card(&kanban_card(id, status, status))
                .unwrap();
        }
        for (id, dep) in [
            ("kanban-w1", "kanban-run"),
            ("kanban-w2", "kanban-fail"),
            ("kanban-w3", "kanban-rev"),
        ] {
            let mut card = kanban_card(id, "waiting", KANBAN_TODO);
            card.depends_on = dep.into();
            store.create_kanban_card(&card).unwrap();
        }
        assert!(
            store.promote_ready_kanban_cards(100).unwrap().is_empty(),
            "only `done` unblocks — running, failed and review all block"
        );
        // When the running dep finishes, its waiter promotes on the next pass.
        store
            .update_kanban_card(
                &KanbanCardId::new("kanban-run"),
                Some(KANBAN_DONE),
                None,
                None,
                200,
            )
            .unwrap();
        let promoted = store.promote_ready_kanban_cards(300).unwrap();
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id.as_str(), "kanban-w1");
    }

    #[test]
    fn a_dependency_cycle_never_promotes_and_the_pass_returns() {
        let store = Store::open_in_memory().unwrap();
        let mut a = kanban_card("kanban-a", "cycle a", KANBAN_TODO);
        a.depends_on = "kanban-b".into();
        let mut b = kanban_card("kanban-b", "cycle b", KANBAN_TODO);
        b.depends_on = "kanban-a".into();
        store.create_kanban_card(&a).unwrap();
        store.create_kanban_card(&b).unwrap();

        for _ in 0..3 {
            assert!(store.promote_ready_kanban_cards(100).unwrap().is_empty());
        }
        assert_eq!(
            store
                .get_kanban_card(&KanbanCardId::new("kanban-a"))
                .unwrap()
                .unwrap()
                .status,
            KANBAN_TODO
        );
        assert_eq!(
            store
                .get_kanban_card(&KanbanCardId::new("kanban-b"))
                .unwrap()
                .unwrap()
                .status,
            KANBAN_TODO
        );
    }

    #[test]
    fn depends_on_is_normalized_and_self_references_are_dropped() {
        let store = Store::open_in_memory().unwrap();
        let mut card = kanban_card("kanban-a", "deps", KANBAN_TODO);
        card.depends_on = " kanban-b, ,kanban-b,kanban-a ".into();
        store.create_kanban_card(&card).unwrap();
        let stored = store
            .get_kanban_card(&KanbanCardId::new("kanban-a"))
            .unwrap()
            .unwrap();
        assert_eq!(stored.depends_on, "kanban-b");
        assert_eq!(stored.dependency_ids(), vec!["kanban-b".to_string()]);

        let updated = store
            .set_kanban_card_dependencies(&KanbanCardId::new("kanban-a"), "kanban-c,kanban-c", 50)
            .unwrap()
            .unwrap();
        assert_eq!(updated.depends_on, "kanban-c");
        assert_eq!(updated.updated_ms, 50);
        assert!(
            store
                .set_kanban_card_dependencies(&KanbanCardId::new("kanban-ghost"), "x", 50)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn depends_on_survives_reopening_a_pre_migration_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        {
            // Simulate a database from before the column existed: create the table by hand
            // with the old shape, then let Store::open run its migrations on top.
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE kanban_cards (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'ready', assignee TEXT, session_id TEXT,
                    priority INTEGER NOT NULL DEFAULT 0, notes TEXT NOT NULL DEFAULT '',
                    created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO kanban_cards (id, title, status, created_ms, updated_ms)
                 VALUES ('kanban-old', 'pre-migration card', 'ready', 1, 1)",
                [],
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let old = store
            .get_kanban_card(&KanbanCardId::new("kanban-old"))
            .unwrap()
            .unwrap();
        assert_eq!(
            old.depends_on, "",
            "the migration defaults old rows to no deps"
        );
        assert_eq!(old.status, KANBAN_READY);
        let mut card = kanban_card("kanban-new", "with deps", KANBAN_TODO);
        card.depends_on = "kanban-old".into();
        store.create_kanban_card(&card).unwrap();
        store
            .update_kanban_card(
                &KanbanCardId::new("kanban-old"),
                Some(KANBAN_DONE),
                None,
                None,
                10,
            )
            .unwrap();
        let promoted = store.promote_ready_kanban_cards(20).unwrap();
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id.as_str(), "kanban-new");
    }

    // ---- presence session -------------------------------------------------

    fn presence_identity(user: &str, profile: &str) -> ActiveIdentity {
        ActiveIdentity {
            user: Some(UserId::new(user)),
            profile: Some(ProfileId::new(profile)),
            main_agent: None,
        }
    }

    #[test]
    fn the_presence_session_is_created_once_and_resolves_to_the_same_id() {
        let store = Store::open_in_memory().unwrap();
        let identity = presence_identity("user-a", "prof-1");
        let cwd = Path::new("/work");

        // Lookup alone never creates: the binding is lazy.
        assert_eq!(store.presence_session_id(&identity).unwrap(), None);

        let first = store.presence_session(&identity, cwd, None, 1_000).unwrap();
        assert_eq!(first.title, PRESENCE_SESSION_TITLE);
        assert_eq!(first.title_source, TITLE_MANUAL);
        assert_eq!(first.title_status, TITLE_READY);
        assert_eq!(first.cwd, cwd);

        let second = store
            .presence_session(&identity, cwd, Some("model-x"), 2_000)
            .unwrap();
        assert_eq!(
            second.id, first.id,
            "resolution returns the recorded session"
        );
        assert_eq!(
            store.presence_session_id(&identity).unwrap(),
            Some(first.id.clone())
        );
        assert!(store.is_presence_session(&first.id).unwrap());
        assert!(!store.is_presence_session(&SessionId::generate()).unwrap());
    }

    #[test]
    fn the_presence_session_is_stamped_with_its_identity_scope() {
        let store = Store::open_in_memory().unwrap();
        let identity = presence_identity("user-a", "prof-1");
        let row = store
            .presence_session(&identity, Path::new("/work"), None, 1_000)
            .unwrap();
        let (user, profile) = store.session_ownership(&row.id).unwrap();
        assert_eq!(user, Some(UserId::new("user-a")));
        assert_eq!(profile, Some(ProfileId::new("prof-1")));

        let bindings = store.presence_bindings().unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].session, row.id);
        assert_eq!(bindings[0].user, Some(UserId::new("user-a")));
        assert_eq!(bindings[0].profile, Some(ProfileId::new("prof-1")));
    }

    #[test]
    fn each_identity_scope_gets_its_own_presence_session() {
        let store = Store::open_in_memory().unwrap();
        let cwd = Path::new("/work");
        let a = store
            .presence_session(&presence_identity("user-a", "prof-1"), cwd, None, 1_000)
            .unwrap();
        let b = store
            .presence_session(&presence_identity("user-a", "prof-2"), cwd, None, 1_000)
            .unwrap();
        let c = store
            .presence_session(&presence_identity("user-b", "prof-1"), cwd, None, 1_000)
            .unwrap();
        let unscoped = store
            .presence_session(&ActiveIdentity::default(), cwd, None, 1_000)
            .unwrap();
        let ids = [a.id, b.id, c.id, unscoped.id];
        for (i, id) in ids.iter().enumerate() {
            assert!(!ids[..i].contains(id), "scope {i} must not share a session");
        }
        assert_eq!(store.presence_bindings().unwrap().len(), 4);
        // A profile-only scope is distinct from the same profile under another user.
        let profile_only = store
            .presence_session(
                &ActiveIdentity {
                    user: None,
                    profile: Some(ProfileId::new("prof-1")),
                    main_agent: None,
                },
                cwd,
                None,
                1_000,
            )
            .unwrap();
        assert!(!ids.contains(&profile_only.id));
    }

    #[test]
    fn the_presence_session_survives_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let identity = presence_identity("user-a", "prof-1");
        let id = {
            let store = Store::open(&path).unwrap();
            store
                .presence_session(&identity, Path::new("/work"), None, 1_000)
                .unwrap()
                .id
        };
        // A fresh Store on the same file — the restart path — resolves the same session.
        let store = Store::open(&path).unwrap();
        let again = store
            .presence_session(&identity, Path::new("/elsewhere"), None, 9_999)
            .unwrap();
        assert_eq!(again.id, id);
        assert_eq!(
            again.cwd,
            Path::new("/work"),
            "the recorded row is returned as-is"
        );
        assert_eq!(store.presence_bindings().unwrap().len(), 1);
    }

    #[test]
    fn a_deleted_presence_session_is_rebound_on_the_next_resolution() {
        let store = Store::open_in_memory().unwrap();
        let identity = presence_identity("user-a", "prof-1");
        let first = store
            .presence_session(&identity, Path::new("/work"), None, 1_000)
            .unwrap();
        store.delete_session(&first.id).unwrap();
        assert_eq!(store.presence_session_id(&identity).unwrap(), None);
        let second = store
            .presence_session(&identity, Path::new("/work"), None, 2_000)
            .unwrap();
        assert_ne!(second.id, first.id);
        assert_eq!(
            store.presence_session_id(&identity).unwrap(),
            Some(second.id)
        );
        assert_eq!(store.presence_bindings().unwrap().len(), 1);
    }

    #[test]
    fn sessions_with_lineage_lists_delegated_sessions_with_depth() {
        let store = Store::open_in_memory().unwrap();
        let parent = store
            .create_session("parent", Path::new("/w"), None, 1)
            .unwrap();
        let child = store
            .create_session("child", Path::new("/w"), None, 2)
            .unwrap();
        let grandchild = store
            .create_session("grandchild", Path::new("/w"), None, 3)
            .unwrap();
        store
            .create_session("plain", Path::new("/w"), None, 4)
            .unwrap();
        store
            .set_session_lineage(&child.id, Some(&parent.id), 1)
            .unwrap();
        store
            .set_session_lineage(&grandchild.id, Some(&child.id), 2)
            .unwrap();
        // A fork shares parent_session but carries no delegation depth.
        store.fork_session(&parent.id, 5).unwrap();

        let rows = store.sessions_with_lineage().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0.id, child.id);
        assert_eq!(rows[0].1, 1);
        assert_eq!(rows[0].0.parent_session, Some(parent.id.clone()));
        assert_eq!(rows[1].0.id, grandchild.id);
        assert_eq!(rows[1].1, 2);
    }

    #[test]
    fn list_all_assignments_spans_tickets_oldest_first() {
        let store = Store::open_in_memory().unwrap();
        let ticket_a = TicketId::generate();
        let ticket_b = TicketId::generate();
        let assignment = |ticket: &TicketId, title: &str, created_ms: u64| AssignmentRow {
            id: AssignmentId::generate(),
            ticket: ticket.clone(),
            parent_assignment: None,
            assignee_key: "agent".into(),
            assignee_kind: "agent".into(),
            entity_id: None,
            title: title.into(),
            description: String::new(),
            status: "assigned".into(),
            strategy: None,
            result: None,
            error: None,
            created_ms,
            updated_ms: created_ms,
            completed_ms: None,
        };
        store
            .create_assignment(&assignment(&ticket_b, "b", 30))
            .unwrap();
        store
            .create_assignment(&assignment(&ticket_a, "a1", 10))
            .unwrap();
        store
            .create_assignment(&assignment(&ticket_a, "a2", 20))
            .unwrap();

        let rows = store.list_all_assignments().unwrap();
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["a1", "a2", "b"]);
        assert_eq!(rows[0].ticket, ticket_a);
        assert_eq!(rows[2].ticket, ticket_b);
    }

    #[test]
    fn list_all_hive_participants_spans_hives() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("U", 1).unwrap();
        let hive = |name: &str| HiveRow {
            id: HiveId::generate(),
            owner_user: user.id.clone(),
            profile_id: None,
            name: name.into(),
            objective: String::new(),
            session_id: None,
            state: "active".into(),
            policy: "cooperative".into(),
            created_ms: 1,
            updated_ms: 1,
        };
        let hive_a = store.create_hive(&hive("a")).unwrap();
        let hive_b = store.create_hive(&hive("b")).unwrap();
        let entity = |slug: &str| EntityRow {
            id: EntityId::generate(),
            owner_user: None,
            kind: EntityKind::Agent,
            name: slug.into(),
            slug: slug.into(),
            title: String::new(),
            role: "agent".into(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".into(),
            created_ms: 1,
            updated_ms: 1,
        };
        let ent_a = entity("alpha");
        let ent_b = entity("beta");
        store.save_entity(&ent_a).unwrap();
        store.save_entity(&ent_b).unwrap();
        store
            .add_hive_participant(&HiveParticipantRow {
                hive: hive_a.id.clone(),
                entity: ent_a.id.clone(),
                kind: EntityKind::Agent,
                role: "member".into(),
                joined_ms: 10,
            })
            .unwrap();
        store
            .add_hive_participant(&HiveParticipantRow {
                hive: hive_b.id.clone(),
                entity: ent_b.id.clone(),
                kind: EntityKind::Agent,
                role: "member".into(),
                joined_ms: 20,
            })
            .unwrap();

        let rows = store.list_all_hive_participants().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].hive, hive_a.id);
        assert_eq!(rows[0].entity, ent_a.id);
        assert_eq!(rows[1].hive, hive_b.id);
        assert_eq!(store.list_hive_participants(&hive_a.id).unwrap().len(), 1);
    }

    #[test]
    fn session_tags_round_trip_normalized_and_deduplicated() {
        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("tagged", Path::new("/work"), None, 1)
            .unwrap();

        store
            .set_session_tags(
                &session.id,
                &[
                    "  Rust ".into(),
                    "rust".into(),
                    "".into(),
                    "   ".into(),
                    "Work, rust".into(),
                    "WORK".into(),
                ],
                2,
            )
            .unwrap();

        assert_eq!(
            store.session_tags(&session.id).unwrap(),
            vec!["rust".to_owned(), "work".to_owned()],
            "trimmed, lowercased, comma-split, empties and duplicates dropped"
        );

        // Replacing with an empty list clears the tags rather than keeping stale ones.
        store.set_session_tags(&session.id, &[], 3).unwrap();
        assert!(store.session_tags(&session.id).unwrap().is_empty());
    }

    #[test]
    fn session_tags_report_not_found_for_missing_sessions() {
        let store = Store::open_in_memory().unwrap();
        let missing = SessionId::generate();

        assert!(matches!(
            store.session_tags(&missing),
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            store.set_session_tags(&missing, &["rust".into()], 1),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn list_sessions_with_tag_matches_only_the_exact_tag() {
        let store = Store::open_in_memory().unwrap();
        let rust = store
            .create_session("rust", Path::new("/work"), None, 10)
            .unwrap();
        let trust = store
            .create_session("trust", Path::new("/work"), None, 20)
            .unwrap();
        let both = store
            .create_session("both", Path::new("/work"), None, 30)
            .unwrap();
        store
            .set_session_tags(&rust.id, &["rust".into()], 10)
            .unwrap();
        store
            .set_session_tags(&trust.id, &["trust".into()], 20)
            .unwrap();
        store
            .set_session_tags(&both.id, &["rust".into(), "ops".into()], 30)
            .unwrap();

        let hits = store.list_sessions_with_tag("RUST").unwrap();
        assert_eq!(
            hits.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
            vec![both.id.clone(), rust.id.clone()],
            "case-insensitive exact match, newest activity first"
        );
        assert!(
            hits.iter().all(|s| s.id != trust.id),
            "`rust` must not match `trust`"
        );

        assert!(store.list_sessions_with_tag("rus").unwrap().is_empty());
        assert!(store.list_sessions_with_tag("").unwrap().is_empty());
        assert_eq!(store.list_sessions_with_tag("ops").unwrap()[0].id, both.id);
    }

    #[test]
    fn a_database_from_before_the_tags_column_reads_tags_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let legacy_id = SessionId::new("legacy-session");
        {
            // The sessions schema as it stood before `tags`: `migrate`'s ensure_column calls
            // add every later column, including the tag list.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id           TEXT PRIMARY KEY,
                    title        TEXT NOT NULL,
                    cwd          TEXT NOT NULL,
                    model        TEXT,
                    bot_id       TEXT,
                    created_ms   INTEGER NOT NULL,
                    updated_ms   INTEGER NOT NULL,
                    title_source TEXT NOT NULL DEFAULT 'manual',
                    title_status TEXT NOT NULL DEFAULT 'ready'
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions (id, title, cwd, model, bot_id, created_ms, updated_ms, title_source, title_status)
                 VALUES (?1, 'old session', '/work', NULL, NULL, 1, 1, 'manual', 'ready')",
                params![legacy_id.as_str()],
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.session_tags(&legacy_id).unwrap(),
            Vec::<String>::new(),
            "a pre-tag row migrates to the empty list"
        );

        // The migrated row is writable like any other.
        store
            .set_session_tags(&legacy_id, &["migrated".into()], 2)
            .unwrap();
        assert_eq!(
            store.session_tags(&legacy_id).unwrap(),
            vec!["migrated".to_owned()]
        );
    }

    #[test]
    fn a_database_from_before_the_cache_columns_keeps_its_usage_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let legacy = SessionId::new("legacy-session");
        // Recent, so the retention prune `Store::open` runs cannot sweep the old row.
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        {
            // The usage schema as it stood before the cache columns: `migrate`'s
            // ensure_column calls add them without touching existing rows.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE usage (
                    id                INTEGER PRIMARY KEY AUTOINCREMENT,
                    session           TEXT NOT NULL,
                    ts_ms             INTEGER NOT NULL,
                    model             TEXT NOT NULL,
                    prompt_tokens     INTEGER NOT NULL,
                    completion_tokens INTEGER NOT NULL,
                    total_tokens      INTEGER NOT NULL,
                    measured          INTEGER NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO usage (session, ts_ms, model, prompt_tokens, completion_tokens, total_tokens, measured)
                 VALUES (?1, ?2, 'm', 100, 40, 140, 1)",
                params![legacy.as_str(), now_ms as i64],
            )
            .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let rows = store.list_usage(&legacy).unwrap();
        assert_eq!(rows.len(), 1, "the pre-cache row survives the migration");
        assert_eq!(rows[0].prompt_tokens, 100);
        assert_eq!(rows[0].cache_read_tokens, 0);
        assert_eq!(rows[0].cache_write_tokens, 0);

        store
            .record_usage(&UsageRow {
                id: 0,
                session: legacy.clone(),
                ts_ms: now_ms + 1,
                model: "m".into(),
                prompt_tokens: 50,
                completion_tokens: 10,
                total_tokens: 60,
                measured: true,
                cache_read_tokens: 30,
                cache_write_tokens: 5,
            })
            .unwrap();

        let rows = store.list_usage(&legacy).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].cache_read_tokens, 30);
        assert_eq!(rows[1].cache_write_tokens, 5);

        let totals = store.usage_totals(&legacy).unwrap();
        assert_eq!(totals.cache_read_tokens, 30);
        assert_eq!(totals.cache_write_tokens, 5);
        assert_eq!(store.usage_grand_totals().unwrap().cache_read_tokens, 30);
        assert_eq!(store.usage_grand_totals().unwrap().cache_write_tokens, 5);
    }
}
