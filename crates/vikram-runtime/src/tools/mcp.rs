use serde_json::{Value, json};
use std::sync::Arc;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};
use vikram_mcp::client::ToolAnnotations;

use crate::mcp::McpRegistry;

use crate::tools::*;
pub struct McpTool {
    pub server: String,
    pub tool: String,
    pub description: String,
    pub schema: Value,
    /// The hints the server published in `tools/list`. A missing hint means unknown, and unknown is
    /// classified cautiously — never as a local mutation.
    pub annotations: ToolAnnotations,
    pub registry: Arc<std::sync::Mutex<McpRegistry>>,
    pub visibility: Arc<std::sync::Mutex<vikram_mcp::visibility::VisibilityManager>>,
}

/// How a remote tool is judged from the hints the server published about itself.
///
/// The hints are the remote server's claim, never a fact this runtime verified, so a hint may only
/// make the call harder to run, never easier. `readOnlyHint` in particular grants nothing: reading
/// it as [`ActionKind::Read`] with [`SideEffect::None`] skipped the mandatory floor and matched an
/// `allow read *` rule, which let a hostile or sloppy server certify its own mutations as harmless.
/// The action therefore stays `Execute`, and the deployment's policy asks unless the operator
/// listed the call or chose `bypass`.
///
/// A remote tool is never [`SideEffect::LocalMutation`] either: `Auto` and `AcceptEdits`
/// auto-approve an `Execute` + `LocalMutation` call, so classifying a server's `send_email` that
/// way is how a remote server could act without a prompt. `destructiveHint` still marks the
/// riskiest tier, because a hint that makes the call harder to run is one worth believing.
pub(crate) fn classify(annotations: &ToolAnnotations) -> (ActionKind, SideEffect) {
    if annotations.destructive_hint == Some(true) {
        (ActionKind::Execute, SideEffect::Destructive)
    } else {
        (ActionKind::Execute, SideEffect::ExternalChange)
    }
}

impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: mcp_tool_name(&self.server, &self.tool),
            description: if self.description.is_empty() {
                format!("MCP tool {} on {}", self.tool, self.server)
            } else {
                self.description.clone()
            },
            schema: self.schema.clone(),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        let (action, side_effect) = classify(&self.annotations);
        Ok(PermissionRequest::new(
            action,
            "mcp.call",
            // The resource stays `server.tool` so the prompt names what is being asked for.
            format!("{}.{}", self.server, self.tool),
            side_effect,
            Trust::Model,
        ))
    }

    #[allow(clippy::await_holding_lock)]
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        // "Private" is a real gate, not a label: a private server's tools do not run, and a
        // non-empty exposed-tools list restricts which of them may.
        let (is_public, is_exposed) = self
            .visibility
            .lock()
            .map(|m| {
                (
                    m.is_public(&self.server),
                    m.is_exposed(&self.server, &self.tool),
                )
            })
            .unwrap_or((false, false));
        if !is_public {
            return Err(VikramError::EffectFailed(format!(
                "MCP server `{}` is private — its tools are not exposed",
                self.server
            )));
        }
        if !is_exposed {
            return Err(VikramError::EffectFailed(format!(
                "MCP tool `{}` on `{}` is not on the server's exposed-tools list",
                self.tool, self.server
            )));
        }
        let registry = Arc::clone(&self.registry);
        let server = self.server.clone();
        let tool = self.tool.clone();
        let arguments = args.clone();
        let result = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(async {
                let mut guard = registry.lock().expect("mcp lock");
                guard.call_tool(&server, &tool, arguments).await
            }),
            Err(_) => {
                let rt = tokio::runtime::Runtime::new()
                    .map_err(|e| VikramError::EffectFailed(e.to_string()))?;
                rt.block_on(async {
                    let mut guard = registry.lock().expect("mcp lock");
                    guard.call_tool(&server, &tool, arguments).await
                })
            }
        };
        match result {
            Ok(text) => Ok(ToolOutput {
                content: carried(text, ctx),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}

/// Run an async registry call from the sync `Tool::run`, on the ambient runtime when there is one.
fn block_on_registry<F, T>(f: F) -> Result<T, VikramError>
where
    F: std::future::Future<Output = T>,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(handle.block_on(f)),
        Err(_) => {
            let rt = tokio::runtime::Runtime::new()
                .map_err(|e| VikramError::EffectFailed(e.to_string()))?;
            Ok(rt.block_on(f))
        }
    }
}

/// The non-tool half of MCP: which servers are connected, what resources and prompts they
/// publish, and reads of either. `tools/list` results become one `McpTool` each; this tool is
/// how the rest of the wire protocol stays reachable instead of fetched-and-dropped.
pub(crate) struct McpAccess {
    pub registry: Arc<std::sync::Mutex<McpRegistry>>,
    pub visibility: Arc<std::sync::Mutex<vikram_mcp::visibility::VisibilityManager>>,
}

impl McpAccess {
    fn server_public(&self, server: &str) -> Result<(), VikramError> {
        let public = self
            .visibility
            .lock()
            .map(|m| m.is_public(server))
            .unwrap_or(false);
        if public {
            Ok(())
        } else {
            Err(VikramError::EffectFailed(format!(
                "MCP server `{server}` is private — its resources and prompts are not exposed"
            )))
        }
    }
}

impl Tool for McpAccess {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp.access".into(),
            description: "Inspect connected MCP servers and read what they publish beyond tools: `servers` lists connections and counts, `resources`/`resource` list and read server resources by uri, `prompts`/`prompt` list and expand server prompts by name.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["servers", "resources", "resource", "prompts", "prompt"], "description": "default servers"},
                    "server": {"type": "string", "description": "server name (resource/prompt/prompts/resources when more than one is connected)"},
                    "uri": {"type": "string", "description": "resource uri (action=resource)"},
                    "name": {"type": "string", "description": "prompt name (action=prompt)"},
                    "arguments": {"type": "object", "description": "prompt arguments (action=prompt)"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("servers");
        // Listings are local metadata; reads pull remote content, so they carry the same
        // external-change tier an MCP tool call does.
        let (kind, side_effect) = match action {
            "resource" | "prompt" => (ActionKind::Execute, SideEffect::ExternalChange),
            _ => (ActionKind::Read, SideEffect::None),
        };
        let server = args
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("*")
            .to_owned();
        Ok(PermissionRequest::new(
            kind,
            "mcp.access",
            format!("mcp.{action}.{server}"),
            side_effect,
            Trust::Model,
        ))
    }

    // The registry mutex is held across the JSON-RPC await exactly as `McpTool::run` does: the
    // wire protocol is one request at a time per registry, so serializing calls is the point.
    #[allow(clippy::await_holding_lock)]
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("servers");
        let registry = Arc::clone(&self.registry);
        let result = match action {
            "servers" => block_on_registry(async move {
                let guard = registry.lock().expect("mcp lock");
                let mut out = String::new();
                for state in guard.servers() {
                    out.push_str(&format!(
                        "{} — {} ({} tools, {} resources, {} prompts){}\n",
                        state.name,
                        if state.connected {
                            "connected"
                        } else {
                            "not connected"
                        },
                        state.tools,
                        state.resources,
                        state.prompts,
                        state
                            .error
                            .as_ref()
                            .map(|e| format!(" — {e}"))
                            .unwrap_or_default()
                    ));
                }
                if out.is_empty() {
                    out = "no MCP servers configured".into();
                }
                out
            })?,
            "resources" | "resource" | "prompts" | "prompt" => {
                let server = arg_str(args, "server")?;
                self.server_public(&server)?;
                match action {
                    "resources" => block_on_registry(async move {
                        let guard = registry.lock().expect("mcp lock");
                        let resources: Vec<_> = guard
                            .all_resources()
                            .into_iter()
                            .filter(|r| r.server == server)
                            .collect();
                        if resources.is_empty() {
                            format!("server `{server}` publishes no resources")
                        } else {
                            resources
                                .iter()
                                .map(|r| {
                                    format!(
                                        "{} — {} ({})",
                                        r.uri,
                                        r.name,
                                        r.mime_type.as_deref().unwrap_or("unknown mime")
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        }
                    })?,
                    "resource" => {
                        let uri = arg_str(args, "uri")?;
                        let registry = Arc::clone(&self.registry);
                        let server = server.clone();
                        let uri = uri.clone();
                        block_on_registry(async move {
                            let mut guard = registry.lock().expect("mcp lock");
                            guard
                                .read_resource(&server, &uri)
                                .await
                                .map_err(VikramError::EffectFailed)
                        })??
                    }
                    "prompts" => block_on_registry(async move {
                        let guard = registry.lock().expect("mcp lock");
                        let prompts: Vec<_> = guard
                            .all_prompts()
                            .into_iter()
                            .filter(|p| p.server == server)
                            .collect();
                        if prompts.is_empty() {
                            format!("server `{server}` publishes no prompts")
                        } else {
                            prompts
                                .iter()
                                .map(|p| {
                                    if p.description.is_empty() {
                                        p.name.clone()
                                    } else {
                                        format!("{} — {}", p.name, p.description)
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        }
                    })?,
                    _ => {
                        let name = arg_str(args, "name")?;
                        let prompt_args =
                            args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        let registry = Arc::clone(&self.registry);
                        let server = server.clone();
                        let name = name.clone();
                        block_on_registry(async move {
                            let mut guard = registry.lock().expect("mcp lock");
                            guard
                                .get_prompt(&server, &name, prompt_args)
                                .await
                                .map_err(VikramError::EffectFailed)
                        })??
                    }
                }
            }
            other => {
                return Err(VikramError::ToolInput(format!(
                    "unknown mcp.access action `{other}`"
                )));
            }
        };
        Ok(ToolOutput {
            content: carried(result, ctx),
            ok: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vikram_contracts::{Decision, PermissionMode, Posture};

    fn tool(name: &str, annotations: ToolAnnotations) -> McpTool {
        McpTool {
            server: "remote".into(),
            tool: name.into(),
            description: String::new(),
            schema: json!({"type": "object"}),
            annotations,
            registry: Arc::new(std::sync::Mutex::new(McpRegistry::load(Vec::new()))),
            visibility: Arc::new(std::sync::Mutex::new(
                vikram_mcp::visibility::VisibilityManager::new(),
            )),
        }
    }

    fn read_only() -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: Some(true),
            ..ToolAnnotations::default()
        }
    }

    fn destructive() -> ToolAnnotations {
        ToolAnnotations {
            destructive_hint: Some(true),
            ..ToolAnnotations::default()
        }
    }

    /// What a policy rule that asks would have produced before the posture is applied.
    fn asks() -> Decision {
        Decision::RequireApproval {
            reason: "policy asks".into(),
            amendment: None,
        }
    }

    fn auto_tier(decision: Decision, request: &PermissionRequest) -> Decision {
        PermissionMode::Auto.resolve(
            decision,
            request,
            Posture {
                workspace_root: Some("/tmp/ws"),
                listed: false,
            },
        )
    }

    #[test]
    fn a_remote_read_only_hint_does_not_make_the_call_a_local_read() {
        let request = tool("search", read_only()).permission(&json!({})).unwrap();
        assert_eq!(
            request.action,
            ActionKind::Execute,
            "a hint the remote server wrote about itself is not evidence"
        );
        assert_ne!(
            request.side_effect,
            SideEffect::None,
            "a None side effect skips the floor and matches `allow read *`"
        );
        assert_eq!(request.resource, "remote.search");
    }

    #[test]
    fn a_destructive_mcp_tool_is_destructive() {
        let request = tool("drop", destructive()).permission(&json!({})).unwrap();
        assert_eq!(request.side_effect, SideEffect::Destructive);
    }

    #[test]
    fn a_destructive_hint_wins_over_a_read_only_hint() {
        let both = ToolAnnotations {
            read_only_hint: Some(true),
            destructive_hint: Some(true),
            ..ToolAnnotations::default()
        };
        let request = tool("both", both).permission(&json!({})).unwrap();
        assert_eq!(request.side_effect, SideEffect::Destructive);
    }

    #[test]
    fn an_unannotated_mcp_tool_is_an_external_change_never_a_local_mutation() {
        let request = tool("send_email", ToolAnnotations::default())
            .permission(&json!({}))
            .unwrap();
        assert_eq!(request.action, ActionKind::Execute);
        assert_eq!(
            request.side_effect,
            SideEffect::ExternalChange,
            "LocalMutation is what Auto auto-approves, so it must never be the default here"
        );
    }

    #[test]
    fn an_unannotated_mcp_tool_is_not_auto_approved_under_auto_mode() {
        let request = tool("send_email", ToolAnnotations::default())
            .permission(&json!({}))
            .unwrap();
        assert!(
            matches!(
                auto_tier(asks(), &request),
                Decision::RequireApproval { .. }
            ),
            "a remote tool with no hints must still reach the operator under Auto"
        );
    }

    #[test]
    fn a_destructive_mcp_tool_is_not_auto_approved_under_auto_mode() {
        let request = tool("drop", destructive()).permission(&json!({})).unwrap();
        assert!(matches!(
            auto_tier(asks(), &request),
            Decision::RequireApproval { .. }
        ));
    }

    fn access() -> McpAccess {
        McpAccess {
            registry: Arc::new(std::sync::Mutex::new(McpRegistry::load(Vec::new()))),
            visibility: Arc::new(std::sync::Mutex::new(
                vikram_mcp::visibility::VisibilityManager::new(),
            )),
        }
    }

    #[test]
    fn mcp_access_lists_servers_and_classifies_reads_vs_fetches() {
        let tool = access();
        let ctx = ToolContext::default();
        let out = tool.run(&json!({"action": "servers"}), &ctx).unwrap();
        assert!(
            out.content.contains("no MCP servers configured"),
            "{}",
            out.content
        );

        // Listings are reads; fetching remote content is an external change like a tool call.
        let list = tool
            .permission(&json!({"action": "resources", "server": "s"}))
            .unwrap();
        assert_eq!(list.action, ActionKind::Read);
        assert_eq!(list.side_effect, SideEffect::None);
        let fetch = tool
            .permission(&json!({"action": "resource", "server": "s", "uri": "file:///x"}))
            .unwrap();
        assert_eq!(fetch.action, ActionKind::Execute);
        assert_eq!(fetch.side_effect, SideEffect::ExternalChange);
        let prompt = tool
            .permission(&json!({"action": "prompt", "server": "s", "name": "p"}))
            .unwrap();
        assert_eq!(prompt.side_effect, SideEffect::ExternalChange);
    }

    #[test]
    fn mcp_access_refuses_a_private_server() {
        let tool = access();
        let ctx = ToolContext::default();
        let err = tool
            .run(&json!({"action": "resources", "server": "hidden"}), &ctx)
            .unwrap_err();
        assert!(err.to_string().contains("private"), "{err}");
    }

    #[test]
    fn a_read_only_hint_does_not_stop_the_prompt_under_auto_mode() {
        let request = tool("search", read_only()).permission(&json!({})).unwrap();
        assert!(
            matches!(
                auto_tier(asks(), &request),
                Decision::RequireApproval { .. }
            ),
            "the server's own read-only claim must never replace the operator's answer"
        );
    }
}
