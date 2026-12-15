//! Git-backed markdown context repository (`MemFs`).
//!
//! Manages a structured markdown repository (`identity/SOUL.md`,
//! `preferences/USER.md`, `MEMORY.md`, `projects/*.md`, `skills/*.md`) using
//! async `tokio::process::Command("git")` and `tokio::fs`.

use crate::{MemoryError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::process::Command;
use tokio::sync::Mutex;

const DEFAULT_SOUL_MD: &str = "# SOUL\n\nVikram agent identity and core operating invariants.\n";
const DEFAULT_USER_MD: &str = "# USER\n\nUser preferences and interaction conventions.\n";
const DEFAULT_MEMORY_MD: &str = "# MEMORY\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommit {
    pub sha: String,
    pub author: String,
    pub timestamp_s: u64,
    pub message: String,
}

/// Async handle to a Git-backed markdown context repository.
#[derive(Clone, Debug)]
pub struct MemFs {
    root: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl MemFs {
    /// Initialize (or open) a Git-backed MemFS repository at `root`.
    ///
    /// Creates the directory tree, runs `git init` if needed, configures local
    /// `user.name`/`user.email` if unset, seeds default markdown files if missing,
    /// and ensures an initial commit exists.
    pub async fn init(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let root_for_dirs = root.clone();
        spawn_fs(move || {
            std::fs::create_dir_all(&root_for_dirs)?;
            std::fs::create_dir_all(root_for_dirs.join("identity"))?;
            std::fs::create_dir_all(root_for_dirs.join("preferences"))?;
            std::fs::create_dir_all(root_for_dirs.join("projects"))?;
            std::fs::create_dir_all(root_for_dirs.join("skills"))?;
            Ok(())
        })
        .await?;

        let memfs = Self {
            root,
            write_lock: Arc::new(Mutex::new(())),
        };

        let _guard = memfs.write_lock.lock().await;

        let git_dir = memfs.root.join(".git");
        let git_exists = spawn_fs(move || Ok(git_dir.exists())).await?;
        if !git_exists {
            memfs.git(&["init"]).await?;
        }

        memfs.ensure_git_identity().await?;
        memfs
            .seed_if_missing("identity/SOUL.md", DEFAULT_SOUL_MD)
            .await?;
        memfs
            .seed_if_missing("preferences/USER.md", DEFAULT_USER_MD)
            .await?;
        memfs
            .seed_if_missing("MEMORY.md", DEFAULT_MEMORY_MD)
            .await?;

        let has_head = memfs.git_ok(&["rev-parse", "--verify", "HEAD"]).await?;
        let status = memfs.git(&["status", "--porcelain"]).await?;
        if !has_head || !status.trim().is_empty() {
            memfs.git(&["add", "-A"]).await?;
            let staged = memfs.git(&["status", "--porcelain"]).await?;
            if !staged.trim().is_empty() {
                memfs
                    .git(&[
                        "commit",
                        "-m",
                        "chore(memfs): initialize context repository",
                    ])
                    .await?;
            }
        }

        tracing::debug!(root = %memfs.root.display(), "initialized MemFs git repository");
        drop(_guard);
        Ok(memfs)
    }

    /// Repository root path on disk.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Write `content` to `rel_path` and atomically stage + commit it.
    /// Returns the resulting HEAD commit SHA.
    pub async fn write_and_commit(
        &self,
        rel_path: &str,
        content: &str,
        commit_msg: &str,
    ) -> Result<String> {
        self.write_many_and_commit(&[(rel_path, content)], commit_msg)
            .await
    }

    /// Atomically write multiple `(rel_path, content)` entries and commit them
    /// in a single Git commit. Returns the resulting HEAD commit SHA.
    pub async fn write_many_and_commit(
        &self,
        files: &[(&str, &str)],
        commit_msg: &str,
    ) -> Result<String> {
        if files.is_empty() {
            return Err(MemoryError::InvalidInput(
                "write_many_and_commit requires at least one file".to_owned(),
            ));
        }
        if commit_msg.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "commit message must not be empty".to_owned(),
            ));
        }

        let mut normalized = Vec::with_capacity(files.len());
        for (rel_path, content) in files {
            let clean = validate_rel_path(rel_path)?;
            normalized.push((clean, (*content).to_owned()));
        }

        let _guard = self.write_lock.lock().await;

        let rel_args: Vec<String> = normalized
            .iter()
            .map(|(clean_rel, _)| clean_rel.to_string_lossy().into_owned())
            .collect();
        let root_for_write = self.root.clone();
        spawn_fs(move || {
            for (clean_rel, content) in normalized {
                let abs = root_for_write.join(clean_rel);
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&abs, content)?;
            }
            Ok(())
        })
        .await?;

        let mut add_args = Vec::with_capacity(rel_args.len() + 2);
        add_args.push("add".to_owned());
        add_args.push("--".to_owned());
        add_args.extend(rel_args.iter().cloned());
        self.git_owned(&add_args).await?;

        let mut status_args = Vec::with_capacity(rel_args.len() + 3);
        status_args.push("status".to_owned());
        status_args.push("--porcelain".to_owned());
        status_args.push("--".to_owned());
        status_args.extend(rel_args);
        let status = self.git_owned(&status_args).await?;

        if !status.trim().is_empty() {
            self.git(&["commit", "-m", commit_msg]).await?;
        }

        let sha = self.git(&["rev-parse", "HEAD"]).await?;
        Ok(sha.trim().to_owned())
    }

    /// Read a markdown or context file relative to the MemFS root.
    pub async fn read(&self, rel_path: &str) -> Result<String> {
        let clean = validate_rel_path(rel_path)?;
        let abs = self.root.join(clean);
        spawn_fs(move || Ok(std::fs::read_to_string(abs)?)).await
    }

    /// List all tracked or untracked non-ignored files in the MemFS repository.
    pub async fn list_files(&self) -> Result<Vec<String>> {
        let out = self
            .git(&["ls-files", "--cached", "--others", "--exclude-standard"])
            .await?;
        let mut files: Vec<String> = out
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Return recent Git commits (up to `limit`).
    pub async fn log(&self, limit: usize) -> Result<Vec<GitCommit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let has_head = self.git_ok(&["rev-parse", "--verify", "HEAD"]).await?;
        if !has_head {
            return Ok(Vec::new());
        }

        let limit_str = limit.to_string();
        let out = self
            .git(&["log", "-n", &limit_str, "--format=%H%x1f%an%x1f%at%x1f%s"])
            .await?;

        let mut commits = Vec::new();
        for line in out.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.splitn(4, '\x1f');
            let sha = parts.next().unwrap_or_default().trim().to_owned();
            let author = parts.next().unwrap_or_default().trim().to_owned();
            let ts_raw = parts.next().unwrap_or("0").trim();
            let timestamp_s = ts_raw.parse::<u64>().unwrap_or(0);
            let message = parts.next().unwrap_or_default().to_owned();
            commits.push(GitCommit {
                sha,
                author,
                timestamp_s,
                message,
            });
        }
        Ok(commits)
    }

    async fn seed_if_missing(&self, rel_path: &str, default_content: &str) -> Result<()> {
        let abs = self.root.join(rel_path);
        let content = default_content.to_owned();
        spawn_fs(move || {
            if !abs.exists() {
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&abs, content)?;
            }
            Ok(())
        })
        .await
    }

    async fn ensure_git_identity(&self) -> Result<()> {
        let name = self.git_optional(&["config", "--get", "user.name"]).await?;
        if name.as_deref().is_none_or(|s| s.trim().is_empty()) {
            self.git(&["config", "--local", "user.name", "Vikram Memory"])
                .await?;
        }
        let email = self
            .git_optional(&["config", "--get", "user.email"])
            .await?;
        if email.as_deref().is_none_or(|s| s.trim().is_empty()) {
            self.git(&["config", "--local", "user.email", "vikram-memory@local"])
                .await?;
        }
        Ok(())
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(args)
            .output()
            .await?;

        if !output.status.success() {
            return Err(MemoryError::GitFailed {
                command: format!("git {}", args.join(" ")),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn git_owned(&self, args: &[String]) -> Result<String> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.git(&refs).await
    }

    async fn git_optional(&self, args: &[&str]) -> Result<Option<String>> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(args)
            .output()
            .await?;
        if output.status.success() {
            Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
        } else {
            Ok(None)
        }
    }

    async fn git_ok(&self, args: &[&str]) -> Result<bool> {
        let status = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(args)
            .output()
            .await?;
        Ok(status.status.success())
    }
}

async fn spawn_fs<T, F>(op: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(op)
        .await
        .map_err(std::io::Error::other)?
}

fn validate_rel_path(raw: &str) -> Result<PathBuf> {
    if raw.trim().is_empty() || raw.contains('\\') || raw.contains('\0') {
        return Err(MemoryError::InvalidPath(format!(
            "invalid relative MemFS path `{raw}`"
        )));
    }

    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(MemoryError::InvalidPath(format!(
            "MemFS path must be relative: `{raw}`"
        )));
    }

    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                if seg == ".git" {
                    return Err(MemoryError::InvalidPath(
                        "accessing `.git` inside MemFS is forbidden".to_owned(),
                    ));
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(MemoryError::InvalidPath(format!(
                    "path traversal is forbidden in MemFS: `{raw}`"
                )));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(MemoryError::InvalidPath(format!(
            "empty MemFS path `{raw}`"
        )));
    }
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn memfs_git_init_write_read_list_and_log() {
        let dir = TempDir::new().unwrap();
        let memfs = MemFs::init(dir.path()).await.unwrap();

        let files = memfs.list_files().await.unwrap();
        assert!(files.contains(&"MEMORY.md".to_owned()));
        assert!(files.contains(&"identity/SOUL.md".to_owned()));
        assert!(files.contains(&"preferences/USER.md".to_owned()));

        let sha = memfs
            .write_and_commit(
                "projects/vikram.md",
                "# Vikram\n\nRust cognitive memory layer.\n",
                "docs(memfs): add vikram project notes",
            )
            .await
            .unwrap();
        assert!(!sha.is_empty());

        let content = memfs.read("projects/vikram.md").await.unwrap();
        assert!(content.contains("Rust cognitive memory layer."));

        let log = memfs.log(5).await.unwrap();
        assert!(log.len() >= 2);
        assert_eq!(log[0].sha, sha);
        assert_eq!(log[0].message, "docs(memfs): add vikram project notes");

        // Path traversal must be rejected
        assert!(memfs.read("../etc/passwd").await.is_err());
        assert!(
            memfs
                .write_and_commit(".git/config", "x", "bad")
                .await
                .is_err()
        );
    }
}
