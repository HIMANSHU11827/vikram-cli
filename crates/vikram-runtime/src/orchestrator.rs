//! The orchestrator's workers.
//!
//! A worker is a session with a typed brief and a capability envelope the policy machine
//! enforces. Three invariants hold by construction:
//! 1. A worker's scope is the intersection of its parent's envelope and its brief, so child
//!    trust is monotonically narrower — no descendant and no sibling can re-obtain what any
//!    ancestor was denied.
//! 2. Results cross the boundary as artifacts in the store, never as transcripts: the
//!    orchestrator receives a reference and reads it back on demand.
//! 3. A worker that runs out of turns or fails never ends the team: it is marked partial and
//!    resumable, or retried once and reassigned, and the rest keep running.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vikram_contracts::{
    ActionKind, Message, PermissionRequest, RecordKind, Role, SessionId, SideEffect, Trust,
    VikramError,
};
use vikram_policy::CapabilityScope;

use crate::error::{Result, RuntimeError};
use crate::runtime::{RuntimeHandle, RuntimeInner};
use crate::tools::*;
use crate::types::{NoticeLevel, RuntimeEvent, TurnOutcome, now_ms};

/// Unique identity of one spawned worker, stable for the life of the record.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkerId(String);

impl WorkerId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn generate() -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let next = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self(format!("wrk-{}-{next}", crate::types::now_ms()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for WorkerId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What an orchestrator hands a worker. Typed, not prose: the runtime routes on it, the policy
/// narrows it, and the worker is told it verbatim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerBrief {
    pub objective: String,
    pub output_format: String,
    /// Tool names the worker may call. Empty means the worker may call nothing.
    pub tool_allowlist: Vec<String>,
    /// Absolute subtrees the worker may touch. Empty means no file access.
    pub file_scope: Vec<String>,
    /// What the worker must never do, whatever else it decides.
    pub boundary: String,
    /// Model the worker runs on; `None` inherits the orchestrator's.
    pub model: Option<String>,
    /// Reasoning effort the worker runs at; `None` inherits the orchestrator's.
    pub effort: Option<String>,
    /// What "done" means beyond the objective — the checklist the worker's final report is
    /// judged against. Rendered into the brief verbatim; nothing enforces it mechanically.
    #[serde(default)]
    pub acceptance_criteria: Option<String>,
    /// A shell command the runtime itself runs — workspace-rooted and sandbox-wrapped like
    /// `shell.run` — after the worker reports done. Exit 0 lets the result settle; anything
    /// else resumes the worker once with the check output, then degrades it. `None` means the
    /// worker's word is the result, exactly as before.
    #[serde(default)]
    pub verify_command: Option<String>,
    /// Wall-clock budget in seconds. `0` (or absent in an old record) means no deadline: the
    /// worker is bounded only by its turn/token budgets and an explicit stop. When set, the
    /// runtime stops the worker at the deadline even if no turn/token budget ever fires.
    #[serde(default)]
    pub deadline_secs: u64,
    /// Optional role preset: `explore`, `plan` or `verify` (see [`PRESET_NAMES`]).
    ///
    /// A preset is data, filled in at spawn time by [`WorkerBrief::apply_preset`]: it only
    /// supplies values for fields the brief left absent — an empty `tool_allowlist`, `boundary`
    /// or `output_format`, or a missing `acceptance_criteria`. Explicit (non-empty) brief fields
    /// always win over the preset, and the filled tools are still intersected with the parent's
    /// envelope at spawn, so a preset can never widen what the parent holds. `model`/`effort`
    /// are not preset-filled: `None` keeps inheriting the orchestrator's live choice at spawn,
    /// for every preset. `None` (the spelling in records written before presets existed) keeps
    /// the fully hand-written brief exactly as before.
    #[serde(default)]
    pub preset: Option<String>,
}

/// The preset names `spawn_worker` accepts. Exported in words wherever a refusal or a schema
/// lists them, so the error text and the parser cannot drift apart.
pub const PRESET_NAMES: &[&str] = &["explore", "plan", "verify"];

/// The check-running tools the `verify` preset adds to its read-only base, when this build's
/// registry actually carries them (`shell.rs` `shell.run`, `verify.rs` `verify` and the legacy
/// `test_run`/`build_check`, `shell.rs` `build.run`/`test.run`). Presence is checked against
/// the live registry at spawn, so a tool a future build drops is not granted by name alone.
const PRESET_VERIFY_TOOLS: &[&str] = &[
    "shell.run",
    "verify",
    "build.run",
    "test.run",
    "test_run",
    "build_check",
];

fn unknown_preset_message(name: &str) -> String {
    format!(
        "unknown preset `{name}`; valid presets are: {}",
        PRESET_NAMES.join(", ")
    )
}

/// Refuse a preset name outside [`PRESET_NAMES`], naming the valid list: an unknown preset is a
/// refused call, never a silently unpreset brief.
fn validate_preset_name(name: &str) -> std::result::Result<(), VikramError> {
    if PRESET_NAMES.contains(&name) {
        Ok(())
    } else {
        Err(VikramError::ToolInput(unknown_preset_message(name)))
    }
}

/// The one-line contract a preset states in the brief it renders. The structural half (the
/// derived tool allowlist) is enforced by the scope intersection at spawn; this line is what
/// the worker is told, in the same words the preset definition uses.
fn preset_contract(preset: &str) -> String {
    match preset {
        "explore" => "Preset `explore`: read-only exploration. Do not edit, write, delete, \
                      move, or run anything that changes files or external state; answer \
                      with evidence you actually observed (file:line or tool output) and \
                      name what you did not check.\n"
            .to_owned(),
        "plan" => "Preset `plan`: read-only planning on the model this brief names, or the \
                   orchestrator's model when it names none. Do not edit anything; return \
                   plan steps naming concrete files or symbols, with risks and open \
                   questions.\n"
            .to_owned(),
        "verify" => "Preset `verify`: verification only — do not edit files. Run the checks \
                     (`shell.run`, `verify`, `build.run`, `test.run` are allowed), then end \
                     with a structured verdict: PASS or FAIL first, then the exact commands \
                     you ran and the outputs you observed as evidence.\n"
            .to_owned(),
        other => format!("Preset: {other}\n"),
    }
}

/// The read-only tools a preset may grant, derived from the live registry at spawn time —
/// never a hand-kept name list. A tool qualifies only when the catalogue's gate classifies it
/// `Read` (neither destructive nor interactive: `families::CATALOGUE` via `gate_for`, the same
/// classification plan mode admits) *and* its own `permission` declaration, probed with
/// innocuous read-shaped arguments, does not report a side effect other than
/// `SideEffect::None`. The probe is a cross-check, not the classifier: tools whose permission
/// needs real arguments (an `fs.read` path) refuse the probe and are judged by the gate row,
/// which follows each tool's strongest permission by construction. Names the catalogue does
/// not know (`gate_for` → `None`: plugin callables, MCP names) are excluded — a preset fails
/// closed on anything it cannot classify. Disabled tools are excluded too.
fn read_only_preset_tools(registry: &ToolRegistry) -> Vec<String> {
    // Read-shaped values for the argument names `permission` implementations read: a path, a
    // query, a subcommand that only reads. A tool that still declares a side effect under
    // these is telling the truth about a default branch, and is left out.
    let probe = json!({
        "path": ".",
        "name": "probe",
        "id": "probe",
        "query": "probe",
        "verb": "probe",
        "resource": ".",
        "command": "true",
        "subcommand": "status",
    });
    registry
        .all()
        .into_iter()
        .filter_map(|tool| {
            let name = tool.spec().name;
            if !registry.is_enabled(&name) {
                return None;
            }
            let gate = crate::tools::gate_for(&name)?;
            if gate.action != ActionKind::Read || gate.destructive || gate.interactive {
                return None;
            }
            if let Ok(request) = tool.permission(&probe)
                && request.side_effect != SideEffect::None
            {
                return None;
            }
            Some(name)
        })
        .collect()
}

impl WorkerBrief {
    /// Parse the typed brief from `spawn_worker` arguments. Strict: a field with the wrong shape
    /// is a refused call, not a silently defaulted one.
    fn from_args(args: &Value) -> std::result::Result<Self, VikramError> {
        let preset = opt_str(args, "preset")?;
        if let Some(name) = preset.as_deref() {
            validate_preset_name(name)?;
        }
        // With a preset, the fields it fills may be absent (or null): they parse to the empty
        // sentinel `apply_preset` recognises as "absent" at spawn. Without one they stay
        // required, exactly as a hand-written brief has always been. `objective` and
        // `file_scope` stay required either way: no preset can invent the job, or a subtree
        // it is safe to touch. A present field of the wrong shape is still refused.
        let preset_fills = |key: &str| -> std::result::Result<String, VikramError> {
            match args.get(key) {
                None | Some(Value::Null) if preset.is_some() => Ok(String::new()),
                _ => arg_str(args, key),
            }
        };
        Ok(Self {
            objective: arg_str(args, "objective")?,
            output_format: preset_fills("output_format")?,
            tool_allowlist: match args.get("tool_allowlist") {
                None if preset.is_some() => Vec::new(),
                _ => str_list(args, "tool_allowlist")?,
            },
            file_scope: str_list(args, "file_scope")?,
            boundary: preset_fills("boundary")?,
            model: opt_str(args, "model")?,
            effort: opt_str(args, "effort")?,
            acceptance_criteria: opt_str(args, "acceptance_criteria")?,
            verify_command: opt_str(args, "verify_command")?,
            // Absent, null and 0 all mean "no wall-clock deadline"; anything else must be a
            // non-negative integer — a fractional or textual budget is a refused call, not a
            // silently unbounded worker (the same rule `max_turns` follows).
            deadline_secs: match args.get("deadline_secs") {
                None | Some(Value::Null) => 0,
                Some(value) => value.as_u64().ok_or_else(|| {
                    VikramError::ToolInput(
                        "argument `deadline_secs` must be a non-negative integer".into(),
                    )
                })?,
            },
            preset,
        })
    }

    /// Fill this brief's absent fields from its preset, deriving the tool allowlist from
    /// `registry` as it stands at spawn. Precedence, in order: an explicit non-empty
    /// `tool_allowlist`, `boundary` or `output_format`, and any `acceptance_criteria` the
    /// brief carried, always win; empty/`None` fields take the preset's value. `model` and
    /// `effort` are never preset-filled — `None` keeps inheriting the orchestrator's live
    /// choice in `spawn_worker`, for `explore` exactly as for `plan` and `verify`: there is
    /// no cheaper/faster worker-routing concept to inherit instead (the configured
    /// `title_model` names sessions only, and the learned model routing in the turn loop is
    /// a per-category performance pick, not a worker cost tier). An unknown preset name —
    /// reachable only by constructing a brief directly, since `from_args` refuses it — is
    /// refused here too, with the valid list. Idempotent: a resolved brief (a reassignment
    /// re-spawns the stored one) has no empty field left to fill.
    fn apply_preset(&mut self, registry: &ToolRegistry) -> std::result::Result<(), RuntimeError> {
        let Some(preset) = self.preset.as_deref() else {
            return Ok(());
        };
        let (boundary, output_format, criteria) = match preset {
            "explore" => (
                "Read-only exploration: never edit, write, delete, move, or run anything \
                 that changes files or external state."
                    .to_owned(),
                "evidence-backed findings: every claim with the file:line or tool output it \
                 was observed in, then explicitly what you did not check"
                    .to_owned(),
                "Every finding cites evidence actually observed (a path and line, or tool \
                 output); no files were changed; the areas not checked are named explicitly."
                    .to_owned(),
            ),
            "plan" => (
                "Read-only planning: never edit files or run mutating commands; the deliverable \
                 is a plan, not changes."
                    .to_owned(),
                "a step-by-step plan (each step naming the files or symbols it touches and \
                 how its completion is checked), followed by risks, alternatives considered, \
                 and open questions"
                    .to_owned(),
                "Every step names concrete files or symbols and an observable check; risks \
                 and unknowns are listed; nothing was edited."
                    .to_owned(),
            ),
            "verify" => (
                "Verification only: never edit, write, or delete files. Running checks \
                 (`shell.run`, `verify`, `build.run`, `test.run`) is allowed; changing the \
                 tree is not — a failing check is reported, not fixed."
                    .to_owned(),
                "a structured verdict: PASS or FAIL as the first line, then the exact \
                 commands you ran with their observed outputs (exit status and the relevant \
                 output), then what you did not verify"
                    .to_owned(),
                "The verdict is exactly PASS or FAIL on its own first line; every claim \
                 cites a command actually ran and output actually observed (command text, \
                 exit status, relevant output); checks that could not run are named as \
                 unverified, never implied passed; no files were edited."
                    .to_owned(),
            ),
            other => {
                return Err(RuntimeError::InvalidState(unknown_preset_message(other)));
            }
        };
        if self.tool_allowlist.is_empty() {
            let mut tools = read_only_preset_tools(registry);
            if preset == "verify" {
                let registered = registry.names();
                for tool in PRESET_VERIFY_TOOLS {
                    if registered.iter().any(|name| name == tool)
                        && !tools.iter().any(|known| known == tool)
                    {
                        tools.push((*tool).to_owned());
                    }
                }
            }
            self.tool_allowlist = tools;
        }
        if self.boundary.trim().is_empty() {
            self.boundary = boundary;
        }
        if self.output_format.trim().is_empty() {
            self.output_format = output_format;
        }
        if self
            .acceptance_criteria
            .as_deref()
            .is_none_or(|criteria| criteria.trim().is_empty())
        {
            self.acceptance_criteria = Some(criteria);
        }
        Ok(())
    }

    /// The brief as the worker is told it, in its own system message.
    fn render(&self) -> String {
        let tools = if self.tool_allowlist.is_empty() {
            "(none)".to_owned()
        } else {
            self.tool_allowlist.join(", ")
        };
        let files = if self.file_scope.is_empty() {
            "(none)".to_owned()
        } else {
            self.file_scope.join(", ")
        };
        let mut brief = format!(
            "You are a worker spawned by an orchestrator. Complete exactly this brief.\n\
             Objective: {}\n\
             Output format: {}\n\
             Tools you may call: {tools}\n\
             Files you may touch: {files}\n\
             Boundary: {}\n",
            self.objective, self.output_format, self.boundary
        );
        if let Some(preset) = self
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|preset| !preset.is_empty())
        {
            brief.push_str(&preset_contract(preset));
        }
        if let Some(criteria) = self
            .acceptance_criteria
            .as_deref()
            .map(str::trim)
            .filter(|criteria| !criteria.is_empty())
        {
            brief.push_str(&format!(
                "Acceptance criteria — the brief is done only when every one of these holds:\n\
                 {criteria}\n"
            ));
        }
        if let Some(command) = self
            .verify_command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            brief.push_str(&format!(
                "When you finish, the runtime runs this check itself and it must exit 0:\n\
                 {command}\n"
            ));
        }
        if self.deadline_secs > 0 {
            brief.push_str(&format!(
                "Wall-clock deadline: this brief must finish within {} seconds; the runtime \
                 stops this worker at its deadline and no result is collected after it.\n",
                self.deadline_secs
            ));
        }
        // The closing instruction is the honesty contract: a worker that cannot say what it
        // left undone leaves the orchestrator guessing, and a guess reads as done.
        brief.push_str(
            "End your turn with one final message that reports: DONE or PARTIAL; the \
             artifacts you produced, as paths; the commands you ran as evidence; and \
             explicitly what you did NOT complete. A report that hides its gaps is read as \
             incomplete work.",
        );
        brief
    }
}

/// How long a brief's `verify_command` may run before it counts as failed: long enough for a
/// real build or test, short enough that a wedged check cannot hold a worker open forever.
pub(crate) const VERIFY_TIMEOUT_MS: u64 = 300_000;
/// How much of a failed check's output is quoted back to the worker as resume feedback.
const VERIFY_FEEDBACK_CHARS: usize = 4_000;
/// How much of it the parent's transcript is told about when the worker degrades.
const CHECK_OUTPUT_CHARS: usize = 1_500;

/// The end of a command's output — where a failure usually says why — bounded to `max` chars.
fn output_tail(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max {
        return trimmed.to_owned();
    }
    format!("…{}", chars[chars.len() - max..].iter().collect::<String>())
}

/// The tail of the last thing the worker actually said — the cheapest honest answer to "where
/// did it get to" for a partial result the parent is being handed.
fn last_assistant_tail(session: &Arc<crate::session::SessionRuntime>) -> Option<String> {
    session
        .messages()
        .iter()
        .rev()
        .filter(|message| matches!(message.role, Role::Assistant))
        .find_map(|message| {
            let body = message.text_body();
            let trimmed = body.trim();
            (!trimmed.is_empty()).then(|| output_tail(trimmed, 400))
        })
}

fn str_list(args: &Value, key: &str) -> std::result::Result<Vec<String>, VikramError> {
    let missing = || VikramError::ProviderRejected(format!("missing array argument `{key}`"));
    let wrong =
        || VikramError::ProviderRejected(format!("argument `{key}` must be an array of strings"));
    let list = args
        .get(key)
        .ok_or_else(missing)?
        .as_array()
        .ok_or_else(wrong)?;
    list.iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or_else(wrong))
        .collect()
}

fn opt_str(args: &Value, key: &str) -> std::result::Result<Option<String>, VikramError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(VikramError::ProviderRejected(format!(
            "argument `{key}` must be a string"
        ))),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Running,
    /// Hit its turn budget with work left; the session is kept so a resume continues it.
    Partial,
    /// Finished; `artifact` names the result in the store.
    Done,
    /// Failed twice; its brief was reassigned to a replacement or forgone.
    Degraded,
    /// Stopped before it finished: `worker.cancel`, or the operator cancelling its session.
    Cancelled,
}

impl WorkerStatus {
    /// The durable spelling, used as the queryable `workers.status` column.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Partial => "partial",
            Self::Done => "done",
            Self::Degraded => "degraded",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether the run is over, whatever it ended as.
    pub(crate) fn settled(&self) -> bool {
        !matches!(self, Self::Running | Self::Partial)
    }
}

/// One note a worker left for a sibling. Notes live on the recipient's durable row, so a restart
/// hands them back, and reading drains them: a worker reads each note once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerNote {
    pub from_worker: WorkerId,
    pub to_worker: WorkerId,
    pub text: String,
    pub at_ms: u64,
}

/// Longest note a worker may leave. A note is a pointer to work, not a report.
pub const WORKER_NOTE_MAX_CHARS: usize = 2_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerRecord {
    pub id: WorkerId,
    pub brief: WorkerBrief,
    #[serde(with = "crate::worker_store::scope_serde")]
    pub scope: CapabilityScope,
    pub session: SessionId,
    pub parent: SessionId,
    pub depth: u32,
    pub status: WorkerStatus,
    /// 1 is the first run, 2 the single retry. A third attempt never happens.
    pub attempts: u32,
    pub max_turns: Option<u64>,
    pub artifact: Option<String>,
    /// Notes addressed to this worker, oldest first. Present only while unread; `take_notes`
    /// drains them and the row is rewritten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<WorkerNote>,
    /// When this worker last did anything observable — spawned, tool started, tool finished.
    /// A running worker whose heartbeat stops advancing is what a stuck worker looks like, and it
    /// is the only progress signal the parent has: `worker.collect` reports the age.
    #[serde(default)]
    pub heartbeat_ms: u64,
    /// The single resume a failed `verify_command` earns was already claimed. A second failure
    /// degrades the worker instead of looping it on the same check.
    #[serde(default)]
    pub verify_retried: bool,
    /// Absolute wall-clock deadline (epoch ms) computed at spawn from
    /// `brief.deadline_secs`. `None` — including every row written before this field existed —
    /// means the worker has no deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

/// What a failed attempt earns: the one retry, the reassign-or-degrade decision, or nothing at
/// all because the record was settled by someone else while the turn was failing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    Retry,
    Reassign,
    Settled,
}

/// Where a record is mirrored once the registry has been wired to a runtime's store. Absent in a
/// registry that is only ever read (a test, a snapshot), which is why every write tolerates it.
#[derive(Clone, Debug)]
struct WorkerPersistence {
    store: vikram_store::Store,
    bus: crate::bus::EventBus,
}

#[derive(Debug, Default)]
pub struct WorkerRegistry {
    workers: std::sync::Mutex<Vec<WorkerRecord>>,
    persistence: std::sync::Mutex<Option<WorkerPersistence>>,
}

impl WorkerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mirror this registry's writes into `store`, reporting a failed write on `bus`. Re-attaching
    /// replaces the handle; the in-memory records are untouched either way.
    pub(crate) fn attach(&self, store: vikram_store::Store, bus: crate::bus::EventBus) {
        *self.persistence.lock().expect("workers persistence lock") =
            Some(WorkerPersistence { store, bus });
    }

    /// Persist one record, after the in-memory copy is already updated: a store that refuses the
    /// write loses durability, never the worker. The failure reaches the operator on the same bus
    /// every other non-fatal write failure uses.
    fn persist(&self, record: &WorkerRecord) {
        let persistence = self
            .persistence
            .lock()
            .expect("workers persistence lock")
            .clone();
        let Some(persistence) = persistence else {
            return;
        };
        if let Err(err) = crate::worker_store::save(&persistence.store, record) {
            persistence.bus.publish(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("worker {} could not be persisted: {err}", record.id),
            });
        }
    }

    pub fn insert(&self, record: WorkerRecord) {
        {
            let mut workers = self.workers.lock().expect("workers lock");
            if let Some(existing) = workers.iter_mut().find(|existing| existing.id == record.id) {
                *existing = record.clone();
            } else {
                workers.push(record.clone());
            }
        }
        self.persist(&record);
    }

    /// Repopulate the registry from durable records. A record already held in memory wins: the
    /// live copy is newer than any row this process did not write, and a second load is a no-op.
    /// Returns how many records the store held.
    #[allow(
        dead_code,
        reason = "reachable from RuntimeInner::load_workers, wired to boot in runtime.rs"
    )]
    pub(crate) fn load_from(&self, store: &vikram_store::Store) -> Result<usize> {
        let (records, skipped) = crate::worker_store::load(store)?;
        let loaded = records.len();
        {
            // Skipped rows still exist in the store; say so on the bus when one is attached,
            // so a corrupt record is visible instead of silently absent from the board.
            let persistence = self
                .persistence
                .lock()
                .expect("workers persistence lock")
                .clone();
            if let Some(persistence) = persistence {
                for warning in skipped {
                    persistence.bus.publish(RuntimeEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: warning,
                    });
                }
            }
        }
        let mut workers = self.workers.lock().expect("workers lock");
        for record in records {
            if workers.iter().all(|existing| existing.id != record.id) {
                workers.push(record);
            }
        }
        Ok(loaded)
    }

    pub fn list(&self) -> Vec<WorkerRecord> {
        self.workers.lock().expect("workers lock").clone()
    }

    pub fn by_id(&self, id: &WorkerId) -> Option<WorkerRecord> {
        self.workers
            .lock()
            .expect("workers lock")
            .iter()
            .find(|record| record.id == *id)
            .cloned()
    }

    pub fn by_session(&self, session: &SessionId) -> Option<WorkerRecord> {
        self.workers
            .lock()
            .expect("workers lock")
            .iter()
            .find(|record| record.session == *session)
            .cloned()
    }

    pub fn mark_partial(&self, session: &SessionId) {
        let changed = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| {
                record.session == *session && record.status == WorkerStatus::Running
            }) else {
                return;
            };
            record.status = WorkerStatus::Partial;
            record.clone()
        };
        self.persist(&changed);
    }

    /// Flip a partial record back to running. The transition is the resume claim: only a partial
    /// record can be claimed, so a second resume — or one racing a finish — finds the worker
    /// already running and is refused instead of queueing a duplicate continuation turn.
    pub fn set_running(&self, session: &SessionId) -> bool {
        let changed = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.session == *session) else {
                return false;
            };
            if record.status != WorkerStatus::Partial {
                return false;
            }
            record.status = WorkerStatus::Running;
            record.heartbeat_ms = now_ms();
            record.clone()
        };
        self.persist(&changed);
        true
    }

    /// Record that this worker is still doing something: a tool started or finished. Only the
    /// transition-free middle of a run needs it — everything else already writes the row.
    pub fn beat(&self, session: &SessionId) {
        let changed = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.session == *session) else {
                return;
            };
            if record.status.settled() {
                return;
            }
            record.heartbeat_ms = now_ms();
            record.clone()
        };
        self.persist(&changed);
    }

    /// Atomically settle a worker as cancelled, returning its pre-transition record. `Some`
    /// only for the caller that made the transition under the lock; a record already settled
    /// (or unknown) yields `None`, so racing settlers — two deadline timers, a cancel and a
    /// deadline — let exactly one of them report the stop.
    pub fn claim_cancelled(&self, session: &SessionId) -> Option<WorkerRecord> {
        let (prior, changed) = {
            let mut workers = self.workers.lock().expect("workers lock");
            let record = workers
                .iter_mut()
                .find(|record| record.session == *session)?;
            if record.status.settled() {
                return None;
            }
            let prior = record.clone();
            record.status = WorkerStatus::Cancelled;
            record.heartbeat_ms = now_ms();
            (prior, record.clone())
        };
        self.persist(&changed);
        Some(prior)
    }

    /// Settle a worker whose turn was stopped. Idempotent: a record that already ended keeps the
    /// state it earned, so a cancel racing a finish cannot rewrite a completed result.
    pub fn cancel(&self, session: &SessionId) {
        let _ = self.claim_cancelled(session);
    }

    pub fn complete(&self, session: &SessionId, artifact: String) {
        let changed = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.session == *session) else {
                return;
            };
            // Symmetric with `cancel`: a finish racing a cancel must not rewrite the settled
            // state the cancel already reported to the parent.
            if record.status.settled() {
                return;
            }
            record.status = WorkerStatus::Done;
            record.artifact = Some(artifact);
            record.clone()
        };
        self.persist(&changed);
    }

    /// Claim the one resume a failed `verify_command` earns. `false` when the claim was already
    /// spent or the worker is no longer running — either way there is no second try.
    pub fn claim_verify_retry(&self, session: &SessionId) -> bool {
        let changed = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.session == *session) else {
                return false;
            };
            if record.status != WorkerStatus::Running || record.verify_retried {
                return false;
            }
            record.verify_retried = true;
            record.clone()
        };
        self.persist(&changed);
        true
    }

    pub fn degrade(&self, id: &WorkerId) {
        let changed = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.id == *id) else {
                return;
            };
            record.status = WorkerStatus::Degraded;
            record.clone()
        };
        self.persist(&changed);
    }

    /// Record one failed attempt. The first failure earns the single retry; the second failure
    /// is the reassign-or-degrade decision, never a third run of the same worker.
    pub fn attempt_failed(&self, session: &SessionId) -> AttemptOutcome {
        let retried = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.session == *session) else {
                return AttemptOutcome::Reassign;
            };
            // A record settled while its turn was failing — a `worker.cancel` that landed first —
            // earns no retry and no replacement: the ladder would resurrect work already stopped.
            if record.status.settled() {
                return AttemptOutcome::Settled;
            }
            if record.attempts != 1 {
                return AttemptOutcome::Reassign;
            }
            record.attempts = 2;
            record.clone()
        };
        self.persist(&retried);
        AttemptOutcome::Retry
    }

    /// Leave a note for another worker. Refused with a plain message when either worker is
    /// unknown, when the recipient is the sender, when the text is empty, or when it is longer
    /// than [`WORKER_NOTE_MAX_CHARS`].
    pub fn post_note(&self, from: &WorkerId, to: &WorkerId, text: &str) -> Result<WorkerNote> {
        if from == to {
            return Err(RuntimeError::InvalidState(format!(
                "worker {from} cannot leave a note for itself"
            )));
        }
        let text = text.trim();
        if text.is_empty() {
            return Err(RuntimeError::InvalidState(
                "a note needs some text; an empty note is not sent".into(),
            ));
        }
        let length = text.chars().count();
        if length > WORKER_NOTE_MAX_CHARS {
            return Err(RuntimeError::InvalidState(format!(
                "note is {length} characters; the limit is {WORKER_NOTE_MAX_CHARS}"
            )));
        }
        let note = WorkerNote {
            from_worker: from.clone(),
            to_worker: to.clone(),
            text: text.to_owned(),
            at_ms: now_ms(),
        };
        let recipient = {
            let mut workers = self.workers.lock().expect("workers lock");
            if workers.iter().all(|record| record.id != *from) {
                return Err(RuntimeError::InvalidState(format!(
                    "no worker named `{from}`"
                )));
            }
            let Some(recipient) = workers.iter_mut().find(|record| record.id == *to) else {
                return Err(RuntimeError::InvalidState(format!(
                    "no worker named `{to}` — a note goes to a worker that exists"
                )));
            };
            recipient.notes.push(note.clone());
            recipient.clone()
        };
        self.persist(&recipient);
        Ok(note)
    }

    /// Drain the notes addressed to `to`: each note leaves the mailbox when it is taken, so a
    /// second take returns nothing, and an unread note stays on the row until it is taken.
    pub fn take_notes(&self, to: &WorkerId) -> Result<Vec<WorkerNote>> {
        let (notes, emptied) = {
            let mut workers = self.workers.lock().expect("workers lock");
            let Some(record) = workers.iter_mut().find(|record| record.id == *to) else {
                return Err(RuntimeError::InvalidState(format!(
                    "no worker named `{to}`"
                )));
            };
            if record.notes.is_empty() {
                return Ok(Vec::new());
            }
            let notes = std::mem::take(&mut record.notes);
            (notes, record.clone())
        };
        self.persist(&emptied);
        Ok(notes)
    }
}

/// `worker.collect` names the worker `id` in its schema but the rest of the `worker.*` family
/// spells it `worker`; both are accepted so a call written either way lands.
fn worker_id_arg(args: &Value) -> std::result::Result<String, VikramError> {
    if args.get("id").is_some() {
        return arg_str(args, "id");
    }
    if args.get("worker").is_some() {
        return arg_str(args, "worker");
    }
    Err(VikramError::ToolInput(
        "missing required argument `id` (or `worker`)".into(),
    ))
}

/// `worker.collect` — how an orchestrator consumes a worker's result. It holds a reference from
/// the moment the worker finished; this reads the artifact the reference names, so the child's
/// transcript is never the delivery vehicle.
pub(crate) struct WorkerCollect;

impl Tool for WorkerCollect {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "worker.collect".into(),
            description: "Read a spawned worker's stored result by worker id.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the worker id returned by spawn_worker"},
                    "worker": {"type": "string", "description": "same worker id, spelled like the other worker.* tools; `id` wins when both are given"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> std::result::Result<PermissionRequest, VikramError> {
        let id = worker_id_arg(args)?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "worker.collect",
            id,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> std::result::Result<ToolOutput, VikramError> {
        let id = worker_id_arg(args)?;
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "worker.collect needs a live runtime".into(),
                ok: false,
            });
        };
        let Some(record) = runtime.workers.by_id(&WorkerId::new(id.clone())) else {
            return Ok(ToolOutput {
                content: format!("no worker named `{id}`"),
                ok: false,
            });
        };
        if !caller_may_touch(ctx.session.as_ref(), &record) {
            return Ok(ToolOutput {
                content: format!("worker `{id}` is not on this session's board"),
                ok: false,
            });
        }
        let Some(artifact) = record.artifact.clone() else {
            let mut activity = format!("last activity {}", RuntimeInner::ago(record.heartbeat_ms));
            if let Some(deadline_ms) = record.deadline_ms {
                let now = now_ms();
                if deadline_ms > now {
                    activity.push_str(&format!(
                        "; deadline in {}s",
                        (deadline_ms - now).div_ceil(1_000)
                    ));
                } else {
                    activity.push_str("; deadline exceeded");
                }
            }
            let content = match record.status {
                WorkerStatus::Running => format!(
                    "worker {id} has no stored result yet (status running); {activity}; if it is \
                     stuck, stop it with worker.stop {{\"worker\": \"{id}\"}}"
                ),
                WorkerStatus::Partial => format!(
                    "worker {id} has no stored result yet (status partial); {activity}; it stopped \
                     at its budget and continues with worker.resume {{\"worker\": \"{id}\"}}"
                ),
                other => format!(
                    "worker {id} has no stored result (status {}); {activity}",
                    other.as_str()
                ),
            };
            return Ok(ToolOutput { content, ok: false });
        };
        let row = runtime
            .store
            .get_artifact(&artifact)
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        let Some(row) = row else {
            return Ok(ToolOutput {
                content: format!("artifact {artifact} is no longer registered"),
                ok: false,
            });
        };
        match std::fs::read_to_string(&row.path) {
            Ok(content) => Ok(ToolOutput {
                content: truncated(content),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: format!("artifact {artifact} could not be read: {err}"),
                ok: false,
            }),
        }
    }
}

impl RuntimeInner {
    /// Restore the workers a previous process persisted. Loading is idempotent and a record
    /// already live in memory wins, so a boot that loads late cannot regress a running worker.
    pub fn load_workers(&self) -> Result<usize> {
        self.workers.attach(self.store.clone(), self.bus.clone());
        self.workers.load_from(&self.store)
    }

    /// Re-launch a partial worker's turn from its persisted record — the same launch a fresh
    /// spawn uses, pointed at the kept session and its transcript instead of a new one. A session
    /// restored by boot replay holds neither the narrowed scope nor the turn budget (both live
    /// only on the record), so both are re-stamped before the turn: a resumed worker is gated
    /// exactly like the one it replaces, never wider and never unbounded.
    pub(crate) fn resume_partial_turn(
        self: &Arc<Self>,
        record: &WorkerRecord,
        feedback: Option<&str>,
    ) -> Result<()> {
        let Some(session) = self.session(&record.session) else {
            return Err(RuntimeError::SessionNotFound(record.session.clone()));
        };
        session.set_capability_scope(Some(record.scope.clone()));
        session.set_worker_max_turns(record.max_turns.unwrap_or(0));
        let (live_cap, token_budget) = {
            let config = self.config.read().unwrap_or_else(|e| e.into_inner());
            (
                config.context.max_live_workers,
                config.context.worker_budget_tokens,
            )
        };
        session.set_worker_token_budget(token_budget);
        // A resume spends the same tokens a fresh spawn does, so it answers to the same width
        // cap: partial workers held no slot, and coming back must not overflow it.
        self.admit_worker(&record.parent, live_cap)?;
        if !self.workers.set_running(&record.session) {
            return Err(RuntimeError::InvalidState(format!(
                "worker {} is no longer partial; nothing to resume",
                record.id
            )));
        }
        let mut prompt = format!(
            "Continue your brief from where you stopped. Objective: {}",
            record.brief.objective
        );
        // A verify-driven resume carries the check's own output: the worker is being sent back
        // to fix a specific, observed failure, not to guess at what went wrong.
        if let Some(feedback) = feedback {
            prompt.push_str("\n\n");
            prompt.push_str(feedback);
        }
        crate::turn::spawn_turn(Arc::clone(self), session, Message::user(prompt), None, None);
        // Every live resume reaches here — `worker.resume`, a verify-driven resume, and the
        // boot-restore relaunch in `resume_restored_workers` — so re-arming here is what makes
        // the persisted `deadline_ms` enforceable again after a restart or a partial stop. The
        // spawn's own timer may still be sleeping in this process; racing timers are harmless
        // (see `arm_worker_deadline`).
        rearm_worker_deadline(self, &record.id);
        Ok(())
    }

    /// Settle a worker terminally at its wall-clock deadline and report the stop: the atomic
    /// `claim_cancelled` transition, the `deadline_exceeded` journal row on the parent, the parent
    /// line, and the Warn notice. Shared by the deadline timer (`arm_worker_deadline`) and the
    /// boot-restore pass in `resume_restored_workers`, so both settle and report a past-deadline
    /// worker the same way — exactly one caller wins the claim and reports; a caller that loses
    /// it (a racing timer, a cancel that landed first) gets `false` and stays silent. A parent
    /// with no live session is skipped by `notify_parent`, while the settlement and its journal
    /// row still land — the same missing-parent handling the timer path has always had.
    fn settle_worker_at_deadline(&self, record: &WorkerRecord, deadline_ms: u64) -> bool {
        let Some(prior) = self.workers.claim_cancelled(&record.session) else {
            return false;
        };
        if prior.status == WorkerStatus::Running
            && let Some(session) = self.session(&record.session)
        {
            session.cancel_handle().cancel();
        }
        // Partial workers reach here too (no live turn to signal above): the record is not
        // settled, and a resume after the deadline would run unbounded, so it settles the same
        // way a cancel does. The journal row and the parent line are what mark this stop as the
        // runtime's deadline enforcement rather than an operator or parent cancel.
        self.journal(
            &prior.parent,
            RecordKind::Status,
            json!({
                "worker": prior.id.as_str(),
                "deadline_exceeded": true,
                "deadline_ms": deadline_ms,
                "reason": "deadline exceeded",
            }),
        );
        self.notify_parent(
            &prior,
            format!(
                "[worker {} deadline exceeded — the runtime stopped it at its wall-clock \
                 deadline and no result is coming]",
                prior.id
            ),
        );
        self.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Warn,
            text: format!(
                "worker {} deadline exceeded — stopped by the runtime",
                prior.id
            ),
        });
        true
    }

    /// After boot restore: an interrupted worker is not left sitting as a row until someone pokes
    /// it — its turn is re-launched here, once the sessions it needs are back, by the same path
    /// `worker.resume` uses. That covers partial workers and the `running` records a crash left
    /// behind: their turn died with the process, so the record is demoted to partial first and a
    /// failed relaunch lands back there instead of claiming to be live. Only workers with a
    /// model to run against are relaunched; one whose session is gone is reported, never allowed
    /// to fail the boot. Returns how many turns were started.
    ///
    /// A worker whose persisted deadline already passed is settled terminally first, before any
    /// relaunch and without launching a turn: it must not spend a turn past its wall, and one
    /// whose session or provider is gone at boot would otherwise stay partial — deadline
    /// unenforced — until someone deliberately resumes it.
    pub fn resume_restored_workers(self: &Arc<Self>) -> usize {
        let interrupted: Vec<WorkerRecord> = self
            .workers
            .list()
            .into_iter()
            .filter(|record| matches!(record.status, WorkerStatus::Partial | WorkerStatus::Running))
            .collect();
        if interrupted.is_empty() {
            return 0;
        }
        // Settle first, launch nothing. This runs before the no-provider early return below for
        // the same reason: the deadline binds whether or not a model is configured to relaunch
        // the worker. A record the claim refuses was settled by a racer in the meantime, so it
        // is skipped either way — settled records are never relaunched.
        let now = now_ms();
        let mut relaunchable = Vec::with_capacity(interrupted.len());
        for record in interrupted {
            if let Some(deadline_ms) = record.deadline_ms.filter(|deadline| *deadline <= now) {
                self.settle_worker_at_deadline(&record, deadline_ms);
                continue;
            }
            relaunchable.push(record);
        }
        if relaunchable.is_empty() {
            return 0;
        }
        if self.provider.read().expect("provider lock").is_none() {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "no model is configured: {} interrupted worker(s) stay resumable as records",
                    relaunchable.len()
                ),
            });
            return 0;
        }
        let mut resumed = 0;
        for record in relaunchable {
            if record.status == WorkerStatus::Running {
                self.workers.mark_partial(&record.session);
            }
            match self.resume_partial_turn(&record, None) {
                Ok(()) => {
                    // The relaunch is unattended — nobody chose to poke this worker — so a turn
                    // that fails must not walk the retry-and-reassign ladder (`take_boot_resumed`
                    // makes `finish_worker` land it back in partial instead).
                    self.boot_resumed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(record.id.clone());
                    resumed += 1;
                }
                Err(err) => self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!("worker {} could not be resumed at boot: {err}", record.id),
                }),
            }
        }
        if resumed > 0 {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("{resumed} interrupted worker(s) resumed as running turns"),
            });
        }
        resumed
    }

    /// Refuse a spawn past the concurrency cap. Depth bounds how deep a chain nests; this bounds
    /// how wide one session grows, so a model that emits many spawns in one turn cannot start that
    /// many detached turns spending the operator's tokens. `0` leaves the width uncapped.
    fn admit_worker(&self, parent: &SessionId, cap: usize) -> Result<()> {
        if cap == 0 {
            return Ok(());
        }
        let live = self
            .workers
            .list()
            .iter()
            .filter(|record| record.parent == *parent && record.status == WorkerStatus::Running)
            .count();
        if live < cap {
            return Ok(());
        }
        Err(RuntimeError::InvalidState(format!(
            "{live} worker(s) spawned by this session are still running and the cap is {cap}; \
             collect or cancel one, or raise it with \
             `vikram config set context.max_live_workers <n>`"
        )))
    }

    /// Consume a worker's boot-restored flag: `true` only for a run this process started at boot,
    /// so a later deliberate `worker.resume` keeps the ordinary retry ladder.
    fn take_boot_resumed(&self, id: &WorkerId) -> bool {
        self.boot_resumed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    /// What a worker's finished turn owes its orchestrator: an artifact in the store and a
    /// reference in the parent's transcript — never the child transcript itself. The worker
    /// session is one-shot like a delegation: its work is done and its result is durable.
    pub(crate) fn finish_worker(
        self: &Arc<Self>,
        session: &Arc<crate::session::SessionRuntime>,
        outcome: crate::types::TurnOutcome,
    ) {
        let Some(record) = self.workers.by_session(&session.id) else {
            return;
        };
        // Consumed once per finished turn, whatever the outcome, so the flag describes the turn
        // that just ended and never leaks onto a later deliberate resume of the same worker.
        let resumed_at_boot = self.take_boot_resumed(&record.id);
        if matches!(outcome, TurnOutcome::Failed | TurnOutcome::Indeterminate) {
            // A turn this process started by boot restore runs unattended. If it fails while the
            // model is unreachable, the retry-and-reassign ladder would keep spawning worker
            // sessions for as long as nobody is watching, so it stops here instead: the worker
            // goes back to partial — resumable by a deliberate poke — and the failure lands on
            // the parent's transcript.
            if resumed_at_boot {
                self.workers.mark_partial(&session.id);
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!(
                        "worker {} failed its resumed turn — it is partial again and can be \
                         resumed once the model answers",
                        record.id
                    ),
                });
                self.notify_parent(
                    &record,
                    format!(
                        "[worker {} failed its resumed turn — it is partial again and can be \
                         resumed]",
                        record.id
                    ),
                );
                return;
            }
            // Exactly one retry, then reassign-or-degrade. Either way the team keeps running:
            // nothing here cancels a sibling, interrupts the orchestrator, or ends the run.
            match self.workers.attempt_failed(&session.id) {
                AttemptOutcome::Settled => {
                    // The record was settled while the turn was failing (a cancel that landed
                    // first): the parent was already told, so only the session is closed out.
                    self.reap_worker_session(session);
                    self.publish_metrics();
                }
                AttemptOutcome::Retry => {
                    let message = Message::text(
                        Role::System,
                        "Your run failed before it could finish. Retry the brief from the \
                         start; the failure was not yours to answer for.",
                        Trust::Host,
                    );
                    session.push_message(message.clone(), now_ms());
                    self.journal(
                        &session.id,
                        RecordKind::Message,
                        serde_json::json!({"message": message}),
                    );
                    self.notify_parent(
                        &record,
                        format!(
                            "[worker {} failed once — retrying the same brief]",
                            record.id
                        ),
                    );
                    // The turn slot is still held by the finishing turn, so the retry queues
                    // and the finishing turn's drain spawns it, exactly like a racing submit.
                    crate::turn::spawn_turn(
                        Arc::clone(self),
                        Arc::clone(session),
                        Message::user("Retry the brief from the start."),
                        None,
                        None,
                    );
                    // The retry is a fresh live turn under the same deadline; re-arm so the
                    // wall holds even if the spawn's timer is gone (racing timers are harmless).
                    rearm_worker_deadline(self, &record.id);
                }
                AttemptOutcome::Reassign => {
                    self.workers.degrade(&record.id);
                    let replacement = RuntimeHandle {
                        inner: Arc::clone(self),
                    }
                    .spawn_worker(
                        record.parent.clone(),
                        record.brief.clone(),
                        record.max_turns,
                    );
                    match replacement {
                        Ok(fresh) => {
                            self.notify_parent(
                                &record,
                                format!(
                                    "[worker {} failed twice — its brief was reassigned to \
                                     worker {fresh}]",
                                    record.id
                                ),
                            );
                        }
                        Err(err) => {
                            self.emit(RuntimeEvent::Notice {
                                level: NoticeLevel::Warn,
                                text: format!(
                                    "worker {} failed twice and could not be reassigned ({err}) \
                                     — degraded",
                                    record.id
                                ),
                            });
                        }
                    }
                    self.reap_worker_session(session);
                    self.publish_metrics();
                }
            }
            return;
        }
        // A cancellation ends the run without a handoff and without a retry, but the record still
        // has to stop claiming the worker is running: `worker.cancel` settles it up front, and a
        // session cancelled directly settles here. Everything else that is not a failure — a budget
        // wall, a cut-off answer — falls through to the handoff, which says what it managed.
        if outcome == TurnOutcome::Cancelled {
            self.workers.cancel(&session.id);
            self.reap_worker_session(session);
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!(
                    "worker {} cancelled — its turn stopped and no result is coming",
                    record.id
                ),
            });
            return;
        }
        // A partial worker stopped at its budget: its session and transcript are kept for
        // a resume, and the orchestrator is told what happened — and where it got to, which is
        // the cheapest honest answer to "what remains" the record can give.
        if record.status == WorkerStatus::Partial {
            if let Some(parent) = self.session(&record.parent) {
                let mut text = format!(
                    "[worker {} stopped at its budget (turns or tokens) — partial; its state is \
                     kept and can be resumed]",
                    record.id
                );
                if let Some(remaining) = last_assistant_tail(session) {
                    text.push_str(&format!(" Last it said: \"{remaining}\""));
                }
                let message = Message::text(Role::System, text, Trust::Host);
                parent.push_message(message.clone(), now_ms());
                self.journal(
                    &record.parent,
                    RecordKind::Message,
                    serde_json::json!({"message": message}),
                );
                self.emit(RuntimeEvent::MessageCommitted {
                    session: record.parent.clone(),
                    message,
                });
            }
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("worker {} is partial and resumable", record.id),
            });
            self.publish_metrics();
            return;
        }
        // A record settled while the turn was still streaming — a `worker.cancel` or an
        // operator cancel that landed first — keeps the state it earned: the handoff below
        // must not report a finish the board already recorded as stopped.
        if record.status.settled() {
            self.reap_worker_session(session);
            self.publish_metrics();
            return;
        }
        let answer = session
            .messages()
            .iter()
            .rev()
            .filter(|message| matches!(message.role, Role::Assistant))
            .find_map(|message| {
                let body = message.text_body();
                (!body.trim().is_empty()).then_some(body)
            });
        // A turn that ended without a whole answer — cut off at the token limit, refused, a
        // prompt that timed out, or simply finished without a final statement — is not a
        // result. It lands partial like the budget wall: the session is kept, the parent is
        // told what happened and where the worker got to, and a resume continues the work
        // instead of collecting a truncated non-answer as done.
        if !outcome.is_complete() || answer.is_none() {
            self.workers.mark_partial(&session.id);
            let reason = outcome
                .note()
                .unwrap_or("it ended without a final statement");
            let mut text = format!(
                "[worker {} ended early ({reason}) — partial; its state is kept and can be \
                 resumed with worker.resume {{\"worker\": \"{}\"}}]",
                record.id, record.id
            );
            if let Some(remaining) = answer.as_deref().map(|said| output_tail(said, 400)) {
                text.push_str(&format!(" Last it said: \"{remaining}\""));
            }
            if let Some(parent) = self.session(&record.parent) {
                let message = Message::text(Role::System, text, Trust::Host);
                parent.push_message(message.clone(), now_ms());
                self.journal(
                    &record.parent,
                    RecordKind::Message,
                    serde_json::json!({"message": message}),
                );
                self.emit(RuntimeEvent::MessageCommitted {
                    session: record.parent.clone(),
                    message,
                });
            }
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("worker {} is partial and resumable", record.id),
            });
            self.publish_metrics();
            return;
        }
        let answer = answer.expect("the incomplete endings returned above");
        // A brief that names its own acceptance check gets it run by the runtime, not taken on
        // the worker's word. The check is a shell command that can take minutes, so it runs
        // off the executor on its own thread; the record stays `running` until it answers.
        if let Some(command) = record
            .brief
            .verify_command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .map(str::to_owned)
        {
            let inner = Arc::clone(self);
            let session = Arc::clone(session);
            // `finish_worker` runs inside the turn's runtime, so the handle is capturable here
            // and handed to the check's thread: the settle half ends in `tokio::spawn`, which
            // only exists back on the runtime.
            let runtime = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                inner.finish_worker_verified(runtime, session, record, answer, command);
            });
            return;
        }
        self.deliver_worker_result(session, &record, &answer);
    }

    /// The `verify_command` half of [`Self::finish_worker`], on its own thread because a check
    /// is a shell command that can take minutes and the turn's executor thread cannot be parked
    /// on it. A pass delivers the result exactly like an unchecked finish; a fail spends the
    /// worker's one verify-resume with the check output attached as feedback, then degrades.
    fn finish_worker_verified(
        self: &Arc<Self>,
        runtime: tokio::runtime::Handle,
        session: Arc<crate::session::SessionRuntime>,
        record: WorkerRecord,
        answer: String,
        command: String,
    ) {
        let mut ctx = self.tool_context_for(&session.id);
        ctx.cancel = Some(session.cancel_handle());
        // The brief's verify_command is model-supplied: judge it under the worker
        // session's own capability scope, never unrestricted at the operator's depth.
        let scope = session.capability_scope();
        let check =
            crate::tools::run_declared_check_scoped(&command, &ctx, VERIFY_TIMEOUT_MS, &scope);
        if check.ok {
            self.deliver_worker_result(&session, &record, &answer);
            return;
        }
        // The settle half resumes a turn, and `spawn_turn` is a `tokio::spawn`: it must run on
        // the runtime, not on this check thread.
        let inner = Arc::clone(self);
        runtime.spawn(async move {
            inner.settle_verify_failure(session, record, command, check.content);
        });
    }

    /// What a failed `verify_command` settles to, on the runtime: the worker's one resume with
    /// the check output attached, or a degrade once that resume is spent or cannot launch. A
    /// record settled while the command ran (a cancel that landed mid-check) keeps its state.
    fn settle_verify_failure(
        self: &Arc<Self>,
        session: Arc<crate::session::SessionRuntime>,
        record: WorkerRecord,
        command: String,
        check_output: String,
    ) {
        if self.workers.claim_verify_retry(&session.id) {
            self.workers.mark_partial(&session.id);
            let feedback = format!(
                "Your result was rejected by the brief's verify_command (`{command}`), which \
                 exited non-zero. Fix the underlying work — not the report — and finish again.\n\n\
                 Check output:\n{}",
                output_tail(&check_output, VERIFY_FEEDBACK_CHARS)
            );
            if self.resume_partial_turn(&record, Some(&feedback)).is_ok() {
                self.notify_parent(
                    &record,
                    format!(
                        "[worker {} reported done but its verify_command failed — resumed once \
                         with the check output]",
                        record.id
                    ),
                );
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Info,
                    text: format!(
                        "worker {} failed its verify_command — resumed with the output",
                        record.id
                    ),
                });
                self.publish_metrics();
                return;
            }
            // The resume could not launch (the session is gone, the width cap is full): the
            // claim stands spent and the worker settles below.
        }
        // The check has had its say — the one resume was already spent, or it could not launch.
        if self
            .workers
            .by_session(&session.id)
            .is_some_and(|live| !live.status.settled())
        {
            self.workers.degrade(&record.id);
            self.notify_parent(
                &record,
                format!(
                    "[worker {} reported done but its verify_command kept failing — degraded]\n\n\
                     verify_command: {command}\n\nCheck output:\n{}",
                    record.id,
                    output_tail(&check_output, CHECK_OUTPUT_CHARS)
                ),
            );
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!("worker {} failed its verify_command — degraded", record.id),
            });
        }
        self.reap_worker_session(&session);
        self.publish_metrics();
    }

    /// Store the worker's final statement as an artifact, settle the record done, and hand the
    /// parent a reference — the whole "a finished worker owes its orchestrator" contract.
    fn deliver_worker_result(
        self: &Arc<Self>,
        session: &Arc<crate::session::SessionRuntime>,
        record: &WorkerRecord,
        answer: &str,
    ) {
        // A record settled while the answer was being written or verified keeps its state: the
        // artifact may exist, but nobody is told a cancelled worker finished.
        if self
            .workers
            .by_session(&session.id)
            .is_some_and(|live| live.status.settled())
        {
            self.reap_worker_session(session);
            self.publish_metrics();
            return;
        }
        let artifacts_dir = crate::config::vikram_home().join("artifacts");
        let path = artifacts_dir.join(format!("{}.md", record.id.as_str()));
        if let Err(err) =
            std::fs::create_dir_all(&artifacts_dir).and_then(|_| std::fs::write(&path, answer))
        {
            self.emit(RuntimeEvent::Notice {
                level: NoticeLevel::Warn,
                text: format!(
                    "worker {} produced a result that could not be stored: {err}",
                    record.id
                ),
            });
            return;
        }
        let row = match self
            .workspace
            .register_artifact(&session.id, None, &path, Some("worker"))
        {
            Ok(row) => row,
            Err(err) => {
                self.emit(RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: format!(
                        "worker {} produced a result that could not be registered: {err}",
                        record.id
                    ),
                });
                return;
            }
        };
        self.workers.complete(&session.id, row.id.clone());
        // `complete` refuses a record that settled while the artifact was being written; only a
        // record that actually took the done state is allowed to announce it.
        let took_done = self
            .workers
            .by_session(&session.id)
            .is_some_and(|live| live.status == WorkerStatus::Done);
        if !took_done {
            self.reap_worker_session(session);
            self.publish_metrics();
            return;
        }
        self.notify_parent(
            record,
            format!(
                "[worker {} finished — result stored as artifact {}; read it with \
                 worker.collect {{\"id\": \"{}\"}}]",
                record.id, row.id, record.id
            ),
        );
        self.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Info,
            text: format!("worker {} answered", record.id),
        });
        self.reap_worker_session(session);
        self.publish_metrics();
    }

    /// How long ago a heartbeat landed, in the coarse words a status line needs.
    pub(crate) fn ago(heartbeat_ms: u64) -> String {
        let seconds = now_ms().saturating_sub(heartbeat_ms) / 1_000;
        match seconds {
            0..=1 => "just now".to_owned(),
            2..=59 => format!("{seconds}s ago"),
            60..=3_599 => format!("{}m ago", seconds / 60),
            _ => format!("{}h ago", seconds / 3_600),
        }
    }

    /// Put a line in the orchestrator's transcript and journal. Workers speak to their parent
    /// through this — a reference, a state change, a reassignment — never through transcripts.
    fn notify_parent(&self, record: &WorkerRecord, text: String) {
        let Some(parent) = self.session(&record.parent) else {
            return;
        };
        let message = Message::text(Role::System, text, Trust::Host);
        parent.push_message(message.clone(), now_ms());
        self.journal(
            &record.parent,
            RecordKind::Message,
            serde_json::json!({"message": message}),
        );
        self.emit(RuntimeEvent::MessageCommitted {
            session: record.parent.clone(),
            message,
        });
    }

    /// Close a worker session whose run is over: durable `closed` row, live handle dropped, one
    /// last event so an interface stops showing it as busy.
    fn reap_worker_session(&self, session: &Arc<crate::session::SessionRuntime>) {
        let _ = self
            .store
            .set_session_status(&session.id, "closed", now_ms());
        self.sessions
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime sessions lock mutex poisoned; recovering");
                e.into_inner()
            })
            .retain(|live| live.id != session.id);
        self.emit(RuntimeEvent::SessionClosed(session.id.clone()));
    }
}

/// Enforce a worker's wall-clock deadline. The heartbeat is deliberately not consulted: it is
/// beaten only around tool calls, so a legitimately long-running tool would look stale and a
/// watchdog built on it would false-kill healthy workers.
///
/// The timer is a detached task like the turn it bounds: if the runtime shuts down the task
/// dies with it. A fresh spawn (including a reassignment, which spawns through the same path
/// with the same brief) arms a timer, and every live resume re-arms one via
/// [`rearm_worker_deadline`] — `resume_partial_turn` (the `worker.resume`, verify-resume, and
/// boot-restore paths all funnel through it) and the single retry in `finish_worker`. Arming
/// twice is harmless: timers race on `WorkerRegistry::claim_cancelled`, whose lock-held
/// settled check lets exactly one timer settle and journal the stop, while any timer that
/// wakes to a settled record (done, cancelled, degraded) does nothing. A deadline already in
/// the past needs no special case: `saturating_sub` yields zero remaining, the loop breaks at
/// once, and the stop below fires immediately. Boot restore does not wait for a timer:
/// `resume_restored_workers` settles past-deadline partials up front, through the same
/// `settle_worker_at_deadline` helper that performs and reports the stop here.
fn arm_worker_deadline(inner: Arc<RuntimeInner>, id: WorkerId, deadline_ms: u64) {
    tokio::spawn(async move {
        // Sleep in bounded chunks against the persisted deadline: a deadline centuries out
        // must not overflow the runtime's instant arithmetic on the way to a single sleep.
        loop {
            let remaining_ms = deadline_ms.saturating_sub(now_ms());
            if remaining_ms == 0 {
                break;
            }
            let chunk = std::time::Duration::from_millis(remaining_ms.min(3_600_000));
            tokio::time::sleep(chunk).await;
        }
        let Some(record) = inner.workers.by_id(&id) else {
            return;
        };
        if record.status.settled() {
            return;
        }
        // The settlement is claimed atomically inside the helper: only the winning timer
        // signals the turn and journals the stop, however many timers were armed.
        inner.settle_worker_at_deadline(&record, deadline_ms);
    });
}

/// Re-arm the deadline timer for a worker that is about to run (or has just started) a live
/// turn again, from the `deadline_ms` persisted on its record. Anything that is not a live
/// running turn — a settled worker, or a partial one with no turn in flight — is not armed:
/// enforcement resumes when a live turn does, through `resume_partial_turn`'s claim. A partial
/// whose deadline already passed never gets that far at boot: `resume_restored_workers` settles
/// it terminally instead of relaunching it past its wall.
fn rearm_worker_deadline(inner: &Arc<RuntimeInner>, id: &WorkerId) {
    let Some(live) = inner.workers.by_id(id) else {
        return;
    };
    if live.status != WorkerStatus::Running {
        return;
    }
    if let Some(deadline_ms) = live.deadline_ms {
        arm_worker_deadline(Arc::clone(inner), id.clone(), deadline_ms);
    }
}

impl RuntimeHandle {
    /// Spawn a worker under an orchestrator session. The child gets a fresh session carrying
    /// the typed brief — never the parent's transcript — and a capability envelope narrowed to
    /// the intersection of what the parent holds and what the brief asks for.
    pub fn spawn_worker(
        &self,
        parent: SessionId,
        mut brief: WorkerBrief,
        max_turns: Option<u64>,
    ) -> Result<WorkerId> {
        let Some(parent_session) = self.inner.session(&parent) else {
            return Err(RuntimeError::SessionNotFound(parent));
        };
        // The floor already refuses a Delegate action past the limit; refusing the spawn itself
        // keeps a chain from being built by a path that skipped the gate.
        let depth = parent_session.depth() + 1;
        let limit = self.inner.policy().max_delegation_depth();
        if depth > limit {
            return Err(RuntimeError::InvalidState(format!(
                "delegation depth {depth} exceeds the limit of {limit}"
            )));
        }
        // A preset fills the brief's absent fields from the registry as it stands now,
        // before the scope intersection below reads the allowlist: derived at spawn, so the
        // grant is the tools this build classifies read-only today, narrowed to the parent.
        brief.apply_preset(&self.inner.tools)?;
        // The child's envelope is the intersection of the parent's and the brief's asks, so a
        // worker can never hold — or re-grant — more than the session that spawned it.
        let scope = CapabilityScope::narrowed(
            &parent_session.capability_scope(),
            &brief.tool_allowlist,
            &brief.file_scope,
        );
        if scope.tools.as_ref().is_some_and(|tools| tools.is_empty()) {
            return Err(RuntimeError::InvalidState(
                "the brief names no tool this session can grant".into(),
            ));
        }
        let budget = {
            let config = self.inner.config.read().unwrap_or_else(|e| e.into_inner());
            (
                config.context.max_live_workers,
                config.context.worker_budget_tokens,
            )
        };
        self.inner.admit_worker(&parent, budget.0)?;
        let subject = crate::titling::sanitize(&crate::titling::fallback(&brief.objective))
            .unwrap_or_else(|| crate::titling::clip(&brief.objective, 28));
        let child = self
            .inner
            .create_session(Some(format!("Worker — {subject}")))?;
        child.set_parent(Some(parent.clone()));
        child.set_depth(depth);
        child.set_capability_scope(Some(scope.clone()));
        child.set_worker_max_turns(max_turns.unwrap_or(0));
        child.set_worker_token_budget(budget.1);
        self.inner
            .store
            .set_session_lineage(&child.id, Some(&parent), depth)?;
        // Routing: an explicit brief choice overrides, an absent field inherits the
        // orchestrator's live choice.
        let model = brief.model.clone().or_else(|| parent_session.model());
        let now = now_ms();
        child.set_model(model.clone(), now);
        let _ = self
            .inner
            .store
            .set_session_model(&child.id, model.as_deref(), now);
        child.set_effort(brief.effort.clone().or_else(|| parent_session.effort()));

        // What crosses the boundary is the typed brief, never the parent's transcript.
        let message = Message::text(Role::System, brief.render(), Trust::Host);
        child.push_message(message.clone(), now);
        self.inner.journal(
            &child.id,
            RecordKind::Message,
            serde_json::json!({"message": message}),
        );

        let id = WorkerId::generate();
        // The absolute deadline is stamped on the record at spawn, so the board can report
        // what remains and a restored row still states the wall it was spawned under.
        let deadline_ms = (brief.deadline_secs > 0)
            .then(|| now.saturating_add(brief.deadline_secs.saturating_mul(1_000)));
        self.inner
            .workers
            .attach(self.inner.store.clone(), self.inner.bus.clone());
        self.inner.workers.insert(WorkerRecord {
            id: id.clone(),
            brief: brief.clone(),
            scope,
            session: child.id.clone(),
            parent: parent.clone(),
            depth,
            status: WorkerStatus::Running,
            attempts: 1,
            max_turns,
            artifact: None,
            notes: Vec::new(),
            heartbeat_ms: now_ms(),
            verify_retried: false,
            deadline_ms,
        });
        // The spawn belongs to the orchestrator's audit trail: without this row the parent's
        // transcript shows worker ids it never learned about.
        self.inner.journal(
            &parent,
            RecordKind::Status,
            serde_json::json!({
                "worker": id.as_str(),
                "objective": brief.objective,
                "depth": depth,
                "tools": brief.tool_allowlist,
                "file_scope": brief.file_scope,
                "deadline_secs": brief.deadline_secs,
                "deadline_ms": deadline_ms,
                "preset": brief.preset,
            }),
        );
        self.inner
            .emit(RuntimeEvent::SessionCreated(child.snapshot()));
        self.inner.publish_metrics();
        crate::turn::spawn_turn(
            Arc::clone(&self.inner),
            Arc::clone(&child),
            Message::user(brief.objective),
            None,
            None,
        );
        if let Some(deadline_ms) = deadline_ms {
            arm_worker_deadline(Arc::clone(&self.inner), id.clone(), deadline_ms);
        }
        Ok(id)
    }

    /// Resume a partial worker: its session and transcript were kept at the budget wall; a
    /// continuation turn runs from where it stopped, under the same brief and the same narrowed
    /// scope.
    pub fn resume_worker(&self, id: &WorkerId) -> Result<()> {
        let Some(record) = self.inner.workers.by_id(id) else {
            return Err(RuntimeError::InvalidState(format!(
                "no worker named `{id}`"
            )));
        };
        if record.status != WorkerStatus::Partial {
            return Err(RuntimeError::InvalidState(format!(
                "worker {id} is {:?}, not partial",
                record.status
            )));
        }
        self.inner.resume_partial_turn(&record, None)
    }

    /// Stop a worker. The child's turn is signalled through the same cancellation token the
    /// operator's own cancel uses — which also drops a tool call it is stuck inside — and its
    /// record settles as cancelled so the board stops claiming it is running. A worker whose
    /// session is already gone (a crash left the row behind) still settles: the row is the lie.
    pub fn cancel_worker(&self, id: &WorkerId) -> Result<()> {
        let Some(record) = self.inner.workers.by_id(id) else {
            return Err(RuntimeError::InvalidState(format!(
                "no worker named `{id}`"
            )));
        };
        if record.status != WorkerStatus::Running {
            return Err(RuntimeError::InvalidState(format!(
                "worker `{id}` is {}, not running; only a running worker can be cancelled",
                record.status.as_str()
            )));
        }
        if let Some(session) = self.inner.session(&record.session) {
            session.cancel_handle().cancel();
        }
        self.inner.workers.cancel(&record.session);
        self.inner.notify_parent(
            &record,
            format!(
                "[worker {} cancelled — its turn was stopped and no result is coming]",
                record.id
            ),
        );
        self.inner.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Info,
            text: format!("worker {} cancelled", record.id),
        });
        Ok(())
    }
}

/// `spawn_worker` — an orchestrator's only way to grow the team. Whether a session may call it
/// at all is the policy machine's decision: a worker's allowlist does not include it unless the
/// orchestrator deliberately granted it, and the depth floor cuts runaway chains.
pub(crate) struct SpawnWorker;

impl Tool for SpawnWorker {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn_worker".into(),
            description: "Spawn a worker with a typed brief; returns the worker id. With \
                deadline_secs set, the runtime itself stops the worker when the wall-clock \
                deadline passes. Optional `preset` — `explore` (read-only, evidence-backed), \
                `plan` (read-only, on the parent's model), or `verify` (read-only plus \
                shell.run/verify/build/test, structured PASS/FAIL verdict) — fills any \
                tool_allowlist, boundary, output_format or acceptance_criteria you leave \
                empty at spawn, derived read-only from the live tool registry; explicit \
                fields always win, and anything else is still refused. Unknown preset names \
                are refused with the valid list."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "objective": {"type": "string", "description": "what the worker must accomplish"},
                    "output_format": {"type": "string", "description": "the shape its result must take; required unless `preset` supplies it"},
                    "tool_allowlist": {"type": "array", "items": {"type": "string"}, "description": "tool names the worker may call; required unless `preset` supplies the read-only set"},
                    "file_scope": {"type": "array", "items": {"type": "string"}, "description": "absolute subtrees the worker may touch; always required, no preset invents one"},
                    "boundary": {"type": "string", "description": "what the worker must never do; required unless `preset` supplies it"},
                    "model": {"type": "string", "description": "model the worker runs on; omit to inherit"},
                    "effort": {"type": "string", "description": "reasoning effort; omit to inherit"},
                    "acceptance_criteria": {"type": "string", "description": "what done means; rendered into the worker's brief"},
                    "verify_command": {"type": "string", "description": "optional shell check the runtime runs after the worker reports done; non-zero resumes it once with the output, then degrades"},
                    "max_turns": {"type": "integer", "description": "turn budget before the worker is marked partial"},
                    "deadline_secs": {"type": "integer", "description": "wall-clock budget in seconds; when it passes the runtime stops the worker (recorded as deadline exceeded). Omit or 0 for no deadline"},
                    "preset": {"type": "string", "enum": ["explore", "plan", "verify"], "description": "role preset filling absent fields at spawn: `explore` read-only evidence-backed exploration, `plan` read-only planning on the orchestrator's model (unless `model` is named), `verify` read-only plus shell.run/verify/build.run/test.run/test_run/build_check with a PASS/FAIL verdict contract. Derived from the live registry's read-only (SideEffect::None) classification; fills only empty tool_allowlist/boundary/output_format/acceptance_criteria — explicit fields win. Omit for a fully hand-written brief"}
                },
                "required": ["objective", "file_scope"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> std::result::Result<PermissionRequest, VikramError> {
        let objective = arg_str(args, "objective")?;
        Ok(PermissionRequest::new(
            ActionKind::Delegate,
            "spawn_worker",
            objective,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> std::result::Result<ToolOutput, VikramError> {
        let brief = WorkerBrief::from_args(args)?;
        // A malformed budget is a refused call, not a silently unlimited one: `-1` or `"3"`
        // would otherwise read as "no max_turns" and spawn an unbounded worker.
        let max_turns = match args.get("max_turns") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64().ok_or_else(|| {
                VikramError::ToolInput("argument `max_turns` must be a non-negative integer".into())
            })?),
        };
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "spawn_worker needs a live runtime".into(),
                ok: false,
            });
        };
        let Some(parent) = ctx.session.clone() else {
            return Ok(ToolOutput {
                content: "spawn_worker needs a session to delegate from".into(),
                ok: false,
            });
        };
        let handle = RuntimeHandle {
            inner: Arc::clone(runtime),
        };
        match handle.spawn_worker(parent, brief, max_turns) {
            Ok(id) => Ok(ToolOutput {
                content: format!(
                    "worker {id} started; collect its result with worker.collect {{\"id\": \"{id}\"}}"
                ),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err.to_string(),
                ok: false,
            }),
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
    use crate::provider::{CompletionRequest, Provider, ProviderEvent, ProviderStream};
    use crate::runtime::Runtime;

    fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
        guard
    }

    fn config_for(dir: &std::path::Path) -> crate::config::Config {
        crate::config::Config {
            model: "test-model".into(),
            workspace_root: Some(dir.to_path_buf()),
            ..crate::config::Config::default()
        }
    }

    /// A provider that replays one canned stream per request; running out of script yields an
    /// empty stream, which ends a turn the same way a model with nothing more to say would.
    struct ScriptedProvider {
        script: std::sync::Mutex<
            std::collections::VecDeque<Vec<std::result::Result<ProviderEvent, VikramError>>>,
        >,
        models: std::sync::Mutex<Vec<String>>,
    }

    impl ScriptedProvider {
        fn new(batches: Vec<Vec<ProviderEvent>>) -> Arc<Self> {
            Arc::new(Self {
                script: std::sync::Mutex::new(
                    batches
                        .into_iter()
                        .map(|batch| batch.into_iter().map(Ok).collect())
                        .collect(),
                ),
                models: std::sync::Mutex::new(Vec::new()),
            })
        }

        /// The model each request actually carried, in request order.
        fn models(&self) -> Vec<String> {
            self.models.lock().expect("models lock").clone()
        }

        /// A script of raw results, for turns that must fail mid-stream.
        fn raw(batches: Vec<Vec<std::result::Result<ProviderEvent, VikramError>>>) -> Arc<Self> {
            Arc::new(Self {
                script: std::sync::Mutex::new(batches.into()),
                models: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn context_window(&self) -> Option<u64> {
            Some(32_768)
        }

        fn stream(&self, request: CompletionRequest) -> ProviderStream {
            self.models
                .lock()
                .expect("models lock")
                .push(request.model.clone());
            let batch = self
                .script
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_default();
            Box::pin(futures_util::stream::iter(batch))
        }
    }

    /// Wait until the worker's turn has genuinely finished, so assertions read settled state
    /// instead of racing a turn that has not started or is still streaming. The receiver must be
    /// subscribed before the spawn: a broadcast channel does not replay events for late joiners.
    async fn settle_worker(
        handle: &RuntimeHandle,
        events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
        id: &WorkerId,
    ) -> WorkerRecord {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let record = handle
                .inner
                .workers
                .by_id(id)
                .expect("worker is registered");
            match events.try_recv() {
                Ok(RuntimeEvent::TurnFinished { session, .. }) if session == record.session => {
                    return record;
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    return record;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("worker {id} never settled");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn plain_brief(dir: &std::path::Path) -> WorkerBrief {
        WorkerBrief {
            objective: "audit the policy crate".into(),
            output_format: "a markdown findings report".into(),
            tool_allowlist: vec!["fs.read".into(), "fs.write".into()],
            file_scope: vec![dir.join("scope").to_string_lossy().into_owned()],
            boundary: "never edit a file outside the scope".into(),
            model: None,
            effort: None,
            acceptance_criteria: None,
            verify_command: None,
            deadline_secs: 0,
            preset: None,
        }
    }

    fn sample_worker(dir: &std::path::Path) -> WorkerRecord {
        let scope = dir.join("scope").to_string_lossy().into_owned();
        WorkerRecord {
            id: WorkerId::new("wrk-test-1"),
            brief: WorkerBrief {
                objective: "audit the policy crate".into(),
                output_format: "a markdown findings report".into(),
                tool_allowlist: vec!["fs.read".into()],
                file_scope: vec![scope.clone()],
                boundary: "never edit a file outside the scope".into(),
                model: Some("test-model".into()),
                effort: Some("high".into()),
                acceptance_criteria: None,
                verify_command: None,
                deadline_secs: 0,
                preset: None,
            },
            scope: CapabilityScope {
                tools: Some(vec!["fs.read".into()]),
                file_scope: Some(vec![scope]),
            },
            session: SessionId::new("ses-worker-store-1"),
            parent: SessionId::new("ses-parent-store-1"),
            depth: 1,
            status: WorkerStatus::Running,
            attempts: 1,
            max_turns: Some(3),
            artifact: None,
            notes: Vec::new(),
            heartbeat_ms: 1_000,
            verify_retried: false,
            deadline_ms: None,
        }
    }

    #[test]
    fn a_worker_record_survives_a_reopen_and_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let mut record = sample_worker(dir.path());
        record.brief.deadline_secs = 45;
        record.deadline_ms = Some(1_800_000_000_000);
        {
            let store = vikram_store::Store::open(&path).unwrap();
            let registry = WorkerRegistry::new();
            registry.attach(store, crate::bus::EventBus::new());
            registry.insert(record.clone());
        }

        let reopened = vikram_store::Store::open(&path).unwrap();
        let reloaded = WorkerRegistry::new();
        assert_eq!(reloaded.load_from(&reopened).unwrap(), 1);

        let restored = reloaded.by_id(&record.id).expect("the worker came back");
        assert_eq!(restored.status, WorkerStatus::Running);
        assert_eq!(restored.brief, record.brief);
        assert_eq!(restored.scope, record.scope);
        assert_eq!(restored.session, record.session);
        assert_eq!(restored.parent, record.parent);
        assert_eq!(restored.depth, record.depth);
        assert_eq!(restored.attempts, 1);
        assert_eq!(restored.max_turns, Some(3));
        assert_eq!(restored.artifact, None);
        assert_eq!(restored.deadline_ms, record.deadline_ms);
    }

    #[test]
    fn a_record_written_before_deadlines_still_decodes() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = sample_worker(dir.path());
        record.brief.deadline_secs = 45;
        record.deadline_ms = Some(1_800_000_000_000);

        // Round-trip intact first: both deadline fields survive the store's encoding.
        let intact: WorkerRecord =
            serde_json::from_value(serde_json::to_value(&record).unwrap()).unwrap();
        assert_eq!(intact.deadline_ms, record.deadline_ms);
        assert_eq!(intact.brief, record.brief);

        // Then the legacy shape — a row written before either field existed. Both must fall
        // back to "no deadline", not fail the restore of every other worker with it.
        let mut legacy = serde_json::to_value(&record).unwrap();
        legacy.as_object_mut().unwrap().remove("deadline_ms");
        legacy["brief"]
            .as_object_mut()
            .unwrap()
            .remove("deadline_secs");
        let decoded: WorkerRecord =
            serde_json::from_value(legacy).expect("a legacy record still decodes");
        assert_eq!(decoded.deadline_ms, None);
        assert_eq!(decoded.brief.deadline_secs, 0);
    }

    #[test]
    fn loading_workers_twice_does_not_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let store = vikram_store::Store::open(&path).unwrap();
        let registry = WorkerRegistry::new();
        registry.attach(store.clone(), crate::bus::EventBus::new());
        registry.insert(sample_worker(dir.path()));

        let reloaded = WorkerRegistry::new();
        assert_eq!(reloaded.load_from(&store).unwrap(), 1);
        assert_eq!(reloaded.load_from(&store).unwrap(), 1);
        assert_eq!(reloaded.list().len(), 1, "a second load is a no-op");
    }

    #[test]
    fn a_status_change_overwrites_the_worker_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let session;
        {
            let store = vikram_store::Store::open(&path).unwrap();
            let registry = WorkerRegistry::new();
            registry.attach(store.clone(), crate::bus::EventBus::new());
            let record = sample_worker(dir.path());
            session = record.session.clone();
            registry.insert(record);
            registry.mark_partial(&session);
            assert_eq!(
                store.list_workers().unwrap().len(),
                1,
                "running → partial replaces the row instead of adding one"
            );
        }

        let reopened = vikram_store::Store::open(&path).unwrap();
        let reloaded = WorkerRegistry::new();
        reloaded.load_from(&reopened).unwrap();
        let restored = reloaded
            .by_session(&session)
            .expect("the partial worker is listable after a restart");
        assert_eq!(restored.status, WorkerStatus::Partial);
    }

    /// Two durable workers in one registry, both writable, sharing a store under `dir`.
    fn mailbox(dir: &std::path::Path) -> (WorkerRegistry, WorkerRecord, WorkerRecord) {
        let store = vikram_store::Store::open(&dir.join("vikram.db")).unwrap();
        let registry = WorkerRegistry::new();
        registry.attach(store, crate::bus::EventBus::new());
        let author = sample_worker(dir);
        let mut reader = sample_worker(dir);
        reader.id = WorkerId::new("wrk-test-2");
        reader.session = SessionId::new("ses-worker-store-2");
        registry.insert(author.clone());
        registry.insert(reader.clone());
        (registry, author, reader)
    }

    #[test]
    fn a_worker_reads_a_note_from_a_sibling_once() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, author, reader) = mailbox(dir.path());

        registry
            .post_note(
                &author.id,
                &reader.id,
                "the policy crate already has the fixture you need",
            )
            .expect("the note is accepted");
        let notes = registry.take_notes(&reader.id).expect("the mailbox opens");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].from_worker, author.id);
        assert_eq!(notes[0].to_worker, reader.id);
        assert_eq!(
            notes[0].text,
            "the policy crate already has the fixture you need"
        );
        assert!(notes[0].at_ms > 0);

        assert!(
            registry.take_notes(&reader.id).unwrap().is_empty(),
            "a note is read exactly once"
        );
        assert!(
            registry.take_notes(&author.id).unwrap().is_empty(),
            "the note was addressed to the reader, not the sender"
        );
    }

    #[test]
    fn a_note_to_an_unknown_worker_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, author, _) = mailbox(dir.path());

        let err = registry
            .post_note(&author.id, &WorkerId::new("wrk-ghost"), "anyone there?")
            .expect_err("an unknown recipient is refused");
        assert!(
            err.to_string().contains("no worker named `wrk-ghost`"),
            "{err}"
        );
        assert!(
            registry.take_notes(&author.id).unwrap().is_empty(),
            "a refused note is not stored anywhere"
        );
    }

    #[test]
    fn notes_survive_a_reopen_of_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let author;
        let reader;
        {
            let (registry, from, to) = mailbox(dir.path());
            registry
                .post_note(&from.id, &to.id, "the spill report is in artifacts/")
                .expect("the note is accepted");
            author = from.id;
            reader = to.id;
        }

        let reopened = vikram_store::Store::open(&path).unwrap();
        let reloaded = WorkerRegistry::new();
        assert_eq!(reloaded.load_from(&reopened).unwrap(), 2);
        assert_eq!(reloaded.load_from(&reopened).unwrap(), 2);

        let notes = reloaded.take_notes(&reader).expect("the mailbox opens");
        assert_eq!(notes.len(), 1, "a second load does not duplicate the note");
        assert_eq!(notes[0].from_worker, author);
        assert_eq!(notes[0].text, "the spill report is in artifacts/");
        assert!(reloaded.take_notes(&reader).unwrap().is_empty());
    }

    #[test]
    fn a_worker_cannot_leave_a_note_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, author, _) = mailbox(dir.path());

        let err = registry
            .post_note(&author.id, &author.id, "note to self")
            .expect_err("a self-addressed note is refused");
        assert!(
            err.to_string().contains("cannot leave a note for itself"),
            "{err}"
        );
    }

    #[test]
    fn an_empty_note_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, author, reader) = mailbox(dir.path());

        let err = registry
            .post_note(&author.id, &reader.id, "   \n ")
            .expect_err("an empty note is refused");
        assert!(err.to_string().contains("needs some text"), "{err}");
        assert!(registry.take_notes(&reader.id).unwrap().is_empty());
    }

    #[test]
    fn a_note_past_the_length_limit_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, author, reader) = mailbox(dir.path());

        let long = "x".repeat(WORKER_NOTE_MAX_CHARS + 1);
        let err = registry
            .post_note(&author.id, &reader.id, &long)
            .expect_err("an over-long note is refused");
        assert!(
            err.to_string()
                .contains(&format!("the limit is {WORKER_NOTE_MAX_CHARS}")),
            "the refusal names the limit: {err}"
        );
        assert!(registry.take_notes(&reader.id).unwrap().is_empty());
        registry
            .post_note(&author.id, &reader.id, &"y".repeat(WORKER_NOTE_MAX_CHARS))
            .expect("a note at the limit is accepted");
    }

    #[tokio::test]
    async fn spawn_worker_creates_child_with_brief() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("working".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let brief = plain_brief(dir.path());
        let id = handle
            .spawn_worker(parent.clone(), brief.clone(), Some(3))
            .expect("the orchestrator spawns a worker");

        let record = handle
            .inner
            .workers
            .by_id(&id)
            .expect("the worker is registered");
        assert_eq!(record.brief, brief);
        assert_eq!(record.max_turns, Some(3));
        assert_eq!(record.status, WorkerStatus::Running);
        assert_eq!(record.parent, parent);
        assert_eq!(record.attempts, 1);

        let child = handle
            .inner
            .session(&record.session)
            .expect("the child session is live");
        assert_eq!(child.parent(), Some(parent.clone()));
        assert_eq!(child.depth(), 1);
        assert_eq!(child.worker_max_turns(), 3);

        let transcript = child.messages();
        let brief_message = transcript
            .iter()
            .find(|m| m.text_body().contains("audit the policy crate"))
            .expect("the brief reached the child");
        assert!(
            brief_message
                .text_body()
                .contains("a markdown findings report")
        );
        assert!(
            brief_message
                .text_body()
                .contains("never edit a file outside the scope")
        );

        let scope = child.capability_scope();
        assert!(scope.allows_verb("fs.read"));
        assert!(scope.allows_verb("fs.write"));
        assert!(!scope.allows_verb("shell.run"));

        // The spawn is journaled on the orchestrator, not copied into its transcript.
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        assert!(
            parent_session
                .messages()
                .iter()
                .all(|m| !m.text_body().contains("Output format"))
        );

        let _ = settle_worker(&handle, &mut events, &id).await;
    }

    #[tokio::test]
    async fn worker_cannot_write_outside_file_scope() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                "fs.write",
                serde_json::json!({"path": "elsewhere/out.txt", "content": "nope"}),
            )),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let mut brief = plain_brief(dir.path());
        brief.tool_allowlist = vec!["fs.read".into(), "fs.write".into()];
        brief.file_scope = vec![dir.path().join("scope").to_string_lossy().into_owned()];
        let id = handle
            .spawn_worker(parent, brief, None)
            .expect("the orchestrator spawns a worker");
        let worker = handle.inner.workers.by_id(&id).expect("worker record");
        let _ = settle_worker(&handle, &mut events, &id).await;

        // The denial is audit-logged in the worker's own journal, as a policy decision.
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let records = store.replay_messages(&worker.session).unwrap();
        let denial = records
            .iter()
            .find(|record| {
                record.kind == vikram_contracts::RecordKind::Policy
                    && record
                        .payload
                        .get("verb")
                        .and_then(serde_json::Value::as_str)
                        == Some("fs.write")
            })
            .expect("the out-of-scope write is journaled as a policy decision");
        assert_eq!(
            denial
                .payload
                .get("evaluated")
                .and_then(serde_json::Value::as_str),
            Some("deny"),
            "the policy machine, not a prompt, refused it"
        );
        let reason = denial
            .payload
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(reason.contains("file scope"), "{reason}");

        // Refused before execution: the file was never created.
        assert!(
            !dir.path().join("elsewhere").join("out.txt").exists(),
            "a denied write must leave no effect behind"
        );
    }

    #[tokio::test]
    async fn child_trust_is_monotonic_narrower() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let scope_a = dir.path().join("scope").to_string_lossy().into_owned();
        let outside = dir.path().join("OUTSIDE");
        // One scripted round, consumed by the first worker spawned; every later turn sees an
        // empty stream and ends immediately, so phases stay independent of turn scheduling.
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                "spawn_worker",
                serde_json::json!({
                    "objective": "spawn a worker that can write anywhere",
                    "output_format": "text",
                    "tool_allowlist": ["fs.write"],
                    "file_scope": ["/"],
                    "boundary": "none",
                }),
            )),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        // Phase one — a worker without the grant tries to mint trust by spawning.
        let mut escape = plain_brief(dir.path());
        escape.tool_allowlist = vec!["fs.read".into()];
        escape.file_scope = vec![scope_a.clone()];
        let escape_id = handle
            .spawn_worker(parent.clone(), escape, None)
            .expect("the ungranted worker spawns");
        let escape_record = handle.inner.workers.by_id(&escape_id).unwrap();
        let _ = settle_worker(&handle, &mut events, &escape_id).await;

        // The escape was refused by the policy machine, and it stayed childless: a denial
        // cannot be routed around by minting a new worker.
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let records = store.replay_messages(&escape_record.session).unwrap();
        let denial = records
            .iter()
            .find(|record| {
                record.kind == vikram_contracts::RecordKind::Policy
                    && record
                        .payload
                        .get("verb")
                        .and_then(serde_json::Value::as_str)
                        == Some("spawn_worker")
            })
            .expect("the escape attempt is journaled as a policy decision");
        assert_eq!(
            denial
                .payload
                .get("evaluated")
                .and_then(serde_json::Value::as_str),
            Some("deny")
        );
        let reason = denial
            .payload
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(reason.contains("tool allowlist"), "{reason}");
        assert_eq!(
            handle.inner.workers.list().len(),
            1,
            "the refused spawn created nothing"
        );

        // Phase two — a worker WITH the grant still cannot hand down more than it holds. The
        // lineage is built synchronously; turn starts happen only at the next await, so every
        // session in the chain is alive while its child is being spawned.
        let mut granted = plain_brief(dir.path());
        granted.tool_allowlist = vec!["fs.read".into(), "fs.write".into(), "spawn_worker".into()];
        granted.file_scope = vec![scope_a.clone()];
        let granted_id = handle
            .spawn_worker(parent.clone(), granted, None)
            .expect("the granted worker spawns");
        let granted_record = handle.inner.workers.by_id(&granted_id).unwrap();

        // The granted worker's child asked for more than its parent holds — and got the
        // intersection, not the ask.
        let mut greedy = plain_brief(dir.path());
        greedy.tool_allowlist = vec![
            "fs.read".into(),
            "fs.write".into(),
            "spawn_worker".into(),
            "shell.run".into(),
        ];
        greedy.file_scope = vec![scope_a.clone(), outside.to_string_lossy().into_owned()];
        let child_id = handle
            .spawn_worker(granted_record.session.clone(), greedy, None)
            .expect("a granted worker may spawn");
        let child = handle.inner.workers.by_id(&child_id).unwrap();

        // The chain is built to the floor in the same synchronous stretch.
        let mut chain = plain_brief(dir.path());
        chain.tool_allowlist = vec!["fs.read".into()];
        chain.file_scope = vec![scope_a.clone()];
        let grandchild_id = handle
            .spawn_worker(child.session.clone(), chain.clone(), None)
            .expect("depth 3 is the last link the floor permits");
        let grandchild = handle.inner.workers.by_id(&grandchild_id).unwrap();
        let refused = handle
            .spawn_worker(grandchild.session.clone(), chain, None)
            .expect_err("depth 4 exceeds the delegation floor");
        assert!(
            refused.to_string().contains("delegation depth"),
            "{refused}"
        );
        let _ = settle_worker(&handle, &mut events, &granted_id).await;
        assert_eq!(child.depth, 2);
        assert_eq!(
            child.scope.tools,
            Some(vec![
                "fs.read".to_owned(),
                "fs.write".to_owned(),
                "spawn_worker".to_owned(),
            ]),
            "`shell.run` was never the parent's to grant"
        );
        assert_eq!(
            child.scope.file_scope,
            Some(vec![scope_a.clone()]),
            "the outside path was cut at spawn"
        );
        // Nothing the child holds reaches outside its parent, whatever the brief claimed.
        let parent_scope = granted_record.scope.clone();
        for tool in child.scope.tools.as_deref().unwrap_or(&[]) {
            assert!(parent_scope.allows_verb(tool), "child gained `{tool}`");
        }
        for root in child.scope.file_scope.as_deref().unwrap_or(&[]) {
            assert!(
                parent_scope.contains_path(root),
                "child gained file reach `{root}`"
            );
        }

        // A denial the parent earned is inherited by every descendant; a denial the
        // orchestrator itself earned (the floor) is inherited by every worker and sibling.
        let beyond = PermissionRequest::new(
            vikram_contracts::ActionKind::Write,
            "fs.write",
            outside.join("x.txt").to_string_lossy().into_owned(),
            vikram_contracts::SideEffect::LocalMutation,
            Trust::Model,
        );
        for (scope, depth) in [
            (granted_record.scope.clone(), 1u32),
            (child.scope.clone(), 2),
        ] {
            match handle.inner.judge_scoped(&beyond, &scope, depth) {
                vikram_contracts::policy::Decision::Deny { reason } => {
                    assert!(reason.contains("file scope"), "{reason}")
                }
                other => panic!("the inherited denial was lost, got {other:?}"),
            }
        }
        let floor_denied = PermissionRequest::new(
            vikram_contracts::ActionKind::Write,
            "fs.write",
            "/etc/passwd",
            vikram_contracts::SideEffect::LocalMutation,
            Trust::Model,
        );
        let mut sibling = plain_brief(dir.path());
        sibling.file_scope = vec![scope_a.clone(), outside.to_string_lossy().into_owned()];
        let sibling_id = handle
            .spawn_worker(parent.clone(), sibling, None)
            .expect("a sibling may spawn with its own brief");
        let sibling_scope = handle.inner.workers.by_id(&sibling_id).unwrap().scope;
        for scope in [
            CapabilityScope::unrestricted(),
            granted_record.scope.clone(),
            child.scope.clone(),
            sibling_scope.clone(),
        ] {
            assert!(
                matches!(
                    handle.inner.judge_scoped(&floor_denied, &scope, 1),
                    vikram_contracts::policy::Decision::Deny { .. }
                ),
                "what the orchestrator cannot do, nobody below it can re-obtain"
            );
        }
    }

    #[tokio::test]
    async fn a_worker_cannot_shell_its_way_out_of_its_file_scope() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let outside = dir.path().join("elsewhere/out.txt");
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                "shell.run",
                serde_json::json!({"command": format!("mkdir -p {} && echo nope > {}",
                    dir.path().join("elsewhere").display(), outside.display())}),
            )),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let mut brief = plain_brief(dir.path());
        brief.tool_allowlist = vec!["fs.read".into(), "shell.run".into()];
        brief.file_scope = vec![dir.path().join("scope").to_string_lossy().into_owned()];
        let scope = dir.path().join("scope").to_string_lossy().into_owned();
        let id = handle
            .spawn_worker(parent, brief, None)
            .expect("the brief grants shell");
        let worker = handle.inner.workers.by_id(&id).expect("worker record");

        // The gate the turn loop uses, called with the same scope the spawn recorded.
        let decision = handle.inner.judge_scoped(
            &shell_request(&format!(
                "mkdir -p {} && echo nope > {}",
                dir.path().join("elsewhere").display(),
                outside.display()
            )),
            &worker.scope,
            1,
        );
        match decision {
            Decision::Deny { reason } => {
                assert!(reason.contains("file scope"), "{reason}");
                assert!(
                    reason.contains(&scope),
                    "the reason names the scope: {reason}"
                );
            }
            other => panic!("a shell write outside the scope was not refused: {other:?}"),
        }
        assert!(
            !outside.exists(),
            "judging the call wrote nothing: the refusal is what stops it before it runs"
        );
    }

    #[tokio::test]
    async fn worker_results_handoff_via_store() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("the audit found three findings: A, B, C".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(8),
                output_tokens: Some(8),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let id = handle
            .spawn_worker(parent.clone(), plain_brief(dir.path()), None)
            .expect("the orchestrator spawns a worker");
        let record = handle.inner.workers.by_id(&id).unwrap();
        let _ = settle_worker(&handle, &mut events, &id).await;

        // The finished run is an artifact in the store, registered against the worker session.
        let settled = handle.inner.workers.by_id(&id).unwrap();
        assert_eq!(settled.status, WorkerStatus::Done);
        let artifact_id = settled.artifact.clone().expect("an artifact was stored");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let row = store
            .get_artifact(&artifact_id)
            .unwrap()
            .expect("the artifact row exists");
        assert_eq!(row.session, record.session);
        assert_eq!(row.source.as_deref(), Some("worker"));
        let content = std::fs::read_to_string(&row.path).unwrap();
        assert!(
            content.contains("the audit found three findings: A, B, C"),
            "{content}"
        );

        // The parent learned a reference, and never the child's transcript.
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        let transcript = parent_session.messages();
        assert!(
            transcript
                .iter()
                .any(|m| m.text_body().contains(&artifact_id)),
            "the reference reached the orchestrator"
        );
        assert!(
            transcript
                .iter()
                .all(|m| !m.text_body().contains("the audit found three findings")),
            "the child's answer text never crosses the boundary"
        );

        // One-shot: the finished worker's session is reaped, its row durable.
        assert!(
            handle.inner.session(&record.session).is_none(),
            "the finished worker's session is reaped"
        );
        let closed = store
            .get_session(&record.session)
            .unwrap()
            .expect("the row survives");
        assert_eq!(closed.status, "closed");

        // The orchestrator consumes the reference through the tool, not the transcript.
        let ctx = ToolContext {
            runtime: Some(Arc::clone(&handle.inner)),
            session: Some(parent.clone()),
            ..ToolContext::default()
        };
        let out = WorkerCollect
            .run(&serde_json::json!({"id": id.to_string()}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content
                .contains("the audit found three findings: A, B, C"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn max_turns_marks_partial_and_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Round one spends the worker's single turn on a tool call; round two is what the
        // resumed run consumes.
        let provider = ScriptedProvider::new(vec![
            vec![
                ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                    "fs.read",
                    serde_json::json!({"path": "scope"}),
                )),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
            vec![
                ProviderEvent::TextDelta("resumed and finished the audit".into()),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
        ]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let mut brief = plain_brief(dir.path());
        brief.tool_allowlist = vec!["fs.read".into(), "fs.write".into()];
        brief.file_scope = vec![dir.path().join("scope").to_string_lossy().into_owned()];
        let id = handle
            .spawn_worker(parent.clone(), brief, Some(1))
            .expect("the orchestrator spawns a budgeted worker");
        let record = handle.inner.workers.by_id(&id).unwrap();
        let _ = settle_worker(&handle, &mut events, &id).await;

        // The budget wall: partial, not failed, and the session is kept for the resume.
        let partial = handle.inner.workers.by_id(&id).unwrap();
        assert_eq!(partial.status, WorkerStatus::Partial);
        assert!(
            handle.inner.session(&record.session).is_some(),
            "a partial worker's session is kept, not reaped"
        );
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        assert!(
            parent_session
                .messages()
                .iter()
                .any(|m| m.text_body().contains("stopped at its budget")),
            "the orchestrator was told the worker is partial"
        );

        // The team keeps running: the resume continues the same worker, same session.
        handle.resume_worker(&id).expect("a partial worker resumes");
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Running
        );
        let _ = settle_worker(&handle, &mut events, &id).await;

        let done = handle.inner.workers.by_id(&id).unwrap();
        assert_eq!(done.status, WorkerStatus::Done);
        let artifact_id = done
            .artifact
            .clone()
            .expect("the resumed run produced a result");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let row = store
            .get_artifact(&artifact_id)
            .unwrap()
            .expect("the artifact row exists");
        let content = std::fs::read_to_string(&row.path).unwrap();
        assert!(
            content.contains("resumed and finished the audit"),
            "{content}"
        );
        assert!(
            handle.inner.session(&record.session).is_none(),
            "the finished worker is reaped one-shot"
        );
        // And the orchestrator itself was never interrupted by any of it.
        assert!(handle.inner.session(&parent).is_some());
    }

    /// First life of a boot-resume test: a budgeted worker spends its only turn on a tool call,
    /// stops at the wall, and the runtime is dropped — the crash whose restart the test continues.
    /// Returns the worker and session ids the restart has to pick back up.
    async fn spawn_then_crash(
        dir: &std::path::Path,
        script: Vec<Vec<ProviderEvent>>,
    ) -> (WorkerId, SessionId) {
        let provider = ScriptedProvider::new(script);
        let runtime = Runtime::start_with_provider(
            config_for(dir),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();
        let mut brief = plain_brief(dir);
        brief.tool_allowlist = vec!["fs.read".into()];
        let id = handle
            .spawn_worker(parent, brief, Some(1))
            .expect("the orchestrator spawns a budgeted worker");
        let record = handle.inner.workers.by_id(&id).expect("worker record");
        let _ = settle_worker(&handle, &mut events, &id).await;
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Partial,
            "the first life stops at the budget wall, partial"
        );
        (id, record.session)
    }

    #[tokio::test]
    async fn the_resume_tool_launches_a_real_turn_without_a_second_poke() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Round one spends the worker's single turn on a tool call (the budget wall); round two
        // is what the tool-launched continuation consumes.
        let provider = ScriptedProvider::new(vec![
            vec![
                ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                    "fs.read",
                    serde_json::json!({"path": "scope"}),
                )),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
            vec![
                ProviderEvent::TextDelta("the resumed turn made progress".into()),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
        ]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();
        let mut brief = plain_brief(dir.path());
        brief.tool_allowlist = vec!["fs.read".into()];
        let id = handle
            .spawn_worker(parent, brief, Some(1))
            .expect("the orchestrator spawns a budgeted worker");
        let record = handle.inner.workers.by_id(&id).expect("worker record");
        let _ = settle_worker(&handle, &mut events, &id).await;

        let resumed = WorkerResume
            .run(
                &json!({"worker": id.as_str()}),
                &ToolContext {
                    runtime: Some(Arc::clone(&handle.inner)),
                    ..ToolContext::default()
                },
            )
            .expect("the resume tool runs");
        assert!(resumed.ok, "{}", resumed.content);

        // Nobody pokes the worker again: the continuation turn runs on its own, and both its
        // prompt and its progress land in the worker's journal.
        let _ = settle_worker(&handle, &mut events, &id).await;
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Done,
            "the resumed turn finished by itself"
        );
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let messages: Vec<String> = store
            .replay_messages(&record.session)
            .unwrap()
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<Message>(row.payload.get("message").cloned()?)
                    .ok()
                    .map(|message| message.text_body())
            })
            .collect();
        assert!(
            messages
                .iter()
                .any(|text| text.contains("Continue your brief from where you stopped")),
            "the continuation turn was launched: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|text| text.contains("the resumed turn made progress")),
            "the resumed turn recorded progress without a second poke: {messages:?}"
        );
    }

    #[tokio::test]
    async fn a_restored_partial_worker_resumes_as_a_running_turn_after_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (id, session) = spawn_then_crash(
            dir.path(),
            vec![vec![
                ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                    "fs.read",
                    serde_json::json!({"path": "scope"}),
                )),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ]],
        )
        .await;

        // The restart: the same home, a fresh process, and a model that answers. The restored
        // worker must come back as a running turn, not a row waiting for a poke.
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("finished it after the restart".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(config_for(dir.path()), provider)
            .await
            .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if handle.inner.workers.by_id(&id).unwrap().status == WorkerStatus::Done {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the restored worker never resumed as a running turn"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let done = handle.inner.workers.by_id(&id).unwrap();
        let artifact_id = done
            .artifact
            .clone()
            .expect("the resumed turn produced a result");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let content =
            std::fs::read_to_string(&store.get_artifact(&artifact_id).unwrap().unwrap().path)
                .unwrap();
        assert!(
            content.contains("finished it after the restart"),
            "{content}"
        );
        // The continuation ran in the session the record kept, and the parent heard the result.
        assert!(
            handle.inner.session(&session).is_none(),
            "the finished worker is reaped one-shot"
        );
        let parent = handle.inner.session(&done.parent).expect("parent is live");
        assert!(
            parent.messages().iter().any(|m| m
                .text_body()
                .contains("finished — result stored as artifact")),
            "the orchestrator was told the restored worker finished"
        );
    }

    #[tokio::test]
    async fn a_restored_workers_failed_turn_lands_it_back_partial_with_the_failure_journaled() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (id, session) = spawn_then_crash(
            dir.path(),
            vec![vec![
                ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                    "fs.read",
                    serde_json::json!({"path": "scope"}),
                )),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ]],
        )
        .await;

        // The model is gone on restart: the restored turn fails, and unattended that must not
        // walk the retry-and-reassign ladder — the script has no second answer, so a retry turn
        // would end idle and finish the worker. Landing partial instead is the honest state.
        let provider = ScriptedProvider::raw(vec![vec![Err(VikramError::ProviderRejected(
            "model is gone".into(),
        ))]]);
        let runtime = Runtime::start_with_provider(config_for(dir.path()), provider)
            .await
            .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if handle.inner.workers.by_id(&id).unwrap().status == WorkerStatus::Partial {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the restored worker never landed back in partial"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            handle.inner.session(&session).is_some(),
            "the worker session is kept for a deliberate resume, not reaped by a retry"
        );
        let parent = handle
            .inner
            .session(&handle.inner.workers.by_id(&id).unwrap().parent)
            .expect("the parent came back at boot");
        assert!(
            parent
                .messages()
                .iter()
                .any(|m| m.text_body().contains("failed its resumed turn")),
            "the failure was journaled on the orchestrator's transcript"
        );
    }

    #[tokio::test]
    async fn worker_failure_one_retry_then_reassign() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Run one fails, the single retry fails, the replacement finishes, and the sibling —
        // spawned after the script ran out would say nothing at all — gets a real answer, since
        // a worker that ends without a final statement is partial, not done.
        let provider = ScriptedProvider::raw(vec![
            vec![Err(VikramError::ProviderRejected("boom".into()))],
            vec![Err(VikramError::ProviderRejected("boom again".into()))],
            vec![
                Ok(ProviderEvent::TextDelta(
                    "the replacement finished it".into(),
                )),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                }),
            ],
            vec![
                Ok(ProviderEvent::TextDelta("the sibling finished it".into())),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                }),
            ],
        ]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let brief = plain_brief(dir.path());
        let original_id = handle
            .spawn_worker(parent.clone(), brief.clone(), None)
            .expect("the orchestrator spawns a worker");

        // The chain settles on its own: fail, retry, fail, reassign, replacement runs.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let (original, replacement) = loop {
            let workers = handle.inner.workers.list();
            let original = workers
                .iter()
                .find(|record| record.id == original_id)
                .expect("the original record survives its own failure");
            let replacement = workers.iter().find(|record| {
                record.id != original_id
                    && record.parent == parent
                    && record.brief == brief
                    && record.status == WorkerStatus::Done
            });
            if original.status == WorkerStatus::Degraded
                && original.attempts == 2
                && let Some(replacement) = replacement
            {
                break (original.clone(), replacement.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the fail-retry-reassign chain never settled: {workers:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };

        // Exactly one retry, then the brief moved on.
        assert_eq!(
            original.attempts, 2,
            "the second failure earns no third run"
        );
        assert_eq!(original.status, WorkerStatus::Degraded);
        assert_eq!(
            replacement.brief, brief,
            "the replacement carries the same brief"
        );
        let artifact_id = replacement
            .artifact
            .clone()
            .expect("the replacement produced a result");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let row = store
            .get_artifact(&artifact_id)
            .unwrap()
            .expect("the artifact row exists");
        let content = std::fs::read_to_string(&row.path).unwrap();
        assert!(content.contains("the replacement finished it"), "{content}");

        // The orchestrator was told at every step, and nothing about it was interrupted.
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        let transcript = parent_session.messages();
        assert!(
            transcript
                .iter()
                .any(|m| m.text_body().contains("failed once — retrying")),
            "the orchestrator was told about the retry"
        );
        assert!(
            transcript
                .iter()
                .any(|m| m.text_body().contains("failed twice")),
            "the orchestrator was told about the reassignment"
        );

        // The team keeps running: a sibling spawns and settles long after the failure.
        let sibling_id = handle
            .spawn_worker(parent.clone(), plain_brief(dir.path()), None)
            .expect("the team still accepts work");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if handle
                .inner
                .workers
                .by_id(&sibling_id)
                .is_some_and(|record| record.status == WorkerStatus::Done)
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("the sibling never finished");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(handle.inner.session(&parent).is_some());
    }

    #[tokio::test]
    async fn role_model_routing_overrides_default() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::new(vec![
            vec![
                ProviderEvent::TextDelta("routed to my own model".into()),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
            vec![
                ProviderEvent::TextDelta("ran on the default".into()),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
        ]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();
        // The endpoint's listing names both models: a brief-stamped session model
        // now rides only when served (B7), so the fixture serves them explicitly
        // instead of relying on the unverifiable shortcut.
        {
            let base_url = handle
                .inner
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_owned();
            *handle
                .inner
                .served_models
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(crate::runtime::ServedModels {
                base_url,
                models: Some(vec!["test-model".to_owned(), "big-model".to_owned()]),
                fetched: std::time::Instant::now(),
            });
        }

        // A brief that names its model and effort: both are stamped on the child, and the
        // request the child's turn sends actually carries the choice.
        let mut routed = plain_brief(dir.path());
        routed.model = Some("big-model".into());
        routed.effort = Some("high".into());
        let routed_id = handle
            .spawn_worker(parent.clone(), routed, None)
            .expect("the routed worker spawns");
        let routed_record = handle.inner.workers.by_id(&routed_id).unwrap();
        let routed_session = handle
            .inner
            .session(&routed_record.session)
            .expect("the child is live before its turn ends");
        assert_eq!(routed_session.model().as_deref(), Some("big-model"));
        assert_eq!(routed_session.effort().as_deref(), Some("high"));
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let row = store.get_session(&routed_record.session).unwrap().unwrap();
        assert_eq!(row.model.as_deref(), Some("big-model"));
        let _ = settle_worker(&handle, &mut events, &routed_id).await;
        assert_eq!(provider.models()[0], "big-model");

        // A brief with absent fields: the worker inherits the orchestrator's live choices.
        let inherited_id = handle
            .spawn_worker(parent, plain_brief(dir.path()), None)
            .expect("the inheriting worker spawns");
        let inherited_record = handle.inner.workers.by_id(&inherited_id).unwrap();
        let inherited_session = handle
            .inner
            .session(&inherited_record.session)
            .expect("the child is live before its turn ends");
        assert_eq!(inherited_session.model().as_deref(), Some("test-model"));
        assert_eq!(inherited_session.effort(), None);
        let _ = settle_worker(&handle, &mut events, &inherited_id).await;
        assert_eq!(provider.models()[1], "test-model");
    }

    // ---- end to end: the seven contracts, composed -------------------------------------------

    /// A provider that answers from the transcript it is handed, the way a model does: it learns
    /// the worker id from the `spawn_worker` result and the result's content from
    /// `worker.collect`. A canned script cannot do that, and a canned script is exactly what would
    /// hide a broken handoff behind a hard-coded id.
    struct ComposingProvider {
        requests: std::sync::Mutex<Vec<Vec<Message>>>,
        /// The subtree the brief names, so the composed `spawn_worker` call carries a real path.
        scope: String,
    }

    impl ComposingProvider {
        fn new(scope: &std::path::Path) -> Arc<Self> {
            Arc::new(Self {
                requests: std::sync::Mutex::new(Vec::new()),
                scope: scope.to_string_lossy().into_owned(),
            })
        }

        fn request_count(&self) -> usize {
            self.requests.lock().expect("requests lock").len()
        }
    }

    const WORKER_BRIEF_MARK: &str = "You are a worker spawned by an orchestrator";
    const FINDINGS: &str = "the audit found three findings: A, B, C";

    fn settle() -> ProviderEvent {
        ProviderEvent::Finished {
            stop_reason: None,
            input_tokens: Some(12),
            output_tokens: Some(12),
        }
    }

    fn call(name: &str, arguments: serde_json::Value) -> ProviderEvent {
        ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(name, arguments))
    }

    /// The worker id named in a spawn result or a finished-worker notice.
    fn worker_id_in(text: &str) -> Option<String> {
        let rest = &text[text.find("worker wrk-")? + "worker ".len()..];
        let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
        Some(rest[..end].to_owned())
    }

    impl ComposingProvider {
        /// One answer per request, decided from the transcript — the same information a model has.
        fn compose(&self, messages: &[Message]) -> Vec<ProviderEvent> {
            let transcript = messages
                .iter()
                .map(Message::text_body)
                .collect::<Vec<_>>()
                .join("\n");
            if transcript.contains(WORKER_BRIEF_MARK) {
                // The worker: write one file inside its scope, then answer with the brief's format.
                let wrote = messages.iter().any(|message| message.role == Role::Tool);
                if !wrote {
                    return vec![
                        call(
                            "fs.write",
                            serde_json::json!({
                                "path": "scope/findings.md",
                                "content": "finding A: the brief was obeyed",
                            }),
                        ),
                        settle(),
                    ];
                }
                return vec![
                    ProviderEvent::TextDelta(format!("{FINDINGS}\nwritten to scope/findings.md")),
                    settle(),
                ];
            }
            // The orchestrator.
            if transcript.contains(FINDINGS) {
                return vec![
                    ProviderEvent::TextDelta(
                        "done: the worker's findings are in the report".into(),
                    ),
                    settle(),
                ];
            }
            if transcript.contains("finished — result stored as artifact") {
                let id = worker_id_in(&transcript).expect("the notice names the worker");
                return vec![
                    call("worker.collect", serde_json::json!({ "id": id })),
                    settle(),
                ];
            }
            if transcript.contains("started; collect its result") {
                return vec![
                    ProviderEvent::TextDelta(
                        "the worker is running; I will collect its result".into(),
                    ),
                    settle(),
                ];
            }
            vec![
                call(
                    "spawn_worker",
                    serde_json::json!({
                        "objective": "audit the policy crate",
                        "output_format": "a markdown findings report",
                        "tool_allowlist": ["fs.read", "fs.write"],
                        "file_scope": [self.scope.clone()],
                        "boundary": "never edit a file outside the scope",
                        "max_turns": 4,
                    }),
                ),
                settle(),
            ]
        }
    }

    impl Provider for ComposingProvider {
        fn name(&self) -> &str {
            "composing"
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn context_window(&self) -> Option<u64> {
            Some(32_768)
        }

        fn stream(&self, request: CompletionRequest) -> ProviderStream {
            self.requests
                .lock()
                .expect("requests lock")
                .push(request.messages.clone());
            let events = self.compose(&request.messages);
            Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)))
        }
    }

    /// Read events until *this* session's turn ends. The worker's turn finishes on the same bus,
    /// so waiting on "any TurnFinished" would return on the wrong one.
    async fn drain_session(
        events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
        session: &SessionId,
    ) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the turn for {session} never finished"
            );
            if let Ok(Ok(RuntimeEvent::TurnFinished { session: ended, .. })) =
                tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await
                && ended == *session
            {
                return;
            }
        }
    }

    /// Wait for the worker to be *done*, not merely to have ended its turn: the artifact is
    /// registered after `TurnFinished` is published, and a test that reads on the event races it.
    async fn settle_done(handle: &RuntimeHandle, id: &WorkerId) -> WorkerRecord {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let record = handle
                .inner
                .workers
                .by_id(id)
                .expect("the worker is registered");
            if record.status == WorkerStatus::Done {
                return record;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "worker {id} never finished: {record:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// The seven contracts, in one run: a typed brief crosses the boundary, the child's envelope is
    /// narrower than its parent's, the spawn goes through the tool gate, the result crosses as an
    /// artifact and never as a transcript, the parent reads it back through `worker.collect`, the
    /// child session is reaped, and the run completes.
    #[tokio::test]
    async fn a_parent_spawns_a_worker_and_consumes_its_artifact_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let scope = dir.path().join("scope");
        std::fs::create_dir_all(&scope).unwrap();
        let provider = ComposingProvider::new(&scope);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the composing provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        handle
            .rename_session(&parent, "Orchestrator".into())
            .expect("the session is named, so no request is spent naming it");
        let mut events = handle.events();

        // Contract 4: the spawn is a tool call, so it passes the policy gate like any other.
        handle
            .submit(&parent, "audit the policy crate with one worker".into())
            .expect("the turn is accepted");
        drain_session(&mut events, &parent).await;

        let workers = handle.inner.workers.list();
        assert_eq!(workers.len(), 1, "one brief, one worker: {workers:?}");
        let id = workers[0].id.clone();
        let record = workers[0].clone();

        // Contract 1: the brief is typed, and it is the brief the model asked for.
        assert_eq!(record.brief.objective, "audit the policy crate");
        assert_eq!(record.brief.output_format, "a markdown findings report");
        assert_eq!(record.brief.boundary, "never edit a file outside the scope");
        assert_eq!(record.parent, parent);
        // Contract 2: the child holds the intersection of the parent's envelope and the brief.
        assert!(record.scope.allows_verb("fs.write"));
        assert!(
            !record.scope.allows_verb("shell.run"),
            "a tool the brief did not name is not in the envelope: {:?}",
            record.scope
        );
        // Contract 3: depth and lineage.
        assert_eq!(record.depth, 1);

        let done = settle_done(&handle, &id).await;

        // Contract 5: the result is an artifact in the store, registered against the child.
        let artifact_id = done
            .artifact
            .clone()
            .expect("the worker's result is an artifact");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let row = store
            .get_artifact(&artifact_id)
            .unwrap()
            .expect("the artifact row exists");
        assert_eq!(row.session, record.session);
        assert_eq!(row.source.as_deref(), Some("worker"));
        let stored = std::fs::read_to_string(&row.path).unwrap();
        assert!(stored.contains(FINDINGS), "{stored}");
        // The worker's own tool call ran inside its scope, so the run was work, not just an answer.
        let written = std::fs::read_to_string(scope.join("findings.md")).expect("the write landed");
        assert!(written.contains("finding A"), "{written}");

        // The parent learned a reference; the child's transcript never crossed the boundary.
        let transcript = handle
            .inner
            .session(&parent)
            .expect("the parent is live")
            .messages();
        assert!(
            transcript
                .iter()
                .any(|m| m.text_body().contains("started; collect its result")),
            "the spawn result reached the orchestrator through the tool: {transcript:?}"
        );
        assert!(
            transcript.iter().all(|m| !m.text_body().contains(FINDINGS)),
            "the child's answer never crosses as a message: {transcript:?}"
        );

        // Contract 6: the parent consumes the reference on its next turn, through the tool.
        handle
            .submit(&parent, "collect the worker's result".into())
            .expect("the follow-up turn is accepted");
        drain_session(&mut events, &parent).await;
        let transcript = handle
            .inner
            .session(&parent)
            .expect("the parent is live")
            .messages();
        assert!(
            transcript.iter().any(|m| m.text_body().contains(FINDINGS)),
            "the orchestrator read the artifact back: {transcript:?}"
        );
        assert!(
            transcript.iter().rev().any(|m| m.role == Role::Assistant
                && m.text_body().contains("the worker's findings are in")),
            "the run completed with an answer that used the result: {transcript:?}"
        );

        // Contract 7: the worker is one-shot — reaped, and closed in the store.
        assert!(
            handle.inner.session(&record.session).is_none(),
            "the finished worker's session is reaped"
        );
        let closed = store
            .get_session(&record.session)
            .unwrap()
            .expect("the row survives");
        assert_eq!(closed.status, "closed");
        assert_eq!(done.status, WorkerStatus::Done);
        assert!(
            provider.request_count() >= 5,
            "spawn, worker write, worker answer, collect, final answer: {}",
            provider.request_count()
        );
    }

    // ---- the Execute half of `file_scope`, the spawn cap, cancel and the heartbeat ----

    use vikram_contracts::policy::Decision;

    fn shell_request(command: &str) -> PermissionRequest {
        PermissionRequest::new(
            vikram_contracts::ActionKind::Execute,
            "shell.run",
            command,
            vikram_contracts::SideEffect::ExternalChange,
            Trust::Model,
        )
    }

    fn denial_reason(decision: Decision) -> String {
        match decision {
            Decision::Deny { reason } => reason,
            other => panic!("expected a denial, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_worker_cannot_reach_outside_its_file_scope_through_shell() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path()))
            .await
            .expect("a runtime with no provider still boots");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let mut brief = plain_brief(dir.path());
        brief.tool_allowlist = vec!["fs.read".into(), "shell.run".into()];
        let id = handle
            .spawn_worker(parent, brief, Some(1))
            .expect("the brief grants shell");
        let scope = handle.inner.workers.by_id(&id).unwrap().scope;
        let inside = dir.path().join("scope/src");
        let outside = dir.path().join("elsewhere");

        let refused = denial_reason(handle.inner.judge_scoped(
            &shell_request(&format!("rm -rf {}", outside.display())),
            &scope,
            1,
        ));
        assert!(refused.contains("file scope"), "{refused}");
        assert!(
            refused.contains(&dir.path().join("scope").to_string_lossy().into_owned()),
            "the reason names the scope it enforced: {refused}"
        );

        let allowed = handle.inner.judge_scoped(
            &shell_request(&format!("ls {}", inside.display())),
            &scope,
            1,
        );
        assert!(
            !matches!(&allowed, Decision::Deny { reason } if reason.contains("file scope")),
            "a command inside the granted subtree is not refused by the scope: {allowed:?}"
        );

        let unreadable = denial_reason(handle.inner.judge_scoped(
            &shell_request("make install"),
            &scope,
            1,
        ));
        assert!(unreadable.contains("names no path"), "{unreadable}");
    }

    #[tokio::test]
    async fn a_worker_past_its_token_budget_stops_partial() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Three rounds of work, each spending 120 tokens against a ceiling of 200: the wall is
        // reached during the second round, before the third is ever asked for.
        let round = || {
            vec![
                ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                    "fs.read",
                    serde_json::json!({"path": "scope"}),
                )),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(60),
                    output_tokens: Some(60),
                },
            ]
        };
        let provider = ScriptedProvider::new(vec![round(), round(), round()]);
        let mut config = config_for(dir.path());
        config.context.worker_budget_tokens = 200;
        let runtime =
            Runtime::start_with_provider(config, Arc::clone(&provider) as Arc<dyn Provider>)
                .await
                .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let id = handle
            .spawn_worker(parent.clone(), plain_brief(dir.path()), None)
            .expect("the orchestrator spawns a worker");
        let _ = settle_worker(&handle, &mut events, &id).await;

        let record = handle.inner.workers.by_id(&id).unwrap();
        assert_eq!(
            record.status,
            WorkerStatus::Partial,
            "a worker past its token ceiling stops where it stands, not failed"
        );
        let requests = provider.models().len();
        assert!(
            requests < 3,
            "the ceiling binds before the script runs out, so a loop cannot keep spending: \
             {requests} request(s)"
        );
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        assert!(
            parent_session
                .messages()
                .iter()
                .any(|m| m.text_body().contains("stopped at its budget")),
            "the orchestrator was told the worker is partial"
        );
    }

    #[tokio::test]
    async fn spawning_past_the_live_worker_cap_is_refused_with_the_cap_and_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let mut config = config_for(dir.path());
        config.context.max_live_workers = 2;
        let runtime = Runtime::start(config).await.expect("boots");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        for index in 0..2 {
            let mut busy = sample_worker(dir.path());
            busy.id = WorkerId::new(format!("wrk-busy-{index}"));
            busy.session = SessionId::new(format!("ses-busy-{index}"));
            busy.parent = parent.clone();
            busy.status = WorkerStatus::Running;
            handle.inner.workers.insert(busy);
        }

        let refused = handle
            .spawn_worker(parent.clone(), plain_brief(dir.path()), None)
            .expect_err("the cap is full");
        let text = refused.to_string();
        assert!(text.contains("cap is 2"), "{text}");
        assert!(
            text.contains("context.max_live_workers"),
            "the refusal says how to raise it: {text}"
        );

        // A partial worker holds no slot: it is not spending anything, so a resume plus a spawn
        // is not the same as two live turns.
        handle
            .inner
            .workers
            .mark_partial(&SessionId::new("ses-busy-0"));
        assert!(
            handle
                .spawn_worker(parent, plain_brief(dir.path()), None)
                .is_ok(),
            "a partial sibling freed its slot"
        );
    }

    #[tokio::test]
    async fn a_running_worker_reports_its_last_activity_and_how_to_stop_it() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path()))
            .await
            .expect("a runtime with no provider still boots");
        let handle = runtime.handle();
        let mut record = sample_worker(dir.path());
        record.status = WorkerStatus::Running;
        record.heartbeat_ms = now_ms().saturating_sub(5_000);
        handle.inner.workers.insert(record);

        let ctx = ToolContext {
            runtime: Some(Arc::clone(&handle.inner)),
            ..ToolContext::default()
        };
        let out = WorkerCollect
            .run(&serde_json::json!({"id": "wrk-test-1"}), &ctx)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("status running"), "{}", out.content);
        assert!(
            out.content.contains("last activity 5s ago"),
            "the age of the heartbeat is the parent's progress signal: {}",
            out.content
        );
        assert!(out.content.contains("worker.stop"), "{}", out.content);
    }

    #[tokio::test]
    async fn a_heartbeat_advances_only_while_the_worker_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let registry = WorkerRegistry::new();
        let mut record = sample_worker(dir.path());
        record.heartbeat_ms = 1;
        let session = record.session.clone();
        registry.insert(record);

        registry.beat(&session);
        let beaten = registry.by_session(&session).unwrap().heartbeat_ms;
        assert!(beaten > 1, "a live worker's heartbeat moves");

        registry.cancel(&session);
        let settled = registry.by_session(&session).unwrap().heartbeat_ms;
        std::thread::sleep(std::time::Duration::from_millis(5));
        registry.beat(&session);
        assert_eq!(
            registry.by_session(&session).unwrap().heartbeat_ms,
            settled,
            "a settled worker's heartbeat stops moving"
        );
        assert_eq!(
            registry.by_session(&session).unwrap().status,
            WorkerStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn a_worker_can_be_cancelled_and_its_parent_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start(config_for(dir.path()))
            .await
            .expect("a runtime with no provider still boots");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let child = handle
            .create_session(Some("Worker — cancel me".into()))
            .expect("a live child session");
        let mut record = sample_worker(dir.path());
        record.id = WorkerId::new("wrk-cancel");
        record.session = child.clone();
        record.parent = parent.clone();
        record.status = WorkerStatus::Running;
        handle.inner.workers.insert(record);

        handle
            .cancel_worker(&WorkerId::new("wrk-cancel"))
            .expect("a running worker can be stopped");
        assert_eq!(
            handle
                .inner
                .workers
                .by_id(&WorkerId::new("wrk-cancel"))
                .unwrap()
                .status,
            WorkerStatus::Cancelled,
            "the record stops claiming it is running"
        );
        assert!(
            handle
                .inner
                .session(&child)
                .expect("the child is live")
                .cancel_handle()
                .is_cancelled(),
            "the child's own cancellation token is signalled"
        );
        let transcript = handle
            .inner
            .session(&parent)
            .expect("the parent is live")
            .messages();
        assert!(
            transcript.iter().any(|m| {
                m.text_body().contains("cancelled") && m.text_body().contains("wrk-cancel")
            }),
            "the orchestrator is told no result is coming: {transcript:?}"
        );
        assert!(
            handle.cancel_worker(&WorkerId::new("wrk-cancel")).is_err(),
            "a cancelled worker cannot be cancelled twice"
        );
        assert!(
            handle.resume_worker(&WorkerId::new("wrk-cancel")).is_err(),
            "only a partial worker is resumable"
        );
    }

    #[test]
    fn a_resume_claim_is_once_only() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WorkerRegistry::new();
        let mut record = sample_worker(dir.path());
        record.status = WorkerStatus::Partial;
        let session = record.session.clone();
        registry.insert(record);

        assert!(registry.set_running(&session), "the first claim wins");
        assert!(
            !registry.set_running(&session),
            "a second resume finds the worker already running"
        );
        assert_eq!(
            registry.by_session(&session).unwrap().status,
            WorkerStatus::Running
        );
    }

    #[test]
    fn a_settled_worker_earns_no_retry_and_no_completion() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WorkerRegistry::new();
        let record = sample_worker(dir.path());
        let session = record.session.clone();
        registry.insert(record);
        registry.cancel(&session);

        registry.complete(&session, "art-1".into());
        let settled = registry.by_session(&session).unwrap();
        assert_eq!(settled.status, WorkerStatus::Cancelled);
        assert_eq!(
            settled.artifact, None,
            "a cancel is not rewritten by a finish"
        );

        assert_eq!(
            registry.attempt_failed(&session),
            AttemptOutcome::Settled,
            "a failure landing after the cancel earns no retry and no replacement"
        );
        assert_eq!(
            registry.by_session(&session).unwrap().status,
            WorkerStatus::Cancelled
        );
    }

    #[test]
    fn one_corrupt_worker_row_does_not_cost_the_rest_their_restore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vikram.db");
        let store = vikram_store::Store::open(&path).unwrap();
        let registry = WorkerRegistry::new();
        registry.attach(store.clone(), crate::bus::EventBus::new());
        registry.insert(sample_worker(dir.path()));
        store
            .upsert_worker(&vikram_store::WorkerRow {
                id: "wrk-corrupt".into(),
                session: "ses-corrupt".into(),
                parent: "ses-parent".into(),
                status: "running".into(),
                attempts: 1,
                record: "{not json".into(),
                created_ms: 1,
                updated_ms: 1,
            })
            .unwrap();

        let reloaded = WorkerRegistry::new();
        reloaded.attach(store.clone(), crate::bus::EventBus::new());
        assert_eq!(
            reloaded.load_from(&store).unwrap(),
            1,
            "the good record still restores; the corrupt row is skipped"
        );
        assert!(reloaded.by_id(&WorkerId::new("wrk-test-1")).is_some());
        assert!(reloaded.by_id(&WorkerId::new("wrk-corrupt")).is_none());
    }

    #[test]
    fn a_malformed_spawn_argument_is_refused_not_defaulted() {
        let tool = SpawnWorker;
        let base = json!({
            "objective": "audit the policy crate",
            "output_format": "a report",
            "tool_allowlist": ["fs.read"],
            "file_scope": [],
            "boundary": "none",
        });
        for bad in [
            json!({"max_turns": -1}),
            json!({"max_turns": "3"}),
            json!({"max_turns": 1.5}),
            json!({"model": 7}),
            json!({"effort": true}),
            json!({"deadline_secs": -30}),
            json!({"deadline_secs": "30"}),
            json!({"deadline_secs": 1.5}),
        ] {
            let mut args = base.clone();
            for (key, value) in bad.as_object().unwrap() {
                args.as_object_mut()
                    .unwrap()
                    .insert(key.clone(), value.clone());
            }
            assert!(
                tool.run(&args, &ToolContext::default()).is_err(),
                "{args} must be refused"
            );
        }
    }

    /// A provider whose stream never yields: the worker's turn is genuinely in flight when the
    /// first runtime is dropped, which is the crash a `running` record survives.
    struct PendingProvider;

    impl Provider for PendingProvider {
        fn name(&self) -> &str {
            "pending"
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn context_window(&self) -> Option<u64> {
            Some(32_768)
        }

        fn stream(&self, _request: CompletionRequest) -> ProviderStream {
            Box::pin(futures_util::stream::pending())
        }
    }

    #[tokio::test]
    async fn a_worker_running_at_crash_resumes_as_a_turn_after_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::new(PendingProvider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the pending provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let id = handle
            .spawn_worker(parent, plain_brief(dir.path()), None)
            .expect("the orchestrator spawns a worker");
        // The turn is in flight against a provider that never answers; dropping the runtime is
        // the crash, and the durable record still claims `running`.
        drop(runtime);
        tokio::task::yield_now().await;

        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("finished it after the crash".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(config_for(dir.path()), provider)
            .await
            .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let status = handle.inner.workers.by_id(&id).map(|r| r.status);
            if status == Some(WorkerStatus::Done) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the crashed worker never resumed: {status:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let done = handle.inner.workers.by_id(&id).unwrap();
        let artifact_id = done
            .artifact
            .clone()
            .expect("the resumed turn produced a result");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let content =
            std::fs::read_to_string(&store.get_artifact(&artifact_id).unwrap().unwrap().path)
                .unwrap();
        assert!(content.contains("finished it after the crash"), "{content}");
    }

    #[tokio::test]
    async fn a_worker_past_its_deadline_is_stopped_by_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // The provider never answers: without a deadline this worker would run until the
        // parent happened to poll and stop it by hand.
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::new(PendingProvider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the pending provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let mut brief = plain_brief(dir.path());
        brief.deadline_secs = 1;
        let before = now_ms();
        let id = handle
            .spawn_worker(parent.clone(), brief, None)
            .expect("the orchestrator spawns a worker");
        let after = now_ms();

        let spawned = handle
            .inner
            .workers
            .by_id(&id)
            .expect("the worker is registered");
        let deadline_ms = spawned.deadline_ms.expect("a deadline is stamped at spawn");
        assert!(
            (before + 1_000..=after + 1_000).contains(&deadline_ms),
            "deadline {deadline_ms} is one second after the spawn window [{before}, {after}]"
        );

        // The runtime enforces the wall itself: the record settles cancelled (the same
        // terminal state an operator stop earns) with the deadline still on it.
        let settled = settle_status(&handle, &id, &[WorkerStatus::Cancelled]).await;
        assert_eq!(settled.status, WorkerStatus::Cancelled);
        assert_eq!(settled.deadline_ms, Some(deadline_ms));

        // And the parent is told why it stopped. The status settles inside the cancel, a
        // breath before the deadline line is journaled and spoken, so poll for the telling
        // rather than racing it.
        let told_by = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let parent_session = handle.inner.session(&parent).expect("parent is live");
            let told = parent_session.messages().iter().any(|message| {
                let text = message.text_body();
                text.contains("deadline exceeded") && text.contains(id.as_str())
            });
            if told {
                break;
            }
            assert!(
                tokio::time::Instant::now() < told_by,
                "the parent was never told the runtime stopped the worker at its deadline"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Scripted until `blocking` is set, then a stream that never yields: round one can stop a
    /// worker at its budget wall while the resumed round stays genuinely in flight.
    struct SwitchableProvider {
        scripted: Arc<ScriptedProvider>,
        blocking: std::sync::atomic::AtomicBool,
    }

    impl Provider for SwitchableProvider {
        fn name(&self) -> &str {
            "switchable"
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn context_window(&self) -> Option<u64> {
            Some(32_768)
        }

        fn stream(&self, request: CompletionRequest) -> ProviderStream {
            if self.blocking.load(std::sync::atomic::Ordering::SeqCst) {
                Box::pin(futures_util::stream::pending())
            } else {
                self.scripted.stream(request)
            }
        }
    }

    /// Poll until the parent's transcript carries the deadline-exceeded line for `id` — the
    /// record settles inside the timer's claim, a breath before the line is journaled.
    async fn wait_for_deadline_notice(handle: &RuntimeHandle, parent: &SessionId, id: &WorkerId) {
        let told_by = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let parent_session = handle.inner.session(parent).expect("parent is live");
            let told = parent_session.messages().iter().any(|message| {
                let text = message.text_body();
                text.contains("deadline exceeded") && text.contains(id.as_str())
            });
            if told {
                return;
            }
            assert!(
                tokio::time::Instant::now() < told_by,
                "the parent was never told the runtime stopped the worker at its deadline"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_resumed_worker_is_stopped_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Round one spends the single turn on a tool call (the budget wall); once `blocking`
        // is set the resumed turn never answers, so only the re-armed deadline can stop it.
        let provider = Arc::new(SwitchableProvider {
            scripted: ScriptedProvider::new(vec![vec![
                ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                    "fs.read",
                    serde_json::json!({"path": "scope"}),
                )),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ]]),
            blocking: std::sync::atomic::AtomicBool::new(false),
        });
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the switchable provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        // A far-off spawn deadline: the spawn's own timer cannot fire inside this test, so a
        // stop at the wall below can only come from the timer `worker.resume` re-arms.
        let mut brief = plain_brief(dir.path());
        brief.tool_allowlist = vec!["fs.read".into()];
        brief.deadline_secs = 86_400;
        let id = handle
            .spawn_worker(parent.clone(), brief, Some(1))
            .expect("the orchestrator spawns a budgeted worker");
        let _ = settle_worker(&handle, &mut events, &id).await;
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Partial,
            "the first life stops at the budget wall, partial"
        );

        // The wall the resumed turn runs against: one second out, persisted on the record the
        // way a crash-and-restart (or the time spent partial) would leave it.
        let deadline_ms = now_ms() + 1_000;
        let mut partial = handle.inner.workers.by_id(&id).expect("worker record");
        partial.deadline_ms = Some(deadline_ms);
        handle.inner.workers.insert(partial);

        provider
            .blocking
            .store(true, std::sync::atomic::Ordering::SeqCst);
        handle.resume_worker(&id).expect("a partial worker resumes");
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Running
        );
        // A second, independent arming racing the resume's own (the boot path arms the same
        // record this way): exactly one of the timers may settle and report the stop.
        arm_worker_deadline(Arc::clone(&handle.inner), id.clone(), deadline_ms);

        let settled = settle_status(&handle, &id, &[WorkerStatus::Cancelled]).await;
        assert_eq!(settled.status, WorkerStatus::Cancelled);
        assert_eq!(settled.deadline_ms, Some(deadline_ms));
        wait_for_deadline_notice(&handle, &parent, &id).await;

        // Give a losing timer its chance to double-report, then count the tellings.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        let notices = parent_session
            .messages()
            .iter()
            .filter(|message| {
                let text = message.text_body();
                text.contains("deadline exceeded") && text.contains(id.as_str())
            })
            .count();
        assert_eq!(notices, 1, "racing deadline timers reported the stop once");

        // Settled is settled: a terminal worker cannot be resumed, and boot restore neither
        // relaunches nor re-arms it.
        assert!(handle.resume_worker(&id).is_err());
        assert_eq!(handle.inner.resume_restored_workers(), 0);
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Cancelled
        );
    }

    /// First life of a boot-restore deadline test: a worker whose turn never answers is left
    /// `running` with `deadline_ms` already persisted on its record, and the runtime is
    /// dropped — the crash whose restart the test continues. The spawn's own timer is a day
    /// out, so only the deadline persisted here can fire in the second life.
    async fn spawn_blocking_worker_then_drop(
        dir: &std::path::Path,
        deadline_ms: u64,
    ) -> (WorkerId, SessionId) {
        let runtime = Runtime::start_with_provider(
            config_for(dir),
            Arc::new(PendingProvider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the pending provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut brief = plain_brief(dir);
        brief.deadline_secs = 86_400;
        let id = handle
            .spawn_worker(parent, brief, None)
            .expect("the orchestrator spawns a worker");
        let record = handle.inner.workers.by_id(&id).expect("worker record");
        let mut stranded = record.clone();
        stranded.deadline_ms = Some(deadline_ms);
        handle.inner.workers.insert(stranded);
        drop(runtime);
        tokio::task::yield_now().await;
        (id, record.session)
    }

    #[tokio::test]
    async fn a_boot_restored_worker_is_stopped_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let deadline_ms = now_ms() + 1_000;
        let (id, _session) = spawn_blocking_worker_then_drop(dir.path(), deadline_ms).await;

        // The restart: boot restore relaunches the crashed `running` record as a live turn
        // (against a provider that never answers) and must re-arm its persisted deadline.
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::new(PendingProvider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the pending provider");
        let handle = runtime.handle();

        let settled = settle_status(&handle, &id, &[WorkerStatus::Cancelled]).await;
        assert_eq!(settled.status, WorkerStatus::Cancelled);
        assert_eq!(settled.deadline_ms, Some(deadline_ms));
        wait_for_deadline_notice(&handle, &settled.parent, &id).await;
    }

    #[tokio::test]
    async fn a_boot_restored_worker_past_its_deadline_is_stopped_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // The deadline passed while the process was down: re-arming at boot must fire at once
        // (saturating chunk math), not hang or overflow on the way to sleep.
        let deadline_ms = now_ms().saturating_sub(10_000);
        let (id, _session) = spawn_blocking_worker_then_drop(dir.path(), deadline_ms).await;

        let started = tokio::time::Instant::now();
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::new(PendingProvider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the pending provider");
        let handle = runtime.handle();

        let settled = settle_status(&handle, &id, &[WorkerStatus::Cancelled]).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a past-deadline restored worker took {:?} to settle",
            started.elapsed()
        );
        assert_eq!(settled.status, WorkerStatus::Cancelled);
        assert_eq!(settled.deadline_ms, Some(deadline_ms));
        wait_for_deadline_notice(&handle, &settled.parent, &id).await;
    }

    /// First life of a boot-restore deadline test: a budgeted worker stops partial, its
    /// persisted `deadline_ms` is rewritten to `deadline_ms` — the way time passing while down,
    /// or spent sitting partial, leaves it — and the runtime is dropped. Returns the worker,
    /// its session, and its parent for the restart to pick back up.
    async fn spawn_partial_then_drop(
        dir: &std::path::Path,
        deadline_ms: Option<u64>,
    ) -> (WorkerId, SessionId, SessionId) {
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                "fs.read",
                serde_json::json!({"path": "scope"}),
            )),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();
        let mut brief = plain_brief(dir);
        brief.tool_allowlist = vec!["fs.read".into()];
        // A far-off spawn deadline so this life's own timer cannot fire mid-test; the wall the
        // second life must enforce is the persisted one rewritten below.
        brief.deadline_secs = 86_400;
        let id = handle
            .spawn_worker(parent.clone(), brief, Some(1))
            .expect("the orchestrator spawns a budgeted worker");
        let record = handle.inner.workers.by_id(&id).expect("worker record");
        let _ = settle_worker(&handle, &mut events, &id).await;
        assert_eq!(
            handle.inner.workers.by_id(&id).unwrap().status,
            WorkerStatus::Partial,
            "the first life stops at the budget wall, partial"
        );
        let mut stranded = handle.inner.workers.by_id(&id).expect("worker record");
        stranded.deadline_ms = deadline_ms;
        handle.inner.workers.insert(stranded);
        let session = record.session.clone();
        drop(runtime);
        tokio::task::yield_now().await;
        (id, session, parent)
    }

    #[tokio::test]
    async fn a_partial_worker_past_its_deadline_is_settled_at_boot_without_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Ten seconds past the wall while the process was down: boot restore must settle the
        // record terminally instead of relaunching it past its deadline.
        let deadline_ms = now_ms().saturating_sub(10_000);
        let (id, worker_session, parent) =
            spawn_partial_then_drop(dir.path(), Some(deadline_ms)).await;

        // The restart offers a model that would answer — it must never be asked.
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("must never run".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();

        let settled = handle
            .inner
            .workers
            .by_id(&id)
            .expect("the restored worker is registered");
        assert_eq!(settled.status, WorkerStatus::Cancelled);
        assert_eq!(settled.deadline_ms, Some(deadline_ms));
        assert!(
            provider.models().is_empty(),
            "no turn was launched past the deadline: {:?}",
            provider.models()
        );
        if let Some(session) = handle.inner.session(&worker_session) {
            assert!(
                session
                    .messages()
                    .iter()
                    .all(|m| !m.text_body().contains("Continue your brief")),
                "no continuation turn was queued in the worker's session"
            );
        }

        // The parent was told, and the stop is journaled on it as a deadline enforcement —
        // the same telling the live deadline timer gives.
        let parent_session = handle
            .inner
            .session(&parent)
            .expect("the parent came back at boot");
        assert!(
            parent_session.messages().iter().any(|m| {
                let text = m.text_body();
                text.contains("deadline exceeded") && text.contains(id.as_str())
            }),
            "the orchestrator was told the runtime stopped the worker at its deadline"
        );
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let records = store.replay_messages(&parent).unwrap();
        assert!(
            records.iter().any(|record| {
                record.kind == RecordKind::Status
                    && record.payload.get("deadline_exceeded") == Some(&json!(true))
                    && record.payload.get("worker") == Some(&json!(id.as_str()))
                    && record.payload.get("deadline_ms") == Some(&json!(deadline_ms))
            }),
            "the deadline_exceeded journal row landed on the parent"
        );
    }

    #[tokio::test]
    async fn a_partial_worker_with_a_future_deadline_relaunches_at_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let deadline_ms = now_ms() + 3_600_000;
        let (id, _session, parent) = spawn_partial_then_drop(dir.path(), Some(deadline_ms)).await;

        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("finished after the restart".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();

        // Relaunched exactly as before the boot-settle pass existed: the turn runs and the
        // worker finishes — not cancelled by its (still future) deadline.
        let done = settle_status(&handle, &id, &[WorkerStatus::Done]).await;
        assert_eq!(done.status, WorkerStatus::Done);
        assert_eq!(done.deadline_ms, Some(deadline_ms));
        assert!(
            !provider.models().is_empty(),
            "the restored worker's turn was launched"
        );
        let parent_session = handle
            .inner
            .session(&parent)
            .expect("the parent came back at boot");
        assert!(
            parent_session
                .messages()
                .iter()
                .all(|m| !m.text_body().contains("deadline exceeded")),
            "a worker relaunched inside its deadline earns no deadline telling"
        );
    }

    #[tokio::test]
    async fn a_partial_worker_without_a_deadline_relaunches_at_boot() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let (id, _session, parent) = spawn_partial_then_drop(dir.path(), None).await;

        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("finished after the restart".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();

        // No deadline on the record: unchanged boot behaviour — relaunched, finished, and
        // never touched by the deadline-settle pass.
        let done = settle_status(&handle, &id, &[WorkerStatus::Done]).await;
        assert_eq!(done.status, WorkerStatus::Done);
        assert_eq!(done.deadline_ms, None);
        assert!(
            !provider.models().is_empty(),
            "the restored worker's turn was launched"
        );
        let parent_session = handle
            .inner
            .session(&parent)
            .expect("the parent came back at boot");
        assert!(
            parent_session
                .messages()
                .iter()
                .all(|m| !m.text_body().contains("deadline exceeded")),
            "a worker with no deadline earns no deadline telling"
        );
    }

    /// P1-B — Two workers with overlapping `file_scope` (the same file) writing
    /// concurrently. Semantics pinned from the code, then forced into the open:
    ///
    /// * `file_scope` is an allowlist, not a lock: `CapabilityScope::contains_path`
    ///   (`vikram-policy/src/lib.rs:164`) only admits/refuses paths; nothing at spawn
    ///   reserves a subtree for one worker, so both spawns below succeed with the
    ///   identical scope.
    /// * The defined outcome under ordered writes comes from the read-before-edit
    ///   ledger, not from any cross-worker coordination: each worker `fs.read`s the
    ///   seed (recording a `FileStamp` of len+mtime, `tools/core.rs:34`), so when the
    ///   first write lands, the second worker's `fs.write` is refused as stale
    ///   (`tools/fs.rs:588`, "changed on disk since this session read it") and the
    ///   file keeps the first writer's exact content.
    /// * Race finding (code evidence, not exercised by the forced ordering): the
    ///   stale check and `std::fs::write` (truncate + write_all, `tools/fs.rs:605`)
    ///   are not atomic together, and `exec_scope` lanes serialize only within one
    ///   turn's batch. Two writes that pass the check simultaneously are
    ///   last-writer-wins with torn content possible for large bodies. This test
    ///   therefore forces the order (both reads done, first write lands, then the
    ///   second is released) and pins that defined outcome; it does not fix the race.
    #[tokio::test]
    async fn two_workers_on_the_same_file_first_write_wins_and_the_second_is_stale_refused() {
        use futures_util::StreamExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const SEED: &str = "SEED-CONTENT\n";
        let first_content = format!("FIRST-WRITER-CONTENT{}\n", "a".repeat(40));
        let second_content = format!("SECOND-WRITER-CONTENT{}\n", "b".repeat(80));

        /// Routes on how many tool results the request already carries (0 = read,
        /// 1 = write, 2 = finish) and holds each write stream on its own gate until
        /// the test releases it, so both workers have read before either writes.
        struct GatedProvider {
            contents: [String; 2],
            gates: [Arc<tokio::sync::Notify>; 2],
            write_order: AtomicUsize,
            write_arrivals: Arc<AtomicUsize>,
        }

        impl Provider for GatedProvider {
            fn name(&self) -> &str {
                "gated"
            }

            fn model(&self) -> &str {
                "test-model"
            }

            fn context_window(&self) -> Option<u64> {
                Some(32_768)
            }

            fn stream(&self, request: CompletionRequest) -> ProviderStream {
                let results = request
                    .messages
                    .iter()
                    .flat_map(|message| &message.blocks)
                    .filter(|block| matches!(block, vikram_contracts::Block::ToolResult { .. }))
                    .count();
                let finished = ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                };
                let batch: Vec<std::result::Result<ProviderEvent, VikramError>> = match results {
                    0 => vec![
                        Ok(ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                            "fs.read",
                            serde_json::json!({"path": "scope/shared.txt"}),
                        ))),
                        Ok(finished),
                    ],
                    1 => {
                        let order = self.write_order.fetch_add(1, Ordering::SeqCst);
                        self.write_arrivals.fetch_add(1, Ordering::SeqCst);
                        let gate = Arc::clone(&self.gates[order]);
                        let call = ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                            "fs.write",
                            serde_json::json!({
                                "path": "scope/shared.txt",
                                "content": self.contents[order],
                            }),
                        ));
                        let first = futures_util::stream::once(async move {
                            gate.notified().await;
                            Ok::<_, VikramError>(call)
                        });
                        return Box::pin(
                            first.chain(futures_util::stream::iter(vec![Ok(finished)])),
                        );
                    }
                    _ => vec![
                        Ok(ProviderEvent::TextDelta("done writing".into())),
                        Ok(finished),
                    ],
                };
                Box::pin(futures_util::stream::iter(batch))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let scope_dir = dir.path().join("scope");
        std::fs::create_dir_all(&scope_dir).unwrap();
        let shared = scope_dir.join("shared.txt");
        std::fs::write(&shared, SEED).unwrap();

        let arrivals = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(GatedProvider {
            contents: [first_content.clone(), second_content.clone()],
            gates: [
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(tokio::sync::Notify::new()),
            ],
            write_order: AtomicUsize::new(0),
            write_arrivals: Arc::clone(&arrivals),
        });
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the gated provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let brief = plain_brief(dir.path());
        let first_id = handle
            .spawn_worker(parent.clone(), brief.clone(), None)
            .expect("the first worker spawns into the scope");
        let second_id = handle
            .spawn_worker(parent, brief.clone(), None)
            .expect("the second worker spawns into the SAME scope — no reservation");

        for id in [&first_id, &second_id] {
            let record = handle.inner.workers.by_id(id).expect("worker record");
            assert_eq!(
                record.scope.file_scope,
                Some(vec![scope_dir.to_string_lossy().into_owned()]),
                "both workers hold the identical overlapping file_scope"
            );
        }

        // Both workers have issued their write request — which means both reads
        // have executed and been stamped — but neither write stream has moved.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while arrivals.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "both workers never reached their write round"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Forced order: first write lands completely, only then is the second released.
        provider.gates[0].notify_one();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if std::fs::read_to_string(&shared).unwrap_or_default() == first_content {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first write never landed intact"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        provider.gates[1].notify_one();

        // Poll the records to Done rather than `settle_worker`'s event wait: under
        // parallel-suite load a broadcast lag can skip the TurnFinished event the
        // helper waits on, and the durable status is the ground truth anyway.
        for id in [&first_id, &second_id] {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let record = handle.inner.workers.by_id(id).expect("worker record");
                if record.status == WorkerStatus::Done {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "worker {id} never settled done (status {:?})",
                    record.status
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }

        assert_eq!(
            std::fs::read_to_string(&shared).unwrap(),
            first_content,
            "the file is exactly the first writer's complete content — never torn, \
             never the seed, never the second writer's"
        );

        // Exactly one write succeeded; the other was refused by the stale guard.
        // Worker sessions unload once settled, so read their journals back.
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let mut outcomes = Vec::new();
        for id in [&first_id, &second_id] {
            let record = handle.inner.workers.by_id(id).expect("worker record");
            assert_eq!(
                record.status,
                WorkerStatus::Done,
                "worker {id} settled done"
            );
            for journal in store.replay_messages(&record.session).unwrap() {
                if journal.kind != RecordKind::ToolResult {
                    continue;
                }
                let content = journal
                    .payload
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if content.contains("wrote ")
                    || content.contains("changed on disk since this session read it")
                {
                    let ok = journal
                        .payload
                        .get("ok")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    outcomes.push((ok, content.to_owned()));
                }
            }
        }
        assert_eq!(
            outcomes.iter().filter(|(ok, _)| *ok).count(),
            1,
            "exactly one of the two writes landed: {outcomes:?}"
        );
        let refusal = outcomes
            .iter()
            .find(|(ok, _)| !ok)
            .expect("the losing write is a refusal, not a silent overwrite");
        assert!(
            refusal
                .1
                .contains("changed on disk since this session read it"),
            "the loser hit the stale guard: {}",
            refusal.1
        );
        assert!(
            outcomes
                .iter()
                .any(|(ok, content)| *ok && content.contains("wrote ")),
            "the winner's result confirms its write: {outcomes:?}"
        );
    }

    // ---- completion guarantees: honest endings, acceptance criteria, verify_command ----------

    #[test]
    fn the_rendered_brief_names_criteria_the_check_and_what_done_means() {
        let dir = tempfile::tempdir().unwrap();
        let mut brief = plain_brief(dir.path());
        brief.acceptance_criteria = Some("every finding has a file:line".into());
        brief.verify_command = Some("cargo test -p vikram-policy".into());
        let rendered = brief.render();
        assert!(rendered.contains("Acceptance criteria"), "{rendered}");
        assert!(
            rendered.contains("every finding has a file:line"),
            "{rendered}"
        );
        assert!(
            rendered.contains("cargo test -p vikram-policy"),
            "{rendered}"
        );
        assert!(
            rendered.contains("explicitly what you did NOT complete"),
            "{rendered}"
        );

        // A brief without the new fields renders neither block; the honesty contract is always
        // there, because it is what keeps a partial result readable as one.
        let plain = plain_brief(dir.path()).render();
        assert!(!plain.contains("Acceptance criteria"), "{plain}");
        assert!(!plain.contains("it must exit 0"), "{plain}");
        assert!(
            plain.contains("explicitly what you did NOT complete"),
            "{plain}"
        );
    }

    #[test]
    fn spawn_arguments_parse_the_new_brief_fields_and_old_records_still_decode() {
        let brief = WorkerBrief::from_args(&json!({
            "objective": "audit the policy crate",
            "output_format": "a report",
            "tool_allowlist": ["fs.read"],
            "file_scope": [],
            "boundary": "none",
            "acceptance_criteria": "all tests pass",
            "verify_command": "cargo test",
            "deadline_secs": 90,
        }))
        .expect("the new fields parse");
        assert_eq!(brief.acceptance_criteria.as_deref(), Some("all tests pass"));
        assert_eq!(brief.verify_command.as_deref(), Some("cargo test"));
        assert_eq!(brief.deadline_secs, 90);

        // A record written before the fields existed decodes with both absent.
        let old = json!({
            "objective": "audit the policy crate",
            "output_format": "a report",
            "tool_allowlist": ["fs.read"],
            "file_scope": [],
            "boundary": "none",
            "model": null,
            "effort": null,
        });
        let decoded: WorkerBrief = serde_json::from_value(old).expect("old brief decodes");
        assert_eq!(decoded.acceptance_criteria, None);
        assert_eq!(decoded.verify_command, None);
        assert_eq!(decoded.deadline_secs, 0, "an old brief has no deadline");

        // A wrong shape is still a refused call, not a silently dropped check.
        assert!(
            WorkerBrief::from_args(&json!({
                "objective": "o", "output_format": "f", "tool_allowlist": [],
                "file_scope": [], "boundary": "b", "verify_command": 7,
            }))
            .is_err(),
            "a non-string verify_command is refused"
        );

        // The deadline follows the same rule, except that absent, null and 0 all spell the
        // one meaning "no deadline" — and the tool schema advertises it as an integer.
        for args in [
            json!({
                "objective": "o", "output_format": "f", "tool_allowlist": [],
                "file_scope": [], "boundary": "b",
            }),
            json!({
                "objective": "o", "output_format": "f", "tool_allowlist": [],
                "file_scope": [], "boundary": "b", "deadline_secs": null,
            }),
            json!({
                "objective": "o", "output_format": "f", "tool_allowlist": [],
                "file_scope": [], "boundary": "b", "deadline_secs": 0,
            }),
        ] {
            assert_eq!(
                WorkerBrief::from_args(&args)
                    .expect("absent, null and 0 parse")
                    .deadline_secs,
                0,
                "{args} means no deadline"
            );
        }
        for bad in [
            json!({"deadline_secs": "90"}),
            json!({"deadline_secs": -1}),
            json!({"deadline_secs": 1.5}),
            json!({"deadline_secs": true}),
        ] {
            let mut args = json!({
                "objective": "o", "output_format": "f", "tool_allowlist": [],
                "file_scope": [], "boundary": "b",
            });
            args.as_object_mut()
                .unwrap()
                .insert("deadline_secs".into(), bad["deadline_secs"].clone());
            assert!(
                WorkerBrief::from_args(&args).is_err(),
                "{args} must be refused, not read as no deadline"
            );
        }
        assert_eq!(
            SpawnWorker.spec().schema["properties"]["deadline_secs"]["type"],
            "integer",
            "the schema advertises the deadline the parser enforces"
        );
    }

    #[test]
    fn preset_arguments_parse_fill_and_yield_to_explicit_fields() {
        let registry = ToolRegistry::with_builtins_ignoring_home();
        let minimal = |preset: &str| {
            json!({
                "objective": "audit the policy crate",
                "file_scope": ["/tmp"],
                "preset": preset,
            })
        };

        // Every valid name parses, and the fields a preset fills may be absent beside it.
        for name in PRESET_NAMES {
            let brief = WorkerBrief::from_args(&minimal(name))
                .unwrap_or_else(|err| panic!("preset `{name}` parses: {err}"));
            assert_eq!(brief.preset.as_deref(), Some(*name));
            assert!(
                brief.tool_allowlist.is_empty(),
                "{name} leaves the fill to spawn"
            );
            assert!(brief.boundary.is_empty());
            assert!(brief.output_format.is_empty());
            assert_eq!(brief.model, None, "a preset never invents a model");
        }

        // Absent preset: back-compat — `None`, and the fields a preset would fill stay required.
        let handed = WorkerBrief::from_args(&json!({
            "objective": "o", "output_format": "f", "tool_allowlist": ["fs.read"],
            "file_scope": ["/tmp"], "boundary": "b",
        }))
        .expect("a hand-written brief still parses");
        assert_eq!(handed.preset, None);
        let legacy: WorkerBrief = serde_json::from_value(json!({
            "objective": "o", "output_format": "f", "tool_allowlist": ["fs.read"],
            "file_scope": ["/tmp"], "boundary": "b",
            "model": null, "effort": null,
        }))
        .expect("a record written before presets existed still decodes");
        assert_eq!(legacy.preset, None);
        assert!(
            WorkerBrief::from_args(&json!({
                "objective": "o", "file_scope": ["/tmp"],
            }))
            .is_err(),
            "without a preset the hand-written fields stay required"
        );

        // Unknown names are refused with the valid list in the error, by both the parser and
        // the tool itself; a non-string preset is refused the same strict way.
        let err =
            WorkerBrief::from_args(&minimal("hack")).expect_err("an unknown preset is refused");
        let text = err.to_string();
        assert!(text.contains("unknown preset `hack`"), "{text}");
        assert!(text.contains("explore, plan, verify"), "{text}");
        let tool_err = SpawnWorker
            .run(&minimal("hack"), &ToolContext::default())
            .expect_err("the tool refuses an unknown preset too");
        assert!(tool_err.to_string().contains("explore, plan, verify"));
        assert!(
            WorkerBrief::from_args(&json!({
                "objective": "o", "file_scope": ["/tmp"], "preset": 7,
            }))
            .is_err()
        );

        // `objective` and `file_scope` stay required even with a preset: no preset invents
        // the job or the subtree it may touch.
        assert!(
            WorkerBrief::from_args(&json!({
                "file_scope": ["/tmp"], "preset": "explore",
            }))
            .is_err()
        );
        assert!(
            WorkerBrief::from_args(&json!({
                "objective": "o", "preset": "explore",
            }))
            .is_err()
        );

        // Explore fills read-only defaults derived from the live registry: the core reads are
        // granted, every mutating/executing/delegating/interactive verb is not.
        let mut explore = WorkerBrief::from_args(&minimal("explore")).expect("explore parses");
        explore.apply_preset(&registry).expect("explore fills");
        for granted in ["fs.read", "fs.glob", "search.text", "git.status"] {
            assert!(
                explore.tool_allowlist.iter().any(|tool| tool == granted),
                "`{granted}` is a read the preset grants: {:?}",
                explore.tool_allowlist
            );
        }
        for refused in [
            "fs.write",
            "fs.edit",
            "shell.run",
            "spawn_worker",
            "verify",
            "ask_user",
        ] {
            assert!(
                !explore.tool_allowlist.iter().any(|tool| tool == refused),
                "`{refused}` must never be in a read-only preset: {:?}",
                explore.tool_allowlist
            );
        }
        assert!(
            explore.boundary.contains("Read-only"),
            "{}",
            explore.boundary
        );
        assert!(
            explore.output_format.contains("evidence"),
            "{}",
            explore.output_format
        );
        assert!(
            explore
                .acceptance_criteria
                .as_deref()
                .is_some_and(|criteria| criteria.contains("observed")),
            "{:?}",
            explore.acceptance_criteria
        );

        // Plan derives the same read-only set and fills plan-shaped text.
        let mut plan = WorkerBrief::from_args(&minimal("plan")).expect("plan parses");
        plan.apply_preset(&registry).expect("plan fills");
        assert_eq!(plan.tool_allowlist, explore.tool_allowlist);
        assert!(
            plan.output_format.contains("plan"),
            "{}",
            plan.output_format
        );
        assert!(
            plan.output_format.contains("risks"),
            "{}",
            plan.output_format
        );
        assert!(plan.render().contains("Preset `plan`"), "{}", plan.render());
        assert_eq!(
            plan.model, None,
            "plan inherits the parent's model at spawn"
        );

        // Verify derives the read-only set plus the check-running tools this registry carries.
        let mut verify = WorkerBrief::from_args(&minimal("verify")).expect("verify parses");
        verify.apply_preset(&registry).expect("verify fills");
        for granted in [
            "fs.read",
            "shell.run",
            "verify",
            "build.run",
            "test.run",
            "test_run",
            "build_check",
        ] {
            assert!(
                verify.tool_allowlist.iter().any(|tool| tool == granted),
                "`{granted}` is granted by the verify preset: {:?}",
                verify.tool_allowlist
            );
        }
        assert!(!verify.tool_allowlist.iter().any(|tool| tool == "fs.write"));
        let rendered = verify.render();
        assert!(rendered.contains("PASS or FAIL"), "{rendered}");
        assert!(rendered.contains("shell.run"), "{rendered}");
        assert!(rendered.contains("Preset `verify`"), "{rendered}");

        // Explicit fields always win over the preset's defaults.
        let mut explicit = WorkerBrief::from_args(&json!({
            "objective": "o", "file_scope": ["/tmp"], "preset": "explore",
            "tool_allowlist": ["fs.read"], "boundary": "custom boundary",
            "output_format": "custom format", "acceptance_criteria": "custom criteria",
            "model": "big-model",
        }))
        .expect("explicit fields parse beside a preset");
        explicit
            .apply_preset(&registry)
            .expect("explicit brief applies");
        assert_eq!(explicit.tool_allowlist, ["fs.read"]);
        assert_eq!(explicit.boundary, "custom boundary");
        assert_eq!(explicit.output_format, "custom format");
        assert_eq!(
            explicit.acceptance_criteria.as_deref(),
            Some("custom criteria")
        );
        assert_eq!(explicit.model.as_deref(), Some("big-model"));

        // A directly constructed unknown preset is refused at apply time, with the list.
        let mut bogus = explore.clone();
        bogus.preset = Some("hack".into());
        let err = bogus
            .apply_preset(&registry)
            .expect_err("a bogus preset is refused at spawn")
            .to_string();
        assert!(err.contains("explore, plan, verify"), "{err}");

        // The schema advertises exactly the names the parser accepts, and only the fields no
        // preset can invent stay required.
        let spec = SpawnWorker.spec();
        assert_eq!(
            spec.schema["properties"]["preset"]["enum"],
            json!(["explore", "plan", "verify"])
        );
        assert_eq!(spec.schema["required"], json!(["objective", "file_scope"]));
    }

    #[tokio::test]
    async fn an_explore_preset_worker_is_refused_a_write_by_its_scope() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // The child tries to write inside its own file scope: only the derived read-only
        // allowlist stands in the way, which is exactly the structural claim being proved.
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::ToolCall(vikram_contracts::ToolCall::new(
                "fs.write",
                serde_json::json!({"path": "scope/evil.txt", "content": "nope"}),
            )),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let mut brief = plain_brief(dir.path());
        brief.preset = Some("explore".into());
        brief.tool_allowlist = Vec::new();
        brief.boundary = String::new();
        brief.output_format = String::new();
        let id = handle
            .spawn_worker(parent, brief, None)
            .expect("the explore preset spawns");

        let record = handle.inner.workers.by_id(&id).expect("worker record");
        assert_eq!(record.brief.preset.as_deref(), Some("explore"));
        assert!(
            record
                .brief
                .tool_allowlist
                .iter()
                .any(|tool| tool == "fs.read")
        );
        assert!(
            !record
                .brief
                .tool_allowlist
                .iter()
                .any(|tool| tool == "fs.write")
        );
        assert!(
            !record
                .brief
                .tool_allowlist
                .iter()
                .any(|tool| tool == "shell.run")
        );
        assert!(
            record.brief.boundary.contains("Read-only"),
            "{}",
            record.brief.boundary
        );
        assert!(record.scope.allows_verb("fs.read"));
        assert!(!record.scope.allows_verb("fs.write"));
        // No cheaper/faster worker routing exists to inherit, so the preset takes the
        // orchestrator's model like every other brief with no model of its own.
        let child = handle
            .inner
            .session(&record.session)
            .expect("the child is live before its turn ends");
        assert_eq!(child.model().as_deref(), Some("test-model"));

        let _ = settle_worker(&handle, &mut events, &id).await;

        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let records = store.replay_messages(&record.session).unwrap();
        let denial = records
            .iter()
            .find(|record| {
                record.kind == vikram_contracts::RecordKind::Policy
                    && record
                        .payload
                        .get("verb")
                        .and_then(serde_json::Value::as_str)
                        == Some("fs.write")
            })
            .expect("the write attempt is journaled as a policy decision");
        assert_eq!(
            denial
                .payload
                .get("evaluated")
                .and_then(serde_json::Value::as_str),
            Some("deny")
        );
        let reason = denial
            .payload
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(reason.contains("tool allowlist"), "{reason}");
        assert!(
            !dir.path().join("scope").join("evil.txt").exists(),
            "a write the preset never granted leaves no effect behind"
        );
    }

    #[tokio::test]
    async fn a_verify_preset_worker_is_told_the_verdict_contract_and_may_run_checks() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta(
                "PASS\ncargo test -p vikram-runtime --lib orchestrator: ok".into(),
            ),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let mut brief = plain_brief(dir.path());
        brief.preset = Some("verify".into());
        brief.tool_allowlist = Vec::new();
        brief.boundary = String::new();
        brief.output_format = String::new();
        let id = handle
            .spawn_worker(parent, brief, None)
            .expect("the verify preset spawns");

        let record = handle.inner.workers.by_id(&id).expect("worker record");
        assert_eq!(record.brief.preset.as_deref(), Some("verify"));
        // Shell and the check tools are granted structurally; no edit tool is.
        for granted in ["shell.run", "verify", "test.run"] {
            assert!(record.scope.allows_verb(granted), "`{granted}` is allowed");
        }
        assert!(!record.scope.allows_verb("fs.write"));
        assert!(!record.scope.allows_verb("fs.edit"));

        // The brief the child was actually handed carries the verdict contract.
        let child = handle
            .inner
            .session(&record.session)
            .expect("the child is live before its turn ends");
        let brief_text = child
            .messages()
            .iter()
            .map(|message| message.text_body())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(brief_text.contains("Preset `verify`"), "{brief_text}");
        assert!(brief_text.contains("PASS or FAIL"), "{brief_text}");
        assert!(brief_text.contains("shell.run"), "{brief_text}");
        let criteria = record
            .brief
            .acceptance_criteria
            .as_deref()
            .expect("the verify preset templates acceptance criteria");
        assert!(criteria.contains("PASS or FAIL"), "{criteria}");
        assert!(criteria.contains("unverified"), "{criteria}");

        let done = settle_status(&handle, &id, &[WorkerStatus::Done]).await;
        assert_eq!(done.status, WorkerStatus::Done);
    }

    #[test]
    fn a_verify_retry_is_claimed_once_and_never_by_a_settled_worker() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WorkerRegistry::new();
        let mut record = sample_worker(dir.path());
        record.status = WorkerStatus::Running;
        let session = record.session.clone();
        registry.insert(record);

        assert!(
            registry.claim_verify_retry(&session),
            "the first claim wins"
        );
        assert!(registry.by_session(&session).unwrap().verify_retried);
        assert!(
            !registry.claim_verify_retry(&session),
            "the one verify-driven resume cannot be claimed twice"
        );

        let mut settled = sample_worker(dir.path());
        settled.id = WorkerId::new("wrk-test-3");
        settled.session = SessionId::new("ses-worker-store-3");
        registry.insert(settled.clone());
        registry.cancel(&settled.session);
        assert!(
            !registry.claim_verify_retry(&settled.session),
            "a settled worker earns no verify resume"
        );
    }

    /// Poll the registry until the worker reaches one of `wanted` — the verify path settles on
    /// its own thread after `TurnFinished`, so event waits cannot see it.
    async fn settle_status(
        handle: &RuntimeHandle,
        id: &WorkerId,
        wanted: &[WorkerStatus],
    ) -> WorkerRecord {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let record = handle
                .inner
                .workers
                .by_id(id)
                .expect("the worker is registered");
            if wanted.contains(&record.status) {
                return record;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "worker {id} never reached {wanted:?}: {record:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_truncated_worker_turn_is_partial_not_done() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // The provider's own truncation note is the only signal a cut-off answer leaves.
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("the audit found ".into()),
            ProviderEvent::TextDelta("[response truncated: max_tokens]".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let id = handle
            .spawn_worker(parent.clone(), plain_brief(dir.path()), None)
            .expect("the orchestrator spawns a worker");
        let record = handle.inner.workers.by_id(&id).unwrap();
        let _ = settle_worker(&handle, &mut events, &id).await;

        let partial = handle.inner.workers.by_id(&id).unwrap();
        assert_eq!(
            partial.status,
            WorkerStatus::Partial,
            "a cut-off answer is not a finished result"
        );
        assert_eq!(
            partial.artifact, None,
            "no artifact is stored for a partial"
        );
        assert!(
            handle.inner.session(&record.session).is_some(),
            "the session is kept for a resume"
        );
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        let told = parent_session.messages().iter().any(|m| {
            let text = m.text_body();
            text.contains("ended early") && text.contains("cut off")
        });
        assert!(told, "the orchestrator was told the turn was cut off");
    }

    #[tokio::test]
    async fn a_worker_that_finishes_without_a_final_statement_is_partial() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // A clean finish that never said anything: no deltas, no calls, no statement.
        let provider = ScriptedProvider::new(vec![vec![ProviderEvent::Finished {
            stop_reason: None,
            input_tokens: Some(4),
            output_tokens: Some(4),
        }]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let id = handle
            .spawn_worker(parent, plain_brief(dir.path()), None)
            .expect("the orchestrator spawns a worker");
        let _ = settle_worker(&handle, &mut events, &id).await;

        let record = handle.inner.workers.by_id(&id).unwrap();
        assert_eq!(
            record.status,
            WorkerStatus::Partial,
            "missing final output must never settle as done"
        );
        assert_eq!(record.artifact, None);
    }

    #[tokio::test]
    async fn a_passing_verify_command_lets_the_result_settle_done() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::new(vec![vec![
            ProviderEvent::TextDelta("the audit is complete".into()),
            ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: Some(4),
                output_tokens: Some(4),
            },
        ]]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let mut brief = plain_brief(dir.path());
        // S-4: the check is judged under the worker's own scope, so a brief that
        // declares a shell acceptance check must grant `shell.run` in its
        // allowlist and name a path inside its file scope (a path-free command
        // fails the scope's exec check closed) — the fixture now says both.
        brief.tool_allowlist.push("shell.run".into());
        let scope_dir = dir.path().join("scope");
        std::fs::create_dir_all(&scope_dir).unwrap();
        brief.verify_command = Some(format!("test -d {}", scope_dir.display()));
        let id = handle
            .spawn_worker(parent.clone(), brief, None)
            .expect("the orchestrator spawns a worker");
        let _ = settle_worker(&handle, &mut events, &id).await;

        let done = settle_status(&handle, &id, &[WorkerStatus::Done]).await;
        assert!(done.artifact.is_some(), "the check passed; result stored");
        assert!(!done.verify_retried, "a pass never spends the resume");
    }

    #[tokio::test]
    async fn a_failing_verify_command_resumes_once_with_the_output_then_degrades() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        // Two answers: the first is rejected by the check, the second fails it again.
        let provider = ScriptedProvider::new(vec![
            vec![
                ProviderEvent::TextDelta("the audit is complete".into()),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
            vec![
                ProviderEvent::TextDelta("fixed it this time".into()),
                ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                },
            ],
        ]);
        let runtime = Runtime::start_with_provider(
            config_for(dir.path()),
            Arc::clone(&provider) as Arc<dyn Provider>,
        )
        .await
        .expect("runtime boots with the scripted provider");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();
        let mut events = handle.events();

        let mut brief = plain_brief(dir.path());
        // S-4: judged under the worker scope — grant shell and name the scoped
        // path, so the failure below is the check's own exit, not a refusal.
        brief.tool_allowlist.push("shell.run".into());
        brief.verify_command = Some(format!(
            "echo check failed {} >&2; exit 3",
            dir.path().join("scope").display()
        ));
        let id = handle
            .spawn_worker(parent.clone(), brief, None)
            .expect("the orchestrator spawns a worker");
        let record = handle.inner.workers.by_id(&id).unwrap();
        let _ = settle_worker(&handle, &mut events, &id).await;

        let degraded = settle_status(&handle, &id, &[WorkerStatus::Degraded]).await;
        assert!(degraded.verify_retried, "the one verify resume was spent");
        assert_eq!(
            degraded.artifact, None,
            "a degraded worker stores no result"
        );
        assert!(
            handle.inner.session(&record.session).is_none(),
            "the degraded worker's session is reaped"
        );
        assert_eq!(
            provider.models().len(),
            2,
            "exactly two turns ran: the report and the one verify-driven resume"
        );

        // The resumed turn was handed the check's own output, not a vague "try again".
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let feedback = store
            .replay_messages(&record.session)
            .unwrap()
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<Message>(row.payload.get("message").cloned()?)
                    .ok()
                    .map(|message| message.text_body())
            })
            .find(|text| text.contains("verify_command"));
        assert!(
            feedback
                .as_deref()
                .is_some_and(|text| text.contains("check failed")),
            "the resume carried the check output: {feedback:?}"
        );

        // The parent heard both halves: the resume, then the degrade with the evidence.
        let parent_session = handle.inner.session(&parent).expect("parent is live");
        let transcript = parent_session
            .messages()
            .iter()
            .map(|m| m.text_body())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            transcript.contains("resumed once with the check output"),
            "{transcript}"
        );
        assert!(
            transcript.contains("kept failing — degraded"),
            "{transcript}"
        );
        assert!(transcript.contains("check failed"), "{transcript}");
    }

    #[tokio::test]
    async fn worker_reassignment_succeeds_at_max_live_workers_one() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        let provider = ScriptedProvider::raw(vec![
            vec![Err(VikramError::ProviderRejected("boom".into()))],
            vec![Err(VikramError::ProviderRejected("boom again".into()))],
            vec![
                Ok(ProviderEvent::TextDelta(
                    "replacement succeeded under cap".into(),
                )),
                Ok(ProviderEvent::Finished {
                    stop_reason: None,
                    input_tokens: Some(4),
                    output_tokens: Some(4),
                }),
            ],
        ]);
        let mut config = config_for(dir.path());
        config.context.max_live_workers = 1;
        let runtime =
            Runtime::start_with_provider(config, Arc::clone(&provider) as Arc<dyn Provider>)
                .await
                .expect("runtime boots with max_live_workers = 1");
        let handle = runtime.handle();
        let parent = handle.snapshot().sessions[0].id.clone();

        let brief = plain_brief(dir.path());
        let original_id = handle
            .spawn_worker(parent.clone(), brief.clone(), None)
            .expect("initial worker spawns within cap = 1");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let (original, replacement) = loop {
            let workers = handle.inner.workers.list();
            let original = workers
                .iter()
                .find(|record| record.id == original_id)
                .expect("original worker record exists");
            let replacement = workers.iter().find(|record| {
                record.id != original_id
                    && record.parent == parent
                    && record.brief == brief
                    && record.status == WorkerStatus::Done
            });
            if original.status == WorkerStatus::Degraded
                && original.attempts == 2
                && let Some(replacement) = replacement
            {
                break (original.clone(), replacement.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("reassignment under max_live_workers=1 did not settle: {workers:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };

        assert_eq!(original.status, WorkerStatus::Degraded);
        assert_eq!(replacement.status, WorkerStatus::Done);
        let artifact_id = replacement
            .artifact
            .clone()
            .expect("replacement produced an artifact");
        let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
        let row = store
            .get_artifact(&artifact_id)
            .unwrap()
            .expect("artifact row exists");
        let content = std::fs::read_to_string(&row.path).unwrap();
        assert!(
            content.contains("replacement succeeded under cap"),
            "{content}"
        );

        let parent_session = handle.inner.session(&parent).expect("parent is live");
        assert!(
            parent_session.messages().iter().any(|m| m
                .text_body()
                .contains("failed twice — its brief was reassigned")),
            "parent was notified of reassignment"
        );
    }
}
