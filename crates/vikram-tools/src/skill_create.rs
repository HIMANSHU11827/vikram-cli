//! Hermes-style self-evolving skill authoring tool (`skill.create`).
//!
//! Writes validated `SKILL.md` files with YAML frontmatter under either the
//! workspace (`<workspace_root>/.vikram/skills/<name>/SKILL.md`) or user home
//! (`$VIKRAM_HOME/skills/<name>/SKILL.md`, approval-gated).

use crate::fs::{atomic_write_bytes, check_lease_write, lexical_normalize};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const MAX_SKILL_NAME_LEN: usize = 64;

/// Resolves `$VIKRAM_HOME` (or `~/.vikram` when unset).
pub fn vikram_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("VIKRAM_HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".vikram"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillScope {
    Workspace,
    User,
}

impl SkillScope {
    fn from_input(input: &Value) -> Result<Self, ToolError> {
        match input.get("scope") {
            None | Some(Value::Null) => Ok(Self::Workspace),
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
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

/// Validates a skill slug against `[a-z0-9_-]+` with a 64-character maximum.
pub fn validate_skill_name(raw: &str) -> Result<&str, ToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArguments(
            "skill `name` must not be empty".to_owned(),
        ));
    }
    if trimmed.len() > MAX_SKILL_NAME_LEN {
        return Err(ToolError::InvalidArguments(format!(
            "skill `name` length ({}) exceeds {MAX_SKILL_NAME_LEN} character limit",
            trimmed.len()
        )));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(ToolError::InvalidArguments(format!(
            "skill `name` `{trimmed}` must match `[a-z0-9_-]+`"
        )));
    }
    Ok(trimmed)
}

fn require_non_empty_text<'a>(input: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    let val = input
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments(format!("missing string field `{field}`")))?;
    if val.contains('\0') {
        return Err(ToolError::InvalidArguments(format!(
            "`{field}` must not contain NUL bytes"
        )));
    }
    if val.trim().is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "`{field}` must not be empty"
        )));
    }
    Ok(val)
}

fn format_skill_markdown(
    name: &str,
    description: &str,
    instructions: &str,
    activation: &str,
) -> String {
    let clean_desc = description
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let quoted_desc = serde_json::to_string(&clean_desc).unwrap_or_else(|_| "\"\"".to_owned());
    let body = instructions.trim_matches('\r');
    let mut doc = format!(
        "---\nname: {name}\ndescription: {quoted_desc}\nactivation: {activation}\n---\n\n{body}"
    );
    if !doc.ends_with('\n') {
        doc.push('\n');
    }
    doc
}

fn resolve_workspace_skill_path(workspace_root: &Path, name: &str) -> Result<PathBuf, ToolError> {
    let ws_canon =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root));
    let target = ws_canon
        .join(".vikram")
        .join("skills")
        .join(name)
        .join("SKILL.md");

    // Ensure no existing directory component under `.vikram` symlinks outside the workspace.
    for ancestor in [
        ws_canon.join(".vikram"),
        ws_canon.join(".vikram").join("skills"),
        ws_canon.join(".vikram").join("skills").join(name),
    ] {
        if ancestor.exists() {
            let resolved = std::fs::canonicalize(&ancestor).map_err(|err| {
                ToolError::ExecutionFailed(format!(
                    "failed resolving `{}`: {err}",
                    ancestor.display()
                ))
            })?;
            if !resolved.starts_with(&ws_canon) {
                return Err(ToolError::CapabilityDenied(format!(
                    "skill path `{}` resolves outside workspace root",
                    ancestor.display()
                )));
            }
        }
    }

    Ok(target)
}

/// Creates or updates a `SKILL.md` file in workspace or user scope (`skill.create`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SkillCreateTool;

impl SkillCreateTool {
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
        let description = require_non_empty_text(&input, "description")?;
        let instructions = require_non_empty_text(&input, "instructions")?;
        let scope = SkillScope::from_input(&input)?;
        let activation = match input.get("activation") {
            None | Some(Value::Null) => "suggested",
            Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
                "auto" => "auto",
                "suggested" => "suggested",
                "manual" => "manual",
                other => {
                    return Err(ToolError::InvalidArguments(format!(
                        "invalid `activation` `{other}` (expected `auto`, `suggested`, or `manual`)"
                    )));
                }
            },
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "`activation` must be a string (`auto`, `suggested`, or `manual`)".to_owned(),
                ));
            }
        };

        let target_path = match scope {
            SkillScope::Workspace => {
                let path = resolve_workspace_skill_path(&ctx.workspace_root, &name)?;
                check_lease_write(&ctx.lease, &path)?;
                path
            }
            SkillScope::User => {
                if !ctx.pre_approved {
                    return Err(ToolError::ApprovalRequired {
                        preview: format!("skill.create (scope=user): {name}"),
                    });
                }
                let home = user_home_override
                    .map(Path::to_path_buf)
                    .or_else(vikram_home_dir)
                    .ok_or_else(|| {
                        ToolError::ExecutionFailed(
                            "cannot resolve VIKRAM_HOME or HOME directory for user skill scope"
                                .to_owned(),
                        )
                    })?;
                home.join("skills").join(&name).join("SKILL.md")
            }
        };

        let _guards = ctx
            .locks
            .acquire_sorted(std::slice::from_ref(&target_path))
            .await;

        if scope == SkillScope::Workspace && target_path.exists() {
            crate::checkpoint::record_file_snapshot(&ctx, &target_path, "skill_create").await;
        }

        let content = format_skill_markdown(&name, description, instructions, activation);
        let bytes = content.len();
        atomic_write_bytes(&target_path, content.as_bytes()).await?;

        let payload = json!({
            "created": true,
            "name": name,
            "scope": scope.as_str(),
            "activation": activation,
            "path": target_path.display().to_string(),
            "bytes": bytes,
        });
        let mut out = ToolOutput::ok(
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
        );
        if scope == SkillScope::Workspace {
            out = out.with_edited_paths(vec![target_path]);
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for SkillCreateTool {
    fn name(&self) -> &str {
        "skill.create"
    }

    fn description(&self) -> &str {
        "Author a reusable SKILL.md procedure with YAML frontmatter in workspace (`.vikram/skills/<name>/SKILL.md`) or user scope (`~/.vikram/skills/<name>/SKILL.md`, requires approval). Use when you completed a non-trivial workflow worth repeating (5+ tool calls, dead ends resolved, or the user corrected your approach) or the user asks; call skills.list first and patch an existing skill instead of duplicating. Skills store procedures; stable facts about the user/environment belong in memory.assert. This is the fast ungated path; when you can state at least one concrete check that must appear literally in the instructions, prefer `skill.compile` (same inputs plus `holdout_cases`) which runs a static policy scan and a deterministic replay eval gate before writing."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "pattern": "^[a-z0-9_-]{1,64}$",
                    "description": "Skill slug matching `[a-z0-9_-]+` (max 64 chars)"
                },
                "description": {
                    "type": "string",
                    "description": "Short summary explaining when to trigger this skill"
                },
                "instructions": {
                    "type": "string",
                    "description": "Markdown body containing step-by-step skill instructions"
                },
                "scope": {
                    "type": "string",
                    "enum": ["workspace", "user"],
                    "default": "workspace",
                    "description": "Target scope (`workspace` or `user`; `user` requires approval)"
                },
                "activation": {
                    "type": "string",
                    "enum": ["auto", "suggested", "manual"],
                    "default": "suggested",
                    "description": "Activation policy: auto loads the skill body automatically on matching prompts, suggested only names it, manual never auto-matches"
                }
            },
            "required": ["name", "description", "instructions"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        let scope = input
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("workspace");
        input
            .get("name")
            .and_then(Value::as_str)
            .map(|n| format!("skill:{scope}:{n}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        self.execute_with_home(input, ctx, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::SkillLoader;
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
            session_id: "ses-skill-test".to_owned(),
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
    async fn skill_create_writes_workspace_skill_and_parses_with_skill_loader() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws, true, false).await;

        assert_eq!(SkillCreateTool.name(), "skill.create");
        assert_eq!(
            SkillCreateTool.effect_class(&json!({})),
            ToolEffectClass::Mutating
        );

        let out = SkillCreateTool
            .execute(
                json!({
                    "name": "rust-clippy_fix",
                    "description": "Use when fixing clippy warnings: run clippy first.",
                    "instructions": "# Steps\n\n1. Run `cargo clippy`.\n2. Fix warnings.\n"
                }),
                ctx,
            )
            .await
            .unwrap();

        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(parsed["created"], true);
        assert_eq!(parsed["name"], "rust-clippy_fix");
        assert_eq!(parsed["scope"], "workspace");
        assert!(parsed["bytes"].as_u64().unwrap() > 0);
        assert_eq!(out.edited_paths.len(), 1);

        let expected_path = ws.path().join(".vikram/skills/rust-clippy_fix/SKILL.md");
        assert!(expected_path.is_file());

        let summaries = SkillLoader::discover(&ws.path().join(".vikram")).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].name, "rust-clippy_fix");
        assert_eq!(
            summaries[0].description,
            "Use when fixing clippy warnings: run clippy first."
        );
        let doc = SkillLoader::load_body(&summaries[0]).unwrap();
        assert!(doc.body.contains("Run `cargo clippy`."));
    }

    #[tokio::test]
    async fn skill_create_validates_slug_lease_and_user_scope_approval() {
        let ws = TempDir::new().unwrap();
        let user_home = TempDir::new().unwrap();

        let ro_ctx = make_ctx(&ws, false, false).await;
        for bad_name in [
            "",
            "   ",
            "BadUpper",
            "bad/slash",
            "../escape",
            "bad space",
            &"a".repeat(65),
        ] {
            let err = SkillCreateTool
                .execute(
                    json!({
                        "name": bad_name,
                        "description": "desc",
                        "instructions": "body"
                    }),
                    ro_ctx.clone(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidArguments(_)),
                "expected InvalidArguments for `{bad_name}`, got {err:?}"
            );
        }

        // Workspace scope checks write capability lease.
        let denied = SkillCreateTool
            .execute(
                json!({
                    "name": "valid-skill",
                    "description": "desc",
                    "instructions": "body"
                }),
                ro_ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));

        // Invalid scope is rejected.
        let bad_scope = SkillCreateTool
            .execute(
                json!({
                    "name": "valid-skill",
                    "description": "desc",
                    "instructions": "body",
                    "scope": "global"
                }),
                ro_ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(bad_scope, ToolError::InvalidArguments(_)));

        // User scope requires approval when pre_approved=false.
        let approval_err = SkillCreateTool
            .execute_with_home(
                json!({
                    "name": "user-skill",
                    "description": "Personal skill",
                    "instructions": "Always verify.",
                    "scope": "user"
                }),
                ro_ctx,
                Some(user_home.path()),
            )
            .await
            .unwrap_err();
        assert!(matches!(approval_err, ToolError::ApprovalRequired { .. }));

        // User scope succeeds when pre_approved=true.
        let approved_ctx = make_ctx(&ws, false, true).await;
        let user_out = SkillCreateTool
            .execute_with_home(
                json!({
                    "name": "user-skill",
                    "description": "Personal skill",
                    "instructions": "Always verify.",
                    "scope": "user"
                }),
                approved_ctx,
                Some(user_home.path()),
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&user_out.text).unwrap();
        assert_eq!(parsed["created"], true);
        assert_eq!(parsed["scope"], "user");
        assert!(user_out.edited_paths.is_empty());
        assert!(
            user_home
                .path()
                .join("skills/user-skill/SKILL.md")
                .is_file()
        );
    }
}
