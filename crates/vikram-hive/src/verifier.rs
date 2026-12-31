//! Fresh-context read-only adversarial verifier running on `vikram_loop::run_turn`.

use crate::{HiveError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;
use vikram_kernel::{CapabilityLease, EventBus, KernelStore, SharedBeliefStore, TurnOutcome};
use vikram_loop::{
    ChatMessage, CompletionCritic, ContextAssembler, CriticRequest, CriticVerdict,
    FileStampTracker, LcmManager, LoopError, PathLockTable, PermissionPosture, PromptCacheGuard,
    Provider, ToolRegistry, TurnContext, TurnPolicyConfig, run_turn,
};
use vikram_sandbox::SandboxProfile;
use vikram_tools::{FsReadTool, SearchGlobTool, SearchGrepTool};

pub const VERIFIER_READONLY_TOOLS: &[&str] = &[
    "fs.read",
    "search.glob",
    "search.grep",
    "tools.search",
    "lcm.expand",
    "lcm.describe",
    "lcm.grep",
];

const VERIFIER_SYSTEM_PROMPT: &str = "\
You are an adversarial code reviewer. Evaluate ONLY the supplied diff and acceptance criteria \
from a fresh read-only context. Reject if requirements are unmet, tests/checks are missing or broken, \
or unrelated changes sneak in. Respond with strict JSON: \
{\"verdict\":\"approve\",\"notes\":\"...\"} or {\"verdict\":\"reject\",\"reasons\":[\"...\"]}.";

/// Structured decision emitted by [`AdversarialVerifier`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Approve { notes: String },
    Reject { reasons: Vec<String> },
}

/// Evaluates a final diff against acceptance criteria in an isolated read-only `run_turn` session.
#[derive(Debug, Default, Clone, Copy)]
pub struct AdversarialVerifier;

impl AdversarialVerifier {
    /// Builds a strictly read-only tool registry for adversarial verification.
    pub fn readonly_registry() -> Arc<ToolRegistry> {
        let registry = ToolRegistry::with_readonly_builtins();
        registry.register_core(Arc::new(FsReadTool));
        registry.register_core(Arc::new(SearchGlobTool));
        registry.register_core(Arc::new(SearchGrepTool));
        Arc::new(registry)
    }

    /// Spawns a fresh-context `vikram_loop::run_turn` evaluation turn with a strictly read-only
    /// narrowed [`CapabilityLease`] (`writable_roots = []`, `allow_network = false`, depth 0).
    #[allow(clippy::too_many_arguments)]
    pub async fn verify(
        &self,
        parent_lease: &CapabilityLease,
        repo_root: &Path,
        diff: &str,
        acceptance_criteria: &str,
        provider: &dyn Provider,
        registry: Option<Arc<ToolRegistry>>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        cancel: CancellationToken,
    ) -> Result<Verdict> {
        let readonly_tools = narrow_readonly_tools(parent_lease);
        let readonly_lease = parent_lease.narrow(
            Some(&readonly_tools),
            Some(&[]),
            false,
            parent_lease.expires_at_ms,
            0,
        )?;

        let session_id = format!("verifier-{}", Uuid::new_v4());
        let reg = registry.unwrap_or_else(Self::readonly_registry);
        let assembler = ContextAssembler::new(vec![ChatMessage::system(VERIFIER_SYSTEM_PROMPT)]);
        let mut cache_guard = PromptCacheGuard::new();
        let lcm = LcmManager::default();

        let prompt = format!(
            "Acceptance Criteria:\n{acceptance_criteria}\n\nDiff to Evaluate:\n```diff\n{diff}\n```\n\n\
             Return JSON {{\"verdict\":\"approve\",\"notes\":\"...\"}} or {{\"verdict\":\"reject\",\"reasons\":[\"...\"]}}."
        );
        let mut transcript = vec![ChatMessage::user(prompt)];

        let config = TurnPolicyConfig {
            max_steps: None,
            max_vetoes: 0,
            strict_completion: false,
            // The verifier is the harness's own trusted check on a read-only toolset; there
            // is nobody to ask inside its turn. The hardline floor still applies.
            permissions: PermissionPosture::Bypass,
            ..Default::default()
        };

        let result = run_turn(
            TurnContext {
                session_id: session_id.clone(),
                epoch: 1,
                starting_step_seq: 0,
                workspace_root: repo_root.to_path_buf(),
                provider,
                registry: reg,
                assembler: &assembler,
                cache_guard: &mut cache_guard,
                lcm: &lcm,
                store,
                bus,
                belief: belief_store,
                locks: Arc::new(PathLockTable::new()),
                stamps: Arc::new(FileStampTracker::new()),
                lease: readonly_lease,
                cancel,
                config,
                verify_runner: None,
                auto_compact_override: None,
            },
            &mut transcript,
        )
        .await?;

        debug!(
            session_id = %session_id,
            outcome = ?result.outcome,
            "adversarial verifier turn completed"
        );

        match result.outcome {
            TurnOutcome::Cancelled => Err(HiveError::Cancelled),
            TurnOutcome::Completed => Ok(parse_verdict(&result.final_text)),
            other => Ok(Verdict::Reject {
                reasons: vec![format!(
                    "adversarial verifier turn did not complete: {other:?}"
                )],
            }),
        }
    }
}

/// Loop completion critic backed by [`AdversarialVerifier`].
///
/// Reviews the workspace's tracked `git diff HEAD` on turns that edited files; turns with no
/// edits or no available git diff are approved without spending a model call.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoopCritic {
    sandbox_profile: SandboxProfile,
}

impl LoopCritic {
    /// Creates a critic whose git diff probe uses `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }

    async fn untracked_sections(&self, workspace_root: &Path, edited_paths: &[String]) -> String {
        let mut args: Vec<&str> = vec!["ls-files", "--others", "--"];
        args.extend(edited_paths.iter().map(String::as_str));
        let Ok(listing) =
            crate::worktree::run_git(self.sandbox_profile, workspace_root, &args).await
        else {
            return String::new();
        };
        const MAX_FILES: usize = 10;
        const MAX_BYTES_PER_FILE: usize = 32 * 1024;
        let root =
            std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        let mut out = String::new();
        for rel in listing
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(MAX_FILES)
        {
            let candidate = if Path::new(rel).is_absolute() {
                Path::new(rel).to_path_buf()
            } else {
                root.join(rel)
            };
            let Ok(canonical) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if !canonical.starts_with(&root) {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(&canonical) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(file) = std::fs::File::open(&canonical) else {
                continue;
            };
            let truncated = metadata.len() > MAX_BYTES_PER_FILE as u64;
            let mut bytes = Vec::new();
            if file
                .take(MAX_BYTES_PER_FILE as u64)
                .read_to_end(&mut bytes)
                .is_err()
            {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            out.push_str(&format!(
                "\n--- /dev/null\n+++ b/{rel}\n@@ untracked file @@\n{text}\n"
            ));
            if truncated {
                out.push_str("... (truncated)\n");
            }
        }
        out
    }
}

fn repo_pathspec(workspace_root: &Path, path: &Path) -> Option<String> {
    if !path.is_absolute() {
        let value = path.display().to_string();
        return (!value.is_empty()).then_some(value);
    }
    let canonical_root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        return Some(rel.display().to_string());
    }
    if let Ok(rel) = path.strip_prefix(&canonical_root) {
        return Some(rel.display().to_string());
    }
    let canonical_path = std::fs::canonicalize(path).ok()?;
    canonical_path
        .strip_prefix(&canonical_root)
        .ok()
        .map(|rel| rel.display().to_string())
}

#[async_trait::async_trait]
impl CompletionCritic for LoopCritic {
    async fn review(
        &self,
        request: CriticRequest<'_>,
    ) -> std::result::Result<CriticVerdict, LoopError> {
        if request.edited_paths.is_empty() {
            return Ok(CriticVerdict::Approve {
                notes: "no files edited in this turn".to_owned(),
            });
        }
        let edited_paths: Vec<String> = request
            .edited_paths
            .iter()
            .filter_map(|path| repo_pathspec(request.workspace_root, path))
            .filter(|path| !path.trim().is_empty())
            .collect();
        if edited_paths.is_empty() {
            return Ok(CriticVerdict::Approve {
                notes: "no reviewable edited paths in the workspace".to_owned(),
            });
        }
        let mut diff_args: Vec<&str> = vec!["diff", "--no-color", "HEAD", "--"];
        diff_args.extend(edited_paths.iter().map(String::as_str));
        let mut diff = match crate::worktree::run_git(
            self.sandbox_profile,
            request.workspace_root,
            &diff_args,
        )
        .await
        {
            Ok(diff) => diff,
            Err(err) => {
                return Ok(CriticVerdict::Approve {
                    notes: format!("critic diff probe skipped: {err}"),
                });
            }
        };
        let untracked = self
            .untracked_sections(request.workspace_root, &edited_paths)
            .await;
        if !untracked.trim().is_empty() {
            diff.push_str(&untracked);
        }
        if diff.trim().is_empty() {
            return Ok(CriticVerdict::Approve {
                notes: "no git diff available to review".to_owned(),
            });
        }
        let edited = edited_paths.join(", ");
        let criteria = format!(
            "Final assistant reply (task context):\n{}\n\nFiles edited in this turn: {edited}",
            request.assistant_text
        );
        let verdict = match AdversarialVerifier
            .verify(
                request.lease,
                request.workspace_root,
                &diff,
                &criteria,
                request.provider,
                None,
                request.store.clone(),
                request.bus.clone(),
                request.belief.clone(),
                request.cancel.clone(),
            )
            .await
        {
            Ok(verdict) => verdict,
            Err(_) if request.cancel.is_cancelled() => return Err(LoopError::Cancelled),
            Err(err) => {
                return Ok(CriticVerdict::Reject {
                    reasons: vec![format!("critic turn failed: {err}")],
                });
            }
        };
        Ok(match verdict {
            Verdict::Approve { notes } => CriticVerdict::Approve { notes },
            Verdict::Reject { reasons } => CriticVerdict::Reject { reasons },
        })
    }
}

fn narrow_readonly_tools(parent_lease: &CapabilityLease) -> HashSet<String> {
    let allowlist: HashSet<String> = VERIFIER_READONLY_TOOLS
        .iter()
        .map(|&name| name.to_owned())
        .collect();
    match &parent_lease.allowed_tools {
        None => allowlist,
        Some(parent_tools) => allowlist.intersection(parent_tools).cloned().collect(),
    }
}

/// Parses an adversarial verifier response into [`Verdict`], failing closed to `Reject`.
pub fn parse_verdict(raw: &str) -> Verdict {
    let trimmed = raw.trim();
    if let Some(verdict) = try_parse_json_verdict(trimmed) {
        return verdict;
    }

    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = strip_ci_prefix(trimmed, &upper, "APPROVED:")
        .or_else(|| strip_ci_prefix(trimmed, &upper, "APPROVE:"))
        .or_else(|| strip_ci_prefix(trimmed, &upper, "APPROVE"))
    {
        return Verdict::Approve {
            notes: rest.trim().to_owned(),
        };
    }

    if let Some(rest) = strip_ci_prefix(trimmed, &upper, "REJECTED:")
        .or_else(|| strip_ci_prefix(trimmed, &upper, "REJECT:"))
        .or_else(|| strip_ci_prefix(trimmed, &upper, "REJECT"))
    {
        let reasons: Vec<String> = rest
            .lines()
            .map(|l| l.trim().trim_start_matches(['-', '*']).trim())
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        return Verdict::Reject {
            reasons: if reasons.is_empty() {
                vec!["rejected without detailed reason".to_owned()]
            } else {
                reasons
            },
        };
    }

    Verdict::Reject {
        reasons: vec![format!("unparseable verifier verdict: {trimmed}")],
    }
}

fn strip_ci_prefix<'a>(orig: &'a str, upper: &str, prefix: &str) -> Option<&'a str> {
    if upper.starts_with(prefix) {
        orig.get(prefix.len()..)
    } else {
        None
    }
}

fn try_parse_json_verdict(text: &str) -> Option<Verdict> {
    if let Ok(v) = serde_json::from_str::<Verdict>(text) {
        return Some(v);
    }

    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Verdict>(&text[start..=end]).ok()
}
