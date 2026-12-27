//! Eval-gated skill authoring tool (`skill.compile`).
//!
//! Runs the static policy scan and deterministic replay evaluation gate from
//! `vikram-memory`'s `SkillCompiler`, then delegates persistence of the rendered
//! `SKILL.md` to `skill.create` semantics for the requested workspace/user scope.

use async_trait::async_trait;
use serde_json::{Value, json};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_memory::{
    CandidateSkill, HoldoutCase, MemoryFabric, SandboxedSkillEvaluator, SkillDecision,
};
use vikram_tools::skill_create::{SkillCreateTool, validate_skill_name};

/// Validates and gates candidate skills, then persists admitted ones via `skill.create`.
#[derive(Debug, Clone)]
pub struct SkillCompileTool {
    pub memory: MemoryFabric,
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

fn parse_scope(input: &Value) -> Result<&'static str, ToolError> {
    match input.get("scope") {
        None | Some(Value::Null) => Ok("workspace"),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "workspace" => Ok("workspace"),
            "user" => Ok("user"),
            other => Err(ToolError::InvalidArguments(format!(
                "invalid `scope` `{other}` (expected `workspace` or `user`)"
            ))),
        },
        Some(_) => Err(ToolError::InvalidArguments(
            "`scope` must be a string (`workspace` or `user`)".to_owned(),
        )),
    }
}

fn parse_activation(input: &Value) -> Result<&'static str, ToolError> {
    match input.get("activation") {
        None | Some(Value::Null) => Ok("suggested"),
        Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok("auto"),
            "suggested" => Ok("suggested"),
            "manual" => Ok("manual"),
            other => Err(ToolError::InvalidArguments(format!(
                "invalid `activation` `{other}` (expected `auto`, `suggested`, or `manual`)"
            ))),
        },
        Some(_) => Err(ToolError::InvalidArguments(
            "`activation` must be a string (`auto`, `suggested`, or `manual`)".to_owned(),
        )),
    }
}

fn parse_trigger_globs(input: &Value) -> Result<Vec<String>, ToolError> {
    match input.get("trigger_globs") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut globs = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let glob = item.as_str().ok_or_else(|| {
                    ToolError::InvalidArguments(format!("`trigger_globs[{idx}]` must be a string"))
                })?;
                if glob.contains('\0') {
                    return Err(ToolError::InvalidArguments(format!(
                        "`trigger_globs[{idx}]` must not contain NUL bytes"
                    )));
                }
                globs.push(glob.to_owned());
            }
            Ok(globs)
        }
        Some(_) => Err(ToolError::InvalidArguments(
            "`trigger_globs` must be an array of strings".to_owned(),
        )),
    }
}

fn parse_holdout_cases(input: &Value) -> Result<Vec<HoldoutCase>, ToolError> {
    let raw = match input.get("holdout_cases") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(ToolError::InvalidArguments(
                "`holdout_cases` must be an array".to_owned(),
            ));
        }
    };
    if raw.is_empty() {
        return Err(ToolError::InvalidArguments(
            "at least one holdout_case is required".to_owned(),
        ));
    }
    let mut cases = Vec::with_capacity(raw.len());
    for (idx, item) in raw.into_iter().enumerate() {
        let case: HoldoutCase = serde_json::from_value(item).map_err(|err| {
            ToolError::InvalidArguments(format!("invalid `holdout_cases[{idx}]`: {err}"))
        })?;
        cases.push(case);
    }
    Ok(cases)
}

#[async_trait]
impl Tool for SkillCompileTool {
    fn name(&self) -> &str {
        "skill.compile"
    }

    fn description(&self) -> &str {
        "Eval-gated skill authoring: compile a candidate SKILL.md procedure only after a static policy scan and deterministic replay eval gate. Requires non-empty `holdout_cases`; each `expected_contains` must be a literal substring of the deterministic replay output `skill=<name> input=<case input>\\n<instructions>` and the pass rate must be >= 0.80. Rejects secrets (`AKIA`, `sk-`, `BEGIN PRIVATE KEY`; `sk-` is a broad substring) and path traversal (`../`) anywhere in name, instructions, globs, or holdout cases. On admission writes the rendered skill to memory MemFS `skills/<name>/SKILL.md` for audit AND persists the workspace/user skill with skill.create semantics (user scope still requires approval). Check `skills.list` first and patch an existing skill instead of duplicating; use `skill.create` for quick updates or when you have no holdout cases."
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
                "trigger_globs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional trigger glob patterns for the skill"
                },
                "holdout_cases": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "Holdout case identifier"
                            },
                            "input": {
                                "type": "string",
                                "description": "Case input echoed into the deterministic replay output"
                            },
                            "expected_contains": {
                                "type": "string",
                                "description": "Literal substring that must appear in the replay output"
                            }
                        },
                        "required": ["id", "input", "expected_contains"]
                    },
                    "description": "Non-empty list of holdout cases evaluated by deterministic replay before admission"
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
            "required": ["name", "description", "instructions", "holdout_cases"]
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
        let scope = parse_scope(&input)?;
        let activation = parse_activation(&input)?;
        let trigger_globs = parse_trigger_globs(&input)?;
        let holdout_cases = parse_holdout_cases(&input)?;

        let candidate = CandidateSkill {
            name: name.clone(),
            trigger_globs,
            playbook_md: instructions.to_owned(),
            holdout_cases,
        };

        let decision = self
            .memory
            .compile_skill(&candidate, &SandboxedSkillEvaluator::new())
            .await
            .map_err(|err| ToolError::ExecutionFailed(err.to_string()))?;

        let (pass_rate, token_delta, memfs_path) = match decision {
            SkillDecision::Rejected { reason } => {
                let payload = json!({
                    "admitted": false,
                    "reason": reason,
                });
                return Ok(ToolOutput::ok(
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ));
            }
            SkillDecision::Admitted {
                pass_rate,
                token_delta,
                memfs_path,
            } => (pass_rate, token_delta, memfs_path),
        };

        let create_input = json!({
            "name": name,
            "description": description,
            "instructions": instructions,
            "scope": scope,
            "activation": activation,
        });
        let create_out = SkillCreateTool.execute(create_input, ctx.clone()).await?;

        let persisted: Value = serde_json::from_str(&create_out.text)
            .unwrap_or_else(|_| Value::String(create_out.text.clone()));
        let payload = json!({
            "admitted": true,
            "pass_rate": pass_rate,
            "token_delta": token_delta,
            "memfs_path": memfs_path,
            "skill": persisted,
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Ok(ToolOutput::ok(text).with_edited_paths(create_out.edited_paths))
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
    use vikram_memory::MemoryFabric;
    use vikram_tools::SkillLoader;

    async fn make_ctx(ws: &TempDir, writable: bool, pre_approved: bool) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let roots = if writable {
            vec![ws.path().to_path_buf()]
        } else {
            Vec::new()
        };
        ToolContext {
            session_id: "ses-skill-compile-test".to_owned(),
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
    async fn skill_compile_admits_workspace_skill_and_records_memfs_audit() {
        let ws = TempDir::new().unwrap();
        let memory_dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open(memory_dir.path()).await.unwrap();
        let tool = SkillCompileTool {
            memory: memory.clone(),
        };
        let ctx = make_ctx(&ws, true, false).await;

        assert_eq!(tool.name(), "skill.compile");
        assert_eq!(tool.effect_class(&json!({})), ToolEffectClass::Mutating);
        assert_eq!(
            tool.conflict_key(&json!({"name": "clippy-fix"})),
            Some("skill:workspace:clippy-fix".to_owned())
        );
        assert_eq!(
            tool.conflict_key(&json!({"name": "user-skill", "scope": "user"})),
            Some("skill:user:user-skill".to_owned())
        );

        let out = tool
            .execute(
                json!({
                    "name": "clippy-fix",
                    "description": "Use when fixing clippy warnings.",
                    "instructions": "# Steps\n\n1. Run `cargo clippy --all-targets -- -D warnings`.\n",
                    "trigger_globs": ["*.rs", "Cargo.toml"],
                    "holdout_cases": [{
                        "id": "case-1",
                        "input": "echo 'cargo clippy --all-targets'",
                        "expected_contains": "cargo clippy --all-targets"
                    }]
                }),
                ctx,
            )
            .await
            .unwrap();

        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(parsed["admitted"], true);
        assert_eq!(parsed["memfs_path"], "skills/clippy-fix/SKILL.md");
        let pass_rate = parsed["pass_rate"].as_f64().unwrap();
        assert!((pass_rate - 1.0).abs() < 1e-6, "pass_rate={pass_rate}");
        assert!(parsed["token_delta"].as_i64().unwrap() >= 0);
        assert_eq!(parsed["skill"]["created"], true);
        assert_eq!(parsed["skill"]["name"], "clippy-fix");
        assert_eq!(parsed["skill"]["scope"], "workspace");
        assert_eq!(out.edited_paths.len(), 1);

        let expected_path = ws.path().join(".vikram/skills/clippy-fix/SKILL.md");
        assert!(expected_path.is_file());
        let summaries = SkillLoader::discover(&ws.path().join(".vikram")).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].name, "clippy-fix");
        let doc = SkillLoader::load_body(&summaries[0]).unwrap();
        assert!(doc.body.contains("cargo clippy --all-targets"));

        let persisted = memory
            .memfs
            .read("skills/clippy-fix/SKILL.md")
            .await
            .unwrap();
        assert!(persisted.contains("pass_rate: 1.00"));
        assert!(persisted.contains("sha256:"));

        memory.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn skill_compile_rejects_low_pass_rate_without_writing() {
        let ws = TempDir::new().unwrap();
        let memory_dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open(memory_dir.path()).await.unwrap();
        let tool = SkillCompileTool {
            memory: memory.clone(),
        };
        let ctx = make_ctx(&ws, true, false).await;

        let out = tool
            .execute(
                json!({
                    "name": "broken-flow",
                    "description": "Use when the checks must run.",
                    "instructions": "# Broken\nJust skip running the checks.\n",
                    "holdout_cases": [{
                        "id": "case-1",
                        "input": "echo 'skip checks'",
                        "expected_contains": "cargo test --workspace"
                    }]
                }),
                ctx,
            )
            .await
            .unwrap();

        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(parsed["admitted"], false);
        assert!(
            parsed["reason"].as_str().unwrap().contains("below minimum"),
            "{}",
            parsed["reason"]
        );
        assert!(
            !ws.path()
                .join(".vikram/skills/broken-flow/SKILL.md")
                .exists()
        );
        let files = memory.memfs.list_files().await.unwrap();
        assert!(!files.iter().any(|f| f.starts_with("skills/")));

        memory.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn skill_compile_policy_rejection_writes_nothing() {
        let ws = TempDir::new().unwrap();
        let memory_dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open(memory_dir.path()).await.unwrap();
        let tool = SkillCompileTool {
            memory: memory.clone(),
        };
        let ctx = make_ctx(&ws, true, false).await;

        let secret = tool
            .execute(
                json!({
                    "name": "secret-leak",
                    "description": "Export credentials.",
                    "instructions": "export AWS_KEY=AKIAIOSFODNN7EXAMPLE\n",
                    "holdout_cases": [{
                        "id": "case-1",
                        "input": "export env",
                        "expected_contains": "export"
                    }]
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&secret.text).unwrap();
        assert_eq!(parsed["admitted"], false);
        assert!(parsed["reason"].as_str().unwrap().contains("AKIA"));

        let traversal = tool
            .execute(
                json!({
                    "name": "traversal-leak",
                    "description": "Read files.",
                    "instructions": "cat ../../etc/passwd\n",
                    "holdout_cases": [{
                        "id": "case-1",
                        "input": "read passwd",
                        "expected_contains": "passwd"
                    }]
                }),
                ctx,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&traversal.text).unwrap();
        assert_eq!(parsed["admitted"], false);
        assert!(parsed["reason"].as_str().unwrap().contains("../"));

        assert!(
            !ws.path()
                .join(".vikram/skills/secret-leak/SKILL.md")
                .exists()
        );
        assert!(
            !ws.path()
                .join(".vikram/skills/traversal-leak/SKILL.md")
                .exists()
        );
        let files = memory.memfs.list_files().await.unwrap();
        assert!(!files.iter().any(|f| f.starts_with("skills/")));

        memory.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn skill_compile_requires_non_empty_holdout_cases() {
        let ws = TempDir::new().unwrap();
        let memory_dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open(memory_dir.path()).await.unwrap();
        let tool = SkillCompileTool {
            memory: memory.clone(),
        };
        let ctx = make_ctx(&ws, true, false).await;

        let missing = tool
            .execute(
                json!({
                    "name": "no-holdouts",
                    "description": "Run the release checks.",
                    "instructions": "Run `cargo test --workspace`.\n"
                }),
                ctx.clone(),
            )
            .await
            .unwrap_err();
        match missing {
            ToolError::InvalidArguments(msg) => {
                assert!(
                    msg.contains("at least one holdout_case is required"),
                    "{msg}"
                );
            }
            other => panic!("expected InvalidArguments, got {other:?}"),
        }

        let empty = tool
            .execute(
                json!({
                    "name": "no-holdouts",
                    "description": "Run the release checks.",
                    "instructions": "Run `cargo test --workspace`.\n",
                    "holdout_cases": []
                }),
                ctx,
            )
            .await
            .unwrap_err();
        match empty {
            ToolError::InvalidArguments(msg) => {
                assert!(
                    msg.contains("at least one holdout_case is required"),
                    "{msg}"
                );
            }
            other => panic!("expected InvalidArguments, got {other:?}"),
        }

        assert!(
            !ws.path()
                .join(".vikram/skills/no-holdouts/SKILL.md")
                .exists()
        );
        let files = memory.memfs.list_files().await.unwrap();
        assert!(!files.iter().any(|f| f.starts_with("skills/")));

        memory.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn skill_compile_propagates_workspace_lease_denial() {
        let ws = TempDir::new().unwrap();
        let memory_dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open(memory_dir.path()).await.unwrap();
        let tool = SkillCompileTool {
            memory: memory.clone(),
        };
        let ro_ctx = make_ctx(&ws, false, false).await;

        let denied = tool
            .execute(
                json!({
                    "name": "lease-denied",
                    "description": "Run demo checks.",
                    "instructions": "Run `cargo test -p demo`.\n",
                    "holdout_cases": [{
                        "id": "case-1",
                        "input": "echo 'cargo test -p demo'",
                        "expected_contains": "cargo test -p demo"
                    }]
                }),
                ro_ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::CapabilityDenied(_)));
        assert!(
            !ws.path()
                .join(".vikram/skills/lease-denied/SKILL.md")
                .exists()
        );

        memory.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn skill_compile_user_scope_requires_approval() {
        let ws = TempDir::new().unwrap();
        let memory_dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open(memory_dir.path()).await.unwrap();
        let tool = SkillCompileTool {
            memory: memory.clone(),
        };
        let ctx = make_ctx(&ws, false, false).await;

        let err = tool
            .execute(
                json!({
                    "name": "user-approval",
                    "description": "Personal demo checks.",
                    "instructions": "Run `cargo test -p demo`.\n",
                    "scope": "user",
                    "holdout_cases": [{
                        "id": "case-1",
                        "input": "echo 'cargo test -p demo'",
                        "expected_contains": "cargo test -p demo"
                    }]
                }),
                ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ApprovalRequired { .. }));
        assert!(
            !ws.path()
                .join(".vikram/skills/user-approval/SKILL.md")
                .exists()
        );

        memory.shutdown().await.unwrap();
    }
}
