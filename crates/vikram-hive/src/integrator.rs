//! Serialized merge integrator with verification gating and clean rollback.

use crate::worktree::{git_config_present, run_git};
use crate::{HiveError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Verification gate executed after a candidate branch merges onto the target branch.
#[async_trait]
pub trait WorkspaceCheck: Send + Sync {
    async fn verify(&self, repo_root: &Path) -> std::result::Result<(), String>;
}

/// [`WorkspaceCheck`] executing an external command in `repo_root` via `tokio::process::Command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandWorkspaceCheck {
    pub program: String,
    pub args: Vec<String>,
}

impl CommandWorkspaceCheck {
    /// Creates a new [`CommandWorkspaceCheck`] running `program` with `args` in `repo_root`.
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

#[async_trait]
impl WorkspaceCheck for CommandWorkspaceCheck {
    async fn verify(&self, repo_root: &Path) -> std::result::Result<(), String> {
        if self.program.trim().is_empty() {
            return Err("workspace check program must not be empty".to_owned());
        }
        let output = Command::new(&self.program)
            .args(&self.args)
            .current_dir(repo_root)
            .output()
            .await
            .map_err(|e| format!("failed to spawn `{}`: {e}", self.program))?;

        if output.status.success() {
            Ok(())
        } else {
            let cmd_display = if self.args.is_empty() {
                self.program.clone()
            } else {
                format!("{} {}", self.program, self.args.join(" "))
            };
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = match (stderr.is_empty(), stdout.is_empty()) {
                (false, false) => format!("{stderr}\nstdout: {stdout}"),
                (false, true) => stderr,
                (true, false) => stdout,
                (true, true) => "no output".to_owned(),
            };
            Err(format!(
                "command `{cmd_display}` failed with {}: {detail}",
                output.status
            ))
        }
    }
}

/// Result of a verified serial merge into `target_branch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub branch: String,
    pub target_branch: String,
    pub pre_head: String,
    pub post_head: String,
}

/// Serializes candidate branch merges onto `target_branch` one at a time, rolling back on
/// merge conflict or [`WorkspaceCheck`] failure.
#[derive(Debug, Default)]
pub struct SerialMergeIntegrator {
    merge_lock: Mutex<()>,
}

impl SerialMergeIntegrator {
    /// Creates a new [`SerialMergeIntegrator`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires the serial merge mutex, checks out `target_branch`, merges `candidate_branch`,
    /// and runs `check.verify(repo_root)`. Rolls back to `pre_head` if merge conflicts or
    /// verification fails.
    pub async fn merge_branch(
        &self,
        repo_root: &Path,
        target_branch: &str,
        candidate_branch: &str,
        check: &dyn WorkspaceCheck,
    ) -> Result<MergeOutcome> {
        let _guard = self.merge_lock.lock().await;

        let status = run_git(repo_root, &["status", "--porcelain"]).await?;
        if !status.trim().is_empty() {
            return Err(HiveError::DirtyWorkspace(format!(
                "refusing to merge `{candidate_branch}` into dirty workspace at `{}`:\n{}",
                repo_root.display(),
                status.trim()
            )));
        }

        let current_branch = run_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await?
            .trim()
            .to_owned();
        if current_branch != target_branch {
            run_git(repo_root, &["checkout", target_branch]).await?;
        }

        let pre_head = run_git(repo_root, &["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_owned();

        let merge_msg = format!("Merge branch '{candidate_branch}' into {target_branch}");
        let has_name = git_config_present(repo_root, "user.name").await;
        let has_email = git_config_present(repo_root, "user.email").await;
        let merge_res = if has_name && has_email {
            run_git(
                repo_root,
                &["merge", "--no-ff", "-m", &merge_msg, candidate_branch],
            )
            .await
        } else {
            run_git(
                repo_root,
                &[
                    "-c",
                    "user.name=Vikram Hive",
                    "-c",
                    "user.email=hive@vikram.local",
                    "merge",
                    "--no-ff",
                    "-m",
                    &merge_msg,
                    candidate_branch,
                ],
            )
            .await
        };

        if let Err(err) = merge_res {
            warn!(
                branch = candidate_branch,
                target = target_branch,
                pre_head = %pre_head,
                "merge conflict or failure; aborting and resetting"
            );
            let _ = run_git(repo_root, &["merge", "--abort"]).await;
            let _ = run_git(repo_root, &["reset", "--hard", &pre_head]).await;
            return Err(HiveError::MergeConflict {
                branch: candidate_branch.to_owned(),
                detail: err.to_string(),
            });
        }

        if let Err(reason) = check.verify(repo_root).await {
            warn!(
                branch = candidate_branch,
                target = target_branch,
                pre_head = %pre_head,
                reason = %reason,
                "workspace check failed after merge; rolling back"
            );
            run_git(repo_root, &["reset", "--hard", &pre_head]).await?;
            return Err(HiveError::VerificationFailed {
                branch: candidate_branch.to_owned(),
                reason,
            });
        }

        let post_head = run_git(repo_root, &["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_owned();

        info!(
            branch = candidate_branch,
            target = target_branch,
            pre_head = %pre_head,
            post_head = %post_head,
            "verified serial merge completed"
        );

        Ok(MergeOutcome {
            branch: candidate_branch.to_owned(),
            target_branch: target_branch.to_owned(),
            pre_head,
            post_head,
        })
    }
}
