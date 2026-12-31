//! Bounded, verified desktop Pilot session state machine and redacted action audit log.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Default step budget for a Pilot goal loop.
pub const DEFAULT_PILOT_MAX_STEPS: usize = 20;
/// Maximum accepted step budget for a Pilot goal loop.
pub const MAX_PILOT_STEPS: usize = 200;
/// Consecutive identical actions allowed before a loop is declared stalled.
pub const MAX_IDENTICAL_ACTIONS: u32 = 3;
/// Maximum retained action audit entries (ring buffer).
pub const ACTION_AUDIT_CAP: usize = 200;

/// Lifecycle status of a [`PilotSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PilotStatus {
    Running,
    Done,
    Stopped,
    BudgetExhausted,
}

impl PilotStatus {
    /// Stable snake_case status string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Stopped => "stopped",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

/// Errors produced by Pilot session operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PilotError {
    #[error("pilot goal must not be empty")]
    EmptyGoal,
    #[error("pilot max_steps {0} exceeds limit {1}")]
    InvalidMaxSteps(usize, usize),
    #[error("pilot session is already running for goal `{0}`")]
    AlreadyRunning(String),
    #[error("no active pilot session")]
    NoActiveSession,
    #[error("pilot session is not running (status: {0})")]
    NotRunning(String),
    #[error("pilot step budget exhausted ({steps_used} of {max_steps} steps used)")]
    BudgetExhausted { steps_used: usize, max_steps: usize },
    #[error("pilot stall detected: repeated identical action `{action}` {count} times")]
    Stall { action: String, count: u32 },
    #[error(
        "pilot finish requires verification: take a screenshot (or observe a window change) before calling finish"
    )]
    VerificationRequired,
    #[error("pilot finish blocked: repeated-action retries exceeded ({repeat_count})")]
    RetriesExceeded { repeat_count: u32 },
}

/// One redacted mutating-action audit record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionAuditEntry {
    pub ts_ms: u64,
    pub tool: String,
    pub summary: String,
    pub approved: bool,
    pub outcome: String,
}

/// Serializable view of a [`PilotSession`] returned by [`PilotSession::status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PilotStatusView {
    pub goal: String,
    pub max_steps: usize,
    pub steps_used: usize,
    pub started_ms: u64,
    pub last_action_hash: Option<String>,
    pub repeat_count: u32,
    pub last_verified_change_ms: Option<u64>,
    pub status: PilotStatus,
    pub audit_log: Vec<ActionAuditEntry>,
}

/// Bounded, verified Pilot session state machine.
#[derive(Debug, Clone)]
pub struct PilotSession {
    pub goal: String,
    pub max_steps: usize,
    pub steps_used: usize,
    pub started_ms: u64,
    pub last_action_hash: Option<String>,
    pub repeat_count: u32,
    pub last_verified_change_ms: Option<u64>,
    pub status: PilotStatus,
    pub audit_log: Vec<ActionAuditEntry>,
}

impl PilotSession {
    /// Starts a new running Pilot session. A zero `max_steps` uses
    /// [`DEFAULT_PILOT_MAX_STEPS`].
    pub fn start(goal: &str, max_steps: usize) -> Result<Self, PilotError> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err(PilotError::EmptyGoal);
        }
        let max_steps = if max_steps == 0 {
            DEFAULT_PILOT_MAX_STEPS
        } else {
            max_steps
        };
        if max_steps > MAX_PILOT_STEPS {
            return Err(PilotError::InvalidMaxSteps(max_steps, MAX_PILOT_STEPS));
        }
        Ok(Self {
            goal: goal.to_owned(),
            max_steps,
            steps_used: 0,
            started_ms: vikram_kernel::now_ms(),
            last_action_hash: None,
            repeat_count: 0,
            last_verified_change_ms: None,
            status: PilotStatus::Running,
            audit_log: Vec::new(),
        })
    }

    /// Returns `true` while the session is running.
    pub fn is_running(&self) -> bool {
        self.status == PilotStatus::Running
    }

    /// Checks budget and repeat limits without mutating counters.
    pub fn preflight_action(&mut self, tool: &str, summary: &str) -> Result<(), PilotError> {
        match self.status {
            PilotStatus::Running => {}
            PilotStatus::BudgetExhausted => {
                return Err(PilotError::BudgetExhausted {
                    steps_used: self.steps_used,
                    max_steps: self.max_steps,
                });
            }
            PilotStatus::Done | PilotStatus::Stopped => return Ok(()),
        }
        if self.steps_used >= self.max_steps {
            self.status = PilotStatus::BudgetExhausted;
            return Err(PilotError::BudgetExhausted {
                steps_used: self.steps_used,
                max_steps: self.max_steps,
            });
        }
        let hash = action_hash(tool, summary);
        if self.last_action_hash.as_deref() == Some(hash.as_str())
            && self.repeat_count.saturating_add(1) >= MAX_IDENTICAL_ACTIONS
        {
            return Err(PilotError::Stall {
                action: redact_audit_summary(tool, summary),
                count: self.repeat_count.saturating_add(1),
            });
        }
        Ok(())
    }

    /// Records one executed mutating action, consuming a step. Rejects when the
    /// budget is exhausted or the same action repeats [`MAX_IDENTICAL_ACTIONS`] times.
    pub fn record_action(&mut self, tool: &str, summary: &str) -> Result<(), PilotError> {
        if self.status != PilotStatus::Running {
            return Err(PilotError::NotRunning(self.status.as_str().to_owned()));
        }
        if self.steps_used >= self.max_steps {
            self.status = PilotStatus::BudgetExhausted;
            return Err(PilotError::BudgetExhausted {
                steps_used: self.steps_used,
                max_steps: self.max_steps,
            });
        }
        let hash = action_hash(tool, summary);
        if self.last_action_hash.as_deref() == Some(hash.as_str()) {
            self.repeat_count = self.repeat_count.saturating_add(1);
        } else {
            self.last_action_hash = Some(hash);
            self.repeat_count = 1;
        }
        self.steps_used += 1;
        let stalled = self.repeat_count >= MAX_IDENTICAL_ACTIONS;
        let outcome = if stalled { "stalled" } else { "ok" };
        self.push_audit(tool, summary, true, outcome);
        if stalled {
            return Err(PilotError::Stall {
                action: redact_audit_summary(tool, summary),
                count: self.repeat_count,
            });
        }
        Ok(())
    }

    /// Records whether an observation (screenshot/window change) was verified.
    pub fn record_observation(&mut self, changed: bool) {
        if changed
            && matches!(
                self.status,
                PilotStatus::Running | PilotStatus::BudgetExhausted
            )
        {
            self.last_verified_change_ms = Some(vikram_kernel::now_ms());
        }
    }

    /// Marks the session done only when at least one screen/window change was
    /// observed since start and retries stayed below the stall threshold.
    pub fn finish(&mut self) -> Result<PilotStatusView, PilotError> {
        match self.status {
            PilotStatus::Done => return Ok(self.status()),
            PilotStatus::Stopped => {
                return Err(PilotError::NotRunning(self.status.as_str().to_owned()));
            }
            PilotStatus::Running | PilotStatus::BudgetExhausted => {}
        }
        if self.repeat_count >= MAX_IDENTICAL_ACTIONS {
            return Err(PilotError::RetriesExceeded {
                repeat_count: self.repeat_count,
            });
        }
        let verified = self
            .last_verified_change_ms
            .is_some_and(|ms| ms >= self.started_ms);
        if !verified {
            return Err(PilotError::VerificationRequired);
        }
        self.status = PilotStatus::Done;
        Ok(self.status())
    }

    /// Stops the session (Done remains Done).
    pub fn stop(&mut self) -> PilotStatusView {
        if matches!(
            self.status,
            PilotStatus::Running | PilotStatus::BudgetExhausted
        ) {
            self.status = PilotStatus::Stopped;
        }
        self.status()
    }

    /// Returns a serializable status snapshot including the redacted audit log.
    pub fn status(&self) -> PilotStatusView {
        PilotStatusView {
            goal: self.goal.clone(),
            max_steps: self.max_steps,
            steps_used: self.steps_used,
            started_ms: self.started_ms,
            last_action_hash: self.last_action_hash.clone(),
            repeat_count: self.repeat_count,
            last_verified_change_ms: self.last_verified_change_ms,
            status: self.status,
            audit_log: self.audit_log.clone(),
        }
    }

    fn push_audit(&mut self, tool: &str, summary: &str, approved: bool, outcome: &str) {
        push_audit_entry(&mut self.audit_log, tool, summary, approved, outcome);
    }
}

/// Appends a redacted entry to a bounded audit ring buffer.
pub fn push_audit_entry(
    log: &mut Vec<ActionAuditEntry>,
    tool: &str,
    summary: &str,
    approved: bool,
    outcome: &str,
) {
    if log.len() >= ACTION_AUDIT_CAP {
        let excess = log.len() + 1 - ACTION_AUDIT_CAP;
        log.drain(0..excess);
    }
    log.push(ActionAuditEntry {
        ts_ms: vikram_kernel::now_ms(),
        tool: tool.to_owned(),
        summary: redact_audit_summary(tool, summary),
        approved,
        outcome: outcome.to_owned(),
    });
}

/// Redacts typed text entirely and long opaque alphanumeric tokens from audit
/// summaries while preserving coordinates/numbers.
pub fn redact_audit_summary(tool: &str, summary: &str) -> String {
    let lower_tool = tool.trim().to_ascii_lowercase();
    if lower_tool == "type" || lower_tool.ends_with(".type") {
        return if summary
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("type")
        {
            "type [redacted text]".to_owned()
        } else {
            "[redacted text]".to_owned()
        };
    }
    redact_long_tokens(summary.trim())
}

fn redact_long_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        if token.is_empty() {
            return;
        }
        let has_alpha = token.chars().any(|c| c.is_ascii_alphabetic());
        if token.len() >= 12 && has_alpha {
            out.push_str("[redacted]");
        } else {
            out.push_str(token);
        }
        token.clear();
    };
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            token.push(ch);
        } else {
            flush(&mut token, &mut out);
            out.push(ch);
        }
    }
    flush(&mut token, &mut out);
    out
}

fn action_hash(tool: &str, summary: &str) -> String {
    let mut hasher = DefaultHasher::new();
    tool.trim().hash(&mut hasher);
    0u8.hash(&mut hasher);
    summary.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Stable content fingerprint for observation bytes/JSON.
pub fn observation_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_records_actions_and_requires_verified_change_to_finish() {
        let mut session = PilotSession::start("Open settings and enable dark mode", 5).unwrap();
        assert_eq!(session.status, PilotStatus::Running);
        assert_eq!(session.max_steps, 5);

        let err = session.finish().unwrap_err();
        assert_eq!(err, PilotError::VerificationRequired);
        assert_eq!(session.status, PilotStatus::Running);

        session
            .record_action("computer.click", "click left (10, 20)")
            .unwrap();
        assert_eq!(session.steps_used, 1);

        session.record_observation(false);
        assert!(session.finish().is_err());

        session.record_observation(true);
        assert!(session.last_verified_change_ms.is_some());
        let view = session.finish().unwrap();
        assert_eq!(view.status, PilotStatus::Done);
        assert_eq!(view.steps_used, 1);
        assert_eq!(view.audit_log.len(), 1);
    }

    #[test]
    fn zero_max_steps_uses_default() {
        let session = PilotSession::start("goal", 0).unwrap();
        assert_eq!(session.max_steps, DEFAULT_PILOT_MAX_STEPS);
        assert!(PilotSession::start("   ", 5).is_err());
        assert!(PilotSession::start("goal", MAX_PILOT_STEPS + 1).is_err());
    }

    #[test]
    fn budget_exhaustion_blocks_further_actions() {
        let mut session = PilotSession::start("goal", 2).unwrap();
        session.record_action("computer.click", "click 1").unwrap();
        session.record_action("computer.click", "click 2").unwrap();
        let err = session
            .record_action("computer.click", "click 3")
            .unwrap_err();
        assert!(matches!(err, PilotError::BudgetExhausted { .. }));
        assert_eq!(session.status, PilotStatus::BudgetExhausted);
        assert_eq!(session.steps_used, 2);

        let err = session
            .preflight_action("computer.key", "key Return")
            .unwrap_err();
        assert!(matches!(err, PilotError::BudgetExhausted { .. }));
    }

    #[test]
    fn repeated_identical_actions_stall_after_threshold() {
        let mut session = PilotSession::start("goal", 10).unwrap();
        session
            .preflight_action("computer.click", "click (1, 2)")
            .unwrap();
        session
            .record_action("computer.click", "click (1, 2)")
            .unwrap();
        session
            .preflight_action("computer.click", "click (1, 2)")
            .unwrap();
        session
            .record_action("computer.click", "click (1, 2)")
            .unwrap();
        let err = session
            .preflight_action("computer.click", "click (1, 2)")
            .unwrap_err();
        assert!(matches!(err, PilotError::Stall { count: 3, .. }));

        let mut direct = PilotSession::start("goal", 10).unwrap();
        direct.record_action("computer.key", "key Return").unwrap();
        direct.record_action("computer.key", "key Return").unwrap();
        let err = direct
            .record_action("computer.key", "key Return")
            .unwrap_err();
        assert!(matches!(err, PilotError::Stall { count: 3, .. }));
        assert!(direct.finish().is_err());
    }

    #[test]
    fn stop_and_status_serialize() {
        let mut session = PilotSession::start("goal", 3).unwrap();
        let view = session.stop();
        assert_eq!(view.status, PilotStatus::Stopped);
        assert!(session.finish().is_err());
        let json = serde_json::to_value(session.status()).unwrap();
        assert_eq!(json["goal"], "goal");
        assert_eq!(json["status"], "stopped");
        assert_eq!(json["max_steps"], 3);
    }

    #[test]
    fn audit_redacts_typed_text_and_long_tokens_but_keeps_coordinates() {
        let typed = redact_audit_summary("computer.type", "type \"hunter2-super-secret\"");
        assert_eq!(typed, "type [redacted text]");
        assert!(!typed.contains("hunter2"));

        let click = redact_audit_summary(
            "computer.click",
            "click left (1200, 800) token aB3dE6fG9hJ2kL4m",
        );
        assert!(click.contains("(1200, 800)"));
        assert!(!click.contains("aB3dE6fG9hJ2kL4m"));
        assert!(click.contains("[redacted]"));

        let mut session = PilotSession::start("goal", 3).unwrap();
        session
            .record_action("computer.type", "type \"hunter2-super-secret\"")
            .unwrap();
        assert_eq!(session.audit_log[0].summary, "type [redacted text]");
        assert!(!session.audit_log[0].summary.contains("hunter2"));
    }
}
