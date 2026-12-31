//! Subcommand implementations for the `vikram` binary.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use tokio::io::AsyncBufReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use vikram_gateway_v2::{AcpHandler, GatewayAuth, GatewayServer, GatewayState, PooledMcpServer};
use vikram_hive::{
    BotDefinition, BotRegistry, BotRunner, HiveDefinition, HiveMember, HiveMemberKind,
    HiveOrchestrator, HiveRegistry, HiveTask, SubagentRunner, SubagentSpec, TaskGraph, Verdict,
    WorkspaceCheck,
};
use vikram_kernel::{
    ApprovalDecision, BlackboardTuple, CommandModelSelection, DeliveryMode, EventMsg,
    ImageAttachment, KernelStore, Op, Submission, TokenPrice, TokenUsage, TurnOutcome,
    estimate_cost_usd, now_ms, redact_json_value,
};
use vikram_loop::{
    HookDecision, LoopError, LoopHook, PermissionPosture, ReasoningMode, TurnPolicyConfig,
    TurnPolicyState, VerifyRunner, policy::VerificationProvenance, turn::SafetyTelemetry,
};
use vikram_memory::MemoryFabric;
use vikram_providers::catalog::{
    CustomProvider, add_custom_provider, effective_providers, fetch_provider_models, find_provider,
    remove_custom_provider, resolve_secret_for_env, set_active_provider, set_home_env_secret,
};
use vikram_providers::{ProviderEnvConfig, vikram_home_dir};
use vikram_sandbox::{Sandbox, SandboxPaths, SandboxProfile, SandboxRules};
use vikram_tools::{
    HookPoint6, PluginManifest, ProcessManager, SigningKey, SkillLoader, WasmPluginHost,
    sha256_hex, sign_manifest,
};
use vikram_tui_v2::{
    TuiBotDraft, TuiBotInfo, TuiConfig, TuiCustomAgent, TuiCustomCommand, TuiDoctorCheck,
    TuiDoctorProvider, TuiDoctorStatus, TuiEntityProvider, TuiHiveDraft, TuiHiveInfo,
    TuiHiveMessage, TuiPermissionPosture, TuiProviderItem, TuiReasoningMode, TuiRuntimeInfo,
    TuiRuntimeInspectorEntry, TuiRuntimeInspectorProvider, TuiRuntimeInspectorSnapshot,
    TuiRuntimeInspectorStatus, TuiRuntimeSurface, TuiTaskItem, TuiTaskProvider,
};

use crate::app::VikramOsApp;
use crate::cron::{CronRegistry, dispatch_job};
use crate::custom_agents::{AgentMode, AgentRegistry, CustomAgent};
use crate::extensions::{discover_skills, load_verified_plugins};
use crate::mcp_client::{
    McpProtocol, McpServerStatus, load_mcp_configs, set_workspace_mcp_trusted,
    workspace_mcp_trusted,
};
use crate::render::{EventPump, EventRenderer};
use crate::runtime::{OsError, Result};
use crate::settings;
use crate::stream_json::{StreamJsonEmitter, TerminalStatus};
use crate::verify::CargoCheckRunner;

/// Upper bound for a single one-shot `run` invocation, including all tool round-trips.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn new_session_id(kind: &str) -> String {
    format!("{kind}-{}", &Uuid::new_v4().to_string()[..8])
}

fn submission(session_id: &str, epoch: u64, op: Op) -> Submission {
    Submission {
        id: Uuid::new_v4().to_string(),
        session_id: session_id.to_owned(),
        epoch,
        lease: None,
        op,
    }
}

// ---------------------------------------------------------------------------
// doctor
// ---------------------------------------------------------------------------

/// Applies idempotent local directory and `$VIKRAM_HOME/.env` permission fixes for `doctor --fix`.
pub fn apply_doctor_fixes(data_dir: &Path, home_dir: Option<&Path>) -> Result<Vec<String>> {
    let mut actions = Vec::new();
    if !data_dir.exists() {
        std::fs::create_dir_all(data_dir)?;
        actions.push(format!("created directory {}", data_dir.display()));
    }
    let memory_dir = data_dir.join("memory");
    if !memory_dir.exists() {
        std::fs::create_dir_all(&memory_dir)?;
        actions.push(format!("created directory {}", memory_dir.display()));
    }
    #[cfg(unix)]
    if let Some(home) = home_dir {
        let env_path = home.join(".env");
        if env_path.is_file() {
            let meta = std::fs::metadata(&env_path)?;
            let mode = meta.permissions().mode() & 0o777;
            if (mode & 0o177) != 0 {
                let mut perms = meta.permissions();
                perms.set_mode(0o600);
                std::fs::set_permissions(&env_path, perms)?;
                actions.push(format!(
                    "set 0600 permissions on {} (was {:04o})",
                    env_path.display(),
                    mode
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = home_dir;

    Ok(actions)
}

/// Prints a health report for the workspace, SQLite WAL, provider config, sandbox, and tools.
pub async fn doctor(app: &VikramOsApp) -> Result<()> {
    doctor_with_fixes(app, &[]).await
}

/// Runs `doctor` and optionally applies `--fix` repairs first.
pub async fn doctor_with_options(app: &VikramOsApp, fix: bool) -> Result<()> {
    let fixes = if fix {
        apply_doctor_fixes(&app.data_dir, vikram_home_dir().as_deref())?
    } else {
        Vec::new()
    };
    doctor_with_fixes(app, &fixes).await
}

/// Prints the `doctor` report including any pre-applied fix actions.
pub async fn doctor_with_fixes(app: &VikramOsApp, pre_fixes: &[String]) -> Result<()> {
    println!("vikram doctor");
    println!("────────────────────────────────────────────────────────────");

    for action in pre_fixes {
        println!("fix           : {action}");
    }

    // Workspace
    let is_git = which("git").is_some() && app.workspace_root.join(".git").exists();
    println!("workspace     : {}", app.workspace_root.display());
    println!(
        "git repo      : {}",
        if is_git {
            "yes"
        } else {
            "no (hive/worktree features unavailable)"
        }
    );
    println!("data dir      : {}", app.data_dir.display());

    // SQLite WAL readability. Doctor is a diagnostic: it must not append a
    // persistent event just to prove the database answers.
    let events = app.store.list_events("doctor", 0).await?;
    let last_seq = events.last().map(|event| event.seq).unwrap_or(0);
    println!(
        "sqlite wal    : ok ({} event(s) readable, last seq {last_seq})",
        events.len()
    );

    // Provider
    let env = ProviderEnvConfig::from_env();
    let openai = env.openai_api_key.is_some();
    let anthropic = env.anthropic_api_key.is_some();
    let nvidia = env.nvidia_api_key.is_some();
    let active_home = env.active_home_provider.is_some();
    println!(
        "providers     : openai={} ({}, model {}) | anthropic={} ({}, model {}) | nvidia={} ({}, model {})",
        on(openai),
        env.openai_base_url,
        env.openai_model,
        on(anthropic),
        env.anthropic_base_url,
        env.anthropic_model,
        on(nvidia),
        env.nvidia_base_url,
        env.nvidia_model
    );
    if let Some(active) = &env.active_home_provider {
        println!(
            "active home   : {} via {} (model {}, key_env {}, source {})",
            active.provider, active.base_url, active.model, active.api_key_env, active.source
        );
    }

    // Sandbox
    let paths = SandboxPaths::from_env(&app.workspace_root);
    let rules = SandboxRules::for_profile(app.sandbox_profile, &paths);
    let allow_net =
        app.sandbox_profile.wants_network() || matches!(app.sandbox_profile, SandboxProfile::Off);
    let detected = Sandbox::detect_with_profile(app.sandbox_profile, allow_net, Vec::new());
    let bwrap = which("bwrap").is_some();
    println!(
        "sandbox       : profile={} mechanism={:?} enforced={} noop={} bwrap={} code_mode={}",
        app.sandbox_profile.as_str(),
        detected.mechanism(),
        detected.is_enforced(),
        rules.is_noop(),
        if bwrap { "available" } else { "missing" },
        app.allow_code_mode
    );

    // Tools
    let tools: Vec<String> = app
        .registry
        .core_tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    println!("core tools    : {} [{}]", tools.len(), tools.join(", "));

    // Skills, Wasm plugins, Cron, External MCP
    let home_dir = vikram_home_dir();
    let skills = discover_skills(&app.workspace_root, home_dir.as_deref());
    let plugin_host = WasmPluginHost::new();
    let plugin_report =
        load_verified_plugins(&plugin_host, &app.workspace_root, home_dir.as_deref());
    let cron_jobs = CronRegistry::new(app.store.clone()).list().await?;
    let mcp_configs = load_mcp_configs(&app.workspace_root, home_dir.as_deref());
    println!(
        "extensions    : {} skill(s), {} verified plugin(s) ({} warning(s)), {} cron job(s), {} mcp server(s)",
        skills.len(),
        plugin_report.loaded.len(),
        plugin_report.warnings.len(),
        cron_jobs.len(),
        mcp_configs.len()
    );

    // Memory / MemFS
    let fabric = MemoryFabric::open(app.memory_dir()).await?;
    let memfs_files = fabric.memfs.list_files().await?;
    let memfs_head = fabric
        .memfs
        .log(1)
        .await?
        .into_iter()
        .next()
        .map(|c| c.sha)
        .unwrap_or_else(|| "none".to_owned());
    println!(
        "memfs         : ok ({} file(s), head {}, dir {})",
        memfs_files.len(),
        short(&memfs_head),
        app.memory_dir().display()
    );
    println!(
        "dreamer       : {}",
        dreamer_diagnostic(&app.store, &fabric).await
    );
    fabric.shutdown().await?;

    // Desktop binary & workspace Git snapshot store
    println!(
        "desktop       : {}",
        format_desktop_binary_diagnostic(find_desktop_binary().as_deref())
    );
    println!(
        "snapshots     : {}",
        snapshot_store_diagnostic(&app.data_dir)
    );

    println!("────────────────────────────────────────────────────────────");

    if !openai && !anthropic && !nvidia && !active_home {
        println!(
            "status        : WARN no provider configured: set OPENAI_API_KEY, ANTHROPIC_API_KEY, or NVIDIA_API_KEY"
        );
        return Ok(());
    }
    println!("status        : OK");
    Ok(())
}

fn format_dreamer_health(summary: &vikram_memory::DreamerHealthSummary) -> String {
    let last_run = summary
        .last_run_ms
        .map(|ms| format!("{ms}ms"))
        .unwrap_or_else(|| "never".to_owned());
    format!(
        "{} episode(s) ({} consolidated, {} pending), {} compiled skill(s), last_run={}",
        summary.total_episodes,
        summary.consolidated_count,
        summary.pending_count,
        summary.compiled_skills,
        last_run,
    )
}

async fn dreamer_diagnostic(store: &KernelStore, fabric: &MemoryFabric) -> String {
    match vikram_memory::summarize_health(store, &fabric.graph, &fabric.memfs).await {
        Ok(summary) => format_dreamer_health(&summary),
        Err(err) => format!("unavailable ({err})"),
    }
}

fn format_desktop_binary_diagnostic(bin: Option<&Path>) -> String {
    match bin {
        Some(path) => format!("available ({})", path.display()),
        None => "missing (build with `cargo build -p vikram-desktop`)".to_owned(),
    }
}

fn snapshot_store_diagnostic(data_dir: &Path) -> String {
    let path = snapshots_path(data_dir);
    if !path.exists() {
        return format!("0 snapshot(s) ({} not present)", path.display());
    }
    match load_snapshot_records(&path) {
        Ok(records) => format!("{} snapshot(s) ({})", records.len(), path.display()),
        Err(err) => format!("error ({err})"),
    }
}

fn on(flag: bool) -> &'static str {
    if flag { "set" } else { "unset" }
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(bin))
            .find(|candidate| candidate.is_file())
    })
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

/// Adapter exposing [`ProcessManager`] to `vikram-tui-v2`'s `/tasks` manager.
pub struct ProcMgrTaskProvider(pub Arc<ProcessManager>);

impl TuiTaskProvider for ProcMgrTaskProvider {
    fn list_tasks(&self) -> Pin<Box<dyn Future<Output = Vec<TuiTaskItem>> + Send + '_>> {
        Box::pin(async move {
            self.0
                .list_process_summaries()
                .await
                .into_iter()
                .map(|(id, command, running, exit_code)| TuiTaskItem {
                    id,
                    command,
                    running,
                    exit_code,
                })
                .collect()
        })
    }

    fn kill_task(
        &self,
        id: &str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<bool, String>> + Send + '_>> {
        let id = id.to_owned();
        Box::pin(async move { self.0.kill_process(&id).await.map_err(|e| e.to_string()) })
    }

    fn read_task_tail(
        &self,
        id: &str,
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send + '_>> {
        let id = id.to_owned();
        Box::pin(async move {
            self.0
                .read_process_tail(&id, max_bytes)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Adapter exposing durable bot/hive registries to `vikram-tui-v2` palettes.
pub struct RegistryEntityProvider {
    store: KernelStore,
    bus: vikram_kernel::EventBus,
    workspace_root: PathBuf,
}

impl RegistryEntityProvider {
    pub fn new(app: &VikramOsApp) -> Self {
        Self {
            store: app.store.clone(),
            bus: app.bus.clone(),
            workspace_root: app.workspace_root.clone(),
        }
    }

    fn parse_hive_members(&self, specs: &[String]) -> std::result::Result<Vec<HiveMember>, String> {
        let mut parsed = Vec::new();
        for (idx, raw) in specs.iter().enumerate() {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let parts: Vec<&str> = raw.splitn(3, ':').collect();
            let (kind, reference, role) = match parts.as_slice() {
                [kind, reference, role] => (*kind, *reference, *role),
                [kind, reference] => (*kind, *reference, "member"),
                [only] => ("bot", *only, "member"),
                _ => {
                    return Err(format!("invalid member `{raw}`"));
                }
            };
            if reference.trim().is_empty() {
                return Err(format!("invalid member `{raw}`"));
            }
            let member_id = format!("m{idx}-{}", reference.replace(['/', ' ', ':'], "-"));
            let member_kind = match kind.trim().to_ascii_lowercase().as_str() {
                "bot" => HiveMemberKind::Bot {
                    bot_name: reference.trim().to_owned(),
                },
                "subagent" | "agent" => HiveMemberKind::Subagent {
                    spec: SubagentSpec {
                        name: reference.trim().to_owned(),
                        objective: String::new(),
                        model_hint: None,
                        allowed_tools: None,
                        writable_roots: vec![self.workspace_root.clone()],
                        use_worktree: false,
                        max_steps: None,
                    },
                },
                other => {
                    return Err(format!(
                        "invalid member kind `{other}` in `{raw}`; expected bot or subagent"
                    ));
                }
            };
            parsed.push(HiveMember {
                id: member_id,
                role: if role.trim().is_empty() {
                    "member".to_owned()
                } else {
                    role.trim().to_owned()
                },
                kind: member_kind,
            });
        }
        Ok(parsed)
    }
}

impl TuiEntityProvider for RegistryEntityProvider {
    fn save_bot<'a>(
        &'a self,
        draft: TuiBotDraft,
        rename_from: Option<String>,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let name = draft.name.trim().to_owned();
            if name.is_empty() {
                return Err("bot name must not be empty".to_owned());
            }
            let registry = BotRegistry::new(self.store.clone()).with_bus(self.bus.clone());
            let existing = registry.list_bots().await.map_err(|e| e.to_string())?;
            let mut bot = if let Some(old) = rename_from.as_deref() {
                existing
                    .iter()
                    .find(|b| b.name == old || b.id == old)
                    .cloned()
                    .ok_or_else(|| format!("bot `{old}` not found"))?
            } else {
                existing
                    .iter()
                    .find(|b| b.name == name)
                    .cloned()
                    .unwrap_or(BotDefinition {
                        id: format!("bot:{name}"),
                        name: name.clone(),
                        role: String::new(),
                        soul_prompt: String::new(),
                        preferred_model: None,
                        allowed_tools: None,
                        writable_roots: vec![self.workspace_root.clone()],
                        allow_network: false,
                        created_ms: now_ms(),
                    })
            };
            let old_name = bot.name.clone();
            if let Some(role) = draft.role {
                bot.role = role;
            }
            if let Some(soul) = draft.soul {
                bot.soul_prompt = soul;
            }
            if let Some(model) = draft.preferred_model {
                bot.preferred_model = if model.trim().is_empty() {
                    None
                } else {
                    Some(model)
                };
            }
            if let Some(tools) = draft.allowed_tools {
                let set: HashSet<String> = tools
                    .into_iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                bot.allowed_tools = if set.is_empty() { None } else { Some(set) };
            }
            bot.name = name.clone();
            bot.id = format!("bot:{name}");
            registry.save_bot(&bot).await.map_err(|e| e.to_string())?;
            let mut stale = vec![old_name];
            if let Some(old) = rename_from {
                stale.push(old);
            }
            stale.sort();
            stale.dedup();
            for old in stale {
                if old != name {
                    let _ = registry.delete_bot(&old).await;
                }
            }
            Ok(())
        })
    }

    fn delete_bot<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<bool, String>> + Send + 'a>> {
        Box::pin(async move {
            BotRegistry::new(self.store.clone())
                .with_bus(self.bus.clone())
                .delete_bot(name)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn save_hive<'a>(
        &'a self,
        draft: TuiHiveDraft,
        rename_from_id: Option<String>,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let name = draft.name.trim().to_owned();
            if name.is_empty() {
                return Err("hive name must not be empty".to_owned());
            }
            let registry = HiveRegistry::new(self.store.clone()).with_bus(self.bus.clone());
            let existing = registry.list_hives().await.map_err(|e| e.to_string())?;
            let mut hive = if let Some(target_id) = rename_from_id.as_deref() {
                existing
                    .iter()
                    .find(|h| h.id == target_id || h.name == target_id)
                    .cloned()
                    .ok_or_else(|| format!("hive `{target_id}` not found"))?
            } else {
                existing
                    .iter()
                    .find(|h| h.name == name || h.id == format!("hive:{name}"))
                    .cloned()
                    .unwrap_or(HiveDefinition {
                        id: format!("hive:{name}"),
                        name: name.clone(),
                        description: String::new(),
                        members: Vec::new(),
                        created_ms: now_ms(),
                    })
            };
            hive.name = name;
            if let Some(desc) = draft.description {
                hive.description = desc;
            }
            if let Some(specs) = draft.members {
                let parsed = self.parse_hive_members(&specs)?;
                if parsed.is_empty() {
                    return Err("a hive needs at least one member".to_owned());
                }
                hive.members = parsed;
            }
            registry.save_hive(&hive).await.map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn delete_hive<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<bool, String>> + Send + 'a>> {
        Box::pin(async move {
            let registry = HiveRegistry::new(self.store.clone()).with_bus(self.bus.clone());
            if registry.delete_hive(id).await.map_err(|e| e.to_string())? {
                return Ok(true);
            }
            if !id.starts_with("hive:") {
                return registry
                    .delete_hive(&format!("hive:{id}"))
                    .await
                    .map_err(|e| e.to_string());
            }
            Ok(false)
        })
    }
}

fn to_tui_permission(posture: PermissionPosture) -> TuiPermissionPosture {
    match posture {
        PermissionPosture::Ask => TuiPermissionPosture::Ask,
        PermissionPosture::AcceptEdits => TuiPermissionPosture::AcceptEdits,
        PermissionPosture::Plan => TuiPermissionPosture::Plan,
        PermissionPosture::Auto => TuiPermissionPosture::Auto,
        PermissionPosture::Unattended => TuiPermissionPosture::Unattended,
        PermissionPosture::Bypass => TuiPermissionPosture::Bypass,
        PermissionPosture::AllowList => TuiPermissionPosture::AllowList,
    }
}

fn from_tui_permission(posture: TuiPermissionPosture) -> PermissionPosture {
    match posture {
        TuiPermissionPosture::Ask => PermissionPosture::Ask,
        TuiPermissionPosture::AcceptEdits => PermissionPosture::AcceptEdits,
        TuiPermissionPosture::Plan => PermissionPosture::Plan,
        TuiPermissionPosture::Auto => PermissionPosture::Auto,
        TuiPermissionPosture::Unattended => PermissionPosture::Unattended,
        TuiPermissionPosture::Bypass => PermissionPosture::Bypass,
        TuiPermissionPosture::AllowList => PermissionPosture::AllowList,
    }
}

fn permission_switch_fn(app: &VikramOsApp) -> vikram_tui_v2::PermissionSwitchFn {
    let home = vikram_home_dir();
    let shared = Arc::clone(&app.permissions);
    let coordinator = app.coordinator.clone();
    Arc::new(move |posture: TuiPermissionPosture| {
        let mapped = from_tui_permission(posture);
        if let Some(home) = home.as_deref() {
            settings::persist_permissions(home, mapped)?;
        }
        *shared.lock().unwrap_or_else(|e| e.into_inner()) = mapped;
        if let Some(coordinator) = &coordinator {
            coordinator.set_permissions(mapped);
        }
        Ok(())
    })
}

fn to_tui_reasoning(mode: ReasoningMode) -> TuiReasoningMode {
    match mode {
        ReasoningMode::Default => TuiReasoningMode::Default,
        ReasoningMode::Off => TuiReasoningMode::Off,
        ReasoningMode::Low => TuiReasoningMode::Low,
        ReasoningMode::Medium => TuiReasoningMode::Medium,
        ReasoningMode::High => TuiReasoningMode::High,
        ReasoningMode::Max => TuiReasoningMode::Max,
    }
}

fn from_tui_reasoning(mode: TuiReasoningMode) -> ReasoningMode {
    match mode {
        TuiReasoningMode::Default => ReasoningMode::Default,
        TuiReasoningMode::Off => ReasoningMode::Off,
        TuiReasoningMode::Low => ReasoningMode::Low,
        TuiReasoningMode::Medium => ReasoningMode::Medium,
        TuiReasoningMode::High => ReasoningMode::High,
        TuiReasoningMode::Max => ReasoningMode::Max,
    }
}

fn reasoning_switch_fn(app: &VikramOsApp) -> vikram_tui_v2::ReasoningSwitchFn {
    let home = vikram_home_dir();
    let shared = Arc::clone(&app.reasoning);
    let coordinator = app.coordinator.clone();
    Arc::new(move |mode: TuiReasoningMode| {
        let mapped = from_tui_reasoning(mode);
        if let Some(home) = home.as_deref() {
            settings::persist_thinking(home, mapped)?;
        }
        *shared.lock().unwrap_or_else(|e| e.into_inner()) = mapped;
        if let Some(coordinator) = &coordinator {
            coordinator.set_reasoning(mapped);
        }
        Ok(())
    })
}

/// Live `/model` picker backend: resolves the provider entry and queries its `/models` endpoint.
struct CatalogModelProvider {
    home: Option<PathBuf>,
}

impl vikram_tui_v2::TuiModelProvider for CatalogModelProvider {
    fn models(
        &self,
        provider_id: &str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Vec<String>, String>> + Send + '_>> {
        let home = self.home.clone();
        let provider_id = provider_id.to_owned();
        Box::pin(async move {
            let entry = find_provider(home.as_deref(), &provider_id)?
                .ok_or_else(|| format!("unknown provider `{provider_id}`"))?;
            let key = resolve_secret_for_env(home.as_deref(), &entry.api_key_env)
                .map(|(secret, _)| secret);
            let mut models = fetch_provider_models(&entry, key.as_deref()).await?;
            let default = entry.model.trim();
            if !default.is_empty() && !models.iter().any(|m| m == default) {
                models.push(default.to_owned());
                models.sort();
            }
            Ok(models)
        })
    }
}

struct AppDoctorProvider {
    workspace_root: PathBuf,
    data_dir: PathBuf,
    store: KernelStore,
    sandbox_profile: SandboxProfile,
}

impl AppDoctorProvider {
    fn new(app: &VikramOsApp) -> Self {
        Self {
            workspace_root: app.workspace_root.clone(),
            data_dir: app.data_dir.clone(),
            store: app.store.clone(),
            sandbox_profile: app.sandbox_profile,
        }
    }
}

impl TuiDoctorProvider for AppDoctorProvider {
    fn doctor_checks(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Vec<TuiDoctorCheck>, String>> + Send + '_>>
    {
        Box::pin(async move {
            let mut checks = Vec::new();
            let workspace = self.workspace_root.clone();
            let is_git = which("git").is_some() && workspace.join(".git").exists();
            checks.push(TuiDoctorCheck::new(
                "workspace",
                if workspace.is_dir() {
                    TuiDoctorStatus::Ok
                } else {
                    TuiDoctorStatus::Fail
                },
                format!("{}", workspace.display()),
            ));
            checks.push(TuiDoctorCheck::new(
                "git",
                if is_git {
                    TuiDoctorStatus::Ok
                } else {
                    TuiDoctorStatus::Warn
                },
                if is_git {
                    "git repository detected".to_owned()
                } else {
                    "not a git repo (hive/worktree features unavailable)".to_owned()
                },
            ));

            match self.store.list_events("doctor", 0).await {
                Ok(events) => {
                    let last_seq = events.last().map(|event| event.seq).unwrap_or(0);
                    checks.push(TuiDoctorCheck::new(
                        "sqlite",
                        TuiDoctorStatus::Ok,
                        format!(
                            "wal ok ({} event(s) readable, last seq {last_seq})",
                            events.len()
                        ),
                    ));
                }
                Err(err) => checks.push(TuiDoctorCheck::new(
                    "sqlite",
                    TuiDoctorStatus::Fail,
                    format!("list_events failed: {err}"),
                )),
            }

            let env = ProviderEnvConfig::from_env();
            let has_provider = env.openai_api_key.is_some()
                || env.anthropic_api_key.is_some()
                || env.nvidia_api_key.is_some()
                || env.active_home_provider.is_some();
            checks.push(TuiDoctorCheck::new(
                "provider",
                if has_provider {
                    TuiDoctorStatus::Ok
                } else {
                    TuiDoctorStatus::Warn
                },
                if has_provider {
                    "provider credentials/config detected".to_owned()
                } else {
                    "no provider configured".to_owned()
                },
            ));

            let bwrap = which("bwrap").is_some();
            checks.push(TuiDoctorCheck::new(
                "sandbox",
                TuiDoctorStatus::Ok,
                format!(
                    "profile={} bwrap={}",
                    self.sandbox_profile.as_str(),
                    if bwrap { "available" } else { "missing" }
                ),
            ));

            let skills = discover_skills(&self.workspace_root, vikram_home_dir().as_deref());
            let mcp = load_mcp_configs(&self.workspace_root, vikram_home_dir().as_deref());
            let cron_jobs = CronRegistry::new(self.store.clone())
                .list()
                .await
                .unwrap_or_default();
            checks.push(TuiDoctorCheck::new(
                "extensions",
                TuiDoctorStatus::Ok,
                format!(
                    "{} skill(s), {} mcp config(s), {} cron job(s)",
                    skills.len(),
                    mcp.len(),
                    cron_jobs.len()
                ),
            ));

            let memory_dir = self.data_dir.join("memory");
            match MemoryFabric::open(&memory_dir).await {
                Ok(fabric) => {
                    let files = fabric.memfs.list_files().await.unwrap_or_default();
                    let _ = fabric.shutdown().await;
                    checks.push(TuiDoctorCheck::new(
                        "memory",
                        TuiDoctorStatus::Ok,
                        format!("memfs ok ({} file(s))", files.len()),
                    ));
                }
                Err(err) => checks.push(TuiDoctorCheck::new(
                    "memory",
                    TuiDoctorStatus::Fail,
                    format!("memfs open failed: {err}"),
                )),
            }

            Ok(checks)
        })
    }
}

struct AppRuntimeInspectorProvider {
    workspace_root: PathBuf,
    data_dir: PathBuf,
    store: KernelStore,
    skills: Vec<vikram_tools::SkillSummary>,
    plugin_host: Arc<WasmPluginHost>,
    mcp: Arc<crate::mcp_client::McpClientManager>,
    proc_mgr: Arc<ProcessManager>,
}

impl AppRuntimeInspectorProvider {
    fn new(app: &VikramOsApp) -> Self {
        Self {
            workspace_root: app.workspace_root.clone(),
            data_dir: app.data_dir.clone(),
            store: app.store.clone(),
            skills: app.skills.clone(),
            plugin_host: Arc::clone(&app.plugin_host),
            mcp: Arc::clone(&app.mcp),
            proc_mgr: Arc::clone(&app.proc_mgr),
        }
    }
}

impl TuiRuntimeInspectorProvider for AppRuntimeInspectorProvider {
    fn runtime_inspector_snapshot(
        &self,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<TuiRuntimeInspectorSnapshot, String>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let mut entries = Vec::new();

            for skill in &self.skills {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::Skills,
                    skill.name.clone(),
                    TuiRuntimeInspectorStatus::Idle,
                    skill.description.clone(),
                ));
            }
            if self.skills.is_empty() {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::Skills,
                    "skills",
                    TuiRuntimeInspectorStatus::Idle,
                    "no skills discovered".to_owned(),
                ));
            }

            let hooks = self.plugin_host.catalog().manifests();
            if hooks.is_empty() {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::Hooks,
                    "hooks",
                    TuiRuntimeInspectorStatus::Idle,
                    "no verified plugins loaded".to_owned(),
                ));
            } else {
                for manifest in hooks {
                    let hook_names = manifest
                        .hooks
                        .iter()
                        .map(|h| h.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    entries.push(TuiRuntimeInspectorEntry::new(
                        TuiRuntimeSurface::Hooks,
                        manifest.name,
                        TuiRuntimeInspectorStatus::Active,
                        if hook_names.is_empty() {
                            "verified plugin".to_owned()
                        } else {
                            format!("hooks: {hook_names}")
                        },
                    ));
                }
            }

            if self.mcp.statuses.is_empty() {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::McpServers,
                    "mcp",
                    TuiRuntimeInspectorStatus::Idle,
                    "no MCP servers configured".to_owned(),
                ));
            } else {
                for status in &self.mcp.statuses {
                    let (state, detail) = if let Some(err) = &status.error {
                        (
                            TuiRuntimeInspectorStatus::Failed,
                            format!("{} tool(s), error: {err}", status.tool_count),
                        )
                    } else {
                        (
                            TuiRuntimeInspectorStatus::Active,
                            format!("{} tool(s) available", status.tool_count),
                        )
                    };
                    entries.push(TuiRuntimeInspectorEntry::new(
                        TuiRuntimeSurface::McpServers,
                        status.name.clone(),
                        state,
                        detail,
                    ));
                }
            }

            let cron_jobs = CronRegistry::new(self.store.clone())
                .list()
                .await
                .unwrap_or_default();
            if cron_jobs.is_empty() {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::CronJobs,
                    "cron",
                    TuiRuntimeInspectorStatus::Idle,
                    "no cron jobs".to_owned(),
                ));
            } else {
                for job in cron_jobs {
                    entries.push(TuiRuntimeInspectorEntry::new(
                        TuiRuntimeSurface::CronJobs,
                        job.name,
                        if job.enabled {
                            TuiRuntimeInspectorStatus::Active
                        } else {
                            TuiRuntimeInspectorStatus::Idle
                        },
                        job.schedule,
                    ));
                }
            }

            let tasks = self.proc_mgr.list_process_summaries().await;
            if tasks.is_empty() {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::BackgroundTasks,
                    "tasks",
                    TuiRuntimeInspectorStatus::Idle,
                    "no background tasks".to_owned(),
                ));
            } else {
                for (id, command, running, exit_code) in tasks {
                    let (status, detail) = if running {
                        (TuiRuntimeInspectorStatus::Active, command)
                    } else if exit_code.unwrap_or(0) == 0 {
                        (
                            TuiRuntimeInspectorStatus::Idle,
                            format!("exit {} — {command}", exit_code.unwrap_or(0)),
                        )
                    } else {
                        (
                            TuiRuntimeInspectorStatus::Failed,
                            format!("exit {} — {command}", exit_code.unwrap_or(-1)),
                        )
                    };
                    entries.push(TuiRuntimeInspectorEntry::new(
                        TuiRuntimeSurface::BackgroundTasks,
                        id,
                        status,
                        detail,
                    ));
                }
            }

            let memory_dir = self.data_dir.join("memory");
            match MemoryFabric::open(&memory_dir).await {
                Ok(fabric) => {
                    let files = fabric.memfs.list_files().await.unwrap_or_default();
                    let _ = fabric.shutdown().await;
                    entries.push(TuiRuntimeInspectorEntry::new(
                        TuiRuntimeSurface::Memory,
                        "memfs",
                        TuiRuntimeInspectorStatus::Active,
                        format!("{} file(s)", files.len()),
                    ));
                }
                Err(err) => entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::Memory,
                    "memfs",
                    TuiRuntimeInspectorStatus::Failed,
                    format!("open failed: {err}"),
                )),
            }

            let goals = vikram_loop::goal::list_session_goals(&self.store)
                .await
                .unwrap_or_default();
            if goals.is_empty() {
                entries.push(TuiRuntimeInspectorEntry::new(
                    TuiRuntimeSurface::Goals,
                    "goals",
                    TuiRuntimeInspectorStatus::Idle,
                    "no session goals",
                ));
            } else {
                for (session_id, goal) in goals {
                    let status = match goal.status() {
                        vikram_loop::goal::GoalStatus::Active => TuiRuntimeInspectorStatus::Active,
                        vikram_loop::goal::GoalStatus::Failed => TuiRuntimeInspectorStatus::Failed,
                        vikram_loop::goal::GoalStatus::Satisfied
                        | vikram_loop::goal::GoalStatus::Abandoned => {
                            TuiRuntimeInspectorStatus::Idle
                        }
                    };
                    let detail = format!(
                        "{} — {:?}/{:?} ({session_id})",
                        goal.completion_condition(),
                        goal.status(),
                        goal.verification()
                    );
                    entries.push(TuiRuntimeInspectorEntry::new(
                        TuiRuntimeSurface::Goals,
                        goal.goal_id().to_owned(),
                        status,
                        detail,
                    ));
                }
            }

            let _ = &self.workspace_root; // used for constructor symmetry / future checks
            Ok(TuiRuntimeInspectorSnapshot::new(entries))
        })
    }
}

/// Launches the OpenCode-ditto TUI wired to `VikramOsApp` with live `/provider`, `/model`,
/// and `/connect` switching.
pub async fn run_tui_swappable(
    app: &VikramOsApp,
    provider_label: &str,
    model_label: &str,
    swappable: Arc<vikram_providers::SwappableProvider>,
) -> Result<()> {
    let runtime_info = collect_tui_runtime_info(app).await;
    let home = vikram_home_dir();
    let pricing = home
        .as_deref()
        .and_then(|home| settings::pricing(home).ok())
        .unwrap_or_default();
    let context_window = home
        .as_deref()
        .and_then(|home| settings::context_window(home).ok())
        .unwrap_or(settings::DEFAULT_CONTEXT_WINDOW);
    let config = TuiConfig {
        session_id: new_session_id("tui"),
        workspace_root: app.workspace_root.clone(),
        model_label: model_label.to_owned(),
        provider_label: provider_label.to_owned(),
        theme_name: "default".to_owned(),
        permission_posture: to_tui_permission(app.permission_posture()),
        reasoning_mode: to_tui_reasoning(app.reasoning_mode()),
        runtime_info,
        pricing,
        context_window,
        tabs_store_path: home.map(|home| home.join("tui-tabs.json")),
    };
    let swappable_for_connect = Arc::clone(&swappable);
    let switch_cb: vikram_tui_v2::ProviderSwitchFn = Arc::new(move |id, model_opt| {
        let home = vikram_home_dir();
        let entry = find_provider(home.as_deref(), id)?
            .ok_or_else(|| format!("unknown provider `{id}`"))?;
        let (new_prov, new_id, chosen_model) =
            crate::runtime::build_provider_from_entry(home.as_deref(), &entry, model_opt)
                .map_err(|e| e.to_string())?;
        if let Some(h) = home.as_deref() {
            let _ = set_active_provider(h, &entry, Some(&chosen_model));
        }
        swappable.swap(new_prov);
        Ok((new_id, chosen_model))
    });
    let connect_cb: vikram_tui_v2::ProviderConnectFn = Arc::new(move |id, key| {
        let home = vikram_home_dir();
        let entry = find_provider(home.as_deref(), id)?
            .ok_or_else(|| format!("unknown provider `{id}`"))?;
        if let Some(h) = home.as_deref()
            && !entry.api_key_env.trim().is_empty()
        {
            set_home_env_secret(h, &entry.api_key_env, key)?;
        }
        if entry.model.trim().is_empty() {
            // Key stored; the TUI opens the model picker next.
            return Ok((entry.id.clone(), String::new()));
        }
        let (new_prov, new_id, chosen_model) =
            crate::runtime::build_provider_from_entry(home.as_deref(), &entry, None)
                .map_err(|e| e.to_string())?;
        if let Some(h) = home.as_deref() {
            let _ = set_active_provider(h, &entry, Some(&chosen_model));
        }
        swappable_for_connect.swap(new_prov);
        Ok((new_id, chosen_model))
    });
    let task_provider: Arc<dyn TuiTaskProvider> =
        Arc::new(ProcMgrTaskProvider(Arc::clone(&app.proc_mgr)));
    let entity_provider: Arc<dyn TuiEntityProvider> = Arc::new(RegistryEntityProvider::new(app));
    let permission_switch = permission_switch_fn(app);
    let reasoning_switch = reasoning_switch_fn(app);
    let model_provider: Arc<dyn vikram_tui_v2::TuiModelProvider> = Arc::new(CatalogModelProvider {
        home: vikram_home_dir(),
    });

    let doctor_provider: Arc<dyn TuiDoctorProvider> = Arc::new(AppDoctorProvider::new(app));
    let inspector_provider: Arc<dyn TuiRuntimeInspectorProvider> =
        Arc::new(AppRuntimeInspectorProvider::new(app));

    vikram_tui_v2::run_tui_with_runtime_inspector_services(
        config,
        app.sender(),
        app.bus.clone(),
        app.belief.clone(),
        Some(switch_cb),
        Some(permission_switch),
        Some(reasoning_switch),
        Some(task_provider),
        Some(entity_provider),
        Some(doctor_provider),
        Some(inspector_provider),
        Some(connect_cb),
        Some(model_provider),
    )
    .await?;
    Ok(())
}

async fn collect_tui_runtime_info(app: &VikramOsApp) -> TuiRuntimeInfo {
    let home = vikram_home_dir();
    let skills = app
        .skills
        .iter()
        .map(|s| (s.name.clone(), s.description.clone()))
        .collect();
    let plugins = app
        .plugin_host
        .catalog()
        .manifests()
        .into_iter()
        .map(|m| {
            let hooks = m
                .hooks
                .iter()
                .map(|h| h.as_str())
                .collect::<Vec<_>>()
                .join(",");
            (m.name, hooks)
        })
        .collect();
    let mcp_servers = app
        .mcp
        .statuses
        .iter()
        .map(|s| (s.name.clone(), s.tool_count, s.error.clone()))
        .collect();
    let cron_jobs = app
        .cron
        .list()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|j| (j.name, j.schedule, j.enabled))
        .collect();
    let raw_bots = app.bots.list_bots().await.unwrap_or_default();
    let bots = raw_bots
        .iter()
        .map(|b| (b.name.clone(), b.role.clone()))
        .collect();
    let bot_details = raw_bots
        .into_iter()
        .map(|b| {
            let mut allowed_tools: Vec<String> = b
                .allowed_tools
                .map(|set| set.into_iter().collect())
                .unwrap_or_default();
            allowed_tools.sort();
            TuiBotInfo {
                name: b.name,
                role: b.role,
                soul: b.soul_prompt,
                preferred_model: b.preferred_model,
                allowed_tools,
            }
        })
        .collect();
    let raw_hives = app.hives.list_hives().await.unwrap_or_default();
    let hives = raw_hives
        .iter()
        .map(|h| (h.name.clone(), h.members.len()))
        .collect();
    let mut hive_details = Vec::with_capacity(raw_hives.len());
    for h in raw_hives {
        let mut msgs: Vec<TuiHiveMessage> = app
            .hives
            .read_messages(&h.id, None)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| TuiHiveMessage {
                from_member: m.from_member,
                to_member: m.to_member,
                body: m.body,
                ts_ms: m.ts_ms,
            })
            .collect();
        msgs.sort_by_key(|m| m.ts_ms);
        let members = h
            .members
            .iter()
            .map(|m| {
                let kind_label = match &m.kind {
                    HiveMemberKind::Bot { .. } => format!("bot · {}", m.role),
                    HiveMemberKind::Subagent { .. } => format!("agent · {}", m.role),
                };
                (m.id.clone(), kind_label)
            })
            .collect();
        hive_details.push(TuiHiveInfo {
            id: h.id,
            name: h.name,
            description: h.description,
            members,
            messages: msgs,
        });
    }
    let custom_commands = crate::custom_commands::discover_custom_commands(&app.workspace_root)
        .into_iter()
        .map(|c| TuiCustomCommand {
            name: c.name,
            description: c.description,
            template: c.template,
            agent: c.agent,
            model: c.model,
            subagent: c.subagent,
        })
        .collect();
    let custom_agents =
        load_custom_agent_registry_for_runtime(&app.workspace_root, home.as_deref())
            .list_all()
            .into_iter()
            .map(|agent| TuiCustomAgent {
                name: agent.name.clone(),
                description: agent.description.clone(),
                mode: agent.mode.as_str().to_owned(),
                model: agent.model.as_ref().map(|m| m.as_short()),
                prompt: agent.prompt.clone(),
                steps: agent.steps,
                tools: agent.tools.iter().map(|(k, v)| (k.clone(), *v)).collect(),
                has_permission: agent.permission.is_some(),
                has_temperature: agent.temperature.is_some() || agent.top_p.is_some(),
                has_options: !agent.options.is_empty(),
                hidden: agent.hidden,
                source: agent
                    .source
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "config.json".to_owned()),
            })
            .collect();
    let providers = effective_providers(home.as_deref())
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            let key_status = if !p.requires_key() {
                "local".to_owned()
            } else if resolve_secret_for_env(home.as_deref(), &p.api_key_env).is_some() {
                "set".to_owned()
            } else {
                "missing".to_owned()
            };
            TuiProviderItem {
                id: p.id,
                name: p.name,
                kind: p.kind,
                base_url: p.base_url,
                model: p.model,
                key_status,
                api_key_env: p.api_key_env,
                custom: p.custom,
            }
        })
        .collect();
    let recent_sessions = app.store.list_sessions(25).await.unwrap_or_default();

    TuiRuntimeInfo {
        skills,
        plugins,
        mcp_servers,
        cron_jobs,
        bots,
        hives,
        providers,
        recent_sessions,
        custom_commands,
        custom_agents,
        bot_details,
        hive_details,
    }
}

/// Loads and base64-encodes `--image` attachments from disk.
pub fn load_image_attachments(paths: &[PathBuf]) -> Result<Vec<ImageAttachment>> {
    let mut attachments = Vec::with_capacity(paths.len());
    for path in paths {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let media_type = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            _ => {
                return Err(OsError::Config(format!(
                    "unsupported image format for `{}` (supported: png, jpg, jpeg, webp, gif)",
                    path.display()
                )));
            }
        };
        let bytes = std::fs::read(path).map_err(|err| {
            OsError::Config(format!("failed reading image `{}`: {err}", path.display()))
        })?;
        if bytes.is_empty() {
            return Err(OsError::Config(format!(
                "image file `{}` is empty",
                path.display()
            )));
        }
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let label = path.file_name().and_then(|s| s.to_str()).map(str::to_owned);
        attachments.push(ImageAttachment {
            media_type: media_type.to_owned(),
            data_base64,
            label,
        });
    }
    Ok(attachments)
}

/// Prompt plus appendable file context, with `-` meaning stdin.
fn read_stdin_text(stdin: &mut impl std::io::Read) -> Result<String> {
    let mut buf = String::new();
    stdin.read_to_string(&mut buf)?;
    let trimmed = buf.trim_end();
    if trimmed.is_empty() {
        return Err(OsError::Config(
            "stdin was empty; expected the prompt or file content on stdin".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Builds the effective `run` prompt from the positional prompt and `--file` paths.
///
/// A prompt (or file path) of `-` reads stdin. File contents are appended as clearly
/// delimited context blocks; stdin may only be consumed once.
pub fn build_run_prompt(prompt: &str, files: &[PathBuf]) -> Result<String> {
    build_run_prompt_with_stdin(prompt, files, &mut std::io::stdin())
}

/// [`build_run_prompt`] with an injectable stdin reader (for tests).
pub fn build_run_prompt_with_stdin(
    prompt: &str,
    files: &[PathBuf],
    stdin: &mut impl std::io::Read,
) -> Result<String> {
    let mut stdin_used = false;
    let mut text = if prompt.trim() == "-" {
        stdin_used = true;
        read_stdin_text(stdin)?
    } else {
        prompt.to_owned()
    };

    for path in files {
        let (label, content) = if path.as_os_str() == "-" {
            if stdin_used {
                return Err(OsError::Config(
                    "stdin (`-`) can only be read once; it was used for both the prompt and a \
                     `--file`"
                        .to_owned(),
                ));
            }
            stdin_used = true;
            ("stdin".to_owned(), read_stdin_text(stdin)?)
        } else {
            let content = std::fs::read_to_string(path).map_err(|err| {
                OsError::Config(format!(
                    "failed reading prompt file `{}`: {err}",
                    path.display()
                ))
            })?;
            (path.display().to_string(), content)
        };
        text.push_str(&format!(
            "\n\n--- file: {label} ---\n{content}\n--- end file: {label} ---\n"
        ));
    }

    Ok(text)
}

/// Chooses the session id for a `run` invocation.
///
/// `--continue` resumes `session` when both are given, otherwise the most recently
/// updated session in the kernel store. Without `--continue`, an explicit `session`
/// wins over a freshly generated `run-*` id.
pub async fn resolve_run_session(
    store: &KernelStore,
    session: Option<String>,
    continue_session: bool,
) -> Result<String> {
    if continue_session {
        if let Some(id) = session {
            return Ok(id);
        }
        return match store.list_sessions(1).await?.into_iter().next() {
            Some(summary) => Ok(summary.session_id),
            None => Err(OsError::Config(
                "cannot --continue: no prior session exists in the kernel store; run without \
                 --continue to start a new one"
                    .to_owned(),
            )),
        };
    }
    Ok(session.unwrap_or_else(|| new_session_id("run")))
}

/// Output format for one `vikram run` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum RunOutputFormat {
    /// Human-readable streamed text (default).
    #[default]
    Text,
    /// Final result only, as one pretty-printed JSON object.
    Json,
    /// Ordered typed JSONL stream terminated by a `run.completed` event.
    StreamJson,
}

impl RunOutputFormat {
    /// Stable CLI name of this format.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::StreamJson => "stream-json",
        }
    }
}

/// Resolves `--output-format` against the compatibility `--json` alias.
///
/// `--json` is exactly `--output-format json`; combining it with a different
/// format is an invalid invocation.
pub fn resolve_run_output_format(
    output_format: Option<RunOutputFormat>,
    json: bool,
) -> std::result::Result<RunOutputFormat, String> {
    match (output_format, json) {
        (None, false) => Ok(RunOutputFormat::Text),
        (None, true) => Ok(RunOutputFormat::Json),
        (Some(RunOutputFormat::Json), true) => Ok(RunOutputFormat::Json),
        (Some(format), true) => Err(format!(
            "`--json` is an alias for `--output-format json` and conflicts with `--output-format {}`",
            format.as_str()
        )),
        (Some(format), false) => Ok(format),
    }
}

/// Options for one `vikram run` invocation.
pub struct RunOptions<'a> {
    pub prompt: &'a str,
    pub images: &'a [ImageAttachment],
    pub max_steps: Option<u32>,
    pub session_id: String,
    pub output_format: RunOutputFormat,
    pub verify_runner: Option<Arc<dyn VerifyRunner>>,
    pub cancel: Option<CancellationToken>,
}

#[derive(Clone)]
struct RunTelemetryCollector {
    state: Arc<StdMutex<RunTelemetryState>>,
}

struct RunTelemetryState {
    safety: SafetyTelemetry,
    verification_provenance: Option<VerificationProvenance>,
}

impl RunTelemetryCollector {
    fn new(policy: &TurnPolicyConfig) -> Self {
        let state = TurnPolicyState::from_config(policy);
        Self {
            state: Arc::new(StdMutex::new(RunTelemetryState {
                safety: SafetyTelemetry::from_policy(&state),
                verification_provenance: None,
            })),
        }
    }

    fn capture(&self, policy: &TurnPolicyState) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.safety = SafetyTelemetry::from_policy(policy);
        state.verification_provenance = policy.verification_provenance.clone();
    }

    fn record_veto(&self, reason: &str) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.safety.veto_reasons.push(reason.to_owned());
    }

    fn safety(&self) -> SafetyTelemetry {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .safety
            .clone()
    }

    fn verification_provenance(&self) -> Option<VerificationProvenance> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .verification_provenance
            .clone()
    }
}

impl Default for RunTelemetryCollector {
    fn default() -> Self {
        Self::new(&TurnPolicyConfig::default())
    }
}

#[async_trait]
impl LoopHook for RunTelemetryCollector {
    async fn on_stop(
        &self,
        _session_id: &str,
        _assistant_text: &str,
        state: &TurnPolicyState,
    ) -> std::result::Result<HookDecision, LoopError> {
        self.capture(state);
        Ok(HookDecision::Continue)
    }
}

/// Final result of one `vikram run` invocation.
#[derive(Debug, Clone)]
pub struct RunReport {
    pub session_id: String,
    pub outcome: Option<TurnOutcome>,
    pub text: String,
    pub usage: TokenUsage,
    pub safety: SafetyTelemetry,
    pub verification_provenance: Option<VerificationProvenance>,
    /// Configured model used for pricing this report, when one is configured.
    pub pricing_model: Option<String>,
    /// Estimated USD for this run's usage, or `None` when the model is unpriced.
    pub estimated_cost_usd: Option<f64>,
}

impl Default for RunReport {
    fn default() -> Self {
        let policy = TurnPolicyState::from_config(&TurnPolicyConfig::default());
        Self {
            session_id: String::new(),
            outcome: None,
            text: String::new(),
            usage: TokenUsage::default(),
            safety: SafetyTelemetry::from_policy(&policy),
            verification_provenance: None,
            pricing_model: None,
            estimated_cost_usd: None,
        }
    }
}

impl RunReport {
    /// Machine-readable representation printed by `run --json`.
    pub fn to_json(&self) -> serde_json::Value {
        let outcome = match &self.outcome {
            None => serde_json::Value::Null,
            Some(TurnOutcome::Completed) => serde_json::json!("completed"),
            Some(TurnOutcome::Cancelled) => serde_json::json!("cancelled"),
            Some(TurnOutcome::Refused) => serde_json::json!("refused"),
            Some(TurnOutcome::BudgetExhausted { reason }) => {
                serde_json::json!({ "budget_exhausted": { "reason": reason } })
            }
            Some(TurnOutcome::Failed { error }) => {
                serde_json::json!({ "failed": { "error": error } })
            }
        };
        serde_json::json!({
            "session_id": self.session_id,
            "outcome": outcome,
            "text": self.text,
            "usage": self.usage,
            "total_input_tokens": self.usage.prompt_tokens(),
            "total_output_tokens": self.usage.total_output_tokens(),
            "total_tokens": self.usage.total_tokens(),
            "cache_read_rate_pct": self.usage.cache_read_rate_pct(),
            "pricing_model": &self.pricing_model,
            "estimated_cost_usd": self.estimated_cost_usd,
            "safety": self.safety.to_json(),
            "verification_provenance": &self.verification_provenance,
        })
    }

    fn apply_telemetry(
        &mut self,
        safety: SafetyTelemetry,
        verification_provenance: Option<VerificationProvenance>,
    ) {
        self.safety = safety;
        self.verification_provenance = verification_provenance;
    }

    fn apply_cost_estimate(
        &mut self,
        model: Option<String>,
        prices: &std::collections::HashMap<String, TokenPrice>,
    ) {
        self.estimated_cost_usd = model
            .as_deref()
            .and_then(|model| estimate_cost_usd(prices, model, &self.usage));
        self.pricing_model = model;
    }
}

/// Final result of one `vikram run` invocation.
#[derive(Debug, Clone, Default)]
pub struct RunResult {
    /// The final report (identical payload to `--output-format json`).
    pub report: RunReport,
    /// True when the outer 30-minute run timeout fired before the turn ended.
    pub timed_out: bool,
}

/// Runs one autonomous turn using the full 4-plane `VikramOsApp` container.
pub async fn run_app_prompt(
    app: &VikramOsApp,
    prompt: &str,
    max_steps: Option<u32>,
    with_verify: bool,
) -> Result<()> {
    run_app_prompt_with_images(app, prompt, &[], max_steps, with_verify).await
}

/// Runs one autonomous turn (with optional multimodal images) using `VikramOsApp`.
pub async fn run_app_prompt_with_images(
    app: &VikramOsApp,
    prompt: &str,
    images: &[ImageAttachment],
    max_steps: Option<u32>,
    with_verify: bool,
) -> Result<()> {
    let verify: Option<Arc<dyn VerifyRunner>> = with_verify
        .then(|| Arc::new(CargoCheckRunner::new(app.sandbox_profile)) as Arc<dyn VerifyRunner>);
    run_app_prompt_with_options(
        app,
        RunOptions {
            prompt,
            images,
            max_steps,
            session_id: new_session_id("run"),
            output_format: RunOutputFormat::Text,
            verify_runner: verify,
            cancel: None,
        },
    )
    .await
    .map(|_| ())
}

/// Runs one autonomous turn with full `run` options and returns its final result.
///
/// In `json` mode assistant text is collected into the report instead of being
/// printed to stdout; diagnostics still stream to stderr. In `stream-json` mode
/// every kernel event is written to stdout as one typed JSONL line, terminated
/// by a `run.completed` event.
pub async fn run_app_prompt_with_options(
    app: &VikramOsApp,
    opts: RunOptions<'_>,
) -> Result<RunResult> {
    let mut stdout = std::io::stdout();
    run_app_prompt_into(app, opts, None, &mut stdout).await
}

pub async fn run_app_companion_prompt(
    app: &VikramOsApp,
    opts: RunOptions<'_>,
) -> Result<RunResult> {
    let mut stdout = std::io::stdout();
    let home = vikram_home_dir();
    let persona = crate::runtime::companion_persona(home.as_deref());
    let prefix = crate::runtime::companion_prefix(&app.workspace_root, Some(&persona));
    run_app_prompt_into(app, opts, Some(prefix), &mut stdout).await
}

fn should_capture_turn_snapshot(tool_calls: u32, snapshots_enabled: bool) -> bool {
    snapshots_enabled && tool_calls > 0
}

fn format_run_snapshot_label(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        "run".to_owned()
    } else {
        format!("run:{trimmed}")
    }
}

/// Whether a bus event belongs to this turn. Fixed session ids (`companion`) can have a
/// queued turn ahead of ours (startup greeting, typed ask-bar), so events from a different
/// turn on the same session are ignored until our own `UserPrompt` appears.
fn event_belongs_to_own_turn(
    event: &vikram_kernel::Event,
    session_id: &str,
    own_prompt: &str,
    seen_own_prompt: &mut bool,
) -> bool {
    if event.session_id != session_id {
        return false;
    }
    if !*seen_own_prompt {
        if let EventMsg::UserPrompt { text } = &event.msg
            && text.trim() == own_prompt.trim()
        {
            *seen_own_prompt = true;
            return true;
        }
        return false;
    }
    true
}

async fn run_app_prompt_into(
    app: &VikramOsApp,
    opts: RunOptions<'_>,
    system_override: Option<Vec<vikram_loop::ChatMessage>>,
    writer: &mut dyn std::io::Write,
) -> Result<RunResult> {
    let mut policy = TurnPolicyConfig {
        max_steps: opts.max_steps,
        permissions: app.permission_posture(),
        reasoning: app.reasoning_mode(),
        ..TurnPolicyConfig::default()
    };
    let telemetry = RunTelemetryCollector::new(&policy);
    policy.hooks.push(Arc::new(telemetry.clone()));
    let coord = app.coordinator_with_prefix(policy, opts.verify_runner, system_override)?;

    let session_id = opts.session_id;
    let mut rx = app.bus.subscribe();
    let renderer = EventRenderer::new(false);
    let mut report = RunReport {
        session_id: session_id.clone(),
        ..RunReport::default()
    };
    let mut emitter = match opts.output_format {
        RunOutputFormat::StreamJson => Some(StreamJsonEmitter::new(writer)),
        RunOutputFormat::Text | RunOutputFormat::Json => None,
    };
    let mut timed_out = false;
    let mut tool_calls: u32 = 0;

    let op = if opts.images.is_empty() {
        Op::UserPrompt {
            text: opts.prompt.to_owned(),
            delivery: DeliveryMode::Queue,
        }
    } else {
        Op::UserPromptMultimodal {
            text: opts.prompt.to_owned(),
            images: opts.images.to_vec(),
            delivery: DeliveryMode::Queue,
        }
    };

    coord.submit(submission(&session_id, 0, op)).await?;

    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    let cancel = opts.cancel.clone();
    let own_prompt = opts.prompt.to_owned();
    let mut seen_own_prompt = false;
    let mut interrupted = false;
    loop {
        let received = tokio::select! {
            _ = async {
                match cancel.as_ref() {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }, if cancel.is_some() && !interrupted => {
                interrupted = true;
                coord
                    .submit(submission(&session_id, 0, Op::Interrupt))
                    .await?;
                continue;
            }
            received = tokio::time::timeout_at(deadline, rx.recv()) => received,
        };
        match received {
            Err(_) => {
                eprintln!("error: run timed out after {}s", RUN_TIMEOUT.as_secs());
                timed_out = true;
                coord
                    .submit(submission(&session_id, 0, Op::Interrupt))
                    .await?;
                break;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(missed))) => {
                eprintln!("warning: event stream lagged, dropped {missed} event(s)");
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Ok(Ok(event)) => {
                if !event_belongs_to_own_turn(
                    &event,
                    &session_id,
                    &own_prompt,
                    &mut seen_own_prompt,
                ) {
                    continue;
                }
                if let Some(emitter) = emitter.as_mut() {
                    emitter.emit_event(&event)?;
                }
                match &event.msg {
                    EventMsg::TextDelta { text } => {
                        report.text.push_str(text);
                        if opts.output_format == RunOutputFormat::Text {
                            renderer.render(&event);
                        }
                    }
                    EventMsg::TurnFinished { outcome, usage } => {
                        report.outcome = Some(outcome.clone());
                        report.usage = *usage;
                        if opts.output_format == RunOutputFormat::Text {
                            renderer.render(&event);
                        }
                        break;
                    }
                    EventMsg::StopVetoed { reason, .. } => telemetry.record_veto(reason),
                    EventMsg::ToolCallCompleted { .. } => {
                        tool_calls = tool_calls.saturating_add(1);
                        renderer.render(&event);
                    }
                    _ => {
                        renderer.render(&event);
                    }
                }
            }
        }
    }

    if interrupted && report.outcome.is_none() && !timed_out {
        report.outcome = Some(TurnOutcome::Cancelled);
    }
    coord.await_idle(&session_id).await;
    coord.shutdown().await;
    report.apply_telemetry(telemetry.safety(), telemetry.verification_provenance());
    let pricing_home = vikram_home_dir();
    let (pricing_model, pricing_cards) = match pricing_home.as_deref() {
        Some(home) => (
            settings::configured_model(home).ok().flatten(),
            settings::pricing(home).unwrap_or_default(),
        ),
        None => (None, std::collections::HashMap::new()),
    };
    report.apply_cost_estimate(pricing_model, &pricing_cards);
    persist_session_report(app, &report).await?;

    if !timed_out
        && matches!(report.outcome, Some(TurnOutcome::Completed))
        && should_capture_turn_snapshot(tool_calls, app.snapshots_enabled)
    {
        let _ = capture_turn_snapshot_record(
            &app.workspace_root,
            &app.data_dir,
            &format_run_snapshot_label(&session_id),
        );
    }

    if let Some(mut emitter) = emitter {
        let status = TerminalStatus::for_outcome(report.outcome.as_ref(), timed_out);
        emitter.emit_terminal(&report, status, now_ms())?;
    }

    Ok(RunResult { report, timed_out })
}

const SESSION_REPORTS_SPACE: &str = "session_reports";
const SESSION_REPORT_KIND: &str = "report";
const NEVER_EXPIRES_MS: u64 = i64::MAX as u64;

/// Persists one durable per-session report artifact and indexes its latest report by session.
async fn persist_session_report(app: &VikramOsApp, report: &RunReport) -> Result<()> {
    let bytes = serde_json::to_vec(&report.to_json())?;
    let artifact_uri = app.store.put_artifact(&bytes).await?;
    let saved_ms = now_ms();
    app.store
        .put_tuple(BlackboardTuple {
            id: format!("session-report:{}", report.session_id),
            space: SESSION_REPORTS_SPACE.to_owned(),
            kind: SESSION_REPORT_KIND.to_owned(),
            payload: serde_json::json!({
                "session_id": report.session_id,
                "artifact_uri": artifact_uri,
                "saved_ms": saved_ms,
            }),
            owner: "vikram".to_owned(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: saved_ms,
        })
        .await?;
    Ok(())
}

/// Executes one autonomous turn in the requested output format.
///
/// `stream-json` writes one typed JSONL line per kernel event to `writer` and
/// terminates the stream with a `run.completed` event; `text` keeps the
/// historical stdout rendering and `json` only collects the assistant text
/// into the report.
pub async fn run_app_prompt_with_format(
    app: &VikramOsApp,
    prompt: &str,
    max_steps: Option<u32>,
    with_verify: bool,
    output_format: RunOutputFormat,
    writer: &mut dyn std::io::Write,
) -> Result<RunResult> {
    let verify: Option<Arc<dyn VerifyRunner>> = with_verify
        .then(|| Arc::new(CargoCheckRunner::new(app.sandbox_profile)) as Arc<dyn VerifyRunner>);
    run_app_prompt_into(
        app,
        RunOptions {
            prompt,
            images: &[],
            max_steps,
            session_id: new_session_id("run"),
            output_format,
            verify_runner: verify,
            cancel: None,
        },
        None,
        writer,
    )
    .await
}

// ---------------------------------------------------------------------------
// chat
// ---------------------------------------------------------------------------

fn parse_chat_slash_command(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let args = parts.next().unwrap_or("");
    Some((cmd, args))
}

/// Builds the custom agent registry from explicit discovery roots plus
/// config-defined `agents`/`agent`/`mode` maps in the layered config.
///
/// Markdown roots are scanned lowest-to-highest precedence and the merged
/// config maps are overlaid last (highest precedence), matching `custom_agents`
/// semantics. Project config layers remain trust-gated by the layered loader.
fn load_custom_agent_registry_with_roots(
    workspace: &Path,
    vikram_home: Option<&Path>,
    opencode_config_home: Option<&Path>,
) -> std::result::Result<AgentRegistry, String> {
    let config_value = match vikram_home {
        Some(home) => {
            let document = settings::read_document_in_workspace(home, workspace)?;
            (!document.is_empty()).then_some(serde_json::Value::Object(document))
        }
        None => None,
    };
    crate::custom_agents::discover_agent_registry_with_roots(
        workspace,
        vikram_home,
        opencode_config_home,
        config_value.as_ref(),
    )
    .map_err(|err| err.to_string())
}

fn load_custom_agent_registry(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> std::result::Result<AgentRegistry, String> {
    let opencode_home = crate::custom_agents::default_opencode_config_dir();
    load_custom_agent_registry_with_roots(workspace, vikram_home, opencode_home.as_deref())
}

/// Loads the custom agent registry for interactive runtimes, warning and falling back
/// to markdown-only discovery when the config overlay cannot be read/validated.
fn load_custom_agent_registry_for_runtime(
    workspace: &Path,
    vikram_home: Option<&Path>,
) -> AgentRegistry {
    match load_custom_agent_registry(workspace, vikram_home) {
        Ok(registry) => registry,
        Err(err) => {
            eprintln!(
                "warning: failed loading custom agents ({err}); using markdown definitions only"
            );
            let opencode_home = crate::custom_agents::default_opencode_config_dir();
            AgentRegistry::from_agents(crate::custom_agents::discover_custom_agents_with_roots(
                workspace,
                vikram_home,
                opencode_home.as_deref(),
            ))
        }
    }
}

fn resolve_custom_agent_model_selection(agent: &CustomAgent) -> Option<CommandModelSelection> {
    let model = agent.model.as_ref()?;
    CommandModelSelection::from_explicit(&model.provider, &model.model, model.variant.as_deref())
}

fn format_command_model_selection(selection: &CommandModelSelection) -> String {
    match selection.variant.as_deref() {
        Some(variant) => format!("{}/{}#{variant}", selection.provider_id, selection.model),
        None => format!("{}/{}", selection.provider_id, selection.model),
    }
}

/// Prepends an agent's system prompt to the expanded command text with explicit
/// delimiters. Vikram has no per-turn system-message op, so this is the only way to
/// carry custom agent instructions through the existing `Op::UserPrompt`/`SubagentSpec`
/// surfaces without inventing fake executor support.
fn compose_custom_agent_prompt(expanded: &str, agent: Option<&CustomAgent>) -> String {
    let Some(prompt) = agent
        .and_then(|agent| agent.prompt.as_deref())
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
    else {
        return expanded.to_owned();
    };
    let name = agent.map(|agent| agent.name.as_str()).unwrap_or("agent");
    format!(
        "[Custom agent `{name}` instructions — prepended because Vikram has no per-turn system-prompt switch]\n{prompt}\n[End custom agent instructions]\n\n{expanded}"
    )
}

/// OpenCode agent `tools` keys mapped to the exact Vikram tool-registry names that
/// implement the capability. `CapabilityLease::allows_tool` is an exact-name match, so
/// permission-action aliases (`ACTION_ALIAS_GROUPS`) are not sufficient here.
///
/// The sources are the OpenCode tool plugin names/renames (`read`, `edit`, `write`,
/// `patch`/`apply_patch`, `glob`, `grep`, `shell`/`bash`, `webfetch`, `websearch`,
/// `subagent`/`task`, `question`, `skill`, `todowrite`) mapped onto registered Vikram
/// names from `vikram-tools`, `vikram-loop`, `vikram-hive`, and `vikram-os`.
const OPENCODE_AGENT_TOOL_MAP: &[(&str, &[&str])] = &[
    ("read", &["fs.read"]),
    ("file.read", &["fs.read"]),
    ("read_file", &["fs.read"]),
    ("view", &["fs.read"]),
    ("edit", &["fs.edit"]),
    ("write", &["fs.write"]),
    ("write_file", &["fs.write"]),
    ("file.write", &["fs.write"]),
    ("patch", &["fs.patch"]),
    ("apply_patch", &["fs.patch"]),
    ("glob", &["search.glob"]),
    ("grep", &["search.grep"]),
    ("bash", &["shell.run"]),
    ("shell", &["shell.run"]),
    ("shell.exec", &["shell.run"]),
    ("terminal.run", &["shell.run"]),
    ("execute", &["shell.run"]),
    ("exec", &["shell.run"]),
    ("shell_exec", &["shell.run"]),
    ("webfetch", &["web.fetch"]),
    ("web_fetch", &["web.fetch"]),
    ("fetch", &["web.fetch"]),
    ("websearch", &["web.search"]),
    ("web_search", &["web.search"]),
    ("search_web", &["web.search"]),
    ("task", &["subagent.spawn"]),
    ("subagent", &["subagent.spawn"]),
    ("delegate", &["subagent.spawn"]),
    ("question", &["ask.user"]),
    ("ask_user", &["ask.user"]),
    ("skill", &["skill", "skills.list", "skills.read"]),
    ("todowrite", &["plan.update"]),
    ("todo.write", &["plan.update"]),
    ("todos.write", &["plan.update"]),
];

/// Known OpenCode tool/action keys with no matching tool in the Vikram registry.
const OPENCODE_UNSUPPORTED_AGENT_TOOL_KEYS: &[(&str, &str)] = &[
    (
        "todoread",
        "Vikram has no todo-read tool; plan state is surfaced in prompt context",
    ),
    ("todo.read", "Vikram has no todo-read tool"),
    ("todos.read", "Vikram has no todo-read tool"),
    (
        "cancel",
        "Vikram interrupts turns out of band, not via a tool",
    ),
    ("classify", "Vikram has no classify tool"),
    ("generate_image", "Vikram has no image-generation tool"),
    ("generate_video", "Vikram has no video-generation tool"),
    (
        "experimental_image_generate",
        "Vikram has no image-generation tool",
    ),
    (
        "experimental_video_generate",
        "Vikram has no video-generation tool",
    ),
    (
        "external_directory",
        "Vikram enforces workspace containment through capability leases, not a tool",
    ),
    (
        "external-directory",
        "Vikram enforces workspace containment through capability leases, not a tool",
    ),
    (
        "external_dir",
        "Vikram enforces workspace containment through capability leases, not a tool",
    ),
    (
        "external-dir",
        "Vikram enforces workspace containment through capability leases, not a tool",
    ),
    (
        "artifact_publish",
        "no artifact-publish tool is registered in the Vikram tool registry",
    ),
    (
        "artifact.publish",
        "no artifact-publish tool is registered in the Vikram tool registry",
    ),
    (
        "artifact-publish",
        "no artifact-publish tool is registered in the Vikram tool registry",
    ),
    (
        "publish_artifact",
        "no artifact-publish tool is registered in the Vikram tool registry",
    ),
];

/// Built-in Vikram tool names present in the runtime registry, including
/// non-dotted companion tools. Explicit registered names and dynamic
/// `mcp.<server>.<tool>` / `plugin.*` ids are passed through verbatim; any other
/// key is reported as unknown instead of silently typed into the allowlist.
const VIKRAM_REGISTERED_TOOL_NAMES: &[&str] = &[
    "ask.user",
    "bot.list",
    "bot.run",
    "browser.click",
    "browser.close",
    "browser.console",
    "browser.dom",
    "browser.eval",
    "browser.links",
    "browser.navigate",
    "browser.screenshot",
    "browser.scroll",
    "browser.stream",
    "browser.tabs",
    "browser.text",
    "browser.type",
    "checkpoint.list",
    "checkpoint.restore",
    "code.execute",
    "code.outline",
    "code.references",
    "code.repomap",
    "code.symbols",
    "computer.click",
    "computer.focus",
    "computer.guide",
    "computer.elements",
    "computer.key",
    "computer.screenshot",
    "computer.scroll",
    "computer.type",
    "computer.windows",
    "cron.create",
    "cron.delete",
    "cron.list",
    "cron.run_now",
    "cron.toggle",
    "cron.update",
    "db.query",
    "db.tables",
    "doc.read",
    "fs.copy",
    "fs.delete",
    "fs.edit",
    "fs.list",
    "fs.move",
    "fs.patch",
    "fs.read",
    "fs.stat",
    "fs.write",
    "git.branch",
    "git.checkout",
    "git.commit",
    "git.diff",
    "git.log",
    "git.status",
    "goal.set",
    "goal.update",
    "hive.message",
    "hive.status",
    "lcm.describe",
    "lcm.expand",
    "lcm.grep",
    "lsp.definition",
    "lsp.diagnostics",
    "lsp.hover",
    "lsp.references",
    "media.play",
    "media.probe",
    "media.status",
    "media.stop",
    "memory.assert",
    "memory.forget",
    "memory.note",
    "memory.search",
    "output.read",
    "plan.update",
    "process.kill",
    "process.list",
    "process.read",
    "process.spawn",
    "process.write",
    "search.glob",
    "search.grep",
    "session.search",
    "shell.run",
    "skill",
    "skill.compile",
    "skill.create",
    "skill.delete",
    "skills.list",
    "skills.read",
    "subagent.spawn",
    "system.info",
    "ticket.comment",
    "ticket.create",
    "ticket.delete",
    "ticket.list",
    "ticket.update",
    "time.now",
    "tools.search",
    "verify.run",
    "web.fetch",
    "web.search",
    "draw",
    "plan_steps",
    "open",
    "remember_commitment",
    "update_commitment",
    "show_list",
    "pin_avatar",
    "see_photo",
    "snooze_reminder",
    "list_commitments",
    "start_focus",
    "stop_focus",
    "schedule_job",
    "list_jobs",
    "about_vikram",
    "send_agent",
    "stop_agent",
    "agent_report",
    "sync_memory",
    "export_diagnostics",
];

fn opencode_agent_tool_approx_note(key: &str) -> Option<&'static str> {
    match key {
        "todowrite" | "todo.write" | "todos.write" => Some(
            "mapped to `plan.update`, the Vikram session task-checklist tool (no `todo.write` tool is registered)",
        ),
        _ => None,
    }
}

enum AgentToolKeyResolution {
    Mapped {
        targets: &'static [&'static str],
        approx_note: Option<&'static str>,
    },
    Explicit,
    Unsupported(&'static str),
    Unknown,
}

fn resolve_agent_tool_key(key: &str) -> AgentToolKeyResolution {
    if let Some((_, targets)) = OPENCODE_AGENT_TOOL_MAP
        .iter()
        .find(|(alias, _)| *alias == key)
    {
        return AgentToolKeyResolution::Mapped {
            targets,
            approx_note: opencode_agent_tool_approx_note(key),
        };
    }
    if let Some((_, reason)) = OPENCODE_UNSUPPORTED_AGENT_TOOL_KEYS
        .iter()
        .find(|(alias, _)| *alias == key)
    {
        return AgentToolKeyResolution::Unsupported(reason);
    }
    if VIKRAM_REGISTERED_TOOL_NAMES.contains(&key)
        || key.starts_with("mcp.")
        || key.starts_with("plugin.")
    {
        return AgentToolKeyResolution::Explicit;
    }
    AgentToolKeyResolution::Unknown
}

fn describe_agent_tool_key(key: &str) -> String {
    match resolve_agent_tool_key(key) {
        AgentToolKeyResolution::Mapped { targets, .. } => {
            format!("{key} -> {}", targets.join("/"))
        }
        AgentToolKeyResolution::Unsupported(_) => format!("{key} (no Vikram equivalent)"),
        AgentToolKeyResolution::Explicit | AgentToolKeyResolution::Unknown => key.to_owned(),
    }
}

/// Converts legacy OpenCode `tools` toggles into the allowlist shape accepted by
/// `SubagentSpec`.
///
/// OpenCode's tool map is deny-oriented: unlisted tools stay enabled unless `'*': false`
/// flips the default. `SubagentSpec.allowed_tools` is an allowlist only, so:
/// - `'*': false` yields an allowlist of explicit `true` tools mapped to real Vikram
///   registry names (possibly empty = deny all); unmappable/unsupported entries warn.
/// - `'*': true` allows all; explicit `false` deny exceptions cannot be represented and
///   are reported instead of silently ignored or over-restricting the allowlist.
/// - without `'*'`, `false` entries are deny exceptions that cannot be represented by an
///   allowlist; they are reported and no allowlist is passed (avoiding over-restriction).
fn derive_custom_agent_allowed_tools(
    agent: Option<&CustomAgent>,
) -> (Option<HashSet<String>>, Vec<String>) {
    let Some(agent) = agent else {
        return (None, Vec::new());
    };
    if agent.tools.is_empty() {
        return (None, Vec::new());
    }
    let mut warnings = Vec::new();
    match agent.tools.get("*").copied() {
        Some(false) => {
            let mut allowed = HashSet::new();
            let mut explicitly_disabled = HashSet::new();
            for (name, enabled) in &agent.tools {
                if name == "*" {
                    continue;
                }
                match resolve_agent_tool_key(name) {
                    AgentToolKeyResolution::Mapped {
                        targets,
                        approx_note,
                    } => {
                        if *enabled {
                            for target in targets {
                                allowed.insert((*target).to_owned());
                            }
                            if let Some(note) = approx_note {
                                warnings.push(format!(
                                    "custom agent `{}` tool `{name}` is approximately {note}",
                                    agent.name
                                ));
                            }
                        } else {
                            for target in targets {
                                explicitly_disabled.insert((*target).to_owned());
                            }
                        }
                    }
                    AgentToolKeyResolution::Explicit => {
                        if *enabled {
                            allowed.insert(name.clone());
                        } else {
                            explicitly_disabled.insert(name.clone());
                        }
                    }
                    AgentToolKeyResolution::Unsupported(reason) => {
                        if *enabled {
                            warnings.push(format!(
                                "custom agent `{}` enables `{name}`, which has no Vikram tool equivalent ({reason}); it is omitted from the subagent allowlist",
                                agent.name
                            ));
                        }
                    }
                    AgentToolKeyResolution::Unknown => {
                        if *enabled {
                            allowed.insert(name.clone());
                            warnings.push(format!(
                                "custom agent `{}` tool key `{name}` is not a known OpenCode alias or registered Vikram built-in; passing it through verbatim (it only matches a tool registered under that exact name)",
                                agent.name
                            ));
                        } else {
                            explicitly_disabled.insert(name.clone());
                        }
                    }
                }
            }
            let mut removed: Vec<String> = allowed
                .iter()
                .filter(|tool| explicitly_disabled.contains(*tool))
                .cloned()
                .collect();
            if !removed.is_empty() {
                allowed.retain(|tool| !explicitly_disabled.contains(tool));
                removed.sort();
                for tool in removed {
                    warnings.push(format!(
                        "custom agent `{}` explicitly disables `{tool}`; deny wins, so it was removed from the subagent allowlist",
                        agent.name
                    ));
                }
            }
            (Some(allowed), warnings)
        }
        Some(true) => {
            let disabled: Vec<String> = agent
                .tools
                .iter()
                .filter(|(name, enabled)| name.as_str() != "*" && !**enabled)
                .map(|(name, _)| describe_agent_tool_key(name))
                .collect();
            if !disabled.is_empty() {
                warnings.push(format!(
                    "custom agent `{}` disables tools ({}) under `'*': true`; deny exceptions cannot be enforced by a subagent allowlist",
                    agent.name,
                    disabled.join(", ")
                ));
            }
            (None, warnings)
        }
        None => {
            let disabled: Vec<String> = agent
                .tools
                .iter()
                .filter(|(_, enabled)| !**enabled)
                .map(|(name, _)| describe_agent_tool_key(name))
                .collect();
            if !disabled.is_empty() {
                warnings.push(format!(
                    "custom agent `{}` disables tools ({}) without `'*': false`; deny-map entries cannot be represented as a subagent allowlist and are not enforced",
                    agent.name,
                    disabled.join(", ")
                ));
            }
            (None, warnings)
        }
    }
}

fn should_dispatch_custom_subagent(
    command_subagent: Option<bool>,
    agent: Option<&CustomAgent>,
) -> bool {
    command_subagent.unwrap_or_else(|| agent.is_some_and(|agent| agent.mode == AgentMode::Subagent))
}

fn inline_agent_limitation_warnings(agent: &CustomAgent) -> Vec<String> {
    let mut warnings = Vec::new();
    if !agent.tools.is_empty() {
        warnings.push(format!(
            "custom agent `{}` defines tool toggles; inline chat execution does not enforce per-agent tool allow/deny maps",
            agent.name
        ));
    }
    if agent.permission.is_some() {
        warnings.push(format!(
            "custom agent `{}` defines permissions; inline chat execution does not enforce per-agent permission rules",
            agent.name
        ));
    }
    if agent.steps.is_some() {
        warnings.push(format!(
            "custom agent `{}` defines steps; inline chat turns do not apply a per-turn step budget (steps apply to subagent dispatch)",
            agent.name
        ));
    }
    if agent.temperature.is_some() || agent.top_p.is_some() {
        warnings.push(format!(
            "custom agent `{}` defines sampling parameters; inline chat execution does not apply per-agent temperature/top_p",
            agent.name
        ));
    }
    if !agent.options.is_empty() {
        warnings.push(format!(
            "custom agent `{}` defines options; inline chat execution does not apply per-agent provider options",
            agent.name
        ));
    }
    warnings
}

fn subagent_agent_limitation_warnings(agent: &CustomAgent) -> Vec<String> {
    let mut warnings = Vec::new();
    if agent.permission.is_some() {
        warnings.push(format!(
            "custom agent `{}` defines permissions; subagent dispatch does not enforce per-agent permission rules (parent lease still applies)",
            agent.name
        ));
    }
    if agent.temperature.is_some() || agent.top_p.is_some() {
        warnings.push(format!(
            "custom agent `{}` defines sampling parameters; subagent dispatch does not apply per-agent temperature/top_p",
            agent.name
        ));
    }
    if !agent.options.is_empty() {
        warnings.push(format!(
            "custom agent `{}` defines options; subagent dispatch does not apply per-agent provider options",
            agent.name
        ));
    }
    warnings
}

#[derive(Debug, Clone, PartialEq)]
struct ChatCustomCommandInvocation {
    name: String,
    /// Expanded command template before agent instructions are prepended.
    template_expanded: String,
    /// Prompt sent to the model/subagent, including a resolved agent's prompt block.
    expanded: String,
    /// Effective model: command model wins over resolved agent model.
    model: Option<CommandModelSelection>,
    agent: Option<String>,
    agent_found: bool,
    agent_mode: Option<AgentMode>,
    /// Raw `subagent`/`subtask` command flag.
    subagent: Option<bool>,
    /// Effective dispatch decision (command flag or agent `mode: subagent`).
    dispatch_subagent: bool,
    agent_steps: Option<u64>,
    allowed_tools: Option<HashSet<String>>,
    warnings: Vec<String>,
}

fn expand_chat_custom_command(
    line: &str,
    commands: &[crate::custom_commands::CustomSlashCommand],
    agents: &AgentRegistry,
) -> Option<ChatCustomCommandInvocation> {
    let (cmd, args) = parse_chat_slash_command(line)?;
    let name = cmd.trim_start_matches('/').to_ascii_lowercase();
    let found = commands.iter().find(|c| c.name == name)?;
    let template_expanded =
        crate::custom_commands::expand_custom_command_template(&found.template, args);
    let mut warnings = Vec::new();
    let command_model = found
        .model
        .as_deref()
        .and_then(CommandModelSelection::parse_short);
    if found.model.is_some() && command_model.is_none() {
        warnings.push(format!(
            "invalid model `{}` in custom command `{}`; falling back to agent model or current provider",
            found.model.as_deref().unwrap_or(""),
            found.name
        ));
    }
    let requested_agent = found
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let resolved_agent = requested_agent.as_deref().and_then(|name| agents.get(name));
    if let Some(requested) = requested_agent.as_deref()
        && resolved_agent.is_none()
    {
        warnings.push(format!(
            "custom agent `{requested}` not found in the custom agent registry; running command without agent settings"
        ));
    }
    let model =
        command_model.or_else(|| resolved_agent.and_then(resolve_custom_agent_model_selection));
    let expanded = compose_custom_agent_prompt(&template_expanded, resolved_agent);
    let dispatch_subagent = should_dispatch_custom_subagent(found.subagent, resolved_agent);
    let (allowed_tools, tool_warnings) = derive_custom_agent_allowed_tools(resolved_agent);
    if dispatch_subagent {
        warnings.extend(tool_warnings);
        if let Some(agent) = resolved_agent {
            warnings.extend(subagent_agent_limitation_warnings(agent));
        }
    } else if let Some(agent) = resolved_agent {
        warnings.extend(inline_agent_limitation_warnings(agent));
    }
    Some(ChatCustomCommandInvocation {
        name: found.name.clone(),
        template_expanded,
        expanded,
        model,
        agent: requested_agent,
        agent_found: resolved_agent.is_some(),
        agent_mode: resolved_agent.map(|agent| agent.mode),
        subagent: found.subagent,
        dispatch_subagent,
        agent_steps: resolved_agent.and_then(|agent| agent.steps),
        allowed_tools,
        warnings,
    })
}

/// Warns when an agent's mapped tool allowlist names tools missing from the live
/// registry, and intersects it with the parent capability lease so a custom agent
/// can never widen the caller's tool grant.
fn prepare_custom_subagent_tool_allowlist(
    invocation: &mut ChatCustomCommandInvocation,
    registry: &vikram_loop::ToolRegistry,
    parent_lease: &vikram_kernel::CapabilityLease,
) {
    let Some(allowed_tools) = invocation.allowed_tools.clone() else {
        return;
    };
    let agent = invocation
        .agent
        .as_deref()
        .filter(|_| invocation.agent_found)
        .unwrap_or(&invocation.name)
        .to_owned();
    let mut missing: Vec<&str> = allowed_tools
        .iter()
        .filter(|tool| registry.get(tool).is_none())
        .map(String::as_str)
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        invocation.warnings.push(format!(
            "custom agent `{agent}` subagent allowlist includes tools not registered in this runtime (their calls will be denied): {}",
            missing.join(", ")
        ));
    }
    let Some(parent_allowed) = parent_lease.allowed_tools.as_ref() else {
        return;
    };
    let mut outside: Vec<&str> = allowed_tools
        .iter()
        .filter(|tool| !parent_allowed.contains(*tool))
        .map(String::as_str)
        .collect();
    if outside.is_empty() {
        return;
    }
    outside.sort_unstable();
    invocation.warnings.push(format!(
        "custom agent `{agent}` subagent allowlist requests tools outside the parent capability lease ({}); removed because a lease cannot be widened",
        outside.join(", ")
    ));
    let constrained: HashSet<String> = allowed_tools
        .intersection(parent_allowed)
        .cloned()
        .collect();
    if constrained.is_empty() && !allowed_tools.is_empty() {
        invocation.warnings.push(format!(
            "custom agent `{agent}` has no tools left after intersecting with the parent capability lease; the subagent will be unable to call tools"
        ));
    }
    invocation.allowed_tools = Some(constrained);
}

fn build_chat_subagent_spec(
    invocation: &ChatCustomCommandInvocation,
    workspace_root: &Path,
    default_max_steps: Option<u32>,
) -> SubagentSpec {
    let max_steps = invocation
        .agent_steps
        .map(|steps| u32::try_from(steps).unwrap_or(u32::MAX))
        .or(default_max_steps);
    SubagentSpec {
        name: invocation
            .agent
            .clone()
            .filter(|_| invocation.agent_found)
            .unwrap_or_else(|| invocation.name.clone()),
        objective: invocation.expanded.clone(),
        model_hint: invocation
            .model
            .as_ref()
            .map(format_command_model_selection),
        allowed_tools: invocation.allowed_tools.clone(),
        writable_roots: vec![workspace_root.to_path_buf()],
        use_worktree: false,
        max_steps,
    }
}

/// Active provider id from `$VIKRAM_HOME` config, used by chat `/model` and `/provider`.
fn chat_active_provider_id(home: Option<&Path>) -> Option<String> {
    ProviderEnvConfig::from_env_with_home(home)
        .active_home_provider
        .and_then(|p| p.provider_id)
}

/// Builds, persists, and hot-swaps a provider inside the chat REPL.
fn chat_switch_provider(
    home: Option<&Path>,
    swappable: &vikram_providers::SwappableProvider,
    id: &str,
    model: Option<&str>,
    key: Option<&str>,
) -> std::result::Result<(String, String), String> {
    let entry = find_provider(home, id)?.ok_or_else(|| format!("unknown provider `{id}`"))?;
    if let (Some(h), Some(k)) = (home, key)
        && !entry.api_key_env.trim().is_empty()
    {
        set_home_env_secret(h, &entry.api_key_env, k)?;
    }
    let (prov, pid, chosen_model) = crate::runtime::build_provider_from_entry(home, &entry, model)
        .map_err(|e| e.to_string())?;
    if let Some(h) = home {
        let _ = set_active_provider(h, &entry, Some(&chosen_model));
    }
    swappable.swap(prov);
    Ok((pid, chosen_model))
}

fn chat_provider_key_status(
    home: Option<&Path>,
    entry: &vikram_providers::catalog::ProviderEntry,
) -> &'static str {
    if !entry.requires_key() {
        "local"
    } else if resolve_secret_for_env(home, &entry.api_key_env).is_some() {
        "set"
    } else {
        "missing"
    }
}

/// Interactive REPL with live event streaming, mid-turn steering, and `/approve`.
pub async fn chat(
    app: &VikramOsApp,
    max_steps: Option<u32>,
    swappable: Option<Arc<vikram_providers::SwappableProvider>>,
) -> Result<()> {
    let policy = TurnPolicyConfig {
        max_steps,
        permissions: app.permission_posture(),
        reasoning: app.reasoning_mode(),
        ..TurnPolicyConfig::default()
    };
    let verify: Option<std::sync::Arc<dyn VerifyRunner>> = Some(std::sync::Arc::new(
        CargoCheckRunner::new(app.sandbox_profile),
    ));
    let coord = std::sync::Arc::new(app.coordinator_with(policy, verify)?);

    let pump = EventPump::spawn(app.bus.subscribe(), EventRenderer::new(true));
    let session_id = new_session_id("chat");
    let custom_commands = crate::custom_commands::discover_custom_commands(&app.workspace_root);
    let home = vikram_home_dir();
    let custom_agents =
        load_custom_agent_registry_for_runtime(&app.workspace_root, home.as_deref());

    println!(
        "vikram chat — workspace {}\n/steer <text>  /interrupt  /compact  /rewind [step]  /branch <new-session-id> [from-step]  /approve [id] [once|session|always|deny]  /answer <request_id> <text>  /model [id]  /provider [id] [model]  /connect [id]  /bots  /custom-agents  /hives  /status  /help  /quit",
        app.workspace_root.display()
    );

    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("› ");
        use std::io::Write;
        let _ = std::io::stdout().flush();

        let Some(raw_line) = lines.next_line().await? else {
            break;
        };
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        match line {
            "/quit" | "/exit" | "/q" => break,
            "/help" => {
                println!(
                    "commands: /steer <text> | /interrupt | /compact | /rewind [step] | /branch <new-session-id> [from-step] | /approve [id] [once|session|always|deny] | /answer <request_id> <text> | /model [id] | /provider [id] [model] | /connect [id] | /bots | /custom-agents | /hives | /status | /quit"
                );
                println!(
                    "provider setup: `vikram provider list|add|auth|use|models` — or `/connect <id>` here to paste an API key"
                );
            }
            _ if line == "/model"
                || line.starts_with("/model ")
                || line == "/provider"
                || line.starts_with("/provider ")
                || line == "/connect"
                || line.starts_with("/connect ") =>
            {
                let home = vikram_home_dir();
                let rest = line
                    .split_once(char::is_whitespace)
                    .map(|(_, r)| r.trim())
                    .unwrap_or("");
                let active_id = chat_active_provider_id(home.as_deref());
                match line.split_whitespace().next().unwrap_or("") {
                    "/model" => {
                        if rest.is_empty() {
                            let pid = active_id
                                .clone()
                                .unwrap_or_else(|| "(env/default)".to_owned());
                            let model = home
                                .as_deref()
                                .and_then(|h| settings::get(h, "model").ok().flatten())
                                .and_then(|v| v.as_str().map(str::to_owned))
                                .unwrap_or_else(|| "(default)".to_owned());
                            println!(
                                "active provider: {pid}\nactive model: {model}\n(switch model: /model <id>   ·   list models: vikram provider models)"
                            );
                        } else if let Some(sw) = swappable.as_deref() {
                            let pid = match active_id {
                                Some(pid) => pid,
                                None => {
                                    println!(
                                        "no configured provider — pick one first: /provider <id>"
                                    );
                                    continue;
                                }
                            };
                            match chat_switch_provider(home.as_deref(), sw, &pid, Some(rest), None)
                            {
                                Ok((pid, model)) => println!("switched: {pid} · {model}"),
                                Err(err) => println!("error: {err}"),
                            }
                        } else {
                            println!("provider switching unavailable in this session");
                        }
                    }
                    "/provider" => {
                        if rest.is_empty() {
                            match effective_providers(home.as_deref()) {
                                Ok(entries) => {
                                    println!("providers:");
                                    for e in entries {
                                        let mark = if Some(&e.id) == active_id.as_ref() {
                                            "*"
                                        } else {
                                            " "
                                        };
                                        println!(
                                            " {mark} {:<14} [{}] {}",
                                            e.id,
                                            chat_provider_key_status(home.as_deref(), &e),
                                            if e.model.is_empty() { "-" } else { &e.model }
                                        );
                                    }
                                    println!("(* = active · switch: /provider <id> [model])");
                                }
                                Err(err) => println!("error: {err}"),
                            }
                        } else {
                            let mut parts = rest.split_whitespace();
                            let id = parts.next().unwrap_or("");
                            let model = parts.next();
                            if id.is_empty() {
                                println!("usage: /provider <id> [model]");
                                continue;
                            }
                            let Some(sw) = swappable.as_deref() else {
                                println!("provider switching unavailable in this session");
                                continue;
                            };
                            match chat_switch_provider(home.as_deref(), sw, id, model, None) {
                                Ok((pid, model)) => println!("switched: {pid} · {model}"),
                                Err(err) => println!("error: {err}"),
                            }
                        }
                    }
                    _ => {
                        // /connect
                        if rest.is_empty() {
                            match effective_providers(home.as_deref()) {
                                Ok(entries) => {
                                    println!("connect a provider (paste key when asked):");
                                    for e in entries {
                                        let status = chat_provider_key_status(home.as_deref(), &e);
                                        println!("  {:<14} [{}] {}", e.id, status, e.name);
                                    }
                                    println!("usage: /connect <id>");
                                }
                                Err(err) => println!("error: {err}"),
                            }
                        } else {
                            let id = rest.split_whitespace().next().unwrap_or("");
                            let entry = match find_provider(home.as_deref(), id) {
                                Ok(Some(e)) => e,
                                Ok(None) => {
                                    println!("unknown provider `{id}` — see /connect for the list");
                                    continue;
                                }
                                Err(err) => {
                                    println!("error: {err}");
                                    continue;
                                }
                            };
                            let needs_key = entry.requires_key()
                                && resolve_secret_for_env(home.as_deref(), &entry.api_key_env)
                                    .is_none();
                            let key = if needs_key {
                                print!("API key for {} ({}): ", entry.name, entry.api_key_env);
                                use std::io::Write;
                                let _ = std::io::stdout().flush();
                                match lines.next_line().await? {
                                    Some(k) if !k.trim().is_empty() => Some(k.trim().to_owned()),
                                    _ => {
                                        println!("no key given — nothing changed");
                                        continue;
                                    }
                                }
                            } else {
                                None
                            };
                            let Some(sw) = swappable.as_deref() else {
                                println!("provider switching unavailable in this session");
                                continue;
                            };
                            match chat_switch_provider(
                                home.as_deref(),
                                sw,
                                id,
                                None,
                                key.as_deref(),
                            ) {
                                Ok((pid, model)) => println!("connected: {pid} · {model}"),
                                Err(err) => println!("error: {err}"),
                            }
                        }
                    }
                }
            }
            "/bots" | "/bot" | "/agents" | "/agent" => match app.bots.list_bots().await {
                Ok(bots) if bots.is_empty() => println!("No saved specialist bots."),
                Ok(bots) => {
                    println!("Specialist bots ({}):", bots.len());
                    for b in bots {
                        println!("  - {} ({})", b.name, b.role);
                    }
                }
                Err(err) => println!("error: {err}"),
            },
            "/custom-agents" | "/custom_agents" => {
                let agents = custom_agents.list_all();
                if agents.is_empty() {
                    println!(
                        "No custom agents found in .opencode/.vikram agent directories or config.json."
                    );
                } else {
                    println!("Custom agents ({}):", agents.len());
                    for agent in agents {
                        let source = agent
                            .source
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "config.json".to_owned());
                        let model = agent
                            .model
                            .as_ref()
                            .map(|model| format!(" model={model}"))
                            .unwrap_or_default();
                        let hidden = if agent.hidden { " hidden" } else { "" };
                        println!(
                            "  - {} [{}]{}{} ({})",
                            agent.name,
                            agent.mode.as_str(),
                            hidden,
                            model,
                            source
                        );
                    }
                }
            }
            "/hives" | "/hive" | "/team" | "/teams" => match app.hives.list_hives().await {
                Ok(hives) if hives.is_empty() => println!("No saved hives."),
                Ok(hives) => {
                    println!("Hives ({}):", hives.len());
                    for h in hives {
                        println!("  - {} ({} members)", h.name, h.members.len());
                    }
                }
                Err(err) => println!("error: {err}"),
            },
            "/status" => print_status(&app.belief),
            "/compact" => {
                coord
                    .submit(submission(&session_id, 0, Op::CompactNow))
                    .await?;
            }
            "/interrupt" | "/stop" => {
                coord
                    .submit(submission(&session_id, 0, Op::Interrupt))
                    .await?;
            }
            _ if line == "/rewind" || line.starts_with("/rewind ") => {
                let rest = line.strip_prefix("/rewind").unwrap_or("").trim();
                let target_step_seq = if rest.is_empty() {
                    None
                } else {
                    match rest.parse::<u64>() {
                        Ok(step) => Some(step),
                        Err(_) => {
                            eprintln!("usage: /rewind [step]");
                            continue;
                        }
                    }
                };
                coord
                    .submit(submission(&session_id, 0, Op::Rewind { target_step_seq }))
                    .await?;
                match target_step_seq {
                    Some(step) => println!("rewind requested: session {session_id} -> step {step}"),
                    None => println!("rewind requested: session {session_id} -> latest checkpoint"),
                }
            }
            _ if line == "/branch" || line.starts_with("/branch ") => {
                let rest = line.strip_prefix("/branch").unwrap_or("").trim();
                let mut parts = rest.split_whitespace();
                let Some(new_session_id) = parts.next().map(str::to_owned) else {
                    eprintln!("usage: /branch <new-session-id> [from-step]");
                    continue;
                };
                let from_step_seq = match parts.next() {
                    Some(raw) => match raw.parse::<u64>() {
                        Ok(step) => Some(step),
                        Err(_) => {
                            eprintln!("usage: /branch <new-session-id> [from-step]");
                            continue;
                        }
                    },
                    None => None,
                };
                if parts.next().is_some() {
                    eprintln!("usage: /branch <new-session-id> [from-step]");
                    continue;
                }
                coord
                    .submit(submission(
                        &session_id,
                        0,
                        Op::Branch {
                            new_session_id: new_session_id.clone(),
                            from_step_seq,
                        },
                    ))
                    .await?;
                match from_step_seq {
                    Some(step) => {
                        println!(
                            "branch requested: {session_id} -> {new_session_id} (from step {step})"
                        );
                    }
                    None => {
                        println!("branch requested: {session_id} -> {new_session_id} (latest)");
                    }
                }
            }
            _ if line == "/approve" || line.starts_with("/approve ") => {
                let rest = line.strip_prefix("/approve").unwrap_or("").trim();
                let mut parts = rest.splitn(3, char::is_whitespace);
                let req_id = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        app.belief
                            .load()
                            .pending_awakeables
                            .first()
                            .map(|a| a.awakeable_id.clone())
                    });
                let Some(request_id) = req_id else {
                    eprintln!("no pending approval request");
                    continue;
                };
                let mode = parts.next().unwrap_or("once").to_ascii_lowercase();
                let decision = match mode.as_str() {
                    "once" => ApprovalDecision::AllowOnce,
                    "session" => ApprovalDecision::AllowSession,
                    "always" => ApprovalDecision::AllowAlways,
                    "deny" => ApprovalDecision::Deny {
                        reason: parts.next().map(str::to_owned),
                    },
                    other => {
                        eprintln!(
                            "unknown approval decision `{other}` (expected once|session|always|deny)"
                        );
                        continue;
                    }
                };
                coord
                    .submit(submission(
                        &session_id,
                        0,
                        Op::Approve {
                            request_id,
                            decision,
                        },
                    ))
                    .await?;
            }
            _ if line == "/answer" || line.starts_with("/answer ") => {
                let rest = line.strip_prefix("/answer").unwrap_or("").trim();
                let mut parts = rest.splitn(2, char::is_whitespace);
                let Some(request_id) = parts.next().filter(|s| !s.is_empty()).map(str::to_owned)
                else {
                    eprintln!("usage: /answer <request_id> <text>");
                    continue;
                };
                let answer = parts.next().unwrap_or("").trim().to_owned();
                if answer.is_empty() {
                    eprintln!("usage: /answer <request_id> <text>");
                    continue;
                }
                coord
                    .submit(submission(
                        &session_id,
                        0,
                        Op::AnswerAskUser { request_id, answer },
                    ))
                    .await?;
            }
            _ if line.starts_with("/steer ") => {
                let text = line.trim_start_matches("/steer ").to_owned();
                coord
                    .submit(submission(
                        &session_id,
                        0,
                        Op::UserPrompt {
                            text,
                            delivery: DeliveryMode::Steer,
                        },
                    ))
                    .await?;
            }
            other if other.starts_with('/') => {
                if let Some(mut invocation) =
                    expand_chat_custom_command(&raw_line, &custom_commands, &custom_agents)
                {
                    if invocation.dispatch_subagent {
                        prepare_custom_subagent_tool_allowlist(
                            &mut invocation,
                            app.registry.as_ref(),
                            &app.root_lease,
                        );
                    }
                    for warning in &invocation.warnings {
                        eprintln!("warning: {warning}");
                    }
                    if let Some(selection) = invocation.model.as_ref() {
                        if let Some(sw) = swappable.as_deref() {
                            match chat_switch_provider(
                                home.as_deref(),
                                sw,
                                &selection.provider_id,
                                Some(&selection.model),
                                None,
                            ) {
                                Ok((provider, model)) => {
                                    println!("switched to {provider} · {model}");
                                }
                                Err(err) => {
                                    eprintln!(
                                        "warning: failed to switch to {}/{}: {err}",
                                        selection.provider_id, selection.model
                                    );
                                }
                            }
                        } else {
                            eprintln!(
                                "warning: model switching unavailable; running command with the current model"
                            );
                        }
                        if let Some(variant) = selection.variant.as_deref() {
                            eprintln!(
                                "note: model variant `{variant}` is not applied by this runtime"
                            );
                        }
                    }
                    if invocation.dispatch_subagent {
                        let spec =
                            build_chat_subagent_spec(&invocation, &app.workspace_root, max_steps);
                        match app.require_provider() {
                            Ok(provider) => {
                                let result = SubagentRunner
                                    .run(
                                        &spec,
                                        &app.root_lease,
                                        &app.workspace_root,
                                        provider.as_ref(),
                                        app.registry.clone(),
                                        app.store.clone(),
                                        app.bus.clone(),
                                        app.belief.clone(),
                                        app.sandbox_profile,
                                        CancellationToken::new(),
                                    )
                                    .await;
                                match result {
                                    Ok(result) => print_subagent_result(&result),
                                    Err(err) => {
                                        eprintln!("error: subagent dispatch failed: {err}");
                                    }
                                }
                            }
                            Err(err) => eprintln!("error: {err}"),
                        }
                        continue;
                    }
                    coord
                        .submit(submission(
                            &session_id,
                            0,
                            Op::UserPrompt {
                                text: invocation.expanded,
                                delivery: DeliveryMode::Queue,
                            },
                        ))
                        .await?;
                } else {
                    eprintln!("unknown command `{other}`");
                }
            }
            prompt => {
                coord
                    .submit(submission(
                        &session_id,
                        0,
                        Op::UserPrompt {
                            text: prompt.to_owned(),
                            delivery: DeliveryMode::Queue,
                        },
                    ))
                    .await?;
            }
        }
    }

    coord.await_idle(&session_id).await;
    pump.shutdown().await;
    coord.shutdown().await;
    Ok(())
}

fn print_status(belief: &vikram_kernel::SharedBeliefStore) {
    let snapshot = belief.load();
    println!(
        "belief version {} | active sessions {} | pending awakeables {}",
        snapshot.version,
        snapshot.active_sessions.len(),
        snapshot.pending_awakeables.len()
    );
    for (id, session) in &snapshot.active_sessions {
        println!(
            "  {id}: {:?} step {} epoch {} tools {:?} {}",
            session.state,
            session.active_step,
            session.epoch,
            session.active_tools,
            session.summary.as_deref().unwrap_or("")
        );
    }
    for awakeable in &snapshot.pending_awakeables {
        println!(
            "  awakeable {}: {}",
            awakeable.awakeable_id, awakeable.label
        );
    }
}

// ---------------------------------------------------------------------------
// subagent
// ---------------------------------------------------------------------------

/// Runs one ephemeral subagent on the same `vikram-loop` engine.
pub async fn subagent(
    app: &VikramOsApp,
    name: &str,
    objective: &str,
    use_worktree: bool,
    max_steps: Option<u32>,
) -> Result<()> {
    let spec = SubagentSpec {
        name: name.to_owned(),
        objective: objective.to_owned(),
        model_hint: None,
        allowed_tools: None,
        writable_roots: vec![app.workspace_root.clone()],
        use_worktree,
        max_steps,
    };

    let provider = app.require_provider()?;
    let pump = EventPump::spawn(app.bus.subscribe(), EventRenderer::new(true));
    let result = SubagentRunner
        .run(
            &spec,
            &app.root_lease,
            &app.workspace_root,
            provider.as_ref(),
            app.registry.clone(),
            app.store.clone(),
            app.bus.clone(),
            app.belief.clone(),
            app.sandbox_profile,
            CancellationToken::new(),
        )
        .await?;

    print_subagent_result(&result);
    pump.shutdown().await;
    Ok(())
}

fn print_subagent_result(result: &vikram_hive::SubagentResult) {
    println!("┌─ subagent {}", result.session_id);
    println!("│ outcome   : {:?}", result.outcome);
    if let Some(branch) = &result.worktree_branch {
        println!("│ worktree  : {branch}");
    }
    if let Some(diff) = &result.diff_summary {
        println!("│ diff      : {diff}");
    }
    println!("│ artifact  : {}", result.artifact_uri);
    if matches!(result.outcome, TurnOutcome::Completed) {
        println!("└─ output");
        println!("{}", result.assistant_text);
    } else {
        println!("└─ failed");
        println!("{}", result.assistant_text);
    }
}

// ---------------------------------------------------------------------------
// bots
// ---------------------------------------------------------------------------

pub async fn bot_list(rt: &VikramOsApp, json: bool) -> Result<()> {
    let bots = BotRegistry::new(rt.store.clone()).list_bots().await?;
    if bots.is_empty() {
        println!("no bots defined. create one with: vikram bot create <name> ...");
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = bots
            .iter()
            .map(|b| {
                serde_json::json!({
                    "name": b.name,
                    "role": b.role,
                    "model": b.preferred_model,
                    "tools": b.allowed_tools.as_ref().map(|s| s.len()).unwrap_or(0),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for bot in bots {
        println!(
            "{:<20} role={:<16} model={:<16} tools={}",
            bot.name,
            bot.role,
            bot.preferred_model.as_deref().unwrap_or("-"),
            bot.allowed_tools
                .as_ref()
                .map(|set| set.len().to_string())
                .unwrap_or_else(|| "all".to_owned())
        );
    }
    Ok(())
}

pub async fn bot_create(
    rt: &VikramOsApp,
    name: &str,
    role: &str,
    soul: &str,
    model: Option<String>,
    tools: Option<String>,
) -> Result<()> {
    let mut allowed_tools = None;
    if let Some(raw) = tools {
        let set: HashSet<String> = raw
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if !set.is_empty() {
            allowed_tools = Some(set);
        }
    }

    let bot = BotDefinition {
        id: format!("bot:{name}"),
        name: name.to_owned(),
        role: role.to_owned(),
        soul_prompt: soul.to_owned(),
        preferred_model: model,
        allowed_tools,
        writable_roots: vec![rt.workspace_root.clone()],
        allow_network: false,
        created_ms: now_ms(),
    };

    BotRegistry::new(rt.store.clone()).save_bot(&bot).await?;
    println!("saved bot `{name}`");
    Ok(())
}

pub async fn bot_delete(rt: &VikramOsApp, name: &str) -> Result<()> {
    let removed = BotRegistry::new(rt.store.clone()).delete_bot(name).await?;
    println!(
        "{}",
        if removed {
            format!("deleted bot `{name}`")
        } else {
            format!("bot `{name}` not found")
        }
    );
    Ok(())
}

pub async fn bot_show(rt: &VikramOsApp, name: &str, json: bool) -> Result<()> {
    let bot = BotRegistry::new(rt.store.clone())
        .get_bot_by_name(name)
        .await?
        .ok_or_else(|| OsError::Config(format!("bot `{name}` not found")))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&bot).unwrap_or_default());
        return Ok(());
    }
    println!("name: {}", bot.name);
    println!("role: {}", bot.role);
    println!("model: {}", bot.preferred_model.as_deref().unwrap_or("-"));
    println!(
        "tools: {}",
        bot.allowed_tools
            .as_ref()
            .map(|s| s.len().to_string())
            .unwrap_or_else(|| "all".to_owned())
    );
    println!("soul: {}", bot.soul_prompt);
    Ok(())
}

pub async fn bot_run(
    app: &VikramOsApp,
    name: &str,
    objective: &str,
    use_worktree: bool,
    max_steps: Option<u32>,
) -> Result<()> {
    let provider = app.require_provider()?;
    let pump = EventPump::spawn(app.bus.subscribe(), EventRenderer::new(true));
    let result = BotRunner
        .run_bot(
            name,
            objective,
            use_worktree,
            max_steps,
            &app.root_lease,
            &app.workspace_root,
            provider.as_ref(),
            app.registry.clone(),
            app.store.clone(),
            app.bus.clone(),
            app.belief.clone(),
            app.sandbox_profile,
            CancellationToken::new(),
        )
        .await?;
    print_subagent_result(&result);
    pump.shutdown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// hives
// ---------------------------------------------------------------------------

pub async fn hive_list(rt: &VikramOsApp, json: bool) -> Result<()> {
    let hives = HiveRegistry::new(rt.store.clone()).list_hives().await?;
    if hives.is_empty() {
        println!("no hives defined. create one with: vikram hive create <name> --member ...");
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = hives
            .iter()
            .map(|h| {
                serde_json::json!({
                    "name": h.name,
                    "description": h.description,
                    "members": h.members.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for hive in hives {
        let members: Vec<String> = hive
            .members
            .iter()
            .map(|m| format!("{}:{}", m.id, m.role))
            .collect();
        println!(
            "{:<20} {} | members: {}",
            hive.name,
            hive.description,
            members.join(", ")
        );
    }
    Ok(())
}

/// `member` strings use `bot:<bot_name>:<role>` or `subagent:<name>:<role>`.
pub async fn hive_create(
    rt: &VikramOsApp,
    name: &str,
    description: &str,
    members: &[String],
) -> Result<()> {
    let mut parsed = Vec::new();
    for (idx, raw) in members.iter().enumerate() {
        let parts: Vec<&str> = raw.splitn(3, ':').collect();
        if parts.len() != 3 {
            return Err(OsError::Config(format!(
                "invalid --member `{raw}`; expected bot:<bot_name>:<role> or subagent:<name>:<role>"
            )));
        }
        let (kind, reference, role) = (parts[0], parts[1], parts[2]);
        let member_id = format!("m{idx}-{}", reference.replace(['/', ' '], "-"));
        let member_kind = match kind {
            "bot" => HiveMemberKind::Bot {
                bot_name: reference.to_owned(),
            },
            "subagent" => HiveMemberKind::Subagent {
                spec: SubagentSpec {
                    name: reference.to_owned(),
                    objective: String::new(),
                    model_hint: None,
                    allowed_tools: None,
                    writable_roots: vec![rt.workspace_root.clone()],
                    use_worktree: false,
                    max_steps: None,
                },
            },
            other => {
                return Err(OsError::Config(format!(
                    "invalid member kind `{other}`; expected `bot` or `subagent`"
                )));
            }
        };
        parsed.push(HiveMember {
            id: member_id,
            role: role.to_owned(),
            kind: member_kind,
        });
    }

    if parsed.is_empty() {
        return Err(OsError::Config(
            "a hive needs at least one --member".to_owned(),
        ));
    }

    let hive = HiveDefinition {
        id: format!("hive:{name}"),
        name: name.to_owned(),
        description: description.to_owned(),
        members: parsed,
        created_ms: now_ms(),
    };
    HiveRegistry::new(rt.store.clone()).save_hive(&hive).await?;
    println!("saved hive `{name}` with {} member(s)", hive.members.len());
    Ok(())
}

pub async fn hive_show(rt: &VikramOsApp, name: &str, json: bool) -> Result<()> {
    let hive = find_hive(&rt.store, name).await?;
    let messages = HiveRegistry::new(rt.store.clone())
        .read_messages(&hive.id, None)
        .await?;
    if json {
        let members: Vec<serde_json::Value> = hive
            .members
            .iter()
            .map(|m| {
                let kind = match &m.kind {
                    HiveMemberKind::Bot { bot_name } => format!("bot:{bot_name}"),
                    HiveMemberKind::Subagent { spec } => format!("subagent:{}", spec.name),
                };
                serde_json::json!({ "id": m.id, "role": m.role, "kind": kind })
            })
            .collect();
        let msgs: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                serde_json::json!({
                    "from": m.from_member,
                    "to": m.to_member,
                    "body": m.body
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": hive.name,
                "description": hive.description,
                "members": members,
                "messages": msgs
            }))
            .unwrap_or_default()
        );
        return Ok(());
    }
    println!("hive {} ({})", hive.name, hive.description);
    for member in &hive.members {
        let kind = match &member.kind {
            HiveMemberKind::Bot { bot_name } => format!("bot:{bot_name}"),
            HiveMemberKind::Subagent { spec } => format!("subagent:{}", spec.name),
        };
        println!("  {} [{}] {}", member.id, member.role, kind);
    }
    if !messages.is_empty() {
        println!("recent blackboard messages:");
        for msg in messages {
            println!(
                "  {} -> {}: {}",
                msg.from_member,
                msg.to_member.as_deref().unwrap_or("all"),
                msg.body
            );
        }
    }
    Ok(())
}

pub async fn hive_delete(rt: &VikramOsApp, name: &str) -> Result<()> {
    let removed = HiveRegistry::new(rt.store.clone())
        .delete_hive(name)
        .await?;
    if removed {
        println!("deleted hive `{name}`");
    } else {
        println!("hive `{name}` not found");
    }
    Ok(())
}

pub async fn hive_lounge(rt: &VikramOsApp, name: &str) -> Result<()> {
    let bots = BotRegistry::new(rt.store.clone()).list_bots().await?;
    if bots.is_empty() {
        return Err(OsError::Config(
            "no bots defined. create one with: vikram bot create <name> ...".to_owned(),
        ));
    }
    let hive_name = if name.is_empty() { "bot-lounge" } else { name };
    let registry = HiveRegistry::new(rt.store.clone());
    let existing = registry.list_hives().await.unwrap_or_default();
    if !existing.iter().any(|h| h.name == hive_name) {
        let members: Vec<String> = bots
            .iter()
            .map(|b| format!("bot:{}:member", b.name))
            .collect();
        let parsed: Vec<HiveMember> = members
            .iter()
            .enumerate()
            .map(|(idx, raw)| {
                let parts: Vec<&str> = raw.splitn(3, ':').collect();
                HiveMember {
                    id: format!("m{}-{}", idx, parts[1].replace(['/', ' '], "-")),
                    role: parts[2].to_owned(),
                    kind: HiveMemberKind::Bot {
                        bot_name: parts[1].to_owned(),
                    },
                }
            })
            .collect();
        let hive = HiveDefinition {
            id: format!("hive:{hive_name}"),
            name: hive_name.to_owned(),
            description: "bot lounge: direct bot-to-bot chat".to_owned(),
            members: parsed,
            created_ms: now_ms(),
        };
        registry.save_hive(&hive).await?;
        println!(
            "created bot lounge `{hive_name}` with {} bot(s)",
            bots.len()
        );
    } else {
        println!("opened bot lounge `{hive_name}`");
    }
    hive_show(rt, hive_name, false).await
}

pub async fn tickets_list(
    rt: &VikramOsApp,
    status_filter: Option<&str>,
    priority_filter: Option<&str>,
    assignee_filter: Option<&str>,
    json: bool,
    limit: Option<usize>,
    sort: Option<&str>,
) -> Result<()> {
    let mut tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    if let Some(s) = status_filter {
        tuples.retain(|t| {
            t.payload
                .get("status")
                .and_then(|v| v.as_str())
                .map(|v| v == s)
                .unwrap_or(false)
        });
    }
    if let Some(p) = priority_filter {
        tuples.retain(|t| {
            t.payload
                .get("priority")
                .and_then(|v| v.as_str())
                .map(|v| v == p)
                .unwrap_or(false)
        });
    }
    if let Some(a) = assignee_filter {
        tuples.retain(|t| {
            t.payload
                .get("assignee")
                .and_then(|v| v.as_str())
                .map(|v| v == a)
                .unwrap_or(false)
        });
    }
    if tuples.is_empty() {
        println!("no tickets recorded.");
        return Ok(());
    }
    match sort.unwrap_or("created") {
        "priority" => {
            let rank = |p: Option<&str>| match p {
                Some("urgent") => 0,
                Some("high") => 1,
                Some("medium") => 2,
                Some("low") => 3,
                _ => 4,
            };
            tuples.sort_by_key(|t| rank(t.payload.get("priority").and_then(|v| v.as_str())));
        }
        "status" => {
            tuples.sort_by_key(|t| {
                t.payload
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned()
            });
        }
        _ => tuples.sort_by_key(|t| std::cmp::Reverse(t.created_ms)),
    }
    if let Some(n) = limit {
        tuples.truncate(n);
    }
    if json {
        let items: Vec<&serde_json::Value> = tuples.iter().map(|t| &t.payload).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for t in tuples {
        let id = t
            .payload
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(&t.id);
        let status = t
            .payload
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("open");
        let priority = t
            .payload
            .get("priority")
            .and_then(|v| v.as_str())
            .unwrap_or("medium");
        let title = t
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("(untitled)");
        let assignee = t
            .payload
            .get("assignee")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match assignee {
            Some(a) => println!("{id} [{status}] [{priority}] {title} (@{a})"),
            None => println!("{id} [{status}] [{priority}] {title}"),
        }
    }
    Ok(())
}

pub async fn tickets_show(rt: &VikramOsApp, id: &str, _json: bool) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let t = tuples
        .into_iter()
        .find(|t| {
            t.id == id
                || t.payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|v| v == id)
                    .unwrap_or(false)
        })
        .ok_or_else(|| OsError::Config(format!("ticket `{id}` not found")))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&t.payload).unwrap_or_else(|_| t.payload.to_string())
    );
    Ok(())
}

pub async fn tickets_new(
    rt: &VikramOsApp,
    title: &str,
    priority: &str,
    assignee: Option<&str>,
) -> Result<()> {
    let valid = ["low", "medium", "high", "urgent"];
    if !valid.contains(&priority) {
        return Err(OsError::Config(format!(
            "invalid priority `{priority}`; expected one of: {}",
            valid.join(", ")
        )));
    }
    let id = format!("t-{}", Uuid::new_v4());
    let now = now_ms();
    let ticket = serde_json::json!({
        "id": id,
        "title": title,
        "description": "",
        "status": "open",
        "priority": priority,
        "assignee": assignee.unwrap_or(""),
        "labels": [],
        "comments": [],
        "created_ms": now,
        "updated_ms": now,
    });
    let tuple = BlackboardTuple {
        id: id.clone(),
        space: "tickets".to_owned(),
        kind: "ticket".to_owned(),
        payload: ticket,
        owner: "main".to_owned(),
        expires_ms: u64::MAX,
        created_ms: now,
    };
    rt.store
        .put_tuple(tuple)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    println!("created ticket {id}");
    Ok(())
}

pub async fn tickets_assign(rt: &VikramOsApp, id: &str, assignee: &str) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let mut t = tuples
        .into_iter()
        .find(|t| {
            t.id == id
                || t.payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|v| v == id)
                    .unwrap_or(false)
        })
        .ok_or_else(|| OsError::Config(format!("ticket `{id}` not found")))?;
    if let Some(obj) = t.payload.as_object_mut() {
        obj.insert("assignee".to_owned(), serde_json::json!(assignee));
        obj.insert("updated_ms".to_owned(), serde_json::json!(now_ms()));
    }
    rt.store
        .put_tuple(t)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    println!("assigned ticket {id} to {assignee}");
    Ok(())
}

pub async fn tickets_update(
    rt: &VikramOsApp,
    id: &str,
    status: Option<&str>,
    priority: Option<&str>,
    assignee: Option<&str>,
) -> Result<()> {
    if let Some(s) = status {
        let valid = ["open", "in_progress", "blocked", "done"];
        if !valid.contains(&s) {
            return Err(OsError::Config(format!(
                "invalid status `{s}`; expected one of: {}",
                valid.join(", ")
            )));
        }
    }
    if let Some(p) = priority {
        let valid = ["low", "medium", "high", "urgent"];
        if !valid.contains(&p) {
            return Err(OsError::Config(format!(
                "invalid priority `{p}`; expected one of: {}",
                valid.join(", ")
            )));
        }
    }
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let mut t = tuples
        .into_iter()
        .find(|t| {
            t.id == id
                || t.payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|v| v == id)
                    .unwrap_or(false)
        })
        .ok_or_else(|| OsError::Config(format!("ticket `{id}` not found")))?;
    if let Some(obj) = t.payload.as_object_mut() {
        if let Some(s) = status {
            obj.insert("status".to_owned(), serde_json::json!(s));
        }
        if let Some(p) = priority {
            obj.insert("priority".to_owned(), serde_json::json!(p));
        }
        if let Some(a) = assignee {
            obj.insert("assignee".to_owned(), serde_json::json!(a));
        }
        obj.insert("updated_ms".to_owned(), serde_json::json!(now_ms()));
    }
    rt.store
        .put_tuple(t)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    println!("updated ticket {id}");
    Ok(())
}

pub async fn tickets_comment(rt: &VikramOsApp, id: &str, text: &str) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let mut t = tuples
        .into_iter()
        .find(|t| {
            t.id == id
                || t.payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|v| v == id)
                    .unwrap_or(false)
        })
        .ok_or_else(|| OsError::Config(format!("ticket `{id}` not found")))?;
    let now = now_ms();
    if let Some(obj) = t.payload.as_object_mut() {
        let mut comments = obj
            .get("comments")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        comments.push(serde_json::json!({
            "author": "cli",
            "body": text,
            "ts_ms": now,
        }));
        obj.insert("comments".to_owned(), serde_json::Value::Array(comments));
        obj.insert("updated_ms".to_owned(), serde_json::json!(now));
    }
    rt.store
        .put_tuple(t)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    println!("commented on ticket {id}");
    Ok(())
}

pub async fn tickets_delete(rt: &VikramOsApp, id: &str) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let t = tuples
        .into_iter()
        .find(|t| {
            t.id == id
                || t.payload
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|v| v == id)
                    .unwrap_or(false)
        })
        .ok_or_else(|| OsError::Config(format!("ticket `{id}` not found")))?;
    rt.store
        .delete_tuple(&t.id)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    println!("deleted ticket {id}");
    Ok(())
}

pub async fn bot_chat(rt: &VikramOsApp, from: &str, to: &str, message: &str) -> Result<()> {
    if std::env::var("VIKRAM_BOT_LOUNGE_DISABLED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return Err(OsError::Config("bot lounge is disabled".to_owned()));
    }
    let now = now_ms();
    let recent = rt
        .store
        .query_tuples("bot-chat", Some("message"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let cutoff = now.saturating_sub(60_000);
    let recent_count = recent
        .iter()
        .filter(|t| {
            t.created_ms >= cutoff && t.payload.get("from").and_then(|v| v.as_str()) == Some(from)
        })
        .count();
    if recent_count >= 30 {
        return Err(OsError::Config(
            "bot lounge rate limit exceeded (30 messages/min)".to_owned(),
        ));
    }
    let id = format!("bc-{}", Uuid::new_v4());
    let payload = serde_json::json!({
        "from": from,
        "to": to,
        "message": message,
        "ts_ms": now,
    });
    let tuple = BlackboardTuple {
        id: id.clone(),
        space: "bot-chat".to_owned(),
        kind: "message".to_owned(),
        payload,
        owner: "main".to_owned(),
        expires_ms: u64::MAX,
        created_ms: now,
    };
    rt.store
        .put_tuple(tuple)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    println!("{from} -> {to}: {message}");
    Ok(())
}

pub async fn bot_chats(
    rt: &VikramOsApp,
    from_filter: Option<&str>,
    to_filter: Option<&str>,
    json: bool,
) -> Result<()> {
    let mut tuples = rt
        .store
        .query_tuples("bot-chat", Some("message"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    if let Some(f) = from_filter {
        tuples.retain(|t| {
            t.payload
                .get("from")
                .and_then(|v| v.as_str())
                .map(|v| v == f)
                .unwrap_or(false)
        });
    }
    if let Some(t) = to_filter {
        tuples.retain(|tup| {
            tup.payload
                .get("to")
                .and_then(|v| v.as_str())
                .map(|v| v == t)
                .unwrap_or(false)
        });
    }
    if tuples.is_empty() {
        println!("no bot chats recorded.");
        return Ok(());
    }
    tuples.sort_by_key(|t| t.created_ms);
    if json {
        let items: Vec<&serde_json::Value> = tuples.iter().map(|t| &t.payload).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for t in tuples {
        let from = t
            .payload
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let to = t.payload.get("to").and_then(|v| v.as_str()).unwrap_or("?");
        let message = t
            .payload
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        println!("{from} -> {to}: {message}");
    }
    Ok(())
}

pub async fn bot_chats_clear(rt: &VikramOsApp) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("bot-chat", Some("message"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let count = tuples.len();
    for mut t in tuples {
        t.expires_ms = 0;
        if let Some(obj) = t.payload.as_object_mut() {
            obj.insert("status".to_owned(), serde_json::json!("deleted"));
        }
        rt.store
            .put_tuple(t)
            .await
            .map_err(|e| OsError::Config(e.to_string()))?;
    }
    println!("cleared {count} bot chat(s)");
    Ok(())
}

pub async fn tickets_export(rt: &VikramOsApp, path: &str) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let items: Vec<&serde_json::Value> = tuples.iter().map(|t| &t.payload).collect();
    let json = serde_json::to_string_pretty(&items)
        .map_err(|e| OsError::Config(format!("serialize: {e}")))?;
    std::fs::write(path, json).map_err(|e| OsError::Config(format!("write {path}: {e}")))?;
    println!("exported {} ticket(s) to {path}", items.len());
    Ok(())
}

pub async fn tickets_search(rt: &VikramOsApp, query: &str) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let q = query.to_lowercase();
    let mut found = false;
    for t in tuples {
        let title = t
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let desc = t
            .payload
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        if title.contains(&q) || desc.contains(&q) {
            let id = t
                .payload
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&t.id);
            let status = t
                .payload
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("open");
            println!("{id} [{status}] {title}");
            found = true;
        }
    }
    if !found {
        println!("no tickets matching `{query}`.");
    }
    Ok(())
}

pub async fn tickets_stats(rt: &VikramOsApp) -> Result<()> {
    let tuples = rt
        .store
        .query_tuples("tickets", Some("ticket"), 0)
        .await
        .map_err(|e| OsError::Config(e.to_string()))?;
    let mut by_status: std::collections::BTreeMap<String, usize> = Default::default();
    let mut by_priority: std::collections::BTreeMap<String, usize> = Default::default();
    for t in &tuples {
        let status = t
            .payload
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("open")
            .to_owned();
        let priority = t
            .payload
            .get("priority")
            .and_then(|v| v.as_str())
            .unwrap_or("medium")
            .to_owned();
        *by_status.entry(status).or_default() += 1;
        *by_priority.entry(priority).or_default() += 1;
    }
    println!("total: {}", tuples.len());
    println!("by status:");
    for (k, v) in by_status {
        println!("  {k}: {v}");
    }
    println!("by priority:");
    for (k, v) in by_priority {
        println!("  {k}: {v}");
    }
    Ok(())
}

async fn find_hive(store: &KernelStore, name: &str) -> Result<HiveDefinition> {
    let registry = HiveRegistry::new(store.clone());
    let hives = registry.list_hives().await?;
    hives
        .into_iter()
        .find(|hive| hive.name == name || hive.id == name)
        .ok_or_else(|| OsError::Config(format!("hive `{name}` not found")))
}

/// Executes a hive mission. Refuses to run on a dirty repo because the serial merge integrator
/// mutates the live checkout.
pub async fn hive_run(
    app: &VikramOsApp,
    name: &str,
    acceptance: &str,
    tasks: &[String],
    deps: &[String],
    target_branch: &str,
    with_verify: bool,
) -> Result<()> {
    let hive = find_hive(&app.store, name).await?;
    let provider = app.require_provider()?;

    ensure_clean_git_worktree(&app.workspace_root, app.sandbox_profile).await?;

    let mut graph = TaskGraph::new();
    for raw in tasks {
        let parts: Vec<&str> = raw.splitn(3, ':').collect();
        if parts.len() != 3 {
            return Err(OsError::Config(format!(
                "invalid --task `{raw}`; expected <id>:<member_id>:<prompt>"
            )));
        }
        graph.add_task(HiveTask::new(parts[0], parts[0], parts[1], parts[2]))?;
    }
    for raw in deps {
        let (id, list) = raw.split_once(':').ok_or_else(|| {
            OsError::Config(format!(
                "invalid --after `{raw}`; expected <task_id>:<dep1,dep2>"
            ))
        })?;
        let depends: Vec<String> = list
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let task = graph
            .get(id)
            .cloned()
            .ok_or_else(|| OsError::Config(format!("--after references unknown task `{id}`")))?;
        graph = rebuild_with_deps(&graph, task.with_depends_on(depends))?;
    }

    let pump = EventPump::spawn(app.bus.subscribe(), EventRenderer::new(true));
    let check: Box<dyn WorkspaceCheck> = if with_verify {
        Box::new(CargoCheckRunner::new(app.sandbox_profile))
    } else {
        Box::new(SkipCheck)
    };

    let report = HiveOrchestrator
        .execute(
            &hive,
            &mut graph,
            acceptance,
            &app.root_lease,
            &app.workspace_root,
            target_branch,
            provider.as_ref(),
            app.registry.clone(),
            app.store.clone(),
            app.bus.clone(),
            app.belief.clone(),
            check.as_ref(),
            app.sandbox_profile,
            CancellationToken::new(),
        )
        .await?;

    pump.shutdown().await;

    println!("┌─ hive {} → {}", report.hive_id, report.target_branch);
    println!(
        "│ base {} → head {}",
        short(&report.base_head),
        short(&report.final_head)
    );
    println!("│ completed : {}", report.completed);
    match &report.verdict {
        Verdict::Approve { notes } => println!("│ verdict   : APPROVE — {notes}"),
        Verdict::Reject { reasons } => {
            println!("│ verdict   : REJECT — {}", reasons.join("; "))
        }
    }
    for task in &report.task_reports {
        println!(
            "│ task {} ({}) merged={} outcome={:?}",
            task.task_id, task.member_id, task.merged, task.result.outcome
        );
    }
    println!("└─ diff ({} chars)", report.final_diff.len());
    if let Verdict::Reject { reasons } = &report.verdict {
        return Err(OsError::Config(format!(
            "hive mission rejected: {}",
            reasons.join("; ")
        )));
    }
    if !report.completed {
        return Err(OsError::Config("hive mission did not complete".to_owned()));
    }
    Ok(())
}

fn rebuild_with_deps(graph: &TaskGraph, updated: HiveTask) -> Result<TaskGraph> {
    let mut next = TaskGraph::new();
    for task in graph.tasks() {
        if task.id == updated.id {
            next.add_task(updated.clone())?;
        } else {
            next.add_task(task.clone())?;
        }
    }
    Ok(next)
}

fn short(head: &str) -> String {
    if head.len() > 12 {
        head[..12].to_owned()
    } else {
        head.to_owned()
    }
}

struct SkipCheck;

#[async_trait::async_trait]
impl WorkspaceCheck for SkipCheck {
    async fn verify(&self, _repo_root: &Path) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Fails when the repository has uncommitted changes or is not a git work tree.
///
/// The hive serial merge integrator checks out and resets branches in the live repository, so
/// running it over a dirty tree can destroy uncommitted user work.
async fn ensure_clean_git_worktree(root: &Path, sandbox_profile: SandboxProfile) -> Result<()> {
    let sandbox =
        Sandbox::detect_with_profile(sandbox_profile, sandbox_profile.wants_network(), Vec::new());
    let probe = |args: &[&str]| -> Result<std::process::Command> {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args).current_dir(root);
        sandbox
            .wrap_command_enforced(&mut cmd, root)
            .map_err(|err| {
                OsError::Config(format!("git refused: confinement unavailable ({err})"))
            })?;
        sandbox.apply_scrubbed_env(&mut cmd, root);
        Ok(cmd)
    };

    let in_tree = Command::from(probe(&["rev-parse", "--is-inside-work-tree"])?)
        .output()
        .await?;
    if !in_tree.status.success() {
        return Err(OsError::Config(format!(
            "{} is not a git repository; hive runs need one",
            root.display()
        )));
    }

    let status = Command::from(probe(&["status", "--porcelain"])?)
        .output()
        .await?;
    let dirty = String::from_utf8_lossy(&status.stdout);
    if !dirty.trim().is_empty() {
        return Err(OsError::Config(format!(
            "refusing to run a hive on a dirty work tree ({} changed path(s)). Commit or stash \
             first: the serial merge integrator rewrites the live checkout.",
            dirty.lines().count()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// dream
// ---------------------------------------------------------------------------

/// Runs one 4-phase sleep-time consolidation cycle over Plane 3 memory.
pub async fn dream(app: &VikramOsApp, session: &str) -> Result<()> {
    let pre_payload = serde_json::json!({ "session_id": session });
    if let Ok(vikram_loop::HookDecision::Deny(reason)) = app
        .plugin_host
        .dispatch_hook_27(vikram_tools::HookPoint27::PreDream, &pre_payload)
    {
        return Err(OsError::Config(format!(
            "dream blocked by plugin: {reason}"
        )));
    }
    let report = app.memory.dream(&app.store, session, now_ms()).await?;
    let post_payload = serde_json::json!({
        "session_id": session,
        "facts_consolidated": report.facts_consolidated,
        "gathered_events": report.gathered_events,
    });
    let _ = app
        .plugin_host
        .dispatch_hook_27(vikram_tools::HookPoint27::PostDream, &post_payload);
    println!("dream cycle for session `{session}`");
    println!("  oriented files      : {}", report.oriented_files);
    println!("  gathered events     : {}", report.gathered_events);
    println!("  facts consolidated  : {}", report.facts_consolidated);
    println!("  pruned memory lines : {}", report.pruned_lines);
    println!(
        "  memfs commit        : {}",
        report.git_commit_sha.as_deref().unwrap_or("none")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// serve / acp
// ---------------------------------------------------------------------------

fn build_pooled_mcp_servers(statuses: &[McpServerStatus]) -> Vec<PooledMcpServer> {
    statuses
        .iter()
        .map(|status| PooledMcpServer {
            name: status.name.clone(),
            transport: status.transport_kind.to_owned(),
            healthy: status.error.is_none(),
            tool_count: status.tool_count,
            last_ping_ms: None,
        })
        .collect()
}

pub fn gateway_state_with_token(
    app: &VikramOsApp,
    token: Option<String>,
) -> (GatewayState, Option<String>) {
    let provided = token.filter(|t| !t.trim().is_empty()).or_else(|| {
        std::env::var("VIKRAM_GATEWAY_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty())
    });
    let mcp_pool = Arc::new(tokio::sync::RwLock::new(build_pooled_mcp_servers(
        &app.mcp.statuses,
    )));
    let computer = Arc::new(vikram_tools::ComputerController::new(Some(app.bus.clone())));
    let voice_cfg = vikram_voice::VoiceConfig::load().unwrap_or_default();
    let voice_probe = vikram_voice::probe(&voice_cfg);
    let voice_status = serde_json::json!({
        "enabled": voice_cfg.enabled,
        "ready": voice_probe.is_ready(),
        "stt_enabled": voice_cfg.stt_enabled,
        "tts_enabled": voice_cfg.tts_enabled,
        "wake_enabled": voice_cfg.wake_enabled,
        "wake_word": voice_cfg.wake_word,
        "wake_acoustic": voice_cfg.wake_acoustic,
        "wake_model": voice_cfg.wake_model,
        "wake_status": voice_probe.wake.label(),
        "voice_id_enabled": voice_cfg.voice_id_enabled,
        "voice_id_threshold": voice_cfg.voice_id_threshold,
        "voice_id_status": voice_probe.voice_id.label(),
        "asr_engine": voice_cfg.asr_engine.as_str(),
        "barge_in": voice_cfg.barge_in,
        "tts_provider": voice_cfg.tts_provider,
        "tts_voice": voice_cfg
            .tts_voice
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str()),
    });
    let mut state = app
        .gateway_state
        .clone()
        .with_mcp_pool(mcp_pool)
        .with_computer(computer)
        .with_permissions(Arc::clone(&app.permissions))
        .with_voice_status(voice_status);
    if let Some(coordinator) = &app.coordinator {
        let coord = Arc::clone(coordinator);
        state = state.with_permissions_listener(Arc::new(move |posture| {
            coord.set_permissions(posture);
        }));
    }
    match provided {
        Some(bearer) => (
            state.with_auth(GatewayAuth {
                bearer_token: Some(bearer),
                allow_unauthenticated_loopback: false,
            }),
            None,
        ),
        None => {
            let generated = format!("vikram-{}", Uuid::new_v4());
            (
                state.with_auth(GatewayAuth {
                    bearer_token: Some(generated.clone()),
                    allow_unauthenticated_loopback: false,
                }),
                Some(generated),
            )
        }
    }
}

/// Starts the always-on 4-Plane HTTP/SSE + MCP + A2A daemon backed by `VikramOsApp`.
pub async fn serve(app: &VikramOsApp, bind: &str, token: Option<String>) -> Result<()> {
    let addr = bind
        .parse()
        .map_err(|err| OsError::Config(format!("invalid --bind address `{bind}`: {err}")))?;

    let (state, generated_token) = gateway_state_with_token(app, token);

    let presence_cancel = CancellationToken::new();
    let presence_pump = crate::app::spawn_presence_pump(
        app.pet.clone(),
        app.bus.clone(),
        app.belief.clone(),
        app.gum.clone(),
        presence_cancel.clone(),
    );
    let pump = EventPump::spawn(app.bus.subscribe(), EventRenderer::new(true));
    let handle = GatewayServer::bind(addr, state).await?;
    println!("vikram gateway listening on http://{}", handle.local_addr());
    if let Some(generated) = &generated_token {
        println!("  bearer token (generated for this run, keep secret): {generated}");
    }
    println!(
        "  talker      : Plane 1 ready (epoch {})",
        app.talker.epoch()
    );
    println!("  GET  /health  /.well-known/agent-card.json");
    println!("  POST /v2/submit  /mcp  /a2a     GET /v2/events");

    tokio::signal::ctrl_c().await.ok();
    println!("shutting down");
    handle.shutdown().await;
    pump.shutdown().await;
    presence_cancel.cancel();
    let _ = presence_pump.await;
    Ok(())
}

/// Starts the embedded dark Web UI and gateway server backed by `VikramOsApp`.
pub async fn web(
    app: &VikramOsApp,
    bind: SocketAddr,
    bearer_token: Option<String>,
    open_browser: bool,
) -> Result<()> {
    // Host UI, not agent code execution: this opens the URL in whatever browser the operator
    // is already looking at, so there is nothing to confine.
    vikram_sandbox::host_ui("opens the web UI in the operator's desktop browser");
    let (state, generated_token) = gateway_state_with_token(app, bearer_token);
    let presence_cancel = CancellationToken::new();
    let presence_pump = crate::app::spawn_presence_pump(
        app.pet.clone(),
        app.bus.clone(),
        app.belief.clone(),
        app.gum.clone(),
        presence_cancel.clone(),
    );
    let handle = GatewayServer::bind(bind, state).await?;
    let base_url = format!("http://{}/", handle.local_addr());
    let launch_url = match &generated_token {
        Some(tok) => format!("{base_url}#token={tok}"),
        None => base_url.clone(),
    };
    println!("vikram web UI listening on {base_url}");
    if let Some(generated) = &generated_token {
        println!("  bearer token (generated for this run, paste into the UI): {generated}");
    }

    if open_browser {
        let _ = std::process::Command::new("xdg-open")
            .arg(&launch_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    tokio::signal::ctrl_c().await.ok();
    println!("shutting down");
    handle.shutdown().await;
    presence_cancel.cancel();
    let _ = presence_pump.await;
    Ok(())
}

fn find_binary(base_name: &str) -> Option<PathBuf> {
    let bin_name = format!("{base_name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    which(&bin_name)
}

fn find_desktop_binary() -> Option<PathBuf> {
    find_binary("vikram-desktop")
}

/// Locates `vikram-desktop` next to the current executable or on `PATH` and spawns it detached.
fn build_desktop_binary(workspace_root: &Path) -> Result<std::path::PathBuf> {
    let manifest_dir = find_workspace_root(workspace_root).ok_or_else(|| {
        OsError::Config(
            "cannot locate vikram-cli Cargo workspace to compile `vikram-desktop`; use `vikram web` for the Web App instead"
                .to_owned(),
        )
    })?;
    println!(
        "building native vikram-desktop binary from {}...",
        manifest_dir.display()
    );
    let sandbox = Sandbox::detect_with_profile(SandboxProfile::Off, true, Vec::new());
    let mut cmd = std::process::Command::new("cargo");
    cmd.args(["build", "--release", "-p", "vikram-desktop"]);
    sandbox
        .wrap_command_enforced(&mut cmd, &manifest_dir)
        .map_err(|err| OsError::Config(format!("failed to prepare desktop build: {err}")))?;
    cmd.current_dir(&manifest_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    let status = cmd.status()?;
    if !status.success() {
        return Err(OsError::Config(format!(
            "`cargo build --release -p vikram-desktop` failed with status {status}"
        )));
    }
    let built = manifest_dir
        .join("target")
        .join("release")
        .join(format!("vikram-desktop{}", std::env::consts::EXE_SUFFIX));
    if built.is_file() {
        Ok(built)
    } else {
        find_desktop_binary().ok_or_else(|| {
            OsError::Config("vikram-desktop build completed but binary was not found".to_owned())
        })
    }
}

fn find_workspace_root(start: &Path) -> Option<std::path::PathBuf> {
    let mut dir = start.canonicalize().ok()?;
    loop {
        if dir
            .join("crates")
            .join("vikram-desktop")
            .join("Cargo.toml")
            .is_file()
        {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

pub fn desktop(workspace_root: &Path, build: bool) -> Result<()> {
    let bin = if build {
        build_desktop_binary(workspace_root)?
    } else {
        find_desktop_binary().ok_or_else(|| {
            OsError::Config(
                "vikram-desktop binary is not built yet; use `vikram web` for the Web App (default) or run `vikram desktop --build` to compile the native desktop binary"
                    .to_owned(),
            )
        })?
    };

    let sandbox = Sandbox::detect_with_profile(SandboxProfile::Off, true, Vec::new());
    let mut cmd = std::process::Command::new(&bin);
    sandbox
        .wrap_command_enforced(&mut cmd, workspace_root)
        .map_err(|err| {
            OsError::Config(format!("failed to prepare vikram-desktop launch: {err}"))
        })?;
    // Configure stdio after wrap_command_enforced so wrapping does not drop detached handles.
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let child = cmd.spawn()?;
    println!(
        "vikram-desktop launched (pid {}) from {}",
        child.id(),
        bin.display()
    );
    Ok(())
}

/// Serves the Agent Client Protocol over stdio with live EventBus streaming.
pub async fn acp(app: &VikramOsApp) -> Result<()> {
    let handler = AcpHandler::new(app.sender())
        .with_event_bus(app.bus.clone())
        .with_goal_store(app.store.clone());
    let cancel = CancellationToken::new();
    handler
        .serve_stdio_with_bus(
            tokio::io::stdin(),
            tokio::io::stdout(),
            cancel,
            Some(app.bus.clone()),
        )
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// presence (Plane 0 / Plane 1)
// ---------------------------------------------------------------------------

/// Answers one utterance on the Plane 1 `<200ms` talker and prints the resulting pet frame.
pub async fn presence(
    app: &VikramOsApp,
    session: &str,
    utterance: &str,
    ambient: Option<&str>,
) -> Result<()> {
    let gate_decision = if let Some(summary) = ambient {
        let event = vikram_presence::AmbientEvent {
            id: Uuid::new_v4().to_string(),
            source: vikram_presence::AmbientSource::CiWebhook,
            summary: summary.to_owned(),
            urgency: 90,
            payload: serde_json::Value::Null,
            ts_ms: now_ms(),
            is_routine_heartbeat: false,
        };
        match app.reflex.evaluate(event) {
            vikram_presence::ReflexAction::PromoteSignal(signal) => {
                let _ = app
                    .bus
                    .publish(
                        session,
                        0,
                        vikram_kernel::EventMsg::AmbientSignalPromoted {
                            signal_id: signal.id.clone(),
                            source: format!("{:?}", signal.source),
                            summary: signal.summary.clone(),
                            urgency: signal.urgency,
                        },
                    )
                    .await;
                let belief = app.belief.load();
                let flow = app.gum.snapshot().await;
                println!(
                    "plane 0       : promoted `{}` (urgency {})",
                    signal.summary, signal.urgency
                );
                Some(vikram_presence::AttentionGate::decide(
                    &signal, &flow, &belief,
                ))
            }
            other => {
                println!("plane 0       : suppressed ({other:?})");
                None
            }
        }
    } else {
        None
    };

    let response = match app.talker.handle_utterance(session, utterance).await {
        Ok(response) => response,
        Err(vikram_presence::PresenceError::CoordinatorClosed)
        | Err(vikram_presence::PresenceError::DispatchQueueFull) => {
            // Kernel-only/preview mode has no coordinator receiver; keep the CLI
            // responsive by returning a local plane-2 preview instead of failing.
            let belief = app.belief.load();
            let frame = vikram_presence::PetStateMachine::compute_frame(
                &belief,
                vikram_presence::TalkerState::FastDispatch,
                gate_decision.as_ref(),
            );
            println!(
                "talker        : {:?} in 0µs",
                vikram_presence::TalkerState::FastDispatch
            );
            println!("reply         : [talker] dispatching to agent: {utterance}");
            println!("delegated     : agent requested (preview; coordinator not running)");
            println!("→ plane 2     : UserPrompt preview (session {session})");
            println!(
                "pet           : {:?} anim={} badge={:?} sessions={} approvals={} bubble={:?}",
                frame.mood,
                frame.animation,
                frame.badge,
                frame.active_sessions,
                frame.pending_approvals,
                frame.speech_bubble
            );
            return Ok(());
        }
        Err(err) => return Err(OsError::Config(format!("talker error: {err}"))),
    };

    {
        let mut pet = app.pet.lock().await;
        pet.set_talker_state(response.state);
        pet.set_gate_decision(gate_decision.clone());
    }

    let belief = app.belief.load();
    let frame = vikram_presence::PetStateMachine::compute_frame(
        &belief,
        response.state,
        gate_decision.as_ref(),
    );

    println!(
        "talker        : {:?} in {}µs",
        response.state, response.elapsed_us
    );
    println!("reply         : {}", response.text);
    if let Some(epoch) = response.delegated_epoch {
        println!("delegated     : agent requested to start at epoch {epoch}");
        println!("→ plane 2     : UserPrompt/Steer dispatched (session {session})");
    }
    println!(
        "pet           : {:?} anim={} badge={:?} sessions={} approvals={} bubble={:?}",
        frame.mood,
        frame.animation,
        frame.badge,
        frame.active_sessions,
        frame.pending_approvals,
        frame.speech_bubble
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// cron / skills / plugins / mcp
// ---------------------------------------------------------------------------

pub async fn cron_add(
    rt: &VikramOsApp,
    name: &str,
    schedule: &str,
    prompt: &str,
    bot: Option<String>,
) -> Result<()> {
    let reg = CronRegistry::new(rt.store.clone());
    let job = reg.create(name, schedule, prompt, bot).await?;
    println!(
        "created cron job `{}` ({}) · schedule `{}` · next_run_ms={:?}",
        job.name, job.id, job.schedule, job.next_run_ms
    );
    Ok(())
}

pub async fn cron_list(rt: &VikramOsApp, json: bool) -> Result<()> {
    let reg = CronRegistry::new(rt.store.clone());
    let jobs = reg.list().await?;
    if jobs.is_empty() {
        println!("no scheduled cron jobs");
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = jobs
            .iter()
            .map(|job| {
                serde_json::json!({
                    "id": job.id,
                    "name": job.name,
                    "schedule": job.schedule,
                    "enabled": job.enabled,
                    "one_shot": job.one_shot,
                    "run_count": job.run_count,
                    "bot": job.bot_name,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for job in jobs {
        let state = if job.enabled { "enabled" } else { "disabled" };
        let kind = if job.one_shot {
            "one-shot"
        } else {
            "recurring"
        };
        let bot = job.bot_name.as_deref().unwrap_or("-");
        println!(
            "{}\t{}\t{}\t{}\truns={}\tbot={}\t{}",
            job.id, job.name, job.schedule, state, job.run_count, bot, kind
        );
    }
    Ok(())
}

pub async fn cron_remove(rt: &VikramOsApp, id: &str) -> Result<()> {
    let reg = CronRegistry::new(rt.store.clone());
    if reg.delete(id).await? {
        println!("removed cron job `{id}`");
        Ok(())
    } else {
        Err(OsError::Config(format!("cron job `{id}` not found")))
    }
}

pub async fn cron_set_enabled(rt: &VikramOsApp, id: &str, enabled: bool) -> Result<()> {
    let reg = CronRegistry::new(rt.store.clone());
    match reg.set_enabled(id, enabled).await? {
        Some(job) => {
            println!(
                "cron job `{}` ({}) is now {}",
                job.name,
                job.id,
                if job.enabled { "enabled" } else { "disabled" }
            );
            Ok(())
        }
        None => Err(OsError::Config(format!("cron job `{id}` not found"))),
    }
}

pub async fn cron_run_now(app: &VikramOsApp, id: &str) -> Result<()> {
    let mut job = app
        .cron
        .find(id)
        .await?
        .ok_or_else(|| OsError::Config(format!("cron job `{id}` not found")))?;
    let mut rx = app.bus.subscribe();
    let renderer = EventRenderer::new(false);
    let record = dispatch_job(&app.cron, &app.sender(), &mut job, now_ms()).await?;
    app.notify_cron();

    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => {
                eprintln!("error: cron run timed out");
                break;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Ok(event)) => {
                if event.session_id == record.session_id && renderer.render(&event) {
                    break;
                }
            }
        }
    }
    Ok(())
}

pub fn skills_list(app: &VikramOsApp, json: bool) -> Result<()> {
    if app.skills.is_empty() {
        println!("no skills discovered under skills/, .vikram/skills/, or ~/.vikram/skills/");
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = app
            .skills
            .iter()
            .map(|s| {
                serde_json::json!({
                    "name": s.name,
                    "description": s.description,
                    "globs": s.globs,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for s in &app.skills {
        let globs = if s.globs.is_empty() {
            "-".to_owned()
        } else {
            s.globs.join(",")
        };
        println!("{}\t[{}]\t{}", s.name, globs, s.description);
    }
    Ok(())
}

fn validate_safe_extension_name(name: &str, kind: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(OsError::Config(format!("invalid {kind} name `{name}`")));
    }
    Ok(trimmed.to_owned())
}

pub async fn skills_show(app: &VikramOsApp, name: &str, json: bool) -> Result<()> {
    let name = name.trim();
    if app.memory.is_skill_quarantined(name).await.map_err(|err| {
        OsError::Config(format!(
            "failed checking quarantine for skill `{name}`: {err}"
        ))
    })? {
        return Err(OsError::Config(format!(
            "skill `{name}` is quarantined due to repeated failures and cannot be loaded"
        )));
    }
    let summary = app
        .skills
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| OsError::Config(format!("skill `{name}` not found")))?;
    let doc = SkillLoader::load_body(summary)
        .map_err(|err| OsError::Config(format!("failed loading skill `{name}`: {err}")))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": summary.name,
                "description": summary.description,
                "globs": summary.globs,
                "path": summary.path,
                "body": doc.body,
            }))
            .unwrap_or_default()
        );
        return Ok(());
    }
    println!("name        : {}", summary.name);
    println!("description : {}", summary.description);
    println!(
        "globs       : {}",
        if summary.globs.is_empty() {
            "-".to_owned()
        } else {
            summary.globs.join(", ")
        }
    );
    println!("path        : {}", summary.path.display());
    println!("────────────────────────────────────────────────────────────");
    println!("{}", doc.body);
    Ok(())
}

pub fn skills_create(
    rt: &VikramOsApp,
    name: &str,
    description: &str,
    globs: Option<&str>,
    body: Option<&str>,
    global: bool,
) -> Result<()> {
    let safe_name = validate_safe_extension_name(name, "skill")?;
    let desc = description.trim();
    if desc.is_empty() {
        return Err(OsError::Config(
            "skill `--description` cannot be empty".to_owned(),
        ));
    }

    let base = if global {
        vikram_home_dir()
            .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?
            .join("skills")
    } else {
        rt.workspace_root.join(".vikram").join("skills")
    };
    let skill_dir = base.join(&safe_name);
    std::fs::create_dir_all(&skill_dir)?;
    let skill_path = skill_dir.join("SKILL.md");

    let globs_vec: Vec<String> = globs
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\"{}\"", s.replace('"', "\\\"")))
        .collect();
    let globs_line = if globs_vec.is_empty() {
        String::new()
    } else {
        format!("globs: [{}]\n", globs_vec.join(", "))
    };
    let default_body = format!(
        "# {safe_name}\n\n{desc}\n\n## Instructions\n- Follow workspace conventions and verify changes with tests.\n"
    );
    let body_text = body
        .filter(|b| !b.trim().is_empty())
        .unwrap_or(&default_body);
    let content =
        format!("---\nname: {safe_name}\ndescription: {desc}\n{globs_line}---\n{body_text}\n");
    std::fs::write(&skill_path, content)?;
    println!("created skill `{safe_name}` at {}", skill_path.display());
    Ok(())
}

pub fn plugins_list(rt: &VikramOsApp, json: bool) -> Result<()> {
    let host = WasmPluginHost::new();
    let report = load_verified_plugins(&host, &rt.workspace_root, vikram_home_dir().as_deref());
    let manifests = host.catalog().manifests();
    if manifests.is_empty() && report.warnings.is_empty() {
        println!("no Wasm plugins found under .vikram/plugins/ or ~/.vikram/plugins/");
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = manifests
            .iter()
            .map(|m| {
                serde_json::json!({
                    "name": m.name,
                    "version": m.version,
                    "api_version": m.api_version,
                    "hooks": m.hooks,
                    "hooks_27": m.hooks_27,
                    "fuel_limit": m.fuel_limit,
                    "capabilities": m.capabilities,
                    "memory_limit_bytes": m.memory_limit_bytes,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "plugins": items,
                "warnings": report.warnings,
            }))
            .unwrap_or_default()
        );
        return Ok(());
    }
    for m in manifests {
        let hooks: Vec<&str> = m.hooks.iter().map(|h| h.as_str()).collect();
        let hooks27: Vec<&str> = m.hooks_27.iter().map(|h| h.as_str()).collect();
        println!(
            "{}\tv{}\tapi=v{}\thooks=[{}]\thooks_27=[{}]\tfuel={}",
            m.name,
            m.version,
            m.api_version,
            hooks.join(","),
            hooks27.join(","),
            m.fuel_limit
        );
    }
    for (name, v2) in host.catalog().v2_registrations() {
        println!(
            "  {name}: tools={} skills={} commands={} agents={} config={} events={} host=[{}]",
            v2.tool_registrations().len(),
            v2.skill_registrations().len(),
            v2.command_registrations().len(),
            v2.agent_registrations().len(),
            v2.config_registrations().len(),
            v2.registrations().events.len(),
            v2.manifest().capabilities.canonical_host().join(","),
        );
    }
    for w in report.warnings {
        eprintln!("warning: {w}");
    }
    Ok(())
}

fn parse_hook_point(raw: &str) -> Result<HookPoint6> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "prerequest" | "pre_request" => Ok(HookPoint6::PreRequest),
        "pretooluse" | "pre_tool_use" => Ok(HookPoint6::PreToolUse),
        "posttooluse" | "post_tool_use" => Ok(HookPoint6::PostToolUse),
        "precompact" | "pre_compact" => Ok(HookPoint6::PreCompact),
        "postcompact" | "post_compact" => Ok(HookPoint6::PostCompact),
        "stop" => Ok(HookPoint6::Stop),
        other => Err(OsError::Config(format!(
            "unknown plugin hook `{other}` (expected: PreRequest, PreToolUse, PostToolUse, PreCompact, PostCompact, Stop)"
        ))),
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn plugins_init(
    rt: &VikramOsApp,
    name: &str,
    hooks: &str,
    global: bool,
    api_version: u32,
) -> Result<()> {
    let safe_name = validate_safe_extension_name(name, "plugin")?;
    if api_version == 2 {
        return plugins_init_v2(rt, &safe_name, hooks, global);
    }
    let mut parsed_hooks = Vec::new();
    for part in hooks.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        parsed_hooks.push(parse_hook_point(part)?);
    }
    if parsed_hooks.is_empty() {
        return Err(OsError::Config(
            "plugin `--hooks` must specify at least one hook".to_owned(),
        ));
    }

    let base = if global {
        vikram_home_dir()
            .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?
            .join("plugins")
    } else {
        rt.workspace_root.join(".vikram").join("plugins")
    };
    let dir = base.join(&safe_name);
    std::fs::create_dir_all(&dir)?;

    let wat = r#"(module
  (memory (export "memory") 1)
  (func (export "on_hook") (param i32) (result i32)
    i32.const 0)
)
"#;
    let wat_bytes = wat.as_bytes();
    let digest = sha256_hex(wat_bytes);

    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    seed[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let signing_key = SigningKey::from_bytes(&seed);
    let pub_hex = to_hex(signing_key.verifying_key().as_bytes());

    let mut manifest = PluginManifest {
        name: safe_name.clone(),
        version: "0.1.0".to_owned(),
        hooks: parsed_hooks,
        hooks_27: Vec::new(),
        fuel_limit: 50_000,
        sha256: digest,
        signature_hex: String::new(),
        api_version: 1,
        capabilities: Default::default(),
        memory_limit_bytes: None,
    };
    sign_manifest(&mut manifest, &signing_key, wat_bytes);

    std::fs::write(dir.join("plugin.wat"), wat_bytes)?;
    std::fs::write(dir.join("public_key.hex"), format!("{pub_hex}\n"))?;
    if !global {
        let home = vikram_home_dir().ok_or_else(|| {
            OsError::Config(
                "cannot determine VIKRAM_HOME directory for workspace plugin key pinning"
                    .to_owned(),
            )
        })?;
        let key_dir = home.join("plugin-keys");
        std::fs::create_dir_all(&key_dir)?;
        std::fs::write(
            key_dir.join(format!("{safe_name}.hex")),
            format!("{pub_hex}\n"),
        )?;
    }
    let manifest_json = serde_json::to_string_pretty(&manifest)?;
    std::fs::write(dir.join("manifest.json"), manifest_json)?;

    // Verify immediately before reporting success.
    let host = WasmPluginHost::new();
    host.load_and_verify(manifest, wat_bytes, &signing_key.verifying_key())
        .map_err(|err| {
            OsError::Config(format!("created plugin failed self-verification: {err}"))
        })?;

    println!(
        "initialized and verified Ed25519-signed Wasm plugin `{safe_name}` in {}",
        dir.display()
    );
    Ok(())
}

pub fn plugins_verify(rt: &VikramOsApp, name: &str) -> Result<()> {
    let target = name.trim();
    let host = WasmPluginHost::new();
    let report = load_verified_plugins(&host, &rt.workspace_root, vikram_home_dir().as_deref());
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    for manifest in host.catalog().manifests() {
        if manifest.name == target {
            let Some(loaded) = host.catalog().plugin_by_name(target) else {
                continue;
            };
            let v2_info = host
                .catalog()
                .v2_registrations()
                .into_iter()
                .find(|(name, _)| name == target)
                .map(|(_, v2)| v2);
            if let Some(v2) = v2_info.as_ref() {
                let tools = v2.tool_registrations().len();
                let skills = v2.skill_registrations().len();
                let commands = v2.command_registrations().len();
                let events = &v2.registrations().events;
                if let Some(event) = events.first() {
                    let res = host
                        .invoke_v2_event(&loaded, event, &serde_json::json!({"test": true}), None)
                        .map_err(|err| {
                            OsError::Config(format!("plugin `{target}` execution failed: {err}"))
                        })?;
                    println!(
                        "verified `{target}` v{} api=v{} · event={} · decision={:?} · fuel_used={} · tools={} skills={} commands={}",
                        loaded.manifest.version,
                        loaded.manifest.api_version,
                        event,
                        res.decision,
                        res.fuel_consumed,
                        tools,
                        skills,
                        commands
                    );
                } else {
                    println!(
                        "verified `{target}` v{} api=v{} · tools={} skills={} commands={}",
                        loaded.manifest.version,
                        loaded.manifest.api_version,
                        tools,
                        skills,
                        commands
                    );
                }
                return Ok(());
            }
            let hook = manifest
                .hooks
                .first()
                .copied()
                .unwrap_or(HookPoint6::PreToolUse);
            let res = host
                .execute_hook(&loaded, hook, r#"{"test":true}"#)
                .map_err(|err| {
                    OsError::Config(format!("plugin `{target}` execution failed: {err}"))
                })?;
            println!(
                "verified `{target}` v{} · hook={} · decision={:?} · fuel_used={}",
                loaded.manifest.version,
                hook.as_str(),
                res.decision,
                res.fuel_consumed
            );
            return Ok(());
        }
    }
    Err(OsError::Config(format!(
        "verified plugin `{target}` not found"
    )))
}

pub fn plugins_reload(rt: &VikramOsApp) -> Result<()> {
    let report = rt.reload_plugins();
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    if report.loaded.is_empty() {
        println!("reloaded: no verified plugins loaded");
    } else {
        println!(
            "reloaded {} plugin(s): {}",
            report.loaded.len(),
            report.loaded.join(", ")
        );
    }
    Ok(())
}

fn escape_wat(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn v2_sample_wat() -> String {
    let registrations = r#"{"tools":[{"name":"ping","description":"Sample v2 plugin tool that returns pong","input_schema":{"type":"object","properties":{}},"effect":"pure_read","idempotent":true}],"skills":[],"commands":[],"agents":[],"config":[],"events":["pre_tool"]}"#;
    let response = r#"{"text":"pong","is_error":false,"edited_paths":[]}"#;
    let event_response = r#"{"decision":"allow","reason":"","logs":[]}"#;
    let reg = escape_wat(registrations);
    let resp = escape_wat(response);
    let evt = escape_wat(event_response);
    let reg_len = registrations.len();
    let resp_len = response.len();
    let evt_len = event_response.len();
    format!(
        r#"(module
  (import "vikram" "log" (func $log (param i32 i32)))
  (import "vikram" "emit" (func $emit (param i32 i32)))
  (import "vikram" "call" (func $call (param i32 i32) (result i64)))
  (memory (export "memory") 2)
  (data (i32.const 0) "{reg}")
  (data (i32.const 4096) "{resp}")
  (data (i32.const 8192) "{evt}")
  (func (export "alloc") (param i32) (result i32)
    (i32.const 12288))
  (func (export "describe") (result i64)
    (i64.const {reg_packed}))
  (func (export "invoke") (param $kind i32) (param $ptr i32) (param $len i32) (result i64)
    (if (result i64) (i32.eq (local.get $kind) (i32.const 1))
      (then (i64.const {resp_packed}))
      (else (i64.const {evt_packed}))))
)"#,
        reg_packed = reg_len as i64,
        resp_packed = (4096u64 << 32) | resp_len as u64,
        evt_packed = (8192u64 << 32) | evt_len as u64,
    )
}

fn plugins_init_v2(rt: &VikramOsApp, safe_name: &str, hooks: &str, global: bool) -> Result<()> {
    let base = if global {
        vikram_home_dir()
            .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?
            .join("plugins")
    } else {
        rt.workspace_root.join(".vikram").join("plugins")
    };
    let dir = base.join(safe_name);
    std::fs::create_dir_all(&dir)?;
    let wat = v2_sample_wat();
    let wat_bytes = wat.as_bytes();
    let digest = sha256_hex(wat_bytes);

    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    seed[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let signing_key = SigningKey::from_bytes(&seed);
    let pub_hex = to_hex(signing_key.verifying_key().as_bytes());

    let mut hooks_27 = Vec::new();
    for part in hooks.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(hook) = parse_hook_point_27(part) {
            hooks_27.push(hook);
        }
    }
    let mut manifest = PluginManifest {
        name: safe_name.to_owned(),
        version: "0.1.0".to_owned(),
        hooks: Vec::new(),
        hooks_27,
        fuel_limit: 50_000,
        sha256: digest,
        signature_hex: String::new(),
        api_version: 2,
        capabilities: vikram_tools::PluginCapabilities {
            tools: true,
            skills: false,
            commands: false,
            agents: false,
            config: false,
            events: true,
            host: Vec::new(),
        },
        memory_limit_bytes: Some(4 * 1024 * 1024),
    };
    sign_manifest(&mut manifest, &signing_key, wat_bytes);
    std::fs::write(dir.join("plugin.wat"), wat_bytes)?;
    std::fs::write(dir.join("public_key.hex"), format!("{pub_hex}\n"))?;
    if !global {
        let home = vikram_home_dir().ok_or_else(|| {
            OsError::Config(
                "cannot determine VIKRAM_HOME directory for plugin key pinning".to_owned(),
            )
        })?;
        let key_dir = home.join("plugin-keys");
        std::fs::create_dir_all(&key_dir)?;
        std::fs::write(
            key_dir.join(format!("{safe_name}.hex")),
            format!("{pub_hex}\n"),
        )?;
    }
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    let host = WasmPluginHost::new();
    host.load_and_verify(manifest, wat_bytes, &signing_key.verifying_key())
        .map_err(|err| {
            OsError::Config(format!("created v2 plugin failed self-verification: {err}"))
        })?;
    println!(
        "initialized and verified Ed25519-signed Wasm v2 plugin `{safe_name}` in {}",
        dir.display()
    );
    Ok(())
}

fn parse_hook_point_27(raw: &str) -> std::result::Result<vikram_tools::HookPoint27, OsError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    const ALL: [vikram_tools::HookPoint27; 27] = [
        vikram_tools::HookPoint27::PreTurn,
        vikram_tools::HookPoint27::PostTurn,
        vikram_tools::HookPoint27::PreModel,
        vikram_tools::HookPoint27::PostModel,
        vikram_tools::HookPoint27::PreTool,
        vikram_tools::HookPoint27::PostTool,
        vikram_tools::HookPoint27::PreShell,
        vikram_tools::HookPoint27::PostShell,
        vikram_tools::HookPoint27::PreFileRead,
        vikram_tools::HookPoint27::PostFileRead,
        vikram_tools::HookPoint27::PreFileWrite,
        vikram_tools::HookPoint27::PostFileWrite,
        vikram_tools::HookPoint27::PrePlan,
        vikram_tools::HookPoint27::PostPlan,
        vikram_tools::HookPoint27::PreDelegate,
        vikram_tools::HookPoint27::PostDelegate,
        vikram_tools::HookPoint27::PreCompact,
        vikram_tools::HookPoint27::PostCompact,
        vikram_tools::HookPoint27::PreDream,
        vikram_tools::HookPoint27::PostDream,
        vikram_tools::HookPoint27::PreSkillCompile,
        vikram_tools::HookPoint27::PostSkillCompile,
        vikram_tools::HookPoint27::PreApproval,
        vikram_tools::HookPoint27::PostApproval,
        vikram_tools::HookPoint27::PreRewind,
        vikram_tools::HookPoint27::PostRewind,
        vikram_tools::HookPoint27::OnStall,
    ];
    ALL.into_iter()
        .find(|h| h.as_str() == trimmed || h.as_str().replace('_', "") == trimmed)
        .ok_or_else(|| OsError::Config(format!("unknown hook `{raw}`")))
}

#[allow(clippy::too_many_arguments)]
pub fn plugins_sign(
    rt: &VikramOsApp,
    name: &str,
    wasm_path: &Path,
    key_hex: Option<&str>,
    api_version: u32,
    capabilities: &str,
    host_capabilities: &str,
    global: bool,
) -> Result<()> {
    let safe_name = validate_safe_extension_name(name, "plugin")?;
    let wasm_bytes = std::fs::read(wasm_path)
        .map_err(|e| OsError::Config(format!("failed reading `{}`: {e}", wasm_path.display())))?;
    let (signing_key, pub_hex) = match key_hex.map(str::trim).filter(|k| !k.is_empty()) {
        Some(hex) => {
            if hex.len() != 64 {
                return Err(OsError::Config(
                    "signing key must be 64 hex chars".to_owned(),
                ));
            }
            let mut bytes = [0u8; 32];
            for (idx, chunk) in hex.as_bytes().chunks(2).enumerate() {
                let pair =
                    std::str::from_utf8(chunk).map_err(|e| OsError::Config(e.to_string()))?;
                bytes[idx] = u8::from_str_radix(pair, 16)
                    .map_err(|e| OsError::Config(format!("invalid key hex: {e}")))?;
            }
            let key = SigningKey::from_bytes(&bytes);
            let pub_hex = to_hex(key.verifying_key().as_bytes());
            (key, pub_hex)
        }
        None => {
            let mut seed = [0u8; 32];
            seed[..16].copy_from_slice(Uuid::new_v4().as_bytes());
            seed[16..].copy_from_slice(Uuid::new_v4().as_bytes());
            let key = SigningKey::from_bytes(&seed);
            let pub_hex = to_hex(key.verifying_key().as_bytes());
            (key, pub_hex)
        }
    };
    let mut caps = vikram_tools::PluginCapabilities::default();
    for part in capabilities
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match part {
            "tools" => caps.tools = true,
            "skills" => caps.skills = true,
            "commands" => caps.commands = true,
            "agents" => caps.agents = true,
            "config" => caps.config = true,
            "events" => caps.events = true,
            other => {
                return Err(OsError::Config(format!(
                    "unknown capability `{other}` (expected tools,skills,commands,agents,config,events)"
                )));
            }
        }
    }
    caps.host = host_capabilities
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let base = if global {
        vikram_home_dir()
            .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?
            .join("plugins")
    } else {
        rt.workspace_root.join(".vikram").join("plugins")
    };
    let dir = base.join(&safe_name);
    std::fs::create_dir_all(&dir)?;
    let mut manifest = PluginManifest {
        name: safe_name.clone(),
        version: "0.1.0".to_owned(),
        hooks: Vec::new(),
        hooks_27: Vec::new(),
        fuel_limit: 500_000,
        sha256: String::new(),
        signature_hex: String::new(),
        api_version,
        capabilities: caps,
        memory_limit_bytes: Some(16 * 1024 * 1024),
    };
    sign_manifest(&mut manifest, &signing_key, &wasm_bytes);
    std::fs::write(dir.join("plugin.wasm"), &wasm_bytes)?;
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    if global {
        std::fs::write(dir.join("public_key.hex"), format!("{pub_hex}\n"))?;
    } else {
        let home = vikram_home_dir().ok_or_else(|| {
            OsError::Config("cannot determine VIKRAM_HOME directory for key pinning".to_owned())
        })?;
        let key_dir = home.join("plugin-keys");
        std::fs::create_dir_all(&key_dir)?;
        std::fs::write(
            key_dir.join(format!("{safe_name}.hex")),
            format!("{pub_hex}\n"),
        )?;
    }
    let host = WasmPluginHost::new();
    host.load_and_verify(manifest, &wasm_bytes, &signing_key.verifying_key())
        .map_err(|err| OsError::Config(format!("signed plugin failed verification: {err}")))?;
    println!("signed plugin `{safe_name}` into {}", dir.display());
    Ok(())
}

fn resolve_mcp_json_path(rt: &VikramOsApp, global: bool) -> Result<PathBuf> {
    if global {
        let home = vikram_home_dir()
            .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?;
        Ok(home.join("mcp.json"))
    } else {
        Ok(rt.workspace_root.join(".vikram").join("mcp.json"))
    }
}

fn read_mcp_json_root(path: &Path) -> Result<serde_json::Value> {
    if !path.is_file() {
        return Ok(serde_json::json!({ "mcpServers": {} }));
    }
    let raw = std::fs::read_to_string(path)?;
    let mut doc: serde_json::Value = serde_json::from_str(&raw)?;
    if !doc.is_object() {
        doc = serde_json::json!({ "mcpServers": {} });
    }
    if !doc
        .get("mcpServers")
        .is_some_and(serde_json::Value::is_object)
    {
        doc.as_object_mut()
            .expect("json object")
            .insert("mcpServers".to_owned(), serde_json::json!({}));
    }
    Ok(doc)
}

#[derive(Debug, Default)]
pub struct McpAddOptions {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub global: bool,
    pub env: Vec<String>,
    pub headers: Vec<String>,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    pub startup_timeout_ms: Option<u64>,
    pub catalog_timeout_ms: Option<u64>,
    pub execution_timeout_ms: Option<u64>,
    pub protocol: Option<String>,
    pub no_codemode: bool,
    /// Stored for config parity; pooling is a no-op without the modern protocol.
    pub pool: bool,
    pub transport_type: Option<String>,
}

fn parse_mcp_key_values(
    raw_values: &[String],
    flag: &str,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut map = serde_json::Map::new();
    for raw in raw_values {
        let Some((key, value)) = raw.split_once('=') else {
            return Err(OsError::Config(format!(
                "invalid `--{flag}` value `{raw}`: expected KEY=VALUE"
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(OsError::Config(format!(
                "invalid `--{flag}` value `{raw}`: empty key"
            )));
        }
        map.insert(key.to_owned(), serde_json::Value::String(value.to_owned()));
    }
    Ok(map)
}

fn validate_mcp_positive_timeout(flag: &str, ms: u64) -> Result<u64> {
    if ms == 0 {
        return Err(OsError::Config(format!(
            "`--{flag}` must be a positive number of milliseconds"
        )));
    }
    Ok(ms)
}

pub fn mcp_add(rt: &VikramOsApp, name: &str, opts: &McpAddOptions) -> Result<()> {
    let safe_name = validate_safe_extension_name(name, "MCP server")?;
    let explicit_remote = match opts.transport_type.as_deref().map(str::trim) {
        None => None,
        Some("local" | "stdio") => Some(false),
        Some("remote" | "http") => Some(true),
        Some(other) => {
            return Err(OsError::Config(format!(
                "invalid `--type` `{other}`: expected local, remote, stdio, or http"
            )));
        }
    };
    let command = opts
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url = opts.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let is_remote = match (explicit_remote, url.is_some(), command.is_some()) {
        (Some(true), true, false) => true,
        (Some(false), false, true) => false,
        (Some(true), _, _) => {
            return Err(OsError::Config(
                "`--type remote` requires `--url` and no `--command`".to_owned(),
            ));
        }
        (Some(false), _, _) => {
            return Err(OsError::Config(
                "`--type local` requires `--command` and no `--url`".to_owned(),
            ));
        }
        (None, true, false) => true,
        (None, false, true) => false,
        (None, true, true) => {
            return Err(OsError::Config(
                "specify either `--command` or `--url`, not both".to_owned(),
            ));
        }
        (None, false, false) => {
            return Err(OsError::Config(
                "specify either `--command` (stdio) or `--url` (http)".to_owned(),
            ));
        }
    };

    if opts.timeout_ms.is_some()
        && (opts.startup_timeout_ms.is_some()
            || opts.catalog_timeout_ms.is_some()
            || opts.execution_timeout_ms.is_some())
    {
        return Err(OsError::Config(
            "`--timeout` cannot be combined with per-phase timeout flags".to_owned(),
        ));
    }
    let env = parse_mcp_key_values(&opts.env, "env")?;
    let headers = parse_mcp_key_values(&opts.headers, "header")?;
    let cwd = opts.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let protocol = match opts.protocol.as_deref() {
        None => None,
        Some(raw) => {
            let parsed = McpProtocol::parse(raw).ok_or_else(|| {
                OsError::Config(format!(
                    "invalid `--protocol` `{raw}`: expected auto, legacy, or 2026-07-28"
                ))
            })?;
            Some(parsed.as_str())
        }
    };

    if is_remote {
        if !opts.args.is_empty() {
            return Err(OsError::Config(
                "`--arg` is not valid for a remote MCP server".to_owned(),
            ));
        }
        if !env.is_empty() {
            return Err(OsError::Config(
                "`--env` is not valid for a remote MCP server".to_owned(),
            ));
        }
        if cwd.is_some() {
            return Err(OsError::Config(
                "`--cwd` is not valid for a remote MCP server".to_owned(),
            ));
        }
    } else if !headers.is_empty() {
        return Err(OsError::Config(
            "`--header` is not valid for a local MCP server".to_owned(),
        ));
    }

    let mut entry = serde_json::Map::new();
    if is_remote {
        entry.insert(
            "url".to_owned(),
            serde_json::Value::String(url.expect("validated url").to_owned()),
        );
        if !headers.is_empty() {
            entry.insert("headers".to_owned(), serde_json::Value::Object(headers));
        }
    } else {
        entry.insert(
            "command".to_owned(),
            serde_json::Value::String(command.expect("validated command").to_owned()),
        );
        entry.insert(
            "args".to_owned(),
            serde_json::Value::Array(
                opts.args
                    .iter()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
        if !env.is_empty() {
            entry.insert("env".to_owned(), serde_json::Value::Object(env));
        }
        if let Some(cwd) = cwd {
            entry.insert("cwd".to_owned(), serde_json::Value::String(cwd.to_owned()));
        }
    }
    if let Some(ms) = opts.timeout_ms {
        entry.insert(
            "timeout".to_owned(),
            serde_json::Value::Number(validate_mcp_positive_timeout("timeout", ms)?.into()),
        );
    } else if opts.startup_timeout_ms.is_some()
        || opts.catalog_timeout_ms.is_some()
        || opts.execution_timeout_ms.is_some()
    {
        let mut timeout_obj = serde_json::Map::new();
        if let Some(ms) = opts.startup_timeout_ms {
            timeout_obj.insert(
                "startup".to_owned(),
                serde_json::Value::Number(
                    validate_mcp_positive_timeout("startup-timeout", ms)?.into(),
                ),
            );
        }
        if let Some(ms) = opts.catalog_timeout_ms {
            timeout_obj.insert(
                "catalog".to_owned(),
                serde_json::Value::Number(
                    validate_mcp_positive_timeout("catalog-timeout", ms)?.into(),
                ),
            );
        }
        if let Some(ms) = opts.execution_timeout_ms {
            timeout_obj.insert(
                "execution".to_owned(),
                serde_json::Value::Number(
                    validate_mcp_positive_timeout("execution-timeout", ms)?.into(),
                ),
            );
        }
        entry.insert("timeout".to_owned(), serde_json::Value::Object(timeout_obj));
    }
    if let Some(protocol) = protocol {
        entry.insert(
            "protocol".to_owned(),
            serde_json::Value::String(protocol.to_owned()),
        );
    }
    if opts.no_codemode {
        entry.insert("codemode".to_owned(), serde_json::Value::Bool(false));
    }
    if opts.pool {
        entry.insert("pool".to_owned(), serde_json::Value::Bool(true));
    }
    let entry = serde_json::Value::Object(entry);
    let global = opts.global;

    let path = resolve_mcp_json_path(rt, global)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut doc = read_mcp_json_root(&path)?;
    let servers = doc
        .get_mut("mcpServers")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| OsError::Config("invalid mcpServers object in mcp.json".to_owned()))?;
    servers.insert(safe_name.clone(), entry);
    std::fs::write(&path, serde_json::to_string_pretty(&doc)? + "\n")?;
    println!("saved MCP server `{safe_name}` in {}", path.display());
    Ok(())
}

pub fn mcp_remove(rt: &VikramOsApp, name: &str, global: bool) -> Result<()> {
    let path = resolve_mcp_json_path(rt, global)?;
    if !path.is_file() {
        return Err(OsError::Config(format!(
            "MCP server `{name}` not found (`{}` does not exist)",
            path.display()
        )));
    }
    let mut doc = read_mcp_json_root(&path)?;
    let servers = doc
        .get_mut("mcpServers")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| OsError::Config("invalid mcpServers object in mcp.json".to_owned()))?;
    if servers.remove(name.trim()).is_none() {
        return Err(OsError::Config(format!(
            "MCP server `{name}` not found in {}",
            path.display()
        )));
    }
    std::fs::write(&path, serde_json::to_string_pretty(&doc)? + "\n")?;
    println!(
        "removed MCP server `{}` from {}",
        name.trim(),
        path.display()
    );
    Ok(())
}

pub async fn mcp_call(rt: &VikramOsApp, server: &str, tool: &str, input: &str) -> Result<()> {
    let args: serde_json::Value = serde_json::from_str(input)
        .map_err(|err| OsError::Config(format!("invalid JSON `--input`: {err}")))?;
    let configs = load_mcp_configs(&rt.workspace_root, vikram_home_dir().as_deref());
    let target_configs: Vec<_> = configs
        .into_iter()
        .filter(|c| c.name == server.trim())
        .collect();
    if target_configs.is_empty() {
        return Err(OsError::Config(format!(
            "MCP server `{server}` is not configured in .vikram/mcp.json or ~/.vikram/mcp.json"
        )));
    }
    let mgr = crate::mcp_client::McpClientManager::connect_configs(
        target_configs,
        &rt.registry,
        rt.sandbox_profile,
        &rt.workspace_root,
    )
    .await;
    if let Some(st) = mgr.statuses.first()
        && let Some(err) = &st.error
    {
        mgr.shutdown().await;
        return Err(OsError::Config(format!(
            "failed connecting to MCP server `{server}`: {err}"
        )));
    }
    let res = mgr
        .call_tool(
            server.trim(),
            tool.trim(),
            args,
            rt.root_lease.allow_network,
        )
        .await;
    mgr.shutdown().await;
    let output = res.map_err(OsError::Config)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&output).unwrap_or_else(|_| output.to_string())
    );
    Ok(())
}

fn resolve_mcp_trust_target(rt: &VikramOsApp, path: Option<&str>) -> Result<PathBuf> {
    let raw = path.map(str::trim).filter(|s| !s.is_empty());
    let candidate = match raw {
        None | Some(".") => rt.workspace_root.clone(),
        Some(raw) => {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir()?.join(p)
            }
        }
    };
    std::fs::canonicalize(&candidate).map_err(|err| {
        OsError::Config(format!(
            "cannot resolve workspace path `{}`: {err}",
            candidate.display()
        ))
    })
}

fn update_mcp_workspace_trust(rt: &VikramOsApp, path: Option<&str>, trusted: bool) -> Result<()> {
    let home = vikram_home_dir()
        .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?;
    let target = resolve_mcp_trust_target(rt, path)?;
    set_workspace_mcp_trusted(&target, &home, trusted)?;
    let state = if trusted { "trusted" } else { "untrusted" };
    println!("workspace {} is now {state}", target.display());
    Ok(())
}

pub fn mcp_trust(rt: &VikramOsApp, path: Option<&str>) -> Result<()> {
    update_mcp_workspace_trust(rt, path, true)
}

pub fn mcp_untrust(rt: &VikramOsApp, path: Option<&str>) -> Result<()> {
    update_mcp_workspace_trust(rt, path, false)
}

pub async fn mcp_list(rt: &VikramOsApp, json: bool) -> Result<()> {
    let home = vikram_home_dir();
    let workspace_trusted = home
        .as_deref()
        .is_some_and(|home| workspace_mcp_trusted(&rt.workspace_root, home));
    let configs = load_mcp_configs(&rt.workspace_root, home.as_deref());
    if configs.is_empty() {
        if json {
            println!("[]");
        } else {
            println!(
                "no external MCP servers configured in .vikram/mcp.json or ~/.vikram/mcp.json\ttrusted={workspace_trusted}"
            );
        }
        return Ok(());
    }
    let mgr = crate::mcp_client::McpClientManager::connect_configs(
        configs,
        &rt.registry,
        rt.sandbox_profile,
        &rt.workspace_root,
    )
    .await;
    if json {
        let items: Vec<serde_json::Value> = mgr
            .statuses
            .iter()
            .map(|st| {
                serde_json::json!({
                    "name": st.name,
                    "transport": st.transport_kind,
                    "tools": st.tool_count,
                    "error": st.error,
                    "workspace_trusted": workspace_trusted,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
    } else {
        for st in &mgr.statuses {
            match &st.error {
                Some(err) => println!(
                    "{}\t{}\ttools=0\terror={}\ttrusted={}",
                    st.name, st.transport_kind, err, workspace_trusted
                ),
                None => println!(
                    "{}\t{}\ttools={}\ttrusted={}",
                    st.name, st.transport_kind, st.tool_count, workspace_trusted
                ),
            }
        }
    }
    mgr.shutdown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// provider management
// ---------------------------------------------------------------------------

pub fn provider_list(json: bool) -> Result<()> {
    let home = vikram_home_dir();
    let entries = effective_providers(home.as_deref()).map_err(OsError::Config)?;
    let env = ProviderEnvConfig::from_env_with_home(home.as_deref());
    let active_id = env
        .active_home_provider
        .as_ref()
        .and_then(|p| p.provider_id.as_deref())
        .map(str::to_owned)
        .or_else(|| {
            env.active_home_provider.as_ref().map(|p| {
                if p.base_url.contains("nvidia.com") {
                    "nvidia".to_owned()
                } else {
                    p.provider.clone()
                }
            })
        });

    if json {
        let items: Vec<serde_json::Value> = entries
            .iter()
            .map(|entry| {
                let is_active = active_id
                    .as_deref()
                    .is_some_and(|aid| aid.eq_ignore_ascii_case(&entry.id));
                let key_state = if !entry.requires_key() {
                    "local"
                } else if resolve_secret_for_env(home.as_deref(), &entry.api_key_env).is_some() {
                    "key:set"
                } else {
                    "key:missing"
                };
                let model_disp = if entry.model.is_empty() {
                    "-"
                } else {
                    entry.model.as_str()
                };
                let origin = if entry.custom { "custom" } else { "builtin" };
                serde_json::json!({
                    "id": entry.id,
                    "kind": entry.kind,
                    "key_state": key_state,
                    "origin": origin,
                    "model": model_disp,
                    "base_url": entry.base_url,
                    "active": is_active,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }

    for entry in entries {
        let is_active = active_id
            .as_deref()
            .is_some_and(|aid| aid.eq_ignore_ascii_case(&entry.id));
        let marker = if is_active { "*" } else { " " };
        let key_state = if !entry.requires_key() {
            "local"
        } else if resolve_secret_for_env(home.as_deref(), &entry.api_key_env).is_some() {
            "key:set"
        } else {
            "key:missing"
        };
        let model_disp = if entry.model.is_empty() {
            "-"
        } else {
            entry.model.as_str()
        };
        let origin = if entry.custom { "custom" } else { "builtin" };
        println!(
            "{marker} {:<16} {:<10} {:<11} {:<7} {:<36} {}",
            entry.id, entry.kind, key_state, origin, model_disp, entry.base_url
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn provider_add(
    id: &str,
    base_url: &str,
    kind: &str,
    name: Option<&str>,
    key_env: Option<&str>,
    api_key: Option<&str>,
    model: Option<&str>,
    headers: &[String],
) -> Result<()> {
    let home = vikram_home_dir()
        .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?;
    let mut header_map = BTreeMap::new();
    for raw in headers {
        let Some((k, v)) = raw.split_once('=') else {
            return Err(OsError::Config(format!(
                "invalid `--header` `{raw}` (expected KEY=VALUE)"
            )));
        };
        header_map.insert(k.trim().to_owned(), v.trim().to_owned());
    }

    let clean_id = id.trim().to_ascii_lowercase();
    let derived_key_env = match (key_env.map(str::trim), api_key.map(str::trim)) {
        (Some(ke), _) => ke.to_owned(),
        (None, Some(k)) if !k.is_empty() => format!(
            "{}_API_KEY",
            clean_id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                })
                .collect::<String>()
        ),
        (None, _) => {
            if base_url.trim().starts_with("http://") {
                String::new()
            } else {
                format!(
                    "{}_API_KEY",
                    clean_id
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() {
                            c.to_ascii_uppercase()
                        } else {
                            '_'
                        })
                        .collect::<String>()
                )
            }
        }
    };

    let custom = add_custom_provider(
        &home,
        CustomProvider {
            id: clean_id.clone(),
            name: name.unwrap_or("").to_owned(),
            kind: kind.to_owned(),
            base_url: base_url.to_owned(),
            api_key_env: derived_key_env.clone(),
            headers: header_map,
            model: model.unwrap_or("").to_owned(),
            access: String::new(),
            notes: String::new(),
        },
    )
    .map_err(OsError::Config)?;

    if let Some(secret) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        set_home_env_secret(&home, &custom.api_key_env, secret).map_err(OsError::Config)?;
    }

    println!(
        "saved custom provider `{}` ({}) -> {} [key_env={}]",
        custom.id,
        custom.kind,
        custom.base_url,
        if custom.api_key_env.is_empty() {
            "none(local)"
        } else {
            custom.api_key_env.as_str()
        }
    );
    Ok(())
}

pub fn provider_remove(id: &str) -> Result<()> {
    let home = vikram_home_dir()
        .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?;
    if remove_custom_provider(&home, id).map_err(OsError::Config)? {
        println!("removed custom provider `{}`", id.trim());
        Ok(())
    } else {
        Err(OsError::Config(format!(
            "custom provider `{}` not found (built-in presets cannot be removed)",
            id.trim()
        )))
    }
}

pub fn provider_auth(id: &str, key: &str, key_env_override: Option<&str>) -> Result<()> {
    let home = vikram_home_dir()
        .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?;
    let entry = find_provider(Some(&home), id)
        .map_err(OsError::Config)?
        .ok_or_else(|| OsError::Config(format!("unknown provider `{id}`")))?;
    let target_env = key_env_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!entry.api_key_env.is_empty()).then_some(entry.api_key_env.as_str()))
        .ok_or_else(|| {
            OsError::Config(format!(
                "provider `{}` is keyless/local; pass `--key-env VAR_NAME` to store a key",
                entry.id
            ))
        })?;
    set_home_env_secret(&home, target_env, key).map_err(OsError::Config)?;
    println!(
        "stored credential `{target_env}` for provider `{}` in {}",
        entry.id,
        home.join(".env").display()
    );
    Ok(())
}

pub fn provider_use(id: &str, model: Option<&str>) -> Result<()> {
    let home = vikram_home_dir()
        .ok_or_else(|| OsError::Config("cannot determine VIKRAM_HOME directory".to_owned()))?;
    let entry = find_provider(Some(&home), id)
        .map_err(OsError::Config)?
        .ok_or_else(|| OsError::Config(format!("unknown provider `{id}`")))?;
    let chosen_model = set_active_provider(&home, &entry, model).map_err(OsError::Config)?;
    println!(
        "active provider set to `{}` ({}) · model `{chosen_model}`",
        entry.id, entry.base_url
    );
    if entry.requires_key() && resolve_secret_for_env(Some(&home), &entry.api_key_env).is_none() {
        println!(
            "note: `{}` is not set yet; run: vikram provider auth {} --key <YOUR_KEY>",
            entry.api_key_env, entry.id
        );
    }
    Ok(())
}

/// Prints one setting from `$VIKRAM_HOME/config.json`.
pub fn config_get(home: &Path, key: &str) -> Result<()> {
    let key = key.trim();
    match settings::get(home, key).map_err(OsError::Config)? {
        Some(value) => {
            println!("{key} = {}", render_setting(&value));
            Ok(())
        }
        None => Err(OsError::Config(format!(
            "`{key}` is not set in {} (known settings: {})",
            settings::config_path(home).display(),
            settings::KNOWN_KEYS.join(", ")
        ))),
    }
}

/// Writes one setting, preserving every key this command does not own.
pub fn config_set(home: &Path, key: &str, value: &str) -> Result<()> {
    let key = key.trim();
    let written = settings::set(home, key, value).map_err(OsError::Config)?;
    println!(
        "{key} = {}\n  saved to {}",
        render_setting(&written),
        settings::config_path(home).display()
    );
    if key == settings::CONFINEMENT_KEY {
        if written.as_str() == Some("none") {
            println!(
                "  warning: confinement disabled — every command will run with your full \
                 user privileges and can reach the network and the rest of $HOME"
            );
        }
        println!("  takes effect on the next run");
    }
    let wrote_posture =
        key == settings::PERMISSIONS_KEY || (key == "permissions" && written.is_string());
    if wrote_posture {
        if written.as_str() == Some("bypass") {
            println!(
                "  warning: bypass approves everything without asking, destructive \
                 commands included (only the hardline floor is refused)"
            );
        }
        println!("  takes effect on the next run");
    }
    Ok(())
}

/// Lists every setting stored in `config.json`, sorted by key.
pub fn config_list(home: &Path) -> Result<()> {
    let entries = settings::entries(home).map_err(OsError::Config)?;
    if entries.is_empty() {
        println!("no settings in {}", settings::config_path(home).display());
    }
    for (key, value) in &entries {
        println!("{key} = {}", render_setting(value));
    }
    let posture_is_set = entries.iter().any(|(key, value)| {
        key == settings::PERMISSIONS_KEY || (key == "permissions" && value.is_string())
    });
    if !posture_is_set {
        println!(
            "note: `permission_posture` is unset — the first interactive run asks once, and \
             non-interactive runs use the built-in `accept edit` default"
        );
    }
    if !entries
        .iter()
        .any(|(key, _)| key == settings::CONFINEMENT_KEY)
    {
        println!(
            "note: `confinement` is unset — the first interactive run asks once, and \
             non-interactive runs use the built-in `sandbox` default"
        );
    }
    Ok(())
}

/// Prints the effective sandbox rules for `workspace_root` (read-only; no commands executed).
pub fn sandbox_rules(workspace_root: &Path, profile: SandboxProfile) -> Result<()> {
    let allow_net = profile.wants_network() || matches!(profile, SandboxProfile::Off);
    let sandbox = Sandbox::detect_with_profile(profile, allow_net, Vec::new());
    println!("{}", sandbox.rules_report_for(workspace_root).to_prose());
    Ok(())
}

/// Prints the environment a sandboxed command would receive (values redacted; read-only).
pub fn sandbox_env(workspace_root: &Path, profile: SandboxProfile) -> Result<()> {
    let allow_net = profile.wants_network() || matches!(profile, SandboxProfile::Off);
    let sandbox = Sandbox::detect_with_profile(profile, allow_net, Vec::new());
    println!(
        "{}",
        sandbox.rules_for(workspace_root).env_report().to_prose()
    );
    Ok(())
}

fn render_setting(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

pub async fn provider_models(id: Option<&str>) -> Result<()> {
    let home = vikram_home_dir();
    let entry = match id {
        Some(raw) => find_provider(home.as_deref(), raw)
            .map_err(OsError::Config)?
            .ok_or_else(|| OsError::Config(format!("unknown provider `{raw}`")))?,
        None => {
            let env = ProviderEnvConfig::from_env_with_home(home.as_deref());
            if let Some(active) = &env.active_home_provider {
                let lookup_id = active.provider_id.as_deref().unwrap_or_else(|| {
                    if active.base_url.contains("nvidia.com") {
                        "nvidia"
                    } else {
                        active.provider.as_str()
                    }
                });
                if let Ok(Some(found)) = find_provider(home.as_deref(), lookup_id) {
                    found
                } else {
                    vikram_providers::catalog::ProviderEntry {
                        id: lookup_id.to_owned(),
                        name: lookup_id.to_owned(),
                        kind: active.provider.clone(),
                        base_url: active.base_url.clone(),
                        api_key_env: active.api_key_env.clone(),
                        headers: active.extra_headers.clone(),
                        model: active.model.clone(),
                        access: "active".to_owned(),
                        notes: String::new(),
                        custom: true,
                    }
                }
            } else if env.nvidia_api_key.is_some() {
                find_provider(home.as_deref(), "nvidia")
                    .map_err(OsError::Config)?
                    .expect("builtin nvidia")
            } else if env.anthropic_api_key.is_some() {
                find_provider(home.as_deref(), "anthropic")
                    .map_err(OsError::Config)?
                    .expect("builtin anthropic")
            } else {
                find_provider(home.as_deref(), "openai")
                    .map_err(OsError::Config)?
                    .expect("builtin openai")
            }
        }
    };

    let api_key = if entry.requires_key() {
        resolve_secret_for_env(home.as_deref(), &entry.api_key_env).map(|(k, _)| k)
    } else {
        None
    };

    let models = fetch_provider_models(&entry, api_key.as_deref())
        .await
        .map_err(OsError::Config)?;
    if models.is_empty() {
        println!("no models returned by `{}` ({})", entry.id, entry.base_url);
        return Ok(());
    }
    for m in models {
        println!("{m}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// usage & undo
// ---------------------------------------------------------------------------

/// Prints aggregated token usage and turn counts across persisted sessions.
pub async fn usage(runtime: &VikramOsApp, limit: usize, json: bool) -> Result<()> {
    let home = vikram_home_dir();
    let (model, prices) = match home.as_deref() {
        Some(home) => (
            settings::configured_model(home).map_err(OsError::Config)?,
            settings::pricing(home).map_err(OsError::Config)?,
        ),
        None => (None, std::collections::HashMap::<String, TokenPrice>::new()),
    };
    let report = crate::custom_commands::compute_usage_report_priced(
        &runtime.store,
        limit,
        model.as_deref(),
        &prices,
    )
    .await?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        return Ok(());
    }
    println!("{}", crate::custom_commands::format_usage_report(&report));
    Ok(())
}

/// Lists or restores pre-mutation workspace file checkpoints.
pub async fn undo(runtime: &VikramOsApp, id: Option<&str>, list: bool, limit: usize) -> Result<()> {
    if list {
        let checkpoints = vikram_tools::list_checkpoints(&runtime.store, None, limit)
            .await
            .map_err(|e| OsError::Config(e.to_string()))?;
        if checkpoints.is_empty() {
            println!("no file checkpoints recorded yet.");
            return Ok(());
        }
        for c in checkpoints {
            println!(
                "{}  {}  {}  {}  {}",
                c.id, c.action, c.path, c.byte_len, c.created_ms
            );
        }
        return Ok(());
    }

    let target_id = match id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(OsError::Config("`--id` must not be empty".to_owned()));
            }
            trimmed.to_owned()
        }
        None => {
            let mut latest = vikram_tools::list_checkpoints(&runtime.store, None, 1)
                .await
                .map_err(|e| OsError::Config(e.to_string()))?;
            latest
                .pop()
                .ok_or_else(|| OsError::Config("no file checkpoints recorded yet.".to_owned()))?
                .id
        }
    };

    let msg = vikram_tools::restore_checkpoint(
        &runtime.store,
        &runtime.workspace_root,
        &runtime.root_lease,
        &target_id,
    )
    .await
    .map_err(|e| OsError::Config(e.to_string()))?;
    println!("{msg}");
    Ok(())
}

/// Persisted record of a captured whole-turn workspace Git tree snapshot.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct WorkspaceSnapshotRecord {
    pub tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub created_ms: u64,
}

fn snapshots_path(data_dir: &Path) -> PathBuf {
    data_dir.join("snapshots.json")
}

fn load_snapshot_records(path: &Path) -> Result<Vec<WorkspaceSnapshotRecord>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&raw)
        .map_err(|e| OsError::Config(format!("failed to parse {}: {e}", path.display())))
}

fn append_snapshot_record(path: &Path, record: WorkspaceSnapshotRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut records = load_snapshot_records(path)?;
    records.push(record);
    let json = serde_json::to_string_pretty(&records)
        .map_err(|e| OsError::Config(format!("failed to serialize snapshots: {e}")))?;
    std::fs::write(path, json)?;
    Ok(())
}

fn build_snapshot_record(tree_sha: String, raw_label: &str) -> WorkspaceSnapshotRecord {
    let trimmed = raw_label.trim();
    let label = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    WorkspaceSnapshotRecord {
        tree_sha,
        label,
        created_ms: now_ms(),
    }
}

fn block_on_snapshot<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| OsError::Config(format!("failed to build snapshot runtime: {e}")))?;
            Ok(rt.block_on(fut))
        })
        .join()
        .map_err(|_| OsError::Config("snapshot worker thread panicked".to_owned()))?
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| OsError::Config(format!("failed to build snapshot runtime: {e}")))?;
        Ok(rt.block_on(fut))
    }
}

/// Captures a whole-turn Git tree snapshot of `workspace` and persists it in `data_dir`.
///
/// Returns `Ok(None)` when `workspace` is not a Git repository.
pub fn capture_turn_snapshot_record(
    workspace: &Path,
    data_dir: &Path,
    label: &str,
) -> Result<Option<WorkspaceSnapshotRecord>> {
    if !workspace.join(".git").exists() {
        return Ok(None);
    }

    let workspace_owned = workspace.to_path_buf();
    let tree_sha = match block_on_snapshot(async move {
        vikram_tools::git_snapshot::capture_workspace_tree(&workspace_owned).await
    })? {
        Ok(sha) => sha,
        Err(err) if err.contains("not a git repository") => return Ok(None),
        Err(err) => return Err(OsError::Config(err)),
    };

    let record = build_snapshot_record(tree_sha, label);
    append_snapshot_record(&snapshots_path(data_dir), record.clone())?;
    Ok(Some(record))
}

/// Lists, captures, diffs, or restores whole-turn workspace Git tree snapshots.
pub async fn rewind(
    runtime: &VikramOsApp,
    list: bool,
    capture: Option<&str>,
    restore: Option<&str>,
    diff: Option<(&str, &str)>,
) -> Result<()> {
    let index_path = snapshots_path(&runtime.data_dir);

    if list {
        let records = load_snapshot_records(&index_path)?;
        if records.is_empty() {
            println!("no workspace snapshots recorded yet.");
            return Ok(());
        }
        for rec in records {
            let label = rec.label.as_deref().unwrap_or("-");
            println!("{}  {}  {}", rec.tree_sha, rec.created_ms, label);
        }
        return Ok(());
    }

    if let Some(raw_label) = capture {
        let tree_sha = vikram_tools::git_snapshot::capture_workspace_tree(&runtime.workspace_root)
            .await
            .map_err(OsError::Config)?;
        let record = build_snapshot_record(tree_sha, raw_label);
        let tree_sha = record.tree_sha.clone();
        let label = record.label.clone();
        append_snapshot_record(&index_path, record)?;
        match label {
            Some(l) => println!("captured workspace snapshot {tree_sha} ({l})"),
            None => println!("captured workspace snapshot {tree_sha}"),
        }
        return Ok(());
    }

    if let Some(tree_sha) = restore {
        let trimmed = tree_sha.trim();
        if trimmed.is_empty() {
            return Err(OsError::Config(
                "`--restore` tree sha must not be empty".to_owned(),
            ));
        }
        let pre_payload = serde_json::json!({ "tree_sha": trimmed });
        if let Ok(vikram_loop::HookDecision::Deny(reason)) = runtime
            .plugin_host
            .dispatch_hook_27(vikram_tools::HookPoint27::PreRewind, &pre_payload)
        {
            return Err(OsError::Config(format!(
                "rewind blocked by plugin: {reason}"
            )));
        }
        vikram_tools::git_snapshot::restore_workspace_tree(&runtime.workspace_root, trimmed)
            .await
            .map_err(OsError::Config)?;
        let _ = runtime
            .plugin_host
            .dispatch_hook_27(vikram_tools::HookPoint27::PostRewind, &pre_payload);
        println!("restored workspace to snapshot {trimmed}");
        return Ok(());
    }

    if let Some((from_sha, to_sha)) = diff {
        let from_trimmed = from_sha.trim();
        let to_trimmed = to_sha.trim();
        if from_trimmed.is_empty() || to_trimmed.is_empty() {
            return Err(OsError::Config(
                "`--diff` requires non-empty <from_sha> and <to_sha>".to_owned(),
            ));
        }
        let stat = vikram_tools::git_snapshot::diff_workspace_trees(
            &runtime.workspace_root,
            from_trimmed,
            to_trimmed,
        )
        .await
        .map_err(OsError::Config)?;
        if stat.is_empty() {
            println!("no changes between {from_trimmed} and {to_trimmed}");
        } else {
            println!("{stat}");
        }
        return Ok(());
    }

    Err(OsError::Config(
        "specify one of --list, --capture [label], --restore <tree_sha>, or --diff <from_sha> <to_sha>"
            .to_owned(),
    ))
}

// ---------------------------------------------------------------------------
// init / completions / memory / approvals
// ---------------------------------------------------------------------------

const INIT_AGENTS_TEMPLATE: &str = "\
# Project Guide

## Overview
Describe the architecture, key modules, and entry points of this repository.

## Build & Test
- Build: `<your build command>`
- Test: `<your test command>`
- Lint: `<your lint command>`

## Conventions
- Inspect existing code before making edits.
- Keep changes minimal, focused, and verified by project checks.
- Never commit secrets, credentials, or generated artifacts.
";

const INIT_REVIEW_COMMAND_TEMPLATE: &str = "\
---
description: Review recent workspace changes for correctness, edge cases, and tests
---
Review the current uncommitted diff or the files specified in $ARGUMENTS.
Check for:
1. Correctness bugs, edge cases, and missing error handling.
2. Missing or brittle test coverage.
3. Security issues or unintended side effects.
Report findings with exact file paths and line numbers.
";

/// Scaffolds `AGENTS.md` and `.vikram/commands/review.md` without overwriting existing files.
pub fn init(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let commands_dir = dir.join(".vikram").join("commands");
    std::fs::create_dir_all(&commands_dir)?;

    let files = [
        (dir.join("AGENTS.md"), INIT_AGENTS_TEMPLATE),
        (commands_dir.join("review.md"), INIT_REVIEW_COMMAND_TEMPLATE),
    ];

    for (path, content) in files {
        if path.exists() {
            println!("skipped {} (already exists)", path.display());
        } else {
            std::fs::write(&path, content)?;
            println!("created {}", path.display());
        }
    }
    Ok(())
}

/// Generates shell completion scripts for `vikram` into `writer`, ignoring `BrokenPipe`.
pub fn write_completions(
    shell: clap_complete::Shell,
    cmd: &mut clap::Command,
    writer: &mut dyn std::io::Write,
) -> Result<()> {
    let mut buf = Vec::new();
    clap_complete::generate(shell, cmd, "vikram", &mut buf);
    match writer.write_all(&buf).and_then(|()| writer.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Prints shell completion scripts to stdout for `vikram`.
pub fn completions(shell: clap_complete::Shell, cmd: &mut clap::Command) {
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = write_completions(shell, cmd, &mut stdout) {
        eprintln!("error writing completions: {err}");
    }
}

/// Lists all Plane 3 MemFS files with byte sizes and line counts.
pub async fn memory_list(data_dir: &Path, json: bool) -> Result<()> {
    let fabric = MemoryFabric::open(data_dir.join("memory")).await?;
    let files = fabric.memfs.list_files().await?;
    if files.is_empty() {
        println!("no MemFS files found");
        fabric.shutdown().await?;
        return Ok(());
    }
    if json {
        let mut items = Vec::new();
        for file in files {
            match fabric.memfs.read(&file).await {
                Ok(content) => {
                    items.push(serde_json::json!({
                        "file": file,
                        "bytes": content.len(),
                        "lines": content.lines().count(),
                    }));
                }
                Err(err) => {
                    items.push(serde_json::json!({
                        "file": file,
                        "error": err.to_string(),
                    }));
                }
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        fabric.shutdown().await?;
        return Ok(());
    }
    for file in files {
        match fabric.memfs.read(&file).await {
            Ok(content) => {
                let bytes = content.len();
                let lines = content.lines().count();
                println!("{file}\t{bytes} bytes\t{lines} lines");
            }
            Err(err) => {
                println!("{file}\t(unreadable: {err})");
            }
        }
    }
    fabric.shutdown().await?;
    Ok(())
}

/// Searches MemFS files (case-insensitive substring) and the bi-temporal knowledge graph.
pub async fn memory_search(data_dir: &Path, query: &str) -> Result<()> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(OsError::Config(
            "memory search query must not be empty".to_owned(),
        ));
    }
    let fabric = MemoryFabric::open(data_dir.join("memory")).await?;
    let needle = trimmed.to_ascii_lowercase();
    let files = fabric.memfs.list_files().await?;

    let mut hits = 0usize;
    for file in files {
        let Ok(content) = fabric.memfs.read(&file).await else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            if line.to_ascii_lowercase().contains(&needle) {
                println!("memfs:{file}:{}: {}", idx + 1, line.trim());
                hits += 1;
            }
        }
    }

    let facts = fabric.graph.query_at(trimmed, now_ms(), 20).await?;
    for fact in &facts {
        println!(
            "kg:{} {} {} (confidence={:.2})",
            fact.subject, fact.predicate, fact.object, fact.confidence
        );
        hits += 1;
    }

    if hits == 0 {
        println!("no memory matches for `{trimmed}`");
    }

    fabric.shutdown().await?;
    Ok(())
}

fn validate_memory_rel_path(target: &str) -> Result<&str> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(OsError::Config(format!(
            "invalid memory target `{target}`: expected a non-empty relative path"
        )));
    }
    let path = Path::new(trimmed);
    if path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(OsError::Config(format!(
            "invalid memory target `{target}`: absolute paths and `..` traversal are rejected"
        )));
    }
    Ok(trimmed)
}

/// Removes a MemFS file by relative path after rejecting traversal/absolute paths.
pub async fn memory_forget(data_dir: &Path, target: &str) -> Result<()> {
    let clean = validate_memory_rel_path(target)?;
    let fabric = MemoryFabric::open(data_dir.join("memory")).await?;
    let files = fabric.memfs.list_files().await?;
    let abs = fabric.memfs.root().join(clean);
    if files.iter().any(|f| f == clean) && abs.is_file() {
        std::fs::remove_file(&abs)?;
        println!("removed memory file `{clean}`");
    } else {
        println!("memory file `{clean}` not found");
    }
    fabric.shutdown().await?;
    Ok(())
}

async fn open_kernel_store(data_dir: &Path) -> Result<KernelStore> {
    tokio::fs::create_dir_all(data_dir).await?;
    Ok(KernelStore::open(data_dir.join("kernel.db")).await?)
}

/// Lists active persisted `AllowAlways` tool approval rules.
pub async fn approvals_list(data_dir: &Path, json: bool) -> Result<()> {
    let store = open_kernel_store(data_dir).await?;
    let tuples = store.query_tuples("approval_rules", None, now_ms()).await?;
    if tuples.is_empty() {
        println!("no active permanent tool approval rules");
        let _ = store.shutdown().await;
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = tuples
            .iter()
            .map(|tuple| {
                let tool = tuple
                    .payload
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| {
                        tuple.id.strip_prefix("approval_rule:").unwrap_or(&tuple.id)
                    });
                let created_ms = tuple
                    .payload
                    .get("created_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(tuple.created_ms);
                let preview = tuple.payload.get("preview").and_then(|v| v.as_str());
                serde_json::json!({
                    "tool": tool,
                    "preview": preview,
                    "created_ms": created_ms,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        let _ = store.shutdown().await;
        return Ok(());
    }
    for tuple in tuples {
        let tool = tuple
            .payload
            .get("tool")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| tuple.id.strip_prefix("approval_rule:").unwrap_or(&tuple.id));
        let created_ms = tuple
            .payload
            .get("created_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(tuple.created_ms);
        match tuple.payload.get("preview").and_then(|v| v.as_str()) {
            Some(preview) => println!("{tool}\t{preview}\tcreated_ms={created_ms}"),
            None => println!("{tool}\tcreated_ms={created_ms}"),
        }
    }
    let _ = store.shutdown().await;
    Ok(())
}

/// Revokes every permanent `AllowAlways` approval rule for `tool` (or one rule by its id).
///
/// Rules are scoped to one exact action, so a tool may have several; revoking the tool retires
/// all of them. Passing a full rule id (`approval_rule:<tool>:<action>`) retires just that one.
pub async fn approvals_revoke(data_dir: &Path, tool: &str) -> Result<()> {
    let clean = tool.trim();
    if clean.is_empty() {
        return Err(OsError::Config("tool name must not be empty".to_owned()));
    }
    let store = open_kernel_store(data_dir).await?;
    let tuples = store.query_tuples("approval_rules", None, now_ms()).await?;
    let legacy_id = format!("approval_rule:{clean}");
    let mut revoked = 0usize;
    for mut tuple in tuples {
        let matches_tool = tuple.payload.get("tool").and_then(|v| v.as_str()) == Some(clean);
        if matches_tool || tuple.id == legacy_id || tuple.id == clean {
            let tool_name = tuple
                .payload
                .get("tool")
                .and_then(|v| v.as_str())
                .unwrap_or(clean)
                .to_owned();
            tuple.kind = "tool".to_owned();
            tuple.payload = serde_json::json!({ "tool": tool_name, "revoked": true });
            tuple.expires_ms = 0;
            store.put_tuple(tuple).await?;
            revoked += 1;
        }
    }
    if revoked == 0 {
        println!("no active permanent approval rule found for `{clean}`");
    } else {
        println!("revoked {revoked} permanent approval rule(s) for `{clean}`");
    }
    let _ = store.shutdown().await;
    Ok(())
}

/// Clears all active permanent `AllowAlways` tool approval rules.
pub async fn approvals_clear(data_dir: &Path) -> Result<()> {
    let store = open_kernel_store(data_dir).await?;
    let tuples = store.query_tuples("approval_rules", None, now_ms()).await?;
    let count = tuples.len();
    let now = now_ms();
    for tuple in tuples {
        let tool = tuple
            .payload
            .get("tool")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| tuple.id.strip_prefix("approval_rule:").unwrap_or(&tuple.id))
            .to_owned();
        store
            .put_tuple(BlackboardTuple {
                id: tuple.id,
                space: "approval_rules".to_owned(),
                kind: "tool".to_owned(),
                payload: serde_json::json!({ "tool": tool, "revoked": true }),
                owner: "cli".to_owned(),
                expires_ms: 0,
                created_ms: now,
            })
            .await?;
    }
    println!("cleared {count} permanent approval rule(s)");
    let _ = store.shutdown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// sessions
// ---------------------------------------------------------------------------

/// Lists recent persisted sessions.
pub async fn sessions_list(runtime: &VikramOsApp, limit: usize, json: bool) -> Result<()> {
    let sessions = runtime.store.list_sessions(limit.max(1)).await?;
    if sessions.is_empty() {
        println!("no sessions found");
        return Ok(());
    }
    if json {
        let items: Vec<serde_json::Value> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "session_id": s.session_id,
                    "last_ts_ms": s.last_ts_ms,
                    "event_count": s.event_count,
                    "preview": s.preview,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&items).unwrap_or_default()
        );
        return Ok(());
    }
    for s in sessions {
        let preview = if s.preview.trim().is_empty() {
            "(no preview)".to_owned()
        } else {
            s.preview.replace('\n', " ")
        };
        println!(
            "{}\tupdated_ms={}\tevents={}\t{}",
            s.session_id, s.last_ts_ms, s.event_count, preview
        );
    }
    Ok(())
}

/// Shows one session's summary, persisted state, and recent events.
pub async fn sessions_show(runtime: &VikramOsApp, id: &str) -> Result<()> {
    let sessions = runtime.store.list_sessions(1000).await?;
    let summary = sessions.into_iter().find(|s| s.session_id == id);

    let state = runtime.store.load_session_state(id).await?;
    let events = runtime.store.list_events(id, 0).await?;

    if summary.is_none() && state.is_none() && events.is_empty() {
        return Err(OsError::Config(format!("session `{id}` not found")));
    }

    println!("session: {id}");
    if let Some(s) = &summary {
        let preview = if s.preview.trim().is_empty() {
            "(no preview)".to_owned()
        } else {
            s.preview.replace('\n', " ")
        };
        println!("last_updated_ms: {}", s.last_ts_ms);
        println!("event_count: {}", s.event_count);
        println!("preview: {preview}");
    } else {
        println!("summary: (not found in recent session index)");
    }

    match state {
        Some((next_step_seq, transcript_json)) => {
            println!("state.next_step_seq: {next_step_seq}");
            println!("state.transcript_bytes: {}", transcript_json.len());
        }
        None => {
            println!("state: (none)");
        }
    }

    let recent = events.iter().rev().take(20).collect::<Vec<_>>();
    println!(
        "recent_events: {} (showing last {})",
        events.len(),
        recent.len()
    );
    for event in recent.into_iter().rev() {
        println!(
            "  seq={} epoch={} ts_ms={} {}",
            event.seq,
            event.epoch,
            event.ts_ms,
            compact_event_msg(&event.msg)
        );
    }
    Ok(())
}

async fn load_report_tuples(runtime: &VikramOsApp, id: &str) -> Result<Vec<BlackboardTuple>> {
    let preferred_id = format!("session-report:{id}");
    let mut tuples = runtime
        .store
        .query_tuples(SESSION_REPORTS_SPACE, Some(SESSION_REPORT_KIND), now_ms())
        .await?;
    tuples.retain(|tuple| {
        tuple.id == preferred_id
            || tuple.payload.get("session_id").and_then(|v| v.as_str()) == Some(id)
    });
    tuples.sort_by(|a, b| a.id.cmp(&b.id).then(a.created_ms.cmp(&b.created_ms)));
    Ok(tuples)
}

async fn load_report_from_tuple(
    runtime: &VikramOsApp,
    id: &str,
    tuple: &BlackboardTuple,
) -> Result<serde_json::Value> {
    let uri = tuple
        .payload
        .get("artifact_uri")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OsError::Config(format!("session `{id}` report is malformed")))?;
    let bytes = runtime
        .store
        .get_artifact(uri)
        .await?
        .ok_or_else(|| OsError::Config(format!("session `{id}` report artifact is missing")))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn select_report_tuple<'a>(id: &str, tuples: &'a [BlackboardTuple]) -> Option<&'a BlackboardTuple> {
    let preferred_id = format!("session-report:{id}");
    tuples
        .iter()
        .find(|tuple| tuple.id == preferred_id)
        .or_else(|| tuples.first())
}

/// Loads the latest persisted report for a session, if one exists.
pub async fn load_session_report(
    runtime: &VikramOsApp,
    id: &str,
) -> Result<Option<serde_json::Value>> {
    let tuples = load_report_tuples(runtime, id).await?;
    let Some(tuple) = select_report_tuple(id, &tuples) else {
        return Ok(None);
    };
    load_report_from_tuple(runtime, id, tuple).await.map(Some)
}

/// Prints the latest durable report for a session as JSON.
pub async fn sessions_report(runtime: &VikramOsApp, id: &str) -> Result<()> {
    let report = load_session_report(runtime, id)
        .await?
        .ok_or_else(|| OsError::Config(format!("session `{id}` report not found")))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn duplicate_key_diagnostics(
    diagnostics: &mut Vec<serde_json::Value>,
    code: &str,
    label: &str,
    keys: impl IntoIterator<Item = String>,
) {
    let mut counts = BTreeMap::<String, usize>::new();
    for key in keys {
        *counts.entry(key).or_default() += 1;
    }
    for (key, count) in counts {
        if count > 1 {
            diagnostics.push(serde_json::json!({
                "code": code,
                "detail": format!("duplicate {label} `{key}` appears {count} times"),
                "count": count,
            }));
        }
    }
}

/// Builds a canonical, secret-free export bundle for one session.
async fn build_session_export_bundle(runtime: &VikramOsApp, id: &str) -> Result<serde_json::Value> {
    let summary = runtime
        .store
        .list_sessions(1000)
        .await?
        .into_iter()
        .find(|summary| summary.session_id == id);
    let state = runtime.store.load_session_state(id).await?;
    let events = runtime.store.list_events(id, 0).await?;
    let transcript = runtime.store.transcript_path(id).await?;
    let expected_plan_id = format!("plan-{id}");
    let mut plans = runtime
        .store
        .query_tuples("plans", Some("plan"), now_ms())
        .await?
        .into_iter()
        .filter(|tuple| {
            tuple.owner == id
                || tuple.id == expected_plan_id
                || tuple.payload.get("session_id").and_then(|v| v.as_str()) == Some(id)
        })
        .collect::<Vec<_>>();
    plans.sort_by(|a, b| a.id.cmp(&b.id).then(a.created_ms.cmp(&b.created_ms)));
    let mut tool_receipts = runtime.store.list_tool_receipts(id).await?;
    tool_receipts.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then(a.receipt_id.cmp(&b.receipt_id)));
    let report_tuples = load_report_tuples(runtime, id).await?;
    let report = match select_report_tuple(id, &report_tuples) {
        Some(tuple) => Some(load_report_from_tuple(runtime, id, tuple).await?),
        None => None,
    };

    if summary.is_none()
        && state.is_none()
        && events.is_empty()
        && transcript.is_empty()
        && plans.is_empty()
        && tool_receipts.is_empty()
        && report.is_none()
    {
        return Err(OsError::Config(format!("session `{id}` not found")));
    }

    let state = match state {
        Some((next_step_seq, transcript_json)) => {
            let messages: serde_json::Value =
                serde_json::from_str(&transcript_json).map_err(|err| {
                    OsError::Config(format!(
                        "session `{id}` state transcript is not valid JSON: {err}"
                    ))
                })?;
            Some(serde_json::json!({
                "next_step_seq": next_step_seq,
                "transcript": messages,
            }))
        }
        None => None,
    };

    let mut diagnostics = Vec::new();
    if report_tuples.len() > 1 {
        let ids = report_tuples
            .iter()
            .map(|tuple| tuple.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        diagnostics.push(serde_json::json!({
            "code": "duplicate_report_index",
            "detail": format!(
                "multiple report index tuples for session `{id}`: {ids}"
            ),
            "count": report_tuples.len(),
        }));
    }
    duplicate_key_diagnostics(
        &mut diagnostics,
        "duplicate_event_seq",
        "event seq",
        events.iter().map(|event| event.seq.to_string()),
    );
    duplicate_key_diagnostics(
        &mut diagnostics,
        "duplicate_transcript_entry_id",
        "transcript entry id",
        transcript.iter().map(|entry| entry.id.clone()),
    );
    duplicate_key_diagnostics(
        &mut diagnostics,
        "duplicate_plan_tuple_id",
        "plan tuple id",
        plans.iter().map(|tuple| tuple.id.clone()),
    );
    duplicate_key_diagnostics(
        &mut diagnostics,
        "duplicate_tool_receipt_id",
        "tool receipt id",
        tool_receipts
            .iter()
            .map(|receipt| receipt.receipt_id.clone()),
    );
    diagnostics.sort_by(|a, b| {
        let key = |value: &serde_json::Value| {
            (
                value
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned(),
                value
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned(),
            )
        };
        key(a).cmp(&key(b))
    });

    let mut bundle = serde_json::json!({
        "schema": "vikram.session-bundle.v1",
        "session_id": id,
        "report": report,
        "state": state,
        "events": events,
        "transcript": transcript,
        "plans": plans,
        "tool_receipts": tool_receipts,
        "diagnostics": diagnostics,
    });
    redact_json_value(&mut bundle);
    Ok(bundle)
}

fn write_session_bundle(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    if path.file_name().is_none() {
        return Err(OsError::Config(format!(
            "session export output path `{}` has no file name",
            path.display()
        )));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let kind = if meta.file_type().is_symlink() {
                "symlink"
            } else if meta.is_dir() {
                "directory"
            } else if meta.is_file() {
                "existing file"
            } else {
                "existing special file"
            };
            return Err(OsError::Config(format!(
                "refusing to write session export to {kind} `{}`",
                path.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_meta = std::fs::symlink_metadata(parent).map_err(|err| {
        OsError::Config(format!(
            "session export parent `{}` is not accessible: {err}",
            parent.display()
        ))
    })?;
    if parent_meta.file_type().is_symlink() {
        return Err(OsError::Config(format!(
            "refusing to write session export under symlink directory `{}`",
            parent.display()
        )));
    }
    if !parent_meta.is_dir() {
        return Err(OsError::Config(format!(
            "session export parent `{}` is not a directory",
            parent.display()
        )));
    }

    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(path.file_name().expect("file name checked above"));
    temp_name.push(format!(".tmp-{}", Uuid::new_v4()));
    let temp_path = parent.join(temp_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let write_result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    write_result.map_err(Into::into)
}

/// Exports one session as a canonical, secret-free JSON bundle.
pub async fn sessions_export(runtime: &VikramOsApp, id: &str, output: &Path) -> Result<()> {
    let bundle = build_session_export_bundle(runtime, id).await?;
    let mut bytes = serde_json::to_vec_pretty(&bundle)?;
    bytes.push(b'\n');
    write_session_bundle(output, &bytes)?;
    let diagnostics = bundle
        .get("diagnostics")
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len);
    println!(
        "exported session {id} to {} ({} bytes, {} diagnostic(s))",
        output.display(),
        bytes.len(),
        diagnostics
    );
    Ok(())
}

/// Deletes a persisted session and its related rows.
pub async fn sessions_delete(runtime: &VikramOsApp, id: &str) -> Result<()> {
    runtime.store.delete_session(id).await?;
    println!("deleted session {id}");
    Ok(())
}

/// Rewinds a persisted session to a target step (inclusive).
///
/// When `target_step` is `None`, the kernel resolves to the latest checkpoint.
pub async fn sessions_rewind(
    runtime: &VikramOsApp,
    id: &str,
    target_step: Option<u64>,
) -> Result<()> {
    let resolved_step = runtime.store.rewind_session(id, target_step).await?;
    println!("rewound session {id} to step {resolved_step}");
    Ok(())
}

/// Branches a persisted session into a new session id.
pub async fn sessions_branch(
    runtime: &VikramOsApp,
    source_id: &str,
    new_session_id: &str,
    from_step: Option<u64>,
) -> Result<()> {
    runtime
        .store
        .branch_session(source_id, new_session_id, from_step)
        .await?;
    match from_step {
        Some(step) => {
            println!("branched session {source_id} -> {new_session_id} from step {step}");
        }
        None => {
            println!("branched session {source_id} -> {new_session_id} (full history)");
        }
    }
    Ok(())
}

fn compact_event_msg(msg: &EventMsg) -> String {
    match msg {
        EventMsg::TextDelta { text } => format!("text_delta: {}", compact_preview(text, 80)),
        EventMsg::ThinkingDelta { text } => {
            format!("thinking_delta: {}", compact_preview(text, 80))
        }
        EventMsg::ToolCallStarted { tool, summary, .. } => match summary {
            Some(s) if !s.trim().is_empty() => {
                format!("tool_started: {tool} ({})", compact_preview(s, 60))
            }
            _ => format!("tool_started: {tool}"),
        },
        EventMsg::ToolCallCompleted { tool, ok, .. } => {
            format!("tool_completed: {tool} ok={ok}")
        }
        EventMsg::ToolCallAborted { tool, reason, .. } => {
            format!(
                "tool_aborted: {tool} reason={}",
                compact_preview(reason, 60)
            )
        }
        EventMsg::ApprovalRequested { tool, preview, .. } => {
            format!(
                "approval_requested: {tool} {}",
                compact_preview(preview, 60)
            )
        }
        EventMsg::AskUserRequested { question, .. } => {
            format!("ask_user: {}", compact_preview(question, 80))
        }
        EventMsg::Error { message } => format!("error: {}", compact_preview(message, 120)),
        other => serde_json::to_string(other).unwrap_or_else(|_| "<event>".to_owned()),
    }
}

fn compact_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}...")
    } else {
        out
    }
}

/// Probe voice capture, ASR, TTS, and playback readiness and print a report.
pub async fn voice_status() -> Result<()> {
    let config = vikram_voice::VoiceConfig::load()
        .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
    let status = vikram_voice::probe(&config);
    for line in status.lines() {
        println!("{line}");
    }
    println!(
        "mic_profile: {} (rms_threshold={:.4}, floor_ratio={:.1}, hangover_ms={}, min_speech_ms={})",
        config.mic_profile,
        config.rms_threshold,
        config.floor_ratio,
        config.hangover_ms,
        config.min_speech_ms
    );
    println!("ready:    {}", status.is_ready());
    Ok(())
}

/// Print the full effective voice config and its path.
pub fn voice_config_list() -> Result<()> {
    let config = vikram_voice::VoiceConfig::load()
        .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
    println!(
        "file: {}",
        vikram_voice::VoiceConfig::config_path().display()
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&config)
            .map_err(|e| OsError::Config(format!("serialize voice config: {e}")))?
    );
    Ok(())
}

/// Print one voice.json setting.
pub fn voice_config_get(key: &str) -> Result<()> {
    let config = vikram_voice::VoiceConfig::load()
        .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
    let value = serde_json::to_value(&config)
        .map_err(|e| OsError::Config(format!("serialize voice config: {e}")))?;
    let key = key.trim().replace('-', "_");
    match value.get(&key) {
        Some(value) => {
            println!("{key}: {value}");
            Ok(())
        }
        None => Err(OsError::Config(format!(
            "unknown voice config key `{key}`; run `vikram voice config list` to see keys"
        ))),
    }
}

/// Set one voice.json setting, validate it, and persist it.
pub fn voice_config_set(key: &str, value: &str) -> Result<()> {
    let config = vikram_voice::VoiceConfig::load()
        .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
    let mut json = serde_json::to_value(&config)
        .map_err(|e| OsError::Config(format!("serialize voice config: {e}")))?;
    let Some(map) = json.as_object_mut() else {
        return Err(OsError::Config("voice config is not a JSON object".into()));
    };
    let key = key.trim().replace('-', "_");
    if !map.contains_key(&key) {
        return Err(OsError::Config(format!(
            "unknown voice config key `{key}`; run `vikram voice config list` to see keys"
        )));
    }
    let parsed = match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => serde_json::Value::Bool(true),
        "off" | "false" | "no" => serde_json::Value::Bool(false),
        "null" | "none" | "" => serde_json::Value::Null,
        _ => serde_json::from_str::<serde_json::Value>(value)
            .unwrap_or_else(|_| serde_json::Value::String(value.to_owned())),
    };
    map.insert(key.clone(), parsed);
    let updated: vikram_voice::VoiceConfig = serde_json::from_value(json)
        .map_err(|e| OsError::Config(format!("voice config `{key}` value invalid: {e}")))?;
    updated
        .validate()
        .map_err(|e| OsError::Config(format!("voice config `{key}` rejected: {e}")))?;
    let path = updated
        .save()
        .map_err(|e| OsError::Config(format!("save voice config: {e}")))?;
    let saved = serde_json::to_value(&updated)
        .map_err(|e| OsError::Config(format!("serialize voice config: {e}")))?;
    println!(
        "voice config `{key}` = {} (saved {})",
        saved.get(&key).cloned().unwrap_or(serde_json::Value::Null),
        path.display()
    );
    Ok(())
}

fn is_tinyasr_model_name(name: &str) -> bool {
    name.trim().to_ascii_lowercase().starts_with("tinyasr")
}

fn validate_tinyasr_pull_name(name: &str) -> std::result::Result<(), String> {
    let trimmed = name.trim();
    if vikram_voice::TINYASR_PULL_SLUGS
        .split(',')
        .map(str::trim)
        .any(|valid| trimmed.eq_ignore_ascii_case(valid))
    {
        Ok(())
    } else {
        Err(format!(
            "unknown tinyasr model `{trimmed}`; valid: {} (or a wavo model like `whisper-base`)",
            vikram_voice::TINYASR_PULL_SLUGS
        ))
    }
}

fn tinyasr_missing_slugs(missing: &[&str]) -> Vec<&'static str> {
    missing
        .iter()
        .filter_map(|file| {
            vikram_voice::TINYASR_FILES
                .iter()
                .find(|spec| spec.file_name == *file)
                .map(|spec| spec.slug)
        })
        .collect()
}

fn format_tinyasr_model_listing(
    installed: &[(&str, PathBuf, u64)],
    missing_slugs: &[&str],
) -> Option<String> {
    if installed.is_empty() {
        return None;
    }
    let mut out = String::from("tinyasr models:");
    for (slug, path, bytes) in installed {
        out.push_str(&format!(
            "\n  {slug}  {:.1} MiB  {}",
            *bytes as f64 / 1_048_576.0,
            path.display()
        ));
    }
    if !missing_slugs.is_empty() {
        out.push_str(&format!(
            "\ntinyasr missing: {}; run `vikram voice model pull tinyasr`",
            missing_slugs.join(", ")
        ));
    }
    Some(out)
}

/// List installed TinyASR files and models downloaded in the optional wavo cache.
pub fn voice_model_list() -> Result<()> {
    let config = vikram_voice::VoiceConfig::load()
        .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
    let dir = config
        .models_dir
        .clone()
        .unwrap_or_else(vikram_voice::models_dir);
    let hub = vikram_voice::Hub::at(dir.clone());
    let downloaded = hub.downloaded();

    let installed = vikram_voice::tinyasr_installed(&config);
    let missing = tinyasr_missing_slugs(&vikram_voice::tinyasr_missing(&config));
    if let Some(section) = format_tinyasr_model_listing(&installed, &missing) {
        println!("{section}");
    }

    if downloaded.is_empty() {
        if installed.is_empty() {
            println!(
                "no voice models downloaded: TinyASR files are missing under {} and no wavo models were found under {}; run `vikram voice model pull tinyasr` (or pull an optional wavo model like `whisper-base`)",
                vikram_voice::tinyasr_dir(&config).display(),
                dir.display()
            );
        } else {
            println!(
                "no optional wavo voice models downloaded under {}",
                dir.display()
            );
        }
        return Ok(());
    }
    if !installed.is_empty() {
        println!();
    }
    for (info, path) in downloaded {
        println!(
            "{}  {:.1} MB  {}  {}",
            info.name,
            info.size as f64 / 1_048_576.0,
            info.languages,
            path.display()
        );
    }
    Ok(())
}

/// Download TinyASR models (`tinyasr` slugs) or an optional wavo hub ASR model (e.g.
/// `whisper-base` for multilingual/Hindi).
pub async fn voice_model_pull(name: &str) -> Result<()> {
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(OsError::Config(
            "specify a model name: tinyasr (all files), tinyasr-en, tinyasr-hi, or a wavo model like whisper-base".into(),
        ));
    }
    if is_tinyasr_model_name(&name) {
        validate_tinyasr_pull_name(&name).map_err(OsError::Config)?;
        println!("pulling tinyasr voice models `{name}` (existing files are kept)...");
        let pulled = tokio::task::spawn_blocking({
            let name = name.clone();
            move || {
                let mut last_label: Option<&'static str> = None;
                vikram_voice::pull_tinyasr_models(&name, |label, done, total| {
                    if done >= total && last_label != Some(label) {
                        last_label = Some(label);
                        println!("  {label} ready ({:.1} MiB)", total as f64 / 1_048_576.0);
                    }
                })
            }
        })
        .await
        .map_err(|e| OsError::Config(format!("voice model pull task failed: {e}")))?
        .map_err(|e| OsError::Config(format!("voice model pull failed: {e}")))?;
        println!("voice model `{name}` ready at {}", pulled.display());
        println!("use it with: vikram voice config set asr_engine tinyasr");
        println!(
            "for automatic English/Hindi detection: vikram voice config set asr_language none (or `en` / `hi` to force one language)"
        );
        return Ok(());
    }
    println!(
        "pulling optional wavo voice model `{name}` into the wavo cache (download may take a while)..."
    );
    let pulled = tokio::task::spawn_blocking({
        let name = name.clone();
        move || vikram_voice::pull_voice_model(&name)
    })
    .await
    .map_err(|e| OsError::Config(format!("voice model pull task failed: {e}")))?
    .map_err(|e| OsError::Config(format!("voice model pull failed: {e}")))?;
    println!("voice model `{name}` ready at {}", pulled.display());
    println!(
        "Wavo is optional; to use it: vikram voice config set asr_engine wavo; vikram voice config set cactus_enabled off; vikram voice config set asr_model {name}; vikram voice config set asr_language hi"
    );
    Ok(())
}

/// Record one utterance via `VoiceSession`, transcribe it, print the transcript,
/// and optionally run it as an autonomous turn when `run` is true.
pub async fn voice_listen(app: &VikramOsApp, max_ms: u64, run: bool) -> Result<()> {
    let transcript = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
        let mut config = vikram_voice::VoiceConfig::load()
            .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
        install_default_piper_voice(&mut config, "voice");
        install_default_tinyasr_voice(&config, "voice");
        config.max_record_ms = max_ms.max(1);
        let mut session = vikram_voice::VoiceSession::start(config)
            .map_err(|e| OsError::Config(format!("voice session error: {e}")))?;
        session
            .listen_once()
            .map_err(|e| OsError::Config(format!("voice listen error: {e}")))
    })
    .await
    .map_err(|e| OsError::Config(format!("voice listen task failed: {e}")))??;

    let Some(text) = transcript
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
    else {
        println!("(no speech detected)");
        return Ok(());
    };

    println!("{text}");
    if run {
        run_app_prompt(app, &text, None, false).await?;
    }
    Ok(())
}

/// Validate `vikram voice enroll` bounds without touching audio or models.
fn validate_voice_enroll(samples: usize, max_ms: u64) -> std::result::Result<(), String> {
    if !(1..=20).contains(&samples) {
        return Err(format!(
            "--samples must be between 1 and 20 (got {samples})"
        ));
    }
    if !(1_000..=60_000).contains(&max_ms) {
        return Err(format!(
            "--max-ms must be between 1000 and 60000 (got {max_ms})"
        ));
    }
    Ok(())
}

/// Record the owner's voice from the microphone and save a speaker-ID voiceprint.
pub async fn voice_enroll(
    samples: usize,
    max_ms: u64,
    output: Option<&Path>,
    force: bool,
) -> Result<()> {
    validate_voice_enroll(samples, max_ms).map_err(OsError::Config)?;
    let output = output.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || -> Result<()> {
        use std::io::Write as _;

        let mut config = vikram_voice::VoiceConfig::load()
            .map_err(|e| OsError::Config(format!("voice config error: {e}")))?;
        if let Some(path) = output {
            config.voice_id_enrollment = Some(path);
        }
        let enrollment_path = vikram_voice::voice_id::enrollment_path_for(&config);
        if enrollment_path.exists() && !force {
            return Err(OsError::Config(format!(
                "voiceprint already exists at {}; pass --force to replace it",
                enrollment_path.display()
            )));
        }

        println!("checking speaker model (downloading on first use if missing)...");
        let _ = std::io::stdout().flush();
        let model_path = vikram_voice::voice_id::ensure_model_for_config(&config)
            .map_err(|e| OsError::Config(format!("voice_id speaker model unavailable: {e}")))?;
        println!("speaker model ready at {}", model_path.display());

        config.enabled = true;
        config.no_speech_timeout_ms = 0;
        config.max_record_ms = max_ms;
        println!(
            "recording {samples} sample(s) of up to {max_ms} ms each; each take stops when you \
             finish speaking."
        );
        use vikram_voice::AudioSource as _;
        let mut source = vikram_voice::DeviceSource::new(&config);
        let mut clips: Vec<Vec<f32>> = Vec::with_capacity(samples);
        let mut attempts = 0usize;
        let max_attempts = samples.saturating_mul(3);
        while clips.len() < samples {
            let lines = &vikram_voice::voice_id::ENROLLMENT_LINES;
            let line = lines[clips.len() % lines.len()];
            println!(
                "\n[{}/{}] Read this line aloud:\n  \"{line}\"",
                clips.len() + 1,
                samples
            );
            let _ = std::io::stdout().flush();
            let pcm = source.record(max_ms).map_err(|e| {
                OsError::Config(format!(
                    "microphone capture failed: {e}; check the input device with `vikram voice status`"
                ))
            })?;
            attempts += 1;
            let clip = vikram_voice::voice_id::clip_from_pcm16(&pcm, config.sample_rate);
            let speech = vikram_voice::voice_id::speech_seconds(&clip);
            if speech < vikram_voice::voice_id::MIN_SPEECH_SECONDS {
                eprintln!(
                    "sample {} rejected: only {speech:.2}s of speech detected (need at least {:.2}s)",
                    clips.len() + 1,
                    vikram_voice::voice_id::MIN_SPEECH_SECONDS
                );
                if attempts >= max_attempts {
                    return Err(OsError::Config(format!(
                        "could not capture {samples} usable voice sample(s) after {attempts} attempts"
                    )));
                }
                continue;
            }
            clips.push(clip);
            println!(
                "sample {}/{} captured ({speech:.2}s of speech)",
                clips.len(),
                samples
            );
        }

        println!("building voiceprint from {samples} sample(s)...");
        let enrollment = vikram_voice::voice_id::enroll_owner(&clips, &config)
            .map_err(|e| OsError::Config(format!("voice enrollment failed: {e}")))?;
        println!(
            "enrolled: {} sample(s), {}-dimensional voiceprint saved to {}",
            enrollment.samples,
            enrollment.dim,
            enrollment_path.display()
        );
        if !config.voice_id_enabled {
            println!(
                "note: voice_id is off; enable it with `vikram voice config set voice_id_enabled on` \
                 to answer only the enrolled owner"
            );
        }
        Ok(())
    })
    .await
    .map_err(|e| OsError::Config(format!("voice enroll task failed: {e}")))?
}

/// Locate the `vikram-companion-ui` binary next to the current executable or on PATH.
fn find_companion_ui_bin(
    exe_dir: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    const BIN_NAME: &str = "vikram-companion-ui";
    if let Some(dir) = exe_dir {
        let candidate = dir.join(BIN_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_var) = path_var {
        return std::env::split_paths(path_var)
            .map(|dir| dir.join(BIN_NAME))
            .find(|candidate| candidate.is_file());
    }
    None
}

/// Resolve `vikram-companion-ui`, checking next to the current executable then
/// `PATH`. Falls back to the bare binary name so a missing binary surfaces a
/// clear spawn error.
fn companion_ui_bin() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from));
    let path_var = std::env::var_os("PATH");
    find_companion_ui_bin(exe_dir.as_deref(), path_var.as_deref())
        .unwrap_or_else(|| PathBuf::from("vikram-companion-ui"))
}

/// Extract a readable message from a `catch_unwind` panic payload.
fn voice_panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_owned()
    }
}

/// Run one blocking voice operation and turn a panic into a `VoiceError`
/// instead of tearing down the companion loop. The session stays owned by the
/// caller so it can be restored for the next utterance.
fn catch_voice_panic(
    what: &str,
    session: &mut vikram_voice::VoiceSession,
    run: impl FnOnce(
        &mut vikram_voice::VoiceSession,
    ) -> std::result::Result<(), vikram_voice::VoiceError>,
) -> std::result::Result<(), vikram_voice::VoiceError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(session))) {
        Ok(result) => result,
        Err(payload) => Err(vikram_voice::VoiceError::Helper(format!(
            "{what} panicked: {}",
            voice_panic_message(payload)
        ))),
    }
}

/// Speak one chunk via `VoiceSession::speak` on a blocking thread, returning ownership
/// of the session so it can be reused for subsequent turns.
///
/// Wires `DuplexController::start_speaking()` cancellation into `VoiceSession`, updates
/// `AnnouncementWindow::set_audio_playing`, and streams live TTS `voice_level` updates
/// onto `app.bus` while audio is playing.
async fn speak_companion_chunk(
    app: &VikramOsApp,
    mut session: vikram_voice::VoiceSession,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    loop_cancel: &vikram_voice::CancelToken,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    session_id: &str,
    chunk: String,
) -> (
    Option<vikram_voice::VoiceSession>,
    std::result::Result<(), vikram_voice::VoiceError>,
    Vec<i16>,
) {
    if app
        .gateway_state
        .voice_muted
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return (
            Some(session),
            Err(vikram_voice::VoiceError::Cancelled),
            Vec::new(),
        );
    }
    let tts_cancel = {
        let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
        guard.start_speaking()
    };
    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_audio_playing(true);
    }
    let chunk_cancel = tts_cancel.clone();
    session.set_cancel_token(tts_cancel);
    if loop_cancel.is_cancelled() {
        session.cancel();
    }

    let speak_handle = tokio::task::spawn_blocking(move || {
        let res = catch_voice_panic("companion voice speak", &mut session, |session| {
            session.speak(&chunk)
        });
        (session, res)
    });
    tokio::pin!(speak_handle);

    let mut level_tick = tokio::time::interval(Duration::from_millis(45));
    level_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let (mut returned_session, res) = loop {
        tokio::select! {
            joined = &mut speak_handle => {
                match joined {
                    Ok((session, res)) => break (Some(session), res),
                    Err(err) => {
                        eprintln!("companion voice speak task failed: {err}");
                        break (
                            None,
                            Err(vikram_voice::VoiceError::Helper(format!(
                                "companion voice speak task failed: {err}"
                            ))),
                        );
                    }
                }
            }
            _ = level_tick.tick() => {
                let muted = app
                    .gateway_state
                    .voice_muted
                    .load(std::sync::atomic::Ordering::Relaxed);
                if loop_cancel.is_cancelled() || muted {
                    chunk_cancel.cancel();
                    returned_cancel_helper(&duplex);
                }
                let lvl = f32::from_bits(output_level.load(std::sync::atomic::Ordering::Relaxed));
                crate::app::publish_voice_level(&app.bus, session_id, lvl);
            }
        }
    };

    crate::app::publish_voice_level(&app.bus, session_id, 0.0);
    if let Some(session) = returned_session.as_mut() {
        session.set_cancel_token(loop_cancel.clone());
    }
    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_audio_playing(false);
    }
    (returned_session, res, Vec::new())
}

/// Sends speakable sentences to a live streaming speaker worker.
///
/// `finish` sends the `None` end-marker and drops the sender in one step so the worker's
/// blocking `recv` unblocks even when it is cancelled or barged-in on.
struct StreamingChunkSender {
    sender: Option<std::sync::mpsc::Sender<Option<String>>>,
}

impl StreamingChunkSender {
    fn new(sender: std::sync::mpsc::Sender<Option<String>>) -> Self {
        Self {
            sender: Some(sender),
        }
    }

    fn send_chunk(&mut self, chunk: String) -> bool {
        let Some(sender) = self.sender.as_ref() else {
            return false;
        };
        if sender.send(Some(chunk)).is_ok() {
            true
        } else {
            self.sender = None;
            false
        }
    }

    fn finish(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(None);
        }
    }
}

type StreamingSpeakHandle = Pin<
    Box<
        tokio::task::JoinHandle<(
            vikram_voice::VoiceSession,
            std::result::Result<(), vikram_voice::VoiceError>,
        )>,
    >,
>;

/// One lookahead streaming TTS worker: sentence N+1 is synthesized while sentence N plays.
struct StreamingSpeaker {
    input: StreamingChunkSender,
    tts_cancel: vikram_voice::CancelToken,
    handle: Option<StreamingSpeakHandle>,
}

impl StreamingSpeaker {
    fn has_handle(&self) -> bool {
        self.handle.is_some()
    }

    fn send_chunk(&mut self, chunk: String) -> bool {
        self.input.send_chunk(chunk)
    }

    fn finish_input(&mut self) {
        self.input.finish();
    }

    fn cancel(&mut self) {
        self.tts_cancel.cancel();
        self.input.finish();
    }

    async fn join(
        &mut self,
    ) -> std::result::Result<
        (
            vikram_voice::VoiceSession,
            std::result::Result<(), vikram_voice::VoiceError>,
        ),
        tokio::task::JoinError,
    > {
        let handle = self.handle.as_mut().expect("streaming speaker handle");
        handle.as_mut().await
    }
}

fn restore_streaming_session(
    app: &VikramOsApp,
    loop_cancel: &vikram_voice::CancelToken,
    session_id: &str,
    mut session: vikram_voice::VoiceSession,
) -> vikram_voice::VoiceSession {
    crate::app::publish_voice_level(&app.bus, session_id, 0.0);
    session.set_cancel_token(loop_cancel.clone());
    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_audio_playing(false);
    }
    session
}

async fn finish_streaming_speaker(
    app: &VikramOsApp,
    loop_cancel: &vikram_voice::CancelToken,
    session_id: &str,
    mut speaker: StreamingSpeaker,
) -> Option<(
    vikram_voice::VoiceSession,
    std::result::Result<(), vikram_voice::VoiceError>,
)> {
    speaker.finish_input();
    let handle = speaker.handle.take().expect("streaming speaker handle");
    match handle.await {
        Ok((session, res)) => {
            let session = restore_streaming_session(app, loop_cancel, session_id, session);
            Some((session, res))
        }
        Err(err) => {
            eprintln!("companion voice streaming task failed: {err}");
            None
        }
    }
}

fn start_streaming_speaker(
    app: &VikramOsApp,
    session_slot: &mut Option<vikram_voice::VoiceSession>,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    loop_cancel: &vikram_voice::CancelToken,
) -> Option<StreamingSpeaker> {
    if app
        .gateway_state
        .voice_muted
        .load(std::sync::atomic::Ordering::Relaxed)
        || loop_cancel.is_cancelled()
    {
        return None;
    }
    let mut session = session_slot.take()?;
    let tts_cancel = {
        let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
        guard.start_speaking()
    };
    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_audio_playing(true);
    }
    session.set_cancel_token(tts_cancel.clone());
    if loop_cancel.is_cancelled() {
        tts_cancel.cancel();
    }
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let handle = tokio::task::spawn_blocking(move || {
        let res = catch_voice_panic("companion voice streaming", &mut session, |session| {
            session.speak_live_streaming(move || rx.recv().ok().flatten())
        });
        (session, res)
    });
    Some(StreamingSpeaker {
        input: StreamingChunkSender::new(tx),
        tts_cancel,
        handle: Some(Box::pin(handle)),
    })
}

#[allow(clippy::too_many_arguments)]
fn feed_companion_sentence(
    app: &VikramOsApp,
    session_slot: &mut Option<vikram_voice::VoiceSession>,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    loop_cancel: &vikram_voice::CancelToken,
    active_stream: &mut Option<StreamingSpeaker>,
    spoken_reply: &mut String,
    sentence: String,
) {
    if active_stream.is_none() {
        *active_stream = start_streaming_speaker(app, session_slot, duplex, loop_cancel);
    }
    let Some(speaker) = active_stream.as_mut() else {
        return;
    };
    if speaker.send_chunk(sentence.clone()) {
        append_spoken_chunk(spoken_reply, &sentence);
    }
}

fn push_companion_text(
    reply_stream: &mut vikram_voice::ReplyStream,
    splitter: &mut vikram_voice::SpeechSplitter,
    text: &str,
) -> Vec<String> {
    let mut sentences = Vec::new();
    for item in reply_stream.push(text) {
        if let vikram_voice::ReplyChunk::Text(visible) = item {
            sentences.extend(splitter.push(&visible));
        }
    }
    sentences
}

fn flush_companion_text(
    reply_stream: &mut vikram_voice::ReplyStream,
    splitter: &mut vikram_voice::SpeechSplitter,
) -> Vec<String> {
    let mut sentences = Vec::new();
    for item in reply_stream.flush() {
        if let vikram_voice::ReplyChunk::Text(visible) = item {
            sentences.extend(splitter.push(&visible));
        }
    }
    sentences.extend(splitter.flush());
    sentences
}

fn warn_companion_tts_error(err: &vikram_voice::VoiceError, tts_warned: &mut bool) {
    if !matches!(err, vikram_voice::VoiceError::Cancelled)
        && !is_benign_tts_skip(err)
        && !*tts_warned
    {
        eprintln!("voice tts warning: {err}; run `vikram voice status` for details");
        *tts_warned = true;
    }
}

fn begin_companion_barge(
    app: &VikramOsApp,
    turn_session_id: &str,
    turn_cancel: &CancellationToken,
    reply_stream: &mut vikram_voice::ReplyStream,
    splitter: &mut vikram_voice::SpeechSplitter,
    active_stream: &mut Option<StreamingSpeaker>,
) {
    turn_cancel.cancel();
    *reply_stream = vikram_voice::ReplyStream::new();
    *splitter = vikram_voice::SpeechSplitter::new();
    if let Some(speaker) = active_stream.as_mut() {
        speaker.cancel();
    }
    app.bus.publish_ephemeral(
        turn_session_id,
        serde_json::json!({
            "kind": "voice",
            "type": "state",
            "state": "interrupted",
        }),
    );
}

async fn spawn_turn_barge_monitor(
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    render_reference: &std::sync::Arc<std::sync::Mutex<vikram_voice::RenderReference>>,
    turn_cancel: CancellationToken,
    notify: std::sync::Arc<tokio::sync::Notify>,
    fired: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Option<(vikram_voice::BargeMonitor, vikram_voice::CancelToken)> {
    let mut cfg = vikram_voice::VoiceConfig::load().unwrap_or_default();
    cfg.apply_companion_defaults();
    if !cfg.barge_in {
        return None;
    }
    let monitor_cancel = vikram_voice::CancelToken::new();
    let cfg_thread = cfg.clone();
    let duplex_thread = std::sync::Arc::clone(duplex);
    let output_thread = std::sync::Arc::clone(output_level);
    let render_thread = std::sync::Arc::clone(render_reference);
    let cancel_thread = monitor_cancel.clone();
    match tokio::task::spawn_blocking(move || {
        vikram_voice::BargeMonitor::start_with_aec(
            &cfg_thread,
            cancel_thread,
            duplex_thread,
            output_thread,
            render_thread,
            vikram_voice::AecConfig::default(),
            move || {
                fired.store(true, std::sync::atomic::Ordering::Relaxed);
                turn_cancel.cancel();
                notify.notify_one();
            },
        )
    })
    .await
    {
        Ok(Ok(monitor)) => Some((monitor, monitor_cancel)),
        Ok(Err(err)) => {
            static BARGE_WARN_ONCE: std::sync::Once = std::sync::Once::new();
            BARGE_WARN_ONCE.call_once(|| {
                eprintln!(
                    "companion barge-in monitor unavailable ({err}); continuing without interruption detection"
                );
            });
            None
        }
        Err(err) => {
            eprintln!("companion barge-in monitor task failed ({err})");
            None
        }
    }
}

fn returned_cancel_helper(
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
) {
    let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
    guard.start_listening();
}

/// Listen for one audio take via `VoiceSession::listen_live_tapped`, feeding mic RMS
/// frames into `NoiseEscapeVad` and `DuplexController::on_mic_rms`, updating
/// `AnnouncementWindow::set_user_speaking`, and emitting throttled `voice_level`
/// events onto `app.bus`.
async fn listen_companion_segment(
    app: &VikramOsApp,
    mut session: vikram_voice::VoiceSession,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    vad: &std::sync::Arc<std::sync::Mutex<vikram_voice::NoiseEscapeVad>>,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    session_id: &str,
    prefix: Vec<i16>,
    acoustic: Option<std::sync::Arc<std::sync::Mutex<Option<vikram_voice::wake::AcousticWakeTap>>>>,
    acoustic_hits: std::sync::Arc<std::sync::Mutex<Vec<vikram_voice::wake::BurstWake>>>,
) -> std::result::Result<
    (
        vikram_voice::VoiceSession,
        std::result::Result<Option<String>, vikram_voice::VoiceError>,
    ),
    tokio::task::JoinError,
> {
    let bus = app.bus.clone();
    let sid = session_id.to_owned();
    let duplex = std::sync::Arc::clone(duplex);
    let vad = std::sync::Arc::clone(vad);
    let output_level = std::sync::Arc::clone(output_level);
    let announcement_window = std::sync::Arc::clone(&app.announcement_window);
    let loop_cancel = session.cancel_token();
    let listen_cancel = vikram_voice::CancelToken::new();
    if loop_cancel.is_cancelled()
        || app
            .gateway_state
            .voice_muted
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        listen_cancel.cancel();
    }
    session.set_cancel_token(listen_cancel.clone());

    let listen_handle = tokio::task::spawn_blocking(move || {
        let mut last_frame_at: Option<std::time::Instant> = None;
        let mut last_level_emit: Option<std::time::Instant> = None;
        let mut last_partial = String::new();
        let mut decode_error_logged = false;
        let speech_open_rms = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let res = session.listen_live_tapped_with_prefix_and_chunks(
            &prefix,
            |partial| {
                let partial = partial.trim();
                if partial.is_empty() || partial == last_partial {
                    return;
                }
                last_partial.clear();
                last_partial.push_str(partial);
                bus.publish_ephemeral(
                    &sid,
                    serde_json::json!({
                        "kind": "voice",
                        "type": "partial",
                        "text": partial,
                    }),
                );
            },
            |rms| {
                let now = std::time::Instant::now();
                let frame_ms = last_frame_at
                    .map(|prev| now.duration_since(prev).as_millis().clamp(1, 200) as u64)
                    .unwrap_or(20);
                last_frame_at = Some(now);

                let vad_event = {
                    let mut guard = vad.lock().unwrap_or_else(|e| e.into_inner());
                    guard.feed_rms(rms, frame_ms)
                };
                match vad_event {
                    vikram_voice::NoiseEscapeEvent::SpeechStart
                    | vikram_voice::NoiseEscapeEvent::Speaking => {
                        let mut win = announcement_window
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        win.set_user_speaking(true);
                        drop(win);
                        if !speech_open_rms.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            bus.publish_ephemeral(
                                &sid,
                                serde_json::json!({
                                    "kind": "voice",
                                    "type": "state",
                                    "state": "listening",
                                }),
                            );
                        }
                    }
                    vikram_voice::NoiseEscapeEvent::SpeechEnd { .. }
                    | vikram_voice::NoiseEscapeEvent::Silence => {
                        let mut win = announcement_window
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        win.set_user_speaking(false);
                        drop(win);
                        speech_open_rms.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                }

                {
                    let out_rms =
                        f32::from_bits(output_level.load(std::sync::atomic::Ordering::Relaxed));
                    let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = guard.on_mic_rms_with_output(rms, out_rms, now);
                }

                let should_emit = last_level_emit
                    .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(45));
                if should_emit {
                    last_level_emit = Some(now);
                    crate::app::publish_voice_level(&bus, &sid, rms);
                }
            },
            |chunk| {
                let Some(shared) = acoustic.as_ref() else {
                    return;
                };
                let echoing =
                    f32::from_bits(output_level.load(std::sync::atomic::Ordering::Relaxed)) > 0.01;
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                let Some(tap) = guard.as_mut() else {
                    return;
                };
                let hit = tap.feed_pcm16(chunk, echoing);
                if let Some(err) = tap.take_error()
                    && !decode_error_logged
                {
                    decode_error_logged = true;
                    eprintln!("acoustic wake decode failed: {err}");
                }
                if let Some(hit) = hit {
                    acoustic_hits
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(hit);
                }
            },
        );
        (session, res)
    });
    tokio::pin!(listen_handle);

    let mut mute_tick = tokio::time::interval(Duration::from_millis(50));
    mute_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result = loop {
        tokio::select! {
            joined = &mut listen_handle => {
                break joined.map(|(mut returned_session, res)| {
                    returned_session.set_cancel_token(loop_cancel.clone());
                    (returned_session, res)
                });
            }
            _ = mute_tick.tick() => {
                if loop_cancel.is_cancelled()
                    || app
                        .gateway_state
                        .voice_muted
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    listen_cancel.cancel();
                }
            }
        }
    };

    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_user_speaking(false);
    }
    crate::app::publish_voice_level(&app.bus, session_id, 0.0);
    result
}

/// Dispatch one completed user utterance through `VikramOsApp`, streaming `TextDelta`
/// events through `TtsChunker` and `DuplexController` into `VoiceSession::speak`.
fn utterance_wants_screen(utterance: &str) -> bool {
    let lower = utterance.to_ascii_lowercase();
    [
        "screen",
        "look at",
        "see my",
        "what is this",
        "what's this",
        "on my",
        "window",
        "where do i",
        "click",
        "button",
        "page",
        "error on",
        "show me",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

async fn capture_companion_screen(app: &VikramOsApp) -> Option<vikram_kernel::ImageAttachment> {
    use base64::Engine as _;
    let ctrl = vikram_tools::ComputerController::new(Some(app.bus.clone()));
    let cancel = tokio_util::sync::CancellationToken::new();
    let png = ctrl.capture_desktop_png(&cancel).await.ok()?;
    Some(vikram_kernel::ImageAttachment {
        media_type: "image/png".to_owned(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(&png),
        label: Some("desktop_screen".to_owned()),
    })
}

/// Result of one companion turn: what was actually sent to TTS (for echo suppression)
/// and a failure string, if the turn did not complete normally.
struct CompanionTurnReply {
    spoken: String,
    failure: Option<String>,
    interrupted_audio: Vec<i16>,
}

/// Layout-only/empty replies are normal when the model emits only a visual `draw`
/// or formatting; skipping them is not a voice configuration problem.
fn is_benign_tts_skip(err: &vikram_voice::VoiceError) -> bool {
    match err {
        vikram_voice::VoiceError::Config(message) => {
            message.contains("nothing but layout in it") || message.contains("empty reply")
        }
        _ => false,
    }
}

fn is_network_failure(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("no internet access")
        || lower.contains("http transport error")
        || lower.contains("connection timed out")
        || lower.contains("could not connect")
        || lower.contains("http 500")
        || lower.contains("http 502")
        || lower.contains("http 503")
        || lower.contains("http 504")
        || lower.contains("http 429")
        || lower.contains("service unavailable")
        || lower.contains("temporarily unavailable")
        || lower.contains("overloaded")
        || lower.contains("rate limit")
        || lower.contains("resource_exhausted")
        || lower.contains("content safety screening")
}

enum WakeMatch {
    None,
    Bare,
    Addressed(String),
}

fn split_wake_word(text: &str, wake: &str) -> WakeMatch {
    // `vikram_voice::wake::match_wake_phrase` is the shared fuzzy matcher: exact whole-word
    // matches still score 1.0, while the variants small acoustic models produce ("vikramm",
    // "vikrum", "vi kram") still wake the companion. A longer word such as "vikramesh" does not
    // match, and the phrase must be at the start (after an optional hey/hi/hello/ok/okay).
    match vikram_voice::wake::match_wake_phrase(text, wake) {
        Some(hit) if hit.rest.is_empty() => WakeMatch::Bare,
        Some(hit) => WakeMatch::Addressed(hit.rest),
        None => WakeMatch::None,
    }
}

/// Gate a captured take with the configured speaker verifier. Returns true when the take may
/// proceed: voice ID off, the owner's voice, or a fail-open outcome (missing model, no
/// enrollment, short speech, or a broken model) all let the utterance through.
async fn verify_voice_owner_or_reject(
    voice_id: &mut Option<vikram_voice::voice_id::VoiceIdentifier>,
    config: &vikram_voice::VoiceConfig,
    pcm: &[i16],
    sample_rate: u16,
) -> bool {
    let Some(verifier) = voice_id.take() else {
        return true;
    };
    let audio = vikram_voice::voice_id::clip_from_pcm16(pcm, sample_rate);
    let checked = tokio::task::spawn_blocking(move || {
        let mut verifier = verifier;
        let outcome = verifier.verify(&audio);
        (verifier, outcome)
    })
    .await;
    match checked {
        Ok((returned, outcome)) => {
            *voice_id = Some(returned);
            if outcome.accepted() {
                true
            } else {
                eprintln!("ignored: {}", outcome.reason());
                false
            }
        }
        Err(err) => {
            eprintln!("voice_id check failed ({err}); letting the utterance through");
            *voice_id = Some(vikram_voice::voice_id::VoiceIdentifier::new(config));
            true
        }
    }
}

/// Turn an acoustic wake burst into pending input when the main transcript had nothing usable.
/// A bare wake word arms the gate for the next utterance; a burst carrying the command seeds
/// `pending_utterance` and consumes the arm at endpoint evaluation.
fn apply_acoustic_wake(
    hits: Vec<vikram_voice::wake::BurstWake>,
    wake_enabled: bool,
    pending_utterance: &mut String,
    wake_armed: &mut bool,
    speech_ms: &mut u64,
    silence_ms: &mut u64,
    eot: &vikram_voice::EotPredictor,
) -> bool {
    if !wake_enabled {
        return false;
    }
    let Some(hit) = hits.into_iter().last() else {
        return false;
    };
    let rest = hit.hit.rest.trim().to_owned();
    if rest.is_empty() {
        *wake_armed = true;
        return true;
    }
    if !pending_utterance.is_empty() {
        pending_utterance.push(' ');
    }
    pending_utterance.push_str(&rest);
    *wake_armed = true;
    *speech_ms = (*speech_ms).saturating_add(eot.config().min_speech_ms);
    *silence_ms = eot.config().normal_silence_ms;
    true
}

fn append_spoken_chunk(spoken: &mut String, chunk: &str) {
    let piece = chunk.trim();
    if piece.is_empty() {
        return;
    }
    if !spoken.is_empty() {
        spoken.push(' ');
    }
    spoken.push_str(piece);
}

async fn speak_companion_notice(
    app: &VikramOsApp,
    session_slot: &mut Option<vikram_voice::VoiceSession>,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    loop_cancel: &vikram_voice::CancelToken,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    session_id: &str,
    text: &str,
) -> String {
    let Some(session) = session_slot.take() else {
        return String::new();
    };
    let (returned_session, res, _preroll) = speak_companion_chunk(
        app,
        session,
        duplex,
        loop_cancel,
        output_level,
        session_id,
        text.to_owned(),
    )
    .await;
    if let Some(returned_session) = returned_session {
        *session_slot = Some(returned_session);
    }
    match res {
        Ok(()) => text.to_owned(),
        Err(err) => {
            if !matches!(err, vikram_voice::VoiceError::Cancelled) && !is_benign_tts_skip(&err) {
                eprintln!("voice tts warning: {err}; run `vikram voice status` for details");
            }
            String::new()
        }
    }
}

/// True when the tail of an AEC-cleaned pre-roll (last ~800 ms) contains sustained voiced
/// energy — typically the user starting to speak as playback/handoff ends.
fn preroll_tail_has_speech(audio: &[i16]) -> bool {
    let sample_rate = vikram_voice::VoiceConfig::load()
        .map(|config| config.sample_rate.max(1))
        .unwrap_or(16_000) as usize;
    let window = (sample_rate / 20).max(1); // 50 ms
    let tail_len = (sample_rate * 800 / 1_000).min(audio.len());
    let tail = &audio[audio.len().saturating_sub(tail_len)..];
    let mut voiced = 0usize;
    for chunk in tail.chunks(window) {
        if vikram_voice::chunk_rms(chunk) >= 0.03 {
            voiced += 1;
        } else {
            voiced = 0;
        }
        if voiced >= 4 {
            return true;
        }
    }
    false
}

/// Speak a notice/announcement with the same AEC barge monitor + pre-roll as a turn,
/// so startup greetings and reminders are interruptible while the mic stays monitored.
async fn speak_companion_notice_watched(
    app: &VikramOsApp,
    session_slot: &mut Option<vikram_voice::VoiceSession>,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    loop_cancel: &vikram_voice::CancelToken,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    render_reference: &std::sync::Arc<std::sync::Mutex<vikram_voice::RenderReference>>,
    session_id: &str,
    text: &str,
) -> (String, Vec<i16>, bool) {
    let turn_cancel = CancellationToken::new();
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
        guard.start_thinking();
    }
    let mut monitor = spawn_turn_barge_monitor(
        duplex,
        output_level,
        render_reference,
        turn_cancel.clone(),
        notify,
        std::sync::Arc::clone(&fired),
    )
    .await;
    let mut preroll = Vec::new();
    if fired.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some((mut mon, cancel)) = monitor.take() {
            cancel.cancel();
            preroll = mon.take_pre_roll();
            let _ = tokio::task::spawn_blocking(move || mon.stop()).await;
        }
        return (String::new(), preroll, true);
    }
    let spoken = speak_companion_notice(
        app,
        session_slot,
        duplex,
        loop_cancel,
        output_level,
        session_id,
        text,
    )
    .await;
    if let Some((mut mon, cancel)) = monitor.take() {
        cancel.cancel();
        let audio = mon.take_pre_roll();
        if !audio.is_empty()
            && (fired.load(std::sync::atomic::Ordering::Relaxed) || preroll_tail_has_speech(&audio))
        {
            preroll = audio;
        }
        let _ = tokio::task::spawn_blocking(move || mon.stop()).await;
    }
    let interrupted = fired.load(std::sync::atomic::Ordering::Relaxed);
    (
        if interrupted { String::new() } else { spoken },
        preroll,
        interrupted,
    )
}

fn companion_question_prompt(question: &str, choices: &[String]) -> String {
    let mut prompt = question.trim().to_owned();
    let choices: Vec<&str> = choices
        .iter()
        .map(|choice| choice.trim())
        .filter(|choice| !choice.is_empty())
        .collect();
    if choices.is_empty() {
        return prompt;
    }
    if !prompt.is_empty() && !prompt.ends_with(['?', '.', '!']) {
        prompt.push('.');
    }
    if !prompt.is_empty() {
        prompt.push(' ');
    }
    prompt.push_str("Choices: ");
    prompt.push_str(&choices.join(", or "));
    prompt.push('.');
    prompt
}

/// Listen for a spoken answer to a pending `ask.user` prompt until a complete utterance,
/// the companion UI answering first, cancellation, or `deadline`. Returns the answer text, or
/// `None` when the pending question disappeared or listening could not continue.
async fn listen_for_question_answer(
    app: &VikramOsApp,
    session_slot: &mut Option<vikram_voice::VoiceSession>,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    vad: &std::sync::Arc<std::sync::Mutex<vikram_voice::NoiseEscapeVad>>,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    session_id: &str,
    request_id: &str,
    echo_context: &str,
    deadline: std::time::Instant,
) -> Option<String> {
    let eot = vikram_voice::EotPredictor::default();
    let mut pending_utterance = String::new();
    let mut speech_ms: u64 = 0;
    let mut silence_ms: u64 = 0;
    {
        let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
        guard.start_listening();
    }

    while std::time::Instant::now() < deadline {
        if !app.pending_questions.is_pending(request_id) {
            return None;
        }
        let active_session = session_slot.take()?;
        let listen_out = listen_companion_segment(
            app,
            active_session,
            duplex,
            vad,
            output_level,
            session_id,
            Vec::new(),
            None,
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        )
        .await;
        let (returned_session, listen_res) = match listen_out {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("voice listen task failed: {err}");
                return None;
            }
        };
        *session_slot = Some(returned_session);
        if !app.pending_questions.is_pending(request_id) {
            return None;
        }

        let filtering = |text: &str| {
            vikram_voice::is_stt_silence_hallucination(text)
                || (!echo_context.is_empty()
                    && vikram_voice::is_tts_echo_default(text, echo_context))
        };

        match listen_res {
            Ok(Some(segment)) => {
                let trimmed = segment.trim();
                if !trimmed.is_empty() {
                    if filtering(trimmed) {
                        if !pending_utterance.is_empty() {
                            silence_ms =
                                silence_ms.saturating_add(eot.config().max_hold_silence_ms);
                        }
                        continue;
                    }
                    if !pending_utterance.is_empty() {
                        pending_utterance.push(' ');
                    }
                    pending_utterance.push_str(trimmed);
                    speech_ms = speech_ms.saturating_add(
                        (trimmed.split_whitespace().count() as u64 * 300)
                            .max(eot.config().min_speech_ms),
                    );
                    // The capture ended after its silence window, so treat the take as a normal
                    // endpoint candidate. A trailing "and", "um", comma or ellipsis makes
                    // EotPredictor hold and keep listening so the next segment merges into the
                    // same request; a complete thought endpoints immediately.
                    silence_ms = eot.config().normal_silence_ms;
                } else if !pending_utterance.is_empty() {
                    silence_ms = silence_ms.saturating_add(eot.config().max_hold_silence_ms);
                } else {
                    continue;
                }
            }
            Ok(None) => {
                if !pending_utterance.is_empty() {
                    silence_ms = silence_ms.saturating_add(eot.config().max_hold_silence_ms);
                } else {
                    continue;
                }
            }
            Err(vikram_voice::VoiceError::Cancelled) => return None,
            Err(err) => {
                eprintln!("voice listen paused ({err}); run `vikram voice status` for details");
                return None;
            }
        }

        match eot.evaluate(&pending_utterance, speech_ms, silence_ms) {
            vikram_voice::EotVerdict::Hold => continue,
            vikram_voice::EotVerdict::EndpointReady
            | vikram_voice::EotVerdict::FastEndpointReady => {
                let utterance = std::mem::take(&mut pending_utterance);
                speech_ms = 0;
                silence_ms = 0;
                if filtering(&utterance) {
                    continue;
                }
                return Some(utterance);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_companion_utterance(
    app: &VikramOsApp,
    session_slot: &mut Option<vikram_voice::VoiceSession>,
    duplex: &std::sync::Arc<std::sync::Mutex<vikram_voice::DuplexController>>,
    vad: &std::sync::Arc<std::sync::Mutex<vikram_voice::NoiseEscapeVad>>,
    loop_cancel: &vikram_voice::CancelToken,
    output_level: &std::sync::Arc<std::sync::atomic::AtomicU32>,
    render_reference: &std::sync::Arc<std::sync::Mutex<vikram_voice::RenderReference>>,
    turn_session_id: &str,
    utterance: &str,
    live_on: bool,
    live_ending: bool,
) -> CompanionTurnReply {
    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_turn_pending(true);
    }
    let mut bus_rx = app.bus.subscribe();
    let turn_session_id = turn_session_id.to_owned();
    let mut reply_stream = vikram_voice::ReplyStream::new();
    let mut splitter = vikram_voice::SpeechSplitter::new();
    let mut tts_warned = false;
    let mut spoken_reply = String::new();

    if !app
        .gateway_state
        .voice_muted
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        vikram_voice::play_chime(vikram_voice::SfxKind::Listen, 0.18);
    }
    let live_ctx = crate::companion_live::live_line(live_on, live_ending);
    let mut effective_prompt = if live_ctx.is_empty() {
        utterance.to_owned()
    } else {
        format!("{live_ctx}\n{utterance}")
    };

    let mut attached_images = Vec::new();
    if utterance_wants_screen(utterance)
        && let Some(shot) = capture_companion_screen(app).await
    {
        effective_prompt = format!(
            "[Desktop Companion: the screenshot is attached directly below. Answer directly from the attached image without calling see_photo or fs.list on the workspace unless asked about files.]\n{effective_prompt}"
        );
        attached_images.push(shot);
    }

    let turn_cancel = CancellationToken::new();
    let own_prompt = effective_prompt.clone();
    let mut seen_own_prompt = false;
    {
        let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
        guard.start_thinking();
    }
    let barge_notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let barge_fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut turn_barge_monitor = spawn_turn_barge_monitor(
        duplex,
        output_level,
        render_reference,
        turn_cancel.clone(),
        std::sync::Arc::clone(&barge_notify),
        std::sync::Arc::clone(&barge_fired),
    )
    .await;
    let prompt_fut = run_app_companion_prompt(
        app,
        RunOptions {
            prompt: &effective_prompt,
            images: &attached_images,
            max_steps: None,
            session_id: turn_session_id.clone(),
            output_format: RunOutputFormat::Text,
            verify_runner: None,
            cancel: Some(turn_cancel.clone()),
        },
    );
    tokio::pin!(prompt_fut);

    let mut active_stream: Option<StreamingSpeaker> = None;
    let mut level_tick = tokio::time::interval(Duration::from_millis(45));
    level_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prompt_done = false;
    let mut prompt_result: Option<Result<RunResult>> = None;
    let mut barged = false;
    let mut barge_started_at: Option<std::time::Instant> = None;
    let mut turn_preroll: Vec<i16> = Vec::new();

    while !prompt_done {
        if !barged && barge_fired.load(std::sync::atomic::Ordering::Relaxed) {
            barged = true;
            barge_started_at = Some(std::time::Instant::now());
            begin_companion_barge(
                app,
                &turn_session_id,
                &turn_cancel,
                &mut reply_stream,
                &mut splitter,
                &mut active_stream,
            );
        }
        if barged && barge_started_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(400)) {
            break;
        }
        let has_stream = active_stream
            .as_ref()
            .is_some_and(StreamingSpeaker::has_handle);

        tokio::select! {
            _ = barge_notify.notified(), if !barged => {
                if barge_fired.load(std::sync::atomic::Ordering::Relaxed) {
                    barged = true;
                    barge_started_at = Some(std::time::Instant::now());
                    begin_companion_barge(
                        app,
                        &turn_session_id,
                        &turn_cancel,
                        &mut reply_stream,
                        &mut splitter,
                        &mut active_stream,
                    );
                }
            }
            _ = async {
                let at = barge_started_at.unwrap_or_else(std::time::Instant::now);
                tokio::time::sleep_until(tokio::time::Instant::from_std(
                    at + Duration::from_millis(400),
                ))
                .await;
            }, if barged => {
                break;
            }
            res = &mut prompt_fut => {
                prompt_result = Some(res);
                prompt_done = true;
            }
            recv = bus_rx.recv() => {
                if let Ok(event) = recv
                    && event_belongs_to_own_turn(
                        &event,
                        &turn_session_id,
                        &own_prompt,
                        &mut seen_own_prompt,
                    )
                {
                    match &event.msg {
                        EventMsg::TextDelta { text }
                            if !barged
                                && !barge_fired.load(std::sync::atomic::Ordering::Relaxed) =>
                        {
                            for sentence in push_companion_text(&mut reply_stream, &mut splitter, text) {
                                feed_companion_sentence(
                                    app,
                                    session_slot,
                                    duplex,
                                    loop_cancel,
                                    &mut active_stream,
                                    &mut spoken_reply,
                                    sentence,
                                );
                            }
                        }
                        EventMsg::AskUserRequested {
                            request_id,
                            question,
                            choices,
                        } if app.pending_questions.is_pending(request_id) => {
                            let deadline =
                                std::time::Instant::now() + Duration::from_secs(280);
                            if let Some(mut speaker) = active_stream.take() {
                                speaker.cancel();
                                if let Some((returned_session, res)) =
                                    finish_streaming_speaker(
                                        app,
                                        loop_cancel,
                                        &turn_session_id,
                                        speaker,
                                    )
                                    .await
                                {
                                    *session_slot = Some(returned_session);
                                    if let Err(err) = res {
                                        warn_companion_tts_error(&err, &mut tts_warned);
                                    }
                                }
                            }
                            reply_stream = vikram_voice::ReplyStream::new();
                            splitter = vikram_voice::SpeechSplitter::new();
                            if let Some((mut monitor, monitor_cancel)) = turn_barge_monitor.take() {
                                monitor_cancel.cancel();
                                let _ = tokio::task::spawn_blocking(move || monitor.stop()).await;
                            }

                            let prompt = companion_question_prompt(question, choices);
                            let echo_context = spoken_reply.clone();
                            if !prompt.is_empty()
                                && let Some(session) = session_slot.take()
                            {
                                let (returned_session, res, _preroll) = speak_companion_chunk(
                                    app,
                                    session,
                                    duplex,
                                    loop_cancel,
                                    output_level,
                                    &turn_session_id,
                                    prompt.clone(),
                                )
                                .await;
                                if let Some(returned_session) = returned_session {
                                    *session_slot = Some(returned_session);
                                }
                                match res {
                                    Ok(()) => append_spoken_chunk(&mut spoken_reply, &prompt),
                                    Err(err) => {
                                        if !matches!(err, vikram_voice::VoiceError::Cancelled)
                                            && !is_benign_tts_skip(&err)
                                            && !tts_warned
                                        {
                                            eprintln!("voice tts warning: {err}; run `vikram voice status` for details");
                                            tts_warned = true;
                                        }
                                    }
                                }
                            }

                            if let Some(answer) = listen_for_question_answer(
                                app,
                                session_slot,
                                duplex,
                                vad,
                                output_level,
                                &turn_session_id,
                                request_id,
                                &echo_context,
                                deadline,
                            )
                            .await
                            {
                                println!("you: {answer}");
                                app.pending_questions.answer(request_id, answer);
                            }
                            if !barged {
                                {
                                    let mut guard =
                                        duplex.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.start_thinking();
                                }
                                turn_barge_monitor = spawn_turn_barge_monitor(
                                    duplex,
                                    output_level,
                                    render_reference,
                                    turn_cancel.clone(),
                                    std::sync::Arc::clone(&barge_notify),
                                    std::sync::Arc::clone(&barge_fired),
                                )
                                .await;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ = level_tick.tick(), if active_stream.is_some() => {
                let lvl =
                    f32::from_bits(output_level.load(std::sync::atomic::Ordering::Relaxed));
                crate::app::publish_voice_level(&app.bus, &turn_session_id, lvl);
                let muted = app
                    .gateway_state
                    .voice_muted
                    .load(std::sync::atomic::Ordering::Relaxed);
                if loop_cancel.is_cancelled() || muted {
                    if let Some(speaker) = active_stream.as_mut() {
                        speaker.cancel();
                    }
                    returned_cancel_helper(duplex);
                }
            }
            joined = async {
                match active_stream.as_mut() {
                    Some(speaker) => Some(speaker.join().await),
                    None => std::future::pending().await,
                }
            }, if has_stream => {
                let joined = joined.expect("active streaming speaker");
                let mut speaker = active_stream.take().expect("active streaming speaker");
                speaker.finish_input();
                let (returned_session, res) = match joined {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("companion voice streaming task failed: {err}");
                        *session_slot = None;
                        continue;
                    }
                };
                let returned_session = restore_streaming_session(
                    app,
                    loop_cancel,
                    &turn_session_id,
                    returned_session,
                );
                *session_slot = Some(returned_session);
                if let Err(err) = res {
                    if matches!(err, vikram_voice::VoiceError::Cancelled) {
                        let muted = app
                            .gateway_state
                            .voice_muted
                            .load(std::sync::atomic::Ordering::Relaxed);
                        let phase = duplex
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .phase();
                        let speaker_barge = !barged
                            && !loop_cancel.is_cancelled()
                            && !muted
                            && phase == vikram_voice::DuplexPhase::Listening;
                        if speaker_barge {
                            barged = true;
                            barge_started_at = Some(std::time::Instant::now());
                            begin_companion_barge(
                                app,
                                &turn_session_id,
                                &turn_cancel,
                                &mut reply_stream,
                                &mut splitter,
                                &mut active_stream,
                            );
                        }
                    }
                    warn_companion_tts_error(&err, &mut tts_warned);
                }
            }
        }
    }

    if !barged && barge_fired.load(std::sync::atomic::Ordering::Relaxed) {
        barged = true;
        barge_started_at = Some(std::time::Instant::now());
        begin_companion_barge(
            app,
            &turn_session_id,
            &turn_cancel,
            &mut reply_stream,
            &mut splitter,
            &mut active_stream,
        );
    }

    if barged {
        while bus_rx.try_recv().is_ok() {}
    } else {
        while let Ok(event) = bus_rx.try_recv() {
            if seen_own_prompt
                && event_belongs_to_own_turn(
                    &event,
                    &turn_session_id,
                    &own_prompt,
                    &mut seen_own_prompt,
                )
                && let EventMsg::TextDelta { text } = &event.msg
            {
                for sentence in push_companion_text(&mut reply_stream, &mut splitter, text) {
                    feed_companion_sentence(
                        app,
                        session_slot,
                        duplex,
                        loop_cancel,
                        &mut active_stream,
                        &mut spoken_reply,
                        sentence,
                    );
                }
            }
        }
        for sentence in flush_companion_text(&mut reply_stream, &mut splitter) {
            feed_companion_sentence(
                app,
                session_slot,
                duplex,
                loop_cancel,
                &mut active_stream,
                &mut spoken_reply,
                sentence,
            );
        }
    }

    if let Some(speaker) = active_stream.as_mut() {
        speaker.finish_input();
    }

    while active_stream.is_some() {
        if !barged && barge_fired.load(std::sync::atomic::Ordering::Relaxed) {
            barged = true;
            barge_started_at = Some(std::time::Instant::now());
            begin_companion_barge(
                app,
                &turn_session_id,
                &turn_cancel,
                &mut reply_stream,
                &mut splitter,
                &mut active_stream,
            );
        }
        if !active_stream
            .as_ref()
            .is_some_and(StreamingSpeaker::has_handle)
        {
            break;
        }
        let has_stream = true;
        tokio::select! {
            joined = async {
                match active_stream.as_mut() {
                    Some(speaker) => Some(speaker.join().await),
                    None => std::future::pending().await,
                }
            }, if has_stream => {
                let joined = joined.expect("active streaming speaker");
                let mut speaker = active_stream.take().expect("active streaming speaker");
                speaker.finish_input();
                let (returned_session, res) = match joined {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("companion voice streaming task failed: {err}");
                        *session_slot = None;
                        continue;
                    }
                };
                let returned_session = restore_streaming_session(
                    app,
                    loop_cancel,
                    &turn_session_id,
                    returned_session,
                );
                *session_slot = Some(returned_session);
                if let Err(err) = res {
                    if matches!(err, vikram_voice::VoiceError::Cancelled)
                        && barge_fired.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        let was_barged = barged;
                        barged = true;
                        if barge_started_at.is_none() {
                            barge_started_at = Some(std::time::Instant::now());
                        }
                        if !was_barged {
                            begin_companion_barge(
                                app,
                                &turn_session_id,
                                &turn_cancel,
                                &mut reply_stream,
                                &mut splitter,
                                &mut active_stream,
                            );
                        }
                    }
                    warn_companion_tts_error(&err, &mut tts_warned);
                }
            }
            _ = barge_notify.notified(), if !barged => {
                if barge_fired.load(std::sync::atomic::Ordering::Relaxed) {
                    barged = true;
                    barge_started_at = Some(std::time::Instant::now());
                    begin_companion_barge(
                        app,
                        &turn_session_id,
                        &turn_cancel,
                        &mut reply_stream,
                        &mut splitter,
                        &mut active_stream,
                    );
                }
            }
            _ = level_tick.tick() => {
                let lvl =
                    f32::from_bits(output_level.load(std::sync::atomic::Ordering::Relaxed));
                crate::app::publish_voice_level(&app.bus, &turn_session_id, lvl);
                let muted = app
                    .gateway_state
                    .voice_muted
                    .load(std::sync::atomic::Ordering::Relaxed);
                if loop_cancel.is_cancelled() || muted {
                    if let Some(speaker) = active_stream.as_mut() {
                        speaker.cancel();
                    }
                    returned_cancel_helper(duplex);
                }
            }
        }
    }

    if let Some((mut monitor, monitor_cancel)) = turn_barge_monitor.take() {
        monitor_cancel.cancel();
        let audio = monitor.take_pre_roll();
        if !audio.is_empty()
            && (barge_fired.load(std::sync::atomic::Ordering::Relaxed)
                || preroll_tail_has_speech(&audio))
        {
            turn_preroll = audio;
        }
        let _ = tokio::task::spawn_blocking(move || monitor.stop()).await;
    }

    let failure = if barged {
        None
    } else {
        match &prompt_result {
            Some(Ok(result)) => match &result.report.outcome {
                Some(TurnOutcome::Failed { error }) => Some(error.clone()),
                _ if result.timed_out => Some("companion prompt timed out".to_owned()),
                _ => None,
            },
            Some(Err(err)) => Some(err.to_string()),
            None => Some("companion prompt ended without a result".to_owned()),
        }
    };

    if !barged
        && !app
            .gateway_state
            .voice_muted
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        if failure.is_some() {
            vikram_voice::play_chime(vikram_voice::SfxKind::Error, 0.18);
        } else {
            vikram_voice::play_chime(vikram_voice::SfxKind::Done, 0.16);
        }
    }
    if let Some(error) = &failure {
        eprintln!("companion prompt error: {error}");
    }

    {
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        win.set_turn_pending(false);
    }

    CompanionTurnReply {
        spoken: spoken_reply,
        failure,
        interrupted_audio: turn_preroll,
    }
}

/// Drain kernel bus events into `app.announcement_window`, sync `FlowState` from `app.gum`,
/// and return any queued announcements that are safe to speak right now.
async fn drain_companion_announcements(
    app: &VikramOsApp,
    bus_rx: &mut tokio::sync::broadcast::Receiver<vikram_kernel::Event>,
    overlay_reply_buf: &mut String,
    overlay_replies_ready: &mut Vec<String>,
    skip_companion_reply: bool,
) -> Vec<vikram_presence::QueuedAnnouncement> {
    while let Ok(event) = bus_rx.try_recv() {
        if event.session_id == "companion" && !skip_companion_reply {
            match &event.msg {
                EventMsg::TextDelta { text } => {
                    overlay_reply_buf.push_str(text);
                }
                EventMsg::TurnFinished { .. } => {
                    let reply = std::mem::take(overlay_reply_buf);
                    let trimmed = reply.trim();
                    if !trimmed.is_empty() {
                        overlay_replies_ready.push(trimmed.to_owned());
                    }
                }
                _ => {}
            }
        }
        let mut win = app
            .announcement_window
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &event.msg {
            EventMsg::TurnStarted => win.set_turn_pending(true),
            EventMsg::TurnFinished { .. } => win.set_turn_pending(false),
            EventMsg::ReminderDue {
                commitment_id,
                text,
                ..
            } => {
                let item = vikram_presence::QueuedAnnouncement {
                    id: commitment_id.clone(),
                    message: text.clone(),
                    urgency: vikram_presence::Urgency::Normal,
                };
                if let Some(immediate) = win.submit(item.clone()) {
                    // Re-queue so `drain_ready` below delivers all ready items uniformly.
                    drop(win);
                    let mut win = app
                        .announcement_window
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    win.set_turn_pending(true);
                    let _ = win.submit(immediate);
                    win.set_turn_pending(false);
                }
            }
            EventMsg::AmbientSignalPromoted {
                signal_id,
                summary,
                urgency,
                ..
            } => {
                let item = vikram_presence::QueuedAnnouncement {
                    id: signal_id.clone(),
                    message: summary.clone(),
                    urgency: vikram_presence::Urgency::from_score(*urgency),
                };
                if let Some(immediate) = win.submit(item) {
                    let was_pending = win.state().turn_pending;
                    win.set_turn_pending(true);
                    let _ = win.submit(immediate);
                    win.set_turn_pending(was_pending);
                }
            }
            _ => {}
        }
    }

    let flow = app.gum.snapshot().await.flow_state;
    let mut win = app
        .announcement_window
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    win.set_flow(flow);
    if skip_companion_reply {
        overlay_reply_buf.clear();
    }
    win.drain_ready()
}

fn remember_spoken(recent: &mut Vec<String>, spoken: &str) {
    let trimmed = spoken.trim();
    if trimmed.is_empty() {
        return;
    }
    recent.push(trimmed.to_owned());
    if recent.len() > 4 {
        let overflow = recent.len() - 4;
        recent.drain(..overflow);
    }
}

/// Run the live voice capture/EOT/TTS loop while the companion UI is open.
async fn run_companion_voice_loop(app: &VikramOsApp, mut session: vikram_voice::VoiceSession) {
    const OFFLINE_NOTICE: &str =
        "I can't reach the internet right now. I'll retry when the connection comes back.";
    const NETWORK_RETRY_DELAYS: [Duration; 4] = [
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
        Duration::from_secs(16),
    ];

    let timing = std::env::var_os("VIKRAM_COMPANION_TIMING").is_some();
    // One canonical companion session id shared by the companion UI, typed ask-bar turns, reminders,
    // and the voice loop so events, replies, and announcements never split-brain.
    let conversation_session = "companion".to_owned();
    let voice_config = vikram_voice::VoiceConfig::load().unwrap_or_default();
    let eagerness =
        vikram_voice::EotEagerness::parse(&voice_config.eot_eagerness).unwrap_or_default();
    let eot = vikram_voice::EotPredictor::with_eagerness(eagerness);
    let duplex = std::sync::Arc::new(std::sync::Mutex::new(vikram_voice::DuplexController::new(
        vikram_voice::BargeGate::with_echo_aware(0.02, Duration::from_millis(350), 0.5, 0.02),
    )));
    let vad = std::sync::Arc::new(std::sync::Mutex::new(vikram_voice::NoiseEscapeVad::new(
        vikram_voice::NoiseEscapeConfig::laptop(),
    )));
    let output_level = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let loop_cancel = session.cancel_token();
    session.set_output_level(std::sync::Arc::clone(&output_level));
    let render_reference = session.render_reference();
    session.set_render_sink(std::sync::Arc::clone(&render_reference));
    let mut announcement_bus_rx = app.bus.subscribe();

    let mut session_slot = Some(session);
    if let Some(mut active) = session_slot.take() {
        let warm_started = std::time::Instant::now();
        match tokio::task::spawn_blocking(move || {
            let res = active.prewarm();
            (active, res)
        })
        .await
        {
            Ok((returned, Ok(()))) => {
                session_slot = Some(returned);
                println!("vikram companion voice: ready (listening)");
                if timing {
                    eprintln!(
                        "companion timing: voice warm-up {:.2}s",
                        warm_started.elapsed().as_secs_f32()
                    );
                }
            }
            Ok((returned, Err(err))) => {
                eprintln!("voice warm-up warning: {err}");
                session_slot = Some(returned);
            }
            Err(err) => {
                eprintln!("voice warm-up task failed: {err}");
                return;
            }
        }
    }
    let mut pending_utterance = String::new();
    let mut speech_ms: u64 = 0;
    let mut silence_ms: u64 = 0;
    let voice_muted = std::sync::Arc::clone(&app.gateway_state.voice_muted);
    let voice_live = std::sync::Arc::clone(&app.gateway_state.voice_live);
    let mut recent_spoken: Vec<String> = Vec::new();
    let mut arbiter = vikram_presence::Arbiter::new();
    arbiter.begin();
    let mut attention = vikram_presence::Attention::new();
    let mut overlay_reply_buf = String::new();
    let mut overlay_replies_ready: Vec<String> = Vec::new();
    // `wake_acoustic` is itself a wake gate: enabling it without `wake_enabled` still waits for
    // the wake word (the transcript fallback runs either way).
    let wake_enabled = (voice_config.wake_enabled || voice_config.wake_acoustic)
        && !voice_config.wake_word.trim().is_empty();
    let wake_word = voice_config.wake_word.clone();
    let mut wake_armed = false;
    let mut skip_next_reply_echo = false;
    let mut pending_preroll: Vec<i16> = Vec::new();
    let mut last_listen_error_at: Option<std::time::Instant> = None;
    let acoustic_tap: Option<
        std::sync::Arc<std::sync::Mutex<Option<vikram_voice::wake::AcousticWakeTap>>>,
    > = if voice_config.wake_acoustic && !wake_word.trim().is_empty() {
        Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
            vikram_voice::wake::AcousticWakeTap::from_config(&voice_config),
        ))))
    } else {
        None
    };
    let mut acoustic_pending: Vec<vikram_voice::wake::BurstWake> = Vec::new();
    let mut voice_id = if voice_config.voice_id_enabled {
        let cfg = voice_config.clone();
        let _ = std::thread::spawn(move || {
            if let Err(err) = vikram_voice::voice_id::ensure_model_for_config(&cfg) {
                eprintln!("voice_id: speaker model unavailable: {err}");
            }
        });
        Some(vikram_voice::voice_id::VoiceIdentifier::new(&voice_config))
    } else {
        None
    };

    loop {
        if loop_cancel.is_cancelled() || arbiter.is_stopped() {
            break;
        }
        let announcements = drain_companion_announcements(
            app,
            &mut announcement_bus_rx,
            &mut overlay_reply_buf,
            &mut overlay_replies_ready,
            skip_next_reply_echo,
        )
        .await;
        skip_next_reply_echo = false;
        let muted = voice_muted.load(std::sync::atomic::Ordering::Relaxed);
        let mut interrupted_announcement = false;
        for reply_text in overlay_replies_ready.drain(..) {
            if muted || arbiter.is_paused() || arbiter.is_stopped() {
                continue;
            }
            let (spoken, preroll, interrupted) = speak_companion_notice_watched(
                app,
                &mut session_slot,
                &duplex,
                &loop_cancel,
                &output_level,
                &render_reference,
                "companion",
                &reply_text,
            )
            .await;
            remember_spoken(&mut recent_spoken, &spoken);
            if !preroll.is_empty() {
                pending_preroll = preroll;
            }
            if interrupted {
                interrupted_announcement = true;
                break;
            }
        }
        for announcement in announcements {
            if interrupted_announcement || muted || arbiter.is_paused() || arbiter.is_stopped() {
                continue;
            }
            let gum = app.gum.snapshot().await;
            let presence = vikram_presence::AttentionPresence {
                in_meeting: gum.flow_state == vikram_presence::FlowState::InCall,
                quiet_override: (gum.flow_state == vikram_presence::FlowState::DeepFocus)
                    .then_some(vikram_presence::QuietMode::DoNotDisturb),
                ..Default::default()
            };
            let severity = match announcement.urgency {
                vikram_presence::Urgency::Low | vikram_presence::Urgency::Normal => {
                    vikram_presence::AttentionSeverity::Info
                }
                vikram_presence::Urgency::High => vikram_presence::AttentionSeverity::Attention,
                vikram_presence::Urgency::Critical => vikram_presence::AttentionSeverity::Urgent,
            };
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let verdict = attention.allow(
                &announcement.id,
                severity,
                &presence,
                now_ms,
                Some(600_000),
                false,
            );
            if !verdict.speak {
                continue;
            }
            let (spoken, preroll, interrupted) = speak_companion_notice_watched(
                app,
                &mut session_slot,
                &duplex,
                &loop_cancel,
                &output_level,
                &render_reference,
                &conversation_session,
                &announcement.message,
            )
            .await;
            if !preroll.is_empty() {
                pending_preroll = preroll;
            }
            if interrupted {
                break;
            }
            attention.record_said(announcement.id.clone(), now_ms);
            remember_spoken(&mut recent_spoken, &spoken);
        }

        if voice_muted.load(std::sync::atomic::Ordering::Relaxed) {
            pending_utterance.clear();
            pending_preroll.clear();
            acoustic_pending.clear();
            speech_ms = 0;
            silence_ms = 0;
            tokio::time::sleep(Duration::from_millis(120)).await;
            continue;
        }

        {
            let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
            guard.start_listening();
        }
        app.bus.publish_ephemeral(
            &conversation_session,
            serde_json::json!({
                "kind": "voice",
                "type": "state",
                "state": "idle",
            }),
        );
        let Some(active_session) = session_slot.take() else {
            break;
        };
        let acoustic_hits_now = std::sync::Arc::new(std::sync::Mutex::new(Vec::<
            vikram_voice::wake::BurstWake,
        >::new()));
        let listen_out = listen_companion_segment(
            app,
            active_session,
            &duplex,
            &vad,
            &output_level,
            &conversation_session,
            std::mem::take(&mut pending_preroll),
            acoustic_tap.clone(),
            std::sync::Arc::clone(&acoustic_hits_now),
        )
        .await;

        let (returned_session, listen_res) = match listen_out {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("voice listen task failed: {err}");
                break;
            }
        };
        let take_pcm = returned_session.last_take_pcm().to_vec();
        let take_sample_rate = returned_session.sample_rate();
        session_slot = Some(returned_session);
        let take_hits =
            std::mem::take(&mut *acoustic_hits_now.lock().unwrap_or_else(|e| e.into_inner()));

        match listen_res {
            Ok(Some(segment)) => {
                let trimmed = segment.trim();
                if !trimmed.is_empty() {
                    let is_echo = recent_spoken
                        .iter()
                        .any(|spoken| vikram_voice::is_tts_echo_default(trimmed, spoken));
                    let hallucination = vikram_voice::is_stt_silence_hallucination(trimmed);
                    // Echo is never a wake source. A main-transcript hallucination is ignored
                    // unless the acoustic burst decoder heard the wake phrase, in which case the
                    // burst (speaker-ID gated below) is the more trustworthy signal.
                    if is_echo || (hallucination && !(wake_enabled && !take_hits.is_empty())) {
                        if !pending_utterance.is_empty() {
                            silence_ms =
                                silence_ms.saturating_add(eot.config().max_hold_silence_ms);
                        }
                        continue;
                    }
                    if !verify_voice_owner_or_reject(
                        &mut voice_id,
                        &voice_config,
                        &take_pcm,
                        take_sample_rate,
                    )
                    .await
                    {
                        pending_utterance.clear();
                        speech_ms = 0;
                        silence_ms = 0;
                        acoustic_pending.clear();
                        continue;
                    }
                    if hallucination {
                        if !apply_acoustic_wake(
                            take_hits,
                            wake_enabled,
                            &mut pending_utterance,
                            &mut wake_armed,
                            &mut speech_ms,
                            &mut silence_ms,
                            &eot,
                        ) {
                            continue;
                        }
                    } else {
                        acoustic_pending.extend(take_hits);
                        if !pending_utterance.is_empty() {
                            pending_utterance.push(' ');
                        }
                        pending_utterance.push_str(trimmed);
                        speech_ms = speech_ms.saturating_add(
                            (trimmed.split_whitespace().count() as u64 * 300)
                                .max(eot.config().min_speech_ms),
                        );
                        // The capture ended after its silence window, so treat the take as a normal
                        // endpoint candidate. A trailing "and", "um", comma or ellipsis makes
                        // EotPredictor hold and keep listening so the next segment merges into the
                        // same request; a complete thought endpoints immediately.
                        silence_ms = eot.config().normal_silence_ms;
                    }
                } else if !pending_utterance.is_empty() {
                    silence_ms = silence_ms.saturating_add(eot.config().max_hold_silence_ms);
                } else {
                    continue;
                }
            }
            Ok(None) => {
                if wake_enabled && !take_hits.is_empty() {
                    if !verify_voice_owner_or_reject(
                        &mut voice_id,
                        &voice_config,
                        &take_pcm,
                        take_sample_rate,
                    )
                    .await
                    {
                        pending_utterance.clear();
                        speech_ms = 0;
                        silence_ms = 0;
                        acoustic_pending.clear();
                        continue;
                    }
                    if !apply_acoustic_wake(
                        take_hits,
                        wake_enabled,
                        &mut pending_utterance,
                        &mut wake_armed,
                        &mut speech_ms,
                        &mut silence_ms,
                        &eot,
                    ) {
                        continue;
                    }
                } else if !pending_utterance.is_empty() {
                    silence_ms = silence_ms.saturating_add(eot.config().max_hold_silence_ms);
                } else {
                    continue;
                }
            }
            Err(vikram_voice::VoiceError::Cancelled) => {
                if !loop_cancel.is_cancelled()
                    && voice_muted.load(std::sync::atomic::Ordering::Relaxed)
                {
                    pending_utterance.clear();
                    speech_ms = 0;
                    silence_ms = 0;
                    continue;
                }
                break;
            }
            Err(err) => {
                // A dead/frozen input stream is often transient (idle mic, PipeWire/PulseAudio
                // wake-up, suspended device). Reopen with a fresh stream instead of killing the
                // whole companion voice loop; keep startup greetings and announcements alive.
                let now = std::time::Instant::now();
                if last_listen_error_at
                    .is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(10))
                {
                    eprintln!("voice listen paused ({err}); retrying with a fresh stream");
                    last_listen_error_at = Some(now);
                }
                pending_utterance.clear();
                speech_ms = 0;
                silence_ms = 0;
                pending_preroll.clear();
                acoustic_pending.clear();
                tokio::time::sleep(Duration::from_millis(700)).await;
                continue;
            }
        }

        match eot.evaluate(&pending_utterance, speech_ms, silence_ms) {
            vikram_voice::EotVerdict::Hold => continue,
            vikram_voice::EotVerdict::EndpointReady
            | vikram_voice::EotVerdict::FastEndpointReady => {
                let mut utterance = std::mem::take(&mut pending_utterance);
                speech_ms = 0;
                silence_ms = 0;
                let acoustic_hit = acoustic_pending.drain(..).last();
                let is_echo = recent_spoken
                    .iter()
                    .any(|spoken| vikram_voice::is_tts_echo_default(&utterance, spoken));
                if vikram_voice::is_stt_silence_hallucination(&utterance) || is_echo {
                    continue;
                }
                if wake_enabled {
                    match split_wake_word(&utterance, &wake_word) {
                        WakeMatch::Bare => {
                            wake_armed = true;
                            continue;
                        }
                        WakeMatch::Addressed(rest) => {
                            wake_armed = false;
                            utterance = rest;
                        }
                        WakeMatch::None => {
                            if let Some(hit) = acoustic_hit {
                                // The acoustic burst decode heard the wake phrase when the main
                                // transcript did not: use the burst's remainder, or arm on a bare
                                // wake word exactly like the transcript gate.
                                let rest = hit.hit.rest.trim().to_owned();
                                if rest.is_empty() {
                                    wake_armed = true;
                                    continue;
                                }
                                wake_armed = false;
                                utterance = rest;
                            } else if wake_armed {
                                wake_armed = false;
                            } else {
                                continue;
                            }
                        }
                    }
                }
                {
                    let mut guard = duplex.lock().unwrap_or_else(|e| e.into_inner());
                    guard.start_thinking();
                }
                println!("you: {utterance}");
                app.bus.publish_ephemeral(
                    &conversation_session,
                    serde_json::json!({
                        "kind": "voice",
                        "type": "final",
                        "text": utterance,
                    }),
                );
                app.bus.publish_ephemeral(
                    &conversation_session,
                    serde_json::json!({
                        "kind": "voice",
                        "type": "state",
                        "state": "processing",
                        "mode": "handsfree",
                    }),
                );
                let normalized = utterance.trim().to_ascii_lowercase();
                if matches!(normalized.as_str(), "pause" | "hold on" | "stop listening") {
                    arbiter.signal(vikram_presence::ArbiterSignal::voice_pause(), true);
                    let _ = speak_companion_notice(
                        app,
                        &mut session_slot,
                        &duplex,
                        &loop_cancel,
                        &output_level,
                        &conversation_session,
                        "Paused.",
                    )
                    .await;
                    continue;
                }
                if matches!(normalized.as_str(), "resume" | "continue") {
                    arbiter.signal(vikram_presence::ArbiterSignal::voice_resume(), true);
                    let msg = if arbiter.is_paused() {
                        "Still paused by a higher-priority hold."
                    } else {
                        "Resumed."
                    };
                    let _ = speak_companion_notice(
                        app,
                        &mut session_slot,
                        &duplex,
                        &loop_cancel,
                        &output_level,
                        &conversation_session,
                        msg,
                    )
                    .await;
                    continue;
                }
                if arbiter.is_paused() {
                    continue;
                }
                if let Some(instant_action) = vikram_tools::parse_instant_command(&utterance) {
                    if let Ok(summary) = vikram_tools::execute_instant_action(&instant_action) {
                        println!("vikram (instant): {summary}");
                        let _ = speak_companion_notice(
                            app,
                            &mut session_slot,
                            &duplex,
                            &loop_cancel,
                            &output_level,
                            &conversation_session,
                            &summary,
                        )
                        .await;
                        continue;
                    }
                }
                let was_live = voice_live.load(std::sync::atomic::Ordering::Relaxed);
                if crate::companion_live::wants_live(&utterance) {
                    voice_live.store(true, std::sync::atomic::Ordering::Relaxed);
                    app.gum
                        .observe_flow(vikram_presence::FlowState::InCall)
                        .await;
                } else if app.gum.snapshot().await.flow_state == vikram_presence::FlowState::Idle {
                    app.gum
                        .observe_flow(vikram_presence::FlowState::Active)
                        .await;
                }
                let live_on = voice_live.load(std::sync::atomic::Ordering::Relaxed);
                if live_on && !was_live {
                    app.bus.publish_ephemeral(
                        &conversation_session,
                        serde_json::json!({
                            "kind": "live",
                            "on": true,
                            "spoken": true,
                        }),
                    );
                }
                let live_ending = live_on && crate::companion_live::says_goodbye(&utterance);
                let turn_started = std::time::Instant::now();
                let mut reply = dispatch_companion_utterance(
                    app,
                    &mut session_slot,
                    &duplex,
                    &vad,
                    &loop_cancel,
                    &output_level,
                    &render_reference,
                    &conversation_session,
                    &utterance,
                    live_on,
                    live_ending,
                )
                .await;
                if timing {
                    eprintln!(
                        "companion timing: turn total {:.2}s",
                        turn_started.elapsed().as_secs_f32()
                    );
                }

                if let Some(error) = reply.failure.as_deref()
                    && is_network_failure(error)
                    && reply.spoken.is_empty()
                {
                    eprintln!("companion offline: {error}; retrying automatically");
                    let notice = speak_companion_notice(
                        app,
                        &mut session_slot,
                        &duplex,
                        &loop_cancel,
                        &output_level,
                        &conversation_session,
                        OFFLINE_NOTICE,
                    )
                    .await;
                    remember_spoken(&mut recent_spoken, &notice);

                    for delay in NETWORK_RETRY_DELAYS {
                        tokio::time::sleep(delay).await;
                        eprintln!("companion offline: retrying request");
                        reply = dispatch_companion_utterance(
                            app,
                            &mut session_slot,
                            &duplex,
                            &vad,
                            &loop_cancel,
                            &output_level,
                            &render_reference,
                            &conversation_session,
                            &utterance,
                            live_on,
                            live_ending,
                        )
                        .await;
                        if !reply.spoken.is_empty() {
                            remember_spoken(&mut recent_spoken, &reply.spoken);
                        }
                        let still_offline =
                            reply.failure.as_deref().is_some_and(is_network_failure)
                                && reply.spoken.is_empty();
                        if !still_offline {
                            break;
                        }
                    }
                    if reply.failure.as_deref().is_some_and(is_network_failure)
                        && reply.spoken.is_empty()
                    {
                        eprintln!(
                            "companion offline: giving up after {} automatic retries",
                            NETWORK_RETRY_DELAYS.len()
                        );
                    }
                } else if !reply.spoken.is_empty() {
                    remember_spoken(&mut recent_spoken, &reply.spoken);
                }

                if !reply.interrupted_audio.is_empty() {
                    pending_preroll = std::mem::take(&mut reply.interrupted_audio);
                }
                skip_next_reply_echo = true;
                overlay_reply_buf.clear();
                if live_ending {
                    voice_live.store(false, std::sync::atomic::Ordering::Relaxed);
                    app.bus.publish_ephemeral(
                        &conversation_session,
                        serde_json::json!({
                            "kind": "live",
                            "on": false,
                        }),
                    );
                    app.gum
                        .observe_flow(vikram_presence::FlowState::Active)
                        .await;
                }
            }
        }
    }
}

/// Make the JARVIS Piper voice the default for voice sessions, downloading it on first use.
fn should_install_default_piper_voice(config: &vikram_voice::VoiceConfig) -> bool {
    let non_english = config
        .tts_language
        .as_deref()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .is_some_and(|tag| !tag.to_ascii_lowercase().starts_with("en"));
    if non_english {
        return false;
    }
    match config.tts_voice.as_deref() {
        None => true,
        Some(path) if !path.is_file() => true,
        Some(path) => path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| matches!(name, "en_US-lessac-medium.onnx" | "en_GB-alan-low.onnx")),
    }
}

fn install_default_piper_voice(config: &mut vikram_voice::VoiceConfig, label: &str) {
    if !should_install_default_piper_voice(config) {
        return;
    }
    match vikram_voice::ensure_default_piper_voice() {
        Ok(download) => {
            if download.downloaded {
                println!(
                    "{label}: downloaded JARVIS Piper voice ({:.1} MB) to {}",
                    download.bytes as f64 / 1_048_576.0,
                    download.path.display()
                );
            }
            if config.tts_voice.as_deref() != Some(download.path.as_path()) {
                config.tts_voice = Some(download.path.clone());
                if let Err(err) = config.save() {
                    eprintln!("{label}: could not save default Piper voice: {err}");
                }
            }
        }
        Err(err) => {
            eprintln!("{label}: JARVIS Piper voice unavailable ({err}); using configured voice");
        }
    }
}

/// Whether startup should pre-download the TinyASR models: only when TinyASR is the selected ASR
/// engine and at least one pinned model file is still missing.
fn should_install_default_tinyasr_voice(config: &vikram_voice::VoiceConfig) -> bool {
    config.asr_engine == vikram_voice::AsrEngineChoice::TinyAsr
        && !vikram_voice::tinyasr_missing(config).is_empty()
}

/// Pre-download the TinyASR models before a session starts, so the first utterance does not pay
/// for the download. A failure is reported and left for first-use retry; it never aborts startup.
fn install_default_tinyasr_voice(config: &vikram_voice::VoiceConfig, label: &str) {
    if !should_install_default_tinyasr_voice(config) {
        return;
    }
    match vikram_voice::ensure_tinyasr_models(config) {
        Ok(path) => {
            println!("{label}: TinyASR voice models ready at {}", path.display());
        }
        Err(err) => {
            eprintln!(
                "{label}: TinyASR voice models unavailable ({err}); will retry on first transcription"
            );
        }
    }
}

/// Mirror companion-relevant kernel events into the runtime's persisted NotificationCenter.
fn spawn_companion_notification_recorder(
    mut rx: tokio::sync::broadcast::Receiver<vikram_kernel::Event>,
    runtime: Arc<tokio::sync::Mutex<vikram_companion::CompanionRuntime>>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                event = rx.recv() => match event {
                    Ok(event) => {
                        let (title, body) = match &event.msg {
                            EventMsg::ReminderDue { text, .. } => {
                                ("Reminder".to_owned(), text.clone())
                            }
                            EventMsg::TaskUpdated { title, state, .. }
                                if matches!(state.as_str(), "completed" | "failed") =>
                            {
                                (format!("Task {state}"), title.clone())
                            }
                            _ => continue,
                        };
                        let mut rt = runtime.lock().await;
                        if let Err(err) = rt.notify(title, body) {
                            eprintln!("companion notification persist failed: {err}");
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    })
}

/// Launch the `vikram-companion-ui` desktop window wired to the V2 gateway SSE
/// stream and live voice loop.
pub async fn companion(
    app: &VikramOsApp,
    mode: &str,
    form: &str,
    look: Option<&str>,
    bind: &str,
    token: Option<&str>,
    voice_enabled: bool,
) -> Result<()> {
    // Host UI, not agent code execution: launches the operator's desktop companion UI.
    vikram_sandbox::host_ui("launches the vikram-companion-ui desktop window");

    let addr: SocketAddr = bind
        .parse()
        .map_err(|err| OsError::Config(format!("invalid --bind address `{bind}`: {err}")))?;

    let port_in_use = tokio::net::TcpStream::connect(addr).await.is_ok();
    let (gateway_handle, presence_cancel, presence_pump, effective_bind, effective_token) =
        if token.is_some() && port_in_use {
            (None, None, None, addr, token.map(str::to_owned))
        } else {
            let bind_addr = if port_in_use {
                SocketAddr::from(([127, 0, 0, 1], 0))
            } else {
                addr
            };
            let session_token = token
                .map(str::to_owned)
                .unwrap_or_else(|| format!("vikram-companion-{}", uuid::Uuid::new_v4()));
            let (state, generated_token) =
                gateway_state_with_token(app, Some(session_token.clone()));
            let presence_cancel = CancellationToken::new();
            let presence_pump = crate::app::spawn_presence_pump(
                app.pet.clone(),
                app.bus.clone(),
                app.belief.clone(),
                app.gum.clone(),
                presence_cancel.clone(),
            );
            let handle = GatewayServer::bind(bind_addr, state).await?;
            let local_addr = handle.local_addr();
            let effective_token = generated_token.or(Some(session_token));
            (
                Some(handle),
                Some(presence_cancel),
                Some(presence_pump),
                local_addr,
                effective_token,
            )
        };

    let events_url = format!("http://{effective_bind}/v2/events?session_id=companion");
    let ui_bin = companion_ui_bin();
    let mut cmd = Command::new(&ui_bin);
    cmd.arg("--gateway-v2")
        .arg(&events_url)
        .arg("--mode")
        .arg(mode)
        .arg("--form")
        .arg(form);
    if let Some(look) = look.map(str::trim).filter(|look| !look.is_empty()) {
        cmd.arg("--look").arg(look);
    }
    if let Some(bearer) = effective_token.as_deref() {
        cmd.env("VIKRAM_GATEWAY_TOKEN", bearer);
        cmd.env("VIKRAM_LINK_TOKEN", bearer);
    }

    let mut child = cmd.spawn().map_err(|err| {
        let hint = if ui_bin == Path::new("vikram-companion-ui") {
            " (build it with `cargo build -p vikram-companion-ui`)"
        } else {
            ""
        };
        OsError::Config(format!(
            "failed to launch `{}`: {err}{hint}",
            ui_bin.display()
        ))
    })?;

    println!("vikram companion UI started ({events_url}, mode={mode}, form={form})");

    // Companion runtime: persisted notifications + first-run onboarding state.
    let companion_home = vikram_home_dir();
    let persona = crate::runtime::companion_persona(companion_home.as_deref());
    let mut companion_runtime = vikram_companion::CompanionRuntime::load(companion_home.as_deref());
    if let Err(err) = companion_runtime.begin_onboarding(&persona.hello()) {
        eprintln!("companion onboarding state unavailable: {err}");
    }
    if let Err(err) = companion_runtime.notify(
        "Companion started",
        format!("mode={mode} form={form} look={}", look.unwrap_or("default")),
    ) {
        eprintln!("companion notification center unavailable: {err}");
    }
    let companion_runtime = Arc::new(tokio::sync::Mutex::new(companion_runtime));

    // Record companion notifications (reminders, task completions) in the bounded center.
    let notifications_cancel = CancellationToken::new();
    let mut notification_handles = vec![spawn_companion_notification_recorder(
        app.bus.subscribe(),
        companion_runtime.clone(),
        notifications_cancel.clone(),
    )];

    // Deliver due reminders (commitments persisted in the kernel) onto the companion session.
    let reminder_cancel = CancellationToken::new();
    let reminder_handle =
        match crate::reminder_scheduler::ReminderScheduler::new(app.store.clone(), "companion")
            .await
        {
            Ok(scheduler) => {
                notification_handles.push(spawn_companion_notification_recorder(
                    scheduler.bus.subscribe(),
                    companion_runtime.clone(),
                    notifications_cancel.clone(),
                ));
                Some(crate::reminder_scheduler::spawn_reminder_loop_with_cancel(
                    std::sync::Arc::new(tokio::sync::Mutex::new(scheduler)),
                    1000,
                    reminder_cancel.clone(),
                ))
            }
            Err(err) => {
                eprintln!("companion reminders unavailable: {err}");
                None
            }
        };

    let focus_cancel = CancellationToken::new();
    let focus_handle = {
        let cancel = focus_cancel.clone();
        let bus = app.bus.clone();
        let gum = app.gum.clone();
        let runtime = companion_runtime.clone();
        tokio::spawn(async move {
            let mut last_nudge: u64 = 0;
            let mut tick = tokio::time::interval(Duration::from_secs(20));
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        let path = vikram_providers::vikram_home_dir()
                            .unwrap_or_else(|| std::path::PathBuf::from("."))
                            .join("companion")
                            .join("focus.json");
                        let Ok(raw) = std::fs::read_to_string(&path) else { continue; };
                        let Ok(focus) = serde_json::from_str::<crate::companion_habits::FocusSession>(&raw) else { continue; };
                        let now = crate::companion_habits::now_unix_ms();
                        if !focus.is_active(now) {
                            continue;
                        }
                        let Some(win) = gum.snapshot().await.active_window else { continue; };
                        if !crate::companion_habits::is_distracting_window(&win, "") {
                            continue;
                        }
                        if now.saturating_sub(last_nudge) < 300_000 {
                            continue;
                        }
                        last_nudge = now;
                        let text = format!(
                            "You're on {} — back to “{}”?",
                            win.chars().take(40).collect::<String>(),
                            focus.goal
                        );
                        if let Ok(mut rt) = runtime.try_lock() {
                            let _ = rt.notify("Focus nudge", text.clone());
                        }
                        bus.publish_ephemeral(
                            "companion",
                            serde_json::json!({
                                "kind": "companion_say",
                                "text": text,
                                "mood": "remind",
                            }),
                        );
                    }
                }
            }
        })
    };

    let voice_session = if voice_enabled {
        match tokio::task::spawn_blocking(
            || -> std::result::Result<vikram_voice::VoiceSession, String> {
                let mut config = vikram_voice::VoiceConfig::load()
                    .map_err(|e| format!("voice config error: {e}"))?;
                install_default_piper_voice(&mut config, "vikram companion");
                install_default_tinyasr_voice(&config, "vikram companion");
                config.apply_companion_defaults();
                vikram_voice::VoiceSession::start(config).map_err(|e| format!("{e}"))
            },
        )
        .await
        {
            Ok(Ok(session)) => Some(session),
            Ok(Err(reason)) => {
                eprintln!(
                    "voice disabled for companion ({reason}); run `vikram voice status` for details"
                );
                None
            }
            Err(err) => {
                eprintln!(
                    "voice disabled for companion (task failed: {err}); run `vikram voice status` for details"
                );
                None
            }
        }
    } else {
        None
    };

    // Trigger a real, model-generated startup greeting on owned gateways. No hardcoded
    // welcome text is seeded: if no provider is configured, the companion simply starts silent.
    // Transient provider failures retry with backoff, like spoken turns do.
    let startup_trigger = if gateway_handle.is_some() {
        let bus = app.bus.clone();
        app.coordinator.clone().map(|coordinator| {
            tokio::spawn(async move {
                const STARTUP_PROMPT: &str = "[Companion startup — app trigger, not user input. Greet the user now in one short spoken-friendly sentence, in character as your current look, using what you remember and any live state only if relevant. Do not mention this note or these instructions.]";
                const RETRY_DELAYS: [Duration; 5] = [
                    Duration::from_secs(2),
                    Duration::from_secs(4),
                    Duration::from_secs(8),
                    Duration::from_secs(16),
                    Duration::from_secs(30),
                ];
                tokio::time::sleep(Duration::from_millis(1200)).await;
                for attempt in 0..=RETRY_DELAYS.len() {
                    let mut events = bus.subscribe();
                    let submission = vikram_kernel::Submission {
                        id: format!("companion-startup-{}", uuid::Uuid::new_v4()),
                        session_id: "companion".to_owned(),
                        epoch: 0,
                        lease: None,
                        op: vikram_kernel::Op::UserPrompt {
                            text: STARTUP_PROMPT.to_owned(),
                            delivery: vikram_kernel::DeliveryMode::Queue,
                        },
                    };
                    if let Err(err) = coordinator.submit(submission).await {
                        if attempt < RETRY_DELAYS.len() {
                            eprintln!("companion startup greeting retry: {err}");
                            tokio::time::sleep(RETRY_DELAYS[attempt]).await;
                            continue;
                        }
                        eprintln!("companion startup greeting skipped: {err}");
                        return;
                    }
                    let mut saw_startup = false;
                    let outcome = loop {
                        match events.recv().await {
                            Ok(event) if event.session_id == "companion" => match event.msg {
                                vikram_kernel::EventMsg::UserPrompt { text } => {
                                    if text.starts_with("[Companion startup") {
                                        saw_startup = true;
                                    }
                                }
                                vikram_kernel::EventMsg::TurnFinished { outcome, .. }
                                    if saw_startup =>
                                {
                                    break Some(outcome);
                                }
                                _ => {}
                            },
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break None,
                        }
                    };
                    match outcome {
                        Some(vikram_kernel::TurnOutcome::Completed) => return,
                        Some(vikram_kernel::TurnOutcome::Failed { error })
                            if is_network_failure(&error) && attempt < RETRY_DELAYS.len() =>
                        {
                            eprintln!(
                                "companion startup greeting offline: {error}; retrying automatically"
                            );
                            tokio::time::sleep(RETRY_DELAYS[attempt]).await;
                        }
                        Some(vikram_kernel::TurnOutcome::Failed { error }) => {
                            eprintln!("companion startup greeting failed: {error}");
                            return;
                        }
                        Some(other) => {
                            eprintln!("companion startup greeting ended early: {other:?}");
                            return;
                        }
                        None => return,
                    }
                }
            })
        })
    } else {
        None
    };

    if let Some(session) = voice_session {
        let voice_cancel = session.cancel_token();
        let voice_fut = run_companion_voice_loop(app, session);
        tokio::pin!(voice_fut);
        tokio::select! {
            status = child.wait() => {
                voice_cancel.cancel();
                if let Ok(exit) = status && !exit.success() {
                    eprintln!("companion UI exited with {exit}");
                }
            }
            _ = tokio::signal::ctrl_c() => {
                voice_cancel.cancel();
                let _ = child.kill().await;
            }
            () = &mut voice_fut => {
                tokio::select! {
                    status = child.wait() => {
                        if let Ok(exit) = status && !exit.success() {
                            eprintln!("companion UI exited with {exit}");
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        let _ = child.kill().await;
                    }
                }
            }
        }
    } else {
        tokio::select! {
            status = child.wait() => {
                if let Ok(exit) = status && !exit.success() {
                    eprintln!("companion UI exited with {exit}");
                }
            }
            _ = tokio::signal::ctrl_c() => {
                let _ = child.kill().await;
            }
        }
    }

    reminder_cancel.cancel();
    if let Some(handle) = reminder_handle {
        let _ = handle.await;
    }
    focus_cancel.cancel();
    let _ = focus_handle.await;
    notifications_cancel.cancel();
    for handle in notification_handles {
        let _ = handle.await;
    }
    if let Err(err) = companion_runtime.lock().await.save() {
        eprintln!("companion runtime save failed: {err}");
    }
    if let Some(handle) = gateway_handle {
        handle.shutdown().await;
    }
    if let Some(handle) = startup_trigger {
        handle.abort();
    }
    if let Some(cancel) = presence_cancel {
        cancel.cancel();
    }
    if let Some(pump) = presence_pump {
        let _ = pump.await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// cactus
// ---------------------------------------------------------------------------

/// Show Cactus plugin configuration, engine readiness, and per-model status.
pub async fn cactus_status() -> Result<()> {
    let vikram_home = vikram_home_dir();
    let cfg =
        vikram_contracts::cactus_plugin::CactusPluginConfig::load_from_home(vikram_home.as_deref());
    let plugin_bin = vikram_contracts::cactus_plugin::resolve_plugin_bin();

    println!(
        "plugin:             {}",
        plugin_bin
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "missing (~/.vikram/plugins/cactus/vikram-cactus-plugin)".to_owned())
    );
    println!("enabled:            {}", cfg.enabled);
    println!("mode:               {}", cfg.mode.as_str());
    println!("active:             {}", cfg.is_active());
    println!("default_text_model: {}", cfg.default_text_model);
    println!("threads:            {}", cfg.threads);
    match vikram_contracts::cactus_plugin::plugin_status() {
        Ok(st) => {
            if st
                .get("engine")
                .and_then(|e| e.get("ready"))
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                let p = st["engine"]["path"].as_str().unwrap_or("");
                println!("engine:             ready ({p})");
            } else {
                let r = st["engine"]["reason"].as_str().unwrap_or("missing");
                println!("engine:             missing ({r})");
            }
            for kind in vikram_contracts::cactus_plugin::ModelKind::ALL {
                let slug = kind.slug();
                let enabled = cfg.is_model_enabled(slug);
                let m = &st["models"][slug];
                let download_state = if m["ready"].as_bool() == Some(true) {
                    let path = m["path"].as_str().unwrap_or("");
                    let size = m["bytes"].as_u64().unwrap_or(0);
                    format!("downloaded ({path}, {:.1} MB)", size as f64 / 1_000_000.0)
                } else {
                    "not downloaded".to_owned()
                };
                println!(
                    "model {:<12}  {}  {}",
                    format!("{slug}:"),
                    if enabled { "on " } else { "off" },
                    download_state
                );
            }
        }
        Err(err) => println!("engine:             plugin unavailable ({err})"),
    }
    Ok(())
}

/// Enable or disable the Cactus plugin and persist `cactus.json`.
pub async fn cactus_set_enabled(enabled: bool) -> Result<()> {
    let home = vikram_home_dir();
    let mut cfg =
        vikram_contracts::cactus_plugin::CactusPluginConfig::load_from_home(home.as_deref());
    cfg.enabled = enabled;
    let path = cfg
        .save_to_home(home.as_deref())
        .map_err(|e| OsError::Config(format!("failed saving cactus.json: {e}")))?;
    println!(
        "cactus plugin {} (saved {})",
        if enabled { "enabled" } else { "disabled" },
        path.display()
    );
    Ok(())
}

/// Set Cactus download/loading mode (`on_demand`, `all`, `off`) and persist `cactus.json`.
pub async fn cactus_set_mode(raw_mode: &str) -> Result<()> {
    let mode = vikram_contracts::cactus_plugin::CactusMode::parse(raw_mode).ok_or_else(|| {
        OsError::Config(format!(
            "invalid cactus mode `{raw_mode}` (expected: on_demand | all | off)"
        ))
    })?;
    let home = vikram_home_dir();
    let mut cfg =
        vikram_contracts::cactus_plugin::CactusPluginConfig::load_from_home(home.as_deref());
    cfg.mode = mode;
    let path = cfg
        .save_to_home(home.as_deref())
        .map_err(|e| OsError::Config(format!("failed saving cactus.json: {e}")))?;
    println!(
        "cactus mode set to `{}` (saved {})",
        mode.as_str(),
        path.display()
    );

    if mode == vikram_contracts::cactus_plugin::CactusMode::All && cfg.enabled {
        let slugs = cfg.enabled_model_slugs();
        if !slugs.is_empty() {
            let pull_res =
                tokio::task::spawn_blocking(move || -> std::result::Result<(), String> {
                    for slug in slugs {
                        vikram_voice::pull_cactus(&slug, |_, _| {}).map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })
                .await;
            match pull_res {
                Ok(Ok(())) => println!("all enabled cactus models are downloaded and ready"),
                Ok(Err(err)) => {
                    eprintln!("warning: could not pre-download all cactus models: {err}");
                }
                Err(err) => {
                    eprintln!("warning: cactus pre-download task failed: {err}");
                }
            }
        }
    }
    Ok(())
}

/// Toggle one or all Cactus models on/off and persist `cactus.json`.
pub async fn cactus_set_model(on: bool, slug: Option<&str>, all: bool) -> Result<()> {
    let home = vikram_home_dir();
    let mut cfg =
        vikram_contracts::cactus_plugin::CactusPluginConfig::load_from_home(home.as_deref());
    let target_label = if all || slug.is_some_and(|s| s.trim().eq_ignore_ascii_case("all")) {
        cfg.set_all_models(on);
        "all".to_owned()
    } else if let Some(raw_slug) = slug {
        let normalized = raw_slug.trim().to_ascii_lowercase();
        let known = vikram_contracts::cactus_plugin::ModelKind::ALL
            .iter()
            .any(|k| k.slug() == normalized);
        if !known {
            return Err(OsError::Config(format!(
                "unknown cactus model `{raw_slug}` (expected: whistle | mirage | needle3 | all)"
            )));
        }
        cfg.set_model_enabled(&normalized, on);
        normalized
    } else {
        return Err(OsError::Config(
            "specify a model slug (`whistle`, `mirage`, `needle3`, or `all`) or `--all`".to_owned(),
        ));
    };

    let path = cfg
        .save_to_home(home.as_deref())
        .map_err(|e| OsError::Config(format!("failed saving cactus.json: {e}")))?;
    println!(
        "cactus model `{target_label}` turned {} (saved {})",
        if on { "on" } else { "off" },
        path.display()
    );
    Ok(())
}

/// Download the Cactus engine and requested model weights (`whistle` | `mirage` | `needle3` | `all`).
pub async fn cactus_pull(slug: &str) -> Result<()> {
    let slug_owned = slug.trim().to_ascii_lowercase();
    let pulled =
        tokio::task::spawn_blocking(move || vikram_voice::pull_cactus(&slug_owned, |_, _| {}))
            .await
            .map_err(|e| OsError::Config(format!("cactus pull task failed: {e}")))?
            .map_err(|e| OsError::Config(format!("cactus pull failed: {e}")))?;

    println!(
        "engine: {} ({})",
        pulled.engine_library.display(),
        if pulled.engine_already_present {
            "already present"
        } else {
            "downloaded"
        }
    );
    for model in pulled.models {
        println!(
            "model {}: {} ({})",
            model.slug,
            model.path.display(),
            if model.already_present {
                "already present"
            } else {
                "downloaded"
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tinyasr_model_names_are_detected() {
        assert!(is_tinyasr_model_name("tinyasr"));
        assert!(is_tinyasr_model_name(" TinyASR-EN "));
        assert!(is_tinyasr_model_name("tinyasr-all"));
        assert!(!is_tinyasr_model_name("whisper-base"));
        assert!(!is_tinyasr_model_name(""));
        assert!(!is_tinyasr_model_name("tiny"));
    }

    #[test]
    fn tinyasr_pull_names_are_validated() {
        for name in [
            "tinyasr",
            "tinyasr-all",
            " TINYASR-EN ",
            "tinyasr-hi",
            "tinyasr-vad",
            "tinyasr-lid",
            "tinyasr-par",
        ] {
            assert!(validate_tinyasr_pull_name(name).is_ok(), "{name}");
        }
        let err = validate_tinyasr_pull_name("tinyasr-bogus").unwrap_err();
        assert!(err.contains("unknown tinyasr model"), "{err}");
        assert!(err.contains("tinyasr-en"), "{err}");
        assert!(err.contains("whisper-base"), "{err}");
    }

    #[test]
    fn tinyasr_missing_slugs_map_file_names() {
        let slugs = tinyasr_missing_slugs(&[
            "en-ru-uk.tzf",
            "undefined",
            "tinylid.bin",
            "silero_vad.onnx",
        ]);
        assert_eq!(slugs, vec!["en", "lid", "vad"]);
    }

    #[test]
    fn tinyasr_listing_shows_files_and_missing_hint() {
        assert!(format_tinyasr_model_listing(&[], &["en"]).is_none());
        let installed = vec![
            (
                "en",
                PathBuf::from("/models/tinyasr/en-ru-uk.tzf"),
                33_400_935,
            ),
            (
                "vad",
                PathBuf::from("/models/tinyasr/silero_vad.onnx"),
                1_936_861,
            ),
        ];
        let listing = format_tinyasr_model_listing(&installed, &["hi", "lid", "par"]).unwrap();
        assert!(listing.contains("tinyasr models:"), "{listing}");
        assert!(
            listing.contains("en  31.9 MiB  /models/tinyasr/en-ru-uk.tzf"),
            "{listing}"
        );
        assert!(
            listing.contains("vad  1.8 MiB  /models/tinyasr/silero_vad.onnx"),
            "{listing}"
        );
        assert!(
            listing
                .contains("tinyasr missing: hi, lid, par; run `vikram voice model pull tinyasr`"),
            "{listing}"
        );
        let complete = format_tinyasr_model_listing(&installed, &[]).unwrap();
        assert!(!complete.contains("tinyasr missing:"), "{complete}");
    }

    #[test]
    fn voice_enroll_validates_sample_count_and_duration_bounds() {
        assert!(validate_voice_enroll(3, 4_000).is_ok());
        assert!(validate_voice_enroll(1, 1_000).is_ok());
        assert!(validate_voice_enroll(20, 60_000).is_ok());
        let err = validate_voice_enroll(0, 4_000).unwrap_err();
        assert!(err.contains("--samples"), "{err}");
        let err = validate_voice_enroll(21, 4_000).unwrap_err();
        assert!(err.contains("--samples"), "{err}");
        let err = validate_voice_enroll(3, 999).unwrap_err();
        assert!(err.contains("--max-ms"), "{err}");
        let err = validate_voice_enroll(3, 60_001).unwrap_err();
        assert!(err.contains("--max-ms"), "{err}");
    }

    #[test]
    fn build_run_prompt_appends_files_with_delimiters() {
        let dir = tempfile::TempDir::new().unwrap();
        let ctx = dir.path().join("ctx.txt");
        std::fs::write(&ctx, "file body").unwrap();

        let prompt =
            build_run_prompt_with_stdin("do the thing", std::slice::from_ref(&ctx), &mut &b""[..])
                .unwrap();
        assert!(prompt.starts_with("do the thing"));
        assert!(
            prompt.contains(&format!("--- file: {} ---\nfile body\n", ctx.display())),
            "missing file block: {prompt}"
        );
        assert!(prompt.contains("--- end file:"));
    }

    #[test]
    fn build_run_prompt_reads_prompt_and_file_from_stdin() {
        let prompt = build_run_prompt_with_stdin("-", &[], &mut &b"from stdin\n"[..]).unwrap();
        assert_eq!(prompt, "from stdin");

        let combined =
            build_run_prompt_with_stdin("base", &[PathBuf::from("-")], &mut &b"extra"[..]).unwrap();
        assert!(
            combined.contains("--- file: stdin ---\nextra\n"),
            "{combined}"
        );

        let err = build_run_prompt_with_stdin("-", &[PathBuf::from("-")], &mut &b"once"[..])
            .expect_err("stdin used twice must fail");
        assert!(err.to_string().contains("only be read once"), "{err}");
    }

    #[tokio::test]
    async fn tui_doctor_and_inspector_adapters_report_runtime_state() {
        let dir = tempfile::TempDir::new().unwrap();
        let app = crate::app::VikramOsApp::open_kernel_only(
            dir.path(),
            dir.path().join(".vikram"),
            SandboxProfile::Off,
        )
        .await
        .expect("app opens");

        let doctor = AppDoctorProvider::new(&app);
        let checks = doctor.doctor_checks().await.expect("doctor checks");
        assert!(checks.iter().any(|c| c.name == "workspace"));
        assert!(checks.iter().any(|c| c.name == "sqlite"));
        assert!(checks.iter().any(|c| c.name == "memory"));

        let goal = vikram_loop::goal::GoalState::new("goal-inspect", "tests pass");
        vikram_loop::goal::save_session_goal(&app.store, "ses-inspect", &goal)
            .await
            .expect("goal saved");
        let inspector = AppRuntimeInspectorProvider::new(&app);
        let snapshot = inspector
            .runtime_inspector_snapshot()
            .await
            .expect("inspector snapshot");
        assert!(
            snapshot
                .entries
                .iter()
                .any(|e| e.surface == TuiRuntimeSurface::Goals && e.detail.contains("tests pass"))
        );
        assert!(
            snapshot
                .entries
                .iter()
                .any(|e| e.surface == TuiRuntimeSurface::Skills)
        );
        assert!(
            snapshot
                .entries
                .iter()
                .any(|e| e.surface == TuiRuntimeSurface::BackgroundTasks)
        );
        assert!(
            snapshot
                .entries
                .iter()
                .any(|e| e.surface == TuiRuntimeSurface::Memory)
        );
        app.shutdown().await;
    }

    #[test]
    fn build_run_prompt_errors_on_missing_or_empty_input() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("missing.txt");
        let err = build_run_prompt_with_stdin("hi", &[missing], &mut &b""[..])
            .expect_err("missing file must fail");
        assert!(
            err.to_string().contains("failed reading prompt file"),
            "{err}"
        );

        let err = build_run_prompt_with_stdin("-", &[], &mut &b"  \n"[..])
            .expect_err("empty stdin must fail");
        assert!(err.to_string().contains("stdin was empty"), "{err}");
    }

    #[tokio::test]
    async fn resolve_run_session_honors_explicit_and_continue() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let fresh = resolve_run_session(&store, None, false).await.unwrap();
        assert!(fresh.starts_with("run-"), "got: {fresh}");
        assert_eq!(
            resolve_run_session(&store, Some("ses-x".into()), false)
                .await
                .unwrap(),
            "ses-x"
        );
        assert_eq!(
            resolve_run_session(&store, Some("ses-x".into()), true)
                .await
                .unwrap(),
            "ses-x"
        );

        let err = resolve_run_session(&store, None, true)
            .await
            .expect_err("continue without any session must fail");
        assert!(err.to_string().contains("no prior session"), "{err}");

        store
            .append_event("ses-old", 0, 1_000, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .append_event("ses-new", 0, 2_000, &EventMsg::TurnStarted)
            .await
            .unwrap();
        assert_eq!(
            resolve_run_session(&store, None, true).await.unwrap(),
            "ses-new"
        );
    }

    #[test]
    fn stream_json_projection_uses_stable_types_and_monotonic_sequence() {
        use crate::stream_json::{StreamJsonEmitter, event_type_name};
        use vikram_kernel::Event;

        let mut emitter = StreamJsonEmitter::new(Vec::new());
        emitter
            .emit_event(&Event {
                seq: 41,
                session_id: "ses-1".into(),
                epoch: 0,
                ts_ms: 1_700_000_000_000,
                msg: EventMsg::TurnStarted,
            })
            .unwrap();
        emitter
            .emit_event(&Event {
                seq: 42,
                session_id: "ses-1".into(),
                epoch: 0,
                ts_ms: 1_700_000_000_001,
                msg: EventMsg::TextDelta {
                    text: "hello".into(),
                },
            })
            .unwrap();
        let report = RunReport {
            session_id: "ses-1".into(),
            outcome: Some(TurnOutcome::Completed),
            text: "hello".into(),
            usage: TokenUsage::default(),
            ..RunReport::default()
        };
        emitter
            .emit_terminal(
                &report,
                crate::stream_json::TerminalStatus::Succeeded,
                1_700_000_000_002,
            )
            .unwrap();

        assert_eq!(event_type_name(&EventMsg::TurnStarted), "turn.started");
        assert_eq!(
            event_type_name(&EventMsg::TextDelta { text: "x".into() }),
            "text.delta"
        );
        assert_eq!(
            event_type_name(&EventMsg::ToolCallStarted {
                call_id: "c".into(),
                tool: "fs.read".into(),
                effect_class: "read".into(),
                summary: None,
                input_preview: None,
            }),
            "tool.started"
        );

        let output = String::from_utf8(emitter.into_inner()).unwrap();
        let lines: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["schemaVersion"], 1);
        assert_eq!(lines[0]["sequence"], 1);
        assert_eq!(lines[1]["sequence"], 2);
        assert_eq!(lines[2]["sequence"], 3);
        assert_eq!(lines[2]["type"], "run.completed");
        assert_eq!(lines[2]["status"], "succeeded");
        assert_eq!(lines[2]["result"], report.to_json());
        assert_eq!(lines[2]["result"]["session_id"], "ses-1");
        assert_eq!(lines[2]["result"]["outcome"], "completed");
    }

    #[test]
    fn stream_json_terminal_includes_safety_and_verification_provenance() {
        use crate::stream_json::{StreamJsonEmitter, TerminalStatus};

        let mut emitter = StreamJsonEmitter::new(Vec::new());
        emitter
            .emit_terminal(
                &RunReport::default(),
                TerminalStatus::Succeeded,
                1_700_000_000_002,
            )
            .unwrap();

        let output = String::from_utf8(emitter.into_inner()).unwrap();
        let terminal: serde_json::Value =
            serde_json::from_str(output.lines().next().unwrap()).unwrap();
        assert_eq!(terminal["safety"]["outcome"], "no_safety_signal");
        assert_eq!(
            terminal["safety"]["stuck_signal_counts"]["repeating_action"],
            0
        );
        assert_eq!(terminal["safety"]["veto_reasons"], serde_json::json!([]));
        assert!(terminal.get("verification_provenance").is_some());
        assert!(terminal["verification_provenance"].is_null());
        assert_eq!(terminal["result"]["safety"], terminal["safety"]);
        assert_eq!(
            terminal["result"]["verification_provenance"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn run_output_format_resolution_keeps_json_as_an_alias() {
        assert_eq!(
            resolve_run_output_format(None, false).unwrap(),
            RunOutputFormat::Text
        );
        assert_eq!(
            resolve_run_output_format(None, true).unwrap(),
            RunOutputFormat::Json
        );
        assert_eq!(
            resolve_run_output_format(Some(RunOutputFormat::Json), true).unwrap(),
            RunOutputFormat::Json
        );
        assert_eq!(
            resolve_run_output_format(Some(RunOutputFormat::StreamJson), false).unwrap(),
            RunOutputFormat::StreamJson
        );
        let conflict = resolve_run_output_format(Some(RunOutputFormat::StreamJson), true)
            .expect_err("--json must not silently override another format");
        assert!(conflict.contains("--output-format json"), "{conflict}");
        assert_eq!(RunOutputFormat::StreamJson.as_str(), "stream-json");
    }

    #[test]
    fn terminal_status_maps_outcomes_to_stable_names() {
        use crate::stream_json::TerminalStatus;

        assert_eq!(
            TerminalStatus::for_outcome(Some(&TurnOutcome::Completed), false),
            TerminalStatus::Succeeded
        );
        assert_eq!(
            TerminalStatus::for_outcome(Some(&TurnOutcome::Cancelled), false),
            TerminalStatus::Cancelled
        );
        assert_eq!(
            TerminalStatus::for_outcome(
                Some(&TurnOutcome::BudgetExhausted {
                    reason: "max_steps reached".into(),
                }),
                false,
            ),
            TerminalStatus::LimitExceeded
        );
        assert_eq!(
            TerminalStatus::for_outcome(Some(&TurnOutcome::Refused), false),
            TerminalStatus::Refused
        );
        assert_eq!(
            TerminalStatus::for_outcome(
                Some(&TurnOutcome::Failed {
                    error: "boom".into(),
                }),
                false,
            ),
            TerminalStatus::Failed
        );
        assert_eq!(
            TerminalStatus::for_outcome(None, true),
            TerminalStatus::TimedOut
        );
        assert_eq!(TerminalStatus::TimedOut.as_str(), "timed_out");
    }

    #[test]
    fn exit_policy_publishes_the_complete_code_taxonomy() {
        use crate::exit_policy::{ExitCode, exit_code_for_error, exit_code_for_outcome};
        use vikram_loop::{LoopError, ProviderError};

        assert_eq!(ExitCode::Success.code(), 0);
        assert_eq!(ExitCode::InvalidInvocation.code(), 2);
        assert_eq!(ExitCode::ConfigError.code(), 3);
        assert_eq!(ExitCode::RuntimeFailure.code(), 4);
        assert_eq!(ExitCode::Timeout.code(), 6);
        assert_eq!(ExitCode::LimitExceeded.code(), 7);
        assert_eq!(ExitCode::InternalError.code(), 70);
        assert_eq!(ExitCode::Cancelled.code(), 130);
        assert_eq!(ExitCode::BrokenPipe.code(), 141);

        assert_eq!(
            exit_code_for_outcome(Some(&TurnOutcome::Completed), false),
            ExitCode::Success
        );
        assert_eq!(
            exit_code_for_outcome(Some(&TurnOutcome::Cancelled), false),
            ExitCode::Cancelled
        );
        assert_eq!(
            exit_code_for_outcome(
                Some(&TurnOutcome::BudgetExhausted {
                    reason: "max_steps reached".into(),
                }),
                false,
            ),
            ExitCode::LimitExceeded
        );
        assert_eq!(
            exit_code_for_outcome(
                Some(&TurnOutcome::Failed {
                    error: "boom".into(),
                }),
                false,
            ),
            ExitCode::RuntimeFailure
        );
        assert_eq!(
            exit_code_for_outcome(Some(&TurnOutcome::Refused), false),
            ExitCode::RuntimeFailure
        );
        assert_eq!(exit_code_for_outcome(None, true), ExitCode::Timeout);
        assert_eq!(exit_code_for_outcome(None, false), ExitCode::InternalError);

        assert_eq!(
            exit_code_for_error(&OsError::Config("bad config".into())),
            ExitCode::ConfigError
        );
        assert_eq!(
            exit_code_for_error(&OsError::Loop(LoopError::Provider(ProviderError::Stream(
                "boom".into(),
            )))),
            ExitCode::ConfigError
        );
        assert_eq!(
            exit_code_for_error(&OsError::Json(
                serde_json::from_str::<serde_json::Value>("{").unwrap_err()
            )),
            ExitCode::InternalError
        );
        assert_eq!(
            exit_code_for_error(&OsError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            ))),
            ExitCode::BrokenPipe
        );
    }

    #[test]
    fn run_report_json_includes_session_outcome_text_and_usage() {
        let report = RunReport {
            session_id: "run-abc".into(),
            outcome: Some(TurnOutcome::Completed),
            text: "answer".into(),
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 3,
                cache_read_tokens: 2,
                cache_write_tokens: 1,
            },
            ..RunReport::default()
        };
        let json = report.to_json();
        assert_eq!(json["session_id"], "run-abc");
        assert_eq!(json["outcome"], "completed");
        assert_eq!(json["text"], "answer");
        assert_eq!(json["usage"]["input_tokens"], 10);
        assert_eq!(json["usage"]["output_tokens"], 5);
        assert_eq!(json["total_input_tokens"], 13);
        assert_eq!(json["total_output_tokens"], 8);
        assert_eq!(json["total_tokens"], 21);
        assert!(json["cache_read_rate_pct"].is_number());
        assert_eq!(json["pricing_model"], serde_json::Value::Null);
        assert_eq!(json["estimated_cost_usd"], serde_json::Value::Null);

        let failed = RunReport {
            outcome: Some(TurnOutcome::Failed {
                error: "boom".into(),
            }),
            ..RunReport::default()
        };
        assert_eq!(failed.to_json()["outcome"]["failed"]["error"], "boom");
    }

    #[test]
    fn run_report_cost_estimate_is_additive_and_unpriced_when_model_missing() {
        let mut prices = std::collections::HashMap::new();
        prices.insert(
            "claude-sonnet-4".to_owned(),
            TokenPrice {
                input_per_mtok: 3.0,
                output_per_mtok: 15.0,
                cache_read_per_mtok: Some(0.3),
                cache_write_per_mtok: Some(3.75),
            },
        );
        let mut report = RunReport {
            session_id: "run-priced".into(),
            outcome: Some(TurnOutcome::Completed),
            text: "done".into(),
            usage: TokenUsage {
                input_tokens: 1_000,
                output_tokens: 200,
                reasoning_tokens: 100,
                cache_read_tokens: 2_000,
                cache_write_tokens: 400,
            },
            ..RunReport::default()
        };
        report.apply_cost_estimate(Some("claude-sonnet-4".to_owned()), &prices);
        // 1000 input @3 + 300 output @15 + 2000 cache_read @0.3 + 400 cache_write @3.75.
        let expected =
            1_000.0 / 1e6 * 3.0 + 300.0 / 1e6 * 15.0 + 2_000.0 / 1e6 * 0.3 + 400.0 / 1e6 * 3.75;
        let cost = report.estimated_cost_usd.expect("priced cost");
        assert!(
            (cost - expected).abs() < 1e-12,
            "cost={cost} expected={expected}"
        );
        let json = report.to_json();
        assert_eq!(json["pricing_model"], "claude-sonnet-4");
        assert_eq!(json["estimated_cost_usd"], cost);

        // A configured model without a price entry stays unpriced instead of zero.
        report.apply_cost_estimate(Some("unknown-model".to_owned()), &prices);
        assert_eq!(report.estimated_cost_usd, None);
        let json = report.to_json();
        assert_eq!(json["pricing_model"], "unknown-model");
        assert_eq!(json["estimated_cost_usd"], serde_json::Value::Null);

        // No configured model at all also stays unpriced.
        report.apply_cost_estimate(None, &prices);
        assert_eq!(report.estimated_cost_usd, None);
        assert_eq!(report.to_json()["pricing_model"], serde_json::Value::Null);
    }

    #[test]
    fn run_report_json_includes_safety_and_verification_provenance() {
        let json = RunReport::default().to_json();

        assert_eq!(json["safety"]["outcome"], "no_safety_signal");
        assert_eq!(json["safety"]["stuck_signal_counts"]["repeating_action"], 0);
        assert_eq!(json["safety"]["veto_reasons"], serde_json::json!([]));
        assert!(json.get("verification_provenance").is_some());
        assert!(json["verification_provenance"].is_null());
    }

    #[tokio::test]
    async fn run_telemetry_collector_captures_loop_safety_and_verification_provenance() {
        let mut state = vikram_loop::policy::TurnPolicyState::from_config(
            &vikram_loop::TurnPolicyConfig::default(),
        );
        state.record_veto("operator denied completion".to_owned());
        state.verification_provenance = Some(vikram_loop::policy::VerificationProvenance {
            checker: "cargo-check".to_owned(),
            scope: vec!["/workspace/src/main.rs".to_owned()],
            checked_at_ms: 1_700_000_000_000,
        });
        let collector = RunTelemetryCollector::default();
        collector.on_stop("ses-1", "answer", &state).await.unwrap();

        let mut report = RunReport::default();
        report.apply_telemetry(collector.safety(), collector.verification_provenance());
        let json = report.to_json();

        assert_eq!(json["safety"]["outcome"], "safety_signal_fired");
        assert_eq!(
            json["safety"]["veto_reasons"],
            serde_json::json!(["operator denied completion"])
        );
        assert_eq!(json["verification_provenance"]["checker"], "cargo-check");
        assert_eq!(
            json["verification_provenance"]["scope"],
            serde_json::json!(["/workspace/src/main.rs"])
        );
        assert_eq!(
            json["verification_provenance"]["checked_at_ms"],
            1_700_000_000_000_u64
        );
    }

    #[tokio::test]
    async fn presence_uses_real_app_state_for_ambient_and_talker() {
        let dir = tempfile::TempDir::new().unwrap();
        let app = VikramOsApp::open_kernel_only(
            dir.path(),
            dir.path().join(".vikram"),
            SandboxProfile::Off,
        )
        .await
        .unwrap();

        presence(
            &app,
            "presence-test",
            "what are the workers doing right now?",
            Some("main build failed on cargo test"),
        )
        .await
        .unwrap();

        assert_eq!(app.reflex.promoted_count(), 1);
        assert_eq!(app.reflex.dropped_count(), 0);
        app.shutdown().await;
    }

    fn test_custom_agent(name: &str, mode: AgentMode) -> CustomAgent {
        CustomAgent {
            name: name.to_owned(),
            description: None,
            mode,
            model: None,
            temperature: None,
            top_p: None,
            prompt: None,
            tools: BTreeMap::new(),
            permission: None,
            hidden: false,
            disabled: false,
            steps: None,
            color: None,
            source: None,
            options: BTreeMap::new(),
        }
    }

    #[test]
    fn expand_chat_custom_command_matches_name_and_expands_args() {
        let cmds = vec![crate::custom_commands::CustomSlashCommand {
            name: "review".to_owned(),
            description: "Review code".to_owned(),
            template: "Review $ARGUMENTS carefully.".to_owned(),
            source: PathBuf::from("review.md"),
            agent: Some("plan".to_owned()),
            model: Some("openai/gpt-5#high".to_owned()),
            subagent: Some(false),
        }];
        let agents = AgentRegistry::new();
        let invocation = expand_chat_custom_command("/review src/main.rs", &cmds, &agents).unwrap();
        assert_eq!(invocation.expanded, "Review src/main.rs carefully.");
        // Raw arguments preserve leading/trailing whitespace like OpenCode's parseSlashHead.
        let invocation =
            expand_chat_custom_command("/review   src/main.rs  ", &cmds, &agents).unwrap();
        assert_eq!(invocation.expanded, "Review   src/main.rs   carefully.");
        assert_eq!(invocation.agent.as_deref(), Some("plan"));
        assert!(!invocation.agent_found);
        assert!(!invocation.dispatch_subagent);
        assert_eq!(invocation.subagent, Some(false));
        assert!(
            invocation
                .warnings
                .iter()
                .any(|warning| warning.contains("custom agent `plan` not found")),
            "missing unknown-agent warning: {:?}",
            invocation.warnings
        );
        let model = invocation.model.expect("model selection");
        assert_eq!(model.provider_id, "openai");
        assert_eq!(model.model, "gpt-5");
        assert_eq!(model.variant.as_deref(), Some("high"));
        assert!(expand_chat_custom_command("/unknown hi", &cmds, &agents).is_none());
        assert!(expand_chat_custom_command("/reviewing hi", &cmds, &agents).is_none());
    }

    #[test]
    fn custom_agent_registry_helper_discovers_roots_and_overlays_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let workspace = dir.path().join("ws");
        let vikram_home = dir.path().join("vikram-home");
        let opencode_home = dir.path().join("opencode-home");
        std::fs::create_dir_all(workspace.join(".vikram/agents")).unwrap();
        std::fs::create_dir_all(vikram_home.join("agents")).unwrap();
        std::fs::create_dir_all(opencode_home.join("agent")).unwrap();
        std::fs::write(
            workspace.join(".vikram/agents/reviewer.md"),
            "---\ndescription: Project reviewer\nmodel: openai/project-model\n---\nProject prompt",
        )
        .unwrap();
        std::fs::write(
            vikram_home.join("agents/user-helper.md"),
            "---\ndescription: User helper\nmode: all\n---\nUser prompt",
        )
        .unwrap();
        std::fs::write(
            opencode_home.join("agent/opencode-helper.md"),
            "---\ndescription: OpenCode helper\n---\nOpenCode prompt",
        )
        .unwrap();
        std::fs::write(
            vikram_home.join("config.json"),
            r#"{
                "agents": {
                    "reviewer": {
                        "description": "Config reviewer",
                        "mode": "subagent",
                        "model": "anthropic/claude#high",
                        "prompt": "Config reviewer prompt"
                    }
                }
            }"#,
        )
        .unwrap();

        let registry = load_custom_agent_registry_with_roots(
            &workspace,
            Some(&vikram_home),
            Some(&opencode_home),
        )
        .unwrap();
        let reviewer = registry.get("reviewer").expect("reviewer");
        assert_eq!(reviewer.description.as_deref(), Some("Config reviewer"));
        assert_eq!(reviewer.mode, AgentMode::Subagent);
        assert_eq!(
            reviewer.model.as_ref().map(|m| m.as_short()).as_deref(),
            Some("anthropic/claude#high")
        );
        assert_eq!(reviewer.prompt.as_deref(), Some("Config reviewer prompt"));
        assert!(registry.get("user-helper").is_some());
        assert!(registry.get("opencode-helper").is_some());
    }

    #[test]
    fn custom_agent_registry_overlays_trusted_project_config_layers_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let workspace = dir.path().join("ws");
        let vikram_home = dir.path().join("vikram-home");
        std::fs::create_dir_all(workspace.join(".vikram")).unwrap();
        std::fs::create_dir_all(&vikram_home).unwrap();
        std::fs::write(
            workspace.join(".vikram/config.json"),
            r#"{
                "agents": {
                    "project-only": {
                        "description": "Project config agent",
                        "mode": "subagent",
                        "prompt": "Project prompt"
                    }
                }
            }"#,
        )
        .unwrap();

        let untrusted =
            load_custom_agent_registry_with_roots(&workspace, Some(&vikram_home), None).unwrap();
        assert!(
            untrusted.get("project-only").is_none(),
            "untrusted project config must not define agents"
        );

        vikram_runtime::config_layers::set_project_config_trusted(&workspace, &vikram_home, true)
            .unwrap();
        let trusted =
            load_custom_agent_registry_with_roots(&workspace, Some(&vikram_home), None).unwrap();
        let agent = trusted
            .get("project-only")
            .expect("trusted project config agent");
        assert_eq!(agent.mode, AgentMode::Subagent);
        assert_eq!(agent.prompt.as_deref(), Some("Project prompt"));
    }

    #[test]
    fn custom_command_agent_resolves_model_prompt_tools_and_subagent_mode() {
        let mut agent = test_custom_agent("planner", AgentMode::Subagent);
        agent.model = Some(crate::custom_agents::AgentModel {
            provider: "anthropic".to_owned(),
            model: "claude".to_owned(),
            variant: Some("high".to_owned()),
        });
        agent.prompt = Some("You are the planning agent.".to_owned());
        agent.steps = Some(7);
        agent.tools = BTreeMap::from([("*".to_owned(), false), ("read".to_owned(), true)]);
        agent.permission = Some(serde_json::json!({"edit": "deny"}));
        agent.temperature = Some(0.2);
        agent.options = BTreeMap::from([("request".to_owned(), serde_json::json!({}))]);
        let agents = AgentRegistry::from_agents(vec![agent]);
        let commands = vec![crate::custom_commands::CustomSlashCommand {
            name: "plan".to_owned(),
            description: "Plan".to_owned(),
            template: "Plan $ARGUMENTS".to_owned(),
            source: PathBuf::from("plan.md"),
            agent: Some("planner".to_owned()),
            model: None,
            subagent: None,
        }];

        let invocation = expand_chat_custom_command("/plan auth", &commands, &agents).unwrap();
        assert!(invocation.agent_found);
        assert_eq!(invocation.agent_mode, Some(AgentMode::Subagent));
        assert_eq!(invocation.template_expanded, "Plan auth");
        assert!(
            invocation.expanded.contains("You are the planning agent.")
                && invocation.expanded.ends_with("Plan auth")
        );
        let model = invocation.model.clone().expect("agent model fallback");
        assert_eq!(model.provider_id, "anthropic");
        assert_eq!(model.model, "claude");
        assert_eq!(model.variant.as_deref(), Some("high"));
        assert!(invocation.dispatch_subagent);
        assert_eq!(
            invocation.allowed_tools,
            Some(HashSet::from(["fs.read".to_owned()]))
        );
        assert!(
            invocation
                .warnings
                .iter()
                .any(|warning| warning.contains("permissions"))
        );
        assert!(
            invocation
                .warnings
                .iter()
                .any(|warning| warning.contains("sampling parameters"))
        );
        assert!(
            !invocation
                .warnings
                .iter()
                .any(|warning| warning.contains("tool toggles"))
        );

        let workspace = PathBuf::from("/tmp/ws");
        let spec = build_chat_subagent_spec(&invocation, &workspace, Some(99));
        assert_eq!(spec.name, "planner");
        assert_eq!(spec.objective, invocation.expanded);
        assert_eq!(spec.model_hint.as_deref(), Some("anthropic/claude#high"));
        assert_eq!(
            spec.allowed_tools,
            Some(HashSet::from(["fs.read".to_owned()]))
        );
        assert_eq!(spec.writable_roots, vec![workspace]);
        assert!(!spec.use_worktree);
        assert_eq!(spec.max_steps, Some(7));

        // Command model overrides the agent model; explicit subagent: false overrides
        // an agent whose mode is `subagent` (OpenCode `subagent ?? mode === "subagent"`).
        let mut inline_cmd = commands[0].clone();
        inline_cmd.model = Some("openai/gpt-5#low".to_owned());
        inline_cmd.subagent = Some(false);
        let inline = expand_chat_custom_command("/plan auth", &[inline_cmd], &agents).unwrap();
        let model = inline.model.expect("command model wins");
        assert_eq!(model.provider_id, "openai");
        assert_eq!(model.model, "gpt-5");
        assert_eq!(model.variant.as_deref(), Some("low"));
        assert!(!inline.dispatch_subagent);
        assert!(
            inline
                .warnings
                .iter()
                .any(|warning| warning.contains("tool toggles"))
        );
        assert!(inline.expanded.contains("You are the planning agent."));
    }

    #[test]
    fn custom_command_subagent_flag_and_all_mode_rules() {
        let all_agent = test_custom_agent("helper", AgentMode::All);
        let agents = AgentRegistry::from_agents(vec![all_agent]);
        let base = crate::custom_commands::CustomSlashCommand {
            name: "help".to_owned(),
            description: "Help".to_owned(),
            template: "Help $ARGUMENTS".to_owned(),
            source: PathBuf::from("help.md"),
            agent: Some("helper".to_owned()),
            model: None,
            subagent: None,
        };
        let invocation =
            expand_chat_custom_command("/help", std::slice::from_ref(&base), &agents).unwrap();
        assert!(!invocation.dispatch_subagent);
        let mut forced = base.clone();
        forced.subagent = Some(true);
        let invocation = expand_chat_custom_command("/help", &[forced], &agents).unwrap();
        assert!(invocation.dispatch_subagent);
        let spec = build_chat_subagent_spec(&invocation, Path::new("/tmp/ws"), Some(12));
        assert_eq!(spec.max_steps, Some(12));
    }

    #[test]
    fn custom_agent_tools_map_conversion_handles_wildcards_and_deny_maps() {
        let mut agent = test_custom_agent("tools", AgentMode::Subagent);
        // Unknown/empty map leaves the parent tool access untouched.
        assert_eq!(
            derive_custom_agent_allowed_tools(Some(&agent)),
            (None, vec![])
        );

        agent.tools = BTreeMap::from([("*".to_owned(), false)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::new()));
        assert!(warnings.is_empty());

        agent.tools = BTreeMap::from([
            ("*".to_owned(), false),
            ("read".to_owned(), true),
            ("write".to_owned(), false),
        ]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::from(["fs.read".to_owned()])));
        assert!(warnings.is_empty());

        agent.tools = BTreeMap::from([("*".to_owned(), true), ("write".to_owned(), false)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, None);
        assert!(warnings.iter().any(|warning| warning.contains("write")));
        assert!(warnings.iter().any(|warning| warning.contains("fs.write")));

        agent.tools = BTreeMap::from([("read".to_owned(), true), ("write".to_owned(), false)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, None);
        assert!(warnings.iter().any(|warning| warning.contains("write")));

        agent.tools = BTreeMap::from([("*".to_owned(), true)]);
        assert_eq!(
            derive_custom_agent_allowed_tools(Some(&agent)),
            (None, vec![])
        );
        assert_eq!(derive_custom_agent_allowed_tools(None), (None, vec![]));
    }

    #[test]
    fn custom_agent_tools_map_opencode_keys_to_registered_vikram_names() {
        let mut agent = test_custom_agent("mapper", AgentMode::Subagent);
        agent.tools = BTreeMap::from([
            ("*".to_owned(), false),
            ("read".to_owned(), true),
            ("edit".to_owned(), true),
            ("write".to_owned(), true),
            ("patch".to_owned(), true),
            ("glob".to_owned(), true),
            ("grep".to_owned(), true),
            ("bash".to_owned(), true),
            ("webfetch".to_owned(), true),
            ("websearch".to_owned(), true),
            ("task".to_owned(), true),
            ("question".to_owned(), true),
            ("skill".to_owned(), true),
        ]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(
            allowed,
            Some(HashSet::from([
                "fs.read".to_owned(),
                "fs.edit".to_owned(),
                "fs.write".to_owned(),
                "fs.patch".to_owned(),
                "search.glob".to_owned(),
                "search.grep".to_owned(),
                "shell.run".to_owned(),
                "web.fetch".to_owned(),
                "web.search".to_owned(),
                "subagent.spawn".to_owned(),
                "ask.user".to_owned(),
                "skill".to_owned(),
                "skills.list".to_owned(),
                "skills.read".to_owned(),
            ]))
        );
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn custom_agent_tools_map_reports_unsupported_unknown_approximate_and_denies() {
        let mut agent = test_custom_agent("reporter", AgentMode::Subagent);

        // Approximate OpenCode todo mapping is real (`plan.update`) but warned.
        agent.tools = BTreeMap::from([("*".to_owned(), false), ("todowrite".to_owned(), true)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::from(["plan.update".to_owned()])));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("todowrite") && warning.contains("plan.update"))
        );

        // Known OpenCode keys with no registered Vikram counterpart warn and are omitted.
        agent.tools = BTreeMap::from([("*".to_owned(), false), ("todoread".to_owned(), true)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::new()));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("todoread") && warning.contains("omitted"))
        );

        // Explicit registered names and dynamic MCP/plugin names pass through.
        agent.tools = BTreeMap::from([
            ("*".to_owned(), false),
            ("fs.read".to_owned(), true),
            ("plan_steps".to_owned(), true),
            ("mcp.demo.ping".to_owned(), true),
            ("plugin.custom.echo".to_owned(), true),
        ]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(
            allowed,
            Some(HashSet::from([
                "fs.read".to_owned(),
                "plan_steps".to_owned(),
                "mcp.demo.ping".to_owned(),
                "plugin.custom.echo".to_owned(),
            ]))
        );
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        // Unknown non-dotted keys still pass through (plugin tools can have any name)
        // but are reported instead of silently accepted.
        agent.tools = BTreeMap::from([("*".to_owned(), false), ("my_tool".to_owned(), true)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::from(["my_tool".to_owned()])));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("my_tool") && warning.contains("verbatim"))
        );

        // Unknown dotted names also pass through with a warning instead of being
        // silently accepted as built-ins.
        agent.tools = BTreeMap::from([("*".to_owned(), false), ("made.up".to_owned(), true)]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::from(["made.up".to_owned()])));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("made.up") && warning.contains("verbatim"))
        );

        // Explicit deny wins when an alias and its target conflict.
        agent.tools = BTreeMap::from([
            ("*".to_owned(), false),
            ("read".to_owned(), true),
            ("fs.read".to_owned(), false),
        ]);
        let (allowed, warnings) = derive_custom_agent_allowed_tools(Some(&agent));
        assert_eq!(allowed, Some(HashSet::new()));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("fs.read") && warning.contains("deny wins"))
        );
    }

    #[test]
    fn opencode_agent_tool_map_targets_exist_in_core_registry() {
        let registry = vikram_loop::ToolRegistry::new();
        let _proc_mgr = vikram_tools::register_core_tools_with_handles(
            &registry,
            false,
            SandboxProfile::Off,
            None,
        );
        for (opencode_key, targets) in OPENCODE_AGENT_TOOL_MAP {
            for target in *targets {
                if matches!(
                    *target,
                    "ask.user" | "subagent.spawn" | "skill" | "skills.list" | "skills.read"
                ) {
                    continue;
                }
                assert!(
                    registry.get(target).is_some(),
                    "mapping {opencode_key} -> {target} must name a registered core tool"
                );
            }
        }
    }

    #[test]
    fn prepare_custom_subagent_tool_allowlist_warns_missing_and_constrains_to_parent_lease() {
        let registry = vikram_loop::ToolRegistry::new();
        let _proc_mgr = vikram_tools::register_core_tools_with_handles(
            &registry,
            false,
            SandboxProfile::Off,
            None,
        );
        let root_lease =
            vikram_kernel::CapabilityLease::new_root(0, u64::MAX, None, Vec::new(), false, 2);
        let invocation = |allowed: &[&str]| ChatCustomCommandInvocation {
            name: "tools".to_owned(),
            template_expanded: "inspect".to_owned(),
            expanded: "inspect".to_owned(),
            model: None,
            agent: Some("tools".to_owned()),
            agent_found: true,
            agent_mode: Some(AgentMode::Subagent),
            subagent: None,
            dispatch_subagent: true,
            agent_steps: None,
            allowed_tools: Some(
                allowed
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<HashSet<_>>(),
            ),
            warnings: Vec::new(),
        };

        let mut invocation_root = invocation(&["fs.read", "fs.missing"]);
        prepare_custom_subagent_tool_allowlist(&mut invocation_root, &registry, &root_lease);
        assert!(
            invocation_root
                .warnings
                .iter()
                .any(|warning| warning.contains("fs.missing") && warning.contains("not registered"))
        );
        assert!(
            invocation_root
                .allowed_tools
                .as_ref()
                .is_some_and(
                    |allowed| allowed.contains("fs.read") && allowed.contains("fs.missing")
                )
        );

        let parent_lease = vikram_kernel::CapabilityLease::new_root(
            0,
            u64::MAX,
            Some(HashSet::from(["fs.read".to_owned()])),
            Vec::new(),
            false,
            2,
        );
        let mut invocation_child = invocation(&["fs.read", "fs.write"]);
        prepare_custom_subagent_tool_allowlist(&mut invocation_child, &registry, &parent_lease);
        assert_eq!(
            invocation_child.allowed_tools,
            Some(HashSet::from(["fs.read".to_owned()]))
        );
        assert!(
            invocation_child
                .warnings
                .iter()
                .any(|warning| warning.contains("parent capability lease")
                    && warning.contains("fs.write"))
        );
    }

    #[test]
    fn snapshot_records_persist_and_reload_roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = snapshots_path(dir.path());
        assert!(load_snapshot_records(&path).unwrap().is_empty());

        let first = WorkspaceSnapshotRecord {
            tree_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            label: Some("before-refactor".to_owned()),
            created_ms: 1_700_000_000_001,
        };
        let second = WorkspaceSnapshotRecord {
            tree_sha: "fedcba9876543210fedcba9876543210fedcba98".to_owned(),
            label: None,
            created_ms: 1_700_000_000_002,
        };

        append_snapshot_record(&path, first.clone()).unwrap();
        append_snapshot_record(&path, second.clone()).unwrap();

        let loaded = load_snapshot_records(&path).unwrap();
        assert_eq!(loaded, vec![first, second]);
    }

    #[test]
    fn doctor_diagnostics_report_desktop_binary_and_snapshot_count() {
        let missing = format_desktop_binary_diagnostic(None);
        assert!(missing.contains("missing"), "{missing}");
        assert!(missing.contains("vikram-desktop"), "{missing}");

        let bin_path = PathBuf::from("/usr/local/bin/vikram-desktop");
        let available = format_desktop_binary_diagnostic(Some(&bin_path));
        assert!(available.contains("available"), "{available}");
        assert!(available.contains("vikram-desktop"), "{available}");

        let dir = tempfile::TempDir::new().unwrap();
        let absent = snapshot_store_diagnostic(dir.path());
        assert!(absent.starts_with("0 snapshot(s)"), "{absent}");
        assert!(absent.contains("not present"), "{absent}");

        let path = snapshots_path(dir.path());
        append_snapshot_record(
            &path,
            WorkspaceSnapshotRecord {
                tree_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                label: Some("snap-1".to_owned()),
                created_ms: 1_700_000_000_001,
            },
        )
        .unwrap();
        append_snapshot_record(
            &path,
            WorkspaceSnapshotRecord {
                tree_sha: "fedcba9876543210fedcba9876543210fedcba98".to_owned(),
                label: None,
                created_ms: 1_700_000_000_002,
            },
        )
        .unwrap();

        let present = snapshot_store_diagnostic(dir.path());
        assert!(present.starts_with("2 snapshot(s)"), "{present}");
        assert!(present.contains("snapshots.json"), "{present}");
    }

    #[test]
    fn format_dreamer_health_formats_empty_and_populated_summaries() {
        let empty = vikram_memory::DreamerHealthSummary::default();
        let formatted_empty = format_dreamer_health(&empty);
        assert!(
            formatted_empty.contains("0 episode(s)"),
            "{formatted_empty}"
        );
        assert!(
            formatted_empty.contains("0 consolidated"),
            "{formatted_empty}"
        );
        assert!(formatted_empty.contains("0 pending"), "{formatted_empty}");
        assert!(
            formatted_empty.contains("0 compiled skill(s)"),
            "{formatted_empty}"
        );
        assert!(
            formatted_empty.contains("last_run=never"),
            "{formatted_empty}"
        );

        let populated = vikram_memory::DreamerHealthSummary {
            total_episodes: 5,
            consolidated_count: 3,
            pending_count: 2,
            compiled_skills: 1,
            last_run_ms: Some(1_700_000_000_123),
        };
        let formatted_populated = format_dreamer_health(&populated);
        assert!(
            formatted_populated.contains("5 episode(s) (3 consolidated, 2 pending)"),
            "{formatted_populated}"
        );
        assert!(
            formatted_populated.contains("1 compiled skill(s)"),
            "{formatted_populated}"
        );
        assert!(
            formatted_populated.contains("last_run=1700000000123ms"),
            "{formatted_populated}"
        );
    }

    #[tokio::test]
    async fn dreamer_diagnostic_summarizes_in_memory_store_and_fabric() {
        let memfs_dir = tempfile::TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let fabric = MemoryFabric::open_in_memory(memfs_dir.path())
            .await
            .unwrap();
        let diag = dreamer_diagnostic(&store, &fabric).await;
        assert!(diag.contains("0 episode(s)"), "{diag}");
        assert!(diag.contains("last_run=never"), "{diag}");
        fabric.shutdown().await.unwrap();
    }

    fn run_sandboxed_git(repo_root: &Path, args: &[&str]) {
        let ws_canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Off, false, Vec::new());
        let mut cmd = std::process::Command::new("git");
        cmd.args(args).current_dir(&ws_canon);
        sandbox.wrap_command_enforced(&mut cmd, &ws_canon).unwrap();
        sandbox.apply_scrubbed_env(&mut cmd, &ws_canon);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn capture_turn_snapshot_record_handles_non_repo_and_persists_git_repo() {
        let non_repo = tempfile::TempDir::new().unwrap();
        let data_dir = tempfile::TempDir::new().unwrap();
        assert!(
            capture_turn_snapshot_record(non_repo.path(), data_dir.path(), "turn-1")
                .unwrap()
                .is_none()
        );
        assert!(!snapshots_path(data_dir.path()).exists());

        let repo = tempfile::TempDir::new().unwrap();
        run_sandboxed_git(repo.path(), &["init"]);
        run_sandboxed_git(repo.path(), &["config", "user.email", "test@example.com"]);
        run_sandboxed_git(repo.path(), &["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("README.md"), "hello\n").unwrap();
        run_sandboxed_git(repo.path(), &["add", "README.md"]);
        run_sandboxed_git(repo.path(), &["commit", "-m", "init"]);

        let record = capture_turn_snapshot_record(repo.path(), data_dir.path(), "  turn-1  ")
            .unwrap()
            .expect("git repo should yield snapshot record");
        assert!(record.tree_sha.len() == 40 || record.tree_sha.len() == 64);
        assert_eq!(record.label.as_deref(), Some("turn-1"));

        let loaded = load_snapshot_records(&snapshots_path(data_dir.path())).unwrap();
        assert_eq!(loaded, vec![record]);
    }

    #[test]
    fn run_snapshot_helpers_gate_on_tool_calls_and_format_label() {
        assert!(!should_capture_turn_snapshot(0, true));
        assert!(should_capture_turn_snapshot(1, true));
        assert!(should_capture_turn_snapshot(5, true));
        assert!(!should_capture_turn_snapshot(0, false));
        assert!(!should_capture_turn_snapshot(5, false));

        assert_eq!(format_run_snapshot_label("ses-123"), "run:ses-123");
        assert_eq!(format_run_snapshot_label("  ses-abc  "), "run:ses-abc");
        assert_eq!(format_run_snapshot_label("   "), "run");
    }

    static MCP_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct VikramHomeGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl VikramHomeGuard {
        fn new(home: &Path) -> Self {
            let previous = std::env::var_os("VIKRAM_HOME");
            unsafe { std::env::set_var("VIKRAM_HOME", home) };
            Self { previous }
        }
    }

    impl Drop for VikramHomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => unsafe { std::env::set_var("VIKRAM_HOME", value) },
                None => unsafe { std::env::remove_var("VIKRAM_HOME") },
            }
        }
    }

    #[tokio::test]
    async fn mcp_add_writes_legacy_entries_and_overwrites_previous_fields() {
        let dir = tempfile::TempDir::new().unwrap();
        let app = VikramOsApp::open_kernel_only(
            dir.path(),
            dir.path().join(".vikram"),
            SandboxProfile::Off,
        )
        .await
        .unwrap();
        let path = app.workspace_root.join(".vikram").join("mcp.json");

        let local = McpAddOptions {
            command: Some("  npx  ".to_owned()),
            args: vec!["-y".to_owned(), "server".to_owned()],
            env: vec![
                "TOKEN=a=b".to_owned(),
                "TOKEN=override".to_owned(),
                "OTHER=1".to_owned(),
            ],
            cwd: Some("  subdir  ".to_owned()),
            startup_timeout_ms: Some(100),
            catalog_timeout_ms: Some(200),
            execution_timeout_ms: Some(300),
            protocol: Some("legacy".to_owned()),
            no_codemode: true,
            pool: true,
            transport_type: Some("local".to_owned()),
            ..Default::default()
        };
        mcp_add(&app, "local", &local).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &doc["mcpServers"]["local"];
        assert_eq!(entry["command"], "npx");
        assert_eq!(entry["args"], serde_json::json!(["-y", "server"]));
        assert_eq!(entry["env"]["TOKEN"], "override");
        assert_eq!(entry["env"]["OTHER"], "1");
        assert_eq!(entry["cwd"], "subdir");
        assert_eq!(
            entry["timeout"],
            serde_json::json!({"startup": 100, "catalog": 200, "execution": 300})
        );
        assert_eq!(entry["protocol"], "legacy");
        assert_eq!(entry["codemode"], false);
        assert_eq!(entry["pool"], true);
        assert!(entry.get("type").is_none());
        assert!(entry.get("disabled").is_none());

        let remote = McpAddOptions {
            url: Some(" https://example.test/mcp ".to_owned()),
            headers: vec![
                "Authorization=Bearer token".to_owned(),
                "Authorization=Bearer replaced".to_owned(),
            ],
            timeout_ms: Some(2500),
            protocol: Some("2026-07-28".to_owned()),
            transport_type: Some("http".to_owned()),
            ..Default::default()
        };
        mcp_add(&app, "remote", &remote).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &doc["mcpServers"]["remote"];
        assert_eq!(entry["url"], "https://example.test/mcp");
        assert_eq!(entry["headers"]["Authorization"], "Bearer replaced");
        assert_eq!(entry["timeout"], 2500);
        assert_eq!(entry["protocol"], "2026-07-28");
        assert!(entry.get("codemode").is_none());
        assert!(entry.get("pool").is_none());
        assert!(entry.get("command").is_none());
        assert!(entry.get("args").is_none());
        assert!(entry.get("type").is_none());
        assert!(entry.get("disabled").is_none());

        let overwrite = McpAddOptions {
            command: Some("bun".to_owned()),
            ..Default::default()
        };
        mcp_add(&app, "local", &overwrite).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &doc["mcpServers"]["local"];
        assert_eq!(entry["command"], "bun");
        assert_eq!(entry["args"], serde_json::json!([]));
        for stale in [
            "env", "cwd", "timeout", "protocol", "codemode", "pool", "type", "disabled",
        ] {
            assert!(
                entry.get(stale).is_none(),
                "stale field `{stale}` remained after overwrite: {entry}"
            );
        }

        app.shutdown().await;
    }

    #[tokio::test]
    async fn mcp_add_validation_errors_leave_config_untouched() {
        let dir = tempfile::TempDir::new().unwrap();
        let app = VikramOsApp::open_kernel_only(
            dir.path(),
            dir.path().join(".vikram"),
            SandboxProfile::Off,
        )
        .await
        .unwrap();
        let path = app.workspace_root.join(".vikram").join("mcp.json");

        let cases: Vec<(&str, McpAddOptions, &str)> = vec![
            (
                "missing transport",
                McpAddOptions::default(),
                "specify either `--command`",
            ),
            (
                "both transports",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    url: Some("https://example.test/mcp".to_owned()),
                    ..Default::default()
                },
                "not both",
            ),
            (
                "remote type with command",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    transport_type: Some("remote".to_owned()),
                    ..Default::default()
                },
                "`--type remote` requires `--url`",
            ),
            (
                "local type with url",
                McpAddOptions {
                    url: Some("https://example.test/mcp".to_owned()),
                    transport_type: Some("local".to_owned()),
                    ..Default::default()
                },
                "`--type local` requires `--command`",
            ),
            (
                "invalid type",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    transport_type: Some("websocket".to_owned()),
                    ..Default::default()
                },
                "invalid `--type`",
            ),
            (
                "env without equals",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    env: vec!["NO_EQUALS".to_owned()],
                    ..Default::default()
                },
                "expected KEY=VALUE",
            ),
            (
                "env empty key",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    env: vec!["=value".to_owned()],
                    ..Default::default()
                },
                "empty key",
            ),
            (
                "header without equals",
                McpAddOptions {
                    url: Some("https://example.test/mcp".to_owned()),
                    headers: vec!["BadHeader".to_owned()],
                    ..Default::default()
                },
                "expected KEY=VALUE",
            ),
            (
                "zero timeout",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    timeout_ms: Some(0),
                    ..Default::default()
                },
                "`--timeout` must be a positive",
            ),
            (
                "zero phase timeout",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    startup_timeout_ms: Some(0),
                    ..Default::default()
                },
                "`--startup-timeout` must be a positive",
            ),
            (
                "mixed timeout flags",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    timeout_ms: Some(100),
                    execution_timeout_ms: Some(200),
                    ..Default::default()
                },
                "cannot be combined with per-phase timeout flags",
            ),
            (
                "invalid protocol",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    protocol: Some("v2".to_owned()),
                    ..Default::default()
                },
                "invalid `--protocol`",
            ),
            (
                "remote arg",
                McpAddOptions {
                    url: Some("https://example.test/mcp".to_owned()),
                    args: vec!["--stdio".to_owned()],
                    ..Default::default()
                },
                "`--arg` is not valid for a remote",
            ),
            (
                "remote env",
                McpAddOptions {
                    url: Some("https://example.test/mcp".to_owned()),
                    env: vec!["A=1".to_owned()],
                    ..Default::default()
                },
                "`--env` is not valid for a remote",
            ),
            (
                "remote cwd",
                McpAddOptions {
                    url: Some("https://example.test/mcp".to_owned()),
                    cwd: Some("sub".to_owned()),
                    ..Default::default()
                },
                "`--cwd` is not valid for a remote",
            ),
            (
                "local header",
                McpAddOptions {
                    command: Some("node".to_owned()),
                    headers: vec!["X-Test=1".to_owned()],
                    ..Default::default()
                },
                "`--header` is not valid for a local",
            ),
        ];

        for (label, opts, expected) in cases {
            let err = mcp_add(&app, "server", &opts).expect_err(label);
            let message = err.to_string();
            assert!(message.contains(expected), "{label}: {message}");
            assert!(
                !path.exists(),
                "{label}: validation failure must not create mcp.json"
            );
        }

        let err = mcp_add(
            &app,
            "../escape",
            &McpAddOptions {
                command: Some("node".to_owned()),
                ..Default::default()
            },
        )
        .expect_err("unsafe name must fail");
        assert!(err.to_string().contains("invalid MCP server name"), "{err}");
        assert!(!path.exists());

        app.shutdown().await;
    }

    #[tokio::test]
    async fn mcp_trust_untrust_and_list_handle_markers_and_missing_paths() {
        let _lock = MCP_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let _guard = VikramHomeGuard::new(&home);
        let app = VikramOsApp::open_kernel_only(&ws, ws.join(".vikram"), SandboxProfile::Off)
            .await
            .unwrap();

        assert!(!workspace_mcp_trusted(&ws, &home));
        mcp_trust(&app, None).unwrap();
        assert!(workspace_mcp_trusted(&ws, &home));

        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        mcp_trust(&app, Some(other.to_str().unwrap())).unwrap();
        assert!(workspace_mcp_trusted(&other, &home));
        assert!(workspace_mcp_trusted(&ws, &home));

        mcp_untrust(&app, None).unwrap();
        assert!(!workspace_mcp_trusted(&ws, &home));
        assert!(workspace_mcp_trusted(&other, &home));

        let missing = dir.path().join("does-not-exist");
        let err = mcp_trust(&app, Some(missing.to_str().unwrap()))
            .expect_err("missing workspace path must fail");
        assert!(
            err.to_string().contains("cannot resolve workspace path"),
            "{err}"
        );
        assert!(workspace_mcp_trusted(&other, &home));

        mcp_untrust(&app, Some(other.to_str().unwrap())).unwrap();
        assert!(!workspace_mcp_trusted(&other, &home));

        // Empty configs still succeed without connecting to anything.
        mcp_list(&app, true).await.unwrap();
        mcp_list(&app, false).await.unwrap();

        app.shutdown().await;
    }

    #[test]
    fn build_pooled_mcp_servers_maps_healthy_and_failed_statuses() {
        assert!(build_pooled_mcp_servers(&[]).is_empty());

        let statuses = vec![
            McpServerStatus {
                name: "filesystem".to_owned(),
                transport_kind: "stdio",
                tool_count: 4,
                error: None,
            },
            McpServerStatus {
                name: "github".to_owned(),
                transport_kind: "http",
                tool_count: 0,
                error: Some("connection refused".to_owned()),
            },
        ];

        assert_eq!(
            build_pooled_mcp_servers(&statuses),
            vec![
                PooledMcpServer {
                    name: "filesystem".to_owned(),
                    transport: "stdio".to_owned(),
                    healthy: true,
                    tool_count: 4,
                    last_ping_ms: None,
                },
                PooledMcpServer {
                    name: "github".to_owned(),
                    transport: "http".to_owned(),
                    healthy: false,
                    tool_count: 0,
                    last_ping_ms: None,
                },
            ]
        );
    }

    #[test]
    fn turn_event_filter_skips_other_turns_until_own_prompt_matches() {
        let prompt = |text: &str| vikram_kernel::Event {
            session_id: "companion".to_owned(),
            epoch: 0,
            seq: 1,
            ts_ms: 0,
            msg: EventMsg::UserPrompt {
                text: text.to_owned(),
            },
        };
        let delta = vikram_kernel::Event {
            session_id: "companion".to_owned(),
            epoch: 0,
            seq: 2,
            ts_ms: 0,
            msg: EventMsg::TextDelta {
                text: "stale".to_owned(),
            },
        };
        let mut seen = false;
        assert!(!event_belongs_to_own_turn(
            &prompt("[Companion startup] greet"),
            "companion",
            "Hello",
            &mut seen
        ));
        assert!(!event_belongs_to_own_turn(
            &delta,
            "companion",
            "Hello",
            &mut seen
        ));
        assert!(event_belongs_to_own_turn(
            &prompt(" Hello "),
            "companion",
            "Hello",
            &mut seen
        ));
        assert!(seen);
        assert!(event_belongs_to_own_turn(
            &delta,
            "companion",
            "Hello",
            &mut seen
        ));
        assert!(!event_belongs_to_own_turn(
            &delta, "other", "Hello", &mut seen
        ));
    }

    #[test]
    fn preroll_tail_detects_sustained_speech_but_not_silence() {
        assert!(!preroll_tail_has_speech(&vec![0i16; 16_000]));
        let mut audio = vec![0i16; 4_000];
        audio.extend((0..8_000).map(|i| ((i as f64 * 0.08).sin() * 16_000.0) as i16));
        assert!(preroll_tail_has_speech(&audio));
    }

    #[test]
    fn default_piper_voice_respects_custom_and_non_english_voice_config() {
        use vikram_voice::VoiceConfig;
        let mut cfg = VoiceConfig::default();
        assert!(should_install_default_piper_voice(&cfg));
        cfg.tts_language = Some("hi".to_owned());
        assert!(!should_install_default_piper_voice(&cfg));
        cfg.tts_language = Some("en-GB".to_owned());
        let dir = tempfile::TempDir::new().unwrap();
        let custom = dir.path().join("hi_IN-custom.onnx");
        std::fs::write(&custom, b"x").unwrap();
        cfg.tts_voice = Some(custom);
        assert!(!should_install_default_piper_voice(&cfg));
        cfg.tts_voice = Some(dir.path().join("missing.onnx"));
        assert!(should_install_default_piper_voice(&cfg));
    }

    #[test]
    fn default_tinyasr_voice_installs_only_for_missing_tinyasr_files() {
        use vikram_voice::{AsrEngineChoice, VoiceConfig};
        let dir = tempfile::TempDir::new().unwrap();
        let config = VoiceConfig {
            asr_engine: AsrEngineChoice::TinyAsr,
            models_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        assert!(should_install_default_tinyasr_voice(&config));

        let wavo = VoiceConfig {
            asr_engine: AsrEngineChoice::Wavo,
            ..config.clone()
        };
        assert!(!should_install_default_tinyasr_voice(&wavo));
        let cactus = VoiceConfig {
            asr_engine: AsrEngineChoice::Cactus,
            ..config.clone()
        };
        assert!(!should_install_default_tinyasr_voice(&cactus));

        let tiny = dir.path().join("tinyasr");
        std::fs::create_dir_all(&tiny).unwrap();
        for spec in vikram_voice::TINYASR_FILES {
            std::fs::write(tiny.join(spec.file_name), b"x").unwrap();
        }
        assert!(!should_install_default_tinyasr_voice(&config));
    }

    #[test]
    fn wake_word_strips_optional_greeting_and_requires_exact_word() {
        assert!(matches!(
            split_wake_word("Vikram", "vikram"),
            WakeMatch::Bare
        ));
        assert!(matches!(
            split_wake_word("Hey Vikram, what time is it?", "vikram"),
            WakeMatch::Addressed(rest) if rest == "what time is it?"
        ));
        assert!(matches!(
            split_wake_word("Vikram reminder", "vikram"),
            WakeMatch::Addressed(rest) if rest == "reminder"
        ));
        assert!(matches!(
            split_wake_word("vikramesh is here", "vikram"),
            WakeMatch::None
        ));
        assert!(matches!(
            split_wake_word("hello there", "vikram"),
            WakeMatch::None
        ));
        // Fuzzy variants produced by small acoustic models still address the companion, while a
        // longer word that merely starts with the wake word is still ignored.
        assert!(matches!(
            split_wake_word("Hey vikramm, open the pod bay doors", "vikram"),
            WakeMatch::Addressed(rest) if rest == "open the pod bay doors"
        ));
        assert!(matches!(
            split_wake_word("vikrum reminder", "vikram"),
            WakeMatch::Addressed(rest) if rest == "reminder"
        ));
        assert!(matches!(
            split_wake_word("vi kram", "vikram"),
            WakeMatch::Bare
        ));
        assert!(matches!(
            split_wake_word("tell me about vikram", "vikram"),
            WakeMatch::None
        ));
    }

    #[test]
    fn acoustic_wake_fallback_arms_or_seeds_pending_input() {
        let eot = vikram_voice::EotPredictor::with_eagerness(
            vikram_voice::EotEagerness::parse("balanced").unwrap_or_default(),
        );
        let hit = |rest: &str| vikram_voice::wake::BurstWake {
            heard: format!("vikram {rest}"),
            hit: vikram_voice::wake::WakeHit {
                phrase: "vikram".into(),
                rest: rest.into(),
                score: 1.0,
            },
            peak_rms: 0.2,
            duration_secs: 1.0,
        };

        let mut pending = String::new();
        let mut armed = false;
        let mut speech = 0u64;
        let mut silence = 0u64;
        assert!(apply_acoustic_wake(
            vec![hit("")],
            true,
            &mut pending,
            &mut armed,
            &mut speech,
            &mut silence,
            &eot,
        ));
        assert!(armed, "a bare wake burst arms the gate");
        assert!(pending.is_empty());
        assert_eq!(speech, 0);

        let mut pending = String::new();
        let mut armed = false;
        let mut speech = 0u64;
        let mut silence = 0u64;
        assert!(apply_acoustic_wake(
            vec![hit("open the door")],
            true,
            &mut pending,
            &mut armed,
            &mut speech,
            &mut silence,
            &eot,
        ));
        assert!(armed);
        assert_eq!(pending, "open the door");
        assert_eq!(speech, eot.config().min_speech_ms);
        assert_eq!(silence, eot.config().normal_silence_ms);

        let mut pending = String::new();
        let mut armed = false;
        let mut speech = 0u64;
        let mut silence = 0u64;
        assert!(!apply_acoustic_wake(
            vec![hit("open the door")],
            false,
            &mut pending,
            &mut armed,
            &mut speech,
            &mut silence,
            &eot,
        ));
        assert!(!armed);
        assert!(pending.is_empty());
    }

    #[test]
    fn companion_text_routes_complete_sentences_before_prompt_finishes() {
        let mut reply_stream = vikram_voice::ReplyStream::new();
        let mut splitter = vikram_voice::SpeechSplitter::new();
        let first = push_companion_text(
            &mut reply_stream,
            &mut splitter,
            "First sentence is ready. Sec",
        );
        assert_eq!(first, vec!["First sentence is ready."]);
        let continuation = push_companion_text(&mut reply_stream, &mut splitter, "ond one is here");
        assert!(continuation.is_empty());
        let tail = flush_companion_text(&mut reply_stream, &mut splitter);
        assert_eq!(tail, vec!["Second one is here"]);
    }

    #[test]
    fn streaming_chunk_sender_delivers_chunks_then_end_marker() {
        let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
        let mut input = StreamingChunkSender::new(tx);
        assert!(input.send_chunk("First sentence.".into()));
        assert!(input.send_chunk("Second sentence.".into()));
        input.finish();
        assert_eq!(rx.recv().unwrap(), Some("First sentence.".to_owned()));
        assert_eq!(rx.recv().unwrap(), Some("Second sentence.".to_owned()));
        assert_eq!(rx.recv().unwrap(), None);
        assert!(rx.recv().is_err(), "sender must be dropped after finish");
        assert!(!input.send_chunk("After end.".into()));
        input.finish();
    }

    #[test]
    fn streaming_chunk_sender_handles_receiver_disconnect() {
        let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
        let mut input = StreamingChunkSender::new(tx);
        drop(rx);
        assert!(!input.send_chunk("Lost sentence.".into()));
        assert!(!input.send_chunk("Another lost sentence.".into()));
        input.finish();
    }

    #[test]
    fn streaming_speaker_cancel_cancels_token_and_ends_worker_input() {
        let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
        let token = vikram_voice::CancelToken::new();
        let mut speaker = StreamingSpeaker {
            input: StreamingChunkSender::new(tx),
            tts_cancel: token.clone(),
            handle: None,
        };
        assert!(speaker.send_chunk("Still queued.".into()));
        speaker.cancel();
        assert!(token.is_cancelled());
        assert_eq!(rx.recv().unwrap(), Some("Still queued.".to_owned()));
        assert_eq!(
            rx.recv().unwrap(),
            None,
            "cancel must deliver the end marker"
        );
        assert!(!speaker.has_handle());
        speaker.finish_input();
    }

    #[test]
    fn find_companion_ui_bin_resolves_exe_dir_then_path_without_legacy_fallback() {
        let unique = format!(
            "vikram-companion-ui-select-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&unique);
        let exe_dir = root.join("exe");
        let path_dir = root.join("path");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();

        // Nothing installed -> None.
        assert_eq!(
            find_companion_ui_bin(Some(&exe_dir), Some(path_dir.as_os_str())),
            None
        );

        // Legacy binaries never satisfy the lookup.
        assert_eq!(
            find_companion_ui_bin(Some(&exe_dir), Some(path_dir.as_os_str())),
            None
        );

        // PATH hit when the exe dir has no companion UI binary.
        let path_bin = path_dir.join("vikram-companion-ui");
        std::fs::write(&path_bin, b"").unwrap();
        assert_eq!(
            find_companion_ui_bin(Some(&exe_dir), Some(path_dir.as_os_str())),
            Some(path_bin.clone())
        );
        assert_eq!(
            find_companion_ui_bin(None, Some(path_dir.as_os_str())),
            Some(path_bin)
        );

        // Exe-dir hit wins over PATH.
        let exe_bin = exe_dir.join("vikram-companion-ui");
        std::fs::write(&exe_bin, b"").unwrap();
        assert_eq!(
            find_companion_ui_bin(Some(&exe_dir), Some(path_dir.as_os_str())),
            Some(exe_bin.clone())
        );

        // Missing in both dirs -> None (no fallback).
        std::fs::remove_file(&exe_bin).unwrap();
        std::fs::remove_file(&path_dir.join("vikram-companion-ui")).unwrap();
        assert_eq!(
            find_companion_ui_bin(Some(&exe_dir), Some(path_dir.as_os_str())),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
