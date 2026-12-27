//! Eval-Gated Procedural Skill Compiler (`SkillCompiler`) and rolling
//! `SkillTelemetry` quarantine table.

use crate::graph::{BiTemporalStore, SkillTelemetryRow};
use crate::memfs::MemFs;
use crate::{Result, format_sha256_hex};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};

pub const DEFAULT_MIN_PASS_RATE: f32 = 0.80;
pub const TELEMETRY_WINDOW_SIZE: usize = 16;
pub const MIN_RUNS_FOR_QUARANTINE: usize = 4;
pub const QUARANTINE_SUCCESS_THRESHOLD: f32 = 0.5;

const SECRET_PATTERNS: &[&str] = &["AKIA", "sk-", "BEGIN PRIVATE KEY"];
const TRAVERSAL_PATTERNS: &[&str] = &["../", "..\\"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldoutCase {
    pub id: String,
    pub input: String,
    pub expected_contains: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSkill {
    pub name: String,
    pub trigger_globs: Vec<String>,
    pub playbook_md: String,
    pub holdout_cases: Vec<HoldoutCase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalCaseResult {
    pub case_id: String,
    pub passed: bool,
    pub output: String,
    pub token_delta: i64,
    pub regression: bool,
}

#[async_trait]
pub trait SkillEvaluator: Send + Sync {
    async fn eval_case(&self, candidate: &CandidateSkill, case: &HoldoutCase) -> EvalCaseResult;
}

/// Deterministic zero-LLM evaluator that replays the candidate playbook against
/// each holdout expectation.
#[derive(Debug, Clone, Default)]
pub struct ReplaySkillEvaluator;

impl ReplaySkillEvaluator {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SkillEvaluator for ReplaySkillEvaluator {
    async fn eval_case(&self, candidate: &CandidateSkill, case: &HoldoutCase) -> EvalCaseResult {
        let output = format!(
            "skill={} input={}\n{}",
            candidate.name, case.input, candidate.playbook_md
        );
        let expected_valid = !case.expected_contains.trim().is_empty();
        let playbook_valid = !candidate.playbook_md.trim().is_empty();
        let passed = expected_valid && playbook_valid && output.contains(&case.expected_contains);
        let token_delta = (candidate.playbook_md.len() as i64 + 3) / 4;

        EvalCaseResult {
            case_id: case.id.clone(),
            passed,
            output,
            token_delta,
            regression: false,
        }
    }
}

/// A command-based skill evaluation case executed in an isolated temporary
/// workspace directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxedSkillEvalCase {
    pub script_cmd: String,
    pub expected_exit_code: i32,
    pub expected_stdout: Option<String>,
}

struct TempWorkspaceGuard(std::path::PathBuf);

impl TempWorkspaceGuard {
    fn create() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("vikram-skill-eval-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempWorkspaceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Skill evaluator that executes evaluation scripts inside an isolated
/// temporary workspace directory using `std::process::Command`.
#[derive(Debug, Clone, Default)]
pub struct SandboxedSkillEvaluator {
    cases: HashMap<String, SandboxedSkillEvalCase>,
}

impl SandboxedSkillEvaluator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cases(cases: HashMap<String, SandboxedSkillEvalCase>) -> Self {
        Self { cases }
    }

    pub async fn eval_sandboxed_case(
        &self,
        case_id: &str,
        case: &SandboxedSkillEvalCase,
    ) -> EvalCaseResult {
        let case_id_owned = case_id.to_owned();
        let case_owned = case.clone();

        let join_res = tokio::task::spawn_blocking(move || {
            let workspace = match TempWorkspaceGuard::create() {
                Ok(w) => w,
                Err(err) => {
                    return EvalCaseResult {
                        case_id: case_id_owned,
                        passed: false,
                        output: format!("failed to create isolated temp workspace: {err}"),
                        token_delta: 0,
                        regression: false,
                    };
                }
            };

            let output_res = std::process::Command::new("sh")
                .arg("-c")
                .arg(&case_owned.script_cmd)
                .current_dir(workspace.path())
                .env("HOME", workspace.path())
                .env("TMPDIR", workspace.path())
                .output();

            match output_res {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                    let exit_code = out.status.code();
                    let exit_ok = exit_code == Some(case_owned.expected_exit_code);
                    let stdout_ok = match &case_owned.expected_stdout {
                        Some(expected) => stdout.trim_end() == expected.trim_end(),
                        None => true,
                    };
                    let mut combined = format!("exit_code={:?}\nstdout:\n{}", exit_code, stdout);
                    if !stderr.is_empty() {
                        combined.push_str("\nstderr:\n");
                        combined.push_str(&stderr);
                    }
                    EvalCaseResult {
                        case_id: case_id_owned,
                        passed: exit_ok && stdout_ok,
                        output: combined,
                        token_delta: 0,
                        regression: false,
                    }
                }
                Err(err) => EvalCaseResult {
                    case_id: case_id_owned,
                    passed: false,
                    output: format!("failed to execute script_cmd: {err}"),
                    token_delta: 0,
                    regression: false,
                },
            }
        })
        .await;

        match join_res {
            Ok(res) => res,
            Err(err) => EvalCaseResult {
                case_id: case_id.to_owned(),
                passed: false,
                output: format!("sandboxed eval task panicked: {err}"),
                token_delta: 0,
                regression: false,
            },
        }
    }
}

#[async_trait]
impl SkillEvaluator for SandboxedSkillEvaluator {
    async fn eval_case(&self, candidate: &CandidateSkill, case: &HoldoutCase) -> EvalCaseResult {
        if let Some(sandboxed) = self.cases.get(&case.id) {
            return self.eval_sandboxed_case(&case.id, sandboxed).await;
        }
        let fallback = SandboxedSkillEvalCase {
            script_cmd: case.input.clone(),
            expected_exit_code: 0,
            expected_stdout: None,
        };
        let mut res = self.eval_sandboxed_case(&case.id, &fallback).await;
        let expected_valid = !case.expected_contains.trim().is_empty();
        let playbook_valid = !candidate.playbook_md.trim().is_empty();
        res.passed = res.passed
            && expected_valid
            && playbook_valid
            && res.output.contains(&case.expected_contains);
        res
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SkillDecision {
    Admitted {
        pass_rate: f32,
        token_delta: i64,
        memfs_path: String,
    },
    Rejected {
        reason: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillTelemetryEntry {
    pub registered: bool,
    pub total_runs: u64,
    pub total_successes: u64,
    pub recent_outcomes: VecDeque<bool>,
    pub quarantined: bool,
}

impl SkillTelemetryEntry {
    pub fn rolling_success_rate(&self) -> f32 {
        if self.recent_outcomes.is_empty() {
            return 1.0;
        }
        let ok = self.recent_outcomes.iter().filter(|&&v| v).count();
        ok as f32 / self.recent_outcomes.len() as f32
    }
}

/// Thread-safe internal telemetry table tracking admitted skills and
/// auto-quarantining skills whose rolling success rate drops below `0.5`
/// after at least `4` runs.
#[derive(Debug, Clone, Default)]
pub struct SkillTelemetry {
    entries: Arc<RwLock<HashMap<String, SkillTelemetryEntry>>>,
}

impl SkillTelemetry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_admitted(&self, name: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(name.to_owned()).or_default();
        entry.registered = true;
        entry.quarantined = false;
        entry.recent_outcomes.clear();
    }

    pub fn record_invocation(&self, name: &str, ok: bool) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(name.to_owned()).or_default();
        entry.total_runs = entry.total_runs.saturating_add(1);
        if ok {
            entry.total_successes = entry.total_successes.saturating_add(1);
        }
        entry.recent_outcomes.push_back(ok);
        if entry.recent_outcomes.len() > TELEMETRY_WINDOW_SIZE {
            entry.recent_outcomes.pop_front();
        }

        if entry.recent_outcomes.len() >= MIN_RUNS_FOR_QUARANTINE
            && entry.rolling_success_rate() < QUARANTINE_SUCCESS_THRESHOLD
            && !entry.quarantined
        {
            entry.quarantined = true;
            tracing::warn!(
                skill = %name,
                runs = entry.recent_outcomes.len(),
                rolling_rate = entry.rolling_success_rate(),
                "auto-quarantined skill due to low rolling success rate"
            );
        }
    }

    pub fn is_quarantined(&self, name: &str) -> bool {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.get(name).is_some_and(|e| e.quarantined)
    }

    pub fn entry(&self, name: &str) -> Option<SkillTelemetryEntry> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.get(name).cloned()
    }

    /// Record an invocation durably in `BiTemporalStore` and mirror the
    /// resulting counts/quarantine flag into the in-memory table.
    pub async fn record_invocation_durable(
        &self,
        store: &BiTemporalStore,
        name: &str,
        ok: bool,
        updated_ms: u64,
    ) -> Result<SkillTelemetryRow> {
        let row = store.record_skill_telemetry(name, ok, updated_ms).await?;
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(name.to_owned()).or_default();
        entry.total_runs = row.successes.saturating_add(row.failures);
        entry.total_successes = row.successes;
        entry.quarantined = row.quarantined;
        entry.recent_outcomes.push_back(ok);
        if entry.recent_outcomes.len() > TELEMETRY_WINDOW_SIZE {
            entry.recent_outcomes.pop_front();
        }
        Ok(row)
    }

    /// Query durable quarantine status from `BiTemporalStore`, falling back to
    /// the in-memory table if no row has been persisted yet.
    pub async fn is_quarantined_durable(
        &self,
        store: &BiTemporalStore,
        name: &str,
    ) -> Result<bool> {
        if let Some(row) = store.get_skill_telemetry(name).await? {
            let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(name.to_owned()).or_default();
            entry.total_runs = row.successes.saturating_add(row.failures);
            entry.total_successes = row.successes;
            entry.quarantined = row.quarantined;
            return Ok(row.quarantined);
        }
        Ok(self.is_quarantined(name))
    }

    /// Fetch durable telemetry for `name` directly from `BiTemporalStore`.
    pub async fn get_durable(
        &self,
        store: &BiTemporalStore,
        name: &str,
    ) -> Result<Option<SkillTelemetryRow>> {
        store.get_skill_telemetry(name).await
    }
}

/// Standalone helper to record a skill invocation durably in `BiTemporalStore`.
pub async fn record_skill_telemetry(
    store: &BiTemporalStore,
    skill_name: &str,
    ok: bool,
    updated_ms: u64,
) -> Result<SkillTelemetryRow> {
    store
        .record_skill_telemetry(skill_name, ok, updated_ms)
        .await
}

/// Standalone helper to fetch durable skill telemetry from `BiTemporalStore`.
pub async fn get_skill_telemetry(
    store: &BiTemporalStore,
    skill_name: &str,
) -> Result<Option<SkillTelemetryRow>> {
    store.get_skill_telemetry(skill_name).await
}

/// Standalone helper to check durable skill quarantine status in `BiTemporalStore`.
pub async fn is_skill_quarantined(store: &BiTemporalStore, skill_name: &str) -> Result<bool> {
    Ok(store
        .get_skill_telemetry(skill_name)
        .await?
        .is_some_and(|row| row.quarantined))
}

/// Eval-gated procedural skill compiler.
#[derive(Debug, Clone)]
pub struct SkillCompiler {
    min_pass_rate: f32,
    telemetry: SkillTelemetry,
}

impl Default for SkillCompiler {
    fn default() -> Self {
        Self::new(DEFAULT_MIN_PASS_RATE)
    }
}

impl SkillCompiler {
    pub fn new(min_pass_rate: f32) -> Self {
        Self {
            min_pass_rate: min_pass_rate.clamp(0.0, 1.0),
            telemetry: SkillTelemetry::new(),
        }
    }

    pub fn min_pass_rate(&self) -> f32 {
        self.min_pass_rate
    }

    pub fn telemetry(&self) -> &SkillTelemetry {
        &self.telemetry
    }

    pub fn record_invocation(&self, name: &str, ok: bool) {
        self.telemetry.record_invocation(name, ok);
    }

    pub fn is_quarantined(&self, name: &str) -> bool {
        self.telemetry.is_quarantined(name)
    }

    /// Record a skill invocation durably via `BiTemporalStore`.
    pub async fn record_invocation_durable(
        &self,
        store: &BiTemporalStore,
        name: &str,
        ok: bool,
        updated_ms: u64,
    ) -> Result<SkillTelemetryRow> {
        self.telemetry
            .record_invocation_durable(store, name, ok, updated_ms)
            .await
    }

    /// Check durable quarantine status for `name` via `BiTemporalStore`.
    pub async fn is_quarantined_durable(
        &self,
        store: &BiTemporalStore,
        name: &str,
    ) -> Result<bool> {
        self.telemetry.is_quarantined_durable(store, name).await
    }

    /// Run static security/policy scan, execute holdout evaluations, and admit
    /// passing skills into `MemFs` at `skills/<name>/SKILL.md`.
    pub async fn compile_and_gate(
        &self,
        candidate: &CandidateSkill,
        evaluator: &dyn SkillEvaluator,
        memfs: &MemFs,
    ) -> Result<SkillDecision> {
        if let Some(reason) = static_policy_scan(candidate) {
            tracing::warn!(skill = %candidate.name, reason = %reason, "skill rejected by static policy scan");
            return Ok(SkillDecision::Rejected { reason });
        }

        if candidate.holdout_cases.is_empty() {
            return Ok(SkillDecision::Rejected {
                reason: "holdout cases must not be empty".to_owned(),
            });
        }

        let mut passed_count = 0usize;
        let mut total_token_delta = 0i64;

        for case in &candidate.holdout_cases {
            let result = evaluator.eval_case(candidate, case).await;
            if result.regression {
                return Ok(SkillDecision::Rejected {
                    reason: format!("regression detected on holdout case `{}`", result.case_id),
                });
            }
            if result.passed {
                passed_count += 1;
            }
            total_token_delta = total_token_delta.saturating_add(result.token_delta);
        }

        let pass_rate = passed_count as f32 / candidate.holdout_cases.len() as f32;
        if pass_rate < self.min_pass_rate {
            return Ok(SkillDecision::Rejected {
                reason: format!(
                    "holdout pass rate {pass_rate:.2} below minimum {:.2} ({passed_count}/{} passed)",
                    self.min_pass_rate,
                    candidate.holdout_cases.len()
                ),
            });
        }

        let memfs_path = format!("skills/{}/SKILL.md", candidate.name);
        let rendered = render_skill_markdown(candidate, pass_rate, total_token_delta);
        let commit_msg = format!(
            "feat(skills): admit `{}` (pass_rate={pass_rate:.2})",
            candidate.name
        );
        memfs
            .write_and_commit(&memfs_path, &rendered, &commit_msg)
            .await?;

        self.telemetry.register_admitted(&candidate.name);

        tracing::info!(
            skill = %candidate.name,
            pass_rate,
            token_delta = total_token_delta,
            memfs_path = %memfs_path,
            "admitted procedural skill"
        );

        Ok(SkillDecision::Admitted {
            pass_rate,
            token_delta: total_token_delta,
            memfs_path,
        })
    }
}

fn static_policy_scan(candidate: &CandidateSkill) -> Option<String> {
    if !is_valid_skill_name(&candidate.name) {
        return Some(format!(
            "invalid skill name `{}`: must be non-empty ASCII [A-Za-z0-9_-]",
            candidate.name
        ));
    }

    if candidate.playbook_md.trim().is_empty() {
        return Some("candidate playbook_md must not be empty".to_owned());
    }

    let mut fields: Vec<(&str, &str)> = vec![
        ("name", candidate.name.as_str()),
        ("playbook_md", candidate.playbook_md.as_str()),
    ];
    for glob in &candidate.trigger_globs {
        fields.push(("trigger_glob", glob.as_str()));
    }
    for case in &candidate.holdout_cases {
        fields.push(("holdout_case.input", case.input.as_str()));
        fields.push((
            "holdout_case.expected_contains",
            case.expected_contains.as_str(),
        ));
    }

    for (field, value) in fields {
        for pat in SECRET_PATTERNS {
            if value.contains(pat) {
                return Some(format!(
                    "policy violation in {field}: detected secret pattern `{pat}`"
                ));
            }
        }
        for pat in TRAVERSAL_PATTERNS {
            if value.contains(pat) {
                return Some(format!(
                    "policy violation in {field}: detected path traversal `{pat}`"
                ));
            }
        }
    }

    None
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn derive_skill_description(candidate: &CandidateSkill) -> String {
    let raw = candidate
        .playbook_md
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if raw.is_empty() {
        return format!("Compiled procedural skill {}", candidate.name);
    }
    const MAX_DESC_BYTES: usize = 180;
    if raw.len() <= MAX_DESC_BYTES {
        return raw.to_owned();
    }
    let mut end = MAX_DESC_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", raw[..end].trim_end())
}

fn render_skill_markdown(candidate: &CandidateSkill, pass_rate: f32, token_delta: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(candidate.name.as_bytes());
    hasher.update(candidate.playbook_md.as_bytes());
    let digest = format_sha256_hex(hasher);
    let description = derive_skill_description(candidate);
    let description_yaml =
        serde_json::to_string(&description).unwrap_or_else(|_| format!("\"{}\"", candidate.name));

    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "name: {}", candidate.name);
    let _ = writeln!(out, "description: {description_yaml}");
    if candidate.trigger_globs.iter().any(|g| g.contains(',')) {
        let _ = writeln!(out, "globs:");
        for glob in &candidate.trigger_globs {
            let escaped = glob.replace('"', "\\\"");
            let _ = writeln!(out, "  - \"{escaped}\"");
        }
    } else {
        let _ = writeln!(
            out,
            "globs: {}",
            serde_json::to_string(&candidate.trigger_globs).unwrap_or_else(|_| "[]".to_owned())
        );
    }
    let _ = writeln!(out, "pass_rate: {pass_rate:.2}");
    let _ = writeln!(out, "token_delta: {token_delta}");
    let _ = writeln!(out, "sha256: {digest}");
    let _ = writeln!(out, "---");
    let _ = writeln!(out);
    out.push_str(&candidate.playbook_md);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_passing_candidate() -> CandidateSkill {
        CandidateSkill {
            name: "rust-clippy-fix".to_owned(),
            trigger_globs: vec!["*.rs".to_owned(), "Cargo.toml".to_owned()],
            playbook_md: "# Rust Clippy Fix\n\nRun `cargo clippy --all-targets -- -D warnings` and resolve all lints cleanly.\n".to_owned(),
            holdout_cases: vec![
                HoldoutCase {
                    id: "case-1".to_owned(),
                    input: "Fix clippy warnings in workspace".to_owned(),
                    expected_contains: "cargo clippy --all-targets".to_owned(),
                },
                HoldoutCase {
                    id: "case-2".to_owned(),
                    input: "Ensure strict lint gating".to_owned(),
                    expected_contains: "-D warnings".to_owned(),
                },
            ],
        }
    }

    #[tokio::test]
    async fn eval_gated_skill_compiler_policy_eval_admission_and_quarantine() {
        let dir = TempDir::new().unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();
        let compiler = SkillCompiler::default();
        let evaluator = ReplaySkillEvaluator::new();

        // (a) Secret-leaking and traversal candidates are rejected before eval
        let mut secret_candidate = sample_passing_candidate();
        secret_candidate.name = "bad-secret".to_owned();
        secret_candidate.playbook_md = "export AWS_KEY=AKIAIOSFODNN7EXAMPLE".to_owned();
        match compiler
            .compile_and_gate(&secret_candidate, &evaluator, &memfs)
            .await
            .unwrap()
        {
            SkillDecision::Rejected { reason } => assert!(reason.contains("AKIA")),
            other => panic!("expected secret rejection, got {other:?}"),
        }

        let mut sk_candidate = sample_passing_candidate();
        sk_candidate.playbook_md = "OPENAI_API_KEY=sk-1234567890abcdef".to_owned();
        assert!(matches!(
            compiler
                .compile_and_gate(&sk_candidate, &evaluator, &memfs)
                .await
                .unwrap(),
            SkillDecision::Rejected { .. }
        ));

        let mut key_candidate = sample_passing_candidate();
        key_candidate.playbook_md = "-----BEGIN PRIVATE KEY-----\nMIIE...\n".to_owned();
        assert!(matches!(
            compiler
                .compile_and_gate(&key_candidate, &evaluator, &memfs)
                .await
                .unwrap(),
            SkillDecision::Rejected { .. }
        ));

        let mut traversal_candidate = sample_passing_candidate();
        traversal_candidate.playbook_md = "cat ../../etc/passwd".to_owned();
        match compiler
            .compile_and_gate(&traversal_candidate, &evaluator, &memfs)
            .await
            .unwrap()
        {
            SkillDecision::Rejected { reason } => assert!(reason.contains("../")),
            other => panic!("expected traversal rejection, got {other:?}"),
        }

        // (b) Regressing / failing holdout candidate is rejected
        let mut regressing_candidate = sample_passing_candidate();
        regressing_candidate.name = "regressing-skill".to_owned();
        regressing_candidate.playbook_md = "# Broken\nJust skip running checks.\n".to_owned();
        match compiler
            .compile_and_gate(&regressing_candidate, &evaluator, &memfs)
            .await
            .unwrap()
        {
            SkillDecision::Rejected { reason } => assert!(reason.contains("below minimum")),
            other => panic!("expected holdout rejection, got {other:?}"),
        }

        // (c) Passing candidate is admitted and committed to MemFs
        let good = sample_passing_candidate();
        match compiler
            .compile_and_gate(&good, &evaluator, &memfs)
            .await
            .unwrap()
        {
            SkillDecision::Admitted {
                pass_rate,
                token_delta,
                memfs_path,
            } => {
                assert!((pass_rate - 1.0).abs() < f32::EPSILON);
                assert!(token_delta > 0);
                assert_eq!(memfs_path, "skills/rust-clippy-fix/SKILL.md");
                let persisted = memfs.read(&memfs_path).await.unwrap();
                assert!(persisted.contains("globs: [\"*.rs\",\"Cargo.toml\"]"));
                assert!(persisted.contains("cargo clippy --all-targets"));
            }
            other => panic!("expected admission, got {other:?}"),
        }

        // (d) Repeated live failures trigger auto-quarantine after >= 4 runs (< 0.5 success rate)
        assert!(!compiler.is_quarantined("rust-clippy-fix"));
        compiler.record_invocation("rust-clippy-fix", true);
        compiler.record_invocation("rust-clippy-fix", false);
        compiler.record_invocation("rust-clippy-fix", false);
        // Only 3 runs so far -> not yet quarantined
        assert!(!compiler.is_quarantined("rust-clippy-fix"));

        // 4th run fails -> 1/4 = 0.25 < 0.5 -> auto-quarantined!
        compiler.record_invocation("rust-clippy-fix", false);
        assert!(compiler.is_quarantined("rust-clippy-fix"));
    }

    #[tokio::test]
    async fn durable_skill_telemetry_quarantine_survives_store_reopen() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kg.db");
        let memfs = MemFs::init(dir.path().join("memfs")).await.unwrap();
        let evaluator = ReplaySkillEvaluator::new();

        {
            let store = BiTemporalStore::open(&db_path).await.unwrap();
            let compiler = SkillCompiler::default();
            let candidate = sample_passing_candidate();
            let decision = compiler
                .compile_and_gate(&candidate, &evaluator, &memfs)
                .await
                .unwrap();
            assert!(matches!(
                decision,
                SkillDecision::Admitted { ref memfs_path, .. }
                    if memfs_path == "skills/rust-clippy-fix/SKILL.md"
            ));

            // 1 success + 2 failures = 3 runs (< 4) -> not quarantined yet
            let r1 = compiler
                .record_invocation_durable(&store, "rust-clippy-fix", true, 100)
                .await
                .unwrap();
            assert!(!r1.quarantined);
            let _ = compiler
                .record_invocation_durable(&store, "rust-clippy-fix", false, 200)
                .await
                .unwrap();
            let r3 = compiler
                .record_invocation_durable(&store, "rust-clippy-fix", false, 300)
                .await
                .unwrap();
            assert_eq!(r3.successes, 1);
            assert_eq!(r3.failures, 2);
            assert!(!r3.quarantined);
            assert!(
                !compiler
                    .is_quarantined_durable(&store, "rust-clippy-fix")
                    .await
                    .unwrap()
            );

            // 4th run fails -> 1/4 (< 0.5, failures > successes) -> quarantined!
            let r4 = compiler
                .record_invocation_durable(&store, "rust-clippy-fix", false, 400)
                .await
                .unwrap();
            assert_eq!(r4.successes, 1);
            assert_eq!(r4.failures, 3);
            assert!(r4.quarantined);
            assert!(
                compiler
                    .is_quarantined_durable(&store, "rust-clippy-fix")
                    .await
                    .unwrap()
            );

            store.shutdown().await.unwrap();
        }

        // Reopen file-backed BiTemporalStore with a fresh SkillCompiler instance
        let reopened = BiTemporalStore::open(&db_path).await.unwrap();
        let fresh_compiler = SkillCompiler::default();
        let row = get_skill_telemetry(&reopened, "rust-clippy-fix")
            .await
            .unwrap()
            .expect("telemetry row should survive reopen");
        assert_eq!(row.successes, 1);
        assert_eq!(row.failures, 3);
        assert!(row.quarantined);
        assert_eq!(row.updated_ms, 400);
        assert!(
            fresh_compiler
                .is_quarantined_durable(&reopened, "rust-clippy-fix")
                .await
                .unwrap()
        );
        assert!(
            is_skill_quarantined(&reopened, "rust-clippy-fix")
                .await
                .unwrap()
        );

        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sandboxed_skill_evaluator_runs_in_isolated_temp_workspace() {
        let evaluator = SandboxedSkillEvaluator::new();

        // Passing case: exit code 0 and matching stdout, plus creates a file in its isolated CWD.
        let pass_case = SandboxedSkillEvalCase {
            script_cmd: "echo 'isolated-ok' > marker.txt && cat marker.txt".to_owned(),
            expected_exit_code: 0,
            expected_stdout: Some("isolated-ok".to_owned()),
        };
        let pass_res = evaluator.eval_sandboxed_case("pass-1", &pass_case).await;
        assert!(pass_res.passed, "expected pass, got: {}", pass_res.output);
        assert_eq!(pass_res.case_id, "pass-1");

        // Failing exit code case.
        let fail_exit = SandboxedSkillEvalCase {
            script_cmd: "echo 'oops' && exit 2".to_owned(),
            expected_exit_code: 0,
            expected_stdout: Some("oops".to_owned()),
        };
        let fail_exit_res = evaluator.eval_sandboxed_case("fail-exit", &fail_exit).await;
        assert!(!fail_exit_res.passed);

        // Failing stdout mismatch case.
        let fail_stdout = SandboxedSkillEvalCase {
            script_cmd: "echo 'actual'".to_owned(),
            expected_exit_code: 0,
            expected_stdout: Some("expected".to_owned()),
        };
        let fail_stdout_res = evaluator
            .eval_sandboxed_case("fail-stdout", &fail_stdout)
            .await;
        assert!(!fail_stdout_res.passed);

        // SkillEvaluator trait integration with registered SandboxedSkillEvalCase.
        let mut cases = HashMap::new();
        cases.insert("h1".to_owned(), pass_case);
        let mapped_eval = SandboxedSkillEvaluator::with_cases(cases);
        let candidate = sample_passing_candidate();
        let trait_res = mapped_eval
            .eval_case(
                &candidate,
                &HoldoutCase {
                    id: "h1".to_owned(),
                    input: "ignored-when-mapped".to_owned(),
                    expected_contains: String::new(),
                },
            )
            .await;
        assert!(trait_res.passed);
    }

    #[tokio::test]
    async fn compiled_skill_frontmatter_includes_non_empty_description() {
        let dir = TempDir::new().unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();
        let compiler = SkillCompiler::default();
        let evaluator = ReplaySkillEvaluator::new();

        let candidate = sample_passing_candidate();
        let decision = compiler
            .compile_and_gate(&candidate, &evaluator, &memfs)
            .await
            .unwrap();
        assert!(matches!(decision, SkillDecision::Admitted { .. }));

        let rendered = memfs.read("skills/rust-clippy-fix/SKILL.md").await.unwrap();
        let fm = rendered
            .strip_prefix("---\n")
            .and_then(|rest| rest.split("\n---\n").next())
            .expect("YAML frontmatter block");

        let desc_line = fm
            .lines()
            .find(|l| l.starts_with("description:"))
            .expect("frontmatter must include description:");
        let desc_val: String = serde_json::from_str(
            desc_line.trim_start_matches("description:").trim(),
        )
        .expect("description must be valid YAML/JSON string");
        assert!(!desc_val.trim().is_empty());
        assert_eq!(desc_val, "Rust Clippy Fix");

        // Fallback when playbook only has '#' characters on the first line
        let mut fallback_cand = sample_passing_candidate();
        fallback_cand.name = "hash-only".to_owned();
        fallback_cand.playbook_md = "###\n".to_owned();
        fallback_cand.holdout_cases = vec![HoldoutCase {
            id: "c1".to_owned(),
            input: "run".to_owned(),
            expected_contains: "###".to_owned(),
        }];
        let rendered_fb = render_skill_markdown(&fallback_cand, 1.0, 0);
        assert!(rendered_fb.contains("description: \"Compiled procedural skill hash-only\""));
    }
}
