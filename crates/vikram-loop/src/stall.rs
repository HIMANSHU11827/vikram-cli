//! Deterministic outer progress & stall/impasse monitor for [`crate::turn::run_turn_with_approvals`].

use crate::provider::ChatMessage;
use crate::streaming_executor::{canonical_json, sha256_hex};
use std::collections::{HashMap, HashSet};

pub const CONSECUTIVE_FAILURE_THRESHOLD: u32 = 3;
pub const REPEATED_CALL_THRESHOLD: u32 = 3;
pub const UNVERIFIED_EDITS_THRESHOLD: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallReason {
    ConsecutiveFailures(u32),
    RepeatedToolCall { tool: String, count: u32 },
    UnverifiedEdits(u32),
}

/// Deterministic per-turn monitor that detects consecutive failures, repeated identical
/// tool calls, and unverified edit accumulation without altering healthy turns.
#[derive(Debug, Default)]
pub struct StallMonitor {
    consecutive_failures: u32,
    consecutive_failures_triggered: bool,
    repeated_counts: HashMap<String, u32>,
    triggered_repeated: HashSet<String>,
    edits_without_verify: u32,
    unverified_edits_triggered: bool,
}

impl StallMonitor {
    /// Observes a completed tool call and returns a [`StallReason`] when a stall threshold
    /// is crossed (at most once per threshold crossing).
    pub fn observe_tool_call(
        &mut self,
        tool_name: &str,
        args: &serde_json::Value,
        is_error: bool,
        is_mutating_edit: bool,
        is_verify: bool,
    ) -> Option<StallReason> {
        let mut failure_reason = None;
        if is_error {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            if self.consecutive_failures >= CONSECUTIVE_FAILURE_THRESHOLD
                && !self.consecutive_failures_triggered
            {
                self.consecutive_failures_triggered = true;
                failure_reason = Some(StallReason::ConsecutiveFailures(self.consecutive_failures));
            }
        } else {
            self.consecutive_failures = 0;
            self.consecutive_failures_triggered = false;
        }

        let payload = format!("{tool_name}\0{}", canonical_json(args));
        let hash = sha256_hex(payload.as_bytes());
        let count = self.repeated_counts.entry(hash.clone()).or_insert(0);
        *count = count.saturating_add(1);
        let mut repeated_reason = None;
        if *count >= REPEATED_CALL_THRESHOLD && self.triggered_repeated.insert(hash) {
            repeated_reason = Some(StallReason::RepeatedToolCall {
                tool: tool_name.to_owned(),
                count: *count,
            });
        }

        let mut unverified_reason = None;
        if is_verify && !is_error {
            self.edits_without_verify = 0;
            self.unverified_edits_triggered = false;
        } else if is_mutating_edit {
            self.edits_without_verify = self.edits_without_verify.saturating_add(1);
            if self.edits_without_verify >= UNVERIFIED_EDITS_THRESHOLD
                && !self.unverified_edits_triggered
            {
                self.unverified_edits_triggered = true;
                unverified_reason = Some(StallReason::UnverifiedEdits(self.edits_without_verify));
            }
        }

        failure_reason.or(repeated_reason).or(unverified_reason)
    }

    /// Builds a concise trailing `[Impasse / Stall Monitor]` guidance message for the transcript.
    pub fn escalation_message(reason: &StallReason) -> ChatMessage {
        let text = match reason {
            StallReason::ConsecutiveFailures(count) => format!(
                "[Impasse / Stall Monitor] {count} consecutive tool calls failed. Stop repeating the failing pattern, diagnose the root cause from the error output, and update `plan.update` if a different approach is needed."
            ),
            StallReason::RepeatedToolCall { tool, count } => format!(
                "[Impasse / Stall Monitor] Tool `{tool}` was called {count} times with identical arguments. Stop repeating the same call, diagnose the root cause, and update `plan.update` or try a different approach."
            ),
            StallReason::UnverifiedEdits(count) => format!(
                "[Impasse / Stall Monitor] {count} mutating file edits have accumulated without verification. Run verification (`verify.run` or tests/checks via `shell.run`) before making further edits."
            ),
        };
        ChatMessage::user(text)
    }
}

/// Lightweight per-turn telemetry counters for tool execution, stall interventions, and cache hits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TurnTelemetry {
    pub tool_calls: u32,
    pub tool_failures: u32,
    pub stall_interventions: u32,
    pub cache_hits: u32,
}

impl TurnTelemetry {
    /// Records a completed tool call.
    pub fn record_call(&mut self) {
        self.tool_calls = self.tool_calls.saturating_add(1);
    }

    /// Records a failed tool call.
    pub fn record_failure(&mut self) {
        self.tool_failures = self.tool_failures.saturating_add(1);
    }

    /// Records a stall monitor intervention.
    pub fn record_intervention(&mut self) {
        self.stall_interventions = self.stall_interventions.saturating_add(1);
    }

    /// Records a prompt/tool cache hit.
    pub fn record_cache_hit(&mut self) {
        self.cache_hits = self.cache_hits.saturating_add(1);
    }

    /// Returns the tool failure ratio in `[0.0, 1.0]` (or `0.0` when no tool calls occurred).
    pub fn failure_rate(&self) -> f64 {
        if self.tool_calls == 0 {
            0.0
        } else {
            f64::from(self.tool_failures) / f64::from(self.tool_calls)
        }
    }
}

/// Returns `true` if `tool_name` is a mutating file-edit tool.
pub fn is_mutating_edit_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "fs.write" | "fs.edit" | "fs.patch" | "fs.delete" | "fs.move"
    )
}

/// Returns `true` if the tool invocation represents a verification/test/check command.
pub fn is_verify_tool(tool_name: &str, args: &serde_json::Value, verified_pass: bool) -> bool {
    if verified_pass || tool_name == "verify.run" {
        return true;
    }
    if tool_name == "shell.run"
        && let Some(cmd) = args.get("command").and_then(serde_json::Value::as_str)
    {
        return is_verify_shell_command(cmd);
    }
    false
}

fn is_verify_shell_command(cmd: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "cargo test",
        "cargo check",
        "cargo clippy",
        "pytest",
        "python -m pytest",
        "python3 -m pytest",
        "python -m unittest",
        "python3 -m unittest",
        "npm test",
        "npm run test",
        "npm run check",
        "pnpm test",
        "yarn test",
        "bun test",
        "vitest",
        "jest",
        "go test",
        "make test",
        "make check",
        "ctest",
        "mvn test",
        "gradle test",
        "rspec",
    ];

    cmd.split([';', '|'])
        .flat_map(|part| part.split("&&"))
        .map(|seg| seg.trim().to_ascii_lowercase())
        .any(|seg| {
            PREFIXES.iter().any(|prefix| {
                seg == *prefix
                    || seg
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Role;
    use serde_json::json;

    #[test]
    fn consecutive_failures_trigger_at_three_and_reset_on_success() {
        let mut monitor = StallMonitor::default();

        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "a"}), true, false, false),
            None
        );
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "b"}), true, false, false),
            None
        );
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "c"}), true, false, false),
            Some(StallReason::ConsecutiveFailures(3))
        );
        // Does not re-fire on 4th consecutive failure without a reset.
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "d"}), true, false, false),
            None
        );

        // Non-error call resets the counter.
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "ok"}), false, false, false),
            None
        );
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "e"}), true, false, false),
            None
        );
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "f"}), true, false, false),
            None
        );
        assert_eq!(
            monitor.observe_tool_call("shell.run", &json!({"command": "g"}), true, false, false),
            Some(StallReason::ConsecutiveFailures(3))
        );
    }

    #[test]
    fn repeated_identical_tool_call_canonicalizes_args_and_fires_once() {
        let mut monitor = StallMonitor::default();

        assert_eq!(
            monitor.observe_tool_call(
                "fs.read",
                &json!({"path": "src/lib.rs", "offset": 1}),
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            monitor.observe_tool_call(
                "fs.read",
                &json!({"offset": 1, "path": "src/lib.rs"}),
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            monitor.observe_tool_call(
                "fs.read",
                &json!({"path": "src/lib.rs", "offset": 1}),
                false,
                false,
                false
            ),
            Some(StallReason::RepeatedToolCall {
                tool: "fs.read".to_owned(),
                count: 3,
            })
        );
        // 4th identical call does not spam again.
        assert_eq!(
            monitor.observe_tool_call(
                "fs.read",
                &json!({"path": "src/lib.rs", "offset": 1}),
                false,
                false,
                false
            ),
            None
        );
    }

    #[test]
    fn unverified_edits_trigger_at_six_and_reset_on_verify() {
        let mut monitor = StallMonitor::default();

        for i in 0..5 {
            assert_eq!(
                monitor.observe_tool_call(
                    "fs.edit",
                    &json!({"path": format!("file_{i}.rs")}),
                    false,
                    true,
                    false
                ),
                None
            );
        }

        // Verify resets the counter before reaching 6.
        assert_eq!(
            monitor.observe_tool_call("verify.run", &json!({}), false, false, true),
            None
        );

        for i in 5..10 {
            assert_eq!(
                monitor.observe_tool_call(
                    "fs.write",
                    &json!({"path": format!("file_{i}.rs")}),
                    false,
                    true,
                    false
                ),
                None
            );
        }
        assert_eq!(
            monitor.observe_tool_call(
                "fs.patch",
                &json!({"path": "file_10.rs"}),
                false,
                true,
                false
            ),
            Some(StallReason::UnverifiedEdits(6))
        );
    }

    #[test]
    fn normal_healthy_turn_never_triggers() {
        let mut monitor = StallMonitor::default();

        assert_eq!(
            monitor.observe_tool_call(
                "fs.read",
                &json!({"path": "src/main.rs"}),
                false,
                false,
                false
            ),
            None
        );
        assert_eq!(
            monitor.observe_tool_call(
                "fs.edit",
                &json!({"path": "src/main.rs", "line": 10}),
                false,
                true,
                false
            ),
            None
        );
        assert_eq!(
            monitor.observe_tool_call(
                "shell.run",
                &json!({"command": "cargo test -p vikram-loop"}),
                false,
                false,
                is_verify_tool(
                    "shell.run",
                    &json!({"command": "cargo test -p vikram-loop"}),
                    false
                ),
            ),
            None
        );
        assert_eq!(
            monitor.observe_tool_call(
                "fs.write",
                &json!({"path": "src/other.rs"}),
                false,
                true,
                false
            ),
            None
        );
        assert_eq!(
            monitor.observe_tool_call("verify.run", &json!({}), false, false, true),
            None
        );
    }

    #[test]
    fn tool_classification_helpers_cover_edits_and_verify_commands() {
        for tool in ["fs.write", "fs.edit", "fs.patch", "fs.delete", "fs.move"] {
            assert!(is_mutating_edit_tool(tool));
        }
        assert!(!is_mutating_edit_tool("fs.read"));
        assert!(!is_mutating_edit_tool("shell.run"));

        assert!(is_verify_tool("verify.run", &json!({}), false));
        assert!(is_verify_tool(
            "shell.run",
            &json!({"command": "cd crates/vikram-loop && cargo test"}),
            false
        ));
        assert!(is_verify_tool(
            "shell.run",
            &json!({"command": "cargo check --workspace"}),
            false
        ));
        assert!(!is_verify_tool(
            "shell.run",
            &json!({"command": "ls -la"}),
            false
        ));
    }

    #[test]
    fn escalation_message_has_impasse_header_and_user_role() {
        let msg = StallMonitor::escalation_message(&StallReason::ConsecutiveFailures(3));
        assert_eq!(msg.role, Role::User);
        assert!(msg.content.contains("[Impasse / Stall Monitor]"));
        assert!(msg.content.contains("plan.update"));

        let msg_unverified = StallMonitor::escalation_message(&StallReason::UnverifiedEdits(6));
        assert!(msg_unverified.content.contains("[Impasse / Stall Monitor]"));
        assert!(msg_unverified.content.contains("verify.run"));
    }

    #[test]
    fn turn_telemetry_zero_division_safety() {
        let mut telemetry = TurnTelemetry::default();
        assert_eq!(telemetry.tool_calls, 0);
        assert_eq!(telemetry.tool_failures, 0);
        assert_eq!(telemetry.stall_interventions, 0);
        assert_eq!(telemetry.cache_hits, 0);
        assert_eq!(telemetry.failure_rate(), 0.0);

        // Even if failures are recorded before any calls, failure_rate stays 0.0 instead of inf/NaN.
        telemetry.record_failure();
        assert!(!telemetry.failure_rate().is_nan());
        assert!(!telemetry.failure_rate().is_infinite());
        assert_eq!(telemetry.failure_rate(), 0.0);
    }

    #[test]
    fn turn_telemetry_aggregates_counts_and_failure_rate() {
        let mut telemetry = TurnTelemetry::default();

        for _ in 0..4 {
            telemetry.record_call();
        }
        telemetry.record_failure();
        telemetry.record_intervention();
        telemetry.record_intervention();
        for _ in 0..3 {
            telemetry.record_cache_hit();
        }

        assert_eq!(telemetry.tool_calls, 4);
        assert_eq!(telemetry.tool_failures, 1);
        assert_eq!(telemetry.stall_interventions, 2);
        assert_eq!(telemetry.cache_hits, 3);
        assert!((telemetry.failure_rate() - 0.25).abs() < f64::EPSILON);
    }
}
