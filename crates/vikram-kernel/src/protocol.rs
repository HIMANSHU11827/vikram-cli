//! Typed submission, operation, outcome, and event protocol for `vikram-kernel`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    Steer,
    Queue,
    Control,
}

impl DeliveryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Queue => "queue",
            Self::Control => "control",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "steer" => Some(Self::Steer),
            "queue" => Some(Self::Queue),
            "control" => Some(Self::Control),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub media_type: String,
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    AllowAlways,
    Deny { reason: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Submission {
    pub id: String,
    pub session_id: String,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<crate::capability::CapabilityLease>,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    UserPrompt {
        text: String,
        delivery: DeliveryMode,
    },
    UserPromptMultimodal {
        text: String,
        images: Vec<ImageAttachment>,
        delivery: DeliveryMode,
    },
    AnswerAskUser {
        request_id: String,
        answer: String,
    },
    Steer {
        text: String,
    },
    Interrupt,
    ResolveAwakeable {
        awakeable_id: String,
        payload: serde_json::Value,
    },
    Approve {
        request_id: String,
        decision: ApprovalDecision,
    },
    CompactNow,
    BackgroundActiveTool,
    SetAutoCompact {
        enabled: bool,
        threshold_tokens: Option<usize>,
    },
    Rewind {
        target_step_seq: Option<u64>,
    },
    Branch {
        new_session_id: String,
        from_step_seq: Option<u64>,
    },
    Shutdown,
}

/// Normalized token accounting, matching OpenCode's contract:
///
/// - `input_tokens` is fresh (non-cached) input.
/// - `output_tokens` is visible output, excluding reasoning.
/// - `reasoning_tokens` is the subset of total output spent on reasoning.
/// - `cache_read_tokens` and `cache_write_tokens` are separate prompt slices.
///
/// Invariant: `input + cache_read + cache_write` is the total prompt, and
/// `input + output + reasoning + cache_read + cache_write` is the total billable
/// token count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    pub fn saturating_add(&self, other: &Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_add(other.reasoning_tokens),
            cache_read_tokens: self
                .cache_read_tokens
                .saturating_add(other.cache_read_tokens),
            cache_write_tokens: self
                .cache_write_tokens
                .saturating_add(other.cache_write_tokens),
        }
    }

    /// Total prompt/context tokens: fresh input plus cache reads and writes.
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// Total output tokens: visible output plus reasoning.
    pub fn total_output_tokens(&self) -> u64 {
        self.output_tokens.saturating_add(self.reasoning_tokens)
    }

    /// Total billable tokens across input, output (including reasoning), and cache.
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens()
            .saturating_add(self.total_output_tokens())
    }

    /// Share of prompt tokens served from cache, in percent (`0.0` when empty).
    pub fn cache_read_rate_pct(&self) -> f64 {
        let prompt = self.prompt_tokens();
        if prompt == 0 {
            0.0
        } else {
            self.cache_read_tokens as f64 / prompt as f64 * 100.0
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    BudgetExhausted { reason: String },
    Cancelled,
    Refused,
    Failed { error: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityType {
    Agent,
    Bot,
    Hive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Thinking,
    Planning,
    Searching,
    Reading,
    Analyzing,
    Coding,
    Working,
    Executing,
    Delegating,
    Deploying,
    Standby,
    WaitingInput,
    Completed,
    Failed,
    Cancelled,
}

impl ActivityState {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Thinking
                | Self::Planning
                | Self::Searching
                | Self::Reading
                | Self::Analyzing
                | Self::Coding
                | Self::Working
                | Self::Executing
                | Self::Delegating
                | Self::Deploying
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Planning => "planning",
            Self::Searching => "searching",
            Self::Reading => "reading",
            Self::Analyzing => "analyzing",
            Self::Coding => "coding",
            Self::Working => "working",
            Self::Executing => "executing",
            Self::Delegating => "delegating",
            Self::Deploying => "deploying",
            Self::Standby => "standby",
            Self::WaitingInput => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityActivityEvent {
    pub entity_id: String,
    pub display_name: String,
    pub entity_type: EntityType,
    pub activity: ActivityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistryChangeKind {
    Created,
    Updated,
    Removed,
}

pub fn activity_for_tool(tool: &str, display_name: &str) -> ActivityState {
    if matches!(tool, "web.search" | "session.search" | "memory.search")
        || tool.starts_with("search.")
    {
        ActivityState::Searching
    } else if tool.starts_with("lsp.") {
        ActivityState::Analyzing
    } else if matches!(tool, "git.branch" | "git.commit")
        || tool.starts_with("browser.")
        || tool.starts_with("computer.")
    {
        ActivityState::Working
    } else if matches!(tool, "fs.read" | "fs.list" | "output.read" | "system.info")
        || tool.starts_with("git.")
        || tool.starts_with("code.")
        || tool.starts_with("db.")
    {
        ActivityState::Reading
    } else if tool == "plan.update" || tool.starts_with("ticket.") {
        ActivityState::Planning
    } else if matches!(tool, "fs.write" | "fs.edit" | "fs.patch" | "fs.apply_patch") {
        ActivityState::Coding
    } else if matches!(tool, "fs.delete" | "fs.move") || tool.starts_with("checkpoint.") {
        ActivityState::Working
    } else if matches!(tool, "shell.run" | "shell.exec") || tool.starts_with("process.") {
        let lower = display_name.to_ascii_lowercase();
        if lower.contains("devops") || lower.contains("deploy") {
            ActivityState::Deploying
        } else {
            ActivityState::Executing
        }
    } else if tool.starts_with("subagent.") || tool.starts_with("bot.") || tool.starts_with("hive.")
    {
        ActivityState::Delegating
    } else {
        ActivityState::Working
    }
}

pub fn classify_session_entity(session_id: &str) -> (EntityType, String, String) {
    if let Some(rest) = session_id.strip_prefix("bot-chat-") {
        let name = rest.split("--").next().unwrap_or(rest);
        return (EntityType::Bot, name.to_owned(), name.to_owned());
    }
    if session_id.starts_with("bot-") {
        let stripped = strip_worker_prefix_and_id(session_id, "bot-");
        return (EntityType::Bot, stripped.clone(), stripped);
    }
    if session_id.starts_with("subagent-") {
        let stripped = strip_worker_prefix_and_id(session_id, "subagent-");
        return (EntityType::Agent, session_id.to_owned(), stripped);
    }
    if session_id.starts_with("verifier-") {
        return (
            EntityType::Agent,
            session_id.to_owned(),
            "verifier".to_owned(),
        );
    }
    if let Some(rest) = session_id.strip_prefix("hive-chat-") {
        let id = rest.split("--").next().unwrap_or(rest);
        return (EntityType::Hive, id.to_owned(), id.to_owned());
    }
    (
        EntityType::Agent,
        session_id.to_owned(),
        "vikram".to_owned(),
    )
}

fn strip_worker_prefix_and_id(session_id: &str, prefix: &str) -> String {
    let rest = session_id.strip_prefix(prefix).unwrap_or(session_id);
    let mut trimmed = rest;
    while let Some((head, tail)) = trimmed.rsplit_once('-') {
        if !head.is_empty() && tail.len() >= 4 && tail.chars().all(|c| c.is_ascii_hexdigit()) {
            trimmed = head;
        } else {
            break;
        }
    }
    if let Some((head, tail)) = trimmed.rsplit_once('_')
        && !head.is_empty()
        && tail.len() >= 4
        && tail.chars().all(|c| c.is_ascii_hexdigit())
    {
        trimmed = head;
    }
    if trimmed.is_empty() {
        rest.to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub session_id: String,
    pub epoch: u64,
    pub ts_ms: u64,
    pub msg: EventMsg,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventMsg {
    UserPrompt {
        text: String,
    },
    TurnStarted,
    StepStarted {
        step: u32,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCallStarted {
        call_id: String,
        tool: String,
        effect_class: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_preview: Option<String>,
    },
    ToolCallCompleted {
        call_id: String,
        tool: String,
        ok: bool,
        duration_ms: u64,
        artifact_uri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_preview: Option<String>,
    },
    ToolCallAborted {
        call_id: String,
        tool: String,
        reason: String,
    },
    ApprovalRequested {
        request_id: String,
        tool: String,
        preview: String,
    },
    AskUserRequested {
        request_id: String,
        question: String,
        choices: Vec<String>,
    },
    AwakeableSuspended {
        awakeable_id: String,
        label: String,
    },
    AwakeableResolved {
        awakeable_id: String,
    },
    ContextCompacted {
        node_id: String,
        folded_messages: usize,
        saved_chars: usize,
    },
    CacheBreakDetected {
        step: u32,
        previous_hash: String,
        current_hash: String,
    },
    StopVetoed {
        gate: String,
        reason: String,
    },
    TurnFinished {
        outcome: TurnOutcome,
        usage: TokenUsage,
    },
    BeliefUpdated {
        version: u64,
    },
    EntityActivity(EntityActivityEvent),
    RegistryChanged {
        entity_type: EntityType,
        entity_id: String,
        name: String,
        change: RegistryChangeKind,
    },
    LiveViewportUpdated {
        #[serde(rename = "viewport_kind")]
        kind: String,
        title: String,
        action: String,
        width: u16,
        height: u16,
        rgb: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_path: Option<String>,
    },
    LiveViewportClosed,
    Error {
        message: String,
    },
    AmbientSignalPromoted {
        signal_id: String,
        source: String,
        summary: String,
        urgency: u8,
    },
    TaskUpdated {
        task_id: String,
        title: String,
        state: String,
        error: Option<String>,
    },
    /// A scheduled reminder/commitment came due (P1-C). The task record with kind
    /// `reminder` is written by the same delivery call.
    ReminderDue {
        commitment_id: String,
        text: String,
        due_at: i64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_usage_saturating_add_handles_overflow() {
        let a = TokenUsage {
            input_tokens: u64::MAX - 5,
            output_tokens: 10,
            reasoning_tokens: u64::MAX - 2,
            cache_read_tokens: 20,
            cache_write_tokens: 30,
        };
        let b = TokenUsage {
            input_tokens: 100,
            output_tokens: 15,
            reasoning_tokens: 4,
            cache_read_tokens: 5,
            cache_write_tokens: 7,
        };
        let sum = a.saturating_add(&b);
        assert_eq!(sum.input_tokens, u64::MAX);
        assert_eq!(sum.output_tokens, 25);
        assert_eq!(sum.reasoning_tokens, u64::MAX);
        assert_eq!(sum.cache_read_tokens, 25);
        assert_eq!(sum.cache_write_tokens, 37);
    }

    #[test]
    fn token_usage_normalizes_totals_and_cache_rate() {
        let usage = TokenUsage {
            input_tokens: 24,
            output_tokens: 30,
            reasoning_tokens: 5,
            cache_read_tokens: 96,
            cache_write_tokens: 0,
        };
        // Fresh input + cache read/write is the prompt; 96 / 120 is 80% cache hit.
        assert_eq!(usage.prompt_tokens(), 120);
        assert_eq!(usage.total_output_tokens(), 35);
        assert_eq!(usage.total_tokens(), 155);
        assert!((usage.cache_read_rate_pct() - 80.0).abs() < 1e-9);
        assert_eq!(TokenUsage::default().cache_read_rate_pct(), 0.0);
    }

    #[test]
    fn token_usage_json_defaults_reasoning_for_older_records() {
        let parsed: TokenUsage = serde_json::from_str(
            r#"{"input_tokens":10,"output_tokens":2,"cache_read_tokens":3,"cache_write_tokens":4}"#,
        )
        .unwrap();
        assert_eq!(parsed.reasoning_tokens, 0);
        assert_eq!(parsed.total_tokens(), 19);
        let round: TokenUsage = serde_json::from_str(
            &serde_json::to_string(&TokenUsage {
                input_tokens: 1,
                output_tokens: 2,
                reasoning_tokens: 3,
                cache_read_tokens: 4,
                cache_write_tokens: 5,
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(round.reasoning_tokens, 3);
    }

    #[test]
    fn protocol_types_round_trip_json() {
        let sub = Submission {
            id: "sub-1".into(),
            session_id: "ses-1".into(),
            epoch: 3,
            lease: None,
            op: Op::UserPrompt {
                text: "hello".into(),
                delivery: DeliveryMode::Steer,
            },
        };
        let raw = serde_json::to_string(&sub).unwrap();
        let parsed: Submission = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, sub);

        for op in [
            Op::BackgroundActiveTool,
            Op::SetAutoCompact {
                enabled: true,
                threshold_tokens: Some(32_000),
            },
            Op::SetAutoCompact {
                enabled: false,
                threshold_tokens: None,
            },
        ] {
            let sub_op = Submission {
                id: "sub-op".into(),
                session_id: "ses-1".into(),
                epoch: 4,
                lease: None,
                op,
            };
            let op_raw = serde_json::to_string(&sub_op).unwrap();
            let op_parsed: Submission = serde_json::from_str(&op_raw).unwrap();
            assert_eq!(op_parsed, sub_op);
        }

        let evt = Event {
            seq: 7,
            session_id: "ses-1".into(),
            epoch: 3,
            ts_ms: 1_700_000_000_000,
            msg: EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: TokenUsage::default(),
            },
        };
        let evt_raw = serde_json::to_string(&evt).unwrap();
        let evt_parsed: Event = serde_json::from_str(&evt_raw).unwrap();
        assert_eq!(evt_parsed, evt);
    }

    #[test]
    fn entity_activity_and_registry_changed_round_trip_json() {
        let activity_evt = Event {
            seq: 8,
            session_id: "bot-coder-550e8400-e29b-41d4-a716-446655440000".into(),
            epoch: 1,
            ts_ms: 1_700_000_000_123,
            msg: EventMsg::EntityActivity(EntityActivityEvent {
                entity_id: "coder".into(),
                display_name: "coder".into(),
                entity_type: EntityType::Bot,
                activity: ActivityState::Coding,
                task: Some("fs.edit src/main.rs".into()),
                timestamp_ms: 1_700_000_000_123,
            }),
        };
        let raw = serde_json::to_string(&activity_evt).unwrap();
        let parsed: Event = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, activity_evt);

        let reg_evt = Event {
            seq: 9,
            session_id: "registry".into(),
            epoch: 0,
            ts_ms: 1_700_000_000_456,
            msg: EventMsg::RegistryChanged {
                entity_type: EntityType::Hive,
                entity_id: "hive-1".into(),
                name: "review-hive".into(),
                change: RegistryChangeKind::Created,
            },
        };
        let raw_reg = serde_json::to_string(&reg_evt).unwrap();
        let parsed_reg: Event = serde_json::from_str(&raw_reg).unwrap();
        assert_eq!(parsed_reg, reg_evt);
    }

    #[test]
    fn activity_state_helpers_and_classification() {
        assert!(ActivityState::Thinking.is_active());
        assert!(ActivityState::Deploying.is_active());
        assert!(!ActivityState::Standby.is_active());
        assert!(!ActivityState::WaitingInput.is_active());
        assert!(!ActivityState::Completed.is_active());
        assert!(!ActivityState::Failed.is_active());
        assert!(!ActivityState::Cancelled.is_active());

        assert_eq!(ActivityState::WaitingInput.label(), "waiting");
        assert_eq!(ActivityState::Deploying.label(), "deploying");

        assert_eq!(
            activity_for_tool("web.search", "vikram"),
            ActivityState::Searching
        );
        assert_eq!(
            activity_for_tool("search.grep", "vikram"),
            ActivityState::Searching
        );
        assert_eq!(
            activity_for_tool("fs.read", "vikram"),
            ActivityState::Reading
        );
        assert_eq!(
            activity_for_tool("git.diff", "vikram"),
            ActivityState::Reading
        );
        assert_eq!(
            activity_for_tool("plan.update", "vikram"),
            ActivityState::Planning
        );
        assert_eq!(
            activity_for_tool("fs.apply_patch", "vikram"),
            ActivityState::Coding
        );
        assert_eq!(
            activity_for_tool("checkpoint.save", "vikram"),
            ActivityState::Working
        );
        assert_eq!(
            activity_for_tool("shell.run", "vikram"),
            ActivityState::Executing
        );
        assert_eq!(
            activity_for_tool("shell.run", "devops-bot"),
            ActivityState::Deploying
        );
        assert_eq!(
            activity_for_tool("process.start", "DeployAgent"),
            ActivityState::Deploying
        );
        assert_eq!(
            activity_for_tool("subagent.spawn", "vikram"),
            ActivityState::Delegating
        );
        assert_eq!(
            activity_for_tool("bot.run", "vikram"),
            ActivityState::Delegating
        );
        assert_eq!(
            activity_for_tool("hive.message", "vikram"),
            ActivityState::Delegating
        );
        assert_eq!(
            activity_for_tool("custom.tool", "vikram"),
            ActivityState::Working
        );
        assert_eq!(
            activity_for_tool("browser.navigate", "vikram"),
            ActivityState::Working
        );
        assert_eq!(
            activity_for_tool("computer.click", "vikram"),
            ActivityState::Working
        );
        assert_eq!(
            activity_for_tool("code.symbols", "vikram"),
            ActivityState::Reading
        );
        assert_eq!(
            activity_for_tool("system.info", "vikram"),
            ActivityState::Reading
        );
        assert_eq!(
            activity_for_tool("git.branch", "vikram"),
            ActivityState::Working
        );
        assert_eq!(
            activity_for_tool("git.commit", "vikram"),
            ActivityState::Working
        );

        assert_eq!(
            classify_session_entity("bot-chat-coder"),
            (EntityType::Bot, "coder".into(), "coder".into())
        );
        assert_eq!(
            classify_session_entity("bot-chat-coder--2"),
            (EntityType::Bot, "coder".into(), "coder".into())
        );
        assert_eq!(
            classify_session_entity("bot-coder-550e8400-e29b-41d4-a716-446655440000"),
            (EntityType::Bot, "coder".into(), "coder".into())
        );
        assert_eq!(
            classify_session_entity("subagent-researcher-deadbeef"),
            (
                EntityType::Agent,
                "subagent-researcher-deadbeef".into(),
                "researcher".into()
            )
        );
        assert_eq!(
            classify_session_entity("verifier-550e8400-e29b-41d4-a716-446655440000"),
            (
                EntityType::Agent,
                "verifier-550e8400-e29b-41d4-a716-446655440000".into(),
                "verifier".into()
            )
        );
        assert_eq!(
            classify_session_entity("hive-chat-core-team"),
            (EntityType::Hive, "core-team".into(), "core-team".into())
        );
        assert_eq!(
            classify_session_entity("hive-chat-berry--3"),
            (EntityType::Hive, "berry".into(), "berry".into())
        );
        assert_eq!(
            classify_session_entity("tui-main-1"),
            (EntityType::Agent, "tui-main-1".into(), "vikram".into())
        );
    }

    #[test]
    fn live_viewport_events_round_trip_json() {
        let updated = Event {
            seq: 10,
            session_id: "ses-1".into(),
            epoch: 1,
            ts_ms: 1_700_000_000_789,
            msg: EventMsg::LiveViewportUpdated {
                kind: "browser".into(),
                title: "Example Page".into(),
                action: "Navigate https://example.com".into(),
                width: 2,
                height: 2,
                rgb: vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
                image_path: Some("/tmp/example.png".into()),
            },
        };
        let raw_updated = serde_json::to_string(&updated).unwrap();
        let parsed_updated: Event = serde_json::from_str(&raw_updated).unwrap();
        assert_eq!(parsed_updated, updated);

        let closed = Event {
            seq: 11,
            session_id: "ses-1".into(),
            epoch: 1,
            ts_ms: 1_700_000_000_790,
            msg: EventMsg::LiveViewportClosed,
        };
        let raw_closed = serde_json::to_string(&closed).unwrap();
        let parsed_closed: Event = serde_json::from_str(&raw_closed).unwrap();
        assert_eq!(parsed_closed, closed);
    }

    #[test]
    fn multimodal_allow_always_and_ask_user_round_trip_json() {
        let img = ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
            label: Some("screenshot.png".into()),
        };
        let img_no_label = ImageAttachment {
            media_type: "image/jpeg".into(),
            data_base64: "/9j/4AAQ".into(),
            label: None,
        };
        assert!(
            !serde_json::to_string(&img_no_label)
                .unwrap()
                .contains("label")
        );

        for op in [
            Op::UserPromptMultimodal {
                text: "describe this".into(),
                images: vec![img, img_no_label],
                delivery: DeliveryMode::Queue,
            },
            Op::AnswerAskUser {
                request_id: "ask-1".into(),
                answer: "option A".into(),
            },
            Op::Approve {
                request_id: "req-1".into(),
                decision: ApprovalDecision::AllowAlways,
            },
        ] {
            let sub = Submission {
                id: "sub-mm".into(),
                session_id: "ses-1".into(),
                epoch: 2,
                lease: None,
                op,
            };
            let raw = serde_json::to_string(&sub).unwrap();
            let parsed: Submission = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed, sub);
        }

        let ask_evt = Event {
            seq: 12,
            session_id: "ses-1".into(),
            epoch: 2,
            ts_ms: 1_700_000_000_999,
            msg: EventMsg::AskUserRequested {
                request_id: "ask-1".into(),
                question: "Which target?".into(),
                choices: vec!["option A".into(), "option B".into()],
            },
        };
        let raw_evt = serde_json::to_string(&ask_evt).unwrap();
        let parsed_evt: Event = serde_json::from_str(&raw_evt).unwrap();
        assert_eq!(parsed_evt, ask_evt);
    }
}
