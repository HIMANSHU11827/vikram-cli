//! Ephemeral one-shot Subagent runner executing on `vikram_loop::run_turn`.

use crate::leases::normalize_path;
use crate::worktree::GitWorktreeManager;
use crate::{HiveError, Result};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;
use vikram_kernel::{
    ActivityState, CapabilityLease, EntityActivityEvent, EntityType, EventBus, EventMsg,
    KernelStore, SharedBeliefStore, TurnOutcome, now_ms,
};
use vikram_loop::{
    ChatMessage, ContextAssembler, FileStampTracker, LcmManager, PathLockTable, PermissionPosture,
    PromptCacheGuard, Provider, ToolRegistry, TurnContext, TurnPolicyConfig,
    fork_cache_aligned_prefix, run_turn,
};
use vikram_sandbox::SandboxProfile;

/// Specification for an ephemeral one-shot Subagent worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSpec {
    pub name: String,
    pub objective: String,
    pub model_hint: Option<String>,
    pub allowed_tools: Option<HashSet<String>>,
    pub writable_roots: Vec<PathBuf>,
    pub use_worktree: bool,
    pub max_steps: Option<u32>,
}

/// Result returned by both ephemeral Subagents and permanent Bots after running on `vikram-loop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentResult {
    pub session_id: String,
    pub outcome: TurnOutcome,
    pub assistant_text: String,
    pub artifact_uri: String,
    pub worktree_branch: Option<String>,
    pub diff_summary: Option<String>,
}

/// Runs ephemeral Subagents with narrowed capability leases, optional git worktrees, and CAS artifact logging.
#[derive(Debug, Default, Clone, Copy)]
pub struct SubagentRunner;

impl SubagentRunner {
    /// Executes one ephemeral subagent on `vikram_loop::run_turn` and persists its transcript/output to CAS.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        spec: &SubagentSpec,
        parent_lease: &CapabilityLease,
        repo_root: &Path,
        provider: &dyn Provider,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
        cancel: CancellationToken,
    ) -> Result<SubagentResult> {
        self.run_with_prefix(
            spec,
            parent_lease,
            repo_root,
            provider,
            registry,
            store,
            bus,
            belief_store,
            sandbox_profile,
            cancel,
            None,
        )
        .await
    }

    /// Executes one ephemeral subagent with an optional cache-aligned parent message prefix.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_prefix(
        &self,
        spec: &SubagentSpec,
        parent_lease: &CapabilityLease,
        repo_root: &Path,
        provider: &dyn Provider,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
        cancel: CancellationToken,
        parent_prefix: Option<Vec<ChatMessage>>,
    ) -> Result<SubagentResult> {
        if parent_lease.max_delegation_depth == 0 {
            return Err(HiveError::Kernel(
                vikram_kernel::KernelError::InvalidCapability(
                    "subagent delegation depth exhausted (max_delegation_depth == 0)".to_owned(),
                ),
            ));
        }
        let model_note = spec
            .model_hint
            .as_deref()
            .map(|m| format!("\nPreferred model: {m}"))
            .unwrap_or_default();
        let system_prompt = format!(
            "You are ephemeral subagent `{}`.{model_note}\nObjective: {}",
            spec.name, spec.objective
        );

        execute_agent_turn(AgentTurnRequest {
            kind_label: "subagent",
            agent_name: &spec.name,
            system_prompt: &system_prompt,
            user_prompt: &spec.objective,
            parent_prefix,
            allowed_tools: spec.allowed_tools.as_ref(),
            writable_roots: &spec.writable_roots,
            allow_network: parent_lease.allow_network,
            use_worktree: spec.use_worktree,
            max_steps: spec.max_steps,
            parent_lease,
            repo_root,
            provider,
            registry,
            store,
            bus,
            belief_store,
            sandbox_profile,
            cancel,
        })
        .await
    }
}

pub(crate) struct AgentTurnRequest<'a> {
    pub kind_label: &'a str,
    pub agent_name: &'a str,
    pub system_prompt: &'a str,
    pub user_prompt: &'a str,
    pub parent_prefix: Option<Vec<ChatMessage>>,
    pub allowed_tools: Option<&'a HashSet<String>>,
    pub writable_roots: &'a [PathBuf],
    pub allow_network: bool,
    pub use_worktree: bool,
    pub max_steps: Option<u32>,
    pub parent_lease: &'a CapabilityLease,
    pub repo_root: &'a Path,
    pub provider: &'a dyn Provider,
    pub registry: Arc<ToolRegistry>,
    pub store: KernelStore,
    pub bus: EventBus,
    pub belief_store: SharedBeliefStore,
    pub sandbox_profile: SandboxProfile,
    pub cancel: CancellationToken,
}

pub(crate) async fn execute_agent_turn(req: AgentTurnRequest<'_>) -> Result<SubagentResult> {
    if req.agent_name.trim().is_empty() {
        return Err(HiveError::InvalidInput(
            "agent name must not be empty".to_owned(),
        ));
    }
    if req.parent_lease.max_delegation_depth == 0 {
        return Err(HiveError::Kernel(
            vikram_kernel::KernelError::InvalidCapability(
                "subagent delegation depth exhausted (max_delegation_depth == 0)".to_owned(),
            ),
        ));
    }

    let safe_name = sanitize_name(req.agent_name);
    let run_uuid = Uuid::new_v4();
    let session_id = format!("{}-{safe_name}-{run_uuid}", req.kind_label);

    let wt_mgr = GitWorktreeManager::new(req.sandbox_profile);
    let worktree_dir = configured_worktree_base(req.repo_root).join(run_uuid.to_string());
    let branch_name = format!(
        "hive/{}-{safe_name}-{}",
        req.kind_label,
        &run_uuid.to_string()[..8]
    );

    let target_workspace = if req.use_worktree {
        &worktree_dir
    } else {
        req.repo_root
    };

    let resolved_roots =
        resolve_writable_roots(req.writable_roots, req.repo_root, target_workspace);
    let effective_parent: Cow<'_, CapabilityLease> = if req.use_worktree {
        Cow::Owned(map_parent_lease_for_worktree(
            req.parent_lease,
            req.repo_root,
            &worktree_dir,
        ))
    } else {
        Cow::Borrowed(req.parent_lease)
    };
    let child_lease = effective_parent.narrow(
        req.allowed_tools,
        Some(&resolved_roots),
        req.allow_network,
        req.parent_lease.expires_at_ms,
        0,
    )?;

    let mut worktree_handle = None;
    let mut base_ref = None;
    if req.use_worktree {
        let head = wt_mgr.current_head(req.repo_root).await?;
        let handle = wt_mgr
            .create_worktree(req.repo_root, &worktree_dir, &branch_name, &head)
            .await?;
        base_ref = Some(head);
        worktree_handle = Some(handle);
    }

    let (assembler, mut transcript) = match req.parent_prefix {
        Some(prefix) => (
            ContextAssembler::new(Vec::new()),
            fork_cache_aligned_prefix(&prefix, req.user_prompt),
        ),
        None => (
            ContextAssembler::new(vec![ChatMessage::system(req.system_prompt.to_owned())]),
            vec![ChatMessage::user(req.user_prompt.to_owned())],
        ),
    };
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();

    let config = TurnPolicyConfig {
        max_steps: req.max_steps,
        max_vetoes: 0,
        strict_completion: false,
        // A headless worker turn has nobody to ask. The spawn itself was already judged by the
        // caller's posture when it invoked `bot.run`/`subagent.spawn`; inside the turn the worker
        // must be able to work. The hardline floor and confinement still apply inside `judge`.
        permissions: PermissionPosture::Bypass,
        ..Default::default()
    };

    let (entity_type, entity_id) = if req.kind_label == "bot" {
        (EntityType::Bot, req.agent_name.to_owned())
    } else {
        (EntityType::Agent, session_id.clone())
    };
    let display_name = req.agent_name.to_owned();
    let task_summary = summarize_objective(req.user_prompt);
    let bus = req.bus.clone();

    let _ = bus
        .publish(
            &session_id,
            1,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id: entity_id.clone(),
                display_name: display_name.clone(),
                entity_type,
                activity: ActivityState::Thinking,
                task: task_summary,
                timestamp_ms: now_ms(),
            }),
        )
        .await;

    let turn_res = run_turn(
        TurnContext {
            session_id: session_id.clone(),
            epoch: 1,
            starting_step_seq: 0,
            workspace_root: target_workspace.to_path_buf(),
            provider: req.provider,
            registry: req.registry,
            assembler: &assembler,
            cache_guard: &mut cache_guard,
            lcm: &lcm,
            store: req.store.clone(),
            bus: req.bus,
            belief: req.belief_store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: child_lease,
            cancel: req.cancel,
            config,
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await;

    let turn_result = match turn_res {
        Ok(res) => res,
        Err(err) => {
            let _ = bus
                .publish(
                    &session_id,
                    1,
                    EventMsg::EntityActivity(EntityActivityEvent {
                        entity_id,
                        display_name,
                        entity_type,
                        activity: ActivityState::Failed,
                        task: None,
                        timestamp_ms: now_ms(),
                    }),
                )
                .await;
            if let Some(handle) = worktree_handle {
                let _ = wt_mgr
                    .remove_worktree(
                        req.repo_root,
                        &handle.worktree_dir,
                        Some(&handle.branch_name),
                    )
                    .await;
            }
            return Err(err.into());
        }
    };

    let (worktree_branch, diff_summary) = if let Some(handle) = worktree_handle {
        if turn_result.outcome == TurnOutcome::Completed {
            let commit_msg = format!("{} {}: {}", req.kind_label, req.agent_name, session_id);
            let committed = wt_mgr.commit_all(&handle.worktree_dir, &commit_msg).await?;
            let diff = match (committed.is_some(), base_ref.as_deref()) {
                (true, Some(base)) => Some(
                    wt_mgr
                        .diff_summary(req.repo_root, base, &handle.branch_name)
                        .await?,
                ),
                _ => None,
            };
            // Remove the temporary checkout directory while keeping the branch in git for merging.
            if let Err(err) = wt_mgr
                .remove_worktree(req.repo_root, &handle.worktree_dir, None)
                .await
            {
                warn!(error = %err, "failed to clean temporary worktree checkout");
            }
            (Some(handle.branch_name), diff)
        } else {
            let _ = wt_mgr
                .remove_worktree(
                    req.repo_root,
                    &handle.worktree_dir,
                    Some(&handle.branch_name),
                )
                .await;
            (None, None)
        }
    } else {
        (None, None)
    };

    let artifact_payload = serde_json::json!({
        "kind": req.kind_label,
        "name": req.agent_name,
        "session_id": session_id,
        "outcome": turn_result.outcome,
        "steps_taken": turn_result.steps_taken,
        "usage": turn_result.usage,
        "assistant_text": turn_result.final_text,
        "worktree_branch": worktree_branch,
        "diff_summary": diff_summary,
        "transcript": turn_result.transcript,
    });
    let artifact_bytes = serde_json::to_vec_pretty(&artifact_payload)?;
    let artifact_uri = req.store.put_artifact(&artifact_bytes).await?;

    debug!(
        session_id = %session_id,
        outcome = ?turn_result.outcome,
        artifact_uri = %artifact_uri,
        "finished agent turn"
    );

    let terminal_activity = match &turn_result.outcome {
        TurnOutcome::Completed => ActivityState::Completed,
        TurnOutcome::Cancelled => ActivityState::Cancelled,
        TurnOutcome::BudgetExhausted { .. } | TurnOutcome::Refused | TurnOutcome::Failed { .. } => {
            ActivityState::Failed
        }
    };
    let _ = bus
        .publish(
            &session_id,
            1,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id,
                display_name,
                entity_type,
                activity: terminal_activity,
                task: None,
                timestamp_ms: now_ms(),
            }),
        )
        .await;

    Ok(SubagentResult {
        session_id,
        outcome: turn_result.outcome,
        assistant_text: turn_result.final_text,
        artifact_uri,
        worktree_branch,
        diff_summary,
    })
}

fn summarize_objective(raw: &str) -> Option<String> {
    let normalized: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 120;
    let mut chars = normalized.chars();
    let clipped: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{clipped}..."))
    } else {
        Some(clipped)
    }
}

/// Base directory for new worktrees from `worktree.directory` config.
///
/// Relative paths resolve against the project/repository root, `~/` expands
/// from `$HOME` (or `$USERPROFILE`), and absolute paths are used as-is. Unset
/// or blank keeps the historical temp-dir location.
fn configured_worktree_base(repo_root: &Path) -> PathBuf {
    let configured = vikram_runtime::Config::load_in_workspace(repo_root)
        .ok()
        .and_then(|config| config.worktree.directory);
    resolve_worktree_base(repo_root, configured.as_deref())
}

fn resolve_worktree_base(repo_root: &Path, configured: Option<&str>) -> PathBuf {
    let Some(raw) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
        return canonical_or_normalized(&std::env::temp_dir().join("vikram-worktrees"));
    };
    let home = || {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home()
    {
        return canonical_or_normalized(&home.join(rest));
    }
    if raw == "~"
        && let Some(home) = home()
    {
        return canonical_or_normalized(&home);
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        canonical_or_normalized(path)
    } else {
        canonical_or_normalized(&repo_root.join(path))
    }
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
    let norm = normalize_path(path);
    if let Ok(canon) = std::fs::canonicalize(&norm) {
        return canon;
    }
    let mut existing = norm.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
            _ => return norm,
        }
    }
    let mut out = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        out.push(part);
    }
    normalize_path(&out)
}

fn map_path_to_worktree(
    path: &Path,
    repo_root: &Path,
    worktree_dir: &Path,
    map_ancestor_to_root: bool,
) -> PathBuf {
    let repo_norm = normalize_path(repo_root);
    let root_norm = normalize_path(path);
    if let Ok(rel) = root_norm.strip_prefix(&repo_norm) {
        return normalize_path(&if rel.as_os_str().is_empty() {
            worktree_dir.to_path_buf()
        } else {
            worktree_dir.join(rel)
        });
    }

    let repo_canon = canonical_or_normalized(repo_root);
    let root_canon = canonical_or_normalized(path);
    if let Ok(rel) = root_canon.strip_prefix(&repo_canon) {
        return normalize_path(&if rel.as_os_str().is_empty() {
            worktree_dir.to_path_buf()
        } else {
            worktree_dir.join(rel)
        });
    }

    if map_ancestor_to_root
        && (repo_norm.starts_with(&root_norm) || repo_canon.starts_with(&root_canon))
    {
        return worktree_dir.to_path_buf();
    }

    root_norm
}

fn map_parent_lease_for_worktree(
    parent_lease: &CapabilityLease,
    repo_root: &Path,
    worktree_dir: &Path,
) -> CapabilityLease {
    let mut mapped = parent_lease.clone();
    mapped.writable_roots = parent_lease
        .writable_roots
        .iter()
        .map(|root| map_path_to_worktree(root, repo_root, worktree_dir, true))
        .collect();
    mapped
}

fn resolve_writable_roots(
    roots: &[PathBuf],
    repo_root: &Path,
    target_workspace: &Path,
) -> Vec<PathBuf> {
    if roots.is_empty() {
        return Vec::new();
    }
    roots
        .iter()
        .map(|root| {
            if root.is_relative() {
                let joined = if root == Path::new(".") {
                    target_workspace.to_path_buf()
                } else {
                    target_workspace.join(root)
                };
                normalize_path(&joined)
            } else if target_workspace != repo_root {
                map_path_to_worktree(root, repo_root, target_workspace, false)
            } else {
                normalize_path(root)
            }
        })
        .collect()
}

pub(crate) fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "worker".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_worktree_base;

    #[test]
    fn worktree_base_resolves_config_relative_absolute_and_empty() {
        let root = std::env::temp_dir().join("vikram-worktree-base-test");
        let default = resolve_worktree_base(&root, None);
        assert!(default.ends_with("vikram-worktrees"));
        assert_eq!(resolve_worktree_base(&root, Some("   ")), default);

        let relative = resolve_worktree_base(&root, Some("../trees"));
        assert!(relative.ends_with("trees"));
        assert!(!relative.ends_with("vikram-worktrees"));

        let absolute = root.join("custom-trees");
        assert_eq!(
            resolve_worktree_base(&root, Some(absolute.to_str().unwrap())),
            absolute
        );
    }
}
