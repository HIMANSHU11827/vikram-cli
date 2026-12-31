//! Workspace-scoped tool trait, effect classification, registry, and built-in tools.

use crate::approval_broker::PendingApprovalBroker;
use crate::locks::{FileStampTracker, PathLockTable};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{CapabilityLease, ImageAttachment, KernelError, KernelStore};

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

/// Where a registered tool comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Builtin,
    Plugin,
    Mcp,
    Skill,
}

impl ToolSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Plugin => "plugin",
            Self::Mcp => "mcp",
            Self::Skill => "skill",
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
    pending_approvals: PendingApprovalBroker,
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

    pub(crate) fn pending_approvals(&self) -> &PendingApprovalBroker {
        &self.pending_approvals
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
    /// Ephemeral image attachments the tool wants the model to see next step.
    /// Never serialized: image payloads are only valid for the active turn and
    /// must not bloat effect logs or persisted tool results.
    #[serde(default, skip)]
    pub images: Vec<ImageAttachment>,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            edited_paths: Vec::new(),
            verified_pass: false,
            images: Vec::new(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            edited_paths: Vec::new(),
            verified_pass: false,
            images: Vec::new(),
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

    pub fn with_images(mut self, images: Vec<ImageAttachment>) -> Self {
        self.images = images;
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

    /// Optional JSON schema the normalized text output must match when it is JSON.
    fn output_schema(&self) -> Option<serde_json::Value> {
        None
    }

    /// Conservative idempotency hint used by Code Mode scheduling.
    fn idempotent_hint(&self) -> bool {
        false
    }

    /// Validates arguments against the tool's input schema.
    fn validate_input(&self, input: &serde_json::Value) -> Result<(), String> {
        crate::schema::validate(&self.input_schema(), input)
    }

    /// Validates the tool output against the optional output schema.
    fn validate_output(&self, output: &ToolOutput) -> Result<(), String> {
        let Some(schema) = self.output_schema() else {
            return Ok(());
        };
        match serde_json::from_str::<serde_json::Value>(&output.text) {
            Ok(value) => crate::schema::validate(&schema, &value),
            Err(_) => Ok(()),
        }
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
    sources: HashMap<String, ToolSource>,
    hidden: HashSet<String>,
    direct: HashSet<String>,
    revision: u64,
}

/// One editable view handed to [`ToolRegistry::transform`].
///
/// Edits are applied in place on the registry's copy of the state and bump the
/// registry revision exactly once when the transform finishes.
pub struct ToolRegistryEdit<'a> {
    state: &'a mut RegistryState,
    changed: bool,
}

impl ToolRegistryEdit<'_> {
    pub fn add_core(&mut self, tool: Arc<dyn Tool>, source: ToolSource) {
        let name = tool.name().to_owned();
        if !self.state.core.contains_key(&name) {
            self.state.core_order.push(name.clone());
        }
        self.state.deferred.remove(&name);
        self.state.deferred_order.retain(|n| n != &name);
        self.state.sources.insert(name.clone(), source);
        self.state.core.insert(name, tool);
        self.changed = true;
    }

    pub fn add_deferred(&mut self, tool: Arc<dyn Tool>, source: ToolSource) {
        let name = tool.name().to_owned();
        if !self.state.deferred.contains_key(&name) {
            self.state.deferred_order.push(name.clone());
        }
        self.state.core.remove(&name);
        self.state.core_order.retain(|n| n != &name);
        self.state.sources.insert(name.clone(), source);
        self.state.deferred.insert(name, tool);
        self.changed = true;
    }

    pub fn update(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_owned();
        if self.state.core.contains_key(&name) {
            self.state.core.insert(name, tool);
        } else {
            self.state.deferred.insert(name, tool);
        }
        self.changed = true;
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let removed =
            self.state.core.remove(name).is_some() | self.state.deferred.remove(name).is_some();
        if removed {
            self.state.core_order.retain(|n| n != name);
            self.state.deferred_order.retain(|n| n != name);
            self.state.sources.remove(name);
            self.state.hidden.remove(name);
            self.state.direct.remove(name);
            self.state.active_deferred_set.remove(name);
            self.state.active_deferred.retain(|n| n != name);
            self.changed = true;
        }
        removed
    }

    /// Removes every tool registered with the given source tag.
    pub fn remove_source(&mut self, source: ToolSource) -> usize {
        let names: Vec<String> = self
            .state
            .sources
            .iter()
            .filter(|(_, s)| **s == source)
            .map(|(n, _)| n.clone())
            .collect();
        let mut removed = 0;
        for name in names {
            if self.remove(&name) {
                removed += 1;
            }
        }
        removed
    }

    /// Removes every tool whose name starts with `prefix`.
    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        let names: Vec<String> = self
            .state
            .core
            .keys()
            .chain(self.state.deferred.keys())
            .filter(|n| n.starts_with(prefix))
            .cloned()
            .collect();
        let mut removed = 0;
        for name in names {
            if self.remove(&name) {
                removed += 1;
            }
        }
        removed
    }

    /// Renames a registered tool, moving it to the end of its bucket.
    pub fn rename(&mut self, old: &str, new: &str) -> bool {
        let tool = self
            .state
            .core
            .remove(old)
            .or_else(|| self.state.deferred.remove(old));
        let Some(tool) = tool else {
            return false;
        };
        let was_core = self.state.core_order.iter().any(|n| n == old);
        self.state.core_order.retain(|n| n != old);
        self.state.deferred_order.retain(|n| n != old);
        let source = self
            .state
            .sources
            .remove(old)
            .unwrap_or(ToolSource::Builtin);
        let hidden = self.state.hidden.remove(old);
        let direct = self.state.direct.remove(old);

        let boxed = RenamedTool {
            inner: tool,
            name: new.to_owned(),
        };
        let tool: Arc<dyn Tool> = Arc::new(boxed);
        if was_core {
            if !self.state.core.contains_key(new) {
                self.state.core_order.push(new.to_owned());
            }
            self.state.core.insert(new.to_owned(), tool);
        } else {
            if !self.state.deferred.contains_key(new) {
                self.state.deferred_order.push(new.to_owned());
            }
            self.state.deferred.insert(new.to_owned(), tool);
        }
        self.state.sources.insert(new.to_owned(), source);
        if hidden {
            self.state.hidden.insert(new.to_owned());
        }
        if direct {
            self.state.direct.insert(new.to_owned());
        }
        self.changed = true;
        true
    }

    /// Rewrites every tool name under `prefix` to `new_prefix`.
    pub fn namespace(&mut self, prefix: &str, new_prefix: &str) -> usize {
        let names: Vec<String> = self
            .state
            .core
            .keys()
            .chain(self.state.deferred.keys())
            .filter(|n| n.starts_with(prefix))
            .cloned()
            .collect();
        let mut moved = 0;
        for name in names {
            let new_name = format!("{new_prefix}{}", &name[prefix.len()..]);
            if self.rename(&name, &new_name) {
                moved += 1;
            }
        }
        moved
    }

    pub fn set_source(&mut self, name: &str, source: ToolSource) -> bool {
        if !self.state.core.contains_key(name) && !self.state.deferred.contains_key(name) {
            return false;
        }
        self.state.sources.insert(name.to_owned(), source);
        self.changed = true;
        true
    }

    pub fn set_hidden(&mut self, name: &str, hidden: bool) {
        if hidden {
            self.state.hidden.insert(name.to_owned());
        } else {
            self.state.hidden.remove(name);
        }
        self.changed = true;
    }

    pub fn set_direct(&mut self, name: &str, direct: bool) {
        if direct {
            self.state.direct.insert(name.to_owned());
        } else {
            self.state.direct.remove(name);
        }
        self.changed = true;
    }
}

/// Wrapper returned by [`ToolRegistryEdit::rename`] so the registry can keep an
/// `Arc<dyn Tool>` under a new name.
struct RenamedTool {
    inner: Arc<dyn Tool>,
    name: String,
}

#[async_trait]
impl Tool for RenamedTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn input_schema(&self) -> serde_json::Value {
        self.inner.input_schema()
    }
    fn effect_class(&self, input: &serde_json::Value) -> ToolEffectClass {
        self.inner.effect_class(input)
    }
    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        self.inner.conflict_key(input)
    }
    fn is_shell(&self) -> bool {
        self.inner.is_shell()
    }
    fn max_inline_chars(&self) -> usize {
        self.inner.max_inline_chars()
    }
    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }
    fn idempotent_hint(&self) -> bool {
        self.inner.idempotent_hint()
    }
    fn validate_input(&self, input: &serde_json::Value) -> Result<(), String> {
        self.inner.validate_input(input)
    }
    fn validate_output(&self, output: &ToolOutput) -> Result<(), String> {
        self.inner.validate_output(output)
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        self.inner.execute(input, ctx).await
    }
}

/// Policy for one request snapshot.
#[derive(Debug, Clone, Default)]
pub struct ToolSnapshotPolicy {
    /// Tools the posture refuses outright are omitted from the snapshot.
    pub permissions: crate::permissions::PermissionPosture,
    /// Whether deferred tools activated through `tools.search` join the direct list.
    pub include_activated_deferred: bool,
}

impl ToolSnapshotPolicy {
    pub fn for_posture(permissions: crate::permissions::PermissionPosture) -> Self {
        Self {
            permissions,
            include_activated_deferred: false,
        }
    }
}

/// Per-request tool view: direct tool schemas sent to the provider and the
/// deferred tools reachable only through `code.execute` / `tools.search`.
#[derive(Debug, Clone, Default)]
pub struct ToolSnapshot {
    pub revision: u64,
    pub direct: Vec<ToolSpec>,
    pub deferred: Vec<ToolSpec>,
    pub hidden_count: usize,
    pub denied_count: usize,
}

impl ToolSnapshot {
    pub fn direct_specs(&self) -> &[ToolSpec] {
        &self.direct
    }

    pub fn deferred_specs(&self) -> &[ToolSpec] {
        &self.deferred
    }
}

/// Workspace-scoped tool registry separating `core` tools from named
/// `deferred` tools. Every registered tool is exposed on each request in
/// deterministic registration order; `tools.search` remains available for
/// schema lookup and discovery.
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

    /// Creates a registry pre-populated with built-in core tools.
    pub fn with_builtins() -> Self {
        let registry = Self::new();
        registry.register_builtins();
        registry
    }

    /// Creates a registry with read-only core tools only (search + LCM, no goal mutators).
    pub fn with_readonly_builtins() -> Self {
        let registry = Self::new();
        registry.register_core(Arc::new(ToolsSearchTool::new(Arc::downgrade(
            &registry.state,
        ))));
        registry.register_core(Arc::new(LcmExpandTool));
        registry.register_core(Arc::new(LcmDescribeTool));
        registry.register_core(Arc::new(LcmGrepTool));
        registry
    }

    /// Registers the built-in core tools: `tools.search`, `lcm.expand`, `lcm.describe`, `lcm.grep`,
    /// `goal.set`, `goal.update`.
    pub fn register_builtins(&self) {
        self.register_core(Arc::new(ToolsSearchTool::new(Arc::downgrade(&self.state))));
        self.register_core(Arc::new(LcmExpandTool));
        self.register_core(Arc::new(LcmDescribeTool));
        self.register_core(Arc::new(LcmGrepTool));
        self.register_core(Arc::new(crate::goal::GoalSetTool));
        self.register_core(Arc::new(crate::goal::GoalUpdateTool));
    }

    pub fn register_core(&self, tool: Arc<dyn Tool>) {
        self.register_core_with_source(tool, ToolSource::Builtin);
    }

    pub fn register_core_with_source(&self, tool: Arc<dyn Tool>, source: ToolSource) {
        let name = tool.name().to_owned();
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !guard.core.contains_key(&name) {
            guard.core_order.push(name.clone());
        }
        guard.sources.insert(name.clone(), source);
        guard.core.insert(name, tool);
        guard.revision += 1;
    }

    pub fn register_deferred(&self, tool: Arc<dyn Tool>) {
        self.register_deferred_with_source(tool, ToolSource::Builtin);
    }

    pub fn register_deferred_with_source(&self, tool: Arc<dyn Tool>, source: ToolSource) {
        let name = tool.name().to_owned();
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !guard.deferred.contains_key(&name) {
            guard.deferred_order.push(name.clone());
        }
        guard.sources.insert(name.clone(), source);
        guard.deferred.insert(name, tool);
        guard.revision += 1;
    }

    /// Current catalogue revision, bumped by every registration, removal, or transform.
    pub fn revision(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    /// Returns the source of a registered tool (or `None` if unknown).
    pub fn source_of(&self, name: &str) -> Option<ToolSource> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .sources
            .get(name)
            .copied()
    }

    /// Applies an atomic catalogue edit and bumps the revision once.
    pub fn transform<R>(&self, f: impl FnOnce(&mut ToolRegistryEdit<'_>) -> R) -> R {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let changed = {
            let mut edit = ToolRegistryEdit {
                state: &mut guard,
                changed: false,
            };
            let out = f(&mut edit);
            (out, edit.changed)
        };
        let (out, changed) = changed;
        if changed {
            guard.revision += 1;
        }
        out
    }

    /// Removes a tool by name.
    pub fn remove(&self, name: &str) -> bool {
        self.transform(|edit| edit.remove(name))
    }

    /// Lists registered `(name, source)` pairs in deterministic order.
    pub fn list_with_sources(&self) -> Vec<(String, ToolSource)> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .core_order
            .iter()
            .chain(guard.deferred_order.iter())
            .map(|name| {
                (
                    name.clone(),
                    guard
                        .sources
                        .get(name)
                        .copied()
                        .unwrap_or(ToolSource::Builtin),
                )
            })
            .collect()
    }

    /// Builds the per-request tool view: filters hidden and permission-denied
    /// tools, splits direct tools from deferred-only tools, keeping deterministic order.
    pub fn snapshot(&self, policy: &ToolSnapshotPolicy) -> ToolSnapshot {
        use crate::permissions::{PermissionRequest, Verdict, action_class_for_tool};
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut snapshot = ToolSnapshot {
            revision: guard.revision,
            ..ToolSnapshot::default()
        };
        let mut consider = |name: &str, tool: &Arc<dyn Tool>, bucket_is_core: bool| {
            if guard.hidden.contains(name) {
                snapshot.hidden_count += 1;
                return;
            }
            let class = action_class_for_tool(
                name,
                tool.is_shell(),
                tool.effect_class(&serde_json::json!({})),
            );
            let request = PermissionRequest::new(name.to_owned(), class);
            if matches!(policy.permissions.judge(&request), Verdict::Deny(_)) {
                snapshot.denied_count += 1;
                return;
            }
            let direct = bucket_is_core
                || guard.direct.contains(name)
                || (policy.include_activated_deferred && guard.active_deferred_set.contains(name));
            if direct {
                snapshot.direct.push(spec_for(tool.as_ref()));
            } else {
                snapshot.deferred.push(spec_for(tool.as_ref()));
            }
        };
        for name in &guard.core_order {
            if let Some(tool) = guard.core.get(name) {
                consider(name, tool, true);
            }
        }
        for name in &guard.deferred_order {
            if let Some(tool) = guard.deferred.get(name) {
                consider(name, tool, false);
            }
        }
        drop(consider);
        snapshot
    }

    /// Moves registered core tools into the deferred bucket without hiding them
    /// from `active_tool_specs()`; `core_tool_specs()` still reports only core.
    pub fn defer_core_tools(&self, names: &[&str]) -> usize {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let mut moved = 0usize;
        for &name in names {
            if let Some(tool) = guard.core.remove(name) {
                guard.core_order.retain(|n| n != name);
                if !guard.deferred.contains_key(name) {
                    guard.deferred_order.push(name.to_owned());
                }
                guard.deferred.insert(name.to_owned(), tool);
                moved += 1;
            }
        }
        if moved > 0 {
            guard.revision += 1;
        }
        moved
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .core
            .get(name)
            .cloned()
            .or_else(|| guard.deferred.get(name).cloned())
    }

    /// Returns every registered core and deferred tool with its registered name.
    pub fn named_tools(&self) -> Vec<(String, Arc<dyn Tool>)> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut tools = Vec::new();
        for name in guard.core_order.iter().chain(guard.deferred_order.iter()) {
            if let Some(tool) = guard.core.get(name).or_else(|| guard.deferred.get(name)) {
                tools.push((name.clone(), tool.clone()));
            }
        }
        tools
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

    /// Returns every registered tool spec: core tools first, then deferred
    /// tools in deterministic registration order.
    pub fn active_tool_specs(&self) -> Vec<ToolSpec> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut specs = Vec::with_capacity(guard.core_order.len() + guard.deferred_order.len());
        for name in &guard.core_order {
            if let Some(tool) = guard.core.get(name) {
                specs.push(spec_for(tool.as_ref()));
            }
        }
        for name in &guard.deferred_order {
            if let Some(tool) = guard.deferred.get(name) {
                specs.push(spec_for(tool.as_ref()));
            }
        }
        specs
    }

    /// Searches deferred tools by case-insensitive substring and records matches
    /// in `active_deferred` for introspection. All tools are already exposed by
    /// `active_tool_specs()`.
    pub fn search_and_activate(&self, query: &str, limit: usize) -> Vec<ToolSpec> {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        let out = search_and_activate_locked(&mut guard, query, limit);
        if !out.is_empty() {
            guard.revision += 1;
        }
        out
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
    let trimmed = query.trim().to_ascii_lowercase();
    let needle = trimmed
        .strip_suffix(".*")
        .or_else(|| trimmed.strip_suffix('*'))
        .unwrap_or(&trimmed);
    let max = limit.max(1);

    let tokens: Vec<&str> = needle
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|t| {
            t.trim()
                .strip_suffix(".*")
                .or_else(|| t.trim().strip_suffix('*'))
                .unwrap_or(t.trim())
        })
        .filter(|t| !t.is_empty())
        .collect();

    let mut scored: Vec<(usize, usize, String)> = Vec::new();
    for (idx, name) in guard.deferred_order.iter().enumerate() {
        if let Some(tool) = guard.deferred.get(name) {
            if tokens.is_empty() {
                scored.push((1, idx, name.clone()));
                if scored.len() >= max {
                    break;
                }
                continue;
            }
            let tool_name_lower = tool.name().to_ascii_lowercase();
            let desc_lower = tool.description().to_ascii_lowercase();
            let mut score = 0usize;
            if tool_name_lower.contains(needle)
                || desc_lower.contains(needle)
                || matches_category_alias(needle, &tool_name_lower)
            {
                score += 100;
            }
            for &tok in &tokens {
                if tool_name_lower.contains(tok) {
                    score += 3;
                } else if matches_category_alias(tok, &tool_name_lower) {
                    score += 2;
                } else if desc_lower.contains(tok) {
                    score += 1;
                }
            }
            if score > 0 {
                scored.push((score, idx, name.clone()));
            }
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let matched_names: Vec<String> = scored
        .into_iter()
        .take(max)
        .map(|(_, _, name)| name)
        .collect();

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

fn matches_category_alias(needle: &str, tool_name_lower: &str) -> bool {
    match needle {
        "skills" => tool_name_lower.starts_with("skill.") || tool_name_lower.starts_with("skills."),
        "bots" => {
            tool_name_lower.starts_with("bot.")
                || tool_name_lower.starts_with("subagent.")
                || tool_name_lower.starts_with("hive.")
        }
        "companion" => matches!(
            tool_name_lower,
            "draw"
                | "plan_steps"
                | "open"
                | "remember_commitment"
                | "update_commitment"
                | "show_list"
                | "pin_avatar"
                | "see_photo"
                | "snooze_reminder"
                | "list_commitments"
                | "start_focus"
                | "stop_focus"
                | "schedule_job"
                | "list_jobs"
                | "about_vikram"
                | "about_roamies"
                | "send_agent"
                | "stop_agent"
                | "agent_report"
                | "sync_memory"
                | "export_diagnostics"
        ),
        _ => false,
    }
}

/// Built-in `tools.search` tool that returns matching registered tool schemas.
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
        "Search registered tools by category or name prefix and return their schemas (e.g. browser, computer, git, process, code, lsp, db, ticket, media, cron, skills, bots, companion, mcp). All tools are already directly callable."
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
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX).min(64))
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
        "Expand an LCM summary node by node_id to recover the exact folded messages from CAS storage. Use when compacted history was folded and you need the original messages, not the summary."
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
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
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

        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let Some(node) = ctx.store.get_lcm_node(node_id).await? else {
            return Ok(ToolOutput::error(format!("lcm node `{node_id}` not found")));
        };
        if node.session_id != ctx.session_id {
            return Ok(ToolOutput::error(format!(
                "lcm node `{node_id}` not found for this session"
            )));
        }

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

        let max_chars = self.max_inline_chars();
        let root_chars = raw_text.chars().count();
        let mut total_chars = root_chars.min(max_chars);
        let mut truncated = root_chars > max_chars;
        let root_text: String = if truncated {
            raw_text.chars().take(max_chars).collect()
        } else {
            raw_text
        };
        let mut sections = vec![format!(
            "=== node {} (depth={}, uri={}) ===\n{}",
            node.node_id, node.depth, node.raw_artifact_uri, root_text
        )];
        let mut visited: HashSet<String> = HashSet::from([node.node_id.clone()]);
        let mut queue: std::collections::VecDeque<String> = node.child_ids.into_iter().collect();

        while let Some(child_id) = queue.pop_front() {
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if !visited.insert(child_id.clone()) {
                continue;
            }
            if sections.len() >= LCM_EXPAND_MAX_SECTIONS {
                truncated = true;
                break;
            }
            if total_chars >= max_chars {
                truncated = true;
                break;
            }
            if let Some(child) = ctx.store.get_lcm_node(&child_id).await? {
                if child.session_id != ctx.session_id {
                    continue;
                }
                if child.depth > LCM_EXPAND_MAX_DEPTH {
                    truncated = true;
                    continue;
                }
                if let Some(bytes) = ctx.store.get_artifact(&child.raw_artifact_uri).await? {
                    if total_chars >= max_chars {
                        truncated = true;
                        break;
                    }
                    let child_text = String::from_utf8_lossy(&bytes).into_owned();
                    let remaining = max_chars - total_chars;
                    let body: String = if child_text.chars().count() > remaining {
                        truncated = true;
                        child_text.chars().take(remaining).collect()
                    } else {
                        child_text
                    };
                    total_chars += body.chars().count();
                    sections.push(format!(
                        "=== child {} (depth={}, uri={}) ===\n{}",
                        child.node_id, child.depth, child.raw_artifact_uri, body
                    ));
                }
                for next_child in child.child_ids {
                    queue.push_back(next_child);
                }
            }
        }
        if truncated {
            sections.push("... truncated: expand size limit reached".to_owned());
        }

        Ok(ToolOutput::ok(sections.join("\n")))
    }
}

/// Built-in `lcm.describe` tool listing folded-session LCM nodes or describing one node.
#[derive(Debug, Default, Clone, Copy)]
pub struct LcmDescribeTool;

fn format_lcm_node(node: &vikram_kernel::LcmNodeRecord) -> String {
    let children = if node.child_ids.is_empty() {
        "-".to_owned()
    } else {
        node.child_ids.join(",")
    };
    let summary: String = node.summary.chars().take(240).collect();
    format!(
        "node_id={} depth={} tokens={} children=[{}] raw={} summary={}",
        node.node_id, node.depth, node.token_estimate, children, node.raw_artifact_uri, summary
    )
}

#[async_trait]
impl Tool for LcmDescribeTool {
    fn name(&self) -> &str {
        "lcm.describe"
    }

    fn description(&self) -> &str {
        "Describe folded context (LCM DAG) nodes for this session: node id, depth, token estimate, children, raw artifact URI, and summary. Use when a compacted summary references a node id or you need to know what was folded; pass `node_id` to inspect one node or omit it to list all folded nodes."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "node_id": { "type": "string", "description": "Optional LCM node identifier to describe" }
            }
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
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if let Some(node_id) = input.get("node_id").and_then(|v| v.as_str()) {
            let Some(node) = ctx.store.get_lcm_node(node_id).await? else {
                return Ok(ToolOutput::error(format!("lcm node `{node_id}` not found")));
            };
            if node.session_id != ctx.session_id {
                return Ok(ToolOutput::error(format!(
                    "lcm node `{node_id}` not found for this session"
                )));
            }
            return Ok(ToolOutput::ok(format_lcm_node(&node)));
        }
        let nodes = ctx.store.list_lcm_nodes(&ctx.session_id).await?;
        if nodes.is_empty() {
            return Ok(ToolOutput::ok("no folded context nodes for this session"));
        }
        let lines: Vec<String> = nodes.iter().map(format_lcm_node).collect();
        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Built-in `lcm.grep` tool searching folded LCM summaries and raw CAS artifacts.
#[derive(Debug, Default, Clone, Copy)]
pub struct LcmGrepTool;

const LCM_GREP_MAX_ARTIFACT_BYTES: usize = 2 * 1024 * 1024;
const LCM_GREP_SNIPPET_CHARS: usize = 240;
const LCM_GREP_SNIPPET_LEAD_CHARS: usize = 80;
const LCM_EXPAND_MAX_DEPTH: u32 = 32;
const LCM_EXPAND_MAX_SECTIONS: usize = 256;

fn lcm_grep_snippet(text: &str, needle_lower: &str) -> Option<String> {
    let flat = text.replace(['\r', '\n'], " ");
    let needle = needle_lower.to_lowercase();
    let lower = flat.to_lowercase();
    let idx = if lower.len() == flat.len() {
        lower.find(&needle)?
    } else {
        flat.to_ascii_lowercase().find(needle_lower)?
    };
    let start_char = flat[..idx]
        .chars()
        .count()
        .saturating_sub(LCM_GREP_SNIPPET_LEAD_CHARS);
    let snippet: String = flat
        .chars()
        .skip(start_char)
        .take(LCM_GREP_SNIPPET_CHARS)
        .collect();
    Some(snippet.trim().to_owned())
}

fn lcm_raw_message_texts(text: &str) -> Vec<String> {
    match serde_json::from_str::<Vec<crate::provider::ChatMessage>>(text) {
        Ok(messages) => messages
            .into_iter()
            .map(|message| {
                let role = match message.role {
                    crate::provider::Role::System => "system",
                    crate::provider::Role::User => "user",
                    crate::provider::Role::Assistant => "assistant",
                    crate::provider::Role::Tool => "tool",
                };
                let mut parts = vec![format!("{role}: {}", message.content)];
                for call in message.tool_calls {
                    parts.push(format!("{} {}", call.name, call.arguments));
                }
                parts.join("\n")
            })
            .collect(),
        Err(_) => vec![text.to_owned()],
    }
}

#[async_trait]
impl Tool for LcmGrepTool {
    fn name(&self) -> &str {
        "lcm.grep"
    }

    fn description(&self) -> &str {
        "Search folded context (LCM summaries and their raw CAS artifacts) for a case-insensitive substring in this session. Use to find which folded node contains earlier details before calling lcm.describe or lcm.expand."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Case-insensitive substring to search for" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
            },
            "required": ["pattern"]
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
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let pattern = input
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `pattern`".to_owned())
            })?;
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, 100) as usize)
            .unwrap_or(20);
        let needle = pattern.to_lowercase();
        let nodes = ctx.store.list_lcm_nodes(&ctx.session_id).await?;
        let mut hits: Vec<String> = Vec::new();
        let mut skipped_oversized = 0usize;
        'outer: for node in nodes {
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let mut sources: Vec<(String, Vec<String>)> = vec![(
                format!("summary:{}", node.node_id),
                vec![node.summary.clone()],
            )];
            match ctx.store.get_artifact(&node.raw_artifact_uri).await? {
                Some(bytes) if bytes.len() > LCM_GREP_MAX_ARTIFACT_BYTES => {
                    skipped_oversized += 1;
                }
                Some(bytes) => {
                    let raw_text = String::from_utf8_lossy(&bytes).into_owned();
                    sources.push((
                        format!("raw:{}", node.node_id),
                        lcm_raw_message_texts(&raw_text),
                    ));
                }
                None => {}
            }
            for (label, entries) in sources {
                for entry in entries {
                    if let Some(snippet) = lcm_grep_snippet(&entry, &needle) {
                        hits.push(format!("[{} depth={}] {}", label, node.depth, snippet));
                        if hits.len() >= limit {
                            break 'outer;
                        }
                    }
                }
            }
        }
        let oversized_note = if skipped_oversized > 0 {
            format!("\n({skipped_oversized} oversized artifact(s) skipped)")
        } else {
            String::new()
        };
        if hits.is_empty() {
            Ok(ToolOutput::ok(format!(
                "no folded context matches `{pattern}`{oversized_note}"
            )))
        } else {
            Ok(ToolOutput::ok(format!(
                "{}{oversized_note}",
                hits.join("\n")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;
    use crate::streaming_executor::StreamingToolExecutor;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::time::{sleep, timeout};
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{ApprovalDecision, EventBus, EventMsg, KernelStore};

    struct ApprovalProbeTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for ApprovalProbeTool {
        fn name(&self) -> &str {
            "probe.approval"
        }

        fn description(&self) -> &str {
            "Approval probe used by fingerprint broker tests"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" }
                }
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
            ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            if !ctx.pre_approved {
                let value = input
                    .get("value")
                    .and_then(|value| value.as_str())
                    .unwrap_or("default");
                return Err(ToolError::ApprovalRequired {
                    preview: format!("approve {value}"),
                });
            }
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::ok("approved"))
        }
    }

    struct GateHook {
        blocked_call_id: String,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl crate::policy::LoopHook for GateHook {
        async fn on_pre_tool_use(
            &self,
            _session_id: &str,
            call: &mut ToolCall,
        ) -> Result<crate::policy::HookDecision, crate::LoopError> {
            if call.id == self.blocked_call_id {
                self.gate.notified().await;
            }
            Ok(crate::policy::HookDecision::Continue)
        }
    }

    async fn next_approval_request(
        rx: &mut tokio::sync::broadcast::Receiver<vikram_kernel::Event>,
    ) -> (String, String) {
        loop {
            let event = rx.recv().await.expect("event bus open");
            if let EventMsg::ApprovalRequested {
                request_id,
                preview,
                ..
            } = event.msg
            {
                return (request_id, preview);
            }
        }
    }

    async fn approval_probe_executor(
        session_id: &str,
        parent_cancel: CancellationToken,
        executions: Arc<AtomicUsize>,
        dir: &TempDir,
    ) -> (StreamingToolExecutor, KernelStore, EventBus) {
        let store = KernelStore::open_in_memory()
            .await
            .expect("open kernel store");
        let bus = EventBus::new(store.clone());
        let executor = approval_probe_executor_with_shared_state(
            session_id,
            parent_cancel,
            executions,
            dir,
            store.clone(),
            bus.clone(),
            SessionApprovals::new(),
        )
        .await;
        (executor, store, bus)
    }

    async fn next_tool_completed(
        rx: &mut tokio::sync::broadcast::Receiver<vikram_kernel::Event>,
        call_id: &str,
    ) {
        loop {
            let event = rx.recv().await.expect("event bus open");
            if let EventMsg::ToolCallCompleted { call_id: id, .. } = event.msg
                && id == call_id
            {
                return;
            }
        }
    }

    async fn approval_probe_executor_with_hooks(
        session_id: &str,
        parent_cancel: CancellationToken,
        executions: Arc<AtomicUsize>,
        dir: &TempDir,
        hooks: Vec<Arc<dyn crate::policy::LoopHook>>,
    ) -> (StreamingToolExecutor, KernelStore, EventBus) {
        let store = KernelStore::open_in_memory()
            .await
            .expect("open kernel store");
        let bus = EventBus::new(store.clone());
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(ApprovalProbeTool { executions }));
        let now = vikram_kernel::now_ms();
        let lease = vikram_kernel::CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![dir.path().to_path_buf()],
            true,
            3,
        );
        let executor = StreamingToolExecutor::new(
            session_id,
            1,
            1,
            dir.path().to_path_buf(),
            registry,
            store.clone(),
            bus.clone(),
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            lease,
            parent_cancel,
            8,
        )
        .with_hooks(hooks);
        (executor, store, bus)
    }

    async fn approval_probe_executor_with_shared_state(
        session_id: &str,
        parent_cancel: CancellationToken,
        executions: Arc<AtomicUsize>,
        dir: &TempDir,
        store: KernelStore,
        bus: EventBus,
        approvals: SessionApprovals,
    ) -> StreamingToolExecutor {
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(ApprovalProbeTool { executions }));
        let now = vikram_kernel::now_ms();
        let lease = vikram_kernel::CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![dir.path().to_path_buf()],
            true,
            3,
        );
        StreamingToolExecutor::new(
            session_id,
            1,
            1,
            dir.path().to_path_buf(),
            registry,
            store,
            bus,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            lease,
            parent_cancel,
            8,
        )
        .with_approvals(approvals)
    }

    #[tokio::test]
    async fn identical_concurrent_approvals_share_one_pending_ask_and_one_answer() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let (mut executor, store, bus) = approval_probe_executor(
            "ses-dedupe",
            CancellationToken::new(),
            executions.clone(),
            &dir,
        )
        .await;
        let mut events = bus.subscribe();

        for id in ["call-1", "call-2"] {
            executor
                .enqueue(ToolCall {
                    id: id.into(),
                    name: "probe.approval".into(),
                    arguments: serde_json::json!({ "value": "same" }),
                })
                .await;
        }

        let (request_id, _) = timeout(Duration::from_secs(1), next_approval_request(&mut events))
            .await
            .expect("first approval request");
        assert!(
            timeout(
                Duration::from_millis(150),
                next_approval_request(&mut events),
            )
            .await
            .is_err(),
            "identical concurrent requests must not publish a second pending ask"
        );

        store
            .resolve_awakeable(
                &request_id,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .expect("both waiters must resolve from the single answer");
        assert_eq!(results.len(), 2);
        assert_eq!(executions.load(Ordering::SeqCst), 2);
        assert!(results.iter().all(|result| !result.aborted));
    }

    #[tokio::test]
    async fn denial_resolves_every_waiter_for_the_same_fingerprint() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let (mut executor, store, bus) = approval_probe_executor(
            "ses-deny",
            CancellationToken::new(),
            executions.clone(),
            &dir,
        )
        .await;
        let mut events = bus.subscribe();

        for id in ["call-1", "call-2"] {
            executor
                .enqueue(ToolCall {
                    id: id.into(),
                    name: "probe.approval".into(),
                    arguments: serde_json::json!({ "value": "same" }),
                })
                .await;
        }

        let (request_id, _) = timeout(Duration::from_secs(1), next_approval_request(&mut events))
            .await
            .expect("approval request");
        store
            .resolve_awakeable(
                &request_id,
                serde_json::to_value(ApprovalDecision::Deny {
                    reason: Some("no".into()),
                })
                .unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .expect("denial must resolve every waiter");
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.output.is_error));
        assert!(
            results
                .iter()
                .all(|result| result.output.text.contains("[approval denied: no]"))
        );
        assert_eq!(executions.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_call_queued_before_the_decision_reuses_it_after_the_broker_entry_was_released() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (mut executor, store, bus) = approval_probe_executor_with_hooks(
            "ses-queued",
            CancellationToken::new(),
            executions.clone(),
            &dir,
            vec![Arc::new(GateHook {
                blocked_call_id: "call-2".into(),
                gate: gate.clone(),
            })],
        )
        .await;
        let mut events = bus.subscribe();

        for id in ["call-1", "call-2"] {
            executor
                .enqueue(ToolCall {
                    id: id.into(),
                    name: "probe.approval".into(),
                    arguments: serde_json::json!({ "value": "same" }),
                })
                .await;
        }

        let (request_id, _) = timeout(Duration::from_secs(1), next_approval_request(&mut events))
            .await
            .expect("approval request");
        store
            .resolve_awakeable(
                &request_id,
                serde_json::to_value(ApprovalDecision::Deny {
                    reason: Some("no".into()),
                })
                .unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        // The leader consumed the denial and dropped the broker entry before the second,
        // already queued call reached the broker.
        timeout(
            Duration::from_secs(2),
            next_tool_completed(&mut events, "call-1"),
        )
        .await
        .expect("the first call must finish");
        gate.notify_one();

        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .expect("a queued call must reuse the decision instead of asking again");
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.output.is_error));
        assert!(
            results
                .iter()
                .all(|result| result.output.text.contains("[approval denied: no]"))
        );
        assert_eq!(executions.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_allow_once_decision_does_not_authorize_a_later_identical_action() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let approvals = SessionApprovals::new();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());

        let mut first = approval_probe_executor_with_shared_state(
            "ses-once",
            CancellationToken::new(),
            executions.clone(),
            &dir,
            store.clone(),
            bus.clone(),
            approvals.clone(),
        )
        .await;
        let mut first_events = bus.subscribe();
        first
            .enqueue(ToolCall {
                id: "call-1".into(),
                name: "probe.approval".into(),
                arguments: serde_json::json!({ "value": "same" }),
            })
            .await;
        let (first_request, _) = timeout(
            Duration::from_secs(1),
            next_approval_request(&mut first_events),
        )
        .await
        .expect("first approval request");
        store
            .resolve_awakeable(
                &first_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();
        let first_results = timeout(Duration::from_secs(2), first.finish_all())
            .await
            .expect("the answered call must finish");
        assert!(!first_results[0].aborted && !first_results[0].output.is_error);
        assert_eq!(executions.load(Ordering::SeqCst), 1);

        // The decision was fully consumed, so the next identical action asks again.
        let mut second = approval_probe_executor_with_shared_state(
            "ses-once",
            CancellationToken::new(),
            executions.clone(),
            &dir,
            store.clone(),
            bus.clone(),
            approvals.clone(),
        )
        .await;
        let mut second_events = bus.subscribe();
        second
            .enqueue(ToolCall {
                id: "call-2".into(),
                name: "probe.approval".into(),
                arguments: serde_json::json!({ "value": "same" }),
            })
            .await;
        let (second_request, _) = timeout(
            Duration::from_secs(1),
            next_approval_request(&mut second_events),
        )
        .await
        .expect("a later identical action must ask the operator again");
        assert_ne!(
            second_request, first_request,
            "a later identical action must get its own approval request"
        );
        store
            .resolve_awakeable(
                &second_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();
        let second_results = timeout(Duration::from_secs(2), second.finish_all())
            .await
            .expect("the re-asked call must finish");
        assert!(!second_results[0].aborted && !second_results[0].output.is_error);
        assert_eq!(executions.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancellation_resolves_a_pending_approval_waiter() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let (mut executor, store, bus) =
            approval_probe_executor("ses-cancel", cancel.clone(), executions.clone(), &dir).await;
        let mut events = bus.subscribe();

        for id in ["call-1", "call-2"] {
            executor
                .enqueue(ToolCall {
                    id: id.into(),
                    name: "probe.approval".into(),
                    arguments: serde_json::json!({ "value": "cancel" }),
                })
                .await;
        }
        let (request_id, _) = timeout(Duration::from_secs(1), next_approval_request(&mut events))
            .await
            .expect("approval request");
        assert!(
            timeout(
                Duration::from_millis(150),
                next_approval_request(&mut events),
            )
            .await
            .is_err(),
            "identical cancelled calls must share one pending ask"
        );

        cancel.cancel();
        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .expect("cancelled waiters must not hang");
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.aborted));
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        let record = store
            .get_awakeable(&request_id)
            .await
            .unwrap()
            .expect("approval awakeable");
        assert_eq!(
            record.status, "resolved",
            "cancelled ask must not stay pending"
        );
    }

    #[tokio::test]
    async fn answered_identical_call_starts_a_new_pending_ask() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let (mut executor, store, bus) = approval_probe_executor(
            "ses-answered",
            CancellationToken::new(),
            executions.clone(),
            &dir,
        )
        .await;
        let mut events = bus.subscribe();

        executor
            .enqueue(ToolCall {
                id: "call-1".into(),
                name: "probe.approval".into(),
                arguments: serde_json::json!({ "value": "same" }),
            })
            .await;
        let (first_request, _) =
            timeout(Duration::from_secs(1), next_approval_request(&mut events))
                .await
                .expect("first approval request");
        store
            .resolve_awakeable(
                &first_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        let mut first_completed = false;
        for _ in 0..100 {
            if !executor.drain_completed().is_empty() {
                first_completed = true;
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(first_completed, "first approved call must finish");

        executor
            .enqueue(ToolCall {
                id: "call-2".into(),
                name: "probe.approval".into(),
                arguments: serde_json::json!({ "value": "same" }),
            })
            .await;
        let (second_request, _) =
            timeout(Duration::from_secs(1), next_approval_request(&mut events))
                .await
                .expect("second approval request");
        assert_ne!(
            first_request, second_request,
            "a later identical call must start a new pending ask"
        );
        store
            .resolve_awakeable(
                &second_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .expect("both approved calls must finish");
        assert_eq!(results.len(), 2);
        assert_eq!(executions.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn identical_actions_in_different_sessions_keep_independent_pending_asks() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let store = KernelStore::open_in_memory()
            .await
            .expect("open kernel store");
        let bus = EventBus::new(store.clone());
        let approvals = SessionApprovals::new();
        let mut first = approval_probe_executor_with_shared_state(
            "ses-first",
            CancellationToken::new(),
            executions.clone(),
            &dir,
            store.clone(),
            bus.clone(),
            approvals.clone(),
        )
        .await;
        let mut second = approval_probe_executor_with_shared_state(
            "ses-second",
            CancellationToken::new(),
            executions.clone(),
            &dir,
            store.clone(),
            bus.clone(),
            approvals,
        )
        .await;
        let mut events = bus.subscribe();

        for (executor, id) in [(&mut first, "call-1"), (&mut second, "call-2")] {
            executor
                .enqueue(ToolCall {
                    id: id.into(),
                    name: "probe.approval".into(),
                    arguments: serde_json::json!({ "value": "same" }),
                })
                .await;
        }

        let (first_request, _) =
            timeout(Duration::from_secs(1), next_approval_request(&mut events))
                .await
                .expect("first session approval request");
        let (second_request, _) =
            timeout(Duration::from_secs(1), next_approval_request(&mut events))
                .await
                .expect("second session approval request");
        assert_ne!(first_request, second_request);

        store
            .resolve_awakeable(
                &first_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();
        store
            .resolve_awakeable(
                &second_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        let first_results = timeout(Duration::from_secs(2), first.finish_all())
            .await
            .expect("first session call must finish");
        let second_results = timeout(Duration::from_secs(2), second.finish_all())
            .await
            .expect("second session call must finish");
        assert_eq!(first_results.len(), 1);
        assert_eq!(second_results.len(), 1);
        assert_eq!(executions.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn different_fingerprints_keep_independent_pending_asks_and_answers() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let (mut executor, store, bus) = approval_probe_executor(
            "ses-independent",
            CancellationToken::new(),
            executions.clone(),
            &dir,
        )
        .await;
        let mut events = bus.subscribe();

        for (id, value) in [("call-1", "one"), ("call-2", "two")] {
            executor
                .enqueue(ToolCall {
                    id: id.into(),
                    name: "probe.approval".into(),
                    arguments: serde_json::json!({ "value": value }),
                })
                .await;
        }

        // The two asks are published in whatever order the calls reach the broker, so
        // each answer is matched to its call by the preview it carries.
        let mut allow_request = String::new();
        let mut deny_request = String::new();
        for _ in 0..2 {
            let (request_id, preview) =
                timeout(Duration::from_secs(1), next_approval_request(&mut events))
                    .await
                    .expect("approval request");
            if preview.contains("one") {
                allow_request = request_id;
            } else if preview.contains("two") {
                deny_request = request_id;
            }
        }
        assert!(
            !allow_request.is_empty() && !deny_request.is_empty(),
            "both fingerprints must ask"
        );
        assert_ne!(allow_request, deny_request);

        store
            .resolve_awakeable(
                &allow_request,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();
        store
            .resolve_awakeable(
                &deny_request,
                serde_json::to_value(ApprovalDecision::Deny {
                    reason: Some("different".into()),
                })
                .unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();

        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .expect("independent answers must resolve both waiters");
        assert_eq!(results.len(), 2);
        let succeeded = results
            .iter()
            .filter(|r| !r.aborted && !r.output.is_error)
            .count();
        let denied = results.iter().filter(|r| r.output.is_error).count();
        assert_eq!(succeeded, 1, "allowed ask completes exactly once");
        assert_eq!(denied, 1, "denied ask reports an error exactly once");
        assert_eq!(executions.load(Ordering::SeqCst), 1);
    }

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

    #[tokio::test]
    async fn lcm_describe_and_grep_find_folded_content() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let raw = store
            .put_artifact(br#"[{"role":"user","content":"deploy the gateway to staging"}]"#)
            .await
            .unwrap();
        let node = vikram_kernel::LcmNodeRecord {
            node_id: "lcm-1".into(),
            session_id: "ses-lcm".into(),
            depth: 1,
            summary: "Compacted 4 messages about gateway deployment".into(),
            child_ids: vec![],
            raw_artifact_uri: raw,
            token_estimate: 42,
            created_ms: vikram_kernel::now_ms(),
        };
        store.put_lcm_node(node).await.unwrap();
        let ctx = ToolContext {
            session_id: "ses-lcm".into(),
            step_seq: 1,
            workspace_root: std::env::temp_dir(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: vikram_kernel::CapabilityLease::new_root(
                vikram_kernel::now_ms(),
                vikram_kernel::now_ms() + 60_000,
                None,
                vec![],
                false,
                1,
            ),
            pre_approved: true,
        };

        let listed = LcmDescribeTool
            .execute(serde_json::json!({}), ctx.clone())
            .await
            .unwrap();
        assert!(listed.text.contains("node_id=lcm-1"));
        let one = LcmDescribeTool
            .execute(serde_json::json!({"node_id": "lcm-1"}), ctx.clone())
            .await
            .unwrap();
        assert!(one.text.contains("gateway deployment"));
        let grepped = LcmGrepTool
            .execute(serde_json::json!({"pattern": "STAGING"}), ctx.clone())
            .await
            .unwrap();
        assert!(grepped.text.contains("raw:lcm-1"));
        let miss = LcmGrepTool
            .execute(serde_json::json!({"pattern": "nonexistent-xyz"}), ctx)
            .await
            .unwrap();
        assert!(miss.text.contains("no folded context matches"));
    }

    #[tokio::test]
    async fn lcm_grep_shows_match_context_and_lcm_tools_enforce_session_scope() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let prefix = "x".repeat(400);
        let raw_json = serde_json::json!([
            {"role": "user", "content": format!("{prefix} the gateway deployment failed")}
        ])
        .to_string();
        let raw = store.put_artifact(raw_json.as_bytes()).await.unwrap();
        let node = vikram_kernel::LcmNodeRecord {
            node_id: "lcm-a".into(),
            session_id: "ses-a".into(),
            depth: 2,
            summary: "summary without the phrase".into(),
            child_ids: vec!["lcm-deep".into()],
            raw_artifact_uri: raw,
            token_estimate: 42,
            created_ms: vikram_kernel::now_ms(),
        };
        store.put_lcm_node(node).await.unwrap();
        let deep_raw = store
            .put_artifact(br#"[{"role":"user","content":"deep child"}]"#)
            .await
            .unwrap();
        store
            .put_lcm_node(vikram_kernel::LcmNodeRecord {
                node_id: "lcm-deep".into(),
                session_id: "ses-a".into(),
                depth: 40,
                summary: "too deep".into(),
                child_ids: vec![],
                raw_artifact_uri: deep_raw,
                token_estimate: 1,
                created_ms: vikram_kernel::now_ms(),
            })
            .await
            .unwrap();

        let make_ctx = |session_id: &str| ToolContext {
            session_id: session_id.to_owned(),
            step_seq: 1,
            workspace_root: std::env::temp_dir(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: vikram_kernel::CapabilityLease::new_root(
                vikram_kernel::now_ms(),
                vikram_kernel::now_ms() + 60_000,
                None,
                vec![],
                false,
                1,
            ),
            pre_approved: true,
        };

        let hit = LcmGrepTool
            .execute(
                serde_json::json!({"pattern": "DEPLOYMENT FAILED"}),
                make_ctx("ses-a"),
            )
            .await
            .unwrap();
        assert!(hit.text.contains("raw:lcm-a"), "{}", hit.text);
        assert!(hit.text.contains("deployment failed"), "{}", hit.text);

        let foreign_expand = LcmExpandTool
            .execute(serde_json::json!({"node_id": "lcm-a"}), make_ctx("ses-b"))
            .await
            .unwrap();
        assert!(
            foreign_expand.text.contains("not found for this session"),
            "{}",
            foreign_expand.text
        );

        let foreign_describe = LcmDescribeTool
            .execute(serde_json::json!({"node_id": "lcm-a"}), make_ctx("ses-b"))
            .await
            .unwrap();
        assert!(
            foreign_describe.text.contains("not found for this session"),
            "{}",
            foreign_describe.text
        );

        let expanded = LcmExpandTool
            .execute(
                serde_json::json!({"node_id": "lcm-a", "include_children": true}),
                make_ctx("ses-a"),
            )
            .await
            .unwrap();
        assert!(
            expanded
                .text
                .contains("truncated: expand size limit reached"),
            "{}",
            expanded.text
        );
        assert!(!expanded.text.contains("=== child lcm-deep"));

        let cancelled_ctx = make_ctx("ses-a");
        cancelled_ctx.cancel.cancel();
        let err = LcmExpandTool
            .execute(serde_json::json!({"node_id": "lcm-a"}), cancelled_ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Cancelled));
    }

    #[test]
    fn defer_core_tools_moves_tools_and_supports_wildcard_search() {
        struct DummyTool(&'static str);
        #[async_trait]
        impl Tool for DummyTool {
            fn name(&self) -> &str {
                self.0
            }
            fn description(&self) -> &str {
                "dummy specialized tool"
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            fn effect_class(&self, _: &serde_json::Value) -> ToolEffectClass {
                ToolEffectClass::PureRead
            }
            fn conflict_key(&self, _: &serde_json::Value) -> Option<String> {
                None
            }
            async fn execute(
                &self,
                _: serde_json::Value,
                _: ToolContext,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::ok("ok"))
            }
        }

        let registry = ToolRegistry::with_builtins();
        registry.register_core(Arc::new(DummyTool("fs.read")));
        registry.register_core(Arc::new(DummyTool("browser.navigate")));
        registry.register_core(Arc::new(DummyTool("browser.click")));

        let moved = registry.defer_core_tools(&["browser.navigate", "browser.click", "missing"]);
        assert_eq!(moved, 2);

        let core_names: Vec<String> = registry
            .core_tool_specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(core_names.contains(&"fs.read".to_owned()));
        assert!(!core_names.contains(&"browser.navigate".to_owned()));
        assert!(registry.get("browser.navigate").is_some());

        // Deferred tools are exposed immediately, before any tools.search call.
        let active_names: Vec<String> = registry
            .active_tool_specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(active_names.contains(&"browser.navigate".to_owned()));
        assert!(active_names.contains(&"browser.click".to_owned()));
        assert!(!active_names.contains(&"media.play".to_owned()));

        let found = registry.search_and_activate("browser.*", 5);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "browser.navigate");
        assert_eq!(found[1].name, "browser.click");

        registry.register_deferred(Arc::new(DummyTool("media.play")));
        let active_after: Vec<String> = registry
            .active_tool_specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(active_after.contains(&"media.play".to_owned()));
        let multi = registry.search_and_activate("media play audio", 5);
        assert!(multi.iter().any(|s| s.name == "media.play"));
        let multi_browser = registry.search_and_activate("browser open", 5);
        assert!(multi_browser.iter().any(|s| s.name == "browser.navigate"));
    }
}
