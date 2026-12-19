//! Workspace artifact listing and bounded text-file previews.
//!
//! Host-local reads confined to the workspace root: the walk is depth- and
//! count-bounded, skips build/VCS directories and symlinks, and previews use
//! canonical containment, a 512 KiB cap, and binary refusal.

use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::Serialize;

const MAX_DEPTH: usize = 3;
const MAX_WALKED: usize = 400;
const MAX_ROWS: usize = 200;
const MAX_PREVIEW_BYTES: u64 = 512 * 1024;
const SKIP_DIRS: &[&str] = &["target", ".git", "node_modules", ".svn"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRow {
    pub path: String,
    pub is_image: bool,
    pub size_bytes: u64,
    pub modified_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilePreview {
    pub path: String,
    pub text: String,
}

/// Recent files under `root`, newest first, capped at 200 rows.
pub fn walk_artifacts(root: &Path) -> Vec<ArtifactRow> {
    let mut found: Vec<ArtifactRow> = Vec::new();
    walk(root, root, 0, &mut found);
    found.sort_by_key(|row| std::cmp::Reverse(row.modified_ms));
    found.truncate(MAX_ROWS);
    found
}

fn walk(root: &Path, dir: &Path, depth: usize, found: &mut Vec<ArtifactRow>) {
    if depth > MAX_DEPTH || found.len() >= MAX_WALKED {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if found.len() >= MAX_WALKED {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                walk(root, &path, depth + 1, found);
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let ext = path
            .extension()
            .map(|ext| ext.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let is_image = matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
        );
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        found.push(ArtifactRow {
            path: path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string(),
            is_image,
            size_bytes: metadata.len(),
            modified_ms,
        });
    }
}

/// Read a UTF-8 text file contained in `root`. Rejects escapes from the
/// canonical root, non-files, files over 512 KiB, and NUL-containing bytes.
pub fn read_workspace_file(root: &Path, requested: &str) -> Result<FilePreview, String> {
    let root = root
        .canonicalize()
        .map_err(|error| format!("workspace root: {error}"))?;
    let candidate = if Path::new(requested).is_absolute() {
        Path::new(requested).to_path_buf()
    } else {
        root.join(requested)
    };
    let candidate = candidate
        .canonicalize()
        .map_err(|error| format!("cannot read {requested}: {error}"))?;
    if !candidate.starts_with(&root) {
        return Err(format!("{requested} is outside the workspace"));
    }
    let metadata = std::fs::metadata(&candidate)
        .map_err(|error| format!("cannot stat {requested}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("{requested} is not a file"));
    }
    if metadata.len() > MAX_PREVIEW_BYTES {
        return Err(format!(
            "{requested} is {} KiB (max 512 KiB)",
            metadata.len() / 1024
        ));
    }
    let bytes =
        std::fs::read(&candidate).map_err(|error| format!("cannot read {requested}: {error}"))?;
    if bytes.contains(&0) {
        return Err(format!("{requested} looks binary"));
    }
    Ok(FilePreview {
        path: requested.to_owned(),
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_skips_build_dirs_symlinks_and_marks_images() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("shot.PNG"), [1u8, 2, 3]).unwrap();
        std::fs::write(root.join("target/out.bin"), [1u8]).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("src/main.rs"), root.join("link.rs")).unwrap();

        let rows = walk_artifacts(root);
        let paths: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
        assert!(paths.contains(&"src/main.rs"), "{paths:?}");
        assert!(paths.contains(&"shot.PNG"), "{paths:?}");
        assert!(!paths.iter().any(|p| p.starts_with("target")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.starts_with(".git")), "{paths:?}");
        assert!(!paths.contains(&"link.rs"), "{paths:?}");
        let image = rows.iter().find(|row| row.path == "shot.PNG").unwrap();
        assert!(image.is_image);
        assert_eq!(image.size_bytes, 3);
    }

    #[test]
    fn walk_handles_a_missing_root_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(walk_artifacts(&dir.path().join("nope")).is_empty());
    }

    #[test]
    fn preview_reads_inside_root_and_refuses_escapes_binaries_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let workspace = root.join("workspace");
        std::fs::write(workspace.join("note.txt"), "hello").unwrap();
        std::fs::write(workspace.join("blob.bin"), [0u8, 1, 2]).unwrap();
        std::fs::write(root.join("outside.txt"), "secret").unwrap();

        let preview = read_workspace_file(&workspace, "note.txt").unwrap();
        assert_eq!(preview.path, "note.txt");
        assert_eq!(preview.text, "hello");

        let escape = read_workspace_file(&workspace, "../outside.txt").unwrap_err();
        assert!(escape.contains("outside the workspace"), "{escape}");
        let absolute = read_workspace_file(&workspace, root.join("outside.txt").to_str().unwrap())
            .unwrap_err();
        assert!(absolute.contains("outside the workspace"), "{absolute}");
        let binary = read_workspace_file(&workspace, "blob.bin").unwrap_err();
        assert!(binary.contains("binary"), "{binary}");
        let missing = read_workspace_file(&workspace, "missing.txt").unwrap_err();
        assert!(missing.contains("cannot read missing.txt"), "{missing}");

        let big = vec![b'a'; (MAX_PREVIEW_BYTES + 1) as usize];
        std::fs::write(workspace.join("big.txt"), big).unwrap();
        let oversize = read_workspace_file(&workspace, "big.txt").unwrap_err();
        assert!(oversize.contains("max 512 KiB"), "{oversize}");
    }
}
