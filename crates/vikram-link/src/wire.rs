//! The event stream on the wire.
//!
//! `RuntimeEvent` is an in-process enum with no serialization of its own — the TUI matches on it
//! directly. A linked device cannot, so each event is projected into [`WireEvent`] here, in one
//! place: one internally tagged enum whose `type` tag and field names are the wire contract. The
//! payload types that already serialize are carried whole, and the three snapshots that do not
//! (session, bot, approval) are summarised to the fields a remote view needs. The projection is
//! additive: a new field never breaks a client, and a client that needs the full row asks
//! `GET /sessions`.
//!
//! The projection is typed rather than assembled as loose JSON, so a client — and this crate's own
//! tests — can deserialize a line back into the same value that produced it. `ts_ms` is stamped
//! here so a client can order two events that arrived in the same read without trusting its own
//! clock.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vikram_contracts::{
    ApprovalId, BotId, HiveRosterId, Message, PermissionMode, SessionId, ToolCallId, TurnId,
};
use vikram_runtime::types::{
    ActivityEvent, ApprovalPreview, ApprovalPrompt, BackgroundTask, BotSnapshot, BotState,
    ContextMeter, HiveRosterSnapshot, Metrics, NoticeLevel, PlanView, RuntimeEvent, RuntimeStatus,
    SessionSnapshot, TurnOutcome, TurnState, now_ms,
};

/// The session an event belongs to, when it belongs to one. This is what the event filter keys on:
/// a token that does not reach the session never sees the event.
pub fn event_session(event: &RuntimeEvent) -> Option<&SessionId> {
    match event {
        RuntimeEvent::SessionCreated(snapshot) | RuntimeEvent::SessionUpdated(snapshot) => {
            Some(&snapshot.id)
        }
        RuntimeEvent::SessionClosed(session)
        | RuntimeEvent::UserMessage { session, .. }
        | RuntimeEvent::StreamStarted { session, .. }
        | RuntimeEvent::StreamDelta { session, .. }
        | RuntimeEvent::StreamThinkingDelta { session, .. }
        | RuntimeEvent::StreamReset { session, .. }
        | RuntimeEvent::MessageCommitted { session, .. }
        | RuntimeEvent::ToolStarted { session, .. }
        | RuntimeEvent::ToolFinished { session, .. }
        | RuntimeEvent::TurnFinished { session, .. }
        | RuntimeEvent::ModeChanged { session, .. }
        | RuntimeEvent::UserQuestion { session, .. }
        | RuntimeEvent::ContextCompacted { session, .. }
        | RuntimeEvent::ContextPruned { session, .. }
        | RuntimeEvent::ContextMetered { session, .. }
        | RuntimeEvent::PlanUpdated { session, .. } => Some(session),
        RuntimeEvent::ApprovalRequested(prompt) => Some(&prompt.session),
        RuntimeEvent::Activity(activity) => Some(&activity.session),
        _ => None,
    }
}

/// One session, as a remote view sees it: the catalogue fields a tab needs, not the transcript.
/// `messages` is a count and `session` is the id, because the row is what a list draws.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub session: SessionId,
    pub title: String,
    pub cwd: String,
    pub model: Option<String>,
    pub bot: Option<BotId>,
    pub turn: TurnState,
    pub status: String,
    pub messages: usize,
    pub queued: usize,
    pub created_ms: u64,
    pub updated_ms: u64,
}

impl From<&SessionSnapshot> for SessionRow {
    fn from(snapshot: &SessionSnapshot) -> Self {
        Self {
            session: snapshot.id.clone(),
            title: snapshot.title.clone(),
            cwd: snapshot.cwd.display().to_string(),
            model: snapshot.model.clone(),
            bot: snapshot.bot.clone(),
            turn: snapshot.turn,
            status: snapshot.status.clone(),
            messages: snapshot.messages.len(),
            queued: snapshot.queued,
            created_ms: snapshot.created_ms,
            updated_ms: snapshot.updated_ms,
        }
    }
}

/// One agent, as a client sees it. `progress` is `None` unless the runtime genuinely tracks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BotRow {
    pub bot: BotId,
    pub name: String,
    pub role: String,
    pub state: BotState,
    pub session: Option<SessionId>,
    pub task: Option<String>,
    pub progress: Option<f32>,
    pub unread: usize,
}

impl From<&BotSnapshot> for BotRow {
    fn from(bot: &BotSnapshot) -> Self {
        Self {
            bot: bot.profile.id.clone(),
            name: bot.profile.name.clone(),
            role: bot.profile.role.clone(),
            state: bot.state,
            session: bot.session.clone(),
            task: bot.current_task.clone(),
            progress: bot.progress,
            unread: bot.unread,
        }
    }
}

/// One pending approval, as a client sees it. The preview rides along additively (defaulted
/// for older lines): a local surface deciding an approval needs the diff/command a remote
/// watcher does not, and serde ignores the extra field in older clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRow {
    pub approval: ApprovalId,
    pub session: SessionId,
    pub verb: String,
    pub resource: String,
    pub reason: String,
    pub amendment: Option<String>,
    #[serde(default)]
    pub preview: Option<ApprovalPreview>,
}

impl From<&ApprovalPrompt> for ApprovalRow {
    fn from(prompt: &ApprovalPrompt) -> Self {
        Self {
            approval: prompt.approval.clone(),
            session: prompt.session.clone(),
            verb: prompt.verb.clone(),
            resource: prompt.resource.clone(),
            reason: prompt.reason.clone(),
            amendment: prompt.amendment.clone(),
            preview: prompt.preview.clone(),
        }
    }
}

/// A notice's severity as the wire spells it. The stream has always said
/// `info`/`warn`/`error` rather than the variant names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireLevel {
    Info,
    Warn,
    Error,
}

impl From<NoticeLevel> for WireLevel {
    fn from(level: NoticeLevel) -> Self {
        match level {
            NoticeLevel::Info => Self::Info,
            NoticeLevel::Warn => Self::Warn,
            NoticeLevel::Error => Self::Error,
        }
    }
}

/// The body of one stream line. The tag is `type` and every variant spells it in snake case, which
/// is the shape a client switches on: `{"type": "stream_delta", "session": ..., "text": ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    Status {
        status: RuntimeStatus,
    },
    Metrics {
        metrics: Metrics,
    },
    SessionCreated(SessionRow),
    SessionUpdated(SessionRow),
    SessionClosed {
        session: SessionId,
    },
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
    /// The text streamed for this turn so far is withdrawn (a veto or retry replaced it).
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
        /// What the session is doing now — `Idle`, because the turn is over. Kept for the views
        /// that draw activity; the verdict is `outcome`.
        state: TurnState,
        /// How the turn ended. A remote view had only `state` before, which says `Idle` for a
        /// finished, a refused and a cut-off answer alike, so it could not tell them apart.
        outcome: TurnOutcome,
    },
    BotChanged(BotRow),
    AgentRemoved {
        bot: BotId,
    },
    /// A HIVE roster change. The stream has always called this a team, so the tag says `team`.
    #[serde(rename = "team_changed")]
    HiveRosterChanged {
        team: HiveRosterSnapshot,
    },
    TeamRemoved {
        team: HiveRosterId,
    },
    TaskChanged {
        task: BackgroundTask,
    },
    ApprovalRequested(ApprovalRow),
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
    ContextCompacted {
        session: SessionId,
        folded: usize,
        kept: usize,
        before_tokens: u64,
        after_tokens: u64,
        through_seq: u64,
    },
    ContextPruned {
        session: SessionId,
        replaced: usize,
        saved_tokens: u64,
    },
    ContextMetered {
        session: SessionId,
        meter: ContextMeter,
    },
    ModelsListed {
        models: Vec<String>,
        error: Option<String>,
    },
    Notice {
        level: WireLevel,
        text: String,
    },
    PlanUpdated {
        session: SessionId,
        plan: PlanView,
    },
    Error {
        text: String,
    },
    Shutdown,
    Activity {
        activity: ActivityEvent,
    },
    /// The reader fell behind the bus and this many events were dropped. Not a runtime event, but
    /// it travels on the same stream and a client must be able to decode every line it receives.
    Lagged {
        missed: u64,
    },
}

/// One line of the stream: the event body plus the moment the server wrote it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireEvent {
    #[serde(flatten)]
    pub event: EventKind,
    pub ts_ms: u64,
}

impl WireEvent {
    /// The line a reader that fell behind the bus receives, stamped like any other.
    pub fn lagged(missed: u64) -> Self {
        Self {
            event: EventKind::Lagged { missed },
            ts_ms: now_ms(),
        }
    }
}

impl From<&RuntimeEvent> for WireEvent {
    fn from(event: &RuntimeEvent) -> Self {
        let kind = match event {
            RuntimeEvent::Status(status) => EventKind::Status {
                status: status.clone(),
            },
            RuntimeEvent::Metrics(metrics) => EventKind::Metrics {
                metrics: metrics.clone(),
            },
            RuntimeEvent::SessionCreated(snapshot) => {
                EventKind::SessionCreated(SessionRow::from(snapshot))
            }
            RuntimeEvent::SessionUpdated(snapshot) => {
                EventKind::SessionUpdated(SessionRow::from(snapshot))
            }
            RuntimeEvent::SessionClosed(session) => EventKind::SessionClosed {
                session: session.clone(),
            },
            RuntimeEvent::UserMessage {
                session,
                turn,
                text,
            } => EventKind::UserMessage {
                session: session.clone(),
                turn: turn.clone(),
                text: text.clone(),
            },
            RuntimeEvent::StreamStarted { session, turn } => EventKind::StreamStarted {
                session: session.clone(),
                turn: turn.clone(),
            },
            RuntimeEvent::StreamDelta {
                session,
                turn,
                text,
            } => EventKind::StreamDelta {
                session: session.clone(),
                turn: turn.clone(),
                text: text.clone(),
            },
            RuntimeEvent::StreamThinkingDelta {
                session,
                turn,
                text,
            } => EventKind::StreamThinkingDelta {
                session: session.clone(),
                turn: turn.clone(),
                text: text.clone(),
            },
            RuntimeEvent::StreamReset { session, turn } => EventKind::StreamReset {
                session: session.clone(),
                turn: turn.clone(),
            },
            RuntimeEvent::MessageCommitted { session, message } => EventKind::MessageCommitted {
                session: session.clone(),
                message: message.clone(),
            },
            RuntimeEvent::ToolStarted {
                session,
                call,
                name,
                summary,
                resource,
                arguments,
                cwd,
            } => EventKind::ToolStarted {
                session: session.clone(),
                call: call.clone(),
                name: name.clone(),
                summary: summary.clone(),
                resource: resource.clone(),
                arguments: arguments.clone(),
                cwd: cwd.clone(),
            },
            RuntimeEvent::ToolFinished {
                session,
                call,
                name,
                ok,
                summary,
                content,
                resource,
                arguments,
                cwd,
                duration_ms,
            } => EventKind::ToolFinished {
                session: session.clone(),
                call: call.clone(),
                name: name.clone(),
                ok: *ok,
                summary: summary.clone(),
                content: content.clone(),
                resource: resource.clone(),
                arguments: arguments.clone(),
                cwd: cwd.clone(),
                duration_ms: *duration_ms,
            },
            RuntimeEvent::TurnFinished {
                session,
                turn,
                state,
                outcome,
            } => EventKind::TurnFinished {
                session: session.clone(),
                turn: turn.clone(),
                state: *state,
                outcome: *outcome,
            },
            RuntimeEvent::BotChanged(bot) => EventKind::BotChanged(BotRow::from(bot)),
            RuntimeEvent::AgentRemoved(bot) => EventKind::AgentRemoved { bot: bot.clone() },
            RuntimeEvent::HiveRosterChanged(roster) => EventKind::HiveRosterChanged {
                team: roster.clone(),
            },
            RuntimeEvent::TeamRemoved(team) => EventKind::TeamRemoved { team: team.clone() },
            RuntimeEvent::TaskChanged(task) => EventKind::TaskChanged { task: task.clone() },
            RuntimeEvent::ApprovalRequested(prompt) => {
                EventKind::ApprovalRequested(ApprovalRow::from(prompt))
            }
            RuntimeEvent::ModeChanged {
                session,
                previous,
                mode,
            } => EventKind::ModeChanged {
                session: session.clone(),
                previous: *previous,
                mode: *mode,
            },
            RuntimeEvent::ApprovalResolved { approval, allowed } => EventKind::ApprovalResolved {
                approval: approval.clone(),
                allowed: *allowed,
            },
            RuntimeEvent::UserQuestion {
                session,
                question,
                choices,
                request_id,
            } => EventKind::UserQuestion {
                session: session.clone(),
                question: question.clone(),
                choices: choices.clone(),
                request_id: request_id.clone(),
            },
            RuntimeEvent::UserAnswerResolved { request_id, answer } => {
                EventKind::UserAnswerResolved {
                    request_id: request_id.clone(),
                    answer: answer.clone(),
                }
            }
            RuntimeEvent::McpChanged {
                configured,
                connected,
                tools,
            } => EventKind::McpChanged {
                configured: *configured,
                connected: *connected,
                tools: *tools,
            },
            RuntimeEvent::PluginsChanged { installed, loaded } => EventKind::PluginsChanged {
                installed: *installed,
                loaded: *loaded,
            },
            RuntimeEvent::SkillsChanged { discovered, loaded } => EventKind::SkillsChanged {
                discovered: *discovered,
                loaded: *loaded,
            },
            RuntimeEvent::ContextCompacted {
                session,
                folded,
                kept,
                before_tokens,
                after_tokens,
                through_seq,
            } => EventKind::ContextCompacted {
                session: session.clone(),
                folded: *folded,
                kept: *kept,
                before_tokens: *before_tokens,
                after_tokens: *after_tokens,
                through_seq: *through_seq,
            },
            RuntimeEvent::ContextPruned {
                session,
                replaced,
                saved_tokens,
            } => EventKind::ContextPruned {
                session: session.clone(),
                replaced: *replaced,
                saved_tokens: *saved_tokens,
            },
            RuntimeEvent::ContextMetered { session, meter } => EventKind::ContextMetered {
                session: session.clone(),
                meter: meter.clone(),
            },
            RuntimeEvent::ModelsListed { models, error } => EventKind::ModelsListed {
                models: models.clone(),
                error: error.clone(),
            },
            RuntimeEvent::Notice { level, text } => EventKind::Notice {
                level: WireLevel::from(*level),
                text: text.clone(),
            },
            RuntimeEvent::PlanUpdated { session, plan } => EventKind::PlanUpdated {
                session: session.clone(),
                plan: plan.clone(),
            },
            RuntimeEvent::Error { text } => EventKind::Error { text: text.clone() },
            RuntimeEvent::Shutdown => EventKind::Shutdown,
            RuntimeEvent::Activity(activity) => EventKind::Activity {
                activity: activity.clone(),
            },
        };
        Self {
            event: kind,
            ts_ms: now_ms(),
        }
    }
}

/// One pending approval, as a client sees it.
pub fn approval(prompt: &ApprovalPrompt) -> Value {
    serde_json::to_value(ApprovalRow::from(prompt)).unwrap_or(Value::Null)
}

/// One event, as a client receives it.
pub fn event(event: &RuntimeEvent) -> Value {
    serde_json::to_value(WireEvent::from(event)).unwrap_or(Value::Null)
}

/// The line a reader that fell behind the bus receives.
pub fn lagged(missed: u64) -> Value {
    serde_json::to_value(WireEvent::lagged(missed)).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_runtime::types::{
        ActivityKind, BotProfile, ContextPart, PlanStepView, TaskState, TurnOutcome,
    };

    fn session() -> SessionSnapshot {
        SessionSnapshot {
            id: SessionId::new("ses_1"),
            title: "the first session".into(),
            cwd: "/tmp/work".into(),
            model: Some("test-model".into()),
            messages: vec![Message::user("hello")],
            turn: TurnState::Streaming,
            outcome: Some(TurnOutcome::Completed),
            tokens: Default::default(),
            created_ms: 1_000,
            updated_ms: 2_000,
            bot: None,
            queued: 0,
            queue: Vec::new(),
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".into(),
            title_source: "generic".into(),
            title_status: "ready".into(),
            turn_times: Vec::new(),
        }
    }

    fn bot() -> BotSnapshot {
        BotSnapshot {
            profile: BotProfile {
                id: BotId::new("bot_1"),
                name: "alpha".into(),
                role: "assistant".into(),
                description: "the first bot".into(),
                icon: None,
                created_ms: 1_000,
                soul: String::new(),
            },
            state: BotState::Running,
            current_task: Some("shipping".into()),
            progress: Some(0.5),
            session: Some(SessionId::new("ses_1")),
            unread: 2,
        }
    }

    fn approval_prompt() -> ApprovalPrompt {
        ApprovalPrompt {
            approval: ApprovalId::new("apv_1"),
            session: SessionId::new("ses_1"),
            verb: "fs.write".into(),
            resource: "/tmp/work/a.txt".into(),
            reason: "the agent wants to write a file".into(),
            amendment: None,
            preview: None,
        }
    }

    fn activity() -> ActivityEvent {
        ActivityEvent {
            id: "act_1".into(),
            kind: ActivityKind::Ran,
            bot: None,
            parent_agent: None,
            session: SessionId::new("ses_1"),
            turn: Some(TurnId::new("turn_1")),
            call: None,
            summary: "ran the tests".into(),
            resource: Some("cargo test".into()),
            content: None,
            detail: None,
            exit_code: Some(0),
            ok: true,
            duration_ms: Some(1_200),
            metadata: None,
            seq: 7,
        }
    }

    /// One of every variant, with the tag the wire has always used for it.
    fn every_event() -> Vec<(RuntimeEvent, &'static str)> {
        let session_id = SessionId::new("ses_1");
        let turn = TurnId::new("turn_1");
        let call = ToolCallId::new("call_1");
        vec![
            (RuntimeEvent::Status(RuntimeStatus::Active), "status"),
            (RuntimeEvent::Metrics(Metrics::default()), "metrics"),
            (RuntimeEvent::SessionCreated(session()), "session_created"),
            (RuntimeEvent::SessionUpdated(session()), "session_updated"),
            (
                RuntimeEvent::SessionClosed(session_id.clone()),
                "session_closed",
            ),
            (
                RuntimeEvent::UserMessage {
                    session: session_id.clone(),
                    turn: turn.clone(),
                    text: "hello".into(),
                },
                "user_message",
            ),
            (
                RuntimeEvent::StreamStarted {
                    session: session_id.clone(),
                    turn: turn.clone(),
                },
                "stream_started",
            ),
            (
                RuntimeEvent::StreamDelta {
                    session: session_id.clone(),
                    turn: turn.clone(),
                    text: "hel".into(),
                },
                "stream_delta",
            ),
            (
                RuntimeEvent::StreamThinkingDelta {
                    session: session_id.clone(),
                    turn: turn.clone(),
                    text: "thinking".into(),
                },
                "stream_thinking_delta",
            ),
            (
                RuntimeEvent::MessageCommitted {
                    session: session_id.clone(),
                    message: Message::user("hello"),
                },
                "message_committed",
            ),
            (
                RuntimeEvent::ToolStarted {
                    session: session_id.clone(),
                    call: call.clone(),
                    name: "shell.run".into(),
                    summary: "run the tests".into(),
                    resource: "cargo test".into(),
                    arguments: r#"{"command":"cargo test"}"#.into(),
                    cwd: "/tmp/work".into(),
                },
                "tool_started",
            ),
            (
                RuntimeEvent::ToolFinished {
                    session: session_id.clone(),
                    call: call.clone(),
                    name: "shell.run".into(),
                    ok: true,
                    summary: "ran the tests".into(),
                    content: "ok".into(),
                    resource: "cargo test".into(),
                    arguments: r#"{"command":"cargo test"}"#.into(),
                    cwd: "/tmp/work".into(),
                    duration_ms: 1_200,
                },
                "tool_finished",
            ),
            (
                RuntimeEvent::TurnFinished {
                    session: session_id.clone(),
                    turn: turn.clone(),
                    state: TurnState::Idle,
                    outcome: TurnOutcome::Completed,
                },
                "turn_finished",
            ),
            (RuntimeEvent::BotChanged(bot()), "bot_changed"),
            (
                RuntimeEvent::AgentRemoved(BotId::new("bot_1")),
                "agent_removed",
            ),
            (
                RuntimeEvent::HiveRosterChanged(HiveRosterSnapshot {
                    id: HiveRosterId::new("hrost_1"),
                    name: "alpha".into(),
                    members: vec![BotId::new("bot_1")],
                    session: Some(session_id.clone()),
                    paused: false,
                    working: true,
                }),
                "team_changed",
            ),
            (
                RuntimeEvent::TeamRemoved(HiveRosterId::new("hrost_1")),
                "team_removed",
            ),
            (
                RuntimeEvent::TaskChanged(BackgroundTask {
                    id: "task_1".into(),
                    name: "index".into(),
                    session: session_id.clone(),
                    state: TaskState::Running,
                    started_ms: 1_000,
                }),
                "task_changed",
            ),
            (
                RuntimeEvent::ApprovalRequested(approval_prompt()),
                "approval_requested",
            ),
            (
                RuntimeEvent::ModeChanged {
                    session: session_id.clone(),
                    previous: PermissionMode::Ask,
                    mode: PermissionMode::AcceptEdits,
                },
                "mode_changed",
            ),
            (
                RuntimeEvent::ApprovalResolved {
                    approval: ApprovalId::new("apv_1"),
                    allowed: true,
                },
                "approval_resolved",
            ),
            (
                RuntimeEvent::UserQuestion {
                    session: session_id.clone(),
                    question: "which one?".into(),
                    choices: vec!["a".into(), "b".into()],
                    request_id: "req_1".into(),
                },
                "user_question",
            ),
            (
                RuntimeEvent::UserAnswerResolved {
                    request_id: "req_1".into(),
                    answer: "a".into(),
                },
                "user_answer_resolved",
            ),
            (
                RuntimeEvent::McpChanged {
                    configured: 2,
                    connected: 1,
                    tools: 4,
                },
                "mcp_changed",
            ),
            (
                RuntimeEvent::PluginsChanged {
                    installed: 3,
                    loaded: 2,
                },
                "plugins_changed",
            ),
            (
                RuntimeEvent::SkillsChanged {
                    discovered: 5,
                    loaded: 1,
                },
                "skills_changed",
            ),
            (
                RuntimeEvent::ContextCompacted {
                    session: session_id.clone(),
                    folded: 3,
                    kept: 2,
                    before_tokens: 9_000,
                    after_tokens: 4_000,
                    through_seq: 12,
                },
                "context_compacted",
            ),
            (
                RuntimeEvent::ContextPruned {
                    session: session_id.clone(),
                    replaced: 1,
                    saved_tokens: 900,
                },
                "context_pruned",
            ),
            (
                RuntimeEvent::ContextMetered {
                    session: session_id.clone(),
                    meter: ContextMeter {
                        window: 128_000,
                        usable: 100_000,
                        used: 4_000,
                        measured: false,
                        limits_assumed: false,
                        output_reserve: 8_000,
                        overhead: 2_000,
                        parts: vec![ContextPart::new("system", 2_000)],
                    },
                },
                "context_metered",
            ),
            (
                RuntimeEvent::ModelsListed {
                    models: vec!["test-model".into()],
                    error: None,
                },
                "models_listed",
            ),
            (
                RuntimeEvent::Notice {
                    level: NoticeLevel::Warn,
                    text: "heads up".into(),
                },
                "notice",
            ),
            (
                RuntimeEvent::PlanUpdated {
                    session: session_id.clone(),
                    plan: PlanView {
                        steps: vec![PlanStepView {
                            title: "ship it".into(),
                            status: "in_progress".into(),
                        }],
                    },
                },
                "plan_updated",
            ),
            (
                RuntimeEvent::Error {
                    text: "it broke".into(),
                },
                "error",
            ),
            (RuntimeEvent::Shutdown, "shutdown"),
            (RuntimeEvent::Activity(activity()), "activity"),
        ]
    }

    #[test]
    fn every_event_variant_round_trips_through_json() {
        let events = every_event();
        for (source, tag) in &events {
            let wire = WireEvent::from(source);
            let line = serde_json::to_string(&wire).expect("an event must serialize");
            let decoded: WireEvent = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("`{tag}` did not decode: {e}"));
            assert_eq!(
                decoded, wire,
                "`{tag}` did not survive a round trip: {line}"
            );
            assert_eq!(decoded.ts_ms, wire.ts_ms, "`{tag}` kept its timestamp");
            assert!(decoded.ts_ms > 0, "`{tag}` was stamped");
        }
        assert_eq!(
            events.len(),
            35,
            "every RuntimeEvent variant is covered exactly once"
        );
    }

    /// A remote view has to be able to tell a cut-off answer from a finished one. The session's
    /// `state` cannot say it — both end `Idle` — so the wire carries the typed outcome too.
    #[test]
    fn a_finished_turn_carries_its_verdict_over_the_wire() {
        let event = RuntimeEvent::TurnFinished {
            session: SessionId::new("ses_1"),
            turn: TurnId::new("turn_1"),
            state: TurnState::Idle,
            outcome: TurnOutcome::Truncated,
        };
        let wire = WireEvent::from(&event);
        match &wire.event {
            EventKind::TurnFinished { outcome, state, .. } => {
                assert_eq!(*outcome, TurnOutcome::Truncated);
                assert_eq!(
                    *state,
                    TurnState::Idle,
                    "the state is activity, and says nothing about the verdict"
                );
            }
            other => panic!("a finished turn projected as {other:?}"),
        }
        let line = serde_json::to_string(&wire).expect("a wire event serialises");
        assert!(
            line.contains("\"outcome\":\"truncated\""),
            "the verdict is on the wire, not inferred by the client: {line}"
        );
    }

    #[test]
    fn stream_deltas_carry_the_session_and_turn_ids() {
        let session = SessionId::new("ses_1");
        let turn = TurnId::new("turn_1");
        let delta = RuntimeEvent::StreamDelta {
            session: session.clone(),
            turn: turn.clone(),
            text: "hello".into(),
        };
        assert_eq!(event_session(&delta), Some(&session));

        let row = event(&delta);
        assert_eq!(row["type"], "stream_delta");
        assert_eq!(row["session"], "ses_1");
        assert_eq!(row["turn"], "turn_1");
        assert_eq!(row["text"], "hello");
        assert!(row["ts_ms"].as_u64().unwrap() > 0);

        let wire: WireEvent = serde_json::from_value(row).unwrap();
        match wire.event {
            EventKind::StreamDelta {
                session,
                turn,
                text,
            } => {
                assert_eq!(session.as_str(), "ses_1");
                assert_eq!(turn.as_str(), "turn_1");
                assert_eq!(text, "hello");
            }
            other => panic!("a delta decoded as {other:?}"),
        }
    }

    #[test]
    fn tool_events_name_the_tool_and_carry_its_arguments() {
        let started = event(&RuntimeEvent::ToolStarted {
            session: SessionId::new("ses_1"),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            summary: "run the tests".into(),
            resource: "cargo test".into(),
            arguments: r#"{"command":"cargo test"}"#.into(),
            cwd: "/tmp/work".into(),
        });
        assert_eq!(started["type"], "tool_started");
        assert_eq!(started["name"], "shell.run");
        assert_eq!(started["arguments"], r#"{"command":"cargo test"}"#);
        assert_eq!(started["cwd"], "/tmp/work");

        let finished = event(&RuntimeEvent::ToolFinished {
            session: SessionId::new("ses_1"),
            call: ToolCallId::new("call_1"),
            name: "shell.run".into(),
            ok: true,
            summary: "ran the tests".into(),
            content: "ok".into(),
            resource: "cargo test".into(),
            arguments: r#"{"command":"cargo test"}"#.into(),
            cwd: "/tmp/work".into(),
            duration_ms: 1_200,
        });
        assert_eq!(finished["type"], "tool_finished");
        assert_eq!(finished["name"], "shell.run");
        assert_eq!(finished["ok"], true);
        assert_eq!(finished["arguments"], r#"{"command":"cargo test"}"#);
        assert_eq!(finished["duration_ms"], 1_200);
    }

    #[test]
    fn the_json_tags_are_stable_snake_case() {
        let tags: Vec<&str> = every_event().iter().map(|(_, tag)| *tag).collect();
        assert_eq!(
            tags,
            vec![
                "status",
                "metrics",
                "session_created",
                "session_updated",
                "session_closed",
                "user_message",
                "stream_started",
                "stream_delta",
                "stream_thinking_delta",
                "message_committed",
                "tool_started",
                "tool_finished",
                "turn_finished",
                "bot_changed",
                "agent_removed",
                "team_changed",
                "team_removed",
                "task_changed",
                "approval_requested",
                "mode_changed",
                "approval_resolved",
                "user_question",
                "user_answer_resolved",
                "mcp_changed",
                "plugins_changed",
                "skills_changed",
                "context_compacted",
                "context_pruned",
                "context_metered",
                "models_listed",
                "notice",
                "plan_updated",
                "error",
                "shutdown",
                "activity",
            ],
            "a tag rename is a wire break, so it has to be a deliberate edit here"
        );
        for (source, tag) in every_event() {
            let written = event(&source);
            assert_eq!(written["type"], tag, "the wire tag must match the table");
            let text = tag.as_bytes();
            assert!(
                text.iter().all(|byte| byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || *byte == b'_'),
                "`{tag}` must be snake case"
            );
        }
        assert_eq!(
            event(&RuntimeEvent::Shutdown)["type"],
            "shutdown",
            "the tag is written as data, not inferred from the enum name"
        );
    }

    #[test]
    fn an_unknown_field_from_a_newer_server_does_not_break_a_reader() {
        let line = r#"{"type":"stream_delta","session":"ses_1","turn":"turn_1","text":"hi","focus":true,"ts_ms":5}"#;
        let wire: WireEvent = serde_json::from_str(line).unwrap();
        match wire.event {
            EventKind::StreamDelta { session, text, .. } => {
                assert_eq!(session.as_str(), "ses_1");
                assert_eq!(text, "hi");
            }
            other => panic!("a delta decoded as {other:?}"),
        }
        assert_eq!(wire.ts_ms, 5);
    }

    #[test]
    fn a_global_event_has_no_session_and_a_shutdown_is_serializable() {
        let shutdown = RuntimeEvent::Shutdown;
        assert!(event_session(&shutdown).is_none());
        assert_eq!(event(&shutdown)["type"], "shutdown");

        let lagged = WireEvent::lagged(4);
        let line = serde_json::to_string(&lagged).unwrap();
        let decoded: WireEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(decoded.event, EventKind::Lagged { missed: 4 });
        assert!(decoded.ts_ms > 0);
    }

    #[test]
    fn the_summarised_rows_keep_the_fields_a_remote_view_draws() {
        let row = event(&RuntimeEvent::SessionCreated(session()));
        assert_eq!(row["type"], "session_created");
        assert_eq!(row["session"], "ses_1");
        assert_eq!(row["title"], "the first session");
        assert_eq!(row["cwd"], "/tmp/work");
        assert_eq!(row["messages"], 1, "a row carries the count, not the text");
        assert_eq!(
            row["bot"],
            Value::Null,
            "no bot is null, not an empty string"
        );

        let bot = event(&RuntimeEvent::BotChanged(bot()));
        assert_eq!(bot["type"], "bot_changed");
        assert_eq!(bot["bot"], "bot_1");
        assert_eq!(bot["task"], "shipping");

        let approval = approval(&approval_prompt());
        assert_eq!(approval["approval"], "apv_1");
        assert_eq!(approval["verb"], "fs.write");
    }
}
