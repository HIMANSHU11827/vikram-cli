//! Runtime value types shared with the terminal interface.
//!
//! Nothing in here is a rendering concern: these are observations the runtime actually has. Fields
//! that cannot be known are `Option`, so an unavailable metric is omitted instead of invented.
//!
//! A turn's *activity* and its *verdict* are two fields, not two versions of one: [`TurnState`] says
//! what the runtime is doing (and is `Idle` for every kind of ending), [`TurnOutcome`] says how the
//! turn went and is the only place a caller may learn that. The long note above [`TurnState`] says
//! why, and what went wrong when both claimed it.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use vikram_contracts::TokenMeter;
use vikram_contracts::{
    ApprovalId, BotId, HiveRosterId, Message, PermissionMode, ProjectId, SessionId, ToolCallId,
    TurnId,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuntimeStatus {
    Initializing,
    Active,
    Idle,
    Stopping,
    Error(String),
}

impl RuntimeStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Initializing => "Runtime initializing",
            Self::Active => "Runtime active",
            Self::Idle => "Runtime idle",
            Self::Stopping => "Runtime stopping",
            Self::Error(_) => "Runtime error",
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }
}

/// Every value is sourced from the runtime. `None` means "not known", never zero-by-default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub context_used: u64,
    pub context_window: Option<u64>,
    /// True when `context_used` rests on provider-reported usage rather than the estimator.
    #[serde(default)]
    pub context_measured: bool,
    /// True when no source advertised a window and a conservative floor is being assumed.
    #[serde(default)]
    pub context_limit_assumed: bool,
    /// How many times transcripts have been folded across live sessions.
    #[serde(default)]
    pub context_compactions: u64,
    /// Tokens the budget still allows, after output reserve, overhead and safety margin.
    #[serde(default)]
    pub context_usable: u64,
    pub turn_elapsed_ms: Option<u64>,
    pub elapsed_ms: u64,
    pub tokens_per_sec: Option<f64>,
    pub background_tasks: usize,
    pub mcp_connected: usize,
    pub mcp_configured: usize,
    pub plugins_loaded: usize,
    pub plugins_installed: usize,
    pub bots_active: usize,
    /// Skills discovered from the configured roots (metadata only, bodies loaded on demand).
    #[serde(default)]
    pub skills_discovered: usize,
    /// Skills whose bodies have been loaded into context this turn.
    #[serde(default)]
    pub skills_loaded: usize,
    /// Whether the active model/provider has thinking/reasoning enabled. Drives Thinking vs Working labels.
    pub thinking: bool,
}

impl Metrics {
    pub fn context_ratio(&self) -> Option<f32> {
        match (self.context_window, self.context_used) {
            (Some(window), used) if window > 0 => {
                Some((used as f32 / window as f32).clamp(0.0, 1.0))
            }
            _ => None,
        }
    }
}

/// One labelled slice of a request, priced by the same counter that prices the transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPart {
    pub label: String,
    pub tokens: u64,
}

impl ContextPart {
    pub fn new(label: impl Into<String>, tokens: u64) -> Self {
        Self {
            label: label.into(),
            tokens,
        }
    }
}

/// Everything the interface needs to say what a context is made of and where the number came from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMeter {
    pub window: u64,
    pub usable: u64,
    pub used: u64,
    /// True when `used` rests on a provider-reported figure for the older part of the transcript.
    pub measured: bool,
    /// True when nothing advertised a window and a conservative floor is being assumed.
    pub limits_assumed: bool,
    /// Tokens held back for the reply.
    pub output_reserve: u64,
    /// The fixed cost of the system parts and tool schemas.
    pub overhead: u64,
    pub parts: Vec<ContextPart>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BotState {
    Idle,
    Running,
    Thinking,
    Waiting,
    Completed,
    Failed,
    Paused,
    Stopped,
}

impl BotState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Running => "Working",
            Self::Thinking => "Thinking",
            Self::Waiting => "Waiting",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Paused => "Paused",
            Self::Stopped => "Stopped",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Thinking | Self::Waiting)
    }

    /// Filled dot for active bots, hollow for the rest. Rendering picks the glyph for the
    /// terminal's Unicode support separately.
    pub fn is_filled(self) -> bool {
        self.is_active()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotProfile {
    pub id: BotId,
    pub name: String,
    pub role: String,
    pub description: String,
    pub icon: Option<String>,
    pub created_ms: u64,
    /// The operator's standing instructions for this bot — the body of its `soul.md`. Empty means
    /// none were given, and nothing is invented on the bot's behalf.
    pub soul: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BotSnapshot {
    pub profile: BotProfile,
    pub state: BotState,
    pub current_task: Option<String>,
    /// Only ever set when the runtime genuinely tracks progress.
    pub progress: Option<f32>,
    pub session: Option<SessionId>,
    pub unread: usize,
}

/// A HIVE roster as the runtime knows it: a user-named group of saved agent profiles sharing one
/// dedicated conversation. `working` is derived from that conversation's live turn state, and
/// `paused` is an explicit operator request that overrides it. Neither is ever guessed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveRosterSnapshot {
    pub id: HiveRosterId,
    pub name: String,
    pub members: Vec<BotId>,
    pub session: Option<SessionId>,
    pub paused: bool,
    pub working: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    pub name: String,
    pub session: SessionId,
    pub state: TaskState,
    pub started_ms: u64,
}

// A turn is described by two types, and only one of them may say how it went.
//
// `TurnState` is activity: what the runtime is doing with a session at this instant. It is what an
// interface draws, it is true only while a turn is running, and every turn — finished, refused,
// truncated, failed — leaves the same `Idle` behind. `TurnOutcome` is the verdict: what the turn
// amounted to, written once where the turn really ends and read by every caller that has to know
// whether the answer can be taken at face value.
//
// The split exists because the previous pair both claimed the verdict, and the coarser one won:
// a truncated answer, a refusal and a worker that spent its budget all closed as `Idle`, so the only
// way to tell them from a finished answer was to search the prose for a marker. `Cancelled` and
// `Failed` are therefore absent from `TurnState` on purpose — adding a terminal variant back is how
// the second vocabulary returned the first time.

/// What the runtime is doing with a session right now. Never how the turn went: see the note above.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnState {
    Idle,
    Streaming,
    Tooling,
    WaitingApproval,
}

/// How a turn ended, at a resolution [`TurnState`] deliberately does not have. This is the verdict:
/// the state says what an interface draws, this says whether the answer can be taken at face value.
/// A truncated answer, a refusal and a worker that spent its budget are all distinguishable here,
/// where they used to collapse into the same `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    /// The model finished, and the transcript holds everything it said.
    Completed,
    /// The operator stopped the turn.
    Cancelled,
    /// The answer hit the output-token limit: what is there is cut off, not finished.
    Truncated,
    /// The model declined to answer, and was not asked again.
    Refused,
    /// A delegated worker spent its budget — turns or tokens — and stopped where it stood.
    BudgetExhausted,
    /// A gated prompt — an approval or an `ask_user` question — expired with nobody answering it.
    PromptTimeout,
    /// The turn failed: a dead stream, a refused stage, a plugin veto, no provider at all.
    Failed,
    /// The turn ran, but what it actually did could not be established — a tool call whose result
    /// was never journaled, so its side effect may or may not have happened. It is not a failure
    /// (something may well have worked) and not a completion (nobody can read the evidence), so a
    /// caller that reads "whole" as permission to proceed must refuse it.
    Indeterminate,
}

impl TurnOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Truncated => "truncated",
            Self::Refused => "refused",
            Self::BudgetExhausted => "budget_exhausted",
            Self::PromptTimeout => "prompt_timeout",
            Self::Failed => "failed",
            Self::Indeterminate => "indeterminate",
        }
    }

    /// Whether the answer is whole. `Cancelled` is not a success and not a failure: the operator
    /// stopped a turn that may have said everything it was going to say.
    pub fn is_complete(self) -> bool {
        matches!(self, Self::Completed)
    }

    /// The one line an operator or a script is owed when the turn did not simply finish.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Self::Completed => None,
            Self::Cancelled => Some("the turn was cancelled"),
            Self::Truncated => Some("the answer was cut off at the output-token limit"),
            Self::Refused => Some("the model declined to answer"),
            Self::BudgetExhausted => Some("the worker ran out of budget before it finished"),
            Self::PromptTimeout => Some("a prompt went unanswered until the wait expired"),
            Self::Failed => Some("the turn failed"),
            Self::Indeterminate => {
                Some("the turn's effect could not be established: its journal is incomplete")
            }
        }
    }
}

/// What a finished turn's own changes and checks amounted to, for a caller that has to report the
/// verdict rather than only the prose. Counts are for this turn alone, never the session's history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionEvidence {
    /// True when the turn left no edit, or when a passing check covered its last edit.
    pub verified: bool,
    /// Successful tree-editing tool calls made this turn.
    pub edits: u64,
    /// Verification attempts made this turn, pass or fail.
    pub verify_attempts: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: SessionId,
    pub title: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub messages: Vec<Message>,
    /// What the session is doing right now. Never how the last turn ended — this stays `Idle` for
    /// a finished, a refused and a truncated turn alike; see [`Self::outcome`].
    pub turn: TurnState,
    /// How the last turn ended, or `None` while one is running. The verdict, for an interface that
    /// needs to say more than "not running" about an answer.
    pub outcome: Option<TurnOutcome>,
    pub tokens: TokenMeter,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub bot: Option<BotId>,
    pub queued: usize,
    /// Every follow-up waiting behind the running turn, in the order it will run. A queued text is
    /// not a message yet — the runtime only commits it when its turn starts — so this is the only
    /// copy an interface can show while it waits.
    pub queue: Vec<String>,
    /// The steer instruction waiting to be picked up at the next safe point of the running turn.
    pub steer_text: Option<String>,
    /// The most recently queued follow-up, so an interface can preview what runs next.
    pub queue_text: Option<String>,
    pub project_id: Option<ProjectId>,
    pub status: String,
    /// `generic`, `auto` or `manual` — how this session got its name, so an interface can tell the
    /// operator which titles are still the placeholder and whether renaming would stick.
    pub title_source: String,
    /// `pending`, `ready` or `failed` for automatic naming. `pending` is what a `generic` title
    /// carries before the first meaningful message has been named.
    pub title_status: String,
    /// How long each finished turn took, keyed by the index of the assistant message it ended with.
    /// A receipt measures a turn, not a message, so it is carried beside the transcript: an
    /// interface that opens an already-finished session can still show what the turn cost.
    pub turn_times: Vec<(usize, u64)>,
}

/// One row of the session catalogue: every session the store knows about, whether or not this process
/// is holding it live. A tab is a view onto a transcript, so the list has to be built from both the
/// live set and the store — otherwise closing a tab would look like deleting the conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    pub model: Option<String>,
    pub messages: usize,
    /// True while the session is loaded and can be talked to without reopening it.
    pub open: bool,
    pub updated_ms: u64,
}

/// What approving a call will actually change, so the operator judges the effect instead of the
/// tool's name. A tool opts in through [`crate::tools::Tool::preview`]; a call that cannot describe
/// its effect carries no preview at all rather than a guess.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalPreview {
    /// A file's content before and after the call. Either side is capped; a cut names how many
    /// lines it dropped, so a shortened preview is never mistaken for a small change.
    Diff {
        path: String,
        before: String,
        after: String,
    },
    /// A command about to run: the program, its arguments, and the directory it runs in.
    Command {
        program: String,
        args: Vec<String>,
        cwd: String,
    },
    /// Free text the operator should read before deciding (a message body, a payload).
    Body { title: String, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    pub approval: ApprovalId,
    pub session: SessionId,
    pub verb: String,
    pub resource: String,
    pub reason: String,
    pub amendment: Option<String>,
    /// The effect of the call, when the tool can describe it. `None` means "this tool shows no
    /// preview", never "nothing will change".
    pub preview: Option<ApprovalPreview>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

/// One delegated worker as an interface sees it. The brief's boundary and allowlists are left out on
/// purpose: a HUD shows who is working and where each one got to, not a copy of its instructions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSnapshot {
    pub id: String,
    pub session: String,
    pub parent: String,
    /// `running`, `partial`, `done` or `degraded` — the durable spelling, not a display label.
    pub status: String,
    pub attempts: u32,
    /// The worker's objective, trimmed for a one-line row.
    pub objective: String,
    pub artifact: Option<String>,
    pub notes_waiting: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub status: RuntimeStatus,
    pub metrics: Metrics,
    pub sessions: Vec<SessionSnapshot>,
    pub bots: Vec<BotSnapshot>,
    pub rosters: Vec<HiveRosterSnapshot>,
    pub tasks: Vec<BackgroundTask>,
    /// Delegated workers, in the order they were created. A restored worker appears here before
    /// anything resumes it, so an interface can show what the last run left unfinished.
    pub workers: Vec<WorkerSnapshot>,
    pub approvals: Vec<ApprovalPrompt>,
    /// Skill names discovered from the configured roots (metadata only).
    pub skills: Vec<String>,
    /// The workspace root the runtime confines tools to; used by the TUI to resolve `@` paths.
    pub workspace_root: PathBuf,
    /// The posture in force, so an interface labels what it is actually running under.
    pub mode: PermissionMode,
}

/// The 11 approved activity types. Names are authoritative — use `label()` everywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivityKind {
    Wrote,
    Edited,
    Read,
    Deleted,
    Ran,
    Terminal,
    WebSearch,
    Delegated,
    Skill,
    Mcp,
    Plugin,
}

impl ActivityKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Wrote => "Wrote",
            Self::Edited => "Edited",
            Self::Read => "Read",
            Self::Deleted => "Deleted",
            Self::Ran => "Ran",
            Self::Terminal => "Terminal",
            Self::WebSearch => "Web Search",
            Self::Delegated => "Delegated",
            Self::Skill => "Skill",
            Self::Mcp => "MCP",
            Self::Plugin => "Plugin",
        }
    }
}

/// A structured activity event emitted by the runtime. Captures what an agent actually did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub id: String,
    pub kind: ActivityKind,
    pub bot: Option<BotId>,
    pub parent_agent: Option<BotId>,
    pub session: SessionId,
    pub turn: Option<TurnId>,
    pub call: Option<ToolCallId>,
    pub summary: String,
    pub resource: Option<String>,
    pub content: Option<String>,
    pub detail: Option<String>,
    pub exit_code: Option<i32>,
    pub ok: bool,
    pub duration_ms: Option<u64>,
    pub metadata: Option<Value>,
    pub seq: u64,
}

/// One step of a plan, as an interface draws it: the line the model wrote and the status word it
/// chose. Deliberately not [`crate::tools::PlanStep`] — an event that named a tool's type would make
/// every consumer of the event depend on the tool module, and a view needs two strings per step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStepView {
    pub title: String,
    /// `pending`, `in_progress` or `done` — the same words the model writes.
    pub status: String,
}

/// A session's plan, whole. It replaces the previous one on every write, so a view never has to
/// merge two of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanView {
    pub steps: Vec<PlanStepView>,
}

impl PlanView {
    pub fn done(&self) -> usize {
        self.steps
            .iter()
            .filter(|step| step.status == "done")
            .count()
    }

    /// The step being worked on: the first marked `in_progress`, else the first still open. `None`
    /// for an empty plan, and for a plan with nothing left, where the figure says it all.
    pub fn current(&self) -> Option<&str> {
        self.steps
            .iter()
            .find(|step| step.status == "in_progress")
            .or_else(|| self.steps.iter().find(|step| step.status != "done"))
            .map(|step| step.title.as_str())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeEvent {
    Status(RuntimeStatus),
    Metrics(Metrics),
    SessionCreated(SessionSnapshot),
    SessionUpdated(SessionSnapshot),
    SessionClosed(SessionId),
    UserMessage {
        session: SessionId,
        turn: TurnId,
        text: String,
    },
    StreamStarted {
        session: SessionId,
        turn: TurnId,
    },
    StreamDelta {
        session: SessionId,
        turn: TurnId,
        text: String,
    },
    StreamThinkingDelta {
        session: SessionId,
        turn: TurnId,
        text: String,
    },
    /// What was streamed for this turn so far will not be delivered: a stop gate, the stuck
    /// detector or a failed verify sent the model back for a different answer. A live view drops
    /// the text it has drawn for the turn; the transcript only ever receives the answer that is
    /// actually committed.
    StreamReset {
        session: SessionId,
        turn: TurnId,
    },
    /// A full assistant message committed to the journal (text and/or tool calls).
    MessageCommitted {
        session: SessionId,
        message: Message,
    },
    ToolStarted {
        session: SessionId,
        call: ToolCallId,
        name: String,
        summary: String,
        /// What the call is aimed at, taken from the tool's own permission request.
        resource: String,
        /// The arguments as JSON text, so a row can say what it was asked to do.
        arguments: String,
        /// The directory the tool runs in. A command means nothing without it.
        cwd: String,
    },
    ToolFinished {
        session: SessionId,
        call: ToolCallId,
        name: String,
        ok: bool,
        summary: String,
        /// The tool's output, which is what the row opens into.
        content: String,
        resource: String,
        arguments: String,
        cwd: String,
        duration_ms: u64,
    },
    TurnFinished {
        session: SessionId,
        turn: TurnId,
        state: TurnState,
        /// How the turn ended, for a caller that has to know whether the answer is whole.
        outcome: TurnOutcome,
    },
    BotChanged(BotSnapshot),
    AgentRemoved(BotId),
    HiveRosterChanged(HiveRosterSnapshot),
    TeamRemoved(HiveRosterId),
    TaskChanged(BackgroundTask),
    ApprovalRequested(ApprovalPrompt),
    /// A posture change, with what it replaced. The rules never changed; only what this runtime does
    /// with a prompt did.
    ModeChanged {
        session: SessionId,
        previous: PermissionMode,
        mode: PermissionMode,
    },
    ApprovalResolved {
        approval: ApprovalId,
        allowed: bool,
    },
    UserQuestion {
        session: SessionId,
        question: String,
        choices: Vec<String>,
        request_id: String,
    },
    /// The operator answered a pending [`RuntimeEvent::UserQuestion`]; the turn loop resumes.
    UserAnswerResolved {
        request_id: String,
        answer: String,
    },
    McpChanged {
        configured: usize,
        connected: usize,
        tools: usize,
    },
    PluginsChanged {
        installed: usize,
        loaded: usize,
    },
    SkillsChanged {
        discovered: usize,
        loaded: usize,
    },
    /// The transcript was folded. Reported every time, because a silent compaction is the one an
    /// operator cannot trust the answer after.
    ContextCompacted {
        session: SessionId,
        folded: usize,
        kept: usize,
        before_tokens: u64,
        after_tokens: u64,
        /// Journal sequence the folded span reaches, which is where the originals still live.
        through_seq: u64,
    },
    /// A tool result was digested in place rather than folded into a summary.
    ContextPruned {
        session: SessionId,
        replaced: usize,
        saved_tokens: u64,
    },
    /// What actually went into the request that is about to be sent, priced part by part. Published
    /// once per provider call: the inspector is only honest if it shows the thing being sent.
    ContextMetered {
        session: SessionId,
        meter: ContextMeter,
    },
    /// What the configured endpoint says it serves, read from its own `/models` listing. An endpoint
    /// that will not answer arrives as `error` rather than as an empty list that looks like a reply.
    ModelsListed {
        models: Vec<String>,
        error: Option<String>,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// The session's plan was replaced. Published by `update_plan` so an interface can show what the
    /// agent intends without reading it back out of the transcript.
    PlanUpdated {
        session: SessionId,
        plan: PlanView,
    },
    Error {
        text: String,
    },
    Shutdown,
    Activity(ActivityEvent),
}

pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant, spelled out. A new one cannot be added without these tests deciding what it
    /// means: one spelling on the wire, one answer to "is this a whole answer", and one line for
    /// the operator when it is not.
    const EVERY_OUTCOME: [TurnOutcome; 8] = [
        TurnOutcome::Completed,
        TurnOutcome::Cancelled,
        TurnOutcome::Truncated,
        TurnOutcome::Refused,
        TurnOutcome::BudgetExhausted,
        TurnOutcome::PromptTimeout,
        TurnOutcome::Failed,
        TurnOutcome::Indeterminate,
    ];

    /// The spelling a script matches on and the spelling serde writes are the same table. They are
    /// maintained in two places (this method and the serde rename), so a round trip is the only
    /// thing that keeps them from drifting into two vocabularies again.
    #[test]
    fn every_outcome_round_trips_through_as_str() {
        for outcome in EVERY_OUTCOME {
            let wire = serde_json::to_value(outcome).expect("an outcome serialises");
            assert_eq!(
                wire,
                serde_json::Value::String(outcome.as_str().to_owned()),
                "{outcome:?} publishes one spelling"
            );
            let back: TurnOutcome = serde_json::from_value(wire).expect("and reads it back");
            assert_eq!(back, outcome, "{outcome:?} survives a round trip");
        }
    }

    /// Only a finished turn is whole. Everything else — including a turn whose effect could not be
    /// established — must be refused by a caller that treats "whole" as permission to proceed, and
    /// must carry a line explaining itself.
    #[test]
    fn only_a_completed_turn_is_whole() {
        for outcome in EVERY_OUTCOME {
            assert_eq!(
                outcome.is_complete(),
                outcome == TurnOutcome::Completed,
                "{outcome:?}"
            );
            assert_eq!(
                outcome.note().is_none(),
                outcome.is_complete(),
                "{outcome:?} is owed an explanation exactly when it is not whole"
            );
        }
    }

    #[test]
    fn indeterminate_is_not_complete() {
        assert!(
            !TurnOutcome::Indeterminate.is_complete(),
            "a turn whose effect could not be established is not a finished turn"
        );
        assert_eq!(TurnOutcome::Indeterminate.as_str(), "indeterminate");
        assert!(
            TurnOutcome::Indeterminate.note().is_some(),
            "the operator is told the turn may have had an effect nobody can read"
        );
    }
}
