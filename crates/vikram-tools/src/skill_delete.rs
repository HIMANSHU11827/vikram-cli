//! Skill deletion tool (`skill.delete`).

use crate::fs::{check_lease_write, lexical_normalize};
use crate::skill_create::{validate_skill_name, vikram_home_dir};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeleteScope {
    Workspace,
    User,
}

impl DeleteScope {
    fn from_input(input: &Value) -> Result<Self, ToolError> {
        match input.get("scope") {
            None | Some(Value::Null) => Ok(Self::Workspace),
            Some(Value::String(scope)) => match scope.trim().to_ascii_lowercase().as_str() {
                "workspace" => Ok(Self::Workspace),
                "user" => Ok(Self::User),
                other => Err(ToolError::InvalidArguments(format!(
                    "invalid `scope` `{other}` (expected `workspace` or `user`)"
                ))),
            },
            Some(_) => Err(ToolError::InvalidArguments(
                "`scope` must be a string (`workspace` or `user`)".to_owned(),
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::User => "user",
        }
    }
}

fn verify_real_path(root: &Path, path: &Path) -> Result<(), ToolError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "failed inspecting skill path `{}`: {err}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ToolError::CapabilityDenied(format!(
            "skill path `{}` is a symlink and cannot be deleted",
            path.display()
        )));
    }
    let resolved = std::fs::canonicalize(path).map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "failed resolving skill path `{}`: {err}",
            path.display()
        ))
    })?;
    if !resolved.starts_with(root) {
        return Err(ToolError::CapabilityDenied(format!(
            "skill path `{}` resolves outside its root",
            path.display()
        )));
    }
    Ok(())
}

fn resolve_skill_target(
    ctx: &ToolContext,
    name: &str,
    scope: DeleteScope,
    user_home_override: Option<&Path>,
) -> Result<(PathBuf, PathBuf), ToolError> {
    match scope {
        DeleteScope::Workspace => {
            let root = std::fs::canonicalize(&ctx.workspace_root)
                .unwrap_or_else(|_| lexical_normalize(&ctx.workspace_root));
            let vikram_dir = root.join(".vikram");
            let skills_dir = vikram_dir.join("skills");
            for ancestor in [&vikram_dir, &skills_dir] {
                if ancestor.exists() {
                    verify_real_path(&root, ancestor)?;
                }
            }
            let target_dir = skills_dir.join(name);
            if !target_dir.exists() {
                return Err(ToolError::NotFound(format!("skill `{name}` not found")));
            }
            verify_real_path(&root, &target_dir)?;
            let skill_md = target_dir.join("SKILL.md");
            if !skill_md.is_file() {
                return Err(ToolError::NotFound(format!("skill `{name}` not found")));
            }
            verify_real_path(&root, &skill_md)?;
            check_lease_write(&ctx.lease, &skill_md)?;
            check_lease_write(&ctx.lease, &target_dir)?;
            Ok((root, target_dir))
        }
        DeleteScope::User => {
            let home = user_home_override
                .map(Path::to_path_buf)
                .or_else(vikram_home_dir)
                .ok_or_else(|| {
                    ToolError::ExecutionFailed(
                        "cannot resolve VIKRAM_HOME or HOME directory for user skill scope"
                            .to_owned(),
                    )
                })?;
            let root = std::fs::canonicalize(&home).unwrap_or_else(|_| lexical_normalize(&home));
            let skills_dir = root.join("skills");
            if skills_dir.exists() {
                verify_real_path(&root, &skills_dir)?;
            }
            let target_dir = skills_dir.join(name);
            if !target_dir.exists() {
                return Err(ToolError::NotFound(format!("skill `{name}` not found")));
            }
            verify_real_path(&root, &target_dir)?;
            let skill_md = target_dir.join("SKILL.md");
            if !skill_md.is_file() {
                return Err(ToolError::NotFound(format!("skill `{name}` not found")));
            }
            verify_real_path(&root, &skill_md)?;
            Ok((root, target_dir))
        }
    }
}

/// Deletes a `SKILL.md` skill directory in workspace or user scope (`skill.delete`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SkillDeleteTool;

impl SkillDeleteTool {
    async fn execute_with_home(
        &self,
        input: Value,
        ctx: ToolContext,
        user_home_override: Option<&Path>,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let raw_name = input
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `name`".to_owned()))?;
        let name = validate_skill_name(raw_name)?.to_owned();
        let scope = DeleteScope::from_input(&input)?;
        if scope == DeleteScope::User && !ctx.pre_approved {
            return Err(ToolError::ApprovalRequired {
                preview: format!("skill.delete (scope=user): {name}"),
            });
        }

        let (_root, target_dir) = resolve_skill_target(&ctx, &name, scope, user_home_override)?;
        let skill_md = target_dir.join("SKILL.md");
        let _guards = ctx
            .locks
            .acquire_sorted(std::slice::from_ref(&skill_md))
            .await;

        tokio::fs::remove_dir_all(&target_dir)
            .await
            .map_err(|err| ToolError::ExecutionFailed(format!("failed deleting skill: {err}")))?;

        let payload = json!({
            "deleted": true,
            "name": name,
            "scope": scope.as_str(),
            "path": target_dir.display().to_string(),
        });
        let mut out = ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
        );
        if scope == DeleteScope::Workspace {
            out = out.with_edited_paths(vec![skill_md]);
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for SkillDeleteTool {
    fn name(&self) -> &str {
        "skill.delete"
    }

    fn description(&self) -> &str {
        "Delete a skill directory (`.vikram/skills/<name>/SKILL.md` in workspace scope, or `~/.vikram/skills/<name>` in user scope with approval). Use when a skill is obsolete, wrong, or a duplicate; prefer patching an existing skill with skill.create instead of deleting and recreating. Check skills.list first to confirm the name; skip bundled/read-only skills and never delete unless you are sure the skill should be removed."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "pattern": "^[a-z0-9_-]{1,64}$",
                    "description": "Skill slug matching `[a-z0-9_-]+`"
                },
                "scope": {
                    "type": "string",
                    "enum": ["workspace", "user"],
                    "default": "workspace",
                    "description": "Target scope (`workspace` or `user`; `user` requires approval)"
                }
            },
            "required": ["name"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        let name = input.get("name").and_then(Value::as_str)?;
        let scope = input
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("workspace")
            .to_ascii_lowercase();
        Some(format!("skill:{scope}:{name}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        self.execute_with_home(input, ctx, None).await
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

    async fn make_ctx(ws: &TempDir, writable: bool, pre_approved: bool) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let roots = if writable {
            vec![ws.path().to_path_buf()]
        } else {
            Vec::new()
        };
        ToolContext {
            session_id: "test-skill-delete".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(0, u64::MAX, None, roots, false, 2),
            pre_approved,
        }
    }

    #[tokio::test]
    async fn skill_delete_removes_workspace_skill_and_reports_missing() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, true, false).await;
        let created = crate::skill_create::SkillCreateTool
            .execute(
                json!({
                    "name": "old-skill",
                    "description": "desc",
                    "instructions": "body"
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(created.text.contains("old-skill"));

        assert_eq!(SkillDeleteTool.name(), "skill.delete");
        assert_eq!(
            SkillDeleteTool.effect_class(&json!({})),
            ToolEffectClass::Mutating
        );
        assert_eq!(
            SkillDeleteTool.conflict_key(&json!({"name": "old-skill"})),
            Some("skill:workspace:old-skill".to_owned())
        );

        let out = SkillDeleteTool
            .execute(json!({"name": "old-skill"}), ctx.clone())
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(parsed["deleted"], true);
        assert_eq!(parsed["scope"], "workspace");
        assert!(!ws.path().join(".vikram/skills/old-skill").exists());

        let missing = SkillDeleteTool
            .execute(json!({"name": "old-skill"}), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::NotFound(_)));

        let bad = SkillDeleteTool
            .execute(json!({"name": "../escape"}), ctx)
            .await
            .unwrap_err();
        assert!(matches!(bad, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn skill_delete_checks_lease_and_refuses_symlinks() {
        let ws = TempDir::new().unwrap();
        let ro_ctx = make_ctx(&ws, false, false).await;
        let rw_ctx = make_ctx(&ws, true, false).await;
        crate::skill_create::SkillCreateTool
            .execute(
                json!({"name": "locked", "description": "d", "instructions": "b"}),
                rw_ctx.clone(),
            )
            .await
            .unwrap();
        let denied = SkillDeleteTool
            .execute(json!({"name": "locked"}), ro_ctx)
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("SKILL.md"), "keep me").unwrap();
        let link = ws.path().join(".vikram/skills/evil");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let refused = SkillDeleteTool
            .execute(json!({"name": "evil"}), rw_ctx)
            .await
            .unwrap_err();
        assert!(matches!(refused, ToolError::CapabilityDenied(_)));
        assert!(outside.path().join("SKILL.md").exists());
    }
}
