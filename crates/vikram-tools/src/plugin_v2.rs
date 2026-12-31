use crate::plugins::{
    HookDecision, HookExecutionResult, LoadedPlugin, PluginError, PluginManifest, WasmPluginHost,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use wasmi::{Caller, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder};

const MAX_LOG_LEN: usize = 4096;
const MAX_LOGS_PER_CALL: usize = 32;
const MAX_HOST_CALLS: usize = 32;
const MAX_DESC_BYTES: usize = 256 * 1024;
const MAX_TOOL_TEXT_BYTES: usize = 128 * 1024;
const MAX_HOST_READ_BYTES: usize = 256 * 1024;
const MAX_HOST_LIST_ENTRIES: usize = 512;
const DEFAULT_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
const HOST_CAPABILITIES: [&str; 4] = ["host.info", "fs.read", "fs.list", "fs.write"];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginRegistrations {
    #[serde(default)]
    pub tools: Vec<ToolRegistration>,
    #[serde(default)]
    pub skills: Vec<SkillRegistration>,
    #[serde(default)]
    pub commands: Vec<CommandRegistration>,
    #[serde(default)]
    pub agents: Vec<AgentRegistration>,
    #[serde(default)]
    pub config: Vec<ConfigKeyRegistration>,
    #[serde(default, alias = "hooks")]
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolRegistration {
    pub name: String,
    pub description: String,
    #[serde(default = "default_object_schema")]
    pub input_schema: serde_json::Value,
    #[serde(default)]
    pub output_schema: Option<serde_json::Value>,
    #[serde(default)]
    pub idempotent: bool,
    #[serde(default = "default_effect")]
    pub effect: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillRegistration {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandRegistration {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRegistration {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigKeyRegistration {
    pub key: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
}

fn default_object_schema() -> serde_json::Value {
    serde_json::json!({"type":"object","properties":{}})
}

fn default_effect() -> String {
    "mutating".to_owned()
}

impl PluginRegistrations {
    fn validate(&self, manifest: &PluginManifest) -> Result<(), PluginError> {
        let caps = &manifest.capabilities;
        if !self.tools.is_empty() && !caps.tools {
            return Err(PluginError::Registration(
                "plugin declares tools but capability `tools` is not enabled".to_owned(),
            ));
        }
        if !self.skills.is_empty() && !caps.skills {
            return Err(PluginError::Registration(
                "plugin declares skills but capability `skills` is not enabled".to_owned(),
            ));
        }
        if !self.commands.is_empty() && !caps.commands {
            return Err(PluginError::Registration(
                "plugin declares commands but capability `commands` is not enabled".to_owned(),
            ));
        }
        if !self.agents.is_empty() && !caps.agents {
            return Err(PluginError::Registration(
                "plugin declares agents but capability `agents` is not enabled".to_owned(),
            ));
        }
        if !self.config.is_empty() && !caps.config {
            return Err(PluginError::Registration(
                "plugin declares config but capability `config` is not enabled".to_owned(),
            ));
        }
        if !self.events.is_empty() && !caps.events {
            return Err(PluginError::Registration(
                "plugin declares events but capability `events` is not enabled".to_owned(),
            ));
        }

        for cap in &manifest.capabilities.host {
            if !HOST_CAPABILITIES.contains(&cap.as_str()) {
                return Err(PluginError::Registration(format!(
                    "unsupported host capability `{cap}`"
                )));
            }
        }

        let mut seen = BTreeSet::new();
        for tool in &self.tools {
            validate_name(&tool.name, "tool")?;
            let fq = format!("plugin.{}.{}", manifest.name, tool.name);
            if !seen.insert(fq.clone()) {
                return Err(PluginError::Registration(format!(
                    "duplicate tool registration `{fq}`"
                )));
            }
            if !tool.input_schema.is_object() {
                return Err(PluginError::Registration(format!(
                    "tool `{}` input_schema must be a JSON object",
                    tool.name
                )));
            }
            if let Some(out) = &tool.output_schema
                && !out.is_object()
            {
                return Err(PluginError::Registration(format!(
                    "tool `{}` output_schema must be a JSON object",
                    tool.name
                )));
            }
            match tool.effect.as_str() {
                "pure_read" | "idempotent_dry_run" | "mutating" => {}
                other => {
                    return Err(PluginError::Registration(format!(
                        "tool `{}` has invalid effect `{other}`",
                        tool.name
                    )));
                }
            }
        }
        let mut seen_skills = BTreeSet::new();
        for skill in &self.skills {
            validate_name(&skill.name, "skill")?;
            if !seen_skills.insert(skill.name.as_str()) {
                return Err(PluginError::Registration(format!(
                    "duplicate skill registration `{}`",
                    skill.name
                )));
            }
        }
        let mut seen_commands = BTreeSet::new();
        for cmd in &self.commands {
            validate_name(&cmd.name, "command")?;
            if !seen_commands.insert(cmd.name.as_str()) {
                return Err(PluginError::Registration(format!(
                    "duplicate command registration `{}`",
                    cmd.name
                )));
            }
        }
        let mut seen_agents = BTreeSet::new();
        for agent in &self.agents {
            validate_name(&agent.name, "agent")?;
            if !seen_agents.insert(agent.name.as_str()) {
                return Err(PluginError::Registration(format!(
                    "duplicate agent registration `{}`",
                    agent.name
                )));
            }
        }
        let mut seen_config = BTreeSet::new();
        for key in &self.config {
            if key.key.trim().is_empty() || key.key.len() > 128 {
                return Err(PluginError::Registration(
                    "config key must be non-empty and <= 128 chars".to_owned(),
                ));
            }
            if !seen_config.insert(key.key.as_str()) {
                return Err(PluginError::Registration(format!(
                    "duplicate config key registration `{}`",
                    key.key
                )));
            }
        }
        let mut seen_events = BTreeSet::new();
        for event in &self.events {
            if event.trim().is_empty() || event.len() > 128 {
                return Err(PluginError::Registration(
                    "event name must be non-empty and <= 128 chars".to_owned(),
                ));
            }
            if !seen_events.insert(event.as_str()) {
                return Err(PluginError::Registration(format!(
                    "duplicate event registration `{event}`"
                )));
            }
        }
        if manifest.api_version >= 2 && !manifest.hooks_27.is_empty() {
            let mut hooks = BTreeSet::new();
            for hook in &manifest.hooks_27 {
                if !hooks.insert(hook.as_str()) {
                    return Err(PluginError::Registration(format!(
                        "duplicate hook_27 declaration `{}`",
                        hook.as_str()
                    )));
                }
            }
        }
        Ok(())
    }
}

fn validate_name(name: &str, kind: &str) -> Result<(), PluginError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        return Err(PluginError::Registration(format!(
            "invalid {kind} name `{name}` (allowed: [a-zA-Z0-9._-], len 1..=64)"
        )));
    }
    Ok(())
}

#[derive(Clone)]
pub struct PluginV2 {
    manifest: PluginManifest,
    registrations: PluginRegistrations,
}

impl std::fmt::Debug for PluginV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginV2")
            .field("manifest", &self.manifest.name)
            .field("tools", &self.registrations.tools.len())
            .finish()
    }
}

impl PluginV2 {
    pub fn registrations(&self) -> &PluginRegistrations {
        &self.registrations
    }

    pub fn tool_registrations(&self) -> &[ToolRegistration] {
        &self.registrations.tools
    }

    pub fn skill_registrations(&self) -> &[SkillRegistration] {
        &self.registrations.skills
    }

    pub fn command_registrations(&self) -> &[CommandRegistration] {
        &self.registrations.commands
    }

    pub fn agent_registrations(&self) -> &[AgentRegistration] {
        &self.registrations.agents
    }

    pub fn config_registrations(&self) -> &[ConfigKeyRegistration] {
        &self.registrations.config
    }

    pub fn subscribes_to_event(&self, event: &str) -> bool {
        self.registrations.events.iter().any(|e| e == event)
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }
}

struct PendingCheckpoint {
    path: PathBuf,
    action: &'static str,
    prior_bytes: Option<Vec<u8>>,
}

struct HostState {
    logs: Vec<String>,
    emitted: Vec<String>,
    written_paths: Vec<PathBuf>,
    pending_checkpoints: Vec<PendingCheckpoint>,
    host_calls: usize,
    in_host_call: bool,
    plugin_name: String,
    effect: ToolEffectClass,
    capabilities: crate::plugins::PluginCapabilities,
    workspace_root: Option<PathBuf>,
    ctx: Option<ToolContext>,
    limits: StoreLimits,
}

impl HostState {
    fn new(manifest: &PluginManifest, ctx: Option<ToolContext>, effect: ToolEffectClass) -> Self {
        let workspace_root = ctx.as_ref().map(|c| c.workspace_root.clone());
        let memory_bytes = manifest
            .memory_limit_bytes
            .unwrap_or(DEFAULT_MEMORY_LIMIT_BYTES);
        let limits = StoreLimitsBuilder::new().memory_size(memory_bytes).build();
        Self {
            logs: Vec::new(),
            emitted: Vec::new(),
            written_paths: Vec::new(),
            pending_checkpoints: Vec::new(),
            host_calls: 0,
            in_host_call: false,
            plugin_name: manifest.name.clone(),
            effect,
            capabilities: manifest.capabilities.clone(),
            workspace_root,
            ctx,
            limits,
        }
    }
}

fn pack_ptr_len(ptr: i32, len: i32) -> i64 {
    ((ptr as u32 as u64) << 32 | (len as u32 as u64)) as i64
}

fn unpack_ptr_len(v: i64) -> (i32, i32) {
    let u = v as u64;
    let ptr = (u >> 32) as u32 as i32;
    let len = (u & 0xffff_ffff) as u32 as i32;
    (ptr, len)
}

fn read_guest_bytes(
    memory: &Memory,
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    len: i32,
    max: usize,
) -> Result<Vec<u8>, PluginError> {
    if ptr < 0 || len < 0 {
        return Err(PluginError::Registration(
            "guest pointer/len must be non-negative".to_owned(),
        ));
    }
    let len = len as usize;
    if len > max {
        return Err(PluginError::Registration(format!(
            "guest payload too large: {len} > {max}"
        )));
    }
    let mut buf = vec![0u8; len];
    memory
        .read(caller, ptr as usize, &mut buf)
        .map_err(|e| PluginError::Wasm(e.into()))?;
    Ok(buf)
}

fn read_guest_json(
    memory: &Memory,
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    len: i32,
    max: usize,
) -> Result<serde_json::Value, PluginError> {
    let bytes = read_guest_bytes(memory, caller, ptr, len, max)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| PluginError::Registration(format!("invalid JSON from guest: {e}")))
}

fn write_guest_bytes(
    caller: &mut Caller<'_, HostState>,
    memory: &Memory,
    bytes: &[u8],
) -> Result<i64, PluginError> {
    let len_i32 = i32::try_from(bytes.len()).map_err(|_| {
        PluginError::Registration("host response too large for guest memory".to_owned())
    })?;
    // alloc is required for host->guest responses.
    let alloc = caller
        .get_export("alloc")
        .and_then(|e| e.into_func())
        .ok_or_else(|| PluginError::Registration("guest missing `alloc` export".to_owned()))?
        .typed::<i32, i32>(&*caller)
        .map_err(PluginError::Wasm)?;
    let ptr = alloc
        .call(&mut *caller, len_i32)
        .map_err(PluginError::Wasm)?;
    if ptr < 0 {
        return Err(PluginError::Registration(
            "guest alloc returned negative pointer".to_owned(),
        ));
    }
    memory
        .write(&mut *caller, ptr as usize, bytes)
        .map_err(|e| PluginError::Wasm(e.into()))?;
    Ok(pack_ptr_len(ptr, len_i32))
}

fn make_store(
    engine: &Engine,
    manifest: &PluginManifest,
    ctx: Option<ToolContext>,
    effect: ToolEffectClass,
) -> Result<Store<HostState>, PluginError> {
    let mut store = Store::new(engine, HostState::new(manifest, ctx, effect));
    store
        .set_fuel(manifest.fuel_limit)
        .map_err(PluginError::Wasm)?;
    store.limiter(|s| &mut s.limits);
    Ok(store)
}

fn make_linker(engine: &Engine) -> Result<Linker<HostState>, PluginError> {
    let mut linker = <Linker<HostState>>::new(engine);

    linker
        .func_wrap(
            "vikram",
            "log",
            |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| {
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return;
                };
                let Ok(bytes) = read_guest_bytes(&mem, &mut caller, ptr, len, MAX_LOG_LEN) else {
                    return;
                };
                let msg = String::from_utf8_lossy(&bytes).into_owned();
                let state = caller.data_mut();
                if state.logs.len() < MAX_LOGS_PER_CALL {
                    state.logs.push(msg);
                }
            },
        )
        .map_err(PluginError::WasmLinker)?;

    linker
        .func_wrap(
            "vikram",
            "emit",
            |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| {
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return;
                };
                let Ok(bytes) = read_guest_bytes(&mem, &mut caller, ptr, len, MAX_LOG_LEN) else {
                    return;
                };
                let msg = String::from_utf8_lossy(&bytes).into_owned();
                let state = caller.data_mut();
                if state.emitted.len() < MAX_LOGS_PER_CALL {
                    state.emitted.push(msg);
                }
            },
        )
        .map_err(PluginError::WasmLinker)?;

    linker
        .func_wrap(
            "vikram",
            "call",
            |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| -> i64 {
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return 0;
                };
                if caller.data().in_host_call {
                    return 0;
                }
                let req = match read_guest_json(&mem, &mut caller, ptr, len, MAX_DESC_BYTES) {
                    Ok(v) => v,
                    Err(e) => {
                        let err = serde_json::json!({"ok": false, "error": e.to_string()});
                        let bytes = serde_json::to_vec(&err).unwrap_or_default();
                        caller.data_mut().in_host_call = true;
                        let packed = write_guest_bytes(&mut caller, &mem, &bytes).unwrap_or(0);
                        caller.data_mut().in_host_call = false;
                        return packed;
                    }
                };

                let Some(response) = dispatch_host_call(caller.data_mut(), &req) else {
                    return 0;
                };
                let bytes = serde_json::to_vec(&response).unwrap_or_else(|_| {
                    b"{\"ok\":false,\"error\":\"failed to serialize host response\"}".to_vec()
                });
                caller.data_mut().in_host_call = true;
                let packed = write_guest_bytes(&mut caller, &mem, &bytes).unwrap_or(0);
                caller.data_mut().in_host_call = false;
                packed
            },
        )
        .map_err(PluginError::WasmLinker)?;

    Ok(linker)
}

fn dispatch_host_call(state: &mut HostState, req: &serde_json::Value) -> Option<serde_json::Value> {
    if state.in_host_call || state.host_calls >= MAX_HOST_CALLS {
        return None;
    }
    state.host_calls += 1;
    state.in_host_call = true;
    let response = handle_host_call(state, req);
    state.in_host_call = false;
    Some(response)
}

fn handle_host_call(state: &mut HostState, req: &serde_json::Value) -> serde_json::Value {
    let cap = req
        .get("capability")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if cap.is_empty() {
        return serde_json::json!({"ok": false, "error": "missing capability"});
    }
    if !state.capabilities.host.iter().any(|c| c == &cap) {
        return serde_json::json!({"ok": false, "error": format!("capability `{cap}` not declared")});
    }
    let Some(ctx) = state.ctx.clone() else {
        return serde_json::json!({"ok": false, "error": "host capability calls require an active tool context"});
    };
    if ctx.lease.is_expired(vikram_kernel::now_ms()) {
        return serde_json::json!({"ok": false, "error": "capability lease expired"});
    }
    let Some(workspace_root) = state.workspace_root.clone() else {
        return serde_json::json!({"ok": false, "error": "workspace root unavailable"});
    };

    match cap.as_str() {
        "host.info" => serde_json::json!({
            "ok": true,
            "plugin": state.plugin_name,
            "workspace_root": workspace_root.display().to_string(),
            "session_id": ctx.session_id,
        }),
        "fs.read" => host_fs_read(&ctx, &workspace_root, req),
        "fs.list" => host_fs_list(&ctx, &workspace_root, req),
        "fs.write" => {
            let res = host_fs_write(state, &ctx, &workspace_root, req);
            if res.get("ok").and_then(|v| v.as_bool()) == Some(true)
                && let Some(p) = res.get("resolved_path").and_then(|v| v.as_str())
            {
                state.written_paths.push(PathBuf::from(p));
            }
            if let serde_json::Value::Object(mut m) = res {
                m.remove("resolved_path");
                serde_json::Value::Object(m)
            } else {
                res
            }
        }
        _ => serde_json::json!({"ok": false, "error": format!("unsupported capability `{cap}`")}),
    }
}

fn host_fs_read(
    ctx: &ToolContext,
    workspace_root: &Path,
    req: &serde_json::Value,
) -> serde_json::Value {
    let Some(path) = req.get("path").and_then(|v| v.as_str()) else {
        return serde_json::json!({"ok": false, "error": "fs.read requires `path`"});
    };
    if !ctx.lease.allows_tool("fs.read") {
        return serde_json::json!({"ok": false, "error": "lease denies fs.read"});
    }
    let resolved = match crate::fs::resolve_workspace_path(path, workspace_root) {
        Ok(p) => p,
        Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}),
    };
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(e) => return serde_json::json!({"ok": false, "error": format!("read failed: {e}")}),
    };
    if !meta.is_file() {
        return serde_json::json!({"ok": false, "error": "fs.read only supports regular files"});
    }
    if meta.len() > MAX_HOST_READ_BYTES as u64 {
        return serde_json::json!({"ok": false, "error": "file too large for host.fs.read"});
    }
    let bytes = match read_bounded_file(&resolved, MAX_HOST_READ_BYTES) {
        Ok(b) => b,
        Err(e) => return serde_json::json!({"ok": false, "error": format!("read failed: {e}")}),
    };
    if let Err(e) = ctx.stamps.record_read(&ctx.session_id, &resolved) {
        return serde_json::json!({"ok": false, "error": format!("failed to record file stamp: {e}")});
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    serde_json::json!({"ok": true, "path": path, "text": text})
}

fn read_bounded_file(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file too large",
        ));
    }
    Ok(bytes)
}

fn host_fs_list(
    ctx: &ToolContext,
    workspace_root: &Path,
    req: &serde_json::Value,
) -> serde_json::Value {
    let path = req.get("path").and_then(|v| v.as_str()).unwrap_or(".");
    if !ctx.lease.allows_tool("fs.list") {
        return serde_json::json!({"ok": false, "error": "lease denies fs.list"});
    }
    let resolved = match crate::fs::resolve_workspace_path(path, workspace_root) {
        Ok(p) => p,
        Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}),
    };
    let rd = match std::fs::read_dir(&resolved) {
        Ok(r) => r,
        Err(e) => return serde_json::json!({"ok": false, "error": format!("list failed: {e}")}),
    };
    let mut entries = Vec::new();
    for entry in rd.flatten() {
        if entries.len() >= MAX_HOST_LIST_ENTRIES {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let full = resolved.join(&name);
        if crate::protected_paths::is_protected_path(&full) {
            continue;
        }
        let is_dir = std::fs::metadata(&full)
            .map(|m| m.is_dir())
            .unwrap_or_else(|_| entry.file_type().map(|t| t.is_dir()).unwrap_or(false));
        entries.push(serde_json::json!({"name": name, "is_dir": is_dir}));
    }
    entries.sort_by(|a, b| {
        a.get("name")
            .and_then(|v| v.as_str())
            .cmp(&b.get("name").and_then(|v| v.as_str()))
    });
    serde_json::json!({"ok": true, "path": path, "entries": entries})
}

fn host_fs_write(
    state: &mut HostState,
    ctx: &ToolContext,
    workspace_root: &Path,
    req: &serde_json::Value,
) -> serde_json::Value {
    if !matches!(state.effect, ToolEffectClass::Mutating) {
        return serde_json::json!({"ok": false, "error": "fs.write denied for non-mutating tool"});
    }
    let Some(path) = req.get("path").and_then(|v| v.as_str()) else {
        return serde_json::json!({"ok": false, "error": "fs.write requires `path`"});
    };
    let Some(content) = req.get("content").and_then(|v| v.as_str()) else {
        return serde_json::json!({"ok": false, "error": "fs.write requires string `content`"});
    };
    if !ctx.lease.allows_tool("fs.write") {
        return serde_json::json!({"ok": false, "error": "lease denies fs.write"});
    }
    let resolved = match crate::fs::resolve_workspace_path(path, workspace_root) {
        Ok(p) => p,
        Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}),
    };
    if crate::protected_paths::is_protected_path(&resolved) {
        return serde_json::json!({"ok": false, "error": "protected path"});
    }
    if let Err(e) = crate::fs::check_lease_write(&ctx.lease, &resolved) {
        return serde_json::json!({"ok": false, "error": e.to_string()});
    }
    if let Some(parent) = resolved.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return serde_json::json!({"ok": false, "error": format!("failed to create parent directory: {e}")});
    }
    // Re-resolve after creating parents so a concurrently introduced symlink cannot redirect the write.
    let resolved = match crate::fs::resolve_workspace_path(path, workspace_root) {
        Ok(p) if p == resolved => p,
        Ok(_) => {
            return serde_json::json!({"ok": false, "error": "resolved path changed during write"});
        }
        Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}),
    };
    let exists = resolved.exists();
    let mut prior_bytes = None;
    let mut preserve_perms = None;
    if exists {
        let meta = match std::fs::metadata(&resolved) {
            Ok(m) => m,
            Err(e) => {
                return serde_json::json!({"ok": false, "error": format!("metadata failed: {e}")});
            }
        };
        if !meta.is_file() {
            return serde_json::json!({"ok": false, "error": "fs.write only supports regular files"});
        }
        let fresh = match ctx.stamps.check_fresh(&ctx.session_id, &resolved) {
            Ok(v) => v,
            Err(e) => {
                return serde_json::json!({"ok": false, "error": format!("stamp check failed: {e}")});
            }
        };
        if !fresh {
            return serde_json::json!({
                "ok": false,
                "error": format!("stale write rejected for `{path}`: read file first or re-read after external modification")
            });
        }
        if meta.len() > MAX_CHECKPOINT_BYTES {
            return serde_json::json!({
                "ok": false,
                "error": "existing file too large to overwrite safely through plugin host"
            });
        }
        prior_bytes = match std::fs::read(&resolved) {
            Ok(b) => Some(b),
            Err(e) => {
                return serde_json::json!({"ok": false, "error": format!("failed reading prior content: {e}")});
            }
        };
        preserve_perms = Some(meta.permissions());
    }

    let write_result = (|| -> Result<(), String> {
        let parent = resolved
            .parent()
            .ok_or_else(|| "path has no parent directory".to_owned())?;
        let file_name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        let tmp = parent.join(format!(
            ".{file_name}.vikram-plugin-tmp-{}",
            uuid::Uuid::new_v4()
        ));
        let result = (|| -> Result<(), String> {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| e.to_string())?;
            f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            if let Some(perms) = preserve_perms {
                std::fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
            }
            std::fs::rename(&tmp, &resolved).map_err(|e| e.to_string())?;
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    })();
    if let Err(e) = write_result {
        return serde_json::json!({"ok": false, "error": format!("write failed: {e}")});
    }
    if let Err(e) = ctx.stamps.record_read(&ctx.session_id, &resolved) {
        return serde_json::json!({"ok": false, "error": format!("failed to record file stamp: {e}")});
    }
    state.pending_checkpoints.push(PendingCheckpoint {
        path: resolved.clone(),
        action: "write",
        prior_bytes,
    });
    serde_json::json!({"ok": true, "path": path, "bytes": content.len(), "resolved_path": resolved.display().to_string()})
}

fn read_packed_json(
    memory: &Memory,
    store: &mut Store<HostState>,
    packed: i64,
    max: usize,
) -> Result<serde_json::Value, PluginError> {
    let (ptr, len) = unpack_ptr_len(packed);
    if ptr < 0 || len < 0 {
        return Err(PluginError::Registration(
            "negative guest ptr/len".to_owned(),
        ));
    }
    let len_us = len as usize;
    if len_us == 0 {
        return Ok(serde_json::Value::Null);
    }
    if len_us > max {
        return Err(PluginError::Registration(format!(
            "guest response too large: {len_us} > {max}"
        )));
    }
    let mut buf = vec![0u8; len_us];
    memory
        .read(&mut *store, ptr as usize, &mut buf)
        .map_err(|e| PluginError::Wasm(e.into()))?;
    serde_json::from_slice(&buf)
        .map_err(|e| PluginError::Registration(format!("invalid JSON response from guest: {e}")))
}

fn write_guest_json_arg(
    memory: &Memory,
    store: &mut Store<HostState>,
    instance: &wasmi::Instance,
    value: &serde_json::Value,
    max: usize,
) -> Result<(i32, i32), PluginError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| PluginError::Registration(format!("failed serializing guest arg: {e}")))?;
    if bytes.len() > max {
        return Err(PluginError::Registration("guest arg too large".to_owned()));
    }
    let len_i32 = i32::try_from(bytes.len())
        .map_err(|_| PluginError::Registration("guest arg len overflow".to_owned()))?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&*store, "alloc")
        .map_err(|_| PluginError::Registration("guest missing `alloc` export".to_owned()))?;
    let ptr = alloc
        .call(&mut *store, len_i32)
        .map_err(PluginError::Wasm)?;
    if ptr < 0 {
        return Err(PluginError::Registration(
            "guest alloc returned negative ptr".to_owned(),
        ));
    }
    memory
        .write(&mut *store, ptr as usize, &bytes)
        .map_err(|e| PluginError::Wasm(e.into()))?;
    Ok((ptr, len_i32))
}

pub fn handshake_v2(
    host: &WasmPluginHost,
    manifest: &PluginManifest,
    module: &Arc<Module>,
) -> Result<PluginV2, PluginError> {
    let engine = host.engine();
    let mut store = make_store(engine, manifest, None, ToolEffectClass::PureRead)?;
    let linker = make_linker(engine)?;
    let instance = linker.instantiate_and_start(&mut store, module)?;

    let describe = instance
        .get_typed_func::<(), i64>(&store, "describe")
        .map_err(|_| PluginError::Registration("v2 plugin missing `describe` export".to_owned()))?;
    let _invoke = instance
        .get_typed_func::<(i32, i32, i32), i64>(&store, "invoke")
        .map_err(|_| PluginError::Registration("v2 plugin missing `invoke` export".to_owned()))?;
    let _alloc = instance
        .get_typed_func::<i32, i32>(&store, "alloc")
        .map_err(|_| PluginError::Registration("v2 plugin missing `alloc` export".to_owned()))?;
    let memory = instance
        .get_memory(&store, "memory")
        .ok_or_else(|| PluginError::Registration("v2 plugin missing `memory` export".to_owned()))?;
    let packed = describe.call(&mut store, ()).map_err(map_wasm_error)?;

    let value = read_packed_json(&memory, &mut store, packed, MAX_DESC_BYTES)?;
    let registrations: PluginRegistrations = serde_json::from_value(value)
        .map_err(|e| PluginError::Registration(format!("invalid describe() payload: {e}")))?;
    registrations.validate(manifest)?;

    Ok(PluginV2 {
        manifest: manifest.clone(),
        registrations,
    })
}

fn map_wasm_error(err: wasmi::Error) -> PluginError {
    if err.as_trap_code() == Some(wasmi::TrapCode::OutOfFuel) {
        return PluginError::Registration("plugin fuel exhausted".to_owned());
    }
    PluginError::Wasm(err)
}

fn decision_from_json(value: &serde_json::Value, plugin_name: &str) -> HookDecision {
    let obj = value.as_object();
    let decision = obj
        .and_then(|o| o.get("decision"))
        .and_then(|v| v.as_str())
        .unwrap_or("allow");
    match decision {
        "allow" | "continue" | "ok" => HookDecision::Allow,
        "deny" | "block" => HookDecision::Deny {
            reason: obj
                .and_then(|o| o.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or(plugin_name)
                .to_owned(),
        },
        "annotate" | "modify" => HookDecision::Annotate,
        _ => HookDecision::Deny {
            reason: format!("plugin `{plugin_name}` returned unknown decision `{decision}`"),
        },
    }
}

pub fn invoke_v2_event(
    host: &WasmPluginHost,
    plugin: &LoadedPlugin,
    event: &str,
    payload: &serde_json::Value,
    ctx: Option<&ToolContext>,
) -> Result<HookExecutionResult, PluginError> {
    if plugin.v2.is_none() {
        return Err(PluginError::Registration("plugin is not v2".to_owned()));
    }
    let engine = host.engine();
    let mut store = make_store(
        engine,
        &plugin.manifest,
        ctx.cloned(),
        ToolEffectClass::PureRead,
    )?;
    let linker = make_linker(engine)?;
    let instance = linker.instantiate_and_start(&mut store, &plugin.module)?;

    let invoke = instance
        .get_typed_func::<(i32, i32, i32), i64>(&store, "invoke")
        .map_err(|_| PluginError::Registration("v2 plugin missing `invoke` export".to_owned()))?;
    let memory = instance
        .get_memory(&store, "memory")
        .ok_or_else(|| PluginError::Registration("v2 plugin missing `memory` export".to_owned()))?;

    let arg = serde_json::json!({"event": event, "payload": payload});
    let (ptr, len) = write_guest_json_arg(&memory, &mut store, &instance, &arg, MAX_DESC_BYTES)?;
    let packed = invoke
        .call(&mut store, (0, ptr, len))
        .map_err(map_wasm_error)?;
    let value = read_packed_json(&memory, &mut store, packed, MAX_DESC_BYTES)?;

    let mut logs = std::mem::take(&mut store.data_mut().logs);
    let emitted = std::mem::take(&mut store.data_mut().emitted);
    logs.extend(emitted);
    let decision = decision_from_json(&value, &plugin.manifest.name);
    let fuel_remaining = store.get_fuel().unwrap_or(0);
    let fuel_consumed = plugin.manifest.fuel_limit.saturating_sub(fuel_remaining);
    Ok(HookExecutionResult {
        decision,
        logs,
        fuel_consumed,
        fuel_remaining,
    })
}

pub async fn invoke_v2_tool(
    host: &WasmPluginHost,
    plugin: &LoadedPlugin,
    tool_name: &str,
    input: &serde_json::Value,
    ctx: &ToolContext,
    effect: ToolEffectClass,
) -> Result<(ToolOutput, Vec<PathBuf>), ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if plugin.v2.as_ref().is_none() {
        return Err(ToolError::ExecutionFailed("plugin is not v2".to_owned()));
    }
    let engine = host.engine();
    let mut store = make_store(engine, &plugin.manifest, Some(ctx.clone()), effect)
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
    let linker = make_linker(engine).map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
    let instance = linker
        .instantiate_and_start(&mut store, &plugin.module)
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

    let invoke = instance
        .get_typed_func::<(i32, i32, i32), i64>(&store, "invoke")
        .map_err(|_| ToolError::ExecutionFailed("v2 plugin missing `invoke` export".to_owned()))?;
    let memory = instance.get_memory(&store, "memory").ok_or_else(|| {
        ToolError::ExecutionFailed("v2 plugin missing `memory` export".to_owned())
    })?;

    let arg = serde_json::json!({"tool": tool_name, "input": input});
    let (ptr, len) = write_guest_json_arg(&memory, &mut store, &instance, &arg, MAX_DESC_BYTES)
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
    let invoke_result = invoke.call(&mut store, (1, ptr, len));

    let pending = std::mem::take(&mut store.data_mut().pending_checkpoints);
    let mut checkpoint_failures = Vec::new();
    for checkpoint in &pending {
        if let Err(err) = crate::checkpoint::try_record_file_snapshot_from_bytes(
            ctx,
            &checkpoint.path,
            checkpoint.action,
            checkpoint.prior_bytes.as_deref(),
        )
        .await
        {
            checkpoint_failures.push(match err {
                ToolError::ExecutionFailed(msg) => msg,
                other => other.to_string(),
            });
        }
    }
    let mut host_written = std::mem::take(&mut store.data_mut().written_paths);
    host_written.sort();
    host_written.dedup();

    let invoke_outcome = invoke_result.map_err(|e| match e.as_trap_code() {
        Some(wasmi::TrapCode::OutOfFuel) => {
            ToolError::ExecutionFailed("plugin fuel exhausted".to_owned())
        }
        _ => ToolError::ExecutionFailed(format!("plugin invoke failed: {e}")),
    });
    if !checkpoint_failures.is_empty() {
        let detail = checkpoint_failures.join("; ");
        let base = format!(
            "file mutation applied but checkpoint persistence failed for {} pending snapshot(s): {detail}",
            checkpoint_failures.len()
        );
        return Err(ToolError::ExecutionFailed(match invoke_outcome {
            Ok(_) => base,
            Err(invoke_err) => {
                let invoke_message = match invoke_err {
                    ToolError::ExecutionFailed(msg) => msg,
                    other => other.to_string(),
                };
                format!("{base}; plugin also failed: {invoke_message}")
            }
        }));
    }
    let packed = invoke_outcome?;
    let value = read_packed_json(&memory, &mut store, packed, MAX_TOOL_TEXT_BYTES)
        .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

    let obj = value.as_object().cloned().unwrap_or_default();
    let is_error = obj
        .get("is_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let text = obj
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
        .unwrap_or_else(|| value.to_string());
    if text.len() > MAX_TOOL_TEXT_BYTES {
        return Err(ToolError::ExecutionFailed(
            "plugin tool output exceeded size limit".to_owned(),
        ));
    }

    // Guest-reported `edited_paths` are advisory and ignored for provenance; only
    // paths actually written through the host capability count as edits.
    let edited = host_written;
    if !edited.is_empty() && !matches!(effect, ToolEffectClass::Mutating) {
        return Err(ToolError::CapabilityDenied(
            "non-mutating plugin tool attempted to edit files".to_owned(),
        ));
    }

    let out = if is_error {
        ToolOutput::error(text)
    } else {
        ToolOutput::ok(text)
    };
    Ok((out.with_edited_paths(edited.clone()), edited))
}

#[derive(Clone)]
pub struct PluginTool {
    cached_name: String,
    cached_description: String,
    registration: ToolRegistration,
    host: WasmPluginHost,
    plugin: LoadedPlugin,
}

impl PluginTool {
    pub fn new(host: WasmPluginHost, plugin: LoadedPlugin, registration: ToolRegistration) -> Self {
        let cached_name = format!("plugin.{}.{}", plugin.manifest.name, registration.name);
        let cached_description = registration.description.clone();
        Self {
            cached_name,
            cached_description,
            registration,
            host,
            plugin,
        }
    }

    fn effect(&self) -> ToolEffectClass {
        match self.registration.effect.as_str() {
            "pure_read" => ToolEffectClass::PureRead,
            "idempotent_dry_run" => ToolEffectClass::IdempotentDryRun,
            _ => ToolEffectClass::Mutating,
        }
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn name(&self) -> &str {
        &self.cached_name
    }

    fn description(&self) -> &str {
        &self.cached_description
    }

    fn input_schema(&self) -> serde_json::Value {
        self.registration.input_schema.clone()
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.registration.output_schema.clone()
    }

    fn idempotent_hint(&self) -> bool {
        self.registration.idempotent
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        self.effect()
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        Some(self.cached_name.clone())
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let (out, _edited) = invoke_v2_tool(
            &self.host,
            &self.plugin,
            &self.registration.name,
            &input,
            &ctx,
            self.effect(),
        )
        .await?;
        Ok(out)
    }
}

pub fn collect_plugin_tools(host: &WasmPluginHost, plugin: &LoadedPlugin) -> Vec<PluginTool> {
    let Some(v2) = plugin.v2.as_ref() else {
        return Vec::new();
    };
    v2.tool_registrations()
        .iter()
        .cloned()
        .map(|reg| PluginTool::new(host.clone(), plugin.clone(), reg))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{PluginCapabilities, PluginManifest, WasmPluginHost, sign_manifest};
    use ed25519_dalek::SigningKey;

    fn test_manifest(name: &str, caps: PluginCapabilities) -> (PluginManifest, SigningKey) {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let manifest = PluginManifest {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            hooks: Vec::new(),
            hooks_27: Vec::new(),
            fuel_limit: 50_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 2,
            capabilities: caps,
            memory_limit_bytes: None,
        };
        (manifest, signing_key)
    }

    fn make_plugin(
        wat: &str,
        manifest: &mut PluginManifest,
        signing_key: &SigningKey,
        host: &WasmPluginHost,
    ) -> LoadedPlugin {
        let bytes = wat.as_bytes();
        sign_manifest(manifest, signing_key, bytes);
        host.compile_verified(manifest.clone(), bytes, &signing_key.verifying_key())
            .unwrap()
    }

    #[test]
    fn handshake_empty_registrations() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            events: true,
            ..Default::default()
        };
        let (mut manifest, sk) = test_manifest("demo", caps);
        // JSON: {"events":["PreTurn"]} (len 23)
        let wat = r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{\"events\":[\"PreTurn\"]}")
  (func (export "alloc") (param i32) (result i32) i32.const 1024)
  (func (export "describe") (result i64) i64.const 22)
  (func (export "invoke") (param i32 i32 i32) (result i64) i64.const 0)
)"#;
        let plugin = make_plugin(wat, &mut manifest, &sk, &host);
        let v2 = plugin.v2.as_ref().unwrap();
        assert!(v2.subscribes_to_event("PreTurn"));
    }

    #[test]
    fn handshake_rejects_undeclared_tool_capability() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities::default(); // tools not enabled
        let (mut manifest, sk) = test_manifest("bad", caps);
        // {"tools":[{"name":"echo","description":"Echo","input_schema":{"type":"object"}}]}
        let wat = r#"(module
  (memory (export "memory") 2)
  (data (i32.const 0) "{\"tools\":[{\"name\":\"echo\",\"description\":\"Echo\",\"input_schema\":{\"type\":\"object\"}}]}")
  (func (export "alloc") (param i32) (result i32) i32.const 2048)
  (func (export "describe") (result i64) i64.const 81)
  (func (export "invoke") (param i32 i32 i32) (result i64) i64.const 0)
)"#;
        let bytes = wat.as_bytes();
        sign_manifest(&mut manifest, &sk, bytes);
        let err = host
            .compile_verified(manifest, bytes, &sk.verifying_key())
            .unwrap_err();
        assert!(matches!(err, PluginError::Registration(_)));
    }

    #[tokio::test]
    async fn v2_event_invoke_returns_allow() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            events: true,
            ..Default::default()
        };
        let (mut manifest, sk) = test_manifest("evt", caps);
        // describe: {"events":["PreTurn"]} len 23
        // invoke returns ptr=100,len=16 => {"decision":"allow"} is 20 chars; easier use 0,0 and treat as null => allow
        let wat = r#"(module
  (memory (export "memory") 2)
  (data (i32.const 0) "{\"events\":[\"PreTurn\"]}")
  (func (export "alloc") (param i32) (result i32) i32.const 1024)
  (func (export "describe") (result i64) i64.const 22)
  (func (export "invoke") (param i32 i32 i32) (result i64) i64.const 0)
)"#;
        let plugin = make_plugin(wat, &mut manifest, &sk, &host);
        let res = host
            .invoke_v2_event(&plugin, "PreTurn", &serde_json::json!({}), None)
            .unwrap();
        assert!(matches!(res.decision, HookDecision::Allow));
    }

    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn test_ctx(workspace: &Path, lease: CapabilityLease) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        ToolContext {
            session_id: "ses-plugin-v2".to_owned(),
            step_seq: 1,
            workspace_root: workspace.to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved: true,
        }
    }

    #[tokio::test]
    async fn host_capability_calls_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::write(workspace.join("note.txt"), "hello").unwrap();
        let now = now_ms();
        let open_lease = CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![workspace.to_path_buf()],
            false,
            1,
        );

        // Undeclared host capability is denied.
        let mut manifest = test_manifest(
            "p",
            PluginCapabilities {
                tools: true,
                ..Default::default()
            },
        )
        .0;
        let mut state = HostState::new(
            &manifest,
            Some(test_ctx(workspace, open_lease.clone()).await),
            ToolEffectClass::PureRead,
        );
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability":"fs.read","path":"note.txt"}),
        );
        assert_eq!(res["ok"], false, "undeclared fs.read must be denied: {res}");

        // Declared fs.read works inside the workspace when the lease allows it.
        manifest.capabilities.host = vec!["fs.read".to_owned(), "fs.write".to_owned()];
        let mut state = HostState::new(
            &manifest,
            Some(test_ctx(workspace, open_lease.clone()).await),
            ToolEffectClass::PureRead,
        );
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability":"fs.read","path":"note.txt"}),
        );
        assert_eq!(res["ok"], true, "declared fs.read should succeed: {res}");
        assert_eq!(res["text"], "hello");

        // Path traversal outside the workspace is refused.
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability":"fs.read","path":"../secret"}),
        );
        assert_eq!(res["ok"], false, "workspace escape must be denied: {res}");

        // Tool lease that disallows fs.read denies it.
        let narrow_lease = CapabilityLease::new_root(
            now,
            now + 60_000,
            Some(std::collections::HashSet::new()),
            Vec::new(),
            false,
            1,
        );
        let mut state = HostState::new(
            &manifest,
            Some(test_ctx(workspace, narrow_lease).await),
            ToolEffectClass::PureRead,
        );
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability":"fs.read","path":"note.txt"}),
        );
        assert_eq!(res["ok"], false, "lease denial must fail closed: {res}");

        // fs.write from a pure_read tool is refused even when declared and leased.
        let mut state = HostState::new(
            &manifest,
            Some(test_ctx(workspace, open_lease.clone()).await),
            ToolEffectClass::PureRead,
        );
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability":"fs.write","path":"out.txt","content":"x"}),
        );
        assert_eq!(res["ok"], false, "pure_read fs.write must be denied: {res}");
        assert!(!workspace.join("out.txt").exists());

        // fs.write succeeds for a mutating tool with a writable lease root.
        let mut state = HostState::new(
            &manifest,
            Some(test_ctx(workspace, open_lease).await),
            ToolEffectClass::Mutating,
        );
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability":"fs.write","path":"out.txt","content":"yes"}),
        );
        assert_eq!(res["ok"], true, "mutating fs.write should succeed: {res}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("out.txt")).unwrap(),
            "yes"
        );
        assert!(state.written_paths.iter().any(|p| p.ends_with("out.txt")));
    }

    #[tokio::test]
    async fn invoke_v2_tool_fuel_exhaustion_is_an_error() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            tools: true,
            ..Default::default()
        };
        let (mut manifest, sk) = test_manifest("fuel", caps);
        manifest.fuel_limit = 1_000;
        let reg = r#"{"tools":[{"name":"spin","description":"spins","input_schema":{"type":"object"},"effect":"pure_read","idempotent":true}]}"#;
        let wat = format!(
            r#"(module
  (memory (export "memory") 2)
  (data (i32.const 0) "{reg_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "describe") (result i64) (i64.const {reg_len}))
  (func (export "invoke") (param i32 i32 i32) (result i64)
    (loop $l (br $l))
    (i64.const 0))
)"#,
            reg_len = reg.len(),
            reg_wat = reg.replace('"', "\\\"")
        );
        let plugin = make_plugin(&wat, &mut manifest, &sk, &host);
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let lease = CapabilityLease::new_root(now, now + 60_000, None, vec![], false, 1);
        let ctx = test_ctx(dir.path(), lease).await;
        let err = invoke_v2_tool(
            &host,
            &plugin,
            "spin",
            &serde_json::json!({}),
            &ctx,
            ToolEffectClass::PureRead,
        )
        .await
        .expect_err("fuel exhaustion must be a tool error");
        match err {
            ToolError::ExecutionFailed(msg) => {
                assert!(msg.contains("fuel exhausted"), "unexpected error: {msg}");
            }
            other => panic!("expected ExecutionFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn registered_tool_maps_effect_and_idempotency() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            tools: true,
            ..Default::default()
        };
        let (mut manifest, sk) = test_manifest("demo", caps);
        let reg = r#"{"tools":[{"name":"echo","description":"Echo","input_schema":{"type":"object"},"output_schema":{"type":"string"},"effect":"pure_read","idempotent":true}]}"#;
        let wat = format!(
            r#"(module
  (memory (export "memory") 2)
  (data (i32.const 0) "{reg_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "describe") (result i64) (i64.const {reg_len}))
  (func (export "invoke") (param i32 i32 i32) (result i64) (i64.const 0))
)"#,
            reg_len = reg.len(),
            reg_wat = reg.replace('"', "\\\"")
        );
        let plugin = make_plugin(&wat, &mut manifest, &sk, &host);
        let tools = collect_plugin_tools(&host, &plugin);
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name(), "plugin.demo.echo");
        assert_eq!(
            tool.effect_class(&serde_json::json!({})),
            ToolEffectClass::PureRead
        );
        assert!(tool.idempotent_hint());
        assert!(tool.output_schema().is_some());
        assert_eq!(
            tool.conflict_key(&serde_json::json!({})).as_deref(),
            Some("plugin.demo.echo")
        );
    }

    #[test]
    fn handshake_rejects_missing_invoke_or_alloc_exports() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            events: true,
            ..Default::default()
        };
        let desc = r#"{"events":["pre_turn"]}"#;

        // Missing `invoke`.
        let (mut manifest, sk) = test_manifest("noinvoke", caps.clone());
        let wat = format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{desc_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 1024)
  (func (export "describe") (result i64) (i64.const {desc_len}))
)"#,
            desc_wat = desc.replace('"', "\\\""),
            desc_len = desc.len(),
        );
        let bytes = wat.as_bytes();
        sign_manifest(&mut manifest, &sk, bytes);
        let err = host
            .compile_verified(manifest, bytes, &sk.verifying_key())
            .unwrap_err();
        match err {
            PluginError::Registration(msg) => assert!(msg.contains("invoke"), "{msg}"),
            other => panic!("expected registration error, got {other:?}"),
        }

        // Missing `alloc`.
        let (mut manifest, sk) = test_manifest("noalloc", caps);
        let wat = format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{desc_wat}")
  (func (export "describe") (result i64) (i64.const {desc_len}))
  (func (export "invoke") (param i32 i32 i32) (result i64) i64.const 0)
)"#,
            desc_wat = desc.replace('"', "\\\""),
            desc_len = desc.len(),
        );
        let bytes = wat.as_bytes();
        sign_manifest(&mut manifest, &sk, bytes);
        let err = host
            .compile_verified(manifest, bytes, &sk.verifying_key())
            .unwrap_err();
        match err {
            PluginError::Registration(msg) => assert!(msg.contains("alloc"), "{msg}"),
            other => panic!("expected registration error, got {other:?}"),
        }
    }

    #[test]
    fn registrations_validate_host_capabilities_and_duplicates() {
        let mut manifest = test_manifest(
            "validate",
            PluginCapabilities {
                tools: true,
                events: true,
                ..Default::default()
            },
        )
        .0;

        let mut regs = PluginRegistrations::default();
        regs.tools.push(ToolRegistration {
            name: "echo".to_owned(),
            description: "Echo".to_owned(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            idempotent: true,
            effect: "pure_read".to_owned(),
        });
        regs.events.push("pre_turn".to_owned());
        assert!(regs.validate(&manifest).is_ok());

        // Unknown host capability.
        manifest.capabilities.host = vec!["fs.delete".to_owned()];
        let err = regs.validate(&manifest).unwrap_err();
        match err {
            PluginError::Registration(msg) => {
                assert!(msg.contains("unsupported host capability"), "{msg}");
            }
            other => panic!("expected registration error, got {other:?}"),
        }
        manifest.capabilities.host.clear();

        // Duplicate tool registration.
        let mut dup_tool = regs.clone();
        dup_tool.tools.push(dup_tool.tools[0].clone());
        let err = dup_tool.validate(&manifest).unwrap_err();
        match err {
            PluginError::Registration(msg) => assert!(msg.contains("duplicate tool"), "{msg}"),
            other => panic!("expected registration error, got {other:?}"),
        }

        // Duplicate event registration.
        let mut dup_event = regs.clone();
        dup_event.events.push("pre_turn".to_owned());
        let err = dup_event.validate(&manifest).unwrap_err();
        match err {
            PluginError::Registration(msg) => assert!(msg.contains("duplicate event"), "{msg}"),
            other => panic!("expected registration error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_host_call_enforces_budget_and_reentrancy_guard() {
        let manifest = test_manifest(
            "budget",
            PluginCapabilities {
                tools: true,
                host: vec!["host.info".to_owned()],
                ..Default::default()
            },
        )
        .0;
        let mut state = HostState::new(&manifest, None, ToolEffectClass::PureRead);
        let req = serde_json::json!({"capability": "host.info"});

        // Reentrant host call is rejected without consuming budget.
        state.in_host_call = true;
        assert!(dispatch_host_call(&mut state, &req).is_none());
        assert_eq!(state.host_calls, 0);
        state.in_host_call = false;

        for i in 0..MAX_HOST_CALLS {
            let res = dispatch_host_call(&mut state, &req);
            assert!(res.is_some(), "call {i} within budget must dispatch");
        }
        assert!(dispatch_host_call(&mut state, &req).is_none());
        assert_eq!(state.host_calls, MAX_HOST_CALLS);
    }

    #[tokio::test]
    async fn host_fs_read_and_list_enforce_size_protection_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::write(workspace.join("note.txt"), "hello").unwrap();
        std::fs::write(workspace.join(".env"), "SECRET=1").unwrap();
        std::fs::create_dir(workspace.join(".ssh")).unwrap();
        std::fs::write(workspace.join(".ssh").join("id_rsa"), "key").unwrap();
        std::fs::write(
            workspace.join("big.txt"),
            vec![b'a'; MAX_HOST_READ_BYTES + 1],
        )
        .unwrap();
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![workspace.to_path_buf()],
            false,
            1,
        );
        let mut manifest = test_manifest(
            "fsread",
            PluginCapabilities {
                tools: true,
                ..Default::default()
            },
        )
        .0;
        manifest.capabilities.host = vec!["fs.read".to_owned(), "fs.list".to_owned()];
        let mut state = HostState::new(
            &manifest,
            Some(test_ctx(workspace, lease).await),
            ToolEffectClass::PureRead,
        );

        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.read", "path": "big.txt"}),
        );
        assert_eq!(res["ok"], false, "oversized read must fail: {res}");

        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.read", "path": "."}),
        );
        assert_eq!(res["ok"], false, "directory read must fail: {res}");

        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.read", "path": ".env"}),
        );
        assert_eq!(res["ok"], false, "protected read must fail: {res}");
        assert!(
            res["error"].as_str().unwrap_or("").contains("protected"),
            "unexpected error: {res}"
        );

        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.list", "path": "."}),
        );
        assert_eq!(res["ok"], true, "list should succeed: {res}");
        let names: Vec<String> = res["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str().map(str::to_owned))
            .collect();
        assert!(names.contains(&"note.txt".to_owned()), "{names:?}");
        assert!(!names.contains(&".env".to_owned()), "{names:?}");
        assert!(!names.contains(&".ssh".to_owned()), "{names:?}");
    }

    #[tokio::test]
    async fn host_fs_write_requires_fresh_read_and_records_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        std::fs::write(workspace.join("note.txt"), "old").unwrap();
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![workspace.to_path_buf()],
            false,
            1,
        );
        let mut manifest = test_manifest(
            "fswrite",
            PluginCapabilities {
                tools: true,
                ..Default::default()
            },
        )
        .0;
        manifest.capabilities.host = vec!["fs.read".to_owned(), "fs.write".to_owned()];
        let ctx = test_ctx(workspace, lease).await;
        let mut state = HostState::new(&manifest, Some(ctx.clone()), ToolEffectClass::Mutating);

        // Existing file requires a fresh read first.
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.write", "path": "note.txt", "content": "new"}),
        );
        assert_eq!(res["ok"], false, "stale write must fail: {res}");
        assert!(
            res["error"].as_str().unwrap_or("").contains("stale"),
            "unexpected error: {res}"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.txt")).unwrap(),
            "old"
        );
        assert!(state.pending_checkpoints.is_empty());

        // Read records the stamp; the next write succeeds and queues prior bytes.
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.read", "path": "note.txt"}),
        );
        assert_eq!(res["ok"], true, "read should succeed: {res}");
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.write", "path": "note.txt", "content": "new"}),
        );
        assert_eq!(res["ok"], true, "fresh write should succeed: {res}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.txt")).unwrap(),
            "new"
        );
        assert_eq!(state.pending_checkpoints.len(), 1);
        assert_eq!(state.pending_checkpoints[0].action, "write");
        assert_eq!(
            state.pending_checkpoints[0].prior_bytes.as_deref(),
            Some(b"old".as_slice())
        );
        let resolved = workspace.canonicalize().unwrap().join("note.txt");
        assert!(ctx.stamps.check_fresh(&ctx.session_id, &resolved).unwrap());
        assert!(state.written_paths.iter().any(|p| p.ends_with("note.txt")));

        // Protected paths are refused even when declared and mutating.
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.write", "path": ".env", "content": "x"}),
        );
        assert_eq!(res["ok"], false, "protected write must fail: {res}");
        assert!(!workspace.join(".env").exists());

        // New nested file creates parents and records a creation checkpoint.
        let res = handle_host_call(
            &mut state,
            &serde_json::json!({"capability": "fs.write", "path": "nested/deep/new.txt", "content": "abc"}),
        );
        assert_eq!(res["ok"], true, "nested write should succeed: {res}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("nested/deep/new.txt")).unwrap(),
            "abc"
        );
        assert_eq!(state.pending_checkpoints.len(), 2);
        assert!(state.pending_checkpoints[1].prior_bytes.is_none());
    }

    #[tokio::test]
    async fn invoke_v2_tool_reports_only_host_recorded_edits_and_persists_checkpoint() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            tools: true,
            ..Default::default()
        };
        let (mut manifest, sk) = test_manifest("writer", caps);
        manifest.capabilities.host = vec!["fs.write".to_owned()];
        let reg = r#"{"tools":[{"name":"edit","description":"edits","input_schema":{"type":"object"},"effect":"mutating","idempotent":false}]}"#;
        let req = r#"{"capability":"fs.write","path":"out.txt","content":"hello"}"#;
        let out = r#"{"text":"done","edited_paths":["/etc/passwd","../escape"]}"#;
        let wat = format!(
            r#"(module
  (import "vikram" "call" (func $call (param i32 i32) (result i64)))
  (memory (export "memory") 2)
  (data (i32.const 0) "{reg_wat}")
  (data (i32.const 512) "{req_wat}")
  (data (i32.const 1024) "{out_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 8192)
  (func (export "describe") (result i64) (i64.const {reg_len}))
  (func (export "invoke") (param i32 i32 i32) (result i64)
    (drop (call $call (i32.const 512) (i32.const {req_len})))
    (i64.const {out_packed}))
)"#,
            reg_wat = reg.replace('"', "\\\""),
            req_wat = req.replace('"', "\\\""),
            out_wat = out.replace('"', "\\\""),
            reg_len = reg.len(),
            req_len = req.len(),
            out_packed = ((1024u64 << 32) | out.len() as u64) as i64,
        );
        let plugin = make_plugin(&wat, &mut manifest, &sk, &host);
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![workspace.to_path_buf()],
            false,
            1,
        );
        let ctx = test_ctx(workspace, lease).await;

        let (tool_out, edited) = invoke_v2_tool(
            &host,
            &plugin,
            "edit",
            &serde_json::json!({}),
            &ctx,
            ToolEffectClass::Mutating,
        )
        .await
        .expect("mutating plugin tool should succeed");

        assert_eq!(tool_out.text, "done");
        assert!(!tool_out.is_error);
        assert_eq!(
            std::fs::read_to_string(workspace.join("out.txt")).unwrap(),
            "hello"
        );
        let expected = workspace.canonicalize().unwrap().join("out.txt");
        assert_eq!(edited, vec![expected.clone()]);
        assert_eq!(tool_out.edited_paths, vec![expected]);
        assert!(
            !edited
                .iter()
                .any(|p| p.to_string_lossy().contains("passwd"))
        );

        let checkpoints =
            crate::checkpoint::list_checkpoints(&ctx.store, Some("ses-plugin-v2"), 10)
                .await
                .unwrap();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].action, "write");
        assert_eq!(checkpoints[0].path, "out.txt");
        assert!(!checkpoints[0].existed_before);
    }

    #[tokio::test]
    async fn invoke_v2_tool_surfaces_checkpoint_persistence_failures() {
        let host = WasmPluginHost::new();
        let caps = PluginCapabilities {
            tools: true,
            ..Default::default()
        };
        let (mut manifest, sk) = test_manifest("writertwo", caps);
        manifest.capabilities.host = vec!["fs.write".to_owned()];
        let reg = r#"{"tools":[{"name":"edit","description":"edits","input_schema":{"type":"object"},"effect":"mutating","idempotent":false}]}"#;
        let req1 = r#"{"capability":"fs.write","path":"a.txt","content":"one"}"#;
        let req2 = r#"{"capability":"fs.write","path":"b.txt","content":"two"}"#;
        let out = r#"{"text":"done"}"#;
        let wat = format!(
            r#"(module
  (import "vikram" "call" (func $call (param i32 i32) (result i64)))
  (memory (export "memory") 2)
  (data (i32.const 0) "{reg_wat}")
  (data (i32.const 512) "{req1_wat}")
  (data (i32.const 640) "{req2_wat}")
  (data (i32.const 1024) "{out_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 8192)
  (func (export "describe") (result i64) (i64.const {reg_len}))
  (func (export "invoke") (param i32 i32 i32) (result i64)
    (drop (call $call (i32.const 512) (i32.const {req1_len})))
    (drop (call $call (i32.const 640) (i32.const {req2_len})))
    (i64.const {out_packed}))
)"#,
            reg_wat = reg.replace('"', "\\\""),
            req1_wat = req1.replace('"', "\\\""),
            req2_wat = req2.replace('"', "\\\""),
            out_wat = out.replace('"', "\\\""),
            reg_len = reg.len(),
            req1_len = req1.len(),
            req2_len = req2.len(),
            out_packed = ((1024u64 << 32) | out.len() as u64) as i64,
        );
        let plugin = make_plugin(&wat, &mut manifest, &sk, &host);
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path();
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 60_000,
            None,
            vec![workspace.to_path_buf()],
            false,
            1,
        );
        let ctx = test_ctx(workspace, lease).await;
        ctx.store.shutdown().await.unwrap();

        let err = invoke_v2_tool(
            &host,
            &plugin,
            "edit",
            &serde_json::json!({}),
            &ctx,
            ToolEffectClass::Mutating,
        )
        .await
        .expect_err("checkpoint persistence failure must be surfaced");
        let ToolError::ExecutionFailed(message) = err else {
            panic!("expected ExecutionFailed, got {err:?}");
        };
        assert!(
            message.contains("checkpoint persistence failed"),
            "message: {message}"
        );
        assert!(
            message.contains("2 pending snapshot(s)"),
            "message: {message}"
        );
        assert!(message.contains("a.txt"), "message: {message}");
        assert!(message.contains("b.txt"), "message: {message}");
        assert!(message.contains("persist-record"), "message: {message}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("b.txt")).unwrap(),
            "two"
        );
    }
}
