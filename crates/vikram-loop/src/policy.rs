//! Turn policy: `StuckDetector`, `StopChain`, `VerifyRunner`, and policy configuration/state.

use crate::LoopError;
use crate::context::VolatileContext;
use crate::permissions::{PermissionPolicy, PermissionPosture, SavedPermissionStore};
use crate::provider::{ChatMessage, CompletionRequest, StopReason, ToolCall};
use crate::streaming_executor::{ExecutedToolResult, canonical_json, sha256_hex};
use crate::tool::ToolOutput;
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{CapabilityLease, EventBus, KernelStore, LcmNodeRecord, SharedBeliefStore};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    ModifyText(String),
    Deny(String),
    ForceContinue(String),
}

#[async_trait]
pub trait LoopHook: Send + Sync {
    async fn on_pre_request(
        &self,
        _session_id: &str,
        _step_num: u32,
        _request: &mut CompletionRequest,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_post_model(
        &self,
        _session_id: &str,
        _step_num: u32,
        _assistant_text: &str,
        _tool_calls: &[ToolCall],
        _stop_reason: StopReason,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_pre_tool_use(
        &self,
        _session_id: &str,
        _call: &mut ToolCall,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_post_tool_use(
        &self,
        _session_id: &str,
        _call: &ToolCall,
        _output: &mut ToolOutput,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_pre_compact(
        &self,
        _session_id: &str,
        _transcript: &[ChatMessage],
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_post_compact(
        &self,
        _session_id: &str,
        _node: &LcmNodeRecord,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_stop(
        &self,
        _session_id: &str,
        _assistant_text: &str,
        _state: &TurnPolicyState,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    /// Stop hook invoked by the loop with re-entry context. `stop_hook_active` is true
    /// when this stop follows an earlier block from a stop hook in the same turn.
    /// Defaults to [`LoopHook::on_stop`] for hooks that do not need the flag.
    async fn on_stop_with_active(
        &self,
        session_id: &str,
        assistant_text: &str,
        state: &TurnPolicyState,
        stop_hook_active: bool,
    ) -> Result<HookDecision, LoopError> {
        let _ = stop_hook_active;
        self.on_stop(session_id, assistant_text, state).await
    }

    async fn on_pre_approval(
        &self,
        _session_id: &str,
        _tool_name: &str,
        _preview: &str,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_post_approval(
        &self,
        _session_id: &str,
        _tool_name: &str,
        _approved: bool,
    ) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    async fn on_stall(&self, _session_id: &str, _reason: &str) -> Result<HookDecision, LoopError> {
        Ok(HookDecision::Continue)
    }

    /// Whether this hook treats the session as free-form conversation (companion/voice chat)
    /// rather than a coding task, so plan/goal completion gates do not apply.
    fn is_conversational(&self, _session_id: &str) -> bool {
        false
    }

    /// Optional sections contributing to the step-1 `[Session Resume]` block.
    /// The loop combines them with tickets, active goal and active plan.
    async fn session_resume_sections(
        &self,
        _session_id: &str,
        _last_user_message: &str,
        _step_num: u32,
    ) -> Result<Option<Vec<String>>, LoopError> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StuckShape {
    RepeatingAction,
    RepeatingError,
    RepeatingResult,
    RepeatingErrorFamily,
    Alternating,
    PollingRepeat,
    UnchangedVerifiedProgress,
    Monologue,
}

impl StuckShape {
    pub const ALL: [Self; 8] = [
        Self::RepeatingAction,
        Self::RepeatingError,
        Self::RepeatingResult,
        Self::RepeatingErrorFamily,
        Self::Alternating,
        Self::PollingRepeat,
        Self::UnchangedVerifiedProgress,
        Self::Monologue,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepeatingAction => "repeating_action",
            Self::RepeatingError => "repeating_error",
            Self::RepeatingResult => "repeating_result",
            Self::RepeatingErrorFamily => "repeating_error_family",
            Self::Alternating => "alternating",
            Self::PollingRepeat => "polling_repeat",
            Self::UnchangedVerifiedProgress => "unchanged_verified_progress",
            Self::Monologue => "monologue",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ErrorFamily {
    PermissionDenied,
    Timeout,
    NotFound,
    InvalidArgument,
    Authentication,
    Network,
    RateLimit,
}

impl ErrorFamily {
    fn as_str(self) -> &'static str {
        match self {
            Self::PermissionDenied => "permission denied",
            Self::Timeout => "timeout",
            Self::NotFound => "not found",
            Self::InvalidArgument => "invalid argument",
            Self::Authentication => "authentication",
            Self::Network => "network",
            Self::RateLimit => "rate limit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckSignal {
    pub shape: StuckShape,
    pub guidance: String,
}

/// Detects loop-stuck pathologies, firing each shape at most once per turn.
#[derive(Debug, Clone)]
pub struct StuckDetector {
    repeat_threshold: usize,
    error_threshold: usize,
    monologue_threshold: usize,
    action_history: Vec<(String, String)>,
    error_history: Vec<(String, String)>,
    result_history: Vec<String>,
    error_family_history: Vec<ErrorFamily>,
    polling_history: Vec<(String, String, String)>,
    progress_history: Vec<String>,
    last_step_action: Option<String>,
    consecutive_monologues: usize,
    fired: HashSet<StuckShape>,
}

impl StuckDetector {
    pub fn signal_counts(&self) -> BTreeMap<String, u32> {
        StuckShape::ALL
            .into_iter()
            .map(|shape| {
                (
                    shape.as_str().to_owned(),
                    u32::from(self.fired.contains(&shape)),
                )
            })
            .collect()
    }
}

impl Default for StuckDetector {
    fn default() -> Self {
        Self::new(3, 3, 3)
    }
}

impl StuckDetector {
    pub fn new(
        repeat_threshold: usize,
        error_threshold: usize,
        monologue_threshold: usize,
    ) -> Self {
        Self {
            repeat_threshold: repeat_threshold.max(2),
            error_threshold: error_threshold.max(2),
            monologue_threshold: monologue_threshold.max(2),
            action_history: Vec::new(),
            error_history: Vec::new(),
            result_history: Vec::new(),
            error_family_history: Vec::new(),
            polling_history: Vec::new(),
            progress_history: Vec::new(),
            last_step_action: None,
            consecutive_monologues: 0,
            fired: HashSet::new(),
        }
    }

    pub fn observe_step(
        &mut self,
        tool_calls: &[ToolCall],
        tool_results: &[ExecutedToolResult],
    ) -> Option<StuckSignal> {
        if tool_calls.is_empty() {
            self.consecutive_monologues += 1;
            if self.consecutive_monologues >= self.monologue_threshold
                && self.fired.insert(StuckShape::Monologue)
            {
                return Some(StuckSignal {
                    shape: StuckShape::Monologue,
                    guidance: "You have produced multiple consecutive responses without calling any tool or resolving open checks. Either invoke a concrete tool or provide a complete final answer.".to_owned(),
                });
            }
            return None;
        }

        self.consecutive_monologues = 0;

        let step_action = action_batch_fingerprint(tool_calls);
        if self.last_step_action.as_ref() != Some(&step_action) {
            self.progress_history.clear();
            self.last_step_action = Some(step_action);
        }

        for call in tool_calls {
            self.action_history
                .push((call.name.clone(), action_fingerprint(call)));
        }

        for res in tool_results {
            let result_key = result_fingerprint(res);
            self.result_history.push(result_key.clone());

            if res.output.is_error {
                let err_key = res.output.text.trim().to_owned();
                self.error_history.push((res.tool.clone(), err_key));
                if let Some(family) = classify_error_family(&res.output.text) {
                    self.error_family_history.push(family);
                }
            }

            if let Some(call) = tool_calls.iter().find(|call| call.id == res.call_id)
                && let Some(poll_key) = polling_fingerprint(call)
            {
                self.polling_history
                    .push((poll_key, result_key, call.name.clone()));
            }

            if let Some(progress_key) = verified_progress_fingerprint(res) {
                if self
                    .progress_history
                    .last()
                    .is_some_and(|last| last != &progress_key)
                {
                    self.progress_history.clear();
                }
                self.progress_history.push(progress_key);
            }
        }

        if let Some(signal) = self.check_repeating_error() {
            return Some(signal);
        }
        if let Some(signal) = self.check_repeating_error_family() {
            return Some(signal);
        }
        if let Some(signal) = self.check_polling_repeat() {
            return Some(signal);
        }
        if let Some(signal) = self.check_unchanged_verified_progress() {
            return Some(signal);
        }
        if let Some(signal) = self.check_repeating_result() {
            return Some(signal);
        }
        if let Some(signal) = self.check_repeating_action() {
            return Some(signal);
        }
        if let Some(signal) = self.check_alternating() {
            return Some(signal);
        }

        None
    }

    fn check_repeating_error(&mut self) -> Option<StuckSignal> {
        if self.error_history.len() < self.error_threshold
            || self.fired.contains(&StuckShape::RepeatingError)
        {
            return None;
        }
        let tail = &self.error_history[self.error_history.len() - self.error_threshold..];
        let first = &tail[0];
        if tail.iter().all(|item| item == first) {
            self.fired.insert(StuckShape::RepeatingError);
            return Some(StuckSignal {
                shape: StuckShape::RepeatingError,
                guidance: format!(
                    "Tool `{}` has failed identically {} times in a row. Stop repeating the same failing call; inspect the error and try a different approach.",
                    first.0, self.error_threshold
                ),
            });
        }
        None
    }

    fn check_repeating_error_family(&mut self) -> Option<StuckSignal> {
        if self.error_family_history.len() < self.error_threshold
            || self.fired.contains(&StuckShape::RepeatingErrorFamily)
        {
            return None;
        }
        let tail =
            &self.error_family_history[self.error_family_history.len() - self.error_threshold..];
        let first = tail[0];
        if tail.iter().all(|family| *family == first) {
            self.fired.insert(StuckShape::RepeatingErrorFamily);
            return Some(StuckSignal {
                shape: StuckShape::RepeatingErrorFamily,
                guidance: format!(
                    "Tool failures have repeatedly fallen into the `{}` family even though their exact messages differ. Stop retrying the same class of failure and change the approach or resolve the underlying condition.",
                    first.as_str()
                ),
            });
        }
        None
    }

    fn check_polling_repeat(&mut self) -> Option<StuckSignal> {
        if self.polling_history.len() < self.repeat_threshold
            || self.fired.contains(&StuckShape::PollingRepeat)
        {
            return None;
        }
        let tail = &self.polling_history[self.polling_history.len() - self.repeat_threshold..];
        let first = &tail[0];
        if tail
            .iter()
            .all(|(action, result, _)| action == &first.0 && result == &first.1)
        {
            self.fired.insert(StuckShape::PollingRepeat);
            return Some(StuckSignal {
                shape: StuckShape::PollingRepeat,
                guidance: format!(
                    "`{}` has been polled repeatedly without a state change. Inspect the underlying task or choose a different action instead of polling again.",
                    first.2
                ),
            });
        }
        None
    }

    fn check_unchanged_verified_progress(&mut self) -> Option<StuckSignal> {
        if self.progress_history.len() < self.repeat_threshold
            || self.fired.contains(&StuckShape::UnchangedVerifiedProgress)
        {
            return None;
        }
        let tail = &self.progress_history[self.progress_history.len() - self.repeat_threshold..];
        if tail.iter().all(|progress| progress == &tail[0]) {
            self.fired.insert(StuckShape::UnchangedVerifiedProgress);
            return Some(StuckSignal {
                shape: StuckShape::UnchangedVerifiedProgress,
                guidance: "A verified progress receipt repeated without a changed verified outcome. Stop claiming progress from the same receipt and perform an action that can change the verified state.".to_owned(),
            });
        }
        None
    }

    fn check_repeating_result(&mut self) -> Option<StuckSignal> {
        if self.result_history.len() < self.repeat_threshold
            || self.fired.contains(&StuckShape::RepeatingResult)
        {
            return None;
        }
        let tail = &self.result_history[self.result_history.len() - self.repeat_threshold..];
        if tail.iter().all(|result| result == &tail[0]) {
            self.fired.insert(StuckShape::RepeatingResult);
            return Some(StuckSignal {
                shape: StuckShape::RepeatingResult,
                guidance: format!(
                    "The same tool result has repeated {} times even though the action changed. Use the result to choose a different next action.",
                    self.repeat_threshold
                ),
            });
        }
        None
    }

    fn check_repeating_action(&mut self) -> Option<StuckSignal> {
        if self.action_history.len() < self.repeat_threshold
            || self.fired.contains(&StuckShape::RepeatingAction)
        {
            return None;
        }
        let tail = &self.action_history[self.action_history.len() - self.repeat_threshold..];
        let first = &tail[0];
        if tail.iter().all(|item| item == first) {
            self.fired.insert(StuckShape::RepeatingAction);
            return Some(StuckSignal {
                shape: StuckShape::RepeatingAction,
                guidance: format!(
                    "You have repeated the exact same call to `{}` {} times consecutively. Change arguments or choose a different tool.",
                    first.0, self.repeat_threshold
                ),
            });
        }
        None
    }

    fn check_alternating(&mut self) -> Option<StuckSignal> {
        if self.action_history.len() < 4 || self.fired.contains(&StuckShape::Alternating) {
            return None;
        }
        let n = self.action_history.len();
        let a = &self.action_history[n - 4];
        let b = &self.action_history[n - 3];
        let c = &self.action_history[n - 2];
        let d = &self.action_history[n - 1];
        if a == c && b == d && a != b {
            self.fired.insert(StuckShape::Alternating);
            return Some(StuckSignal {
                shape: StuckShape::Alternating,
                guidance: format!(
                    "Detected alternating tool loop between `{}` and `{}`. Break the oscillation by inspecting state or choosing a decisive action.",
                    a.0, b.0
                ),
            });
        }
        None
    }
}

fn action_fingerprint(call: &ToolCall) -> String {
    let payload = format!("{}\0{}", call.name, canonical_json(&call.arguments));
    sha256_hex(payload.as_bytes())
}

fn action_batch_fingerprint(tool_calls: &[ToolCall]) -> String {
    let fingerprints = tool_calls
        .iter()
        .map(|call| serde_json::Value::String(action_fingerprint(call)))
        .collect::<Vec<_>>();
    sha256_hex(canonical_json(&serde_json::Value::Array(fingerprints)).as_bytes())
}

fn result_fingerprint(res: &ExecutedToolResult) -> String {
    let mut edited_paths = res
        .output
        .edited_paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    edited_paths.sort();
    let payload = serde_json::json!({
        "text": res.output.text.trim(),
        "is_error": res.output.is_error,
        "verified_pass": res.output.verified_pass,
        "edited_paths": edited_paths,
    });
    sha256_hex(canonical_json(&payload).as_bytes())
}

fn verified_progress_fingerprint(res: &ExecutedToolResult) -> Option<String> {
    if !res.output.verified_pass {
        return None;
    }
    let mut edited_paths = res
        .output
        .edited_paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    edited_paths.sort();
    let payload = serde_json::json!({
        "verified_pass": true,
        "edited_paths": edited_paths,
    });
    Some(sha256_hex(canonical_json(&payload).as_bytes()))
}

fn polling_fingerprint(call: &ToolCall) -> Option<String> {
    if call.name.ends_with(".status")
        || call.name.ends_with(".poll")
        || call.name.ends_with(".output")
    {
        return Some(action_fingerprint(call));
    }
    if call.name == "shell.run" {
        let command = call
            .arguments
            .get("command")
            .and_then(serde_json::Value::as_str)?;
        if matches!(
            command.trim(),
            "git status"
                | "git status --short"
                | "git status --porcelain"
                | "docker ps"
                | "docker ps -a"
        ) {
            return Some(action_fingerprint(call));
        }
    }
    None
}

fn classify_error_family(text: &str) -> Option<ErrorFamily> {
    let normalized = text.trim().to_ascii_lowercase();
    let normalized = normalized.strip_prefix("error: ").unwrap_or(&normalized);
    let head = normalized
        .split_once(':')
        .map_or(normalized, |(head, _)| head)
        .trim();

    let family = match head {
        "permission denied" | "forbidden" | "access denied" => Some(ErrorFamily::PermissionDenied),
        "timeout" | "timed out" | "deadline exceeded" => Some(ErrorFamily::Timeout),
        "not found" | "enoent" => Some(ErrorFamily::NotFound),
        "invalid argument" | "validation failed" | "bad request" => {
            Some(ErrorFamily::InvalidArgument)
        }
        "unauthorized" | "authentication failed" | "invalid api key" => {
            Some(ErrorFamily::Authentication)
        }
        "connection refused" | "connection reset" | "network unreachable" | "dns error" => {
            Some(ErrorFamily::Network)
        }
        "too many requests" | "rate limit exceeded" => Some(ErrorFamily::RateLimit),
        _ => None,
    };
    if family.is_some() {
        return family;
    }

    // Conservative wrapped-form fallback for common stuck loops.
    if normalized.contains("permission denied")
        || normalized.contains("operation not permitted")
        || normalized.contains("access denied")
    {
        return Some(ErrorFamily::PermissionDenied);
    }
    if normalized.contains("timed out") || normalized.contains("timeout") {
        return Some(ErrorFamily::Timeout);
    }
    if normalized.contains("connection refused")
        || normalized.contains("connection reset")
        || normalized.contains("network unreachable")
        || normalized.contains("temporary failure in name resolution")
        || normalized.contains("dns")
    {
        return Some(ErrorFamily::Network);
    }
    if normalized.contains("too many requests")
        || normalized.contains("rate limit")
        || normalized.contains(" 429")
        || normalized.starts_with("429")
    {
        return Some(ErrorFamily::RateLimit);
    }
    if normalized.contains("unauthorized") || normalized.contains("invalid api key") {
        return Some(ErrorFamily::Authentication);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub passed: bool,
    /// True when no checker actually ran (e.g. no matching checker for the edited
    /// paths). A skipped result must never count as a verified pass.
    pub skipped: bool,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VerificationProvenance {
    pub checker: String,
    pub scope: Vec<String>,
    pub checked_at_ms: u64,
}

#[async_trait]
pub trait VerifyRunner: Send + Sync {
    fn checker_identity(&self) -> &str {
        "unknown"
    }

    async fn verify(
        &self,
        workspace_root: &Path,
        edited_paths: &[PathBuf],
    ) -> Result<VerifyResult, LoopError>;
}

/// Harness runner for a goal's declarative completion `check` command.
#[async_trait]
pub trait GoalCheckRunner: Send + Sync {
    fn checker_identity(&self) -> &str {
        "unknown"
    }

    async fn run_goal_check(
        &self,
        workspace_root: &Path,
        check: &str,
    ) -> Result<VerifyResult, LoopError>;
}

/// Input handed to an optional [`CompletionCritic`] before a turn is allowed to finish.
pub struct CriticRequest<'a> {
    pub session_id: &'a str,
    pub workspace_root: &'a Path,
    pub assistant_text: &'a str,
    pub edited_paths: &'a [PathBuf],
    pub lease: &'a CapabilityLease,
    pub store: &'a KernelStore,
    pub bus: &'a EventBus,
    pub belief: &'a SharedBeliefStore,
    pub provider: &'a dyn crate::provider::Provider,
    pub cancel: &'a CancellationToken,
}

/// Verdict returned by a [`CompletionCritic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CriticVerdict {
    Approve { notes: String },
    Reject { reasons: Vec<String> },
}

/// Optional pre-completion reviewer (e.g. a fresh-context adversarial verifier).
///
/// The loop calls `review` before allowing `TurnOutcome::Completed`; a `Reject` vetoes the
/// final reply so the agent continues with the reasons as a completion nudge.
#[async_trait]
pub trait CompletionCritic: Send + Sync {
    async fn review(&self, request: CriticRequest<'_>) -> Result<CriticVerdict, LoopError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopGate {
    AnnouncedNotDone,
    UnverifiedEdits,
    UnverifiedClaim,
    IncompletePlan,
    PlanRequired,
    GoalIncomplete,
}

impl StopGate {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnnouncedNotDone => "announced_not_done",
            Self::UnverifiedEdits => "unverified_edits",
            Self::UnverifiedClaim => "unverified_claim",
            Self::IncompletePlan => "incomplete_plan",
            Self::PlanRequired => "plan_required",
            Self::GoalIncomplete => "goal_incomplete",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopDecision {
    Allow,
    Veto { gate: StopGate, reason: String },
}

/// Evaluates whether an assistant response without tool calls is genuinely complete.
#[derive(Debug, Clone)]
pub struct StopChain {
    pub max_vetoes: u32,
    pub strict_completion: bool,
}

impl Default for StopChain {
    fn default() -> Self {
        Self {
            max_vetoes: 4,
            strict_completion: true,
        }
    }
}

impl StopChain {
    pub fn new(max_vetoes: u32, strict_completion: bool) -> Self {
        Self {
            max_vetoes,
            strict_completion,
        }
    }

    pub async fn evaluate(
        &self,
        assistant_text: &str,
        state: &mut TurnPolicyState,
        verify_runner: Option<&dyn VerifyRunner>,
        workspace_root: &Path,
    ) -> Result<StopDecision, LoopError> {
        if self.max_vetoes == 0 {
            return Ok(StopDecision::Allow);
        }

        if state.veto_count >= self.max_vetoes && !state.verification_config_refused {
            // The veto cap bounds nudges; it must not release an unfinished goal
            // or drop the plan requirement of a complex task.
            if let Some(reason) = goal_gate_veto(state.active_goal.as_ref()) {
                return Ok(StopDecision::Veto {
                    gate: StopGate::GoalIncomplete,
                    reason,
                });
            }
            if plan_required_missing(state) {
                return Ok(StopDecision::Veto {
                    gate: StopGate::PlanRequired,
                    reason: plan_required_reason(),
                });
            }
            return Ok(StopDecision::Allow);
        }

        if !state.unverified_edits.is_empty() {
            let edited: Vec<PathBuf> = state.unverified_edits.iter().cloned().collect();
            if let Some(runner) = verify_runner {
                let res = runner.verify(workspace_root, &edited).await?;
                state.verification_provenance = Some(VerificationProvenance {
                    checker: runner.checker_identity().to_owned(),
                    scope: edited
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect(),
                    checked_at_ms: vikram_kernel::now_ms(),
                });
                if res.passed && res.skipped {
                    let reason =
                        format!("verification was skipped (no checker ran): {}", res.summary);
                    if !state.verification_config_refused {
                        state.verification_config_refused = true;
                        state.push_reminder(
                            "policy.verify.skipped_config",
                            "Verification is skipped under the current configuration, so edited files cannot be verified as a passing check. Rerun with `--sandbox build` (or configure a workspace `.vikram/verify.json` checker) before treating this work as complete.",
                        );
                    }
                    state.veto_reasons.push(reason.clone());
                    return Ok(StopDecision::Veto {
                        gate: StopGate::UnverifiedEdits,
                        reason,
                    });
                } else if res.passed {
                    state.unverified_edits.clear();
                    state.has_verified_pass = true;
                    state.verification_config_refused = false;
                } else {
                    let reason = format!("verification check failed: {}", res.summary);
                    state.record_veto(reason.clone());
                    return Ok(StopDecision::Veto {
                        gate: StopGate::UnverifiedEdits,
                        reason,
                    });
                }
            } else {
                let paths_str: Vec<String> =
                    edited.iter().map(|p| p.display().to_string()).collect();
                let reason = format!(
                    "files were modified without a passing verification check: {}",
                    paths_str.join(", ")
                );
                state.record_veto(reason.clone());
                return Ok(StopDecision::Veto {
                    gate: StopGate::UnverifiedEdits,
                    reason,
                });
            }
        }

        if self.strict_completion
            && !state.has_verified_pass
            && claims_unverified_pass(assistant_text)
        {
            let reason =
                "response claims tests/build passed without a verified passing tool receipt in this turn"
                    .to_owned();
            state.record_veto(reason.clone());
            return Ok(StopDecision::Veto {
                gate: StopGate::UnverifiedClaim,
                reason,
            });
        }

        if state.plan_incomplete
            || state
                .active_plan
                .as_deref()
                .is_some_and(plan_has_unchecked_items)
        {
            let reason = "active plan still has incomplete checklist items".to_owned();
            state.record_veto(reason.clone());
            return Ok(StopDecision::Veto {
                gate: StopGate::IncompletePlan,
                reason,
            });
        }

        if plan_required_missing(state) {
            let reason = plan_required_reason();
            state.record_veto(reason.clone());
            return Ok(StopDecision::Veto {
                gate: StopGate::PlanRequired,
                reason,
            });
        }

        if let Some(reason) = goal_gate_veto(state.active_goal.as_ref()) {
            state.record_veto(reason.clone());
            return Ok(StopDecision::Veto {
                gate: StopGate::GoalIncomplete,
                reason,
            });
        }

        if self.strict_completion && looks_announced_not_done(assistant_text) {
            let reason =
                "response announces an upcoming action instead of completing the work".to_owned();
            state.record_veto(reason.clone());
            return Ok(StopDecision::Veto {
                gate: StopGate::AnnouncedNotDone,
                reason,
            });
        }

        Ok(StopDecision::Allow)
    }
}

fn goal_gate_veto(goal: Option<&crate::goal::GoalState>) -> Option<String> {
    let goal = goal?;
    match crate::goal::GoalCompletionGate::evaluate_final_reply(goal, goal.epoch()) {
        Ok(crate::goal::GoalFinalReplyDecision::Veto { reason }) => Some(reason),
        Ok(crate::goal::GoalFinalReplyDecision::Allow) => None,
        Err(err) => Some(format!("goal gate failed closed: {err}")),
    }
}

fn plan_required_reason() -> String {
    "complex task requires a plan: call plan.update with steps or a document before completing"
        .to_owned()
}

fn plan_required_missing(state: &TurnPolicyState) -> bool {
    state.intent.plan_requirement
        && state
            .active_plan
            .as_deref()
            .is_none_or(|plan| plan.trim().is_empty())
        && state
            .plan_document
            .as_deref()
            .is_none_or(|document| document.trim().is_empty())
}

/// Bounded admission policy for volatile reminder notes (A24).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderPolicy {
    pub max_per_step: usize,
    pub max_chars: usize,
    pub deny_ids: BTreeSet<String>,
}

impl Default for ReminderPolicy {
    fn default() -> Self {
        Self {
            max_per_step: 8,
            max_chars: 512,
            deny_ids: BTreeSet::new(),
        }
    }
}

#[derive(Clone)]
pub struct TurnPolicyConfig {
    /// Optional maximum number of normal steps before the loop runs a final
    /// text-only wrap-up step with tools disabled. `None` means unlimited.
    pub max_steps: Option<u32>,
    /// Consecutive blocks by stop hooks allowed in one turn before the loop lets the
    /// stop through (mirrors Claude Code's 8-block stop-hook cap).
    pub max_stop_hook_blocks: u32,
    pub stream_silence_timeout: Duration,
    pub max_overflow_retries: u32,
    pub max_truncation_continues: u32,
    pub max_vetoes: u32,
    pub strict_completion: bool,
    pub keep_recent_messages: usize,
    pub max_output_tokens: u32,
    pub model_context_window: Option<u64>,
    pub max_concurrency: usize,
    pub repeat_threshold: usize,
    pub error_threshold: usize,
    pub monologue_threshold: usize,
    pub proactive_compact_tokens: Option<usize>,
    /// Whether an action runs without a human. Independent of the confinement mode: one says
    /// *where* a command runs, this says *whether it is put to the operator first*.
    pub permissions: PermissionPosture,
    /// Optional ordered permission rule policy layered over `permissions`. `None` (or an empty
    /// policy) reproduces posture-only judging; rules can tighten or settle ordinary asks but
    /// never lift the hardline/destructive floor or `plan`/`unattended` refusals.
    pub permission_policy: Option<PermissionPolicy>,
    /// Optional project-scoped store used to persist `AllowAlways` answers as saved rules. Only
    /// installed for trusted workspaces; `None` keeps the existing kernel approval storage only.
    pub saved_permission_store: Option<SavedPermissionStore>,
    /// Whether the workspace is trusted for saving permission rules. When false the executor
    /// never writes to `saved_permission_store`.
    pub saved_permission_trusted: bool,
    /// Thinking / reasoning effort sent to the provider for each request.
    pub reasoning: crate::provider::ReasoningMode,
    pub hooks: Vec<Arc<dyn LoopHook>>,
    pub reminder_policy: ReminderPolicy,
    /// Optional completion critic consulted before a turn is allowed to complete.
    pub critic: Option<Arc<dyn CompletionCritic>>,
    /// Optional harness runner executing a goal's completion `check`.
    pub goal_check_runner: Option<Arc<dyn GoalCheckRunner>>,
}

impl std::fmt::Debug for TurnPolicyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnPolicyConfig")
            .field("max_steps", &self.max_steps)
            .field("max_stop_hook_blocks", &self.max_stop_hook_blocks)
            .field("stream_silence_timeout", &self.stream_silence_timeout)
            .field("max_overflow_retries", &self.max_overflow_retries)
            .field("max_truncation_continues", &self.max_truncation_continues)
            .field("max_vetoes", &self.max_vetoes)
            .field("strict_completion", &self.strict_completion)
            .field("keep_recent_messages", &self.keep_recent_messages)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("model_context_window", &self.model_context_window)
            .field("max_concurrency", &self.max_concurrency)
            .field("repeat_threshold", &self.repeat_threshold)
            .field("error_threshold", &self.error_threshold)
            .field("monologue_threshold", &self.monologue_threshold)
            .field("proactive_compact_tokens", &self.proactive_compact_tokens)
            .field("permissions", &self.permissions)
            .field("permission_policy", &self.permission_policy)
            .field(
                "saved_permission_store",
                &self.saved_permission_store.is_some(),
            )
            .field("saved_permission_trusted", &self.saved_permission_trusted)
            .field("reasoning", &self.reasoning)
            .field("hooks_len", &self.hooks.len())
            .field("reminder_policy", &self.reminder_policy)
            .field("critic", &self.critic.is_some())
            .field("goal_check_runner", &self.goal_check_runner.is_some())
            .finish()
    }
}

impl Default for TurnPolicyConfig {
    fn default() -> Self {
        Self {
            max_steps: None,
            max_stop_hook_blocks: 8,
            stream_silence_timeout: Duration::from_secs(60),
            max_overflow_retries: 2,
            max_truncation_continues: 3,
            max_vetoes: 4,
            strict_completion: true,
            keep_recent_messages: 6,
            max_output_tokens: 4096,
            model_context_window: None,
            max_concurrency: 8,
            repeat_threshold: 3,
            error_threshold: 3,
            monologue_threshold: 3,
            proactive_compact_tokens: Some(64_000),
            permissions: PermissionPosture::default(),
            permission_policy: None,
            saved_permission_store: None,
            saved_permission_trusted: false,
            reasoning: crate::provider::ReasoningMode::default(),
            hooks: Vec::new(),
            reminder_policy: ReminderPolicy::default(),
            critic: None,
            goal_check_runner: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnPolicyState {
    pub unverified_edits: BTreeSet<PathBuf>,
    pub recently_edited_files: Vec<PathBuf>,
    pub has_verified_pass: bool,
    pub verified_tool_calls: u32,
    pub failed_tool_calls: u32,
    pub last_failure_summary: Option<String>,
    pub require_tool_choice_next_step: bool,
    pub claim_guard_retries: u32,
    pub claim_guard_triggered: bool,
    pub hidden_failure_surfaced: bool,
    pub last_user_prompt: Option<String>,
    pub task_class: crate::intent::TaskClass,
    pub intent: crate::intent::IntentAssessment,
    pub active_plan: Option<String>,
    pub plan_document: Option<String>,
    pub plan_incomplete: bool,
    pub active_goal: Option<crate::goal::GoalState>,
    pub goal_check_attempt: Option<(String, usize)>,
    pub veto_count: u32,
    pub verification_config_refused: bool,
    pub veto_nudges: Vec<String>,
    pub veto_reasons: Vec<String>,
    pub stuck_guidance: Vec<String>,
    pub extra_notes: Vec<String>,
    pub resume_note: Option<String>,
    pub reminder_policy: ReminderPolicy,
    /// Ordered permission rule policy carried from `TurnPolicyConfig` into every step.
    pub permission_policy: PermissionPolicy,
    pub stuck_detector: StuckDetector,
    pub verification_provenance: Option<VerificationProvenance>,
}

impl TurnPolicyState {
    pub fn from_config(config: &TurnPolicyConfig) -> Self {
        Self {
            unverified_edits: BTreeSet::new(),
            recently_edited_files: Vec::new(),
            has_verified_pass: false,
            verified_tool_calls: 0,
            failed_tool_calls: 0,
            last_failure_summary: None,
            require_tool_choice_next_step: false,
            claim_guard_retries: 0,
            claim_guard_triggered: false,
            hidden_failure_surfaced: false,
            last_user_prompt: None,
            task_class: crate::intent::TaskClass::Standard,
            intent: crate::intent::IntentAssessment::default(),
            active_plan: None,
            plan_document: None,
            plan_incomplete: false,
            active_goal: None,
            goal_check_attempt: None,
            veto_count: 0,
            verification_config_refused: false,
            veto_nudges: Vec::new(),
            veto_reasons: Vec::new(),
            stuck_guidance: Vec::new(),
            extra_notes: Vec::new(),
            resume_note: None,
            reminder_policy: config.reminder_policy.clone(),
            permission_policy: config
                .permission_policy
                .clone()
                .unwrap_or_else(PermissionPolicy::empty),
            stuck_detector: StuckDetector::new(
                config.repeat_threshold,
                config.error_threshold,
                config.monologue_threshold,
            ),
            verification_provenance: None,
        }
    }

    /// Applies a fresh intent assessment, keeping `task_class` in sync.
    pub fn apply_intent(&mut self, intent: crate::intent::IntentAssessment) {
        self.task_class = intent.task_class;
        self.intent = intent;
    }

    /// Admits a volatile reminder note through the bounded A24 registry policy.
    pub fn push_reminder(&mut self, id: &str, text: impl Into<String>) -> bool {
        if self.reminder_policy.deny_ids.contains(id) {
            return false;
        }
        if self.extra_notes.len() >= self.reminder_policy.max_per_step {
            return false;
        }
        let mut text = text.into();
        if text.chars().count() > self.reminder_policy.max_chars {
            text = text.chars().take(self.reminder_policy.max_chars).collect();
        }
        if self.extra_notes.iter().any(|n| n == &text) {
            return false;
        }
        let _ = id;
        self.extra_notes.push(text);
        true
    }

    pub fn observe_tool_results(
        &mut self,
        tool_calls: &[ToolCall],
        results: &[ExecutedToolResult],
    ) {
        for res in results {
            if res.output.is_error {
                self.failed_tool_calls = self.failed_tool_calls.saturating_add(1);
                let trimmed = res.output.text.trim();
                if !trimmed.is_empty() {
                    let concise: String = trimmed.chars().take(200).collect();
                    self.last_failure_summary = Some(concise);
                }
            } else {
                self.verified_tool_calls = self.verified_tool_calls.saturating_add(1);
            }
            if !res.output.edited_paths.is_empty() {
                for path in &res.output.edited_paths {
                    self.unverified_edits.insert(path.clone());
                }
                self.has_verified_pass = false;
            }
            if res.output.verified_pass && !res.output.is_error {
                self.unverified_edits.clear();
                self.has_verified_pass = true;
            }
        }

        if let Some(signal) = self.stuck_detector.observe_step(tool_calls, results) {
            self.stuck_guidance.push(signal.guidance);
        }
    }

    pub fn record_veto(&mut self, reason: String) {
        self.veto_count = self.veto_count.saturating_add(1);
        self.veto_nudges.push(reason.clone());
        self.veto_reasons.push(reason);
    }

    pub fn clear_step_nudges(&mut self) {
        self.veto_nudges.clear();
        self.stuck_guidance.clear();
        self.extra_notes.clear();
        self.resume_note = None;
    }

    pub fn to_volatile_context(&self) -> VolatileContext {
        // When a unified resume note is present it already contains active plan/goal.
        let has_resume = self.resume_note.is_some();
        VolatileContext {
            unverified_edits: self.unverified_edits.iter().cloned().collect(),
            recently_edited_files: self.recently_edited_files.clone(),
            task_class: Some(format!(
                "{} — {}",
                self.task_class.as_str(),
                self.task_class.guidance()
            )),
            suggested_capabilities: self.intent.suggested_capabilities.clone(),
            plan_requirement: self.intent.plan_requirement,
            goal_expected: self.intent.goal_expected,
            active_plan: if has_resume {
                None
            } else {
                self.active_plan.clone()
            },
            plan_document: if has_resume {
                None
            } else {
                self.plan_document.clone()
            },
            active_goal: if has_resume {
                None
            } else {
                self.active_goal
                    .as_ref()
                    .map(crate::goal::format_goal_summary)
            },
            veto_nudges: self.veto_nudges.clone(),
            stuck_guidance: self.stuck_guidance.clone(),
            extra_notes: self.extra_notes.clone(),
            resume_note: self.resume_note.clone(),
        }
    }
}

fn plan_has_unchecked_items(plan: &str) -> bool {
    plan.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("- [ ]") || trimmed.starts_with("* [ ]")
    })
}

fn claims_unverified_pass(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let needles = [
        "all tests pass",
        "tests passed",
        "cargo test passed",
        "build succeeded",
        "clippy is clean",
        "verified passing",
    ];
    needles.iter().any(|n| lower.contains(n))
}

fn looks_announced_not_done(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let tail_phrases = [
        "let me now",
        "i will now",
        "i'll now",
        "next, i will",
        "about to run",
    ];
    tail_phrases.iter().any(|p| lower.contains(p)) || trimmed.ends_with(':')
}

/// Outcome of the post-turn Claim-vs-Execution Guard (`ITACHI`-inspired).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimGuardOutcome {
    Ok,
    /// Assistant prose claims an action occurred while `verified_tool_calls == 0`.
    UnverifiedActionClaim,
    /// One or more tool calls failed (`failed_tool_calls > 0`), and the assistant prose
    /// omits/hides the failure (`!admits_failure`).
    HiddenFailure {
        failure_summary: String,
    },
}

/// Returns `true` when `text` looks like a pure information/status question
/// (`did ...`, `have ...`, `what ...`, etc.), where an action claim check should not trigger.
pub fn is_question_prompt(text: &str) -> bool {
    let first = text
        .trim_start()
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    matches!(
        first.as_str(),
        "did" | "have" | "has" | "had" | "what" | "when" | "which" | "why" | "kya" | "क्या"
    )
}

/// Returns `true` when assistant prose claims an action was performed or is being performed.
pub fn claims_action(text: &str) -> bool {
    let normalized = text.replace('’', "'").to_ascii_lowercase();
    let tokens: Vec<&str> = normalized
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\''))
        .filter(|w| !w.is_empty())
        .collect();

    const AUX_VERBS: &[&str] = &[
        "set", "paus", "play", "open", "clos", "lower", "rais", "turn", "mut", "add", "sav",
        "creat", "schedul", "remind", "send", "sent", "mov", "delet", "cancel", "mark", "remov",
        "minimi", "maximi", "arrang", "start", "stopp", "updat", "wak", "notif", "mak", "edit",
        "writ", "wrote", "ran", "run", "fix", "built", "build", "test", "check", "install",
        "commit", "push", "deploy", "modif", "appli", "patch", "refactor", "execut",
    ];
    const BARE_PAST_VERBS: &[&str] = &[
        "set",
        "paused",
        "played",
        "opened",
        "closed",
        "lowered",
        "raised",
        "turned",
        "muted",
        "added",
        "saved",
        "created",
        "scheduled",
        "reminded",
        "sent",
        "moved",
        "deleted",
        "canceled",
        "cancelled",
        "marked",
        "removed",
        "minimized",
        "maximized",
        "arranged",
        "started",
        "stopped",
        "updated",
        "woke",
        "notified",
        "made",
        "edited",
        "wrote",
        "ran",
        "fixed",
        "built",
        "tested",
        "checked",
        "installed",
        "committed",
        "pushed",
        "deployed",
        "modified",
        "applied",
        "patched",
        "refactored",
        "executed",
    ];
    const ADVERBS: &[&str] = &["now", "just", "already", "also"];

    for i in 0..tokens.len() {
        let tok = tokens[i];
        let (has_aux, next_idx) = if matches!(tok, "i've" | "i'll" | "i'm") {
            (true, i + 1)
        } else if tok == "i"
            && tokens
                .get(i + 1)
                .is_some_and(|n| matches!(*n, "have" | "will" | "am"))
        {
            (true, i + 2)
        } else if tok == "i" {
            (false, i + 1)
        } else {
            continue;
        };

        let mut verb_idx = next_idx;
        if tokens.get(verb_idx).is_some_and(|w| ADVERBS.contains(w)) {
            verb_idx += 1;
        }
        let Some(&verb) = tokens.get(verb_idx) else {
            continue;
        };
        if has_aux {
            if AUX_VERBS.iter().any(|stem| verb.starts_with(stem)) {
                return true;
            }
        } else if BARE_PAST_VERBS.contains(&verb) {
            return true;
        }
    }

    false
}

/// Returns `true` when assistant prose explicitly acknowledges a failure, denial, or inability.
pub fn admits_failure(text: &str) -> bool {
    let normalized = text.replace('’', "'").to_ascii_lowercase();
    if normalized.contains("switched off")
        || normalized.contains("could not")
        || normalized.contains("did not")
        || normalized.contains("unable to")
    {
        return true;
    }
    for raw in normalized.split_whitespace() {
        let w = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'');
        if w.is_empty() {
            continue;
        }
        if w.ends_with("n't")
            || matches!(
                w,
                "not"
                    | "cannot"
                    | "unable"
                    | "fail"
                    | "failed"
                    | "failing"
                    | "failure"
                    | "couldn"
                    | "blocked"
                    | "denied"
                    | "error"
                    | "errors"
                    | "nahi"
                    | "nahin"
                    | "permission"
            )
        {
            return true;
        }
    }
    text.contains("नहीं") || text.contains("अनुमति")
}

/// Evaluates assistant prose against verified and failed tool execution counts.
pub fn check_claim_vs_execution(
    assistant_text: &str,
    state: &TurnPolicyState,
) -> ClaimGuardOutcome {
    if state.failed_tool_calls > 0
        && (!admits_failure(assistant_text)
            || (state.verified_tool_calls == 0 && claims_action(assistant_text)))
    {
        let summary = state
            .last_failure_summary
            .clone()
            .unwrap_or_else(|| "a tool call failed".to_owned());
        return ClaimGuardOutcome::HiddenFailure {
            failure_summary: summary,
        };
    }

    let is_question = state
        .last_user_prompt
        .as_deref()
        .is_some_and(is_question_prompt);
    if state.verified_tool_calls == 0
        && state.failed_tool_calls == 0
        && !is_question
        && claims_action(assistant_text)
    {
        return ClaimGuardOutcome::UnverifiedActionClaim;
    }

    ClaimGuardOutcome::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate_config() -> TurnPolicyConfig {
        TurnPolicyConfig {
            max_vetoes: 4,
            strict_completion: true,
            ..Default::default()
        }
    }

    #[test]
    fn reminder_policy_bounds_and_dedupes_extra_notes() {
        let mut state = TurnPolicyState::from_config(&TurnPolicyConfig {
            reminder_policy: ReminderPolicy {
                max_per_step: 2,
                max_chars: 10,
                deny_ids: BTreeSet::from(["blocked.reminder".to_owned()]),
            },
            ..Default::default()
        });
        assert!(!state.push_reminder("blocked.reminder", "hello"));
        assert!(state.push_reminder("ok.one", "0123456789abcdef"));
        assert_eq!(state.extra_notes, vec!["0123456789".to_owned()]);
        assert!(!state.push_reminder("ok.one", "0123456789")); // dedupe
        assert!(state.push_reminder("ok.two", "second"));
        assert!(!state.push_reminder("ok.three", "third")); // max_per_step
    }

    #[test]
    fn model_context_window_is_optional_and_defaults_to_none() {
        let config = TurnPolicyConfig::default();
        assert_eq!(config.model_context_window, None);

        let config = TurnPolicyConfig {
            model_context_window: Some(200_000),
            ..Default::default()
        };
        assert_eq!(config.model_context_window, Some(200_000));
    }

    fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    fn result(call: &ToolCall, output: ToolOutput) -> ExecutedToolResult {
        ExecutedToolResult {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            output,
            duration_ms: 0,
            artifact_uri: None,
            from_effect_log: false,
            aborted: false,
        }
    }

    fn observe(
        detector: &mut StuckDetector,
        call: &ToolCall,
        output: ToolOutput,
    ) -> Option<StuckSignal> {
        detector.observe_step(std::slice::from_ref(call), &[result(call, output)])
    }

    #[test]
    fn a_repeated_result_is_detected_when_the_action_changes() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let first = call("1", "shell.run", serde_json::json!({"command": "cat a"}));
        let second = call("2", "shell.run", serde_json::json!({"command": "cat b"}));
        let third = call("3", "shell.run", serde_json::json!({"command": "cat c"}));

        assert!(observe(&mut detector, &first, ToolOutput::ok("")).is_none());
        assert!(observe(&mut detector, &second, ToolOutput::ok("")).is_none());
        let signal = observe(&mut detector, &third, ToolOutput::ok("")).unwrap();

        assert_eq!(signal.shape, StuckShape::RepeatingResult);
        let fourth = call("4", "shell.run", serde_json::json!({"command": "cat d"}));
        assert!(observe(&mut detector, &fourth, ToolOutput::ok("")).is_none());
    }

    #[test]
    fn repeated_failures_are_grouped_by_an_explicit_error_family() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let first = call("1", "fs.read", serde_json::json!({"path": "/a"}));
        let second = call("2", "shell.run", serde_json::json!({"command": "cat b"}));
        let third = call("3", "fs.read", serde_json::json!({"path": "/c"}));

        assert!(
            observe(
                &mut detector,
                &first,
                ToolOutput::error("Permission denied: /a")
            )
            .is_none()
        );
        assert!(
            observe(
                &mut detector,
                &second,
                ToolOutput::error("permission denied: b")
            )
            .is_none()
        );
        let signal = observe(
            &mut detector,
            &third,
            ToolOutput::error("Permission denied: /c"),
        )
        .unwrap();

        assert_eq!(signal.shape, StuckShape::RepeatingErrorFamily);
        let fourth = call("4", "fs.read", serde_json::json!({"path": "/d"}));
        assert!(
            observe(
                &mut detector,
                &fourth,
                ToolOutput::error("Permission denied: /d")
            )
            .is_none()
        );
    }

    #[test]
    fn a_repeated_poll_without_a_state_change_is_detected() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let poll = call("1", "task.status", serde_json::json!({"id": "build-1"}));

        assert!(observe(&mut detector, &poll, ToolOutput::ok("running")).is_none());
        assert!(observe(&mut detector, &poll, ToolOutput::ok("running")).is_none());
        let signal = observe(&mut detector, &poll, ToolOutput::ok("running")).unwrap();

        assert_eq!(signal.shape, StuckShape::PollingRepeat);
        let other = call("2", "task.status", serde_json::json!({"id": "build-2"}));
        assert!(observe(&mut detector, &other, ToolOutput::ok("queued")).is_none());
    }

    #[test]
    fn a_repeated_verified_receipt_with_unchanged_outcome_is_detected() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let verify = call("1", "verify.run", serde_json::json!({"target": "test"}));
        let output = ToolOutput::ok("verified").with_verified_pass(true);

        assert!(observe(&mut detector, &verify, output.clone()).is_none());
        assert!(observe(&mut detector, &verify, output.clone()).is_none());
        let signal = observe(&mut detector, &verify, output).unwrap();

        assert_eq!(signal.shape, StuckShape::UnchangedVerifiedProgress);
        let other = call("2", "verify.run", serde_json::json!({"target": "lint"}));
        assert!(
            observe(
                &mut detector,
                &other,
                ToolOutput::ok("other verified").with_verified_pass(true)
            )
            .is_none()
        );
    }

    #[test]
    fn a_new_action_resets_progress_but_a_repeated_action_re_accumulates_it() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let first = call("1", "verify.run", serde_json::json!({"target": "first"}));
        let second = call("2", "verify.run", serde_json::json!({"target": "second"}));

        assert!(
            observe(
                &mut detector,
                &first,
                ToolOutput::ok("first verified").with_verified_pass(true)
            )
            .is_none()
        );
        assert!(
            observe(
                &mut detector,
                &first,
                ToolOutput::ok("first verified").with_verified_pass(true)
            )
            .is_none()
        );
        assert!(
            observe(
                &mut detector,
                &second,
                ToolOutput::ok("second verified").with_verified_pass(true)
            )
            .is_none()
        );
        assert!(
            observe(
                &mut detector,
                &second,
                ToolOutput::ok("second verified").with_verified_pass(true)
            )
            .is_none()
        );
        let signal = observe(
            &mut detector,
            &second,
            ToolOutput::ok("second verified").with_verified_pass(true),
        )
        .unwrap();

        assert_eq!(signal.shape, StuckShape::UnchangedVerifiedProgress);
    }

    #[test]
    fn error_families_use_an_explicit_taxonomy() {
        assert_eq!(
            classify_error_family("command failed: permission denied: /tmp/a"),
            Some(ErrorFamily::PermissionDenied)
        );
        assert_eq!(
            classify_error_family("connection refused by host"),
            Some(ErrorFamily::Network)
        );
        assert_eq!(
            classify_error_family("429 Too Many Requests"),
            Some(ErrorFamily::RateLimit)
        );
        assert_eq!(
            classify_error_family("Permission denied: /tmp/a"),
            Some(ErrorFamily::PermissionDenied)
        );
        assert_eq!(
            classify_error_family("Timeout: 30 seconds"),
            Some(ErrorFamily::Timeout)
        );
        assert_eq!(
            classify_error_family("Not found: /tmp/a"),
            Some(ErrorFamily::NotFound)
        );
        assert_eq!(
            classify_error_family("Invalid argument: mode"),
            Some(ErrorFamily::InvalidArgument)
        );
        assert_eq!(
            classify_error_family("Authentication failed: token"),
            Some(ErrorFamily::Authentication)
        );
        assert_eq!(
            classify_error_family("connection reset by peer"),
            Some(ErrorFamily::Network)
        );
        assert_eq!(classify_error_family("some unknown error"), None);
    }

    #[test]
    fn action_fingerprints_are_stable_across_equivalent_argument_objects() {
        let first = call(
            "1",
            "shell.run",
            serde_json::json!({"command": "cargo test", "options": {"b": 2, "a": 1}}),
        );
        let equivalent = call(
            "2",
            "shell.run",
            serde_json::json!({"options": {"a": 1, "b": 2}, "command": "cargo test"}),
        );
        let different = call(
            "3",
            "shell.run",
            serde_json::json!({"command": "cargo clippy", "options": {"a": 1, "b": 2}}),
        );

        assert_eq!(action_fingerprint(&first), action_fingerprint(&equivalent));
        assert_ne!(action_fingerprint(&first), action_fingerprint(&different));
    }

    #[test]
    fn the_existing_action_repeat_signal_still_fires() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let repeated = call("1", "shell.run", serde_json::json!({"command": "pwd"}));

        assert!(observe(&mut detector, &repeated, ToolOutput::ok("one")).is_none());
        assert!(observe(&mut detector, &repeated, ToolOutput::ok("two")).is_none());
        let signal = observe(&mut detector, &repeated, ToolOutput::ok("three")).unwrap();

        assert_eq!(signal.shape, StuckShape::RepeatingAction);
    }

    #[test]
    fn the_existing_exact_error_signal_still_fires() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let repeated = call("1", "shell.run", serde_json::json!({"command": "false"}));

        assert!(observe(&mut detector, &repeated, ToolOutput::error("exit code 1")).is_none());
        assert!(observe(&mut detector, &repeated, ToolOutput::error("exit code 1")).is_none());
        let signal = observe(&mut detector, &repeated, ToolOutput::error("exit code 1")).unwrap();

        assert_eq!(signal.shape, StuckShape::RepeatingError);
    }

    #[test]
    fn the_existing_alternating_signal_still_fires() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let a = call("1", "shell.run", serde_json::json!({"command": "a"}));
        let b = call("2", "shell.run", serde_json::json!({"command": "b"}));

        assert!(observe(&mut detector, &a, ToolOutput::ok("a1")).is_none());
        assert!(observe(&mut detector, &b, ToolOutput::ok("b1")).is_none());
        assert!(observe(&mut detector, &a, ToolOutput::ok("a2")).is_none());
        let signal = observe(&mut detector, &b, ToolOutput::ok("b2")).unwrap();

        assert_eq!(signal.shape, StuckShape::Alternating);
    }

    #[test]
    fn the_existing_monologue_signal_still_fires() {
        let mut detector = StuckDetector::new(3, 3, 3);

        assert!(detector.observe_step(&[], &[]).is_none());
        assert!(detector.observe_step(&[], &[]).is_none());
        let signal = detector.observe_step(&[], &[]).unwrap();

        assert_eq!(signal.shape, StuckShape::Monologue);
    }

    #[test]
    fn signal_counts_include_every_shape_and_preserve_one_shot_steering() {
        let mut detector = StuckDetector::new(3, 3, 3);
        let repeated = call("1", "shell.run", serde_json::json!({"command": "pwd"}));

        assert!(observe(&mut detector, &repeated, ToolOutput::ok("one")).is_none());
        assert!(observe(&mut detector, &repeated, ToolOutput::ok("two")).is_none());
        assert_eq!(
            observe(&mut detector, &repeated, ToolOutput::ok("three"))
                .unwrap()
                .shape,
            StuckShape::RepeatingAction
        );
        assert!(observe(&mut detector, &repeated, ToolOutput::ok("four")).is_none());

        let counts = detector.signal_counts();
        assert_eq!(counts.len(), 8);
        assert_eq!(counts["repeating_action"], 1);
        assert_eq!(counts["repeating_result"], 0);
        assert_eq!(counts["repeating_error_family"], 0);
        assert_eq!(counts["polling_repeat"], 0);
        assert_eq!(counts["unchanged_verified_progress"], 0);
    }

    struct ProvenanceRunner;

    #[async_trait]
    impl VerifyRunner for ProvenanceRunner {
        fn checker_identity(&self) -> &str {
            "test-checker"
        }

        async fn verify(
            &self,
            _workspace_root: &Path,
            _edited_paths: &[PathBuf],
        ) -> Result<VerifyResult, LoopError> {
            Ok(VerifyResult {
                passed: true,
                skipped: true,
                summary: "no checker ran".to_owned(),
            })
        }
    }

    #[tokio::test]
    async fn skipped_verification_records_provenance_and_remains_a_veto() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        state
            .unverified_edits
            .insert(PathBuf::from("/tmp/README.md"));
        let runner = ProvenanceRunner;
        let chain = StopChain::new(config.max_vetoes, config.strict_completion);

        let decision = chain
            .evaluate("done", &mut state, Some(&runner), Path::new("/tmp"))
            .await
            .unwrap();

        assert!(matches!(
            decision,
            StopDecision::Veto {
                gate: StopGate::UnverifiedEdits,
                ..
            }
        ));
        assert_eq!(state.veto_count, 0);
        assert!(!state.has_verified_pass);
        assert_eq!(state.unverified_edits.len(), 1);
        let provenance = state.verification_provenance.as_ref().unwrap();
        assert_eq!(provenance.checker, "test-checker");
        assert_eq!(provenance.scope, vec!["/tmp/README.md"]);
        assert!(provenance.checked_at_ms > 0);
    }

    #[tokio::test]
    async fn active_goal_vetoes_final_reply_until_verified_satisfied() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        let chain = StopChain::new(config.max_vetoes, config.strict_completion);
        let mut goal = crate::goal::GoalState::new("goal-1", "cargo test passes");
        state.active_goal = Some(goal.clone());

        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert!(matches!(
            decision,
            StopDecision::Veto {
                gate: StopGate::GoalIncomplete,
                ..
            }
        ));

        let epoch = goal.epoch();
        goal.record_verification(epoch, crate::goal::GoalVerification::Passed)
            .unwrap();
        let epoch = goal.epoch();
        goal.mark_satisfied(epoch).unwrap();
        state.active_goal = Some(goal);

        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert_eq!(decision, StopDecision::Allow);
    }

    #[tokio::test]
    async fn abandoned_goal_does_not_block_final_reply() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        let chain = StopChain::new(config.max_vetoes, config.strict_completion);
        let mut goal = crate::goal::GoalState::new("goal-1", "cargo test passes");
        let epoch = goal.epoch();
        goal.mark_abandoned(epoch).unwrap();
        state.active_goal = Some(goal);

        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert_eq!(decision, StopDecision::Allow);
    }

    #[tokio::test]
    async fn failed_goal_does_not_block_final_reply() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        let chain = StopChain::new(config.max_vetoes, config.strict_completion);
        let mut goal = crate::goal::GoalState::new("goal-1", "cargo test passes");
        let epoch = goal.epoch();
        goal.mark_failed(epoch).unwrap();
        state.active_goal = Some(goal);

        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert_eq!(decision, StopDecision::Allow);
    }

    #[tokio::test]
    async fn veto_cap_does_not_release_an_active_goal() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        state.veto_count = config.max_vetoes;
        state.active_goal = Some(crate::goal::GoalState::new("goal-1", "cargo test passes"));
        let chain = StopChain::new(config.max_vetoes, config.strict_completion);

        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert!(matches!(
            decision,
            StopDecision::Veto {
                gate: StopGate::GoalIncomplete,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn complex_task_without_a_plan_is_vetoed_until_plan_exists() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        state.apply_intent(crate::intent::classify_intent(
            "Refactor the sandbox gate across all crates",
        ));
        let chain = StopChain::new(config.max_vetoes, config.strict_completion);

        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert!(matches!(
            decision,
            StopDecision::Veto {
                gate: StopGate::PlanRequired,
                ..
            }
        ));

        state.active_plan = Some("- [x] (done) p1: step done".to_owned());
        let decision = chain
            .evaluate("done", &mut state, None, Path::new("/tmp"))
            .await
            .unwrap();
        assert_eq!(decision, StopDecision::Allow);
    }

    #[test]
    fn claim_vs_execution_detects_unverified_claims_and_hidden_failures() {
        let config = gate_config();
        let mut state = TurnPolicyState::from_config(&config);
        state.last_user_prompt = Some("Update the config file".to_owned());

        assert!(claims_action("I've updated the config file."));
        assert!(claims_action("I set the timer for 5 minutes."));
        assert!(!claims_action("I think the config is in src/."));
        assert!(is_question_prompt("Did you update the config?"));
        assert!(!is_question_prompt("Update the config."));
        assert!(admits_failure(
            "I couldn't update the file because permission was denied."
        ));
        assert!(!admits_failure("Everything is updated and ready!"));

        // Claim with 0 verified tool calls -> UnverifiedActionClaim
        assert_eq!(
            check_claim_vs_execution("I've updated the config file.", &state),
            ClaimGuardOutcome::UnverifiedActionClaim
        );

        // Question prompt exempts UnverifiedActionClaim
        state.last_user_prompt = Some("Did you update the config?".to_owned());
        assert_eq!(
            check_claim_vs_execution("I've updated the config file.", &state),
            ClaimGuardOutcome::Ok
        );

        // Failed tool call hidden by optimistic prose -> HiddenFailure
        state.last_user_prompt = Some("Run the build".to_owned());
        state.failed_tool_calls = 1;
        state.last_failure_summary = Some("cargo build exited with status 1".to_owned());
        assert_eq!(
            check_claim_vs_execution("All done!", &state),
            ClaimGuardOutcome::HiddenFailure {
                failure_summary: "cargo build exited with status 1".to_owned(),
            }
        );

        // Admitting the failure -> Ok
        assert_eq!(
            check_claim_vs_execution("The build failed with exit code 1.", &state),
            ClaimGuardOutcome::Ok
        );
    }
}
