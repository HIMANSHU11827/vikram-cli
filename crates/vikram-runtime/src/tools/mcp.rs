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
        let result = block_on_registry(ctx, async move {
            let mut lease = RegistryLease::acquire(registry).await;
            lease.as_mut().call_tool(&server, &tool, arguments).await
        })?;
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

fn call_gate(registry: &Arc<std::sync::Mutex<McpRegistry>>) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<usize, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let key = Arc::as_ptr(registry) as usize;
    let map = GATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = guard.get(&key).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(key, Arc::downgrade(&gate));
    gate
}

/// Leases `McpRegistry` across an async call without holding `std::sync::Mutex` across `.await`:
/// an async `OwnedMutexGuard` serializes concurrent callers per registry, while the registry is
/// briefly `take()`n and restored in `Drop::drop` before `_permit` is released.
struct RegistryLease {
    target: Arc<std::sync::Mutex<McpRegistry>>,
    taken: Option<McpRegistry>,
    _permit: tokio::sync::OwnedMutexGuard<()>,
}

impl RegistryLease {
    async fn acquire(target: Arc<std::sync::Mutex<McpRegistry>>) -> Self {
        let gate = call_gate(&target);
        let _permit = gate.lock_owned().await;
        let taken = {
            let mut guard = target.lock().unwrap_or_else(|e| e.into_inner());
            guard.take_for_call()
        };
        Self {
            target,
            taken: Some(taken),
            _permit,
        }
    }

    fn as_mut(&mut self) -> &mut McpRegistry {
        self.taken.as_mut().expect("leased registry present")
    }
}

impl Drop for RegistryLease {
    fn drop(&mut self) {
        if let Some(registry) = self.taken.take() {
            let mut guard = self.target.lock().unwrap_or_else(|e| e.into_inner());
            *guard = registry;
        }
    }
}

fn fallback_runtime() -> Result<&'static tokio::runtime::Runtime, VikramError> {
    static FALLBACK_RT: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    let rt = FALLBACK_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    });
    rt.as_ref()
        .map_err(|e| VikramError::EffectFailed(e.clone()))
}

/// Run an async registry call from the sync `Tool::run`, preferring the runtime's executor or the
/// ambient Tokio handle and falling back to one lazily-created shared runtime instead of building
/// a fresh runtime per call.
fn block_on_registry<F, T>(ctx: &ToolContext, f: F) -> Result<T, VikramError>
where
    F: std::future::Future<Output = T>,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return match handle.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => {
                Ok(tokio::task::block_in_place(|| handle.block_on(f)))
            }
            _ => Ok(handle.block_on(f)),
        };
    }
    if let Some(runtime) = ctx.runtime.as_ref() {
        return Ok(runtime.executor.block_on(f));
    }
    Ok(fallback_runtime()?.block_on(f))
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

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("servers");
        let result = match action {
            "servers" => {
                let guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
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
            }
            "resources" | "resource" | "prompts" | "prompt" => {
                let server = arg_str(args, "server")?;
                self.server_public(&server)?;
                match action {
                    "resources" => {
                        let registry = Arc::clone(&self.registry);
                        let server = server.clone();
                        block_on_registry(ctx, async move {
                            let mut lease = RegistryLease::acquire(registry).await;
                            let resources: Vec<_> = lease
                                .as_mut()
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
                        })?
                    }
                    "resource" => {
                        let uri = arg_str(args, "uri")?;
                        let registry = Arc::clone(&self.registry);
                        let server = server.clone();
                        let uri = uri.clone();
                        block_on_registry(ctx, async move {
                            let mut lease = RegistryLease::acquire(registry).await;
                            lease
                                .as_mut()
                                .read_resource(&server, &uri)
                                .await
                                .map_err(VikramError::EffectFailed)
                        })??
                    }
                    "prompts" => {
                        let registry = Arc::clone(&self.registry);
                        let server = server.clone();
                        block_on_registry(ctx, async move {
                            let mut lease = RegistryLease::acquire(registry).await;
                            let prompts: Vec<_> = lease
                                .as_mut()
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
                        })?
                    }
                    _ => {
                        let name = arg_str(args, "name")?;
                        let prompt_args =
                            args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        let registry = Arc::clone(&self.registry);
                        let server = server.clone();
                        let name = name.clone();
                        block_on_registry(ctx, async move {
                            let mut lease = RegistryLease::acquire(registry).await;
                            lease
                                .as_mut()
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

    #[test]
    fn mcp_tool_run_restores_registry_without_holding_lock_across_await() {
        let spec = crate::mcp::ServerSpec {
            name: "remote".into(),
            command: "/nonexistent-mcp-binary".into(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            timeout_secs: None,
        };
        let registry = Arc::new(std::sync::Mutex::new(McpRegistry::load(vec![spec])));
        let visibility = Arc::new(std::sync::Mutex::new(
            vikram_mcp::visibility::VisibilityManager::new(),
        ));
        visibility.lock().unwrap().register("remote".into());
        let t = McpTool {
            server: "remote".into(),
            tool: "ping".into(),
            description: String::new(),
            schema: json!({"type": "object"}),
            annotations: ToolAnnotations::default(),
            registry: Arc::clone(&registry),
            visibility,
        };

        let out = t.run(&json!({}), &ToolContext::default()).unwrap();
        assert!(!out.ok, "unconnected server returns ok=false");
        assert_eq!(
            registry.lock().unwrap().configured_count(),
            1,
            "registry must be restored after async tool call completes"
        );
    }

    /// While a call holds the registry out for its `.await`, readers of the
    /// shared mutex (metrics, `mcp.access servers`) must still see the
    /// configured servers — `take_for_call` leaves the metadata snapshot
    /// behind instead of an empty registry.
    #[tokio::test]
    async fn a_held_lease_keeps_server_metadata_visible_to_readers() {
        let spec = crate::mcp::ServerSpec {
            name: "remote".into(),
            command: "/nonexistent-mcp-binary".into(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            timeout_secs: None,
        };
        let registry = Arc::new(std::sync::Mutex::new(McpRegistry::load(vec![spec])));
        let lease = RegistryLease::acquire(Arc::clone(&registry)).await;
        {
            let guard = registry.lock().unwrap();
            assert_eq!(
                guard.servers().len(),
                1,
                "server states survive the call window"
            );
            assert_eq!(guard.configured_count(), 1);
            assert_eq!(guard.connected_count(), 0);
        }
        drop(lease);
        assert_eq!(registry.lock().unwrap().configured_count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_registry_releases_std_mutex_during_await_and_serializes_callers() {
        let spec = crate::mcp::ServerSpec {
            name: "remote".into(),
            command: "/nonexistent-mcp-binary".into(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            timeout_secs: None,
        };
        let registry = Arc::new(std::sync::Mutex::new(McpRegistry::load(vec![spec])));
        let reg_a = Arc::clone(&registry);
        let reg_b = Arc::clone(&registry);

        let a = tokio::spawn(async move {
            let mut lease = RegistryLease::acquire(Arc::clone(&reg_a)).await;
            assert!(
                reg_a.try_lock().is_ok(),
                "std::sync::Mutex must not be held across .await"
            );
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            lease.as_mut().configured_count()
        });

        let b = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let mut lease = RegistryLease::acquire(reg_b).await;
            lease.as_mut().configured_count()
        });

        assert_eq!(a.await.unwrap(), 1);
        assert_eq!(
            b.await.unwrap(),
            1,
            "second serialized caller must observe the restored registry, not an empty one"
        );
        assert_eq!(registry.lock().unwrap().configured_count(), 1);
    }
}
