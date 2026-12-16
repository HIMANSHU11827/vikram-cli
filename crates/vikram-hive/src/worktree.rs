//! Async `git worktree` lifecycle management for isolated parallel execution.

use crate::process::{DEFAULT_COMMAND_TIMEOUT, MAX_COMMAND_OUTPUT_BYTES, run_bounded_command};
use crate::{HiveError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::debug;
use vikram_sandbox::{Sandbox, SandboxProfile};

/// Metadata for an isolated git worktree checked out on a dedicated branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub worktree_dir: PathBuf,
    pub branch_name: String,
    pub base_ref: String,
}

/// Manages creation, commit, diff inspection, and cleanup of `git worktree` directories.
#[derive(Debug, Clone, Copy)]
pub struct GitWorktreeManager {
    sandbox_profile: SandboxProfile,
}

impl GitWorktreeManager {
    /// Creates a manager whose `git` invocations are gated by `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }

    /// Creates an isolated worktree at `worktree_dir` on a new `branch_name` starting at `base_ref`.
    pub async fn create_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch_name: &str,
        base_ref: &str,
    ) -> Result<WorktreeHandle> {
        if let Some(parent) = worktree_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            let parent_buf = parent.to_path_buf();
            tokio::task::spawn_blocking(move || std::fs::create_dir_all(&parent_buf))
                .await
                .map_err(|e| HiveError::Io(std::io::Error::other(e)))??;
        }

        let wt_str = worktree_dir.to_string_lossy().into_owned();
        run_git(
            self.sandbox_profile,
            repo_root,
            &["worktree", "add", "-b", branch_name, &wt_str, base_ref],
        )
        .await?;

        debug!(
            repo = %repo_root.display(),
            worktree = %worktree_dir.display(),
            branch = branch_name,
            base_ref,
            "created git worktree"
        );

        Ok(WorktreeHandle {
            repo_root: repo_root.to_path_buf(),
            worktree_dir: worktree_dir.to_path_buf(),
            branch_name: branch_name.to_owned(),
            base_ref: base_ref.to_owned(),
        })
    }

    /// Stages all changes in `worktree_dir` and creates a commit if dirty.
    /// Returns `Ok(None)` when the working tree has nothing to commit.
    pub async fn commit_all(&self, worktree_dir: &Path, msg: &str) -> Result<Option<String>> {
        run_git(self.sandbox_profile, worktree_dir, &["add", "-A"]).await?;

        let status = run_git(
            self.sandbox_profile,
            worktree_dir,
            &["status", "--porcelain"],
        )
        .await?;
        if status.trim().is_empty() {
            return Ok(None);
        }

        let has_name = git_config_present(self.sandbox_profile, worktree_dir, "user.name").await?;
        let has_email =
            git_config_present(self.sandbox_profile, worktree_dir, "user.email").await?;
        if has_name && has_email {
            run_git(self.sandbox_profile, worktree_dir, &["commit", "-m", msg]).await?;
        } else {
            run_git(
                self.sandbox_profile,
                worktree_dir,
                &[
                    "-c",
                    "user.name=Vikram Hive",
                    "-c",
                    "user.email=hive@vikram.local",
                    "commit",
                    "-m",
                    msg,
                ],
            )
            .await?;
        }

        let sha = self.current_head(worktree_dir).await?;
        Ok(Some(sha))
    }

    /// Returns a `--stat` + unified patch diff summary between `base_ref` and `branch`.
    pub async fn diff_summary(
        &self,
        repo_root: &Path,
        base_ref: &str,
        branch: &str,
    ) -> Result<String> {
        let range = format!("{base_ref}...{branch}");
        let diff = run_git(
            self.sandbox_profile,
            repo_root,
            &["diff", "--stat", "--patch", &range],
        )
        .await?;
        Ok(diff.trim().to_owned())
    }

    /// Removes the worktree directory, prunes metadata, and optionally deletes `branch_name`.
    pub async fn remove_worktree(
        &self,
        repo_root: &Path,
        worktree_dir: &Path,
        branch_name: Option<&str>,
    ) -> Result<()> {
        if worktree_dir.exists() {
            let wt_str = worktree_dir.to_string_lossy().into_owned();
            if let Err(err) = run_git(
                self.sandbox_profile,
                repo_root,
                &["worktree", "remove", "--force", &wt_str],
            )
            .await
            {
                debug!(error = %err, "git worktree remove failed; removing dir and pruning");
                let wt_dir = worktree_dir.to_path_buf();
                let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&wt_dir)).await;
            }
        }
        let _ = run_git(self.sandbox_profile, repo_root, &["worktree", "prune"]).await;

        if let Some(branch) = branch_name {
            self.delete_branch_if_exists(repo_root, branch).await?;
        }
        Ok(())
    }

    /// Deletes a local branch if it exists.
    pub async fn delete_branch_if_exists(&self, repo_root: &Path, branch: &str) -> Result<()> {
        let ref_name = format!("refs/heads/{branch}");
        let root = absolute_root(repo_root);
        let sandbox = Sandbox::detect_with_profile(
            self.sandbox_profile,
            self.sandbox_profile.wants_network(),
            Vec::new(),
        );
        let mut command = Command::new("git");
        command
            .current_dir(&root)
            .args(["show-ref", "--verify", "--quiet", &ref_name]);
        sandbox
            .wrap_command_enforced(&mut command, &root)
            .map_err(|err| HiveError::SandboxRefused {
                command: format!("git show-ref --verify --quiet {ref_name}"),
                reason: err.to_string(),
            })?;
        sandbox.apply_scrubbed_env(&mut command, &root);

        let output = run_bounded_command(
            tokio::process::Command::from(command),
            DEFAULT_COMMAND_TIMEOUT,
            MAX_COMMAND_OUTPUT_BYTES,
        )
        .await
        .map_err(|err| HiveError::Git {
            command: format!("git show-ref --verify --quiet {ref_name}"),
            stderr: err.to_string(),
        })?;
        let exists = output.status.success();
        if exists {
            run_git(self.sandbox_profile, &root, &["branch", "-D", branch]).await?;
        }
        Ok(())
    }

    /// Returns the full commit SHA of `HEAD` in `repo_dir`.
    pub async fn current_head(&self, repo_dir: &Path) -> Result<String> {
        let sha = run_git(self.sandbox_profile, repo_dir, &["rev-parse", "HEAD"]).await?;
        Ok(sha.trim().to_owned())
    }

    /// Returns the checked-out branch name in `repo_dir`.
    pub async fn current_branch(&self, repo_dir: &Path) -> Result<String> {
        let branch = run_git(
            self.sandbox_profile,
            repo_dir,
            &["rev-parse", "--abbrev-ref", "HEAD"],
        )
        .await?;
        Ok(branch.trim().to_owned())
    }
}

/// Absolute, because a relative root reaches bubblewrap as `--bind . .` and rebinds `/` onto the
/// workspace. `rules_for` absolutises too; this keeps the child's `current_dir` in agreement.
pub(crate) fn absolute_root(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) async fn run_git(
    sandbox_profile: SandboxProfile,
    repo_dir: &Path,
    args: &[&str],
) -> Result<String> {
    let root = absolute_root(repo_dir);
    let sandbox =
        Sandbox::detect_with_profile(sandbox_profile, sandbox_profile.wants_network(), Vec::new());
    let command_display = format!("git {}", args.join(" "));

    let mut command = Command::new("git");
    command.current_dir(&root).args(args);
    sandbox
        .wrap_command_enforced(&mut command, &root)
        .map_err(|err| HiveError::SandboxRefused {
            command: command_display.clone(),
            reason: err.to_string(),
        })?;
    sandbox.apply_scrubbed_env(&mut command, &root);

    let output = run_bounded_command(
        tokio::process::Command::from(command),
        DEFAULT_COMMAND_TIMEOUT,
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await
    .map_err(|err| HiveError::Git {
        command: command_display.clone(),
        stderr: err.to_string(),
    })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let mut stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.stderr_truncated || output.stdout_truncated {
            stderr.push_str(" [output truncated]");
        }
        Err(HiveError::Git {
            command: command_display,
            stderr,
        })
    }
}

pub(crate) async fn git_config_present(
    sandbox_profile: SandboxProfile,
    repo_dir: &Path,
    key: &str,
) -> Result<bool> {
    let root = absolute_root(repo_dir);
    let sandbox =
        Sandbox::detect_with_profile(sandbox_profile, sandbox_profile.wants_network(), Vec::new());

    let mut command = Command::new("git");
    command.current_dir(&root).args(["config", "--get", key]);
    sandbox
        .wrap_command_enforced(&mut command, &root)
        .map_err(|err| HiveError::SandboxRefused {
            command: format!("git config --get {key}"),
            reason: err.to_string(),
        })?;
    sandbox.apply_scrubbed_env(&mut command, &root);

    let output = run_bounded_command(
        tokio::process::Command::from(command),
        DEFAULT_COMMAND_TIMEOUT,
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await
    .map_err(|err| HiveError::Git {
        command: format!("git config --get {key}"),
        stderr: err.to_string(),
    })?;
    Ok(output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty())
}
