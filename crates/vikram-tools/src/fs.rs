//! Workspace-contained filesystem tools with atomic writes, sorted locking,
//! and session `FileStamp` stale-read rejection.

use crate::approved_targets::ApprovedWriteTarget;
use crate::protected_paths::is_protected_path;
use async_trait::async_trait;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

/// Resolves `raw_path` relative to `workspace_root` and verifies canonical containment.
pub(crate) fn resolve_workspace_path(
    raw_path: &str,
    workspace_root: &Path,
) -> Result<PathBuf, ToolError> {
    if raw_path.trim().is_empty() || raw_path.contains('\0') {
        return Err(ToolError::InvalidArguments(
            "path must be a non-empty string without NUL bytes".to_owned(),
        ));
    }

    let ws_canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root));

    let candidate = Path::new(raw_path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        ws_canon.join(candidate)
    };

    // Walk up to the deepest existing ancestor so symlinks are resolved even for new files.
    let mut existing = joined.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
            _ => break,
        }
    }

    let mut resolved =
        std::fs::canonicalize(existing).unwrap_or_else(|_| lexical_normalize(existing));
    for part in tail.into_iter().rev() {
        let part_path = Path::new(&part);
        if matches!(part_path.components().next(), Some(Component::ParentDir)) {
            return Err(ToolError::CapabilityDenied(format!(
                "path `{raw_path}` escapes workspace root"
            )));
        }
        resolved.push(part);
    }
    let resolved = lexical_normalize(&resolved);

    if !resolved.starts_with(&ws_canon) {
        return Err(ToolError::CapabilityDenied(format!(
            "path `{raw_path}` resolves outside workspace root `{}`",
            workspace_root.display()
        )));
    }

    let rel = resolved.strip_prefix(&ws_canon).unwrap_or(&resolved);
    if is_protected_path(rel) {
        return Err(ToolError::CapabilityDenied(format!(
            "access to protected path `{raw_path}` is forbidden"
        )));
    }

    Ok(resolved)
}

pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn conflict_key_for_path(input: &serde_json::Value) -> Option<String> {
    input.get("path").and_then(|v| v.as_str()).map(|s| {
        lexical_normalize(Path::new(s))
            .to_string_lossy()
            .into_owned()
    })
}

fn require_string<'a>(input: &'a serde_json::Value, field: &str) -> Result<&'a str, ToolError> {
    input
        .get(field)
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArguments(format!("missing string field `{field}`")))
}

pub(crate) fn check_lease_write(
    lease: &vikram_kernel::CapabilityLease,
    path: &Path,
) -> Result<(), ToolError> {
    let canon_target = std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    let allowed = lease.allows_write(path)
        || lease.writable_roots.iter().any(|root| {
            let canon_root =
                std::fs::canonicalize(root).unwrap_or_else(|_| lexical_normalize(root));
            canon_target.starts_with(canon_root)
        });
    if !allowed {
        return Err(ToolError::CapabilityDenied(format!(
            "capability lease denies write to `{}`",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn check_write_capability(ctx: &ToolContext, path: &Path) -> Result<(), ToolError> {
    check_lease_write(&ctx.lease, path)
}

pub(crate) async fn atomic_write_bytes(path: &Path, content: &[u8]) -> Result<(), ToolError> {
    let path = path.to_path_buf();
    let content = content.to_vec();
    tokio::task::spawn_blocking(move || atomic_write_bytes_sync(&path, &content))
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("atomic write task failed: {e}")))?
}

fn temp_sibling_path(path: &Path) -> Result<(PathBuf, PathBuf), ToolError> {
    let parent = path.parent().ok_or_else(|| {
        ToolError::ExecutionFailed(format!("path `{}` has no parent directory", path.display()))
    })?;
    if !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
    }

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.vikram-tmp-{}", Uuid::new_v4()));
    Ok((parent.to_path_buf(), tmp_path))
}

fn atomic_write_bytes_sync(path: &Path, content: &[u8]) -> Result<(), ToolError> {
    let (_parent, tmp_path) = temp_sibling_path(path)?;

    let write_res: Result<(), ToolError> = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| ToolError::ExecutionFailed(format!("open temp file failed: {e}")))?;

        file.write_all(content)
            .map_err(|e| ToolError::ExecutionFailed(format!("write temp file failed: {e}")))?;

        file.sync_all()
            .map_err(|e| ToolError::ExecutionFailed(format!("sync temp file failed: {e}")))?;

        drop(file);

        std::fs::rename(&tmp_path, path)
            .map_err(|e| ToolError::ExecutionFailed(format!("atomic rename failed: {e}")))?;

        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    write_res
}

async fn atomic_copy_file(src: &Path, dest: &Path) -> Result<u64, ToolError> {
    let src = src.to_path_buf();
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || atomic_copy_file_sync(&src, &dest))
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("atomic copy task failed: {e}")))?
}

fn atomic_copy_file_sync(src: &Path, dest: &Path) -> Result<u64, ToolError> {
    let (_parent, tmp_path) = temp_sibling_path(dest)?;

    let copy_res: Result<u64, ToolError> = (|| {
        let bytes = std::fs::copy(src, &tmp_path)
            .map_err(|e| ToolError::ExecutionFailed(format!("copy to temp file failed: {e}")))?;
        if let Ok(file) = std::fs::File::open(&tmp_path) {
            let _ = file.sync_all();
        }
        std::fs::rename(&tmp_path, dest)
            .map_err(|e| ToolError::ExecutionFailed(format!("atomic rename failed: {e}")))?;
        Ok(bytes)
    })();

    if copy_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    copy_res
}

fn apply_unique_edit(
    content: &str,
    target: &str,
    replacement: &str,
    path: &Path,
) -> Result<String, ToolError> {
    if target.is_empty() {
        return Err(ToolError::InvalidArguments(
            "`target` must not be empty".to_owned(),
        ));
    }
    let count = content.match_indices(target).count();
    match count {
        0 => Err(ToolError::ExecutionFailed(format!(
            "target string not found in `{}`",
            path.display()
        ))),
        1 => Ok(content.replacen(target, replacement, 1)),
        n => Err(ToolError::ExecutionFailed(format!(
            "target string matched {n} times in `{}`; must be unique",
            path.display()
        ))),
    }
}

const DEFAULT_READ_LIMIT: usize = 500;

/// Reads workspace files with optional 1-based line offset and limit, recording a `FileStamp`.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsReadTool;

#[async_trait]
impl Tool for FsReadTool {
    fn name(&self) -> &str {
        "fs.read"
    }

    fn description(&self) -> &str {
        "Read a workspace text file with 1-based numbered lines and optional offset/limit (default 500 lines). Use before editing or overwriting an existing file, since fs.edit, fs.patch, and fs.write reject files not read this session; use search.grep to locate text and output.read for cas:// artifacts. Fails on non-UTF-8 content; use shell.run for binary files."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to workspace or inside workspace" },
                "offset": { "type": "integer", "minimum": 1, "default": 1 },
                "limit": { "type": "integer", "minimum": 1, "default": 500 }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        conflict_key_for_path(input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = require_string(&input, "path")?;
        let offset = input
            .get("offset")
            .and_then(|v| v.as_u64())
            .map(|n| n.max(1) as usize)
            .unwrap_or(1);
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.max(1) as usize)
            .unwrap_or(DEFAULT_READ_LIMIT);

        let path = resolve_workspace_path(raw_path, &ctx.workspace_root)?;
        let path_for_read = path.clone();
        let raw_owned = raw_path.to_owned();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&path_for_read))
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("read task failed: {e}")))?
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("failed to read `{raw_owned}`: {e}"))
            })?;

        let text = String::from_utf8(bytes).map_err(|_| {
            ToolError::ExecutionFailed(format!("file `{raw_path}` is not valid UTF-8"))
        })?;

        ctx.stamps
            .record_read(&ctx.session_id, &path)
            .map_err(|e| ToolError::ExecutionFailed(format!("failed to record file stamp: {e}")))?;

        let formatted: Vec<String> = text
            .lines()
            .enumerate()
            .skip(offset.saturating_sub(1))
            .take(limit)
            .map(|(idx, line)| format!("L{}: {line}", idx + 1))
            .collect();

        Ok(ToolOutput::ok(formatted.join("\n")))
    }
}

/// Atomically writes a file inside workspace/lease writable roots after checking `FileStamp` freshness.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsWriteTool;

impl FsWriteTool {
    pub async fn execute_approved(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
        approved: &ApprovedWriteTarget,
    ) -> Result<ToolOutput, ToolError> {
        let raw_path = require_string(&input, "path")?;
        if raw_path != approved.raw_path() {
            return Err(ToolError::InvalidArguments(
                "approved write target changed after approval: request path does not match the bound path"
                    .to_owned(),
            ));
        }
        if !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("fs.write: {raw_path}"),
            });
        }
        self.execute_with_target(input, ctx, Some(approved)).await
    }

    async fn execute_with_target(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
        approved: Option<&ApprovedWriteTarget>,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = require_string(&input, "path")?;
        let content = require_string(&input, "content")?;

        let path = match approved {
            Some(approved) => approved.canonical_target().to_path_buf(),
            None => resolve_workspace_path(raw_path, &ctx.workspace_root)?,
        };
        check_write_capability(&ctx, &path)?;

        let _guards = ctx.locks.acquire_sorted(std::slice::from_ref(&path)).await;

        let exists = path.exists();
        if exists {
            let fresh = ctx
                .stamps
                .check_fresh(&ctx.session_id, &path)
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
            if !fresh {
                return Err(ToolError::ExecutionFailed(format!(
                    "stale write rejected for `{raw_path}`: read file first or re-read after external modification"
                )));
            }
        }

        crate::checkpoint::record_file_snapshot(&ctx, &path, "write").await;
        if let Some(approved) = approved {
            approved.revalidate(&ctx.workspace_root)?;
        }
        atomic_write_bytes(&path, content.as_bytes()).await?;
        ctx.stamps
            .record_read(&ctx.session_id, &path)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        Ok(
            ToolOutput::ok(format!("wrote {} bytes to {raw_path}", content.len()))
                .with_edited_paths(vec![path]),
        )
    }
}

#[async_trait]
impl Tool for FsWriteTool {
    fn name(&self) -> &str {
        "fs.write"
    }

    fn description(&self) -> &str {
        "Atomically write a full file inside the workspace or lease writable roots, creating it if needed. Use for new files or whole-file rewrites; an existing file must have been read with fs.read first or the write is rejected as stale. Use fs.edit or fs.patch instead for targeted changes to existing files."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        conflict_key_for_path(input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let raw_path = require_string(&input, "path")?;
        let approved = ApprovedWriteTarget::bind(raw_path, &ctx.workspace_root)?;
        self.execute_with_target(input, ctx, Some(&approved)).await
    }
}

/// Applies an exact unique string replacement to a workspace file atomically.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsEditTool;

#[async_trait]
impl Tool for FsEditTool {
    fn name(&self) -> &str {
        "fs.edit"
    }

    fn description(&self) -> &str {
        "Replace an exact, unique `target` string in a workspace file atomically. Use for a focused change to a file already read with fs.read this session (stale unread edits are rejected) and include enough context for `target` to match exactly once. Use fs.write for whole-file rewrites and fs.patch for several edits or several files at once."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "target": { "type": "string" },
                "replacement": { "type": "string" }
            },
            "required": ["path", "target", "replacement"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        conflict_key_for_path(input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = require_string(&input, "path")?;
        let target = require_string(&input, "target")?;
        let replacement = require_string(&input, "replacement")?;
        if target.is_empty() {
            return Err(ToolError::InvalidArguments(
                "`target` must not be empty".to_owned(),
            ));
        }

        let path = resolve_workspace_path(raw_path, &ctx.workspace_root)?;
        check_write_capability(&ctx, &path)?;

        let _guards = ctx.locks.acquire_sorted(std::slice::from_ref(&path)).await;

        let fresh = ctx
            .stamps
            .check_fresh(&ctx.session_id, &path)
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("stamp check failed for `{raw_path}`: {e}"))
            })?;
        if !fresh {
            return Err(ToolError::ExecutionFailed(format!(
                "stale edit rejected for `{raw_path}`: read file first or re-read after external modification"
            )));
        }

        let path_for_read = path.clone();
        let raw_owned = raw_path.to_owned();
        let content = tokio::task::spawn_blocking(move || std::fs::read_to_string(&path_for_read))
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("read task failed: {e}")))?
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("failed to read `{raw_owned}`: {e}"))
            })?;

        let updated = apply_unique_edit(&content, target, replacement, &path)?;
        crate::checkpoint::record_file_snapshot(&ctx, &path, "edit").await;
        atomic_write_bytes(&path, updated.as_bytes()).await?;
        ctx.stamps
            .record_read(&ctx.session_id, &path)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        Ok(ToolOutput::ok(format!("edited {raw_path}")).with_edited_paths(vec![path]))
    }
}

#[derive(Debug, Deserialize)]
struct PatchEditSpec {
    path: String,
    target: String,
    replacement: String,
}

#[derive(Debug, Deserialize)]
struct PatchInput {
    edits: Vec<PatchEditSpec>,
}

/// Applies multi-file edits atomically using deadlock-free sorted path locks.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsPatchTool;

#[async_trait]
impl Tool for FsPatchTool {
    fn name(&self) -> &str {
        "fs.patch"
    }

    fn description(&self) -> &str {
        "Apply a batch of exact unique `target` edits across one or more workspace files, validating every target in memory before anything is written; every file must have been read with fs.read first. Use when several coordinated edits belong in one step; use fs.edit for a single change in one file and fs.write for new files or full rewrites."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "target": { "type": "string" },
                            "replacement": { "type": "string" }
                        },
                        "required": ["path", "target", "replacement"]
                    }
                }
            },
            "required": ["edits"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let parsed: PatchInput = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments(format!("invalid `edits` payload: {e}")))?;

        if parsed.edits.is_empty() {
            return Err(ToolError::InvalidArguments(
                "`edits` array must not be empty".to_owned(),
            ));
        }

        // Validate all paths, non-empty targets, and capability lease upfront.
        let mut resolved_edits: Vec<(PathBuf, String, String)> =
            Vec::with_capacity(parsed.edits.len());
        let mut unique_paths = BTreeSet::new();

        for edit in parsed.edits {
            if edit.target.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "every patch edit `target` must be non-empty".to_owned(),
                ));
            }
            let path = resolve_workspace_path(&edit.path, &ctx.workspace_root)?;
            check_write_capability(&ctx, &path)?;
            unique_paths.insert(path.clone());
            resolved_edits.push((path, edit.target, edit.replacement));
        }

        let lock_paths: Vec<PathBuf> = unique_paths.iter().cloned().collect();
        let _guards = ctx.locks.acquire_sorted(&lock_paths).await;

        // Read, check freshness, and stage all edits in memory before touching disk.
        let mut staged: HashMap<PathBuf, String> = HashMap::with_capacity(lock_paths.len());
        for path in &lock_paths {
            let fresh = ctx.stamps.check_fresh(&ctx.session_id, path).map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "stamp check failed for `{}`: {e}",
                    path.display()
                ))
            })?;
            if !fresh {
                return Err(ToolError::ExecutionFailed(format!(
                    "stale patch rejected for `{}`: read file first or re-read after external modification",
                    path.display()
                )));
            }
            let path_for_read = path.clone();
            let content =
                tokio::task::spawn_blocking(move || std::fs::read_to_string(&path_for_read))
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("read task failed: {e}")))?
                    .map_err(|e| {
                        ToolError::ExecutionFailed(format!(
                            "failed to read `{}`: {e}",
                            path.display()
                        ))
                    })?;
            staged.insert(path.clone(), content);
        }

        for (path, target, replacement) in &resolved_edits {
            let buf = staged.get_mut(path).ok_or_else(|| {
                ToolError::ExecutionFailed(format!("missing staged file `{}`", path.display()))
            })?;
            *buf = apply_unique_edit(buf, target, replacement, path)?;
        }

        let edit_count = resolved_edits.len();
        for path in &lock_paths {
            if let Some(updated) = staged.get(path) {
                crate::checkpoint::record_file_snapshot(&ctx, path, "patch").await;
                atomic_write_bytes(path, updated.as_bytes()).await?;
                ctx.stamps
                    .record_read(&ctx.session_id, path)
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
            }
        }

        Ok(ToolOutput::ok(format!(
            "applied {edit_count} edit(s) across {} file(s)",
            lock_paths.len()
        ))
        .with_edited_paths(lock_paths))
    }
}

/// Lists files and subdirectories inside the workspace with depth & entry caps (`fs.list`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FsListTool;

#[async_trait]
impl Tool for FsListTool {
    fn name(&self) -> &str {
        "fs.list"
    }

    fn description(&self) -> &str {
        "List files and directories under a workspace path as sorted JSON entries (path, kind, size), bounded by max_depth (1-5, default 2) and limit (default 200); hidden entries are skipped unless include_hidden. Use to see directory layout or confirm a path exists; use search.glob to find files by pattern and search.grep to search contents."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "default": ".", "description": "Workspace-relative directory path" },
                "max_depth": { "type": "integer", "minimum": 1, "maximum": 5, "default": 2 },
                "include_hidden": { "type": "boolean", "default": false },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 200 }
            }
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        conflict_key_for_path(input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = input
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let max_depth = input
            .get("max_depth")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, 5) as usize)
            .unwrap_or(2);
        let include_hidden = input
            .get("include_hidden")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, 500) as usize)
            .unwrap_or(200);

        let root_resolved = resolve_workspace_path(raw_path, &ctx.workspace_root)?;
        let ws_canon = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));

        let (entries, truncated) = tokio::task::spawn_blocking(move || {
            walk_dir_entries(&ws_canon, &root_resolved, max_depth, include_hidden, limit)
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("fs.list task failed: {e}")))??;

        let out = serde_json::json!({
            "root": raw_path,
            "entries": entries,
            "truncated": truncated,
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

fn walk_dir_entries(
    ws_canon: &Path,
    dir: &Path,
    max_depth: usize,
    include_hidden: bool,
    limit: usize,
) -> Result<(Vec<serde_json::Value>, bool), ToolError> {
    if !dir.exists() {
        return Err(ToolError::NotFound(format!(
            "directory `{}` does not exist",
            dir.display()
        )));
    }
    if !dir.is_dir() {
        return Err(ToolError::InvalidArguments(format!(
            "path `{}` is not a directory",
            dir.display()
        )));
    }

    let mut out = Vec::new();
    let mut truncated = false;
    walk_dir_recursive(
        ws_canon,
        dir,
        1,
        max_depth,
        include_hidden,
        limit,
        &mut out,
        &mut truncated,
    )?;
    Ok((out, truncated))
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_recursive(
    ws_canon: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    include_hidden: bool,
    limit: usize,
    out: &mut Vec<serde_json::Value>,
    truncated: &mut bool,
) -> Result<(), ToolError> {
    let rd = std::fs::read_dir(dir).map_err(|e| {
        ToolError::ExecutionFailed(format!("failed reading directory `{}`: {e}", dir.display()))
    })?;
    let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    children.sort();

    for child in children {
        let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let rel = child.strip_prefix(ws_canon).unwrap_or(&child);
        if is_protected_path(rel) {
            continue;
        }
        if out.len() >= limit {
            *truncated = true;
            return Ok(());
        }
        let meta = match std::fs::symlink_metadata(&child) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let kind = if meta.file_type().is_symlink() {
            "symlink"
        } else if meta.is_dir() {
            "dir"
        } else {
            "file"
        };
        let size = if meta.is_file() { meta.len() } else { 0 };
        out.push(serde_json::json!({
            "path": rel.to_string_lossy(),
            "kind": kind,
            "size": size,
        }));
        if kind == "dir" && depth < max_depth {
            walk_dir_recursive(
                ws_canon,
                &child,
                depth + 1,
                max_depth,
                include_hidden,
                limit,
                out,
                truncated,
            )?;
            if *truncated {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Deletes a file, symlink, or directory inside the workspace (`fs.delete`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FsDeleteTool;

#[async_trait]
impl Tool for FsDeleteTool {
    fn name(&self) -> &str {
        "fs.delete"
    }

    fn description(&self) -> &str {
        "Delete a workspace file, symlink, or directory; non-empty directories need recursive: true. Use when removing scratch or obsolete files you created, keeping in mind files are checkpointed before deletion so checkpoint.restore can bring one back. Refuses the workspace root and protected paths."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-contained file or directory path" },
                "recursive": { "type": "boolean", "default": false, "description": "Required when deleting a non-empty directory" }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        conflict_key_for_path(input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = require_string(&input, "path")?;
        let recursive = input
            .get("recursive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let resolved = resolve_workspace_path(raw_path, &ctx.workspace_root)?;
        check_write_capability(&ctx, &resolved)?;

        let ws_canon = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));
        if resolved == ws_canon {
            return Err(ToolError::CapabilityDenied(
                "refusing to delete the workspace root".to_owned(),
            ));
        }

        let _guards = ctx
            .locks
            .acquire_sorted(std::slice::from_ref(&resolved))
            .await;
        let meta = tokio::fs::symlink_metadata(&resolved).await.map_err(|_| {
            ToolError::NotFound(format!("path `{}` does not exist", resolved.display()))
        })?;

        if meta.is_file() {
            crate::checkpoint::record_file_snapshot(&ctx, &resolved, "delete").await;
        }

        let kind = if meta.file_type().is_symlink() {
            tokio::fs::remove_file(&resolved)
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("remove symlink failed: {e}")))?;
            "symlink"
        } else if meta.is_dir() {
            if recursive {
                tokio::fs::remove_dir_all(&resolved)
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("remove dir failed: {e}")))?;
            } else {
                tokio::fs::remove_dir(&resolved).await.map_err(|e| {
                    ToolError::ExecutionFailed(format!(
                        "remove directory failed (pass `recursive: true` if non-empty): {e}"
                    ))
                })?;
            }
            "dir"
        } else {
            tokio::fs::remove_file(&resolved)
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("remove file failed: {e}")))?;
            "file"
        };

        let rel = resolved
            .strip_prefix(&ws_canon)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .into_owned();
        let out = serde_json::json!({ "deleted": rel, "kind": kind });
        Ok(
            ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
                .with_edited_paths(vec![resolved]),
        )
    }
}

/// Moves or renames a file or directory inside the workspace (`fs.move`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FsMoveTool;

#[async_trait]
impl Tool for FsMoveTool {
    fn name(&self) -> &str {
        "fs.move"
    }

    fn description(&self) -> &str {
        "Rename or move a workspace file or directory, creating missing destination parent directories and checkpointing an overwritten destination file. Use to relocate or rename; use fs.copy instead to leave the source in place."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "from": { "type": "string", "description": "Existing workspace-contained source path" },
                "to": { "type": "string", "description": "Workspace-contained destination path" }
            },
            "required": ["from", "to"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input.get("from").and_then(|v| v.as_str()).map(|s| {
            lexical_normalize(Path::new(s))
                .to_string_lossy()
                .into_owned()
        })
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_from = require_string(&input, "from")?;
        let raw_to = require_string(&input, "to")?;

        let from_resolved = resolve_workspace_path(raw_from, &ctx.workspace_root)?;
        let to_resolved = resolve_workspace_path(raw_to, &ctx.workspace_root)?;
        check_write_capability(&ctx, &from_resolved)?;
        check_write_capability(&ctx, &to_resolved)?;

        let ws_canon = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));
        if from_resolved == ws_canon || to_resolved == ws_canon {
            return Err(ToolError::CapabilityDenied(
                "refusing to move the workspace root".to_owned(),
            ));
        }

        let mut lock_paths = vec![from_resolved.clone()];
        if to_resolved != from_resolved {
            lock_paths.push(to_resolved.clone());
        }
        let _guards = ctx.locks.acquire_sorted(&lock_paths).await;

        let meta = tokio::fs::symlink_metadata(&from_resolved)
            .await
            .map_err(|_| {
                ToolError::NotFound(format!(
                    "source path `{}` does not exist",
                    from_resolved.display()
                ))
            })?;

        if meta.is_file() {
            crate::checkpoint::record_file_snapshot(&ctx, &from_resolved, "move_src").await;
        }
        if to_resolved != from_resolved {
            let dest_is_dir = tokio::fs::symlink_metadata(&to_resolved)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if !dest_is_dir {
                crate::checkpoint::record_file_snapshot(&ctx, &to_resolved, "move_dest").await;
            }
        }

        if let Some(parent) = to_resolved.parent()
            && !parent.exists()
        {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                ToolError::ExecutionFailed(format!("failed creating destination parent dir: {e}"))
            })?;
        }

        tokio::fs::rename(&from_resolved, &to_resolved)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("rename failed: {e}")))?;

        if meta.is_file() {
            let _ = ctx.stamps.record_read(&ctx.session_id, &to_resolved);
        }

        let rel_from = from_resolved
            .strip_prefix(&ws_canon)
            .unwrap_or(&from_resolved)
            .to_string_lossy()
            .into_owned();
        let rel_to = to_resolved
            .strip_prefix(&ws_canon)
            .unwrap_or(&to_resolved)
            .to_string_lossy()
            .into_owned();
        let out = serde_json::json!({ "from": rel_from, "to": rel_to });
        Ok(
            ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
                .with_edited_paths(vec![from_resolved, to_resolved]),
        )
    }
}

fn copy_dest_str(input: &serde_json::Value) -> Option<&str> {
    input
        .get("dest")
        .or_else(|| input.get("destination"))
        .and_then(|v| v.as_str())
}

fn copy_src_str(input: &serde_json::Value) -> Option<&str> {
    input
        .get("src")
        .or_else(|| input.get("source"))
        .and_then(|v| v.as_str())
}

/// Copies a workspace file atomically to another workspace-contained path (`fs.copy`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FsCopyTool;

#[async_trait]
impl Tool for FsCopyTool {
    fn name(&self) -> &str {
        "fs.copy"
    }

    fn description(&self) -> &str {
        "Copy one workspace file to another workspace-contained path, checkpointing an existing destination before overwrite. Use to duplicate a file or take a backup; use fs.move to relocate the original and fs.write to create new content. The source must be a regular file and the destination must not be an existing directory."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "src": { "type": "string", "description": "Workspace-contained source file path (alias: `source`)" },
                "dest": { "type": "string", "description": "Workspace-contained destination file path (alias: `destination`)" }
            },
            "required": ["src", "dest"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        copy_dest_str(input).map(|s| {
            lexical_normalize(Path::new(s))
                .to_string_lossy()
                .into_owned()
        })
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_src = copy_src_str(&input).ok_or_else(|| {
            ToolError::InvalidArguments("missing string field `src` (or `source`)".to_owned())
        })?;
        let raw_dest = copy_dest_str(&input).ok_or_else(|| {
            ToolError::InvalidArguments("missing string field `dest` (or `destination`)".to_owned())
        })?;

        let src_resolved = resolve_workspace_path(raw_src, &ctx.workspace_root)?;
        let dest_resolved = resolve_workspace_path(raw_dest, &ctx.workspace_root)?;
        check_write_capability(&ctx, &dest_resolved)?;

        let ws_canon = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));
        if src_resolved == ws_canon || dest_resolved == ws_canon {
            return Err(ToolError::CapabilityDenied(
                "refusing to copy the workspace root".to_owned(),
            ));
        }
        if src_resolved == dest_resolved {
            return Err(ToolError::InvalidArguments(
                "`src` and `dest` resolve to the same path".to_owned(),
            ));
        }

        let lock_paths = vec![src_resolved.clone(), dest_resolved.clone()];
        let _guards = ctx.locks.acquire_sorted(&lock_paths).await;

        let src_meta = tokio::fs::metadata(&src_resolved).await.map_err(|_| {
            ToolError::NotFound(format!(
                "source path `{}` does not exist",
                src_resolved.display()
            ))
        })?;
        if !src_meta.is_file() {
            return Err(ToolError::InvalidArguments(format!(
                "source `{raw_src}` is not a regular file"
            )));
        }

        if let Ok(dest_meta) = tokio::fs::symlink_metadata(&dest_resolved).await {
            if dest_meta.is_dir() {
                return Err(ToolError::InvalidArguments(format!(
                    "destination `{raw_dest}` is an existing directory"
                )));
            }
            crate::checkpoint::record_file_snapshot(&ctx, &dest_resolved, "copy").await;
        }

        let bytes = atomic_copy_file(&src_resolved, &dest_resolved).await?;
        let _ = ctx.stamps.record_read(&ctx.session_id, &dest_resolved);

        let rel_src = src_resolved
            .strip_prefix(&ws_canon)
            .unwrap_or(&src_resolved)
            .to_string_lossy()
            .into_owned();
        let rel_dest = dest_resolved
            .strip_prefix(&ws_canon)
            .unwrap_or(&dest_resolved)
            .to_string_lossy()
            .into_owned();
        let out = serde_json::json!({
            "src": rel_src,
            "dest": rel_dest,
            "bytes": bytes,
        });
        Ok(
            ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
                .with_edited_paths(vec![dest_resolved]),
        )
    }
}

/// Inspects metadata for a workspace-contained path (`fs.stat`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FsStatTool;

#[async_trait]
impl Tool for FsStatTool {
    fn name(&self) -> &str {
        "fs.stat"
    }

    fn description(&self) -> &str {
        "Inspect a workspace path's metadata as JSON (exists, is_file, is_dir, size_bytes, modified_ms, readonly) without reading content. Use to check existence, size, or modification time; use fs.read for contents and fs.list to enumerate a directory. It does not record a read stamp, so use fs.read before an edit or overwrite."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-contained path to inspect" }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        conflict_key_for_path(input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_path = require_string(&input, "path")?;
        let resolved = resolve_workspace_path(raw_path, &ctx.workspace_root)?;

        let ws_canon = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));
        let rel = resolved
            .strip_prefix(&ws_canon)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .into_owned();
        let display_path = if rel.is_empty() { ".".to_owned() } else { rel };

        let meta_res = match tokio::fs::metadata(&resolved).await {
            Ok(meta) => Ok(meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::symlink_metadata(&resolved).await
            }
            Err(err) => Err(err),
        };

        let out = match meta_res {
            Ok(meta) => {
                let modified_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64);
                serde_json::json!({
                    "path": display_path,
                    "exists": true,
                    "is_file": meta.is_file(),
                    "is_dir": meta.is_dir(),
                    "size_bytes": if meta.is_file() { meta.len() } else { 0 },
                    "modified_ms": modified_ms,
                    "readonly": meta.permissions().readonly(),
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                serde_json::json!({
                    "path": display_path,
                    "exists": false,
                    "is_file": false,
                    "is_dir": false,
                    "size_bytes": 0,
                    "modified_ms": serde_json::Value::Null,
                    "readonly": false,
                })
            }
            Err(err) => {
                return Err(ToolError::ExecutionFailed(format!(
                    "failed to stat `{raw_path}`: {err}"
                )));
            }
        };

        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir, writable: bool) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let roots = if writable {
            vec![ws.path().to_path_buf()]
        } else {
            Vec::new()
        };
        let lease = CapabilityLease::new_root(0, u64::MAX, None, roots, false, 2);
        ToolContext {
            session_id: "ses-fs-test".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved: false,
        }
    }

    #[tokio::test]
    async fn fs_copy_copies_file_checkpoints_overwrite_and_checks_lease() {
        let ws = TempDir::new().unwrap();
        std::fs::write(ws.path().join("src.txt"), b"hello world").unwrap();
        std::fs::write(ws.path().join("dest.txt"), b"old content").unwrap();

        let ro_ctx = make_ctx(&ws, false).await;
        let denied = FsCopyTool
            .execute(
                serde_json::json!({ "src": "src.txt", "dest": "dest.txt" }),
                ro_ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        let ctx = make_ctx(&ws, true).await;
        assert_eq!(
            FsCopyTool.effect_class(&serde_json::json!({})),
            ToolEffectClass::Mutating
        );
        assert_eq!(
            FsCopyTool
                .conflict_key(&serde_json::json!({ "destination": "./sub/out.txt" }))
                .as_deref(),
            Some("sub/out.txt")
        );

        let out = FsCopyTool
            .execute(
                serde_json::json!({ "source": "src.txt", "destination": "dest.txt" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(out.edited_paths.len(), 1);
        assert_eq!(
            std::fs::read(ws.path().join("dest.txt")).unwrap(),
            b"hello world"
        );

        // Pre-mutation checkpoint should have captured the previous `dest.txt` content.
        let ckpts = crate::checkpoint::list_checkpoints(&ctx.store, Some(&ctx.session_id), 10)
            .await
            .unwrap();
        assert_eq!(ckpts.len(), 1);
        assert_eq!(ckpts[0].action, "copy");
        assert_eq!(ckpts[0].path, "dest.txt");
        assert!(ckpts[0].existed_before);
        let saved = ctx
            .store
            .get_artifact(ckpts[0].cas_uri.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved, b"old content");

        // Escape attempts are rejected.
        let escape_err = FsCopyTool
            .execute(
                serde_json::json!({ "src": "src.txt", "dest": "../outside.txt" }),
                ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(escape_err, ToolError::CapabilityDenied(_)));
    }

    #[tokio::test]
    async fn fs_stat_reports_existing_missing_and_rejects_escapes() {
        let ws = TempDir::new().unwrap();
        std::fs::create_dir_all(ws.path().join("dir")).unwrap();
        std::fs::write(ws.path().join("dir/data.bin"), b"12345").unwrap();

        let ctx = make_ctx(&ws, false).await;
        assert_eq!(
            FsStatTool.effect_class(&serde_json::json!({})),
            ToolEffectClass::PureRead
        );
        assert_eq!(
            FsStatTool
                .conflict_key(&serde_json::json!({ "path": "./dir/data.bin" }))
                .as_deref(),
            Some("dir/data.bin")
        );

        let file_out = FsStatTool
            .execute(serde_json::json!({ "path": "dir/data.bin" }), ctx.clone())
            .await
            .unwrap();
        let file_json: serde_json::Value = serde_json::from_str(&file_out.text).unwrap();
        assert_eq!(file_json["exists"], true);
        assert_eq!(file_json["is_file"], true);
        assert_eq!(file_json["is_dir"], false);
        assert_eq!(file_json["size_bytes"], 5);
        assert!(file_json["modified_ms"].as_u64().is_some());
        assert_eq!(file_json["readonly"], false);

        let dir_out = FsStatTool
            .execute(serde_json::json!({ "path": "dir" }), ctx.clone())
            .await
            .unwrap();
        let dir_json: serde_json::Value = serde_json::from_str(&dir_out.text).unwrap();
        assert_eq!(dir_json["exists"], true);
        assert_eq!(dir_json["is_file"], false);
        assert_eq!(dir_json["is_dir"], true);

        let missing_out = FsStatTool
            .execute(
                serde_json::json!({ "path": "does-not-exist.txt" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let missing_json: serde_json::Value = serde_json::from_str(&missing_out.text).unwrap();
        assert_eq!(missing_json["exists"], false);
        assert_eq!(missing_json["is_file"], false);
        assert_eq!(missing_json["is_dir"], false);
        assert_eq!(missing_json["size_bytes"], 0);

        let escape_err = FsStatTool
            .execute(serde_json::json!({ "path": "../etc/passwd" }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(escape_err, ToolError::CapabilityDenied(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fs_write_refuses_symlink_swap_after_approval_binding() {
        use std::os::unix::fs::symlink;

        let ws = TempDir::new().unwrap();
        std::fs::write(ws.path().join("approved.txt"), b"approved").unwrap();
        std::fs::write(ws.path().join("swapped.txt"), b"original").unwrap();
        symlink("approved.txt", ws.path().join("target.txt")).unwrap();

        let approved = ApprovedWriteTarget::bind("target.txt", ws.path()).unwrap();
        let mut ctx = make_ctx(&ws, true).await;
        ctx.pre_approved = true;
        ctx.stamps
            .record_read(&ctx.session_id, approved.canonical_target())
            .unwrap();
        std::fs::remove_file(ws.path().join("target.txt")).unwrap();
        symlink("swapped.txt", ws.path().join("target.txt")).unwrap();

        let err = FsWriteTool
            .execute_approved(
                serde_json::json!({ "path": "target.txt", "content": "payload" }),
                ctx,
                &approved,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(&err, ToolError::InvalidArguments(message) if message.contains("changed after approval")),
            "expected explicit revalidation refusal, got {err:?}"
        );
        assert_eq!(
            std::fs::read(ws.path().join("swapped.txt")).unwrap(),
            b"original"
        );
    }

    #[tokio::test]
    async fn fs_write_approved_target_succeeds_when_unchanged() {
        let ws = TempDir::new().unwrap();
        let approved = ApprovedWriteTarget::bind("output.txt", ws.path()).unwrap();
        let mut ctx = make_ctx(&ws, true).await;
        ctx.pre_approved = true;

        FsWriteTool
            .execute_approved(
                serde_json::json!({ "path": "output.txt", "content": "payload" }),
                ctx,
                &approved,
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read(ws.path().join("output.txt")).unwrap(),
            b"payload"
        );
    }

    #[tokio::test]
    async fn fs_write_approved_target_still_requires_approval() {
        let ws = TempDir::new().unwrap();
        let approved = ApprovedWriteTarget::bind("output.txt", ws.path()).unwrap();
        let ctx = make_ctx(&ws, true).await;

        let err = FsWriteTool
            .execute_approved(
                serde_json::json!({ "path": "output.txt", "content": "payload" }),
                ctx,
                &approved,
            )
            .await
            .unwrap_err();

        assert!(matches!(err, ToolError::ApprovalRequired { .. }));
        assert!(!ws.path().join("output.txt").exists());
    }

    #[test]
    fn fs_protected_path_checks_match_canonical_service() {
        for (path, expected) in crate::protected_paths::protected_path_cases() {
            assert_eq!(
                super::is_protected_path(Path::new(path)),
                *expected,
                "filesystem protected path case {path:?}"
            );
            assert_eq!(
                crate::protected_paths::is_protected_path(Path::new(path)),
                *expected,
                "canonical protected path case {path:?}"
            );
        }
    }
}
