//! Serialized merge integrator with verification gating and clean rollback.

use crate::process::{
    BoundedCommandError, DEFAULT_COMMAND_TIMEOUT, MAX_COMMAND_OUTPUT_BYTES, run_bounded_command,
};
use crate::worktree::{absolute_root, git_config_present, run_git};
use crate::{HiveError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};
use vikram_sandbox::{Sandbox, SandboxProfile};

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
    pub sandbox_profile: SandboxProfile,
    #[serde(default = "default_check_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
}

fn default_check_timeout_ms() -> u64 {
    DEFAULT_COMMAND_TIMEOUT.as_millis() as u64
}

fn default_max_output_bytes() -> usize {
    MAX_COMMAND_OUTPUT_BYTES
}

impl CommandWorkspaceCheck {
    /// Creates a new [`CommandWorkspaceCheck`] running `program` with `args` in `repo_root`,
    /// gated by `sandbox_profile`.
    pub fn new(
        program: impl Into<String>,
        args: Vec<String>,
        sandbox_profile: SandboxProfile,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            sandbox_profile,
            timeout_ms: default_check_timeout_ms(),
            max_output_bytes: MAX_COMMAND_OUTPUT_BYTES,
        }
    }

    /// Overrides the wall-clock timeout for the verification command.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout_ms = timeout.as_millis().clamp(1, u64::MAX as u128) as u64;
        self
    }
}

#[async_trait]
impl WorkspaceCheck for CommandWorkspaceCheck {
    async fn verify(&self, repo_root: &Path) -> std::result::Result<(), String> {
        if self.program.trim().is_empty() {
            return Err("workspace check program must not be empty".to_owned());
        }
        let root = absolute_root(repo_root);
        let sandbox = Sandbox::detect_with_profile(
            self.sandbox_profile,
            self.sandbox_profile.wants_network(),
            Vec::new(),
        );
        let cmd_display = if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        };

        let mut command = Command::new(&self.program);
        command.current_dir(&root).args(&self.args);
        sandbox
            .wrap_command_enforced(&mut command, &root)
            .map_err(|err| format!("sandbox refused `{cmd_display}`: {err}"))?;
        sandbox.apply_scrubbed_env(&mut command, &root);

        let output = run_bounded_command(
            tokio::process::Command::from(command),
            Duration::from_millis(self.timeout_ms.max(1)),
            self.max_output_bytes.max(1),
        )
        .await
        .map_err(|err| match err {
            BoundedCommandError::Timeout(_) => {
                format!(
                    "command `{cmd_display}` timed out after {}ms",
                    self.timeout_ms
                )
            }
            BoundedCommandError::Io(err) => {
                format!("failed to spawn `{}`: {err}", self.program)
            }
        })?;

        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let mut detail = match (stderr.is_empty(), stdout.is_empty()) {
                (false, false) => format!("{stderr}\nstdout: {stdout}"),
                (false, true) => stderr,
                (true, false) => stdout,
                (true, true) => "no output".to_owned(),
            };
            if output.stderr_truncated || output.stdout_truncated {
                detail.push_str("\n[output truncated]");
            }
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
#[derive(Debug)]
pub struct SerialMergeIntegrator {
    merge_lock: Mutex<()>,
    sandbox_profile: SandboxProfile,
}

impl SerialMergeIntegrator {
    /// Creates a new [`SerialMergeIntegrator`] whose `git` invocations are gated by
    /// `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self {
            merge_lock: Mutex::new(()),
            sandbox_profile,
        }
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

        let status = run_git(self.sandbox_profile, repo_root, &["status", "--porcelain"]).await?;
        if !status.trim().is_empty() {
            return Err(HiveError::DirtyWorkspace(format!(
                "refusing to merge `{candidate_branch}` into dirty workspace at `{}`:\n{}",
                repo_root.display(),
                status.trim()
            )));
        }

        let current_branch = run_git(
            self.sandbox_profile,
            repo_root,
            &["rev-parse", "--abbrev-ref", "HEAD"],
        )
        .await?
        .trim()
        .to_owned();
        if current_branch != target_branch {
            run_git(
                self.sandbox_profile,
                repo_root,
                &["checkout", target_branch],
            )
            .await?;
        }

        let pre_head = run_git(self.sandbox_profile, repo_root, &["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_owned();

        let merge_msg = format!("Merge branch '{candidate_branch}' into {target_branch}");
        let has_name = git_config_present(self.sandbox_profile, repo_root, "user.name").await?;
        let has_email = git_config_present(self.sandbox_profile, repo_root, "user.email").await?;
        let merge_res = if has_name && has_email {
            run_git(
                self.sandbox_profile,
                repo_root,
                &["merge", "--no-ff", "-m", &merge_msg, candidate_branch],
            )
            .await
        } else {
            run_git(
                self.sandbox_profile,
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
            let _ = run_git(self.sandbox_profile, repo_root, &["merge", "--abort"]).await;
            let _ = run_git(
                self.sandbox_profile,
                repo_root,
                &["reset", "--hard", &pre_head],
            )
            .await;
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
            run_git(
                self.sandbox_profile,
                repo_root,
                &["reset", "--hard", &pre_head],
            )
            .await?;
            return Err(HiveError::VerificationFailed {
                branch: candidate_branch.to_owned(),
                reason,
            });
        }

        let post_head = run_git(self.sandbox_profile, repo_root, &["rev-parse", "HEAD"])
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
