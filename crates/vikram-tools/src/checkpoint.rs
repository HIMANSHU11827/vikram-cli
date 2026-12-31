//! Pre-mutation file snapshot recording, listing, and workspace restore (`checkpoint.*`).

use crate::fs::{
    atomic_write_bytes, check_lease_write, check_write_capability, lexical_normalize,
    resolve_workspace_path,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;
use vikram_kernel::{BlackboardTuple, CapabilityLease, KernelStore, now_ms};
use vikram_loop::{FileStamp, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const CHECKPOINT_SPACE: &str = "checkpoints";
const CHECKPOINT_KIND: &str = "file_snapshot";
const DEFAULT_LIST_LIMIT: usize = 20;
const MAX_LIST_LIMIT: usize = 500;

/// Metadata for a single pre-mutation file snapshot persisted in `KernelStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCheckpointRecord {
    pub id: String,
    pub session_id: String,
    pub step_seq: u64,
    pub action: String,
    pub path: String,
    pub existed_before: bool,
    pub cas_uri: Option<String>,
    pub byte_len: u64,
    pub created_ms: u64,
}

fn workspace_relative_path(path: &Path, workspace_root: &Path) -> String {
    let ws_canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root));
    let path_norm = lexical_normalize(path);
    let rel = path_norm
        .strip_prefix(&ws_canon)
        .or_else(|_| path_norm.strip_prefix(workspace_root))
        .unwrap_or(&path_norm);
    let rendered = rel.to_string_lossy().into_owned();
    if rendered.is_empty() {
        path.to_string_lossy().into_owned()
    } else {
        rendered
    }
}

/// Fallible pre-mutation snapshot of `path` stored in `KernelStore` CAS + blackboard.
pub async fn try_record_file_snapshot(
    ctx: &ToolContext,
    path: &Path,
    action: &str,
) -> Result<(), ToolError> {
    match tokio::fs::read(path).await {
        Ok(bytes) => try_record_file_snapshot_from_bytes(ctx, path, action, Some(&bytes)).await,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            try_record_file_snapshot_from_bytes(ctx, path, action, None).await
        }
        Err(err) => Err(ToolError::ExecutionFailed(format!(
            "checkpoint for `{action}` on `{}` failed at read-existing-file: {err}",
            path.display()
        ))),
    }
}

/// Fallible pre-mutation snapshot using bytes already captured before overwrite.
pub async fn try_record_file_snapshot_from_bytes(
    ctx: &ToolContext,
    path: &Path,
    action: &str,
    prior_bytes: Option<&[u8]>,
) -> Result<(), ToolError> {
    let (existed_before, cas_uri, byte_len) = match prior_bytes {
        Some(bytes) => {
            let len = bytes.len() as u64;
            let uri = ctx.store.put_artifact(bytes).await.map_err(|err| {
                ToolError::ExecutionFailed(format!(
                    "checkpoint for `{action}` on `{}` failed at store-cas-artifact: {err}",
                    path.display()
                ))
            })?;
            (true, Some(uri), len)
        }
        None => (false, None, 0),
    };

    let created_ms = now_ms();
    let id = format!("ckpt-{created_ms}-{}", Uuid::new_v4().simple());
    let record = FileCheckpointRecord {
        id: id.clone(),
        session_id: ctx.session_id.clone(),
        step_seq: ctx.step_seq,
        action: action.to_owned(),
        path: workspace_relative_path(path, &ctx.workspace_root),
        existed_before,
        cas_uri,
        byte_len,
        created_ms,
    };

    let payload = serde_json::to_value(&record).map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "checkpoint for `{action}` on `{}` failed at serialize-record: {err}",
            path.display()
        ))
    })?;

    ctx.store
        .put_tuple(BlackboardTuple {
            id,
            space: CHECKPOINT_SPACE.to_owned(),
            kind: CHECKPOINT_KIND.to_owned(),
            payload,
            owner: ctx.session_id.clone(),
            expires_ms: i64::MAX as u64,
            created_ms,
        })
        .await
        .map_err(|err| {
            ToolError::ExecutionFailed(format!(
                "checkpoint for `{action}` on `{}` failed at persist-record: {err}",
                path.display()
            ))
        })?;
    Ok(())
}

/// Best-effort pre-mutation snapshot of `path` stored in `KernelStore` CAS + blackboard.
pub async fn record_file_snapshot(ctx: &ToolContext, path: &Path, action: &str) {
    if let Err(err) = try_record_file_snapshot(ctx, path, action).await {
        tracing::warn!(
            path = %path.display(),
            action,
            error = %err,
            "checkpoint snapshot skipped"
        );
    }
}

/// Best-effort pre-mutation snapshot using bytes already captured before overwrite.
pub async fn record_file_snapshot_from_bytes(
    ctx: &ToolContext,
    path: &Path,
    action: &str,
    prior_bytes: Option<&[u8]>,
) {
    if let Err(err) = try_record_file_snapshot_from_bytes(ctx, path, action, prior_bytes).await {
        tracing::warn!(
            path = %path.display(),
            action,
            error = %err,
            "checkpoint snapshot skipped"
        );
    }
}

/// Lists recent file checkpoints, optionally filtered by `session_id`, newest first.
pub async fn list_checkpoints(
    store: &KernelStore,
    session_id: Option<&str>,
    limit: usize,
) -> Result<Vec<FileCheckpointRecord>, ToolError> {
    let tuples = store
        .query_tuples(CHECKPOINT_SPACE, Some(CHECKPOINT_KIND), 0)
        .await?;

    let mut records = Vec::with_capacity(tuples.len());
    for tuple in tuples {
        let Ok(record) = serde_json::from_value::<FileCheckpointRecord>(tuple.payload) else {
            continue;
        };
        if let Some(sid) = session_id
            && record.session_id != sid
        {
            continue;
        }
        records.push(record);
    }

    records.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    records.truncate(limit);
    Ok(records)
}

async fn find_checkpoint(
    store: &KernelStore,
    checkpoint_id: &str,
) -> Result<FileCheckpointRecord, ToolError> {
    let tuples = store
        .query_tuples(CHECKPOINT_SPACE, Some(CHECKPOINT_KIND), 0)
        .await?;
    for tuple in tuples {
        if tuple.id == checkpoint_id
            && let Ok(record) = serde_json::from_value::<FileCheckpointRecord>(tuple.payload)
        {
            return Ok(record);
        }
    }
    Err(ToolError::InvalidArguments(format!(
        "checkpoint `{checkpoint_id}` not found"
    )))
}

/// Restores a single checkpointed file inside `workspace_root` after verifying write capability.
pub async fn restore_checkpoint(
    store: &KernelStore,
    workspace_root: &Path,
    lease: &CapabilityLease,
    checkpoint_id: &str,
) -> Result<String, ToolError> {
    if lease.writable_roots.is_empty() {
        return Err(ToolError::CapabilityDenied(
            "capability lease denies write: no writable roots".to_owned(),
        ));
    }

    let record = find_checkpoint(store, checkpoint_id).await?;
    let target_path = resolve_workspace_path(&record.path, workspace_root)?;
    check_lease_write(lease, &target_path)?;
    restore_record_to_path(store, &record, &target_path).await
}

async fn restore_record_to_path(
    store: &KernelStore,
    record: &FileCheckpointRecord,
    target_path: &Path,
) -> Result<String, ToolError> {
    if record.existed_before {
        let cas_uri = record.cas_uri.as_deref().ok_or_else(|| {
            ToolError::ExecutionFailed(format!(
                "checkpoint `{}` is missing CAS URI for `{}`",
                record.id, record.path
            ))
        })?;
        let bytes = store.get_artifact(cas_uri).await?.ok_or_else(|| {
            ToolError::ExecutionFailed(format!(
                "CAS artifact `{cas_uri}` not found for checkpoint `{}`",
                record.id
            ))
        })?;
        atomic_write_bytes(target_path, &bytes).await?;
        Ok(format!(
            "restored `{}` ({} bytes) from checkpoint `{}`",
            record.path,
            bytes.len(),
            record.id
        ))
    } else {
        match tokio::fs::symlink_metadata(target_path).await {
            Ok(meta) => {
                if meta.is_dir() {
                    return Err(ToolError::ExecutionFailed(format!(
                        "cannot remove `{}` during restore: path is a directory",
                        record.path
                    )));
                }
                tokio::fs::remove_file(target_path).await.map_err(|e| {
                    ToolError::ExecutionFailed(format!(
                        "failed to remove `{}` during restore: {e}",
                        record.path
                    ))
                })?;
                Ok(format!(
                    "removed `{}` (did not exist before checkpoint `{}`)",
                    record.path, record.id
                ))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(format!(
                "`{}` already absent (did not exist before checkpoint `{}`)",
                record.path, record.id
            )),
            Err(err) => Err(ToolError::ExecutionFailed(format!(
                "failed to inspect `{}` during restore: {err}",
                record.path
            ))),
        }
    }
}

/// Lists recent pre-mutation file checkpoints (`checkpoint.list`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CheckpointListTool;

#[async_trait]
impl Tool for CheckpointListTool {
    fn name(&self) -> &str {
        "checkpoint.list"
    }

    fn description(&self) -> &str {
        "List recent pre-mutation file checkpoints with id, session, step, action, path, existed_before, byte size, and timestamp, newest first (limit default 20, max 500, optional session_id filter). Use to find the checkpoint id to hand to checkpoint.restore; skip when you already have the id or have nothing to undo."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "Optional session ID filter"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 500,
                    "default": 20,
                    "description": "Maximum number of checkpoints to return"
                }
            }
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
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

        let session_id = input
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, MAX_LIST_LIMIT as u64) as usize)
            .unwrap_or(DEFAULT_LIST_LIMIT);

        let records = list_checkpoints(&ctx.store, session_id, limit).await?;
        let entries: Vec<serde_json::Value> = records
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "session_id": r.session_id,
                    "step_seq": r.step_seq,
                    "action": r.action,
                    "path": r.path,
                    "existed_before": r.existed_before,
                    "bytes": r.byte_len,
                    "created_ms": r.created_ms,
                })
            })
            .collect();

        let out = serde_json::json!({
            "checkpoints": entries,
            "count": records.len(),
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

/// Restores a file to its pre-mutation checkpoint state (`checkpoint.restore`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CheckpointRestoreTool;

#[async_trait]
impl Tool for CheckpointRestoreTool {
    fn name(&self) -> &str {
        "checkpoint.restore"
    }

    fn description(&self) -> &str {
        "Restore one file to a recorded checkpoint snapshot: rewrites the previous bytes, or deletes the file if it did not exist before, defaulting to the newest checkpoint for this session when id is omitted. This reverts the file's current contents, so confirm the id with checkpoint.list first, and it requires write capability. It touches only the single checkpointed path and cannot remove a directory."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Checkpoint ID to restore (omit to restore the latest checkpoint)"
                }
            }
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        let key = input
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "checkpoint.restore".to_owned());
        Some(key)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let explicit_id = match input.get("id") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::InvalidArguments(
                        "`id` must not be empty".to_owned(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`id` must be a string".to_owned(),
                ));
            }
        };

        let record = match explicit_id {
            Some(id) => find_checkpoint(&ctx.store, &id).await?,
            None => {
                let mut recent = list_checkpoints(&ctx.store, Some(&ctx.session_id), 1).await?;
                if recent.is_empty() {
                    recent = list_checkpoints(&ctx.store, None, 1).await?;
                }
                recent.into_iter().next().ok_or_else(|| {
                    ToolError::NotFound("no checkpoints available to restore".to_owned())
                })?
            }
        };

        let target_path = resolve_workspace_path(&record.path, &ctx.workspace_root)?;
        check_write_capability(&ctx, &target_path)?;

        let _guards = ctx
            .locks
            .acquire_sorted(std::slice::from_ref(&target_path))
            .await;

        let msg = restore_record_to_path(&ctx.store, &record, &target_path).await?;

        if record.existed_before {
            ctx.stamps
                .record_read(&ctx.session_id, &target_path)
                .map_err(|e| {
                    ToolError::ExecutionFailed(format!("failed to update file stamp: {e}"))
                })?;
        } else {
            ctx.stamps.record_stamp(
                &ctx.session_id,
                &target_path,
                FileStamp {
                    len: 0,
                    modified_ms: 0,
                },
            );
        }

        Ok(ToolOutput::ok(msg).with_edited_paths(vec![target_path]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{FsDeleteTool, FsEditTool, FsMoveTool, FsPatchTool, FsReadTool, FsWriteTool};
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir, lease: CapabilityLease) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        ToolContext {
            session_id: "ckpt-session".to_owned(),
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

    fn rw_lease(ws: &TempDir) -> CapabilityLease {
        CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2)
    }

    #[tokio::test]
    async fn snapshots_and_restores_overwritten_edited_and_deleted_files() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, rw_lease(&ws)).await;

        // 1. fs.write on a brand new file records existed_before = false.
        FsWriteTool
            .execute(
                serde_json::json!({ "path": "notes.txt", "content": "v1\n" }),
                ctx.clone(),
            )
            .await
            .unwrap();

        let ckpts_after_create = list_checkpoints(&ctx.store, Some(&ctx.session_id), 10)
            .await
            .unwrap();
        assert_eq!(ckpts_after_create.len(), 1);
        let create_ckpt = &ckpts_after_create[0];
        assert_eq!(create_ckpt.action, "write");
        assert_eq!(create_ckpt.path, "notes.txt");
        assert!(!create_ckpt.existed_before);
        assert_eq!(create_ckpt.cas_uri, None);
        assert_eq!(create_ckpt.byte_len, 0);

        // 2. fs.edit records pre-edit content ("v1\n") and updates to "v2\n".
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        FsEditTool
            .execute(
                serde_json::json!({ "path": "notes.txt", "target": "v1", "replacement": "v2" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("notes.txt")).unwrap(),
            "v2\n"
        );

        // 3. fs.delete records pre-delete content ("v2\n") and deletes the file.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        FsDeleteTool
            .execute(serde_json::json!({ "path": "notes.txt" }), ctx.clone())
            .await
            .unwrap();
        assert!(!ws.path().join("notes.txt").exists());

        // 4. checkpoint.list lists all 3 checkpoints newest-first.
        let list_out = CheckpointListTool
            .execute(serde_json::json!({ "limit": 10 }), ctx.clone())
            .await
            .unwrap();
        let list_json: serde_json::Value = serde_json::from_str(&list_out.text).unwrap();
        assert_eq!(list_json["count"], 3);
        let arr = list_json["checkpoints"].as_array().unwrap();
        assert_eq!(arr[0]["action"], "delete");
        assert_eq!(arr[0]["bytes"], 3);
        assert_eq!(arr[1]["action"], "edit");
        assert_eq!(arr[2]["action"], "write");
        assert_eq!(arr[2]["existed_before"], false);

        // 5. checkpoint.restore with omitted id restores the latest checkpoint (pre-delete: "v2\n").
        let restore_latest = CheckpointRestoreTool
            .execute(serde_json::json!({}), ctx.clone())
            .await
            .unwrap();
        assert_eq!(restore_latest.edited_paths.len(), 1);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("notes.txt")).unwrap(),
            "v2\n"
        );

        // Stamp was refreshed by restore so another fs.edit succeeds without re-reading.
        FsEditTool
            .execute(
                serde_json::json!({ "path": "notes.txt", "target": "v2", "replacement": "v3" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("notes.txt")).unwrap(),
            "v3\n"
        );

        // 6. Restoring the initial create checkpoint deletes the newly created file.
        CheckpointRestoreTool
            .execute(serde_json::json!({ "id": create_ckpt.id }), ctx.clone())
            .await
            .unwrap();
        assert!(!ws.path().join("notes.txt").exists());

        // Read check fails because file was deleted.
        let read_err = FsReadTool
            .execute(serde_json::json!({ "path": "notes.txt" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(read_err, ToolError::ExecutionFailed(_)));
    }

    #[tokio::test]
    async fn patch_and_move_record_snapshots_and_respect_session_and_lease() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, rw_lease(&ws)).await;

        FsWriteTool
            .execute(
                serde_json::json!({ "path": "a.txt", "content": "one\n" }),
                ctx.clone(),
            )
            .await
            .unwrap();
        FsWriteTool
            .execute(
                serde_json::json!({ "path": "b.txt", "content": "two\n" }),
                ctx.clone(),
            )
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        FsPatchTool
            .execute(
                serde_json::json!({
                    "edits": [
                        { "path": "a.txt", "target": "one", "replacement": "ONE" },
                        { "path": "b.txt", "target": "two", "replacement": "TWO" }
                    ]
                }),
                ctx.clone(),
            )
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        FsMoveTool
            .execute(
                serde_json::json!({ "from": "a.txt", "to": "b.txt" }),
                ctx.clone(),
            )
            .await
            .unwrap();

        let all = list_checkpoints(&ctx.store, None, 20).await.unwrap();
        assert!(all.iter().any(|c| c.action == "patch" && c.path == "a.txt"));
        assert!(all.iter().any(|c| c.action == "patch" && c.path == "b.txt"));
        assert!(
            all.iter()
                .any(|c| c.action == "move_src" && c.path == "a.txt")
        );
        assert!(
            all.iter()
                .any(|c| c.action == "move_dest" && c.path == "b.txt")
        );

        // Session filter returns nothing for a different session, and global fallback works on restore.
        let other_list = list_checkpoints(&ctx.store, Some("other-session"), 10)
            .await
            .unwrap();
        assert!(other_list.is_empty());

        // Read-only lease is denied from restoring.
        let ro_lease = CapabilityLease::new_root(0, u64::MAX, None, Vec::new(), false, 2);
        let denied = restore_checkpoint(&ctx.store, ws.path(), &ro_lease, &all[0].id)
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        // Unknown checkpoint id returns InvalidArguments.
        let missing = restore_checkpoint(&ctx.store, ws.path(), &ctx.lease, "ckpt-nonexistent")
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::InvalidArguments(_)));
    }
}
