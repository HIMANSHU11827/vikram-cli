//! Workspace-scoped tool trait, effect classification, registry, and built-in tools.

use crate::locks::{FileStampTracker, PathLockTable};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{CapabilityLease, KernelError, KernelStore};

use crate::provider::ToolSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffectClass {
    PureRead,
    IdempotentDryRun,
    Mutating,
}

impl ToolEffectClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PureRead => "pure_read",
            Self::IdempotentDryRun => "idempotent_dry_run",
            Self::Mutating => "mutating",
        }
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    NotFound(String),

    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),

    #[error("capability denied: {0}")]
    CapabilityDenied(String),

    #[error("approval required: {preview}")]
    ApprovalRequired { preview: String },

    #[error("tool execution failed: {0}")]
    ExecutionFailed(String),

    #[error("tool cancelled")]
    Cancelled,

    #[error("kernel error: {0}")]
    Kernel(#[from] KernelError),

    #[error("tool timed out after {limit_ms}ms: {context}")]
    Timeout { context: String, limit_ms: u64 },

    #[error("tool output exceeded {limit_bytes} bytes: {context}")]
    OutputLimit { context: String, limit_bytes: usize },

    #[error("sandbox unavailable: {reason}")]
    SandboxUnavailable { reason: String },
}

impl ToolError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::CapabilityDenied(_) => "capability_denied",
            Self::ApprovalRequired { .. } => "approval_required",
            Self::ExecutionFailed(_) => "execution_failed",
            Self::Cancelled => "cancelled",
            Self::Kernel(_) => "kernel",
            Self::Timeout { .. } => "timeout",
            Self::OutputLimit { .. } => "output_limit",
            Self::SandboxUnavailable { .. } => "sandbox_unavailable",
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub session_id: String,
    pub step_seq: u64,
    pub workspace_root: PathBuf,
    pub cancel: CancellationToken,
    pub store: KernelStore,
    pub locks: Arc<PathLockTable>,
    pub stamps: Arc<FileStampTracker>,
    pub lease: CapabilityLease,
    pub pre_approved: bool,
}

/// Scoped per-session store of `AllowSession` approvals, keyed by exact action
/// ([`crate::permissions::action_key`]) plus legacy whole-tool rules loaded from the store.
#[derive(Clone, Default, Debug)]
pub struct SessionApprovals {
    /// Exact-action keys ([`crate::permissions::action_key`]) approved for this session.
    approved_actions: Arc<tokio::sync::RwLock<HashSet<String>>>,
    /// Legacy whole-tool rules (`{"tool": …}` tuples hydrated from the store). They answer the
    /// posture's ordinary asks but never lift the destructive floor.
    approved_tools: Arc<tokio::sync::RwLock<HashSet<String>>>,
}

impl SessionApprovals {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this exact action was answered for the session.
    pub async fn is_action_approved(&self, action: &str) -> bool {
        let guard = self.approved_actions.read().await;
        guard.contains(action)
    }

    /// Whether a whole-tool rule covers this tool (legacy tuples only).
    pub async fn is_tool_approved(&self, tool: &str) -> bool {
        let guard = self.approved_tools.read().await;
        guard.contains(tool)
    }

    /// Records a session answer for one exact action.
    pub async fn approve_action(&self, action: impl Into<String>) {
        let mut guard = self.approved_actions.write().await;
        guard.insert(action.into());
    }

    /// Records a legacy whole-tool rule loaded from the store.
    pub async fn approve_tool(&self, tool: impl Into<String>) {
        let mut guard = self.approved_tools.write().await;
        guard.insert(tool.into());
    }

    pub async fn list_session_tools(&self) -> Vec<String> {
        let actions = self.approved_actions.read().await;
        let tools = self.approved_tools.read().await;
        actions.iter().chain(tools.iter()).cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
    #[serde(default)]
    pub edited_paths: Vec<PathBuf>,
    #[serde(default)]
    pub verified_pass: bool,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            edited_paths: Vec::new(),
            verified_pass: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            edited_paths: Vec::new(),
            verified_pass: false,
        }
    }

    pub fn with_edited_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.edited_paths = paths;
        self
    }

    pub fn with_verified_pass(mut self, verified_pass: bool) -> Self {
        self.verified_pass = verified_pass;
        self
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn input_schema(&self) -> serde_json::Value;
    fn effect_class(&self, input: &serde_json::Value) -> ToolEffectClass;
    fn conflict_key(&self, input: &serde_json::Value) -> Option<String>;

    fn is_shell(&self) -> bool {
        false
    }

    fn max_inline_chars(&self) -> usize {
        16_384
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError>;
}

#[derive(Default)]
struct RegistryState {
    core_order: Vec<String>,
    core: HashMap<String, Arc<dyn Tool>>,
    deferred_order: Vec<String>,
    deferred: HashMap<String, Arc<dyn Tool>>,
    active_deferred: Vec<String>,
    active_deferred_set: HashSet<String>,
}

/// Workspace-scoped tool registry separating always-present `core` tools from
/// `deferred` tools promoted in append-only order via `tools.search`.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    state: Arc<RwLock<RegistryState>>,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("ToolRegistry")
            .field("core_tools", &guard.core_order)
            .field("deferred_tools", &guard.deferred_order)
            .field("active_deferred", &guard.active_deferred)
            .finish()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry pre-populated with `tools.search` and `lcm.expand` as core tools.
    pub fn with_builtins() -> Self {
        let registry = Self::new();
        registry.register_builtins();
        registry
    }

    /// Registers the built-in `tools.search` and `lcm.expand` core tools.
    pub fn register_builtins(&self) {
        self.register_core(Arc::new(ToolsSearchTool::new(Arc::downgrade(&self.state))));
        self.register_core(Arc::new(LcmExpandTool));
    }

    pub fn register_core(&self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_owned();
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !guard.core.contains_key(&name) {
            guard.core_order.push(name.clone());
        }
        guard.core.insert(name, tool);
    }

    pub fn register_deferred(&self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_owned();
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !guard.deferred.contains_key(&name) {
            guard.deferred_order.push(name.clone());
        }
        guard.deferred.insert(name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .core
            .get(name)
            .cloned()
            .or_else(|| guard.deferred.get(name).cloned())
    }

    /// Returns only the core tool specifications in deterministic registration order.
    pub fn core_tool_specs(&self) -> Vec<ToolSpec> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .core_order
            .iter()
            .filter_map(|name| guard.core.get(name))
            .map(|tool| spec_for(tool.as_ref()))
            .collect()
    }

    /// Returns core specs followed by promoted deferred specs in append-only order.
    pub fn active_tool_specs(&self) -> Vec<ToolSpec> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut specs = Vec::with_capacity(guard.core_order.len() + guard.active_deferred.len());
        for name in &guard.core_order {
            if let Some(tool) = guard.core.get(name) {
                specs.push(spec_for(tool.as_ref()));
            }
        }
        for name in &guard.active_deferred {
            if let Some(tool) = guard.deferred.get(name) {
                specs.push(spec_for(tool.as_ref()));
            }
        }
        specs
    }

    /// Searches deferred tools by case-insensitive substring and promotes matches
    /// into `active_deferred` in append-only order so earlier schemas stay stable.
    pub fn search_and_activate(&self, query: &str, limit: usize) -> Vec<ToolSpec> {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        search_and_activate_locked(&mut guard, query, limit)
    }
}

fn spec_for(tool: &dyn Tool) -> ToolSpec {
    ToolSpec {
        name: tool.name().to_owned(),
        description: tool.description().to_owned(),
        input_schema: tool.input_schema(),
    }
}

fn search_and_activate_locked(
    guard: &mut RegistryState,
    query: &str,
    limit: usize,
) -> Vec<ToolSpec> {
    let needle = query.trim().to_ascii_lowercase();
    let max = limit.max(1);

    let mut matched_names = Vec::new();
    for name in &guard.deferred_order {
        if let Some(tool) = guard.deferred.get(name) {
            let matches = needle.is_empty()
                || tool.name().to_ascii_lowercase().contains(&needle)
                || tool.description().to_ascii_lowercase().contains(&needle);
            if matches {
                matched_names.push(name.clone());
                if matched_names.len() >= max {
                    break;
                }
            }
        }
    }

    let mut specs = Vec::with_capacity(matched_names.len());
    for name in matched_names {
        if guard.active_deferred_set.insert(name.clone()) {
            guard.active_deferred.push(name.clone());
        }
        if let Some(tool) = guard.deferred.get(&name) {
            specs.push(spec_for(tool.as_ref()));
        }
    }
    specs
}

/// Built-in `tools.search` tool that discovers deferred tools and promotes them
/// into the active schema in append-only order.
pub struct ToolsSearchTool {
    state: Weak<RwLock<RegistryState>>,
}

impl ToolsSearchTool {
    fn new(state: Weak<RwLock<RegistryState>>) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Tool for ToolsSearchTool {
    fn name(&self) -> &str {
        "tools.search"
    }

    fn description(&self) -> &str {
        "Search deferred workspace tools by keyword and activate matching tool schemas."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Keyword to match against tool names and descriptions" },
                "limit": { "type": "integer", "minimum": 1, "default": 5 }
            },
            "required": ["query"]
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
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let query = input.get("query").and_then(|v| v.as_str()).ok_or_else(|| {
            ToolError::InvalidArguments("missing string field `query`".to_owned())
        })?;
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(5);

        let Some(state) = self.state.upgrade() else {
            return Err(ToolError::ExecutionFailed(
                "tool registry has been dropped".to_owned(),
            ));
        };

        let specs = {
            let mut guard = state.write().unwrap_or_else(|e| e.into_inner());
            search_and_activate_locked(&mut guard, query, limit)
        };

        let body = serde_json::to_string_pretty(&specs)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(ToolOutput::ok(body))
    }
}

/// Built-in `lcm.expand` tool reading `LcmNodeRecord` and its `cas://` raw artifact
/// from `KernelStore` so compacted transcript spans remain 100% recoverable.
#[derive(Debug, Default, Clone, Copy)]
pub struct LcmExpandTool;

#[async_trait]
impl Tool for LcmExpandTool {
    fn name(&self) -> &str {
        "lcm.expand"
    }

    fn description(&self) -> &str {
        "Expand an LCM summary node by node_id to recover the exact folded messages from CAS storage."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "node_id": { "type": "string", "description": "LCM node identifier to expand" },
                "include_children": { "type": "boolean", "default": false }
            },
            "required": ["node_id"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    fn max_inline_chars(&self) -> usize {
        262_144
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let node_id = input
            .get("node_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `node_id`".to_owned())
            })?;
        let include_children = input
            .get("include_children")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let Some(node) = ctx.store.get_lcm_node(node_id).await? else {
            return Ok(ToolOutput::error(format!("lcm node `{node_id}` not found")));
        };

        let Some(raw_bytes) = ctx.store.get_artifact(&node.raw_artifact_uri).await? else {
            return Ok(ToolOutput::error(format!(
                "artifact `{}` for lcm node `{node_id}` not found",
                node.raw_artifact_uri
            )));
        };

        let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
        if !include_children || node.child_ids.is_empty() {
            return Ok(ToolOutput::ok(raw_text));
        }

        let mut sections = vec![format!(
            "=== node {} (depth={}, uri={}) ===\n{}",
            node.node_id, node.depth, node.raw_artifact_uri, raw_text
        )];
        let mut visited: HashSet<String> = HashSet::from([node.node_id.clone()]);
        let mut queue: std::collections::VecDeque<String> = node.child_ids.into_iter().collect();

        while let Some(child_id) = queue.pop_front() {
            if !visited.insert(child_id.clone()) {
                continue;
            }
            if let Some(child) = ctx.store.get_lcm_node(&child_id).await? {
                if let Some(bytes) = ctx.store.get_artifact(&child.raw_artifact_uri).await? {
                    sections.push(format!(
                        "=== child {} (depth={}, uri={}) ===\n{}",
                        child.node_id,
                        child.depth,
                        child.raw_artifact_uri,
                        String::from_utf8_lossy(&bytes)
                    ));
                }
                for next_child in child.child_ids {
                    queue.push_back(next_child);
                }
            }
        }

        Ok(ToolOutput::ok(sections.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_returns_a_stable_id_for_every_variant() {
        let cases = [
            (ToolError::NotFound("missing".to_owned()), "not_found"),
            (
                ToolError::InvalidArguments("bad input".to_owned()),
                "invalid_arguments",
            ),
            (
                ToolError::CapabilityDenied("denied".to_owned()),
                "capability_denied",
            ),
            (
                ToolError::ApprovalRequired {
                    preview: "preview".to_owned(),
                },
                "approval_required",
            ),
            (
                ToolError::ExecutionFailed("failed".to_owned()),
                "execution_failed",
            ),
            (ToolError::Cancelled, "cancelled"),
            (ToolError::Kernel(KernelError::StoreClosed), "kernel"),
            (
                ToolError::Timeout {
                    context: "shell.run".to_owned(),
                    limit_ms: 1_000,
                },
                "timeout",
            ),
            (
                ToolError::OutputLimit {
                    context: "shell.run".to_owned(),
                    limit_bytes: 1024,
                },
                "output_limit",
            ),
            (
                ToolError::SandboxUnavailable {
                    reason: "bubblewrap missing".to_owned(),
                },
                "sandbox_unavailable",
            ),
        ];

        for (error, expected_kind) in cases {
            assert_eq!(error.kind(), expected_kind);
        }
    }

    #[test]
    fn only_timeout_is_retryable() {
        let cases = [
            ToolError::NotFound("missing".to_owned()),
            ToolError::InvalidArguments("bad input".to_owned()),
            ToolError::CapabilityDenied("denied".to_owned()),
            ToolError::ApprovalRequired {
                preview: "preview".to_owned(),
            },
            ToolError::ExecutionFailed("failed".to_owned()),
            ToolError::Cancelled,
            ToolError::Kernel(KernelError::StoreClosed),
            ToolError::Timeout {
                context: "shell.run".to_owned(),
                limit_ms: 1_000,
            },
            ToolError::OutputLimit {
                context: "shell.run".to_owned(),
                limit_bytes: 1024,
            },
            ToolError::SandboxUnavailable {
                reason: "bubblewrap missing".to_owned(),
            },
        ];

        for error in cases {
            let expected = matches!(error, ToolError::Timeout { .. });
            assert_eq!(error.is_retryable(), expected);
        }
    }

    #[test]
    fn new_variants_have_structured_display_strings() {
        assert_eq!(
            ToolError::Timeout {
                context: "shell.run".to_owned(),
                limit_ms: 1_000,
            }
            .to_string(),
            "tool timed out after 1000ms: shell.run"
        );
        assert_eq!(
            ToolError::OutputLimit {
                context: "shell.run".to_owned(),
                limit_bytes: 1024,
            }
            .to_string(),
            "tool output exceeded 1024 bytes: shell.run"
        );
        assert_eq!(
            ToolError::SandboxUnavailable {
                reason: "bubblewrap missing".to_owned(),
            }
            .to_string(),
            "sandbox unavailable: bubblewrap missing"
        );
    }
}
