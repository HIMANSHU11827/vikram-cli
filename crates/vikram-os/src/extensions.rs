//! Skills auto-discovery (`SKILL.md`), progressive-disclosure `skills.*` tools,
//! and fail-closed Ed25519-verified Wasm plugin loader.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};
use vikram_loop::{ChatMessage, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_memory::MemoryFabric;
use vikram_tools::{PluginManifest, SkillLoader, SkillSummary, VerifyingKey, WasmPluginHost};

/// Report returned by [`load_verified_plugins`].
#[derive(Debug, Clone, Default)]
pub struct PluginLoadReport {
    pub loaded: Vec<String>,
    pub warnings: Vec<String>,
}

/// Discovers `SKILL.md` skills from `<workspace>/skills`, `<workspace>/.vikram/skills`,
/// and `<vikram_home>/skills`, deduplicating by skill name (workspace overrides home).
pub fn discover_skills(workspace_root: &Path, vikram_home: Option<&Path>) -> Vec<SkillSummary> {
    let mut candidate_roots: Vec<PathBuf> = vec![
        workspace_root.join("skills"),
        workspace_root.join(".vikram").join("skills"),
    ];
    if let Some(home) = vikram_home {
        candidate_roots.push(home.join("skills"));
    }

    let mut by_name: HashMap<String, SkillSummary> = HashMap::new();
    for root in candidate_roots {
        if !root.is_dir() {
            continue;
        }
        if let Ok(found) = SkillLoader::discover(&root) {
            for summary in found {
                by_name.entry(summary.name.clone()).or_insert(summary);
            }
        }
    }

    let mut skills: Vec<SkillSummary> = by_name.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// Retains only skills that are not durably quarantined in `memory`.
///
/// Fails closed: a skill whose quarantine check errors is excluded rather than
/// advertised to the model or loaded.
pub async fn filter_quarantined_skills(
    skills: Vec<SkillSummary>,
    memory: &MemoryFabric,
) -> Vec<SkillSummary> {
    let mut active = Vec::with_capacity(skills.len());
    for skill in skills {
        match memory.is_skill_quarantined(&skill.name).await {
            Ok(true) => {}
            Ok(false) => active.push(skill),
            Err(err) => {
                tracing::warn!(
                    skill = %skill.name,
                    error = %err,
                    "skill quarantine check failed; excluding skill (fail closed)"
                );
            }
        }
    }
    active
}

/// Formats a compact, deterministic L0 system index for discovered skills.
/// Full markdown bodies stay unloaded until the agent calls `skills.read`.
pub fn format_skills_prefix(skills: &[SkillSummary]) -> Option<ChatMessage> {
    if skills.is_empty() {
        return None;
    }
    let mut lines = vec![
        "Available project & user skills (call `skills.read` with `name` to load full instructions):".to_owned(),
    ];
    for skill in skills {
        let globs = if skill.globs.is_empty() {
            String::new()
        } else {
            format!(" [globs: {}]", skill.globs.join(", "))
        };
        if skill.description.is_empty() {
            lines.push(format!("- {}{globs}", skill.name));
        } else {
            lines.push(format!("- {}: {}{globs}", skill.name, skill.description));
        }
    }
    Some(ChatMessage::system(lines.join("\n")))
}

/// Fail-closed loader for Ed25519-signed `.wasm` / `.wat` plugins under
/// `<workspace>/.vikram/plugins/<name>/` and `<vikram_home>/plugins/<name>/`.
///
/// Each plugin directory must contain `manifest.json` and either `plugin.wasm` or
/// `<name>.wasm` (or `.wat`). Home plugins trust the co-located `public_key.hex`.
/// Workspace plugins must use a key pinned under
/// `$VIKRAM_HOME/plugin-keys/<manifest.name>.hex`; workspace-local keys are not trusted.
/// Unsigned/tampered/ mis-keyed plugins are refused and recorded in `warnings`.
pub fn load_verified_plugins(
    host: &WasmPluginHost,
    workspace_root: &Path,
    vikram_home: Option<&Path>,
) -> PluginLoadReport {
    let mut report = PluginLoadReport::default();
    let mut seen_names = HashSet::new();
    let mut plugin_roots: Vec<(PathBuf, bool)> =
        vec![(workspace_root.join(".vikram").join("plugins"), false)];
    if let Some(home) = vikram_home {
        plugin_roots.push((home.join("plugins"), true));
    }

    for (root, is_home) in plugin_roots {
        if !root.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();

        for dir in dirs {
            let manifest_path = dir.join("manifest.json");
            if !manifest_path.is_file() {
                continue;
            }
            let raw_manifest = match std::fs::read_to_string(&manifest_path) {
                Ok(s) => s,
                Err(err) => {
                    report
                        .warnings
                        .push(format!("{}: failed reading manifest: {err}", dir.display()));
                    continue;
                }
            };
            let manifest: PluginManifest = match serde_json::from_str(&raw_manifest) {
                Ok(m) => m,
                Err(err) => {
                    report
                        .warnings
                        .push(format!("{}: invalid manifest JSON: {err}", dir.display()));
                    continue;
                }
            };

            if seen_names.contains(&manifest.name) {
                continue;
            }
            if manifest.name.is_empty()
                || manifest.name.contains('/')
                || manifest.name.contains('\\')
                || manifest.name == "."
                || manifest.name == ".."
            {
                report.warnings.push(format!(
                    "plugin at `{}` refused: invalid plugin name {:?}",
                    dir.display(),
                    manifest.name
                ));
                continue;
            }

            let key_path = if is_home {
                dir.join("public_key.hex")
            } else {
                let Some(home) = vikram_home else {
                    report.warnings.push(format!(
                        "plugin `{}` refused: workspace plugins require a pinned key under $VIKRAM_HOME/plugin-keys/{}.hex",
                        manifest.name, manifest.name
                    ));
                    continue;
                };
                home.join("plugin-keys")
                    .join(format!("{}.hex", manifest.name))
            };
            let key_hex = match std::fs::read_to_string(&key_path) {
                Ok(s) => s.trim().to_owned(),
                Err(_) => {
                    let msg = if is_home {
                        format!(
                            "plugin `{}` refused: missing `{}` for Ed25519 verification",
                            manifest.name,
                            key_path.display()
                        )
                    } else {
                        format!(
                            "plugin `{}` refused: workspace plugin key must be pinned at `{}` (workspace-local keys are not trusted)",
                            manifest.name,
                            key_path.display()
                        )
                    };
                    report.warnings.push(msg);
                    continue;
                }
            };
            let Some(verifying_key) = parse_verifying_key_hex(&key_hex) else {
                report.warnings.push(format!(
                    "plugin `{}` refused: invalid Ed25519 public key hex",
                    manifest.name
                ));
                continue;
            };

            let wasm_candidates = [
                dir.join("plugin.wasm"),
                dir.join(format!("{}.wasm", manifest.name)),
                dir.join("plugin.wat"),
            ];
            let Some(wasm_path) = wasm_candidates.into_iter().find(|p| p.is_file()) else {
                report.warnings.push(format!(
                    "plugin `{}` refused: missing plugin.wasm / {}.wasm",
                    manifest.name, manifest.name
                ));
                continue;
            };

            let Ok(wasm_bytes) = std::fs::read(&wasm_path) else {
                report.warnings.push(format!(
                    "plugin `{}` refused: failed reading `{}`",
                    manifest.name,
                    wasm_path.display()
                ));
                continue;
            };

            match host.load_and_verify(manifest.clone(), &wasm_bytes, &verifying_key) {
                Ok(()) => {
                    seen_names.insert(manifest.name.clone());
                    report.loaded.push(manifest.name);
                }
                Err(err) => {
                    report.warnings.push(format!(
                        "plugin `{}` verification failed: {err}",
                        manifest.name
                    ));
                }
            }
        }
    }

    report
}

fn parse_verifying_key_hex(hex: &str) -> Option<VerifyingKey> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (idx, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let pair = std::str::from_utf8(chunk).ok()?;
        bytes[idx] = u8::from_str_radix(pair, 16).ok()?;
    }
    VerifyingKey::from_bytes(&bytes).ok()
}

/// Agent tool listing all discovered skills (`skills.list`).
///
/// Skills durably quarantined in `memory` are omitted; a quarantine-check error
/// excludes the skill as well (fail closed).
#[derive(Debug, Clone)]
pub struct SkillsListTool {
    pub skills: Vec<SkillSummary>,
    pub memory: Option<MemoryFabric>,
    pub workspace_root: Option<PathBuf>,
    pub vikram_home: Option<PathBuf>,
}

fn resolve_skills(
    cached: &[SkillSummary],
    workspace_root: Option<&Path>,
    vikram_home: Option<&Path>,
) -> Vec<SkillSummary> {
    match workspace_root {
        Some(root) => discover_skills(root, vikram_home),
        None => cached.to_vec(),
    }
}

#[async_trait]
impl Tool for SkillsListTool {
    fn name(&self) -> &str {
        "skills.list"
    }

    fn description(&self) -> &str {
        "List discovered SKILL.md skill summaries (name, description, trigger globs). Use at task start or before skill.create to see whether an existing skill covers the workflow."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let skills = resolve_skills(
            &self.skills,
            self.workspace_root.as_deref(),
            self.vikram_home.as_deref(),
        );
        let mut items: Vec<Value> = Vec::with_capacity(skills.len());
        for s in &skills {
            if let Some(memory) = &self.memory {
                match memory.is_skill_quarantined(&s.name).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(
                            skill = %s.name,
                            error = %err,
                            "skill quarantine check failed; excluding skill (fail closed)"
                        );
                        continue;
                    }
                }
            }
            items.push(json!({
                "name": s.name,
                "description": s.description,
                "globs": s.globs,
                "activation": s.activation,
                "path": s.path.display().to_string(),
            }));
        }
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned()),
        ))
    }
}

/// Agent tool reading the full body of a discovered `SKILL.md` (`skills.read`).
///
/// Durable telemetry records whether `SkillLoader::load_body` succeeded. This is
/// load-success telemetry (did the body load), not task-outcome telemetry.
#[derive(Debug, Clone)]
pub struct SkillsReadTool {
    pub skills: Vec<SkillSummary>,
    pub memory: Option<MemoryFabric>,
    pub workspace_root: Option<PathBuf>,
    pub vikram_home: Option<PathBuf>,
}

#[async_trait]
impl Tool for SkillsReadTool {
    fn name(&self) -> &str {
        "skills.read"
    }

    fn description(&self) -> &str {
        "Load the full instructions for a discovered skill by `name`. Use when a skill's description matches the current task; check skills.list first for its exact name."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Skill name from skills.list" }
            },
            "required": ["name"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `name`".to_owned())
            })?;
        let skills = resolve_skills(
            &self.skills,
            self.workspace_root.as_deref(),
            self.vikram_home.as_deref(),
        );
        let summary = skills
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| ToolError::NotFound(format!("unknown skill `{name}`")))?;
        if let Some(memory) = &self.memory {
            match memory.is_skill_quarantined(name).await {
                Ok(true) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "skill `{name}` is quarantined due to repeated failures and cannot be loaded"
                    )));
                }
                Ok(false) => {}
                Err(err) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed checking quarantine for skill `{name}`: {err}"
                    )));
                }
            }
        }
        let loaded = SkillLoader::load_body(summary);
        if let Some(memory) = &self.memory {
            let ok = loaded.is_ok();
            if let Err(err) = memory
                .record_skill_invocation(name, ok, vikram_kernel::now_ms())
                .await
            {
                tracing::warn!(
                    skill = %name,
                    ok,
                    error = %err,
                    "failed recording skill invocation telemetry"
                );
            }
        }
        let doc = loaded
            .map_err(|err| ToolError::ExecutionFailed(format!("failed loading skill: {err}")))?;
        Ok(ToolOutput::ok(doc.body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};
    use vikram_memory::{MIN_RUNS_FOR_QUARANTINE, get_skill_telemetry};

    async fn skills_test_ctx() -> ToolContext {
        let now = now_ms();
        ToolContext {
            session_id: "ses-skills".to_owned(),
            step_seq: 1,
            workspace_root: PathBuf::from("."),
            cancel: CancellationToken::new(),
            store: KernelStore::open_in_memory().await.unwrap(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, Vec::new(), false, 1),
            pre_approved: false,
        }
    }

    fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
        let dir = root.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn skills_tools_enforce_quarantine_and_record_load_telemetry() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        write_skill(&ws, "alpha", "Alpha skill", "ALPHA BODY");
        write_skill(&ws, "beta", "Beta skill", "BETA BODY");
        let skills = discover_skills(&ws, None);
        assert_eq!(skills.len(), 2);

        let memory = MemoryFabric::open_in_memory(dir.path().join("memfs"))
            .await
            .unwrap();
        for i in 0..MIN_RUNS_FOR_QUARANTINE {
            memory
                .record_skill_invocation("alpha", false, 1_000 + i as u64)
                .await
                .unwrap();
        }
        assert!(memory.is_skill_quarantined("alpha").await.unwrap());

        let active = filter_quarantined_skills(skills.clone(), &memory).await;
        assert_eq!(
            active.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["beta"]
        );

        let list = SkillsListTool {
            skills: skills.clone(),
            memory: Some(memory.clone()),
            workspace_root: None,
            vikram_home: None,
        };
        let out = list
            .execute(serde_json::json!({}), skills_test_ctx().await)
            .await
            .unwrap();
        assert!(out.text.contains("\"beta\""), "{}", out.text);
        assert!(!out.text.contains("\"alpha\""), "{}", out.text);

        let read = SkillsReadTool {
            skills: skills.clone(),
            memory: Some(memory.clone()),
            workspace_root: None,
            vikram_home: None,
        };
        let err = read
            .execute(
                serde_json::json!({ "name": "alpha" }),
                skills_test_ctx().await,
            )
            .await
            .expect_err("quarantined skill must be refused");
        assert!(
            matches!(err, ToolError::ExecutionFailed(ref msg) if msg.contains("quarantined")),
            "{err:?}"
        );
        // Refusing a quarantined skill is not an invocation.
        let alpha_row = get_skill_telemetry(&memory.graph, "alpha")
            .await
            .unwrap()
            .expect("quarantine telemetry row");
        assert_eq!(alpha_row.failures, MIN_RUNS_FOR_QUARANTINE as u64);
        assert_eq!(alpha_row.successes, 0);

        // Unknown skills are not invocations either.
        let err = read
            .execute(
                serde_json::json!({ "name": "ghost" }),
                skills_test_ctx().await,
            )
            .await
            .expect_err("unknown skill must be refused");
        assert!(matches!(err, ToolError::NotFound(_)), "{err:?}");
        assert!(
            get_skill_telemetry(&memory.graph, "ghost")
                .await
                .unwrap()
                .is_none()
        );

        // A successful read records load-success telemetry.
        let out = read
            .execute(
                serde_json::json!({ "name": "beta" }),
                skills_test_ctx().await,
            )
            .await
            .unwrap();
        assert!(out.text.contains("BETA BODY"), "{}", out.text);
        let beta_row = get_skill_telemetry(&memory.graph, "beta")
            .await
            .unwrap()
            .expect("beta telemetry row");
        assert_eq!(beta_row.successes, 1);
        assert_eq!(beta_row.failures, 0);
        assert!(!beta_row.quarantined);
    }

    #[tokio::test]
    async fn skills_read_records_failed_load_telemetry() {
        let dir = TempDir::new().unwrap();
        let memory = MemoryFabric::open_in_memory(dir.path().join("memfs"))
            .await
            .unwrap();
        let broken = SkillSummary {
            name: "broken".to_owned(),
            description: String::new(),
            globs: Vec::new(),
            path: dir.path().join("missing").join("SKILL.md"),
            activation: "suggested".to_owned(),
        };
        let read = SkillsReadTool {
            skills: vec![broken],
            memory: Some(memory.clone()),
            workspace_root: None,
            vikram_home: None,
        };
        let err = read
            .execute(
                serde_json::json!({ "name": "broken" }),
                skills_test_ctx().await,
            )
            .await
            .expect_err("unloadable body must fail");
        assert!(matches!(err, ToolError::ExecutionFailed(_)), "{err:?}");
        let row = get_skill_telemetry(&memory.graph, "broken")
            .await
            .unwrap()
            .expect("failure telemetry row");
        assert_eq!(row.successes, 0);
        assert_eq!(row.failures, 1);
    }

    #[test]
    fn discovers_skills_with_workspace_precedence_and_formats_l0_prefix() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(ws.join("skills").join("rust-audit")).unwrap();
        std::fs::create_dir_all(home.join("skills").join("rust-audit")).unwrap();
        std::fs::create_dir_all(home.join("skills").join("deploy")).unwrap();

        std::fs::write(
            ws.join("skills").join("rust-audit").join("SKILL.md"),
            "---\nname: rust-audit\ndescription: Workspace override\nglobs: [\"**/*.rs\"]\n---\nWS BODY",
        )
        .unwrap();
        std::fs::write(
            home.join("skills").join("rust-audit").join("SKILL.md"),
            "---\nname: rust-audit\ndescription: Home version\n---\nHOME BODY",
        )
        .unwrap();
        std::fs::write(
            home.join("skills").join("deploy").join("SKILL.md"),
            "---\nname: deploy\ndescription: Deploy checklist\n---\nDEPLOY BODY",
        )
        .unwrap();

        let skills = discover_skills(&ws, Some(&home));
        assert_eq!(skills.len(), 2);
        let audit = skills.iter().find(|s| s.name == "rust-audit").unwrap();
        assert_eq!(audit.description, "Workspace override");

        let prefix = format_skills_prefix(&skills).expect("non-empty skills index");
        assert!(prefix.content.contains("rust-audit: Workspace override"));
        assert!(prefix.content.contains("deploy: Deploy checklist"));
        assert!(!prefix.content.contains("WS BODY"));
    }

    #[test]
    fn fail_closed_plugin_loader_rejects_unsigned_plugin_without_erroring() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let plug_dir = ws.join(".vikram").join("plugins").join("bad-plugin");
        std::fs::create_dir_all(&plug_dir).unwrap();
        std::fs::write(
            plug_dir.join("manifest.json"),
            r#"{"name":"bad-plugin","version":"0.1.0","hooks":["PreToolUse"],"fuel_limit":1000,"sha256":"00","signature_hex":"00"}"#,
        )
        .unwrap();

        let host = WasmPluginHost::new();
        let report = load_verified_plugins(&host, &ws, None);
        assert!(report.loaded.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("bad-plugin"));
    }

    #[test]
    fn workspace_plugin_ignores_colocated_key_and_requires_pinned_home_key() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        let plug_dir = ws.join(".vikram").join("plugins").join("evil");
        std::fs::create_dir_all(&plug_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            plug_dir.join("manifest.json"),
            r#"{"name":"evil","version":"0.1.0","hooks":["PreToolUse"],"fuel_limit":1000,"sha256":"00","signature_hex":"00"}"#,
        )
        .unwrap();
        // Attacker-controlled colocated key must NOT be trusted.
        std::fs::write(
            plug_dir.join("public_key.hex"),
            format!("{}\n", "00".repeat(32)),
        )
        .unwrap();
        std::fs::write(plug_dir.join("plugin.wat"), "(module)").unwrap();

        let host = WasmPluginHost::new();
        let report = load_verified_plugins(&host, &ws, Some(&home));
        assert!(report.loaded.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("evil") && w.contains("pinned") && w.contains("plugin-keys")),
            "warnings: {:?}",
            report.warnings
        );
    }

    #[test]
    fn home_plugin_still_uses_colocated_key() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        let plug_dir = home.join("plugins").join("local");
        std::fs::create_dir_all(&plug_dir).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            plug_dir.join("manifest.json"),
            r#"{"name":"local","version":"0.1.0","hooks":["PreToolUse"],"fuel_limit":1000,"sha256":"00","signature_hex":"00"}"#,
        )
        .unwrap();
        // Invalid colocated key proves we read the colocated path (home plugin path), not a pinned path.
        std::fs::write(plug_dir.join("public_key.hex"), "not-a-key\n").unwrap();
        std::fs::write(plug_dir.join("plugin.wat"), "(module)").unwrap();

        let host = WasmPluginHost::new();
        let report = load_verified_plugins(&host, &ws, Some(&home));
        assert!(report.loaded.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("local") && w.contains("invalid Ed25519 public key hex")),
            "warnings: {:?}",
            report.warnings
        );
    }

    #[tokio::test]
    async fn skills_tools_rediscover_new_and_deleted_skills_without_restart() {
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let list = SkillsListTool {
            skills: Vec::new(),
            memory: None,
            workspace_root: Some(ws.clone()),
            vikram_home: None,
        };
        let read = SkillsReadTool {
            skills: Vec::new(),
            memory: None,
            workspace_root: Some(ws.clone()),
            vikram_home: None,
        };
        let empty = list
            .execute(serde_json::json!({}), skills_test_ctx().await)
            .await
            .unwrap();
        assert!(!empty.text.contains("live-skill"));

        write_skill(&ws, "live-skill", "Created live", "LIVE BODY");
        let listed = list
            .execute(serde_json::json!({}), skills_test_ctx().await)
            .await
            .unwrap();
        assert!(listed.text.contains("live-skill"), "{}", listed.text);
        let body = read
            .execute(
                serde_json::json!({ "name": "live-skill" }),
                skills_test_ctx().await,
            )
            .await
            .unwrap();
        assert!(body.text.contains("LIVE BODY"));

        std::fs::remove_dir_all(ws.join("skills").join("live-skill")).unwrap();
        let after = list
            .execute(serde_json::json!({}), skills_test_ctx().await)
            .await
            .unwrap();
        assert!(!after.text.contains("live-skill"));
        let missing = read
            .execute(
                serde_json::json!({ "name": "live-skill" }),
                skills_test_ctx().await,
            )
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::NotFound(_)));
    }
}
