//! Stateless companion / desktop pet state machine folding kernel belief snapshots,
//! talker activity, and proactive gate decisions into UI-ready `PetFrame`s.

use crate::gate::GateDecision;
use crate::talker::TalkerState;
use serde::{Deserialize, Serialize};
use vikram_kernel::{BeliefSnapshot, EventMsg, SessionState, TurnOutcome};

/// Emotional / activity mood rendered by the desktop companion or status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PetMood {
    #[default]
    Calm,
    Listening,
    Thinking,
    Working,
    Alert,
    Happy,
    Sleeping,
}

/// A screen point the companion is pointing at while it waits for the user to
/// confirm (Roamies' ask-about-an-area: point first, act only after the click).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointTarget {
    pub label: String,
    pub x: i32,
    pub y: i32,
}

/// Complete renderable frame produced by `PetStateMachine`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PetFrame {
    pub mood: PetMood,
    pub animation: String,
    pub badge: Option<String>,
    pub active_sessions: usize,
    pub pending_approvals: usize,
    pub speech_bubble: Option<String>,
    #[serde(default)]
    pub point_target: Option<PointTarget>,
    #[serde(default)]
    pub answer_card: Option<String>,
    pub version: u64,
}

const MAX_STREAM_BUFFER_CHARS: usize = 120;

/// Companion / desktop pet state machine supporting both pure stateless folds and
/// incremental kernel `EventMsg` updates.
#[derive(Debug, Default, Clone)]
pub struct PetStateMachine {
    last_talker_state: TalkerState,
    last_gate: Option<GateDecision>,
    stream_buffer: String,
    pending_point: Option<PointTarget>,
    answer_card: Option<String>,
}

impl PetStateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_talker_state(&mut self, talker_state: TalkerState) {
        self.last_talker_state = talker_state;
    }

    pub fn set_gate_decision(&mut self, gate: Option<GateDecision>) {
        self.last_gate = gate;
    }

    fn push_stream_delta(&mut self, delta: &str) {
        self.stream_buffer.push_str(delta);
        let char_count = self.stream_buffer.chars().count();
        if char_count > MAX_STREAM_BUFFER_CHARS {
            let drop_count = char_count - MAX_STREAM_BUFFER_CHARS;
            if let Some((byte_idx, _)) = self.stream_buffer.char_indices().nth(drop_count) {
                self.stream_buffer.drain(..byte_idx);
            }
        }
    }

    /// Pure stateless fold mapping `(BeliefSnapshot, TalkerState, Option<&GateDecision>)`
    /// into a deterministic `PetFrame`.
    pub fn compute_frame(
        belief: &BeliefSnapshot,
        talker_state: TalkerState,
        gate: Option<&GateDecision>,
    ) -> PetFrame {
        let active_sessions = belief
            .active_sessions
            .values()
            .filter(|s| {
                !matches!(
                    s.state,
                    SessionState::Idle | SessionState::Completed | SessionState::Failed
                )
            })
            .count();

        let waiting_approval_count = belief
            .active_sessions
            .values()
            .filter(|s| s.state == SessionState::WaitingApproval)
            .count();
        let pending_approvals = belief.pending_awakeables.len().max(waiting_approval_count);

        let any_tools_active = belief
            .active_sessions
            .values()
            .any(|s| s.state == SessionState::Running && !s.active_tools.is_empty());

        let (mut mood, mut animation, mut badge, mut speech_bubble) =
            if let Some(GateDecision::InterruptNow {
                prompt, priority, ..
            }) = gate
            {
                (
                    PetMood::Alert,
                    "alert_pulse".to_owned(),
                    Some(format!("P{priority}")),
                    Some(prompt.clone()),
                )
            } else if pending_approvals > 0
                && !matches!(talker_state, TalkerState::Listening | TalkerState::Flushing)
            {
                let label = belief
                    .pending_awakeables
                    .first()
                    .map(|a| a.label.clone())
                    .filter(|s| !s.is_empty());
                (
                    PetMood::Alert,
                    "waiting_approval".to_owned(),
                    Some(format!("{pending_approvals} pending")),
                    label,
                )
            } else {
                match talker_state {
                    TalkerState::Listening => {
                        (PetMood::Listening, "ears_perk".to_owned(), None, None)
                    }
                    TalkerState::Flushing => (
                        PetMood::Alert,
                        "barge_in_flush".to_owned(),
                        Some("flushing".to_owned()),
                        None,
                    ),
                    TalkerState::FastDispatch => (
                        PetMood::Thinking,
                        "fast_dispatch".to_owned(),
                        Some("dispatch".to_owned()),
                        None,
                    ),
                    TalkerState::Speaking => (PetMood::Happy, "speaking".to_owned(), None, None),
                    TalkerState::Idle => {
                        if active_sessions > 0 {
                            if any_tools_active {
                                (PetMood::Working, "typing_tools".to_owned(), None, None)
                            } else {
                                (PetMood::Thinking, "thinking_orbit".to_owned(), None, None)
                            }
                        } else if let Some(last) = belief.recent_outcomes.last() {
                            match &last.outcome {
                                TurnOutcome::Completed => {
                                    (PetMood::Happy, "idle_happy".to_owned(), None, None)
                                }
                                TurnOutcome::Failed { error } => (
                                    PetMood::Alert,
                                    "error_blink".to_owned(),
                                    Some("failed".to_owned()),
                                    Some(truncate_text(error, 120)),
                                ),
                                TurnOutcome::BudgetExhausted { reason } => (
                                    PetMood::Alert,
                                    "error_blink".to_owned(),
                                    Some("budget".to_owned()),
                                    Some(truncate_text(reason, 120)),
                                ),
                                TurnOutcome::Cancelled | TurnOutcome::Refused => {
                                    (PetMood::Calm, "idle_calm".to_owned(), None, None)
                                }
                            }
                        } else {
                            (PetMood::Sleeping, "sleeping_breathe".to_owned(), None, None)
                        }
                    }
                }
            };

        // Overlay non-interrupting gate cues when not already interrupting
        if let Some(decision) = gate {
            match decision {
                GateDecision::InterruptNow { .. } => {}
                GateDecision::AmbientSurface {
                    badge: gate_badge,
                    mood_hint,
                } => {
                    badge = Some(gate_badge.clone());
                    if matches!(mood, PetMood::Sleeping | PetMood::Calm) {
                        mood = parse_mood_hint(mood_hint);
                        animation = format!("ambient_{}", mood_hint.to_ascii_lowercase());
                    }
                }
                GateDecision::BatchDigest { item_summary } => {
                    if badge.is_none() {
                        badge = Some("digest".to_owned());
                    }
                    if speech_bubble.is_none() {
                        speech_bubble = Some(truncate_text(item_summary, 120));
                    }
                    if mood == PetMood::Sleeping {
                        mood = PetMood::Calm;
                        animation = "idle_calm".to_owned();
                    }
                }
                GateDecision::Silence { .. } => {
                    if active_sessions == 0
                        && pending_approvals == 0
                        && talker_state == TalkerState::Idle
                    {
                        mood = PetMood::Sleeping;
                        animation = "sleeping_breathe".to_owned();
                    }
                }
            }
        }

        PetFrame {
            mood,
            animation,
            badge,
            active_sessions,
            pending_approvals,
            speech_bubble,
            point_target: None,
            answer_card: None,
            version: belief.version,
        }
    }

    /// Point at a screen target and wait: sets the pointer state without acting.
    pub fn point_and_wait(&mut self, target: PointTarget, belief: &BeliefSnapshot) -> PetFrame {
        self.pending_point = Some(target);
        let mut frame = Self::compute_frame(belief, self.last_talker_state, self.last_gate.as_ref());
        frame.point_target = self.pending_point.clone();
        frame.answer_card = self.answer_card.clone();
        frame
    }

    /// The user confirmed the pointed target; returns it and clears the wait.
    pub fn confirm_point(&mut self) -> Option<PointTarget> {
        self.pending_point.take()
    }

    /// Show an answer card beside the companion's work.
    pub fn show_answer_card(&mut self, text: impl AsRef<str>, belief: &BeliefSnapshot) -> PetFrame {
        self.answer_card = Some(truncate_text(text.as_ref(), MAX_STREAM_BUFFER_CHARS * 2));
        let mut frame = Self::compute_frame(belief, self.last_talker_state, self.last_gate.as_ref());
        frame.point_target = self.pending_point.clone();
        frame.answer_card = self.answer_card.clone();
        frame
    }

    pub fn clear_answer_card(&mut self) {
        self.answer_card = None;
    }

    /// Fold an incoming kernel `EventMsg` alongside the latest `BeliefSnapshot` into a `PetFrame`.
    /// First frame after startup: the companion greets the user in its speech bubble.
    /// An empty greeting leaves the resting frame untouched.
    pub fn startup_greeting(&mut self, greeting: &str, belief: &BeliefSnapshot) -> PetFrame {
        let mut frame =
            Self::compute_frame(belief, self.last_talker_state, self.last_gate.as_ref());
        frame.point_target = self.pending_point.clone();
        frame.answer_card = self.answer_card.clone();
        let text = greeting.trim();
        if !text.is_empty() {
            self.stream_buffer.clear();
            self.stream_buffer.push_str(text);
            frame.mood = PetMood::Happy;
            frame.animation = "greeting".to_owned();
            frame.speech_bubble = Some(text.to_owned());
        }
        frame
    }

    pub fn on_event(&mut self, event: &EventMsg, belief: &BeliefSnapshot) -> PetFrame {
        let mut frame =
            Self::compute_frame(belief, self.last_talker_state, self.last_gate.as_ref());
        frame.point_target = self.pending_point.clone();
        frame.answer_card = self.answer_card.clone();

        match event {
            EventMsg::UserPrompt { .. }
            | EventMsg::TurnStarted
            | EventMsg::StepStarted { .. } => {
                self.stream_buffer.clear();
                self.last_talker_state = TalkerState::Idle;
                if !matches!(frame.mood, PetMood::Alert) {
                    frame.mood = PetMood::Thinking;
                    frame.animation = "thinking_orbit".to_owned();
                }
            }
            EventMsg::ThinkingDelta { .. } => {
                if !matches!(frame.mood, PetMood::Alert) {
                    frame.mood = PetMood::Thinking;
                    frame.animation = "thinking_orbit".to_owned();
                }
            }
            EventMsg::TextDelta { text } => {
                self.push_stream_delta(text);
                frame.mood = PetMood::Happy;
                frame.animation = "speaking".to_owned();
                frame.speech_bubble = Some(self.stream_buffer.clone());
            }
            EventMsg::ToolCallStarted { tool, .. } => {
                frame.mood = PetMood::Working;
                frame.animation = "tool_running".to_owned();
                frame.badge = Some(tool.clone());
            }
            EventMsg::ToolCallCompleted { tool, ok, .. } => {
                frame.badge = Some(tool.clone());
                if *ok {
                    frame.mood = PetMood::Working;
                    frame.animation = "tool_done".to_owned();
                } else {
                    frame.mood = PetMood::Alert;
                    frame.animation = "tool_failed".to_owned();
                }
            }
            EventMsg::ToolCallAborted { tool, reason, .. } => {
                frame.mood = PetMood::Alert;
                frame.animation = "tool_aborted".to_owned();
                frame.badge = Some(tool.clone());
                frame.speech_bubble = Some(truncate_text(reason, 120));
            }
            EventMsg::ApprovalRequested {
                request_id,
                tool,
                preview,
            } => {
                frame.mood = PetMood::Alert;
                frame.animation = "waiting_approval".to_owned();
                frame.badge = Some(format!("approve:{tool}"));
                frame.speech_bubble = Some(truncate_text(&format!("{request_id}: {preview}"), 120));
                frame.pending_approvals = frame.pending_approvals.max(1);
            }
            EventMsg::AwakeableSuspended {
                awakeable_id,
                label,
            } => {
                frame.mood = PetMood::Alert;
                frame.animation = "waiting_approval".to_owned();
                frame.badge = Some(awakeable_id.clone());
                frame.speech_bubble = Some(truncate_text(label, 120));
                frame.pending_approvals = frame.pending_approvals.max(1);
            }
            EventMsg::AwakeableResolved { .. } => {
                frame.mood = PetMood::Working;
                frame.animation = "resumed".to_owned();
            }
            EventMsg::ContextCompacted { saved_chars, .. } => {
                frame.badge = Some(format!("compacted:{saved_chars}"));
            }
            EventMsg::CacheBreakDetected { step, .. } => {
                frame.badge = Some(format!("cache_break:{step}"));
            }
            EventMsg::StopVetoed { gate, reason } => {
                frame.mood = PetMood::Alert;
                frame.animation = "stop_vetoed".to_owned();
                frame.badge = Some(gate.clone());
                frame.speech_bubble = Some(truncate_text(reason, 120));
            }
            EventMsg::TurnFinished { outcome, .. } => {
                self.stream_buffer.clear();
                self.last_talker_state = TalkerState::Idle;
                match outcome {
                    TurnOutcome::Completed => {
                        frame.mood = PetMood::Happy;
                        frame.animation = "celebrate".to_owned();
                    }
                    TurnOutcome::Cancelled => {
                        frame.mood = PetMood::Calm;
                        frame.animation = "idle_calm".to_owned();
                    }
                    TurnOutcome::Refused => {
                        frame.mood = PetMood::Alert;
                        frame.animation = "refused".to_owned();
                    }
                    TurnOutcome::BudgetExhausted { reason } => {
                        frame.mood = PetMood::Alert;
                        frame.animation = "error_blink".to_owned();
                        frame.speech_bubble = Some(truncate_text(reason, 120));
                    }
                    TurnOutcome::Failed { error } => {
                        frame.mood = PetMood::Alert;
                        frame.animation = "error_blink".to_owned();
                        frame.speech_bubble = Some(truncate_text(error, 120));
                    }
                }
            }
            EventMsg::BeliefUpdated { version } => {
                tracing::trace!(version = *version, "pet fsm observed belief update");
            }
            EventMsg::EntityActivity(_)
            | EventMsg::RegistryChanged { .. }
            | EventMsg::LiveViewportUpdated { .. }
            | EventMsg::LiveViewportClosed
            | EventMsg::AskUserRequested { .. } => {}
            EventMsg::Error { message } => {
                frame.mood = PetMood::Alert;
                frame.animation = "error_blink".to_owned();
                frame.speech_bubble = Some(truncate_text(message, 120));
            }
            EventMsg::AmbientSignalPromoted { summary, .. } => {
                frame.mood = PetMood::Alert;
                frame.animation = "notify".to_owned();
                frame.speech_bubble = Some(truncate_text(summary, 120));
            }
            EventMsg::TaskUpdated { title, state, .. } => {
                frame.badge = Some(format!("task:{state}"));
                if state != "completed" && state != "cancelled" {
                    frame.mood = PetMood::Thinking;
                }
                frame.speech_bubble = Some(truncate_text(&format!("{title} — {state}"), 120));
            }
            EventMsg::ReminderDue { text, .. } => {
                frame.badge = Some("reminder".to_owned());
                frame.mood = PetMood::Alert;
                frame.animation = "reminder".to_owned();
                frame.speech_bubble = Some(truncate_text(text, 120));
            }
        }

        frame
    }
}

fn parse_mood_hint(hint: &str) -> PetMood {
    match hint.to_ascii_lowercase().as_str() {
        "listening" => PetMood::Listening,
        "thinking" => PetMood::Thinking,
        "working" => PetMood::Working,
        "alert" => PetMood::Alert,
        "happy" => PetMood::Happy,
        "sleeping" => PetMood::Sleeping,
        _ => PetMood::Calm,
    }
}

fn truncate_text(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}
