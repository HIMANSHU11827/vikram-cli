//! Whole-turn Git tree snapshot, diff, and restore helpers.
//!
//! All index operations run against an isolated temporary `GIT_INDEX_FILE`
//! inside `std::env::temp_dir()`, so the repository's real `.git/index`
//! staging area is never modified.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;
use vikram_sandbox::{Sandbox, SandboxProfile};

const GIT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);

struct TempIndexFile {
    path: PathBuf,
}

impl TempIndexFile {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("vikram-git-index-{}.idx", Uuid::new_v4().simple()));
        Self { path }
    }
}

impl Drop for TempIndexFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn validate_tree_hash(hash: &str) -> Result<&str, String> {
    let trimmed = hash.trim();
    let valid_len = trimmed.len() == 40 || trimmed.len() == 64;
    if !valid_len || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid git tree hash: `{hash}`"));
    }
    Ok(trimmed)
}

async fn run_git<I, S>(
    repo_root: &Path,
    args: I,
    temp_index: Option<&Path>,
) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let ws_canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let sandbox = Sandbox::detect_with_profile(SandboxProfile::Off, false, Vec::new());
    let mut std_cmd = std::process::Command::new("git");
    std_cmd.args(args).current_dir(&ws_canon);
    sandbox
        .wrap_command_enforced(&mut std_cmd, &ws_canon)
        .map_err(|e| format!("failed sandboxing git snapshot command: {e}"))?;
    sandbox.apply_scrubbed_env(&mut std_cmd, &ws_canon);

    let mut cmd = Command::from(std_cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(index_path) = temp_index {
        cmd.env("GIT_INDEX_FILE", index_path)
            .env("GIT_WORK_TREE", &ws_canon);
    }

    let output = tokio::time::timeout(GIT_SNAPSHOT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "git command timed out".to_owned())?
        .map_err(|e| format!("failed running git: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("git exited with status {}", output.status)
        } else {
            stderr
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn verify_git_repo_and_index(repo_root: &Path) -> Result<PathBuf, String> {
    if !repo_root.is_dir() {
        return Err(format!(
            "repository root is not a directory: {}",
            repo_root.display()
        ));
    }
    if !repo_root.join(".git").exists() {
        return Err(format!(
            "not a git repository (missing .git): {}",
            repo_root.display()
        ));
    }

    let raw_index = run_git(repo_root, ["rev-parse", "--git-path", "index"], None).await?;
    let trimmed = raw_index.trim();
    if trimmed.is_empty() {
        return Err("git rev-parse --git-path index returned empty path".to_owned());
    }
    let idx_path = Path::new(trimmed);
    if idx_path.is_absolute() {
        Ok(idx_path.to_path_buf())
    } else {
        Ok(repo_root.join(idx_path))
    }
}

async fn prepare_temp_index(real_index: &Path) -> Result<TempIndexFile, String> {
    let temp_index = TempIndexFile::new();
    if tokio::fs::try_exists(real_index).await.unwrap_or(false) {
        tokio::fs::copy(real_index, &temp_index.path)
            .await
            .map_err(|e| format!("failed copying git index to temp file: {e}"))?;
    }
    Ok(temp_index)
}

/// Captures the full non-ignored working tree of `repo_root` as a Git tree object hash
/// without modifying the repository's real `.git/index`.
pub async fn capture_workspace_tree(repo_root: &Path) -> Result<String, String> {
    let real_index = verify_git_repo_and_index(repo_root).await?;
    let temp_index = prepare_temp_index(&real_index).await?;

    run_git(repo_root, ["add", "-A"], Some(&temp_index.path)).await?;
    let raw_tree = run_git(repo_root, ["write-tree"], Some(&temp_index.path)).await?;
    let tree_hash = validate_tree_hash(&raw_tree)?;
    Ok(tree_hash.to_owned())
}

/// Returns the `git diff --stat` summary between two captured workspace tree hashes.
pub async fn diff_workspace_trees(
    repo_root: &Path,
    from_tree: &str,
    to_tree: &str,
) -> Result<String, String> {
    let from_hash = validate_tree_hash(from_tree)?;
    let to_hash = validate_tree_hash(to_tree)?;
    verify_git_repo_and_index(repo_root).await?;

    let diff = run_git(repo_root, ["diff", "--stat", from_hash, to_hash], None).await?;
    Ok(diff.trim_end().to_owned())
}

/// Restores `repo_root`'s working tree to `tree_hash` using a temporary `GIT_INDEX_FILE`
/// without modifying the repository's real `.git/index`, gitignored files, or `.vikram`.
pub async fn restore_workspace_tree(repo_root: &Path, tree_hash: &str) -> Result<(), String> {
    let tree = validate_tree_hash(tree_hash)?;
    let real_index = verify_git_repo_and_index(repo_root).await?;
    let temp_index = prepare_temp_index(&real_index).await?;

    // Stage current non-ignored files into the temporary index so `read-tree --reset -u`
    // also removes files created after `tree_hash`.
    run_git(repo_root, ["add", "-A"], Some(&temp_index.path)).await?;

    // Never let `read-tree --reset -u` delete `.vikram` even if it is not gitignored.
    if tokio::fs::try_exists(&temp_index.path)
        .await
        .unwrap_or(false)
    {
        run_git(
            repo_root,
            [
                "rm",
                "-r",
                "--cached",
                "--ignore-unmatch",
                "-q",
                "--",
                ".vikram",
            ],
            Some(&temp_index.path),
        )
        .await?;
    }

    run_git(
        repo_root,
        ["read-tree", "--reset", "-u", tree],
        Some(&temp_index.path),
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn git_ok(repo_root: &Path, args: &[&str]) -> String {
        let ws_canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Off, false, Vec::new());
        let mut std_cmd = std::process::Command::new("git");
        std_cmd.args(args).current_dir(&ws_canon);
        sandbox
            .wrap_command_enforced(&mut std_cmd, &ws_canon)
            .unwrap();
        let mut cmd = Command::from(std_cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let out = cmd.output().await.unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    async fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git_ok(root, &["init"]).await;
        git_ok(root, &["config", "user.email", "vikram-test@example.com"]).await;
        git_ok(root, &["config", "user.name", "Vikram Test"]).await;

        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(root.join("tracked.txt"), "initial\n").unwrap();
        std::fs::write(root.join("to_delete.txt"), "keep-me\n").unwrap();
        git_ok(root, &["add", ".gitignore", "tracked.txt", "to_delete.txt"]).await;
        git_ok(root, &["commit", "-m", "initial"]).await;
        dir
    }

    #[tokio::test]
    async fn capture_diff_and_restore_preserves_real_index_and_ignored_paths() {
        let dir = init_repo().await;
        let root = dir.path();

        // Stage a user change in the real `.git/index` before any snapshot.
        std::fs::write(root.join("staged_user.txt"), "staged-content\n").unwrap();
        git_ok(root, &["add", "staged_user.txt"]).await;
        let cached_before = git_ok(root, &["diff", "--cached"]).await;
        assert!(cached_before.contains("staged_user.txt"));

        // Create gitignored `target/` artifact and `.vikram/` state directory.
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/bin"), "binary").unwrap();
        std::fs::create_dir_all(root.join(".vikram")).unwrap();
        std::fs::write(root.join(".vikram/state.db"), "db-v1").unwrap();

        // Capture tree A.
        let tree_a = capture_workspace_tree(root).await.unwrap();
        assert!(tree_a.len() == 40 || tree_a.len() == 64);

        // Mutate workspace: edit tracked file, add new untracked file, delete tracked file,
        // and update `.vikram/state.db`.
        std::fs::write(root.join("tracked.txt"), "modified-during-turn\n").unwrap();
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/added.txt"), "new-file\n").unwrap();
        std::fs::remove_file(root.join("to_delete.txt")).unwrap();
        std::fs::write(root.join(".vikram/state.db"), "db-v2").unwrap();
        std::fs::write(root.join(".vikram/turn2.db"), "keep-turn2").unwrap();

        // Capture tree B and diff A..B.
        let tree_b = capture_workspace_tree(root).await.unwrap();
        assert_ne!(tree_a, tree_b);

        let diff_stat = diff_workspace_trees(root, &tree_a, &tree_b).await.unwrap();
        assert!(diff_stat.contains("tracked.txt"));
        assert!(diff_stat.contains("nested/added.txt"));
        assert!(diff_stat.contains("to_delete.txt"));

        // Restore tree A.
        restore_workspace_tree(root, &tree_a).await.unwrap();

        // Tracked files match tree A exactly.
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "initial\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("to_delete.txt")).unwrap(),
            "keep-me\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("staged_user.txt")).unwrap(),
            "staged-content\n"
        );

        // Newly added file is removed.
        assert!(!root.join("nested/added.txt").exists());

        // Gitignored files and `.vikram` are preserved.
        assert_eq!(
            std::fs::read_to_string(root.join("target/debug/bin")).unwrap(),
            "binary"
        );
        assert!(root.join(".vikram/state.db").exists());
        assert_eq!(
            std::fs::read_to_string(root.join(".vikram/turn2.db")).unwrap(),
            "keep-turn2"
        );

        // User's real `git diff --cached` remained 100% untouched.
        let cached_after = git_ok(root, &["diff", "--cached"]).await;
        assert_eq!(cached_after, cached_before);
    }

    #[tokio::test]
    async fn rejects_non_repo_and_invalid_tree_hashes() {
        let non_repo = TempDir::new().unwrap();
        let err = capture_workspace_tree(non_repo.path()).await.unwrap_err();
        assert!(err.contains("not a git repository"));

        let repo = init_repo().await;
        let bad_hash = diff_workspace_trees(repo.path(), "--stat", &"a".repeat(40))
            .await
            .unwrap_err();
        assert!(bad_hash.contains("invalid git tree hash"));

        let bad_restore = restore_workspace_tree(repo.path(), "not-a-hash")
            .await
            .unwrap_err();
        assert!(bad_restore.contains("invalid git tree hash"));
    }
}
