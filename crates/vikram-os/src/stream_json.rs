//! Typed JSONL stream output for `vikram run --output-format stream-json`.
//!
//! Every stdout line is one self-describing JSON object. Lines are written in
//! the order the kernel produced them and carry a monotonic `sequence` that
//! starts at 1, so a consumer can detect gaps without parsing timestamps.
//! The last line is always a terminal `run.completed` event carrying the
//! final status and the same report payload that `--output-format json`
//! prints.

use std::io::{self, Write};

use vikram_kernel::{Event, EventMsg, TurnOutcome};

use crate::commands::RunReport;

/// Schema version of every stream-json envelope.
pub const SCHEMA_VERSION: u32 = 1;

/// Stable dotted type name for one kernel event.
pub fn event_type_name(msg: &EventMsg) -> &'static str {
    match msg {
        EventMsg::UserPrompt { .. } => "user.prompt",
        EventMsg::TurnStarted => "turn.started",
        EventMsg::StepStarted { .. } => "step.started",
        EventMsg::TextDelta { .. } => "text.delta",
        EventMsg::ThinkingDelta { .. } => "thinking.delta",
        EventMsg::ToolCallStarted { .. } => "tool.started",
        EventMsg::ToolCallCompleted { .. } => "tool.completed",
        EventMsg::ToolCallAborted { .. } => "tool.aborted",
        EventMsg::ApprovalRequested { .. } => "approval.requested",
        EventMsg::AskUserRequested { .. } => "ask_user.requested",
        EventMsg::AwakeableSuspended { .. } => "awakeable.suspended",
        EventMsg::AwakeableResolved { .. } => "awakeable.resolved",
        EventMsg::ContextCompacted { .. } => "context.compacted",
        EventMsg::CacheBreakDetected { .. } => "cache.break_detected",
        EventMsg::StopVetoed { .. } => "stop.vetoed",
        EventMsg::TurnFinished { .. } => "turn.finished",
        EventMsg::BeliefUpdated { .. } => "belief.updated",
        EventMsg::EntityActivity(_) => "entity.activity",
        EventMsg::RegistryChanged { .. } => "registry.changed",
        EventMsg::LiveViewportUpdated { .. } => "live_viewport.updated",
        EventMsg::LiveViewportClosed => "live_viewport.closed",
        EventMsg::AmbientSignalPromoted { .. } => "ambient_signal.promoted",
        EventMsg::TaskUpdated { .. } => "task.updated",
        EventMsg::ReminderDue { .. } => "reminder.due",
        EventMsg::Error { .. } => "error",
    }
}

/// Terminal status of a stream-json run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalStatus {
    /// The turn completed normally.
    Succeeded,
    /// The turn failed or ended without a final outcome.
    Failed,
    /// The turn was cancelled.
    Cancelled,
    /// The outer run timeout fired.
    TimedOut,
    /// The turn hit a configured limit.
    LimitExceeded,
    /// The provider refused the turn.
    Refused,
}

impl TerminalStatus {
    /// Stable wire name of this status.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::LimitExceeded => "limit_exceeded",
            Self::Refused => "refused",
        }
    }

    /// Maps a final turn outcome (and an explicit outer timeout) to a status.
    pub fn for_outcome(outcome: Option<&TurnOutcome>, timed_out: bool) -> Self {
        if timed_out {
            return Self::TimedOut;
        }
        match outcome {
            Some(TurnOutcome::Completed) => Self::Succeeded,
            Some(TurnOutcome::Cancelled) => Self::Cancelled,
            Some(TurnOutcome::BudgetExhausted { .. }) => Self::LimitExceeded,
            Some(TurnOutcome::Refused) => Self::Refused,
            Some(TurnOutcome::Failed { .. }) | None => Self::Failed,
        }
    }
}

/// Writes stream-json envelopes as JSONL to an underlying writer.
pub struct StreamJsonEmitter<W: Write> {
    writer: W,
    sequence: u64,
}

impl<W: Write> StreamJsonEmitter<W> {
    /// Creates an emitter that writes to `writer`.
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            sequence: 0,
        }
    }

    /// Emits one kernel event as a typed JSONL line.
    pub fn emit_event(&mut self, event: &Event) -> io::Result<()> {
        let sequence = self.next_sequence();
        let envelope = serde_json::json!({
            "schemaVersion": SCHEMA_VERSION,
            "sequence": sequence,
            "timestampMs": event.ts_ms,
            "session_id": event.session_id,
            "type": event_type_name(&event.msg),
            "data": event.msg,
        });
        self.write_line(&envelope)
    }

    /// Emits the terminal event carrying the final status and report payload.
    pub fn emit_terminal(
        &mut self,
        report: &RunReport,
        status: TerminalStatus,
        timestamp_ms: u64,
    ) -> io::Result<()> {
        let sequence = self.next_sequence();
        let result = report.to_json();
        let safety = result["safety"].clone();
        let verification_provenance = result["verification_provenance"].clone();
        let envelope = serde_json::json!({
            "schemaVersion": SCHEMA_VERSION,
            "sequence": sequence,
            "timestampMs": timestamp_ms,
            "session_id": report.session_id,
            "type": "run.completed",
            "status": status.as_str(),
            "safety": safety,
            "verification_provenance": verification_provenance,
            "result": result,
        });
        self.write_line(&envelope)
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }

    fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn write_line(&mut self, envelope: &serde_json::Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(envelope).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.writer.flush()
    }
}
