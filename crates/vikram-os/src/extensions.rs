//! Skills auto-discovery (`SKILL.md`), progressive-disclosure `skills.*` tools,
//! and fail-closed Ed25519-verified Wasm plugin loader.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};
use vikram_loop::{ChatMessage, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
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
#[derive(Debug, Clone)]
pub struct SkillsListTool {
    pub skills: Vec<SkillSummary>,
}

#[async_trait]
impl Tool for SkillsListTool {
    fn name(&self) -> &str {
        "skills.list"
    }

    fn description(&self) -> &str {
        "List discovered SKILL.md skill summaries (name, description, trigger globs)."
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
        let items: Vec<Value> = self
            .skills
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "description": s.description,
                    "globs": s.globs,
                    "path": s.path.display().to_string(),
                })
            })
            .collect();
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_owned()),
        ))
    }
}

/// Agent tool reading the full body of a discovered `SKILL.md` (`skills.read`).
#[derive(Debug, Clone)]
pub struct SkillsReadTool {
    pub skills: Vec<SkillSummary>,
}

#[async_trait]
impl Tool for SkillsReadTool {
    fn name(&self) -> &str {
        "skills.read"
    }

    fn description(&self) -> &str {
        "Load the full instructions for a discovered skill by `name`."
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
        let summary = self
            .skills
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| ToolError::NotFound(format!("unknown skill `{name}`")))?;
        let doc = SkillLoader::load_body(summary)
            .map_err(|err| ToolError::ExecutionFailed(format!("failed loading skill: {err}")))?;
        Ok(ToolOutput::ok(doc.body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
}
