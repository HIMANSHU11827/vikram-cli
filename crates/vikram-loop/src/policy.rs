//! Turn policy: `StuckDetector`, `StopChain`, `VerifyRunner`, and policy configuration/state.

use crate::LoopError;
use crate::context::VolatileContext;
use crate::permissions::PermissionPosture;
use crate::provider::{ChatMessage, CompletionRequest, ToolCall};
use crate::streaming_executor::{ExecutedToolResult, canonical_json, sha256_hex};
use crate::tool::ToolOutput;
use async_trait::async_trait;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vikram_kernel::LcmNodeRecord;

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StuckShape {
    RepeatingAction,
    RepeatingError,
    Alternating,
    Monologue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckSignal {
    pub shape: StuckShape,
    pub guidance: String,
}

/// Detects 4 distinct loop-stuck pathologies, firing each shape at most once per turn.
#[derive(Debug, Clone)]
pub struct StuckDetector {
    repeat_threshold: usize,
    error_threshold: usize,
    monologue_threshold: usize,
    action_history: Vec<(String, String)>,
    error_history: Vec<(String, String)>,
    consecutive_monologues: usize,
    fired: HashSet<StuckShape>,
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

        for call in tool_calls {
            let args_hash = sha256_hex(canonical_json(&call.arguments).as_bytes());
            self.action_history.push((call.name.clone(), args_hash));
        }

        for res in tool_results {
            if res.output.is_error {
                let err_key = res.output.text.trim().to_owned();
                self.error_history.push((res.tool.clone(), err_key));
            }
        }

        if let Some(signal) = self.check_repeating_error() {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub passed: bool,
    /// True when no checker actually ran (e.g. no matching checker for the edited
    /// paths). A skipped result must never count as a verified pass.
    pub skipped: bool,
    pub summary: String,
}

#[async_trait]
pub trait VerifyRunner: Send + Sync {
    async fn verify(
        &self,
        workspace_root: &Path,
        edited_paths: &[PathBuf],
    ) -> Result<VerifyResult, LoopError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopGate {
    AnnouncedNotDone,
    UnverifiedEdits,
    UnverifiedClaim,
    IncompletePlan,
}

impl StopGate {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnnouncedNotDone => "announced_not_done",
            Self::UnverifiedEdits => "unverified_edits",
            Self::UnverifiedClaim => "unverified_claim",
            Self::IncompletePlan => "incomplete_plan",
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
        if state.veto_count >= self.max_vetoes && !state.verification_config_refused {
            return Ok(StopDecision::Allow);
        }

        if !state.unverified_edits.is_empty() {
            let edited: Vec<PathBuf> = state.unverified_edits.iter().cloned().collect();
            if let Some(runner) = verify_runner {
                let res = runner.verify(workspace_root, &edited).await?;
                if res.passed && res.skipped {
                    let reason =
                        format!("verification was skipped (no checker ran): {}", res.summary);
                    if !state.verification_config_refused {
                        state.verification_config_refused = true;
                        state.extra_notes.push(
                            "Verification is skipped under the current configuration, so edited files cannot be verified as a passing check. Rerun with `--sandbox build` (or configure a workspace `.vikram/verify.json` checker) before treating this work as complete."
                                .to_owned(),
                        );
                    }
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

#[derive(Clone)]
pub struct TurnPolicyConfig {
    pub max_steps: u32,
    pub turn_timeout: Duration,
    pub stream_silence_timeout: Duration,
    pub max_overflow_retries: u32,
    pub max_truncation_continues: u32,
    pub max_vetoes: u32,
    pub strict_completion: bool,
    pub keep_recent_messages: usize,
    pub max_output_tokens: u32,
    pub max_concurrency: usize,
    pub repeat_threshold: usize,
    pub error_threshold: usize,
    pub monologue_threshold: usize,
    pub proactive_compact_tokens: Option<usize>,
    /// Whether an action runs without a human. Independent of the confinement mode: one says
    /// *where* a command runs, this says *whether it is put to the operator first*.
    pub permissions: PermissionPosture,
    pub hooks: Vec<Arc<dyn LoopHook>>,
}

impl std::fmt::Debug for TurnPolicyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnPolicyConfig")
            .field("max_steps", &self.max_steps)
            .field("turn_timeout", &self.turn_timeout)
            .field("stream_silence_timeout", &self.stream_silence_timeout)
            .field("max_overflow_retries", &self.max_overflow_retries)
            .field("max_truncation_continues", &self.max_truncation_continues)
            .field("max_vetoes", &self.max_vetoes)
            .field("strict_completion", &self.strict_completion)
            .field("keep_recent_messages", &self.keep_recent_messages)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("max_concurrency", &self.max_concurrency)
            .field("repeat_threshold", &self.repeat_threshold)
            .field("error_threshold", &self.error_threshold)
            .field("monologue_threshold", &self.monologue_threshold)
            .field("proactive_compact_tokens", &self.proactive_compact_tokens)
            .field("permissions", &self.permissions)
            .field("hooks_len", &self.hooks.len())
            .finish()
    }
}

impl Default for TurnPolicyConfig {
    fn default() -> Self {
        Self {
            max_steps: 24,
            turn_timeout: Duration::from_secs(300),
            stream_silence_timeout: Duration::from_secs(60),
            max_overflow_retries: 2,
            max_truncation_continues: 3,
            max_vetoes: 4,
            strict_completion: true,
            keep_recent_messages: 6,
            max_output_tokens: 4096,
            max_concurrency: 8,
            repeat_threshold: 3,
            error_threshold: 3,
            monologue_threshold: 3,
            proactive_compact_tokens: Some(64_000),
            permissions: PermissionPosture::default(),
            hooks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnPolicyState {
    pub unverified_edits: BTreeSet<PathBuf>,
    pub recently_edited_files: Vec<PathBuf>,
    pub has_verified_pass: bool,
    pub active_plan: Option<String>,
    pub plan_incomplete: bool,
    pub veto_count: u32,
    pub verification_config_refused: bool,
    pub veto_nudges: Vec<String>,
    pub stuck_guidance: Vec<String>,
    pub extra_notes: Vec<String>,
    pub stuck_detector: StuckDetector,
}

impl TurnPolicyState {
    pub fn from_config(config: &TurnPolicyConfig) -> Self {
        Self {
            unverified_edits: BTreeSet::new(),
            recently_edited_files: Vec::new(),
            has_verified_pass: false,
            active_plan: None,
            plan_incomplete: false,
            veto_count: 0,
            verification_config_refused: false,
            veto_nudges: Vec::new(),
            stuck_guidance: Vec::new(),
            extra_notes: Vec::new(),
            stuck_detector: StuckDetector::new(
                config.repeat_threshold,
                config.error_threshold,
                config.monologue_threshold,
            ),
        }
    }

    pub fn observe_tool_results(
        &mut self,
        tool_calls: &[ToolCall],
        results: &[ExecutedToolResult],
    ) {
        for res in results {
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
        self.veto_nudges.push(reason);
    }

    pub fn clear_step_nudges(&mut self) {
        self.veto_nudges.clear();
        self.stuck_guidance.clear();
        self.extra_notes.clear();
    }

    pub fn to_volatile_context(&self) -> VolatileContext {
        VolatileContext {
            unverified_edits: self.unverified_edits.iter().cloned().collect(),
            recently_edited_files: self.recently_edited_files.clone(),
            active_plan: self.active_plan.clone(),
            veto_nudges: self.veto_nudges.clone(),
            stuck_guidance: self.stuck_guidance.clone(),
            extra_notes: self.extra_notes.clone(),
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
