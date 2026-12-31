//! Capability-sandboxed 6-hook Wasm plugin host (`wasmi` + Ed25519 + `ArcSwap`)
//! and progressive-disclosure `SkillLoader` for `SKILL.md` frontmatter.

use arc_swap::ArcSwap;
use async_trait::async_trait;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use globset::Glob;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tracing::debug;
use vikram_kernel::LcmNodeRecord;
use vikram_loop::{
    ChatMessage, CompletionRequest, LoopError, LoopHook, ToolCall, ToolOutput, TurnPolicyState,
};
use wasmi::{Caller, Config, Engine, Linker, Module, Store};

const MAX_LOG_LEN: usize = 4096;
const MAX_LOGS_PER_CALL: usize = 32;
const MAX_FUEL_LIMIT: u64 = 1_000_000_000;

/// Validates the manifest plugin name. Restricted to a safe identifier subset so
/// the name can be embedded in qualified tool keys (`plugin.<name>.<tool>`)
/// without introducing separator collisions or path traversal.
pub fn is_valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Strict 6-hook plugin lifecycle surface (no `StagePoint`, no capability bypass).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookPoint6 {
    PreRequest,
    PreToolUse,
    PostToolUse,
    PreCompact,
    PostCompact,
    Stop,
}

impl HookPoint6 {
    pub fn as_code(self) -> i32 {
        match self {
            Self::PreRequest => 0,
            Self::PreToolUse => 1,
            Self::PostToolUse => 2,
            Self::PreCompact => 3,
            Self::PostCompact => 4,
            Self::Stop => 5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreRequest => "pre_request",
            Self::PreToolUse => "pre_tool_use",
            Self::PostToolUse => "post_tool_use",
            Self::PreCompact => "pre_compact",
            Self::PostCompact => "post_compact",
            Self::Stop => "stop",
        }
    }
}

/// Full 27-point lifecycle hook surface for runtime observability and policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookPoint27 {
    PreTurn,
    PostTurn,
    PreModel,
    PostModel,
    PreTool,
    PostTool,
    PreShell,
    PostShell,
    PreFileRead,
    PostFileRead,
    PreFileWrite,
    PostFileWrite,
    PrePlan,
    PostPlan,
    PreDelegate,
    PostDelegate,
    PreCompact,
    PostCompact,
    PreDream,
    PostDream,
    PreSkillCompile,
    PostSkillCompile,
    PreApproval,
    PostApproval,
    PreRewind,
    PostRewind,
    OnStall,
}

impl HookPoint27 {
    /// All 27 lifecycle hook points in canonical order.
    pub const ALL: [HookPoint27; 27] = [
        Self::PreTurn,
        Self::PostTurn,
        Self::PreModel,
        Self::PostModel,
        Self::PreTool,
        Self::PostTool,
        Self::PreShell,
        Self::PostShell,
        Self::PreFileRead,
        Self::PostFileRead,
        Self::PreFileWrite,
        Self::PostFileWrite,
        Self::PrePlan,
        Self::PostPlan,
        Self::PreDelegate,
        Self::PostDelegate,
        Self::PreCompact,
        Self::PostCompact,
        Self::PreDream,
        Self::PostDream,
        Self::PreSkillCompile,
        Self::PostSkillCompile,
        Self::PreApproval,
        Self::PostApproval,
        Self::PreRewind,
        Self::PostRewind,
        Self::OnStall,
    ];

    /// Stable snake_case identifier for this hook point.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PreTurn => "pre_turn",
            Self::PostTurn => "post_turn",
            Self::PreModel => "pre_model",
            Self::PostModel => "post_model",
            Self::PreTool => "pre_tool",
            Self::PostTool => "post_tool",
            Self::PreShell => "pre_shell",
            Self::PostShell => "post_shell",
            Self::PreFileRead => "pre_file_read",
            Self::PostFileRead => "post_file_read",
            Self::PreFileWrite => "pre_file_write",
            Self::PostFileWrite => "post_file_write",
            Self::PrePlan => "pre_plan",
            Self::PostPlan => "post_plan",
            Self::PreDelegate => "pre_delegate",
            Self::PostDelegate => "post_delegate",
            Self::PreCompact => "pre_compact",
            Self::PostCompact => "post_compact",
            Self::PreDream => "pre_dream",
            Self::PostDream => "post_dream",
            Self::PreSkillCompile => "pre_skill_compile",
            Self::PostSkillCompile => "post_skill_compile",
            Self::PreApproval => "pre_approval",
            Self::PostApproval => "post_approval",
            Self::PreRewind => "pre_rewind",
            Self::PostRewind => "post_rewind",
            Self::OnStall => "on_stall",
        }
    }

    /// Maps this 27-point hook to its corresponding legacy 6-hook surface, if one exists.
    pub fn to_legacy_6(&self) -> Option<HookPoint6> {
        match self {
            Self::PreTurn => Some(HookPoint6::PreRequest),
            Self::PreTool => Some(HookPoint6::PreToolUse),
            Self::PostTool => Some(HookPoint6::PostToolUse),
            Self::PreCompact => Some(HookPoint6::PreCompact),
            Self::PostCompact => Some(HookPoint6::PostCompact),
            Self::PostTurn => Some(HookPoint6::Stop),
            _ => None,
        }
    }

    /// Numeric hook code for Wasm plugin dispatch (`100..=126`, disjoint from `HookPoint6` `0..=5`).
    pub fn as_code(self) -> i32 {
        match self {
            Self::PreTurn => 100,
            Self::PostTurn => 101,
            Self::PreModel => 102,
            Self::PostModel => 103,
            Self::PreTool => 104,
            Self::PostTool => 105,
            Self::PreShell => 106,
            Self::PostShell => 107,
            Self::PreFileRead => 108,
            Self::PostFileRead => 109,
            Self::PreFileWrite => 110,
            Self::PostFileWrite => 111,
            Self::PrePlan => 112,
            Self::PostPlan => 113,
            Self::PreDelegate => 114,
            Self::PostDelegate => 115,
            Self::PreCompact => 116,
            Self::PostCompact => 117,
            Self::PreDream => 118,
            Self::PostDream => 119,
            Self::PreSkillCompile => 120,
            Self::PostSkillCompile => 121,
            Self::PreApproval => 122,
            Self::PostApproval => 123,
            Self::PreRewind => 124,
            Self::PostRewind => 125,
            Self::OnStall => 126,
        }
    }

    /// Maps a tool name to its specialized pre-tool `HookPoint27`, if applicable.
    pub fn for_pre_tool(tool_name: &str) -> Option<Self> {
        match tool_name {
            "shell.run" => Some(Self::PreShell),
            "fs.read" => Some(Self::PreFileRead),
            "fs.write" | "fs.edit" | "fs.patch" => Some(Self::PreFileWrite),
            "plan.update" => Some(Self::PrePlan),
            "skill.compile" => Some(Self::PreSkillCompile),
            name if name.starts_with("subagent.") || name.starts_with("hive.") => {
                Some(Self::PreDelegate)
            }
            _ => None,
        }
    }

    /// Maps a tool name to its specialized post-tool `HookPoint27`, if applicable.
    pub fn for_post_tool(tool_name: &str) -> Option<Self> {
        match tool_name {
            "shell.run" => Some(Self::PostShell),
            "fs.read" => Some(Self::PostFileRead),
            "fs.write" | "fs.edit" | "fs.patch" => Some(Self::PostFileWrite),
            "plan.update" => Some(Self::PostPlan),
            "skill.compile" => Some(Self::PostSkillCompile),
            name if name.starts_with("subagent.") || name.starts_with("hive.") => {
                Some(Self::PostDelegate)
            }
            _ => None,
        }
    }
}

impl From<HookPoint6> for HookPoint27 {
    fn from(hook: HookPoint6) -> Self {
        match hook {
            HookPoint6::PreRequest => Self::PreTurn,
            HookPoint6::PreToolUse => Self::PreTool,
            HookPoint6::PostToolUse => Self::PostTool,
            HookPoint6::PreCompact => Self::PreCompact,
            HookPoint6::PostCompact => Self::PostCompact,
            HookPoint6::Stop => Self::PostTurn,
        }
    }
}

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),

    #[error("sha256 mismatch: expected `{expected}`, got `{actual}`")]
    HashMismatch { expected: String, actual: String },

    #[error("invalid Ed25519 signature: {0}")]
    SignatureInvalid(String),

    #[error("wasm error: {0}")]
    Wasm(#[from] wasmi::Error),

    #[error("wasm linker error: {0}")]
    WasmLinker(#[from] wasmi::errors::LinkerError),

    #[error("wasm module missing required hook export")]
    MissingHookExport,

    #[error("hook `{0}` is not declared in plugin manifest")]
    HookNotDeclared(String),

    #[error("skill error: {0}")]
    Skill(String),

    #[error("plugin v2 registration failed: {0}")]
    Registration(String),

    #[error("plugin capability denied: {0}")]
    CapabilityDenied(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// Capabilities a plugin declares. Booleans gate registration kinds; `host`
/// gates host-mediated capability calls (`fs.read`, `fs.list`, `fs.write`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCapabilities {
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub skills: bool,
    #[serde(default)]
    pub commands: bool,
    #[serde(default)]
    pub agents: bool,
    #[serde(default)]
    pub config: bool,
    #[serde(default)]
    pub events: bool,
    #[serde(default)]
    pub host: Vec<String>,
}

impl PluginCapabilities {
    /// Canonical sorted list of declared host capability names.
    pub fn canonical_host(&self) -> Vec<String> {
        let mut host = self.host.clone();
        host.sort();
        host.dedup();
        host
    }

    /// True when the declared host calls include a workspace mutator.
    pub fn has_mutating_host_capabilities(&self) -> bool {
        self.host
            .iter()
            .any(|cap| matches!(cap.as_str(), "fs.write" | "fs.delete" | "shell.run"))
    }

    pub fn is_empty(&self) -> bool {
        !self.tools
            && !self.skills
            && !self.commands
            && !self.agents
            && !self.config
            && !self.events
            && self.host.is_empty()
    }
}

fn default_api_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub hooks: Vec<HookPoint6>,
    #[serde(default)]
    pub hooks_27: Vec<HookPoint27>,
    pub fuel_limit: u64,
    pub sha256: String,
    pub signature_hex: String,
    /// Plugin ABI version: `1` (legacy hook plugins) when absent, `2` for the
    /// registration/capability-call ABI.
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    /// Optional bounded linear-memory limit (bytes) for v2 invocations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_bytes: Option<usize>,
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Canonical byte sequence covered by `PluginManifest::signature_hex`.
pub fn canonical_signing_bytes(manifest: &PluginManifest) -> Vec<u8> {
    let hooks_str: Vec<&str> = manifest.hooks.iter().map(|h| h.as_str()).collect();
    let mut canonical = serde_json::json!({
        "name": manifest.name,
        "version": manifest.version,
        "hooks": hooks_str,
        "fuel_limit": manifest.fuel_limit,
        "sha256": manifest.sha256.to_ascii_lowercase(),
    });
    if !manifest.hooks_27.is_empty()
        && let Some(obj) = canonical.as_object_mut()
    {
        let hooks_27_str: Vec<&str> = manifest.hooks_27.iter().map(|h| h.as_str()).collect();
        obj.insert("hooks_27".to_owned(), serde_json::json!(hooks_27_str));
    }
    if manifest.api_version >= 2
        && let Some(obj) = canonical.as_object_mut()
    {
        obj.insert(
            "api_version".to_owned(),
            serde_json::json!(manifest.api_version),
        );
        obj.insert(
            "capabilities".to_owned(),
            serde_json::json!({
                "tools": manifest.capabilities.tools,
                "skills": manifest.capabilities.skills,
                "commands": manifest.capabilities.commands,
                "agents": manifest.capabilities.agents,
                "config": manifest.capabilities.config,
                "events": manifest.capabilities.events,
                "host": manifest.capabilities.canonical_host(),
            }),
        );
        if let Some(limit) = manifest.memory_limit_bytes {
            obj.insert("memory_limit_bytes".to_owned(), serde_json::json!(limit));
        }
    }
    serde_json::to_vec(&canonical).unwrap_or_default()
}

/// Computes `sha256` over `wasm_bytes` and signs `manifest` using Ed25519.
pub fn sign_manifest(manifest: &mut PluginManifest, signing_key: &SigningKey, wasm_bytes: &[u8]) {
    manifest.sha256 = sha256_hex(wasm_bytes);
    let msg = canonical_signing_bytes(manifest);
    let sig: Signature = signing_key.sign(&msg);
    manifest.signature_hex = hex_encode(&sig.to_bytes());
}

/// Verifies `wasm_bytes` SHA-256 and Ed25519 signature before compilation.
pub fn verify_manifest(
    manifest: &PluginManifest,
    wasm_bytes: &[u8],
    verifying_key: &VerifyingKey,
) -> Result<(), PluginError> {
    if !is_valid_plugin_name(&manifest.name) {
        return Err(PluginError::InvalidManifest(format!(
            "plugin `name` must match [A-Za-z0-9_-]{{1,64}}, got `{}`",
            manifest.name
        )));
    }
    if manifest.fuel_limit == 0 {
        return Err(PluginError::InvalidManifest(
            "plugin `fuel_limit` must be > 0".to_owned(),
        ));
    }
    if manifest.fuel_limit > MAX_FUEL_LIMIT {
        return Err(PluginError::InvalidManifest(format!(
            "plugin `fuel_limit` {} exceeds maximum {MAX_FUEL_LIMIT}",
            manifest.fuel_limit
        )));
    }
    if manifest.api_version == 0 || manifest.api_version > 2 {
        return Err(PluginError::InvalidManifest(format!(
            "unsupported plugin api_version `{}`",
            manifest.api_version
        )));
    }
    if manifest.api_version < 2
        && (manifest.capabilities != PluginCapabilities::default()
            || manifest.memory_limit_bytes.is_some())
    {
        return Err(PluginError::InvalidManifest(
            "v1 plugin manifests must not set v2-only `capabilities` or `memory_limit_bytes` (not covered by v1 signature)".to_owned(),
        ));
    }

    let actual_sha = sha256_hex(wasm_bytes);
    let expected_sha = manifest.sha256.trim().to_ascii_lowercase();
    if actual_sha != expected_sha {
        return Err(PluginError::HashMismatch {
            expected: expected_sha,
            actual: actual_sha,
        });
    }

    let sig_bytes = hex_decode_64(&manifest.signature_hex)?;
    let signature = Signature::from_bytes(&sig_bytes);
    let msg = canonical_signing_bytes(manifest);
    verifying_key
        .verify(&msg, &signature)
        .map_err(|e| PluginError::SignatureInvalid(e.to_string()))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode_64(hex_str: &str) -> Result<[u8; 64], PluginError> {
    let clean = hex_str.trim();
    if clean.len() != 128 {
        return Err(PluginError::SignatureInvalid(format!(
            "expected 128 hex chars (64 bytes), got {}",
            clean.len()
        )));
    }
    let mut out = [0u8; 64];
    let (chunks, _) = clean.as_bytes().as_chunks::<2>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let pair =
            std::str::from_utf8(chunk).map_err(|e| PluginError::SignatureInvalid(e.to_string()))?;
        out[idx] = u8::from_str_radix(pair, 16).map_err(|e| {
            PluginError::SignatureInvalid(format!("invalid hex byte `{pair}`: {e}"))
        })?;
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny { reason: String },
    Annotate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookExecutionResult {
    pub decision: HookDecision,
    pub logs: Vec<String>,
    pub fuel_consumed: u64,
    pub fuel_remaining: u64,
}

#[derive(Default)]
struct PluginHostState {
    logs: Vec<String>,
}

#[derive(Clone)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub(crate) module: Arc<Module>,
    pub(crate) v2: Option<Arc<crate::plugin_v2::PluginV2>>,
}

impl std::fmt::Debug for LoadedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedPlugin")
            .field("manifest", &self.manifest)
            .finish()
    }
}

/// Capability-sandboxed Wasm plugin compiler and runner powered by `wasmi` with fuel metering.
#[derive(Clone)]
pub struct WasmPluginHost {
    engine: Engine,
    catalog: Arc<PluginCatalog>,
}

impl Default for WasmPluginHost {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmPluginHost {
    pub fn new() -> Self {
        Self::with_catalog(Arc::new(PluginCatalog::new()))
    }

    pub fn with_catalog(catalog: Arc<PluginCatalog>) -> Self {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        Self { engine, catalog }
    }

    pub fn catalog(&self) -> &Arc<PluginCatalog> {
        &self.catalog
    }

    pub fn load_and_verify(
        &self,
        manifest: PluginManifest,
        wasm_or_wat_bytes: &[u8],
        verifying_key: &VerifyingKey,
    ) -> Result<(), PluginError> {
        self.catalog
            .load_and_verify(self, manifest, wasm_or_wat_bytes, verifying_key)
    }

    /// Runs all plugins registered for `hook` against `payload` and maps their decisions
    /// into a `vikram_loop::HookDecision`.
    pub fn run_hook(
        &self,
        hook: HookPoint6,
        payload: &str,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        self.run_hook_skipping(hook, payload, &HashSet::new())
    }

    fn run_hook_skipping(
        &self,
        hook: HookPoint6,
        payload: &str,
        skip: &HashSet<String>,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let plugins = self.catalog.plugins_for_hook(hook);
        let mut annotations = Vec::new();
        for plugin in plugins {
            if skip.contains(&plugin.manifest.name) {
                continue;
            }
            let result = if plugin.v2.is_some() {
                let payload_json: serde_json::Value = serde_json::from_str(payload)
                    .unwrap_or_else(|_| serde_json::json!({"raw": payload}));
                self.invoke_v2_event(&plugin, hook.as_str(), &payload_json, None)
                    .map_err(|err| {
                        LoopError::InvalidState(format!(
                            "wasm v2 plugin `{}` failed on hook `{}`: {err}",
                            plugin.manifest.name,
                            hook.as_str()
                        ))
                    })?
            } else {
                self.execute_hook(&plugin, hook, payload).map_err(|err| {
                    LoopError::InvalidState(format!(
                        "wasm plugin `{}` failed on hook `{}`: {err}",
                        plugin.manifest.name,
                        hook.as_str()
                    ))
                })?
            };
            match result.decision {
                HookDecision::Allow => {}
                HookDecision::Deny { reason } => {
                    return Ok(vikram_loop::HookDecision::Deny(reason));
                }
                HookDecision::Annotate => {
                    if !result.logs.is_empty() {
                        annotations.extend(result.logs);
                    }
                }
            }
        }
        if annotations.is_empty() {
            Ok(vikram_loop::HookDecision::Continue)
        } else {
            Ok(vikram_loop::HookDecision::ModifyText(
                annotations.join("\n"),
            ))
        }
    }

    /// Dispatches a 27-point lifecycle hook to matching `hooks_27` Wasm plugins and,
    /// when a legacy 6-hook mapping exists, also to matching legacy `HookPoint6` plugins.
    pub fn dispatch_hook_27(
        &self,
        hook: HookPoint27,
        payload: &serde_json::Value,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload_str = payload.to_string();
        let mut annotations = Vec::new();
        let mut handled: HashSet<String> = HashSet::new();
        for plugin in self.catalog.plugins_for_hook_27(hook) {
            handled.insert(plugin.manifest.name.clone());
            let result = if plugin.v2.is_some() {
                self.invoke_v2_event(&plugin, hook.as_str(), payload, None)
                    .map_err(|err| {
                        LoopError::InvalidState(format!(
                            "wasm v2 plugin `{}` failed on event `{}`: {err}",
                            plugin.manifest.name,
                            hook.as_str()
                        ))
                    })?
            } else {
                self.execute_hook_27(&plugin, hook, &payload_str)
                    .map_err(|err| {
                        LoopError::InvalidState(format!(
                            "wasm plugin `{}` failed on hook_27 `{}`: {err}",
                            plugin.manifest.name,
                            hook.as_str()
                        ))
                    })?
            };
            match result.decision {
                HookDecision::Allow => {}
                HookDecision::Deny { reason } => {
                    return Ok(vikram_loop::HookDecision::Deny(reason));
                }
                HookDecision::Annotate => {
                    if !result.logs.is_empty() {
                        annotations.extend(result.logs);
                    }
                }
            }
        }

        if let Some(legacy) = hook.to_legacy_6() {
            match self.run_hook_skipping(legacy, &payload_str, &handled)? {
                vikram_loop::HookDecision::Continue => {}
                vikram_loop::HookDecision::ModifyText(text) => annotations.push(text),
                deny @ vikram_loop::HookDecision::Deny(_) => return Ok(deny),
                other => return Ok(other),
            }
        }

        if annotations.is_empty() {
            Ok(vikram_loop::HookDecision::Continue)
        } else {
            Ok(vikram_loop::HookDecision::ModifyText(
                annotations.join("\n"),
            ))
        }
    }

    pub fn compile_verified(
        &self,
        manifest: PluginManifest,
        wasm_or_wat_bytes: &[u8],
        verifying_key: &VerifyingKey,
    ) -> Result<LoadedPlugin, PluginError> {
        verify_manifest(&manifest, wasm_or_wat_bytes, verifying_key)?;
        let module = Module::new(&self.engine, wasm_or_wat_bytes)?;
        let module = Arc::new(module);
        let v2 = if manifest.api_version >= 2 {
            Some(Arc::new(self.handshake_v2(&manifest, &module)?))
        } else {
            None
        };
        Ok(LoadedPlugin {
            manifest,
            module,
            v2,
        })
    }

    fn handshake_v2(
        &self,
        manifest: &PluginManifest,
        module: &Arc<Module>,
    ) -> Result<crate::plugin_v2::PluginV2, PluginError> {
        crate::plugin_v2::handshake_v2(self, manifest, module)
    }

    /// Invokes a v2 plugin event/hook entry point and maps the JSON decision.
    pub fn invoke_v2_event(
        &self,
        plugin: &LoadedPlugin,
        event: &str,
        payload: &serde_json::Value,
        ctx: Option<&vikram_loop::ToolContext>,
    ) -> Result<HookExecutionResult, PluginError> {
        crate::plugin_v2::invoke_v2_event(self, plugin, event, payload, ctx)
    }

    /// Dispatches a named bus event to v2 plugins subscribed to it.
    pub fn dispatch_event(
        &self,
        event: &str,
        payload: &serde_json::Value,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let mut annotations = Vec::new();
        for plugin in self.catalog.v2_plugins() {
            let should_run = plugin
                .v2
                .as_ref()
                .is_some_and(|v2| v2.subscribes_to_event(event));
            if !should_run {
                continue;
            }
            let name = plugin.manifest.name.clone();
            let result = self
                .invoke_v2_event(&plugin, event, payload, None)
                .map_err(|err| {
                    LoopError::InvalidState(format!(
                        "wasm v2 plugin `{name}` failed on event `{event}`: {err}"
                    ))
                })?;
            match result.decision {
                HookDecision::Allow => {}
                HookDecision::Deny { reason } => {
                    return Ok(vikram_loop::HookDecision::Deny(reason));
                }
                HookDecision::Annotate => annotations.extend(result.logs),
            }
        }
        if annotations.is_empty() {
            Ok(vikram_loop::HookDecision::Continue)
        } else {
            Ok(vikram_loop::HookDecision::ModifyText(
                annotations.join("\n"),
            ))
        }
    }

    /// Returns the guest engine for v2 plugin tool wrappers.
    pub(crate) fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn execute_hook(
        &self,
        plugin: &LoadedPlugin,
        hook: HookPoint6,
        payload: &str,
    ) -> Result<HookExecutionResult, PluginError> {
        if !plugin.manifest.hooks.contains(&hook) {
            return Err(PluginError::HookNotDeclared(hook.as_str().to_owned()));
        }
        self.execute_hook_code(
            plugin,
            hook.as_code(),
            payload,
            &["on_hook", "hook_decision"],
        )
    }

    /// Executes a 27-point hook directly against a plugin declaring it in `manifest.hooks_27`.
    pub fn execute_hook_27(
        &self,
        plugin: &LoadedPlugin,
        hook: HookPoint27,
        payload: &str,
    ) -> Result<HookExecutionResult, PluginError> {
        if !plugin.manifest.hooks_27.contains(&hook) {
            return Err(PluginError::HookNotDeclared(hook.as_str().to_owned()));
        }
        self.execute_hook_code(
            plugin,
            hook.as_code(),
            payload,
            &["on_hook_27", "on_hook", "hook_decision"],
        )
    }

    fn execute_hook_code(
        &self,
        plugin: &LoadedPlugin,
        hook_code: i32,
        payload: &str,
        export_names: &[&str],
    ) -> Result<HookExecutionResult, PluginError> {
        let mut store = Store::new(&self.engine, PluginHostState::default());
        store.set_fuel(plugin.manifest.fuel_limit)?;

        let mut linker = <Linker<PluginHostState>>::new(&self.engine);
        linker.func_wrap(
            "vikram",
            "log",
            |mut caller: Caller<'_, PluginHostState>, ptr: i32, len: i32| {
                if ptr < 0 || len <= 0 {
                    return;
                }
                let bounded_len = (len as usize).min(MAX_LOG_LEN);
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return;
                };
                let mut buf = vec![0u8; bounded_len];
                if mem.read(&caller, ptr as usize, &mut buf).is_ok() {
                    let msg = String::from_utf8_lossy(&buf).into_owned();
                    debug!(log = %msg, "wasm plugin log");
                    let state = caller.data_mut();
                    if state.logs.len() < MAX_LOGS_PER_CALL {
                        state.logs.push(msg);
                    }
                }
            },
        )?;

        let instance = linker.instantiate_and_start(&mut store, &plugin.module)?;

        let mut decision_code: Option<i32> = None;
        for export_name in export_names {
            if let Ok(func) = instance.get_typed_func::<(i32, i32, i32), i32>(&store, export_name) {
                let (ptr, len) = write_payload_if_supported(&instance, &mut store, payload);
                decision_code = Some(func.call(&mut store, (hook_code, ptr, len))?);
                break;
            }
            if let Ok(func) = instance.get_typed_func::<i32, i32>(&store, export_name) {
                decision_code = Some(func.call(&mut store, hook_code)?);
                break;
            }
        }
        let code = decision_code.ok_or(PluginError::MissingHookExport)?;

        let fuel_remaining = store.get_fuel().unwrap_or(0);
        let fuel_consumed = plugin.manifest.fuel_limit.saturating_sub(fuel_remaining);
        let logs = std::mem::take(&mut store.data_mut().logs);

        let decision = match code {
            0 => HookDecision::Allow,
            1 => HookDecision::Deny {
                reason: logs
                    .last()
                    .cloned()
                    .unwrap_or_else(|| format!("plugin `{}` denied hook", plugin.manifest.name)),
            },
            2 => HookDecision::Annotate,
            other => HookDecision::Deny {
                reason: format!(
                    "plugin `{}` returned unrecognized decision code {other}",
                    plugin.manifest.name
                ),
            },
        };

        Ok(HookExecutionResult {
            decision,
            logs,
            fuel_consumed,
            fuel_remaining,
        })
    }
}

#[async_trait]
impl LoopHook for WasmPluginHost {
    async fn on_pre_request(
        &self,
        session_id: &str,
        step_num: u32,
        request: &mut CompletionRequest,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint6::PreRequest.as_str(),
            "session_id": session_id,
            "step_num": step_num,
            "transcript_len": request.transcript.len(),
            "tools_count": request.tools.len(),
            "max_output_tokens": request.max_output_tokens,
        });
        let primary = self.dispatch_hook_27(HookPoint27::PreTurn, &payload)?;
        if matches!(primary, vikram_loop::HookDecision::Deny(_)) {
            return Ok(primary);
        }
        let secondary = self.dispatch_hook_27(HookPoint27::PreModel, &payload)?;
        Ok(merge_loop_decisions(primary, secondary))
    }

    async fn on_pre_tool_use(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint6::PreToolUse.as_str(),
            "session_id": session_id,
            "call_id": call.id,
            "tool": call.name,
            "arguments": call.arguments,
        });
        let primary = self.dispatch_hook_27(HookPoint27::PreTool, &payload)?;
        if matches!(primary, vikram_loop::HookDecision::Deny(_)) {
            return Ok(primary);
        }
        if let Some(specialized) = HookPoint27::for_pre_tool(&call.name) {
            let secondary = self.dispatch_hook_27(specialized, &payload)?;
            return Ok(merge_loop_decisions(primary, secondary));
        }
        Ok(primary)
    }

    async fn on_post_tool_use(
        &self,
        session_id: &str,
        call: &ToolCall,
        output: &mut ToolOutput,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint6::PostToolUse.as_str(),
            "session_id": session_id,
            "call_id": call.id,
            "tool": call.name,
            "is_error": output.is_error,
            "verified_pass": output.verified_pass,
            "text_len": output.text.len(),
        });
        let primary = self.dispatch_hook_27(HookPoint27::PostTool, &payload)?;
        if matches!(primary, vikram_loop::HookDecision::Deny(_)) {
            return Ok(primary);
        }
        if let Some(specialized) = HookPoint27::for_post_tool(&call.name) {
            let secondary = self.dispatch_hook_27(specialized, &payload)?;
            return Ok(merge_loop_decisions(primary, secondary));
        }
        Ok(primary)
    }

    async fn on_pre_compact(
        &self,
        session_id: &str,
        transcript: &[ChatMessage],
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint6::PreCompact.as_str(),
            "session_id": session_id,
            "transcript_len": transcript.len(),
        });
        self.dispatch_hook_27(HookPoint27::PreCompact, &payload)
    }

    async fn on_post_compact(
        &self,
        session_id: &str,
        node: &LcmNodeRecord,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint6::PostCompact.as_str(),
            "session_id": session_id,
            "node_id": node.node_id,
            "depth": node.depth,
        });
        self.dispatch_hook_27(HookPoint27::PostCompact, &payload)
    }

    async fn on_stop(
        &self,
        session_id: &str,
        assistant_text: &str,
        state: &TurnPolicyState,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        self.on_stop_with_active(session_id, assistant_text, state, false)
            .await
    }

    async fn on_stop_with_active(
        &self,
        session_id: &str,
        assistant_text: &str,
        state: &TurnPolicyState,
        stop_hook_active: bool,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint6::Stop.as_str(),
            "hook_27": HookPoint27::PostTurn.as_str(),
            "session_id": session_id,
            "assistant_text_len": assistant_text.len(),
            "unverified_edits": state.unverified_edits.len(),
            "has_verified_pass": state.has_verified_pass,
            "veto_count": state.veto_count,
            "stop_hook_active": stop_hook_active,
        });
        self.dispatch_hook_27(HookPoint27::PostTurn, &payload)
    }

    async fn on_post_model(
        &self,
        session_id: &str,
        step_num: u32,
        assistant_text: &str,
        tool_calls: &[ToolCall],
        stop_reason: vikram_loop::StopReason,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint27::PostModel.as_str(),
            "session_id": session_id,
            "step_num": step_num,
            "assistant_text_len": assistant_text.len(),
            "tool_calls_count": tool_calls.len(),
            "stop_reason": format!("{stop_reason:?}"),
        });
        self.dispatch_hook_27(HookPoint27::PostModel, &payload)
    }

    async fn on_pre_approval(
        &self,
        session_id: &str,
        tool_name: &str,
        preview: &str,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint27::PreApproval.as_str(),
            "session_id": session_id,
            "tool": tool_name,
            "preview": preview,
        });
        self.dispatch_hook_27(HookPoint27::PreApproval, &payload)
    }

    async fn on_post_approval(
        &self,
        session_id: &str,
        tool_name: &str,
        approved: bool,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint27::PostApproval.as_str(),
            "session_id": session_id,
            "tool": tool_name,
            "approved": approved,
        });
        self.dispatch_hook_27(HookPoint27::PostApproval, &payload)
    }

    async fn on_stall(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<vikram_loop::HookDecision, LoopError> {
        let payload = serde_json::json!({
            "hook": HookPoint27::OnStall.as_str(),
            "session_id": session_id,
            "reason": reason,
        });
        self.dispatch_hook_27(HookPoint27::OnStall, &payload)
    }
}

fn merge_loop_decisions(
    primary: vikram_loop::HookDecision,
    secondary: vikram_loop::HookDecision,
) -> vikram_loop::HookDecision {
    match (primary, secondary) {
        (deny @ vikram_loop::HookDecision::Deny(_), _)
        | (_, deny @ vikram_loop::HookDecision::Deny(_)) => deny,
        (vikram_loop::HookDecision::ModifyText(a), vikram_loop::HookDecision::ModifyText(b)) => {
            vikram_loop::HookDecision::ModifyText(format!("{a}\n{b}"))
        }
        (mod_text @ vikram_loop::HookDecision::ModifyText(_), _)
        | (_, mod_text @ vikram_loop::HookDecision::ModifyText(_)) => mod_text,
        (vikram_loop::HookDecision::Continue, other) => other,
        (other, _) => other,
    }
}

fn write_payload_if_supported(
    instance: &wasmi::Instance,
    store: &mut Store<PluginHostState>,
    payload: &str,
) -> (i32, i32) {
    let bytes = payload.as_bytes();
    if bytes.is_empty() {
        return (0, 0);
    }
    let Ok(alloc) = instance.get_typed_func::<i32, i32>(&*store, "alloc") else {
        return (0, 0);
    };
    let Some(mem) = instance.get_memory(&*store, "memory") else {
        return (0, 0);
    };
    let Ok(len_i32) = i32::try_from(bytes.len()) else {
        return (0, 0);
    };
    let Ok(ptr) = alloc.call(&mut *store, len_i32) else {
        return (0, 0);
    };
    if ptr < 0 {
        return (0, 0);
    }
    if mem.write(&mut *store, ptr as usize, bytes).is_err() {
        return (0, 0);
    }
    (ptr, len_i32)
}

/// Lock-free hot-reloadable catalog of verified Wasm plugins using `ArcSwap`.
#[derive(Default)]
pub struct PluginCatalog {
    plugins: ArcSwap<Vec<LoadedPlugin>>,
}

impl PluginCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_and_verify(
        &self,
        host: &WasmPluginHost,
        manifest: PluginManifest,
        wasm_or_wat_bytes: &[u8],
        verifying_key: &VerifyingKey,
    ) -> Result<(), PluginError> {
        let loaded = host.compile_verified(manifest, wasm_or_wat_bytes, verifying_key)?;
        let current = self.plugins.load();
        let mut next: Vec<LoadedPlugin> = current
            .iter()
            .filter(|p| p.manifest.name != loaded.manifest.name)
            .cloned()
            .collect();
        next.push(loaded);
        self.plugins.store(Arc::new(next));
        Ok(())
    }

    pub fn reload(&self, plugins: Vec<LoadedPlugin>) {
        self.plugins.store(Arc::new(plugins));
    }

    pub fn plugins_for_hook(&self, hook: HookPoint6) -> Vec<LoadedPlugin> {
        let snapshot = self.plugins.load();
        snapshot
            .iter()
            .filter(|p| {
                if let Some(v2) = p.v2.as_ref() {
                    p.manifest.hooks.contains(&hook) && v2.subscribes_to_event(hook.as_str())
                } else {
                    p.manifest.hooks.contains(&hook)
                }
            })
            .cloned()
            .collect()
    }

    pub fn plugins_for_hook_27(&self, hook: HookPoint27) -> Vec<LoadedPlugin> {
        let snapshot = self.plugins.load();
        snapshot
            .iter()
            .filter(|p| {
                if let Some(v2) = p.v2.as_ref() {
                    v2.subscribes_to_event(hook.as_str())
                } else {
                    p.manifest.hooks_27.contains(&hook)
                }
            })
            .cloned()
            .collect()
    }

    /// Returns a consistent snapshot of every loaded v2 plugin.
    pub fn v2_plugins(&self) -> Vec<LoadedPlugin> {
        let snapshot = self.plugins.load();
        snapshot
            .iter()
            .filter(|p| p.v2.is_some())
            .cloned()
            .collect()
    }

    /// Returns every loaded v2 plugin registration snapshot.
    pub fn v2_registrations(&self) -> Vec<(String, Arc<crate::plugin_v2::PluginV2>)> {
        self.plugins
            .load()
            .iter()
            .filter_map(|p| {
                p.v2.as_ref()
                    .map(|v2| (p.manifest.name.clone(), Arc::clone(v2)))
            })
            .collect()
    }

    pub fn plugins(&self) -> Vec<LoadedPlugin> {
        self.plugins.load().iter().cloned().collect()
    }

    pub fn plugin_by_name(&self, name: &str) -> Option<LoadedPlugin> {
        self.plugins
            .load()
            .iter()
            .find(|p| p.manifest.name == name)
            .cloned()
    }

    pub fn manifests(&self) -> Vec<PluginManifest> {
        self.plugins
            .load()
            .iter()
            .map(|p| p.manifest.clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.plugins.load().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Frontmatter-only summary of a `SKILL.md` file (body is deferred until triggered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub globs: Vec<String>,
    pub path: PathBuf,
    /// Activation policy from frontmatter: `auto`, `suggested` (default), or `manual`.
    pub activation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDocument {
    pub summary: SkillSummary,
    pub body: String,
}

/// Progressive-disclosure loader for `SKILL.md` files.
#[derive(Debug, Default, Clone, Copy)]
pub struct SkillLoader;

impl SkillLoader {
    /// Parses only the YAML-lite frontmatter (`name`, `description`, `globs`) from `path`
    /// without loading the markdown body.
    pub fn parse_frontmatter(path: &Path) -> Result<SkillSummary, PluginError> {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();

        let first_len = reader.read_line(&mut line)?;
        if first_len == 0 || line.trim() != "---" {
            return Err(PluginError::Skill(format!(
                "missing YAML frontmatter `---` in `{}`",
                path.display()
            )));
        }

        let mut name: Option<String> = None;
        let mut description = String::new();
        let mut globs: Vec<String> = Vec::new();
        let mut activation = "suggested".to_owned();
        let mut in_globs_list = false;
        let mut closed = false;

        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed == "---" {
                closed = true;
                break;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if in_globs_list {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    globs.push(strip_quotes(item.trim()));
                    continue;
                }
                in_globs_list = false;
            }

            if let Some((key, raw_val)) = trimmed.split_once(':') {
                let key = key.trim();
                let val = raw_val.trim();
                match key {
                    "name" => name = Some(strip_quotes(val)),
                    "description" => description = strip_quotes(val),
                    "activation" => {
                        activation = match strip_quotes(val).to_ascii_lowercase().as_str() {
                            "auto" => "auto".to_owned(),
                            "manual" => "manual".to_owned(),
                            _ => "suggested".to_owned(),
                        };
                    }
                    "globs" | "trigger_globs" => {
                        if val.is_empty() {
                            in_globs_list = true;
                        } else if val.starts_with('[') && val.ends_with(']') {
                            let inner = &val[1..val.len() - 1];
                            for part in inner.split(',') {
                                let clean = strip_quotes(part.trim());
                                if !clean.is_empty() {
                                    globs.push(clean);
                                }
                            }
                        } else {
                            let clean = strip_quotes(val);
                            if !clean.is_empty() {
                                globs.push(clean);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !closed {
            return Err(PluginError::Skill(format!(
                "unclosed YAML frontmatter in `{}`",
                path.display()
            )));
        }

        let name = name
            .filter(|n| !n.is_empty())
            .ok_or_else(|| PluginError::Skill(format!("missing `name` in `{}`", path.display())))?;

        Ok(SkillSummary {
            name,
            description,
            globs,
            path: path.to_path_buf(),
            activation,
        })
    }

    /// Discovers skill markdown files under `root` (`<root>/SKILL.md`, `<root>/<name>/SKILL.md`,
    /// `<root>/<name>.md`, `<root>/skills/<name>/SKILL.md`, and `<root>/skills/<name>.md`),
    /// reading only their frontmatter.
    pub fn discover(root: &Path) -> Result<Vec<SkillSummary>, PluginError> {
        let mut summaries = Vec::new();
        let mut seen_paths = HashSet::new();
        Self::discover_dir(root, &mut summaries, &mut seen_paths)?;
        let skills_sub = root.join("skills");
        if skills_sub.is_dir() {
            Self::discover_dir(&skills_sub, &mut summaries, &mut seen_paths)?;
        }
        summaries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
        Ok(summaries)
    }

    fn discover_dir(
        dir: &Path,
        summaries: &mut Vec<SkillSummary>,
        seen_paths: &mut HashSet<PathBuf>,
    ) -> Result<(), PluginError> {
        let direct = dir.join("SKILL.md");
        if direct.is_file() {
            Self::push_discovered_skill(&direct, summaries, seen_paths)?;
        }
        if dir.is_dir() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    let is_md = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
                    let is_skill_md = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n == "SKILL.md");
                    if is_md && !is_skill_md {
                        Self::push_discovered_skill(&path, summaries, seen_paths)?;
                    }
                } else if path.is_dir() {
                    let candidate = path.join("SKILL.md");
                    if candidate.is_file() {
                        Self::push_discovered_skill(&candidate, summaries, seen_paths)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn push_discovered_skill(
        path: &Path,
        summaries: &mut Vec<SkillSummary>,
        seen_paths: &mut HashSet<PathBuf>,
    ) -> Result<(), PluginError> {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if seen_paths.insert(key) {
            summaries.push(Self::parse_frontmatter(path)?);
        }
        Ok(())
    }

    /// Returns skills whose `globs` match any of `touched_paths`.
    pub fn matching_for_paths(
        summaries: &[SkillSummary],
        touched_paths: &[PathBuf],
    ) -> Vec<SkillSummary> {
        summaries
            .iter()
            .filter(|summary| summary_matches_paths(summary, touched_paths))
            .cloned()
            .collect()
    }

    /// Loads the markdown body of a skill only after it is selected or matched.
    pub fn load_body(summary: &SkillSummary) -> Result<SkillDocument, PluginError> {
        let raw = std::fs::read_to_string(&summary.path)?;
        let mut lines = raw.lines();
        if lines.next().map(str::trim) != Some("---") {
            return Err(PluginError::Skill(format!(
                "missing frontmatter in `{}`",
                summary.path.display()
            )));
        }
        let mut body_lines = Vec::new();
        let mut in_body = false;
        for line in lines {
            if !in_body {
                if line.trim() == "---" {
                    in_body = true;
                }
            } else {
                body_lines.push(line);
            }
        }
        if !in_body {
            return Err(PluginError::Skill(format!(
                "unclosed frontmatter in `{}`",
                summary.path.display()
            )));
        }

        Ok(SkillDocument {
            summary: summary.clone(),
            body: body_lines.join("\n"),
        })
    }
}

fn summary_matches_paths(summary: &SkillSummary, touched_paths: &[PathBuf]) -> bool {
    for raw_glob in &summary.globs {
        let Ok(glob) = Glob::new(raw_glob) else {
            continue;
        };
        let matcher = glob.compile_matcher();
        for path in touched_paths {
            let norm = path.to_string_lossy().replace('\\', "/");
            if matcher.is_match(&norm) {
                return true;
            }
            if !raw_glob.contains('/')
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| matcher.is_match(name))
            {
                return true;
            }
        }
    }
    false
}

fn strip_quotes(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn hook_point_27_all_len_and_unique_names() {
        assert_eq!(HookPoint27::ALL.len(), 27);
        let names: HashSet<&str> = HookPoint27::ALL.iter().map(|h| h.as_str()).collect();
        assert_eq!(names.len(), 27);
        for name in names {
            assert!(!name.is_empty());
        }
    }

    #[test]
    fn hook_point_6_converts_to_hook_point_27() {
        assert_eq!(
            HookPoint27::from(HookPoint6::PreRequest),
            HookPoint27::PreTurn
        );
        assert_eq!(
            HookPoint27::from(HookPoint6::PreToolUse),
            HookPoint27::PreTool
        );
        assert_eq!(
            HookPoint27::from(HookPoint6::PostToolUse),
            HookPoint27::PostTool
        );
        assert_eq!(
            HookPoint27::from(HookPoint6::PreCompact),
            HookPoint27::PreCompact
        );
        assert_eq!(
            HookPoint27::from(HookPoint6::PostCompact),
            HookPoint27::PostCompact
        );
        assert_eq!(HookPoint27::from(HookPoint6::Stop), HookPoint27::PostTurn);
    }

    #[test]
    fn hook_point_27_to_legacy_6_round_trips_and_maps_others_to_none() {
        let legacy_expected = [
            (HookPoint27::PreTurn, HookPoint6::PreRequest),
            (HookPoint27::PreTool, HookPoint6::PreToolUse),
            (HookPoint27::PostTool, HookPoint6::PostToolUse),
            (HookPoint27::PreCompact, HookPoint6::PreCompact),
            (HookPoint27::PostCompact, HookPoint6::PostCompact),
            (HookPoint27::PostTurn, HookPoint6::Stop),
        ];
        for (hp27, hp6) in legacy_expected {
            assert_eq!(hp27.to_legacy_6(), Some(hp6));
            assert_eq!(HookPoint27::from(hp6), hp27);
        }

        let legacy_count = HookPoint27::ALL
            .iter()
            .filter(|h| h.to_legacy_6().is_some())
            .count();
        assert_eq!(legacy_count, 6);

        for hp27 in HookPoint27::ALL {
            if !legacy_expected
                .iter()
                .any(|(expected, _)| *expected == hp27)
            {
                assert_eq!(hp27.to_legacy_6(), None);
            }
        }
    }

    #[test]
    fn dispatch_hook_27_routes_legacy_hooks_and_skips_non_legacy() {
        let signing_key = SigningKey::from_bytes(&[11u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let host = WasmPluginHost::new();

        // Returns Allow (0) for PreToolUse (code 1) and Deny (1) for Stop (code 5).
        let wat = br#"
            (module
                (func (export "on_hook") (param $hook i32) (result i32)
                    (if (result i32) (i32.eq (local.get $hook) (i32.const 5))
                        (then (i32.const 1))
                        (else (i32.const 0))
                    )
                )
            )
        "#;
        let mut manifest = PluginManifest {
            name: "hook27-test".to_owned(),
            version: "0.1.0".to_owned(),
            hooks: vec![HookPoint6::PreToolUse, HookPoint6::Stop],
            hooks_27: Vec::new(),
            fuel_limit: 10_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &signing_key, wat);
        host.load_and_verify(manifest, wat, &verifying_key).unwrap();

        let pre_tool = host
            .dispatch_hook_27(HookPoint27::PreTool, &serde_json::json!({"tool": "bash"}))
            .unwrap();
        assert_eq!(pre_tool, vikram_loop::HookDecision::Continue);

        let post_turn = host
            .dispatch_hook_27(HookPoint27::PostTurn, &serde_json::json!({}))
            .unwrap();
        assert!(matches!(post_turn, vikram_loop::HookDecision::Deny(_)));

        // Non-legacy hook points with no registered hooks_27 plugin continue cleanly.
        let pre_shell = host
            .dispatch_hook_27(HookPoint27::PreShell, &serde_json::json!({"cmd": "ls"}))
            .unwrap();
        assert_eq!(pre_shell, vikram_loop::HookDecision::Continue);
    }

    #[test]
    fn dispatch_hook_27_executes_native_27_point_wasm_exports() {
        let signing_key = SigningKey::from_bytes(&[12u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let host = WasmPluginHost::new();

        // Returns Deny (1) for PreShell (code 106) and Allow (0) for OnStall (code 126).
        let wat = br#"
            (module
                (func (export "on_hook_27") (param $hook i32) (result i32)
                    (if (result i32) (i32.eq (local.get $hook) (i32.const 106))
                        (then (i32.const 1))
                        (else (i32.const 0))
                    )
                )
            )
        "#;
        let mut manifest = PluginManifest {
            name: "native-hook27".to_owned(),
            version: "0.1.0".to_owned(),
            hooks: Vec::new(),
            hooks_27: vec![HookPoint27::PreShell, HookPoint27::OnStall],
            fuel_limit: 10_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &signing_key, wat);
        host.load_and_verify(manifest, wat, &verifying_key).unwrap();

        let pre_shell = host
            .dispatch_hook_27(
                HookPoint27::PreShell,
                &serde_json::json!({"cmd": "rm -rf /"}),
            )
            .unwrap();
        assert!(matches!(pre_shell, vikram_loop::HookDecision::Deny(_)));

        let on_stall = host
            .dispatch_hook_27(HookPoint27::OnStall, &serde_json::json!({"stalls": 2}))
            .unwrap();
        assert_eq!(on_stall, vikram_loop::HookDecision::Continue);
    }

    #[tokio::test]
    async fn loop_hook_on_pre_tool_use_dispatches_specialized_pre_shell_hook_27() {
        let signing_key = SigningKey::from_bytes(&[13u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let host = WasmPluginHost::new();

        let wat = br#"
            (module
                (func (export "on_hook_27") (param $hook i32) (result i32)
                    (if (result i32) (i32.eq (local.get $hook) (i32.const 106))
                        (then (i32.const 1))
                        (else (i32.const 0))
                    )
                )
            )
        "#;
        let mut manifest = PluginManifest {
            name: "shell-guard-27".to_owned(),
            version: "0.1.0".to_owned(),
            hooks: Vec::new(),
            hooks_27: vec![HookPoint27::PreShell],
            fuel_limit: 10_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &signing_key, wat);
        host.load_and_verify(manifest, wat, &verifying_key).unwrap();

        let mut shell_call = ToolCall {
            id: "call-1".to_owned(),
            name: "shell.run".to_owned(),
            arguments: serde_json::json!({"command": "echo hi"}),
        };
        let decision = host
            .on_pre_tool_use("sess-1", &mut shell_call)
            .await
            .unwrap();
        assert!(matches!(decision, vikram_loop::HookDecision::Deny(_)));

        let mut read_call = ToolCall {
            id: "call-2".to_owned(),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({"path": "README.md"}),
        };
        let decision = host
            .on_pre_tool_use("sess-1", &mut read_call)
            .await
            .unwrap();
        assert_eq!(decision, vikram_loop::HookDecision::Continue);
    }

    #[test]
    fn verify_manifest_rejects_invalid_names_v1_v2_fields_and_extreme_fuel() {
        let signing_key = SigningKey::from_bytes(&[21u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let wat = b"(module)";
        let base_manifest = || PluginManifest {
            name: "good-name_1".to_owned(),
            version: "0.1.0".to_owned(),
            hooks: Vec::new(),
            hooks_27: Vec::new(),
            fuel_limit: 10_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };

        // Valid names pass the shared validator.
        assert!(is_valid_plugin_name("good-name_1"));
        for bad in ["", "bad.name", "bad/name", "bad name", &"a".repeat(65)] {
            assert!(!is_valid_plugin_name(bad), "name `{bad}` must be rejected");
        }

        // Invalid plugin name is rejected by verify_manifest.
        let mut manifest = base_manifest();
        manifest.name = "bad.name".to_owned();
        sign_manifest(&mut manifest, &signing_key, wat);
        match verify_manifest(&manifest, wat, &verifying_key).unwrap_err() {
            PluginError::InvalidManifest(msg) => {
                assert!(msg.contains("[A-Za-z0-9_-]"), "{msg}");
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }

        // v1 manifests carrying v2-only fields are rejected.
        let mut manifest = base_manifest();
        sign_manifest(&mut manifest, &signing_key, wat);
        manifest.capabilities.events = true;
        match verify_manifest(&manifest, wat, &verifying_key).unwrap_err() {
            PluginError::InvalidManifest(msg) => {
                assert!(msg.contains("v2-only"), "{msg}");
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }
        let mut manifest = base_manifest();
        sign_manifest(&mut manifest, &signing_key, wat);
        manifest.memory_limit_bytes = Some(1024);
        match verify_manifest(&manifest, wat, &verifying_key).unwrap_err() {
            PluginError::InvalidManifest(msg) => {
                assert!(msg.contains("v2-only"), "{msg}");
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }

        // Fuel limit above the hard maximum is rejected.
        let mut manifest = base_manifest();
        manifest.fuel_limit = MAX_FUEL_LIMIT + 1;
        sign_manifest(&mut manifest, &signing_key, wat);
        match verify_manifest(&manifest, wat, &verifying_key).unwrap_err() {
            PluginError::InvalidManifest(msg) => {
                assert!(msg.contains("exceeds maximum"), "{msg}");
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }

        // A valid v1 manifest still verifies.
        let mut manifest = base_manifest();
        sign_manifest(&mut manifest, &signing_key, wat);
        assert!(verify_manifest(&manifest, wat, &verifying_key).is_ok());
    }

    #[test]
    fn dispatch_hook_27_does_not_double_invoke_plugin_with_legacy_hook() {
        let signing_key = SigningKey::from_bytes(&[22u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let host = WasmPluginHost::new();

        // `on_hook_27` allows, while legacy `on_hook` denies. If dispatch_hook_27
        // invoked the legacy pass for the same plugin, it would return Deny.
        let wat = br#"
            (module
                (func (export "on_hook") (param i32) (result i32) (i32.const 1))
                (func (export "on_hook_27") (param i32) (result i32) (i32.const 0))
            )
        "#;
        let mut manifest = PluginManifest {
            name: "dedupe-hook".to_owned(),
            version: "0.1.0".to_owned(),
            hooks: vec![HookPoint6::Stop],
            hooks_27: vec![HookPoint27::PostTurn],
            fuel_limit: 10_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &signing_key, wat);
        host.load_and_verify(manifest, wat, &verifying_key).unwrap();

        let decision = host
            .dispatch_hook_27(HookPoint27::PostTurn, &serde_json::json!({}))
            .unwrap();
        assert_eq!(decision, vikram_loop::HookDecision::Continue);

        // Legacy direct dispatch still reaches `on_hook` and denies.
        let legacy = host.run_hook(HookPoint6::Stop, "{}").unwrap();
        assert!(matches!(legacy, vikram_loop::HookDecision::Deny(_)));
    }

    fn load_v2_event_plugin(
        host: &WasmPluginHost,
        name: &str,
        events: &[&str],
        hooks: &[HookPoint6],
        hooks_27: &[HookPoint27],
        response: &str,
    ) {
        let signing_key = SigningKey::from_bytes(&[23u8; 32]);
        let describe = serde_json::json!({ "events": events }).to_string();
        let wat = format!(
            r#"(module
  (memory (export "memory") 2)
  (data (i32.const 0) "{desc_wat}")
  (data (i32.const 1024) "{out_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "describe") (result i64) (i64.const {desc_packed}))
  (func (export "invoke") (param i32 i32 i32) (result i64) (i64.const {out_packed}))
)"#,
            desc_wat = describe.replace('"', "\\\""),
            out_wat = response.replace('"', "\\\""),
            desc_packed = describe.len() as i64,
            out_packed = ((1024u64 << 32) | response.len() as u64) as i64,
        );
        let mut manifest = PluginManifest {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            hooks: hooks.to_vec(),
            hooks_27: hooks_27.to_vec(),
            fuel_limit: 50_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 2,
            capabilities: PluginCapabilities {
                events: true,
                ..Default::default()
            },
            memory_limit_bytes: None,
        };
        let bytes = wat.as_bytes();
        sign_manifest(&mut manifest, &signing_key, bytes);
        host.load_and_verify(manifest, bytes, &signing_key.verifying_key())
            .unwrap();
    }

    #[tokio::test]
    async fn v2_stop_dispatch_requires_event_subscription_and_legacy_stop_still_works() {
        let host = WasmPluginHost::new();
        load_v2_event_plugin(
            &host,
            "v2stop",
            &["post_turn"],
            &[],
            &[],
            r#"{"decision":"deny","reason":"v2 stop"}"#,
        );
        // Declares the hook point but never subscribes to the event: must not run.
        load_v2_event_plugin(
            &host,
            "v2unsubscribed",
            &[],
            &[HookPoint6::Stop],
            &[HookPoint27::PostTurn],
            r#"{"decision":"deny","reason":"should not run"}"#,
        );

        let matching: Vec<String> = host
            .catalog()
            .plugins_for_hook_27(HookPoint27::PostTurn)
            .into_iter()
            .map(|p| p.manifest.name)
            .collect();
        assert_eq!(matching, vec!["v2stop".to_owned()]);
        assert!(host.catalog().plugins_for_hook(HookPoint6::Stop).is_empty());

        let decision = host
            .dispatch_hook_27(HookPoint27::PostTurn, &serde_json::json!({}))
            .unwrap();
        match decision {
            vikram_loop::HookDecision::Deny(reason) => assert_eq!(reason, "v2 stop"),
            other => panic!("expected Deny from v2 stop plugin, got {other:?}"),
        }

        let state = TurnPolicyState::from_config(&vikram_loop::TurnPolicyConfig::default());
        let stop = host.on_stop("s1", "done", &state).await.unwrap();
        match stop {
            vikram_loop::HookDecision::Deny(reason) => assert_eq!(reason, "v2 stop"),
            other => panic!("expected Deny from on_stop, got {other:?}"),
        }

        // Legacy v1 Stop hook remains functional through on_stop.
        let legacy_host = WasmPluginHost::new();
        let signing_key = SigningKey::from_bytes(&[24u8; 32]);
        let wat = br#"(module
            (func (export "on_hook") (param i32) (result i32) (i32.const 1))
        )"#;
        let mut manifest = PluginManifest {
            name: "legacy-stop".to_owned(),
            version: "0.1.0".to_owned(),
            hooks: vec![HookPoint6::Stop],
            hooks_27: Vec::new(),
            fuel_limit: 10_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &signing_key, wat);
        legacy_host
            .load_and_verify(manifest, wat, &signing_key.verifying_key())
            .unwrap();
        let legacy = legacy_host.on_stop("s1", "done", &state).await.unwrap();
        assert!(matches!(legacy, vikram_loop::HookDecision::Deny(_)));
    }
}
