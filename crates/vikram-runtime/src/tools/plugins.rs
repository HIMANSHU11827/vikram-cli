use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::PluginRegistry;

use crate::tools::*;

/// A callable a plugin declared in its own manifest, exposed to the model under `plugin.`.
///
/// The schema is built from the manifest rather than from anything the plugin prints at runtime,
/// so a plugin cannot widen what the model is told it can ask for after it was installed.
pub(crate) struct PluginToolCall {
    plugin: String,
    tool: crate::plugins::PluginTool,
}

impl PluginToolCall {
    pub(crate) fn new(plugin: impl Into<String>, tool: crate::plugins::PluginTool) -> Self {
        Self {
            plugin: plugin.into(),
            tool,
        }
    }

    pub(crate) fn tool_name(&self) -> String {
        format!("plugin.{}", self.tool.name)
    }
}

/// What approving a plugin call actually grants: the capabilities the manifest declared, the
/// callable being invoked, and the arguments it will receive. A plugin's permissions are its
/// consent surface — the operator should see them at the moment of decision, not discover them
/// in a manifest afterwards.
fn consent_preview(
    plugin_key: &str,
    callable: &str,
    args_text: &str,
    ctx: &ToolContext,
) -> Option<crate::types::ApprovalPreview> {
    let registry = PluginRegistry::for_workspace(&ctx.workspace_root);
    let plugin = registry.plugins().iter().find(|p| {
        p.id() == plugin_key
            || p.name == plugin_key
            || p.path.file_name().and_then(|n| n.to_str()) == Some(plugin_key)
    })?;
    let manifest = crate::plugins::PluginManifest::from_dir(&plugin.path).ok()?;
    let permissions = if manifest.permissions.is_empty() {
        "none declared".to_string()
    } else {
        manifest.permissions.join(", ")
    };
    let args: String = args_text.chars().take(500).collect();
    let truncated = if args_text.chars().count() > 500 {
        "\n… (arguments truncated)"
    } else {
        ""
    };
    Some(crate::types::ApprovalPreview::Body {
        title: format!("plugin `{plugin_key}` wants to run"),
        text: format!(
            "declared permissions: {permissions}\ncallable: {callable}\narguments: {args}{truncated}"
        ),
    })
}

impl Tool for PluginToolCall {
    fn spec(&self) -> ToolSpec {
        let mut properties = serde_json::Map::new();
        for (name, description) in &self.tool.params {
            properties.insert(
                name.clone(),
                json!({"type": "string", "description": description}),
            );
        }
        ToolSpec {
            name: self.tool_name(),
            description: self.tool.description.clone(),
            schema: json!({
                "type": "object",
                "properties": properties,
                "required": self.tool.required,
                "additionalProperties": false,
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "plugin.execute",
            self.tool_name(),
            SideEffect::ExternalChange,
            Trust::Model,
        ))
    }

    fn preview(
        &self,
        call: &vikram_contracts::ToolCall,
        ctx: &ToolContext,
    ) -> Option<crate::types::ApprovalPreview> {
        consent_preview(
            &self.plugin,
            &self.tool_name(),
            &call.arguments.to_string(),
            ctx,
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let registry = PluginRegistry::for_workspace(&ctx.workspace_root);
        // The args object travels as ONE argv token: splitting the serialized JSON on
        // whitespace would cut string values containing spaces in half.
        let payload = vec![serde_json::to_string(args).unwrap_or_else(|_| "{}".to_owned())];
        match registry.execute(&self.plugin, payload) {
            Ok(out) => Ok(ToolOutput {
                content: carried(out, ctx),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}
pub(crate) struct PluginExecute;

impl Tool for PluginExecute {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.execute".into(),
            description: "Execute a discovered plugin's entry point.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "plugin": {"type": "string"},
                    "args": {"type": "string", "description": "Arguments for the entry point, split shell-style: quote values containing spaces."}
                },
                "required": ["plugin"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "plugin.execute",
            plugin,
            SideEffect::ExternalChange,
            Trust::Model,
        ))
    }

    fn preview(
        &self,
        call: &vikram_contracts::ToolCall,
        ctx: &ToolContext,
    ) -> Option<crate::types::ApprovalPreview> {
        let plugin = call.arguments.get("plugin")?.as_str()?;
        let args = call
            .arguments
            .get("args")
            .and_then(Value::as_str)
            .unwrap_or("");
        consent_preview(plugin, "plugin.execute (entry point)", args, ctx)
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        let args_str = args.get("args").and_then(Value::as_str).unwrap_or("");
        let reg = PluginRegistry::for_workspace(&ctx.workspace_root);
        match reg.execute(&plugin, args_str) {
            Ok(out) => Ok(ToolOutput {
                content: carried(out, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginList;

impl Tool for PluginList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.list".into(),
            description: "List discovered plugins and their loaded status.".into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "plugin.list",
            "plugins",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let reg = PluginRegistry::for_workspace(&ctx.workspace_root);
        let plugins = reg.plugins();
        if plugins.is_empty() {
            return Ok(ToolOutput {
                content: "no plugins".into(),
                ok: true,
            });
        }
        let body = plugins
            .iter()
            .map(|p| {
                if p.installed {
                    format!("{} (loaded={})", p.name, p.loaded)
                } else {
                    format!(
                        "{} (loaded={}, not installed — cannot be executed)",
                        p.name, p.loaded
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

/// Shared entry point for the plugin lifecycle tools: the workspace view of the plugin set.
fn plugin_registry(ctx: &ToolContext) -> PluginRegistry {
    PluginRegistry::for_workspace(&ctx.workspace_root)
}

pub(crate) struct PluginInstall;

impl Tool for PluginInstall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.install".into(),
            description: "Install a plugin directory into the plugins directory.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "plugin.install",
            path,
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let (source, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        let registry = plugin_registry(ctx);
        match registry.install(&source) {
            Ok(id) => Ok(ToolOutput {
                content: format!(
                    "installed plugin `{id}` into {}",
                    registry.root().join(&id).display()
                ),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginUninstall;

impl Tool for PluginUninstall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.uninstall".into(),
            description: "Remove an installed plugin's directory.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "plugin": {"type": "string"}
                },
                "required": ["plugin"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "plugin.uninstall",
            plugin,
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        match plugin_registry(ctx).uninstall(&plugin) {
            Ok(()) => Ok(ToolOutput {
                content: format!("uninstalled plugin `{plugin}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginEnable;

impl Tool for PluginEnable {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.enable".into(),
            description: "Enable an installed plugin by rewriting its manifest.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "plugin": {"type": "string"}
                },
                "required": ["plugin"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "plugin.enable",
            plugin,
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        match plugin_registry(ctx).enable(&plugin) {
            Ok(()) => Ok(ToolOutput {
                content: format!("enabled plugin `{plugin}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginDisable;

impl Tool for PluginDisable {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.disable".into(),
            description: "Disable an installed plugin by rewriting its manifest.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "plugin": {"type": "string"}
                },
                "required": ["plugin"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "plugin.disable",
            plugin,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        match plugin_registry(ctx).disable(&plugin) {
            Ok(()) => Ok(ToolOutput {
                content: format!("disabled plugin `{plugin}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginValidate;

impl Tool for PluginValidate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.validate".into(),
            description: "Check a plugin directory's manifest without installing it.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "plugin.validate",
            path,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw = arg_str(args, "path")?;
        let (source, _) = canonical_resource(&ctx.workspace_root, &raw)?;
        match plugin_registry(ctx).validate(&source) {
            Ok(issues) if issues.is_empty() => Ok(ToolOutput {
                content: format!("{}: no problems found", source.display()),
                ok: true,
            }),
            Ok(issues) => Ok(ToolOutput {
                ok: !issues.iter().any(|i| i.starts_with("error:")),
                content: carried(issues.join("\n"), ctx),
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginInspect;

impl Tool for PluginInspect {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.inspect".into(),
            description: "Show an installed plugin's manifest summary.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "plugin": {"type": "string"}
                },
                "required": ["plugin"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "plugin.inspect",
            plugin,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let plugin = arg_str(args, "plugin")?;
        match plugin_registry(ctx).inspect(&plugin) {
            Ok(summary) => Ok(ToolOutput {
                content: carried(summary, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct PluginDeps;

impl Tool for PluginDeps {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "plugin.deps".into(),
            description: "Report installed plugins whose dependencies are missing or unsatisfied."
                .into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "plugin.deps",
            "plugins",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let problems = plugin_registry(ctx).resolve_dependencies();
        if problems.is_empty() {
            return Ok(ToolOutput {
                content: "all plugin dependencies are satisfied".into(),
                ok: true,
            });
        }
        let mut body = String::new();
        for (id, issues) in &problems {
            body.push_str(&format!("{id}:\n"));
            for issue in issues {
                body.push_str(&format!("  - {issue}\n"));
            }
        }
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ApprovalPreview;

    fn workspace_ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace_root: dir.to_path_buf(),
            ..ToolContext::default()
        }
    }

    fn write_plugin(dir: &std::path::Path) {
        let plugin = dir.join(".vikram/plugins/demo");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.json"),
            r#"{"name":"demo","version":"1.0.0","entry":"main.py","permissions":["process","network"]}"#,
        )
        .unwrap();
    }

    #[test]
    fn plugin_execute_preview_names_the_declared_permissions() {
        let dir = tempfile::tempdir().unwrap();
        write_plugin(dir.path());
        let ctx = workspace_ctx(dir.path());
        let call = vikram_contracts::ToolCall::new(
            "plugin.execute",
            json!({"plugin": "demo", "args": "--verbose"}),
        );
        let preview = PluginExecute
            .preview(&call, &ctx)
            .expect("a consent preview");
        match preview {
            ApprovalPreview::Body { title, text } => {
                assert!(title.contains("demo"), "{title}");
                assert!(text.contains("process"), "{text}");
                assert!(text.contains("network"), "{text}");
                assert!(text.contains("--verbose"), "{text}");
            }
            other => panic!("expected a body preview, got {other:?}"),
        }
    }

    #[test]
    fn a_plugin_the_workspace_does_not_know_shows_no_consent_preview() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = workspace_ctx(dir.path());
        let call = vikram_contracts::ToolCall::new("plugin.execute", json!({"plugin": "ghost"}));
        assert!(PluginExecute.preview(&call, &ctx).is_none());
    }
}
