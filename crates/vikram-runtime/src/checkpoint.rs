//! Shadow-git workspace checkpoints.
//!
//! Gemini CLI's undo safety net, adapted: each workspace gets a bare git repository under
//! `$VIKRAM_HOME/checkpoints/<project_hash>/repo.git` that snapshots the *whole worktree* — not
//! just the file a tool is about to touch. Before the first mutating tool call of a turn the
//! runtime commits the workspace state; `restore_checkpoint` then rolls the worktree back to any
//! recorded point with `read-tree --reset -u` plus `git clean`.
//!
//! The shadow repo works whether or not the workspace is itself a git repository: `--git-dir` and
//! `--work-tree` point git at our repository and the workspace independently, and the workspace's
//! own `.git` is never descended into. `.gitignore` files in the worktree are honoured, so build
//! output and other ignored paths are neither snapshotted nor deleted by a restore; a directory
//! containing its own `.git` (an embedded repository) is recorded as a gitlink and its contents
//! are not captured.
//!
//! Every git invocation runs with `core.hooksPath=/dev/null`, `commit.gpgsign=false` and
//! `GIT_TERMINAL_PROMPT=0`, so a hostile or misconfigured repository or global gitconfig cannot
//! run hooks, wait on a passphrase prompt, or hang the turn on a credential helper.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Result, RuntimeError};

/// One shadow commit is bounded work; a `git add -A` over a very large tree can still take a
/// while, so every invocation is killed past this rather than hanging a turn or the CLI forever.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
/// `list_checkpoints` returns at most this many of the newest commits.
const LIST_LIMIT: usize = 100;

/// A recorded workspace snapshot. `id` is the shadow commit hash and is what `restore` takes.
#[derive(Debug, Clone)]
pub struct CheckpointInfo {
    pub id: String,
    /// Committer time in milliseconds since the epoch.
    pub created_ms: u64,
    /// The commit subject, e.g. `checkpoint 1730000000000`.
    pub summary: String,
}

/// What a restore changed, computed before the worktree was touched: paths that differed
/// between the checkpoint and the worktree, plus untracked non-ignored files `git clean`
/// removed. It is a report, not a guarantee — a file identical on both sides is not listed.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    pub checkpoint: String,
    pub affected: Vec<String>,
}

/// The directory holding one workspace's shadow repository:
/// `$VIKRAM_HOME/checkpoints/<project_hash>/`.
pub fn project_dir(home: &Path, workspace: &Path) -> PathBuf {
    home.join("checkpoints").join(project_hash(workspace))
}

/// Stable identity for a workspace: FNV-1a over the canonicalized absolute path. Two spellings
/// of the same directory share one checkpoint history; different directories share one only on
/// a 64-bit hash collision, which is not a practical concern here.
pub fn project_hash(workspace: &Path) -> String {
    let canon = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in canon.to_string_lossy().as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn shadow_git_dir(project: &Path) -> PathBuf {
    project.join("repo.git")
}

fn git(workspace: &Path, git_dir: &Path, args: &[&str]) -> Result<Output> {
    crate::sandbox::Sandbox::disabled(
        "checkpoint git plumbing has no sandbox context; internal host read",
    )
    .require_enforced()
    .map_err(|e| RuntimeError::Io(e.to_string()))?;
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .arg("-c")
        .arg("tag.gpgsign=false")
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", workspace.display()))
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| RuntimeError::Io(format!("cannot spawn git for workspace checkpoint: {e}")))?;
    let deadline = Instant::now() + GIT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .map_err(|e| RuntimeError::Io(format!("git checkpoint failed: {e}")));
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RuntimeError::Io(format!(
                    "git {} timed out after {}s",
                    args.first().copied().unwrap_or(""),
                    GIT_TIMEOUT.as_secs()
                )));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(RuntimeError::Io(format!("git checkpoint failed: {e}")));
            }
        }
    }
}

fn git_ok(workspace: &Path, git_dir: &Path, args: &[&str]) -> Result<String> {
    let output = git(workspace, git_dir, args)?;
    if !output.status.success() {
        return Err(RuntimeError::Io(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Create the bare shadow repository on first use and pin a local identity so commits never
/// depend on the operator's gitconfig.
fn ensure_repo(workspace: &Path, git_dir: &Path) -> Result<()> {
    if git_dir.join("HEAD").is_file() {
        return Ok(());
    }
    if let Some(parent) = git_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::sandbox::Sandbox::disabled(
        "checkpoint git plumbing has no sandbox context; internal host read",
    )
    .require_enforced()
    .map_err(|e| RuntimeError::Io(e.to_string()))?;
    let output = Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(git_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| RuntimeError::Io(format!("cannot init shadow repo: {e}")))?;
    if !output.status.success() {
        return Err(RuntimeError::Io(format!(
            "cannot init shadow repo: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    git_ok(workspace, git_dir, &["config", "user.name", "vikram"])?;
    git_ok(
        workspace,
        git_dir,
        &["config", "user.email", "vikram@local"],
    )?;
    Ok(())
}

/// Snapshot the whole workspace into its shadow repo and return the checkpoint id (the commit
/// hash). When nothing changed since the last snapshot the existing `HEAD` id is returned and no
/// empty commit is written.
pub fn checkpoint_now(workspace: &Path, home: &Path) -> Result<String> {
    let project = project_dir(home, workspace);
    let git_dir = shadow_git_dir(&project);
    ensure_repo(workspace, &git_dir)?;
    git_ok(workspace, &git_dir, &["add", "-A"])?;
    // `--quiet` exits 1 when the index differs from HEAD; anything else is a real failure.
    let staged = git(workspace, &git_dir, &["diff", "--cached", "--quiet"])?;
    match staged.status.code() {
        Some(0) => {
            // Nothing changed. With commits already present, HEAD *is* the current state.
            if let Ok(head) = git_ok(workspace, &git_dir, &["rev-parse", "--verify", "HEAD"]) {
                return Ok(head);
            }
            // First-ever snapshot of an empty workspace: record a baseline anyway so restore has
            // something to name.
            git_ok(
                workspace,
                &git_dir,
                &["commit", "-q", "--allow-empty", "-m", "checkpoint baseline"],
            )?;
            return git_ok(workspace, &git_dir, &["rev-parse", "HEAD"]);
        }
        Some(1) => {}
        _ => {
            return Err(RuntimeError::Io(format!(
                "git diff --cached failed: {}",
                String::from_utf8_lossy(&staged.stderr).trim()
            )));
        }
    }
    let message = format!("checkpoint {}", crate::types::now_ms());
    git_ok(workspace, &git_dir, &["commit", "-q", "-m", &message])?;
    git_ok(workspace, &git_dir, &["rev-parse", "HEAD"])
}

/// Newest-first checkpoint list. A workspace that was never checkpointed yields an empty list,
/// not an error — the shadow repo simply does not exist yet.
pub fn list_checkpoints(workspace: &Path, home: &Path) -> Result<Vec<CheckpointInfo>> {
    let project = project_dir(home, workspace);
    let git_dir = shadow_git_dir(&project);
    if !git_dir.join("HEAD").is_file() {
        return Ok(Vec::new());
    }
    let out = git_ok(
        workspace,
        &git_dir,
        &["log", "--format=%H%x09%ct%x09%s", &format!("-{LIST_LIMIT}")],
    )?;
    Ok(out
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let id = parts.next()?.to_owned();
            let seconds: u64 = parts.next()?.parse().ok()?;
            let summary = parts.next().unwrap_or("").to_owned();
            Some(CheckpointInfo {
                id,
                created_ms: seconds.saturating_mul(1000),
                summary,
            })
        })
        .collect())
}

/// Resolve `id` (full hash or unique prefix) and compute what a restore would touch, without
/// touching anything. The CLI confirms against this before calling [`restore_checkpoint`].
pub fn preview_restore(workspace: &Path, home: &Path, id: &str) -> Result<RestoreReport> {
    let (git_dir, commit) = resolve_checkpoint(workspace, home, id)?;
    let affected = affected_paths(workspace, &git_dir, &commit);
    Ok(RestoreReport {
        checkpoint: commit,
        affected,
    })
}

/// Roll the worktree back to `id` (full hash or unique prefix). Tracked files are restored,
/// files the checkpoint does not know are removed by `git clean -fd` — except paths the
/// checkpoint's own `.gitignore` rules ignore, which are left alone. Returns the paths the
/// restore touched.
pub fn restore_checkpoint(workspace: &Path, home: &Path, id: &str) -> Result<RestoreReport> {
    let (git_dir, commit) = resolve_checkpoint(workspace, home, id)?;
    let affected = affected_paths(workspace, &git_dir, &commit);
    git_ok(
        workspace,
        &git_dir,
        &["read-tree", "--reset", "-u", &commit],
    )?;
    git_ok(workspace, &git_dir, &["clean", "-fd"])?;
    Ok(RestoreReport {
        checkpoint: commit,
        affected,
    })
}

fn resolve_checkpoint(workspace: &Path, home: &Path, id: &str) -> Result<(PathBuf, String)> {
    let project = project_dir(home, workspace);
    let git_dir = shadow_git_dir(&project);
    if !git_dir.join("HEAD").is_file() {
        return Err(RuntimeError::InvalidState(format!(
            "no checkpoints for {}",
            workspace.display()
        )));
    }
    let commit = git_ok(
        workspace,
        &git_dir,
        &["rev-parse", "--verify", &format!("{id}^{{commit}}")],
    )
    .map_err(|_| {
        RuntimeError::InvalidState(format!("no checkpoint `{id}` for {}", workspace.display()))
    })?;
    Ok((git_dir, commit))
}

/// Paths a restore to `commit` would touch: tracked paths whose content differs from the
/// checkpoint, plus untracked non-ignored files `git clean` would delete.
fn affected_paths(workspace: &Path, git_dir: &Path, commit: &str) -> Vec<String> {
    let mut affected: Vec<String> = Vec::new();
    if let Ok(diff) = git_ok(workspace, git_dir, &["diff", "--name-only", commit]) {
        affected.extend(diff.lines().map(str::to_owned));
    }
    if let Ok(untracked) = git_ok(
        workspace,
        git_dir,
        &["ls-files", "--others", "--exclude-standard"],
    ) {
        affected.extend(untracked.lines().map(str::to_owned));
    }
    affected.sort();
    affected.dedup();
    affected
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn ws_with_files(root: &Path, files: &[(&str, &str)]) {
        for (name, body) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
    }

    #[test]
    fn snapshot_restore_round_trip() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        ws_with_files(&ws, &[("a.txt", "one"), ("sub/b.txt", "two")]);

        let first = checkpoint_now(&ws, &home).unwrap();
        assert_eq!(list_checkpoints(&ws, &home).unwrap().len(), 1);

        // Mutate: change, delete, create.
        ws_with_files(&ws, &[("a.txt", "changed"), ("c.txt", "new")]);
        std::fs::remove_file(ws.join("sub/b.txt")).unwrap();
        let second = checkpoint_now(&ws, &home).unwrap();
        assert_ne!(first, second);
        assert_eq!(list_checkpoints(&ws, &home).unwrap().len(), 2);

        // An unchanged workspace reuses HEAD rather than writing an empty commit.
        assert_eq!(checkpoint_now(&ws, &home).unwrap(), second);
        assert_eq!(list_checkpoints(&ws, &home).unwrap().len(), 2);

        let report = restore_checkpoint(&ws, &home, &first).unwrap();
        assert_eq!(report.checkpoint, first);
        assert!(report.affected.contains(&"a.txt".to_owned()));
        assert!(report.affected.contains(&"c.txt".to_owned()));
        assert!(report.affected.contains(&"sub/b.txt".to_owned()));
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one");
        assert_eq!(
            std::fs::read_to_string(ws.join("sub/b.txt")).unwrap(),
            "two"
        );
        assert!(!ws.join("c.txt").exists());
    }

    #[test]
    fn gitignore_is_respected_and_ignored_files_survive_restore() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        ws_with_files(
            &ws,
            &[
                (".gitignore", "build/\n"),
                ("src/main.rs", "fn main() {}"),
                ("build/out.bin", "artifact"),
            ],
        );
        let first = checkpoint_now(&ws, &home).unwrap();
        assert!(
            list_checkpoints(&ws, &home).unwrap()[0]
                .id
                .starts_with(&first[..8])
        );

        // The ignored artifact is not snapshotted but is not destroyed by a restore either.
        let report = restore_checkpoint(&ws, &home, &first).unwrap();
        assert!(ws.join("build/out.bin").exists());
        assert!(!report.affected.iter().any(|p| p.starts_with("build/")));
    }

    #[test]
    fn a_workspace_that_is_itself_a_git_repo_still_checkpoints() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&ws)
            .output()
            .unwrap();
        assert!(init.status.success());
        ws_with_files(&ws, &[("tracked.txt", "v1")]);
        let id = checkpoint_now(&ws, &home).unwrap();
        ws_with_files(&ws, &[("tracked.txt", "v2")]);
        checkpoint_now(&ws, &home).unwrap();
        restore_checkpoint(&ws, &home, &id).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("tracked.txt")).unwrap(),
            "v1"
        );
        // The workspace's own repository is untouched by the shadow one.
        assert!(ws.join(".git").join("HEAD").exists());
    }

    #[test]
    fn missing_workspace_has_no_checkpoints_and_restore_names_the_problem() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("never");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&ws).unwrap();
        assert!(list_checkpoints(&ws, &home).unwrap().is_empty());
        let err = restore_checkpoint(&ws, &home, "deadbeef").unwrap_err();
        assert!(err.to_string().contains("no checkpoints"));
    }

    #[test]
    fn project_hash_is_stable_per_path() {
        let tmp = tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_eq!(project_hash(&a), project_hash(&a));
        assert_ne!(project_hash(&a), project_hash(&b));
    }
}
