//! Workspace file browser, bounded text preview, and git review commands.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use tauri::State;

use crate::DesktopState;

const MAX_READ_BYTES: usize = 64 * 1024;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusEntry {
    pub status: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGitReview {
    pub branch: String,
    pub dirty: bool,
    pub entries: Vec<GitStatusEntry>,
    pub diff_stat: String,
}

fn validate_rel_path(rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!("absolute path not allowed: {rel}"));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal not allowed: {rel}"));
            }
        }
    }
    Ok(clean)
}

fn resolve_inside_root(root: &Path, rel: Option<&str>) -> Result<(PathBuf, PathBuf), String> {
    let canonical_root = root
        .canonicalize()
        .map_err(|err| format!("workspace root: {err}"))?;
    let target = match rel.map(str::trim).filter(|s| !s.is_empty() && *s != ".") {
        Some(sub) => {
            let clean = validate_rel_path(sub)?;
            canonical_root.join(clean)
        }
        None => canonical_root.clone(),
    };
    let canonical_target = target
        .canonicalize()
        .map_err(|err| format!("cannot access path: {err}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("path escapes workspace root".to_string());
    }
    Ok((canonical_root, canonical_target))
}

/// Lists non-ignored entries in `subdir` under `root`.
pub fn list_workspace_files(
    root: &Path,
    subdir: Option<&str>,
) -> Result<Vec<WorkspaceFileEntry>, String> {
    let (canonical_root, target_dir) = resolve_inside_root(root, subdir)?;
    if !target_dir.is_dir() {
        return Err("target path is not a directory".to_string());
    }

    let read_dir =
        std::fs::read_dir(&target_dir).map_err(|err| format!("cannot list directory: {err}"))?;
    let mut entries = Vec::new();
    for item in read_dir.flatten() {
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let name = item.file_name().to_string_lossy().into_owned();
        if SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let is_dir = file_type.is_dir();
        if !is_dir && !file_type.is_file() {
            continue;
        }
        let size = if is_dir {
            0
        } else {
            item.metadata().map(|m| m.len()).unwrap_or(0)
        };
        let rel_path = item
            .path()
            .strip_prefix(&canonical_root)
            .unwrap_or(&item.path())
            .to_string_lossy()
            .replace('\\', "/");
        entries.push(WorkspaceFileEntry {
            name,
            path: rel_path,
            is_dir,
            size,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Reads up to 64 KiB of a UTF-8 text file inside `root`.
pub fn read_workspace_text_file(root: &Path, rel_path: &str) -> Result<String, String> {
    if rel_path.trim().is_empty() {
        return Err("file path is required".to_string());
    }
    let (_, target) = resolve_inside_root(root, Some(rel_path))?;
    let meta = std::fs::metadata(&target).map_err(|err| format!("cannot stat file: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{rel_path} is not a file"));
    }

    let file = std::fs::File::open(&target).map_err(|err| format!("cannot open file: {err}"))?;
    let mut buf = Vec::with_capacity(MAX_READ_BYTES.min(meta.len() as usize));
    file.take(MAX_READ_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|err| format!("cannot read file: {err}"))?;

    if buf.contains(&0) {
        return Err(format!("{rel_path} appears to be a binary file"));
    }

    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if meta.len() > MAX_READ_BYTES as u64 {
        text.push_str("\n\n... [truncated at 64 KB]");
    }
    Ok(text)
}

/// Collects git branch, porcelain status entries, and diff stat for `root`.
pub fn collect_git_review(root: &Path) -> Result<WorkspaceGitReview, String> {
    let branch_out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(root)
        .output()
        .map_err(|err| format!("failed to run git: {err}"))?;

    if !branch_out.status.success() {
        let stderr = String::from_utf8_lossy(&branch_out.stderr);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            "not a git repository".to_string()
        } else {
            msg.to_string()
        });
    }

    let branch = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_string();

    let status_out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(root)
        .output()
        .map_err(|err| format!("failed to run git status: {err}"))?;
    if !status_out.status.success() {
        return Err(String::from_utf8_lossy(&status_out.stderr)
            .trim()
            .to_string());
    }

    let status_raw = String::from_utf8_lossy(&status_out.stdout);
    let mut entries = Vec::new();
    for line in status_raw.lines() {
        if line.len() < 4 {
            continue;
        }
        let status = line[..2].trim().to_string();
        let path = line[3..].trim().to_string();
        if !path.is_empty() {
            entries.push(GitStatusEntry { status, path });
        }
    }

    let diff_out = Command::new("git")
        .args(["diff", "--stat"])
        .current_dir(root)
        .output()
        .map_err(|err| format!("failed to run git diff: {err}"))?;
    let diff_stat = if diff_out.status.success() {
        String::from_utf8_lossy(&diff_out.stdout).trim().to_string()
    } else {
        String::new()
    };

    Ok(WorkspaceGitReview {
        branch,
        dirty: !entries.is_empty(),
        entries,
        diff_stat,
    })
}

#[tauri::command]
pub async fn workspace_files(
    state: State<'_, DesktopState>,
    subdir: Option<String>,
) -> Result<Vec<WorkspaceFileEntry>, String> {
    let shared = state.shared()?;
    let root = shared.client.workspace_root()?;
    list_workspace_files(&root, subdir.as_deref())
}

#[tauri::command]
pub async fn workspace_git_review(
    state: State<'_, DesktopState>,
) -> Result<WorkspaceGitReview, String> {
    let shared = state.shared()?;
    let root = shared.client.workspace_root()?;
    collect_git_review(&root)
}

#[tauri::command]
pub async fn workspace_read_file(
    state: State<'_, DesktopState>,
    rel_path: String,
) -> Result<String, String> {
    let shared = state.shared()?;
    let root = shared.client.workspace_root()?;
    read_workspace_text_file(&root, &rel_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_files_skips_ignored_dirs_and_sorts_dirs_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("README.md"), "hello").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn x() {}").unwrap();

        let top = list_workspace_files(root, None).unwrap();
        let names: Vec<&str> = top.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["src", "README.md"]);
        assert!(top[0].is_dir);
        assert_eq!(top[0].path, "src");
        assert!(!top[1].is_dir);
        assert_eq!(top[1].size, 5);

        let sub = list_workspace_files(root, Some("src")).unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].name, "lib.rs");
        assert_eq!(sub[0].path, "src/lib.rs");
    }

    #[test]
    fn list_and_read_reject_traversal_and_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "nope").unwrap();
        std::fs::write(root.join("ok.txt"), "yes").unwrap();

        assert!(list_workspace_files(&root, Some("..")).is_err());
        assert!(list_workspace_files(&root, Some("../ws")).is_err());
        assert!(list_workspace_files(&root, Some("/tmp")).is_err());

        assert_eq!(read_workspace_text_file(&root, "ok.txt").unwrap(), "yes");
        assert!(read_workspace_text_file(&root, "../secret.txt").is_err());
        assert!(
            read_workspace_text_file(&root, dir.path().join("secret.txt").to_str().unwrap())
                .is_err()
        );
    }

    #[test]
    fn read_file_caps_at_64kb_and_rejects_binary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let big = "a".repeat(MAX_READ_BYTES + 100);
        std::fs::write(root.join("big.txt"), big).unwrap();
        std::fs::write(root.join("bin.dat"), [0u8, 1, 2]).unwrap();

        let text = read_workspace_text_file(root, "big.txt").unwrap();
        assert!(text.contains("[truncated at 64 KB]"));
        assert!(text.starts_with(&"a".repeat(128)));

        let err = read_workspace_text_file(root, "bin.dat").unwrap_err();
        assert!(err.contains("binary"));
    }

    #[test]
    fn git_review_reports_branch_and_dirty_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(root)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(root)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(root)
            .output()
            .unwrap();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        Command::new("git")
            .args(["add", "a.txt"])
            .current_dir(root)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(root)
            .output()
            .unwrap();

        let clean = collect_git_review(root).unwrap();
        assert_eq!(clean.branch, "main");
        assert!(!clean.dirty);
        assert!(clean.entries.is_empty());

        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("b.txt"), "new\n").unwrap();
        let dirty = collect_git_review(root).unwrap();
        assert!(dirty.dirty);
        assert_eq!(dirty.entries.len(), 2);
        assert!(dirty.diff_stat.contains("a.txt"));
    }
}
