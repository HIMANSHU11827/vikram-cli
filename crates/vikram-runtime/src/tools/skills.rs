use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::SkillRegistry;

use crate::tools::*;

/// The registry the prompt advertises: persona-aware and cached on the runtime, so
/// `skill.load` resolves exactly the names the catalogue listed — builtins and persona
/// skills included. Without a live runtime there is no persona; the shared roots, including
/// the compiled-in builtins, still apply.
fn registry(ctx: &ToolContext) -> std::sync::Arc<SkillRegistry> {
    if let Some(inner) = ctx.runtime.as_ref() {
        let persona = inner.active_persona_skills();
        return inner
            .skill_catalog(persona.as_ref().map(|(slug, kind)| (slug.as_str(), *kind)))
            .registry;
    }
    std::sync::Arc::new(SkillRegistry::for_workspace_and_persona(
        &ctx.workspace_root,
        &crate::config::vikram_home(),
        None,
    ))
}

pub(crate) struct SkillList;

impl Tool for SkillList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill.list".into(),
            description: "List installed skills — versioned procedures and know-how kept on \
                          disk — as name plus description. Check here before improvising a \
                          workflow the user may already have; `skill.load` pulls the full \
                          instructions in."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "skill.list",
            "skills",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let reg = registry(ctx);
        let skills: Vec<_> = reg.list().into_iter().filter(|s| s.enabled).collect();
        if skills.is_empty() {
            return Ok(ToolOutput {
                content: "no skills available".into(),
                ok: true,
            });
        }
        let body = skills
            .iter()
            .map(|s| format!("{}: {}", s.name, s.description))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

pub(crate) struct SkillLoad;

impl Tool for SkillLoad {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill.load".into(),
            description: "Load a skill's instructions by name — a versioned procedure, not a \
                          guess. Reach for one when the task matches a listed skill's description; \
                          when nothing fits, improvise rather than loading at random."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"}
                },
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "skill.load",
            name,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let reg = registry(ctx);
        match reg.load(&name) {
            Some(skill) if !skill.enabled => Ok(ToolOutput {
                content: format!("skill `{name}` is disabled"),
                ok: false,
            }),
            Some(skill) if !skill.trust.allows_activation() => Ok(ToolOutput {
                content: format!(
                    "skill `{name}` is untrusted ({}) and cannot be loaded",
                    skill.trust.label()
                ),
                ok: false,
            }),
            Some(skill) if !skill.loaded || skill.instructions.trim().is_empty() => {
                Ok(ToolOutput {
                    content: format!(
                        "skill `{name}` could not be loaded (invalid frontmatter or empty instructions)"
                    ),
                    ok: false,
                })
            }
            Some(skill) => {
                let tools = ctx.runtime.as_ref().map(|runtime| &runtime.tools);
                let admitted = admit_declared(tools, &skill.allowed_tools);
                let mut content = skill.instructions;
                if let Some(note) =
                    declared_tools_note(&skill.allowed_tools, &admitted, tools.is_some())
                {
                    if !content.ends_with('\n') {
                        content.push('\n');
                    }
                    content.push('\n');
                    content.push_str(&note);
                }
                Ok(ToolOutput { content, ok: true })
            }
            None => Ok(ToolOutput {
                content: format!("skill not found: {name}"),
                ok: false,
            }),
        }
    }
}

/// Admit the tools a skill declares into this session's catalogue.
///
/// A loaded skill is the one moment the host knows which tools are about to be needed, so a
/// declared tool whose family was deferred is promoted exactly the way `tools.search` promotes one:
/// through the registry's sticky set, which [`crate::tools::ToolRegistry::get`] writes. That widens
/// what the model is *told* exists and nothing else — every call still passes policy, so a skill
/// cannot grant a permission the operator never gave, and it cannot take one away either. A name
/// this build does not register is reported rather than invented.
fn admit_declared(tools: Option<&ToolRegistry>, declared: &[String]) -> Vec<String> {
    let Some(tools) = tools else {
        return Vec::new();
    };
    let mut admitted: Vec<String> = Vec::new();
    for name in declared.iter().map(|name| name.trim()) {
        if name.is_empty() || !tools.is_enabled(name) || admitted.iter().any(|seen| seen == name) {
            continue;
        }
        if tools.get(name).is_some() {
            admitted.push(name.to_string());
        }
    }
    admitted
}

/// What a `skill.load` result says about its `allowed-tools`, so the model knows what became
/// available instead of guessing. `None` when the skill declares nothing.
fn declared_tools_note(declared: &[String], admitted: &[String], live: bool) -> Option<String> {
    let declared: Vec<&str> = declared
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .collect();
    if declared.is_empty() {
        return None;
    }
    let missing: Vec<&str> = declared
        .iter()
        .copied()
        .filter(|name| !admitted.iter().any(|seen| seen == name))
        .collect();
    let mut note = String::from("Declared tools (`allowed-tools`):");
    if admitted.is_empty() {
        note.push_str(" none admitted");
    } else {
        note.push_str(&format!(
            " now available to this session — {}",
            admitted.join(", ")
        ));
    }
    if !missing.is_empty() {
        note.push_str(&format!(
            "; not available here — {}{}",
            missing.join(", "),
            if live {
                ""
            } else {
                " (no live session to admit them into)"
            }
        ));
    }
    Some(note)
}

pub(crate) struct SkillSearch;

impl Tool for SkillSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill.search".into(),
            description: "Search installed skills by name and description — use it when the list \
                          is long and you need the procedure for this task before writing one \
                          from scratch."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"}
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "skill.search",
            "skills",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let query = arg_str(args, "query")?;
        let reg = registry(ctx);
        let skills: Vec<_> = reg
            .search(&query)
            .into_iter()
            .filter(|s| s.enabled)
            .collect();
        if skills.is_empty() {
            return Ok(ToolOutput {
                content: "no matching skills".into(),
                ok: true,
            });
        }
        let body = skills
            .iter()
            .map(|s| format!("{}: {}", s.name, s.description))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

pub(crate) struct SkillRead;

impl Tool for SkillRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill.read".into(),
            description: "Read a file bundled inside a skill — references, templates — by name \
                          and relative path. Use it after `skill.load`, when the instructions \
                          point at a resource."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "path": {"type": "string"}
                },
                "required": ["name", "path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "skill.read",
            name,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let rel = arg_str(args, "path")?;
        let reg = registry(ctx);
        match reg.get(&name) {
            None => {
                return Ok(ToolOutput {
                    content: format!("skill not found: {name}"),
                    ok: false,
                });
            }
            Some(skill) if !skill.trust.allows_activation() => {
                return Ok(ToolOutput {
                    content: format!(
                        "skill `{name}` is untrusted ({}) and its resources cannot be read",
                        skill.trust.label()
                    ),
                    ok: false,
                });
            }
            Some(_) => {}
        }
        match reg.read_resource(&name, &rel) {
            Ok(content) => Ok(ToolOutput {
                content: carried(content, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Format the registered name for an MCP tool.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!("mcp.{server}.{tool}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::PermissionMode;

    /// A tool whose family is deferred by default, with a schema small enough that the request's
    /// own ceiling never decides the answer — the family gate has to be the thing that changes.
    struct DeferredProbe;

    impl Tool for DeferredProbe {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "media.probe".into(),
                description: "a deferred tool a skill declares it needs".into(),
                schema: json!({"type": "object", "properties": {}}),
            }
        }

        fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
            Ok(PermissionRequest::new(
                ActionKind::Read,
                "media.probe",
                "probe",
                SideEffect::None,
                Trust::Model,
            ))
        }

        fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
            Ok(ToolOutput {
                content: "probe".into(),
                ok: true,
            })
        }
    }

    fn probe_registry() -> ToolRegistry {
        let registry = ToolRegistry::new();
        registry.register(Box::new(DeferredProbe));
        registry
    }

    fn advertised(registry: &ToolRegistry, name: &str) -> bool {
        registry
            .specs_for_mode(PermissionMode::Ask)
            .iter()
            .any(|spec| spec.name == name)
    }

    #[test]
    fn a_loaded_skill_admits_its_declared_tools_into_the_catalogue() {
        let registry = probe_registry();
        assert!(
            !advertised(&registry, "media.probe"),
            "the family is deferred until something says it is needed"
        );

        let admitted = admit_declared(Some(&registry), &["media.probe".to_string()]);

        assert_eq!(admitted, vec!["media.probe".to_string()]);
        assert!(
            advertised(&registry, "media.probe"),
            "a tool the skill declared rides the next request"
        );
        assert_eq!(
            registry.all().len(),
            1,
            "admission changes the catalogue, never the set of tools that exist"
        );
    }

    #[test]
    fn admission_never_touches_the_disabled_list() {
        let registry = probe_registry();

        admit_declared(Some(&registry), &["media.probe".to_string()]);

        assert!(
            registry.is_enabled("media.probe"),
            "the operator's switches are theirs; a skill cannot flip one"
        );
    }

    #[test]
    fn a_shipped_tool_is_marked_available_by_its_declared_name() {
        let registry = ToolRegistry::with_builtins_ignoring_home();

        let admitted = admit_declared(Some(&registry), &["media.play".to_string()]);

        assert_eq!(admitted, vec!["media.play".to_string()]);
        assert!(
            registry.sticky_names().contains("media.play"),
            "the same promotion `tools.search` makes: sticky, so the next request carries it"
        );
    }

    #[test]
    fn an_unknown_declared_tool_is_reported_rather_than_admitted() {
        let registry = probe_registry();
        let declared = ["mcp.ghost.read".to_string()];

        let admitted = admit_declared(Some(&registry), &declared);

        assert!(admitted.is_empty());
        let note = declared_tools_note(&declared, &admitted, true).expect("a note names the gap");
        assert!(note.contains("mcp.ghost.read"), "{note}");
    }

    #[test]
    fn the_load_note_names_what_became_available() {
        let declared = ["fs.read".to_string(), "search.text".to_string()];
        let admitted = ["fs.read".to_string()];

        let note = declared_tools_note(&declared, &admitted, true).expect("note");

        assert!(note.contains("fs.read"), "{note}");
        assert!(
            note.contains("search.text"),
            "the unadmitted one is named: {note}"
        );
    }

    #[test]
    fn a_skill_without_a_declaration_adds_no_note() {
        assert!(declared_tools_note(&[], &[], true).is_none());
    }

    #[test]
    fn without_a_live_session_the_declaration_is_still_reported() {
        let declared = ["media.play".to_string()];
        let admitted = admit_declared(None, &declared);

        assert!(admitted.is_empty());
        let note = declared_tools_note(&declared, &admitted, false).expect("note");
        assert!(note.contains("media.play"), "{note}");
        assert!(note.contains("no live session"), "{note}");
    }
}
