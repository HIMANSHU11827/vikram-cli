//! Full 4-Plane scoped runtime container (`VikramOsApp`) wiring Kernel, Loop,
//! Tools, Memory, Hive, Presence, Gateway, and Wasm plugins without globals.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use serde_json::Value;
use vikram_contracts::cactus_plugin::{CactusMode, CactusPluginConfig, plugin_status};
use vikram_gateway_v2::GatewayState;
use vikram_hive::{
    BotListTool, BotRegistry, BotRunTool, HiveMessageTool, HiveRegistry, HiveStatusTool,
    SubagentSpawnTool,
};
use vikram_kernel::{CapabilityLease, EventBus, KernelStore, Op, SharedBeliefStore, Submission};
use vikram_loop::{
    AskUserTool, ChatMessage, CoordinatorConfig, FileStampTracker, LcmManager, LoopError, LoopHook,
    PathLockTable, PendingQuestionRegistry, PermissionPolicy, PermissionPosture, PermissionRule,
    Provider, ReasoningMode, SavedPermissionStore, SessionCoordinator, ToolRegistry, ToolSource,
    TurnPolicyConfig, VerifyRunner, load_instruction_ladder,
};
use vikram_memory::MemoryFabric;
use vikram_presence::{GumStore, PetStateMachine, ReflexRouter, TalkerEngine};
use vikram_providers::vikram_home_dir;
use vikram_sandbox::SandboxProfile;
use vikram_tools::{
    ProcessManager, SkillLoader, SkillSummary, WasmPluginHost, WebSearchTool,
    register_core_tools_with_handles,
};

use crate::cron::{
    CronCreateTool, CronDeleteTool, CronListTool, CronRegistry, CronRunNowTool, CronToggleTool,
    CronUpdateTool, spawn_scheduler,
};
use crate::extensions::{
    PluginServices, SkillsListTool, SkillsReadTool, collect_plugin_services, discover_skills,
    filter_quarantined_skills, format_skills_prefix, load_verified_plugins, register_plugin_tools,
    reload_verified_plugins,
};
use crate::formatter::FormatterHook;
use crate::mcp_client::{McpClientManager, McpServerStatus};
use crate::memory_tools::{
    MemoryAssertTool, MemoryForgetTool, MemoryNoteTool, MemorySearchTool, workspace_memory_scope,
};
use crate::runtime::{
    KernelBase, Result, companion_persona, extend_context_prefix, memory_files_block,
    unified_identity_prefix,
};
use crate::skill_compile::SkillCompileTool;
use crate::skills_service::{SkillService, SkillTool, SkillsDiffHook};
use crate::verify::{CargoCheckRunner, CommandGoalCheckRunner};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DreamSessionState {
    in_flight: bool,
    pending: bool,
}

#[derive(Debug, Default)]
struct DreamScheduler {
    sessions: Mutex<HashMap<String, DreamSessionState>>,
    handles: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl DreamScheduler {
    fn new() -> Self {
        Self::default()
    }

    async fn schedule<F, Fut>(this: &Arc<Self>, session_id: String, make_run: F)
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let should_spawn = {
            let mut sessions = this.sessions.lock().await;
            let state = sessions.entry(session_id.clone()).or_default();
            if state.in_flight {
                state.pending = true;
                false
            } else {
                state.in_flight = true;
                state.pending = false;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let make_run = Arc::new(make_run);
        let sid = session_id.clone();
        let scheduler = Arc::clone(this);
        let handle = tokio::spawn(async move {
            loop {
                make_run(sid.clone()).await;
                let mut sessions = scheduler.sessions.lock().await;
                let Some(state) = sessions.get_mut(&sid) else {
                    break;
                };
                if state.pending {
                    state.pending = false;
                    // keep in_flight true and run one coalesced rerun
                    drop(sessions);
                    continue;
                }
                sessions.remove(&sid);
                break;
            }
        });

        let mut handles = this.handles.lock().await;
        handles.retain(|_, h| !h.is_finished());
        if let Some(old) = handles.insert(session_id, handle)
            && !old.is_finished()
        {
            warn!("dream scheduler replaced an unexpectedly active handle");
            old.abort();
        }
    }

    async fn shutdown(&self) {
        let handles: Vec<(String, JoinHandle<()>)> = {
            let mut guard = self.handles.lock().await;
            guard.drain().collect()
        };
        for (session, handle) in handles {
            handle.abort();
            if let Err(err) = handle.await {
                if err.is_cancelled() {
                    // expected during shutdown
                } else {
                    warn!(session_id = %session, ?err, "dream task join failed during shutdown");
                }
            }
        }
        self.sessions.lock().await.clear();
    }

    #[cfg(test)]
    async fn snapshot(&self, session_id: &str) -> Option<DreamSessionState> {
        self.sessions.lock().await.get(session_id).copied()
    }
}

/// Scoped 4-Plane runtime container for VIKRAM-OS v2 (zero `OnceLock` globals).
pub struct VikramOsApp {
    pub workspace_root: PathBuf,
    pub data_dir: PathBuf,
    pub store: KernelStore,
    pub bus: EventBus,
    pub belief: SharedBeliefStore,
    pub registry: Arc<ToolRegistry>,
    pub proc_mgr: Arc<ProcessManager>,
    pub memory: MemoryFabric,
    pub bots: BotRegistry,
    pub hives: HiveRegistry,
    pub cron: CronRegistry,
    pub skills: Vec<SkillSummary>,
    pub skills_service: Arc<SkillService>,
    pub plugin_services: std::sync::RwLock<PluginServices>,
    pub plugin_warnings: std::sync::RwLock<Vec<String>>,
    pub memory_prefix: Option<ChatMessage>,
    pub mcp: Arc<McpClientManager>,
    pub reflex: ReflexRouter,
    pub gum: GumStore,
    pub talker: TalkerEngine,
    pub pet: Arc<Mutex<PetStateMachine>>,
    pub announcement_window: Arc<std::sync::Mutex<vikram_presence::AnnouncementWindow>>,
    pub root_lease: CapabilityLease,
    pub plugin_host: Arc<WasmPluginHost>,
    pub pending_questions: Arc<PendingQuestionRegistry>,
    pub coordinator: Option<Arc<SessionCoordinator>>,
    pub gateway_state: GatewayState,
    pub provider: Option<Arc<dyn Provider>>,
    pub sandbox_profile: SandboxProfile,
    pub allow_code_mode: bool,
    /// Whether automatic whole-turn workspace snapshots are recorded (`snapshots` config;
    /// defaults to true when unset).
    pub snapshots_enabled: bool,
    pub permissions: Arc<std::sync::Mutex<PermissionPosture>>,
    pub permission_policy: Arc<std::sync::Mutex<Option<PermissionPolicy>>>,
    saved_permission_store: Option<SavedPermissionStore>,
    workspace_permissions_trusted: bool,
    configured_permission_rules: Vec<PermissionRule>,
    pub reasoning: Arc<std::sync::Mutex<ReasoningMode>>,
    submit_tx: mpsc::Sender<Submission>,
    cron_notify: Arc<Notify>,
    forwarder_cancel: CancellationToken,
    forwarder_join: Mutex<Option<JoinHandle<()>>>,
    cron_join: Mutex<Option<JoinHandle<()>>>,
    dream_scheduler: Arc<DreamScheduler>,
    dream_listener_join: Mutex<Option<JoinHandle<()>>>,
}

/// Ordered permission rules loaded at app construction.
///
/// Explicit `permission` entries come from the merged CLI/project config. Saved approvals are
/// loaded only for a trusted workspace and are layered as an `ask`-settling fallback so they can
/// never override an explicit primary allow/deny rule.
struct LoadedPermissionConfig {
    policy: Option<PermissionPolicy>,
    configured_rules: Vec<PermissionRule>,
    saved_store: Option<SavedPermissionStore>,
    trusted_workspace: bool,
}

/// Applies the `websearch` config selection to the app tool registry.
///
/// `false` removes the `web.search` tool (matching OpenCode hiding unavailable web search);
/// `{ provider }` installs a configured tool; unset keeps the default environment-driven tool.
fn apply_websearch_config(
    registry: &ToolRegistry,
    selection: Option<&vikram_runtime::WebSearchSelection>,
) {
    match selection {
        None => {}
        Some(vikram_runtime::WebSearchSelection::Disabled(false)) => {
            registry.remove("web.search");
        }
        Some(vikram_runtime::WebSearchSelection::Disabled(true)) => {}
        Some(selection @ vikram_runtime::WebSearchSelection::Provider(_)) => {
            registry.register_core(Arc::new(WebSearchTool::with_selection(Some(
                selection.clone(),
            ))));
        }
    }
}

fn compose_permission_policy(
    configured_rules: &[PermissionRule],
    saved_rules: impl IntoIterator<Item = PermissionRule>,
) -> Option<PermissionPolicy> {
    let primary = PermissionPolicy::from_rules(configured_rules.iter().cloned());
    let saved = PermissionPolicy::from_rules(saved_rules);
    let policy = PermissionPolicy::fallback(primary, saved);
    (!policy.is_empty()).then_some(policy)
}

fn parse_configured_permission_rules(
    value: Option<&Value>,
    field: &str,
    source: &Path,
) -> std::result::Result<Vec<PermissionRule>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Value::Array(entries) = value else {
        return Err(format!(
            "`{field}` in {} must be an array of rules, found {value}",
            source.display()
        ));
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let Some(object) = entry.as_object() else {
                return Err(format!(
                    "`{field}[{index}]` in {} must be an object, found {entry}",
                    source.display()
                ));
            };
            for required in ["action", "resource", "effect"] {
                match object.get(required) {
                    Some(Value::String(_)) => {}
                    Some(other) => {
                        return Err(format!(
                            "`{field}[{index}].{required}` in {} must be a string, found {other}",
                            source.display()
                        ));
                    }
                    None => {
                        return Err(format!(
                            "`{field}[{index}].{required}` in {} is missing and must be a string",
                            source.display()
                        ));
                    }
                }
            }
            let rule: PermissionRule = serde_json::from_value(entry.clone()).map_err(|err| {
                format!(
                    "`{field}[{index}]` in {} is invalid: {err}",
                    source.display()
                )
            })?;
            let action = rule.action.trim();
            let resource = rule.resource.trim();
            if action.is_empty() || resource.is_empty() {
                return Err(format!(
                    "`{field}[{index}]` in {} must have non-empty `action` and `resource`",
                    source.display()
                ));
            }
            Ok(PermissionRule::new(action, resource, rule.effect))
        })
        .collect()
}

fn load_permission_config(
    home_dir: Option<&Path>,
    workspace_root: &Path,
) -> std::result::Result<LoadedPermissionConfig, String> {
    let Some(home) = home_dir else {
        return Ok(LoadedPermissionConfig {
            policy: None,
            configured_rules: Vec::new(),
            saved_store: None,
            trusted_workspace: false,
        });
    };
    let document = crate::settings::read_document_in_workspace(home, workspace_root)?;
    let config_path = crate::settings::config_path(home);
    let mut configured_rules =
        parse_configured_permission_rules(document.get("permission"), "permission", &config_path)?;
    match document.get("permissions") {
        None | Some(Value::Null) | Some(Value::String(_)) => {}
        Some(Value::Array(_)) => {
            let native_rules = parse_configured_permission_rules(
                document.get("permissions"),
                "permissions",
                &config_path,
            )?;
            configured_rules.extend(native_rules);
        }
        Some(other) => {
            return Err(format!(
                "`permissions` in {} must be an array of rules or a posture string, found {other}",
                config_path.display()
            ));
        }
    }
    let trusted_workspace = crate::mcp_client::workspace_mcp_trusted(workspace_root, home);
    let saved_store = trusted_workspace.then(|| SavedPermissionStore::new(home));
    let saved_rules = if let Some(store) = saved_store.as_ref() {
        let project_id = SavedPermissionStore::project_id_for_root(workspace_root);
        store
            .rules_for_project(&project_id)
            .map_err(|err| {
                format!(
                    "failed to load saved permissions for workspace `{}`: {err}",
                    workspace_root.display()
                )
            })?
            .0
    } else {
        Vec::new()
    };
    let policy = compose_permission_policy(&configured_rules, saved_rules);
    Ok(LoadedPermissionConfig {
        policy,
        configured_rules,
        saved_store,
        trusted_workspace,
    })
}

impl VikramOsApp {
    /// Opens and wires all 4 planes rooted at `workspace_root` and `data_dir`.
    pub async fn open(
        workspace_root: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        provider: Arc<dyn Provider>,
        sandbox_profile: SandboxProfile,
    ) -> Result<Self> {
        Self::open_with_options(
            workspace_root,
            data_dir,
            provider,
            sandbox_profile,
            false,
            TurnPolicyConfig::default(),
            Some(Arc::new(CargoCheckRunner::new(sandbox_profile))),
        )
        .await
    }

    /// Directory holding Plane 3 cognitive memory (knowledge graph + Git MemFS).
    pub fn memory_dir(&self) -> PathBuf {
        self.data_dir.join("memory")
    }

    /// Returns the configured provider or a clear configuration error.
    pub fn require_provider(&self) -> Result<Arc<dyn Provider>> {
        self.provider.clone().ok_or_else(|| {
            crate::runtime::OsError::Config(crate::runtime::NO_PROVIDER_HINT.to_owned())
        })
    }

    /// Opens and wires all 4 planes with explicit policy, Code Mode, and verification options.
    pub async fn open_with_options(
        workspace_root: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        provider: Arc<dyn Provider>,
        sandbox_profile: SandboxProfile,
        allow_code_mode: bool,
        policy: TurnPolicyConfig,
        verify_runner: Option<Arc<dyn VerifyRunner>>,
    ) -> Result<Self> {
        Self::open_with_options_maybe_provider(
            workspace_root,
            data_dir,
            Some(provider),
            sandbox_profile,
            allow_code_mode,
            policy,
            verify_runner,
        )
        .await
    }

    /// Opens a kernel-only app without an LLM provider.
    ///
    /// Supports CRUD/info commands and doctor without provider credentials. Run/serve/web/tui
    /// paths that need a coordinator/provider should use [`Self::open`] or
    /// [`Self::open_with_options`].
    pub async fn open_kernel_only(
        workspace_root: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        sandbox_profile: SandboxProfile,
    ) -> Result<Self> {
        Self::open_with_options_maybe_provider(
            workspace_root,
            data_dir,
            None,
            sandbox_profile,
            false,
            TurnPolicyConfig::default(),
            None,
        )
        .await
    }

    async fn open_with_options_maybe_provider(
        workspace_root: impl AsRef<Path>,
        data_dir: impl AsRef<Path>,
        provider: Option<Arc<dyn Provider>>,
        sandbox_profile: SandboxProfile,
        allow_code_mode: bool,
        mut policy: TurnPolicyConfig,
        verify_runner: Option<Arc<dyn VerifyRunner>>,
    ) -> Result<Self> {
        let base =
            KernelBase::open(workspace_root.as_ref(), data_dir.as_ref(), sandbox_profile).await?;
        let workspace_root = base.workspace_root;
        let data_dir = base.data_dir;
        let store = base.store;
        let bus = base.bus;
        let belief = base.belief;
        let root_lease = base.lease;
        let initial_permissions = policy.permissions;
        let initial_reasoning = policy.reasoning;
        let home_dir = vikram_home_dir();
        let loaded_permissions = load_permission_config(home_dir.as_deref(), &workspace_root)
            .map_err(crate::runtime::OsError::Config)?;
        policy.permission_policy = loaded_permissions.policy.clone();
        policy.saved_permission_store = loaded_permissions.saved_store.clone();
        policy.saved_permission_trusted = loaded_permissions.trusted_workspace;
        let runtime_config = vikram_runtime::Config::load_in_workspace(&workspace_root).ok();
        let snapshots_enabled = runtime_config
            .as_ref()
            .and_then(|config| config.snapshots)
            .unwrap_or(true);
        let websearch_selection = runtime_config
            .as_ref()
            .and_then(|config| config.websearch.clone());
        let watcher_ignore = runtime_config
            .as_ref()
            .map(|config| config.watcher.ignore.clone())
            .unwrap_or_default();
        let memory = MemoryFabric::open(data_dir.join("memory")).await?;
        let bots = BotRegistry::new(store.clone()).with_bus(bus.clone());
        let hives = HiveRegistry::new(store.clone()).with_bus(bus.clone());
        let cron = CronRegistry::new(store.clone());
        let cron_notify = Arc::new(Notify::new());
        let reflex = ReflexRouter::default();
        let gum = GumStore::new();
        let pet = Arc::new(Mutex::new(PetStateMachine::new()));

        let (submit_tx, mut submit_rx) = mpsc::channel::<Submission>(64);
        let skills = discover_skills(&workspace_root, home_dir.as_deref());
        let skills = filter_quarantined_skills(skills, &memory).await;

        let registry = Arc::new(ToolRegistry::with_builtins());
        let proc_mgr = register_core_tools_with_handles(
            &registry,
            allow_code_mode,
            sandbox_profile,
            Some(bus.clone()),
        );
        apply_websearch_config(&registry, websearch_selection.as_ref());
        let pending_questions = Arc::new(PendingQuestionRegistry::new());
        if provider.is_some() {
            registry.register_core(Arc::new(AskUserTool::new(
                Arc::clone(&pending_questions),
                bus.clone(),
            )));
            registry.register_core(Arc::new(MemorySearchTool::new(memory.graph.clone())));
            registry.register_core(Arc::new(MemoryNoteTool::new()));
            registry.register_deferred(Arc::new(MemoryAssertTool::new(memory.graph.clone())));
            registry.register_deferred(Arc::new(MemoryForgetTool::new(memory.graph.clone())));
            registry.register_deferred(Arc::new(BotListTool));
            registry.register_core(Arc::new(crate::companion_tools::DrawTool::new(bus.clone())));
            registry.register_deferred(Arc::new(crate::companion_tools::PlanStepsTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::OpenTool));
            registry.register_deferred(Arc::new(
                crate::companion_tools::RememberCommitmentTool::new(bus.clone()),
            ));
            registry.register_deferred(Arc::new(
                crate::companion_tools::UpdateCommitmentTool::new(bus.clone()),
            ));
            registry.register_deferred(Arc::new(crate::companion_tools::ShowListTool::new(
                bus.clone(),
            )));
            registry.register_deferred(Arc::new(crate::companion_tools::PinAvatarTool::new(
                bus.clone(),
            )));
            registry.register_deferred(Arc::new(crate::companion_tools::SeePhotoTool));
            registry.register_deferred(Arc::new(crate::companion_tools::SnoozeReminderTool::new(
                bus.clone(),
            )));
            registry.register_deferred(Arc::new(crate::companion_tools::ListCommitmentsTool));
            registry.register_deferred(Arc::new(crate::companion_tools::StartFocusTool::new(
                bus.clone(),
            )));
            registry.register_deferred(Arc::new(crate::companion_tools::StopFocusTool));
            registry.register_deferred(Arc::new(crate::companion_tools::ScheduleJobTool));
            registry.register_deferred(Arc::new(crate::companion_tools::ListJobsTool));
            registry.register_deferred(Arc::new(crate::companion_tools::AboutCompanionTool));
            if let Some(provider_arc) = provider.as_ref() {
                registry.register_deferred(Arc::new(
                    crate::companion_tools::SendAgentTool::new(bus.clone()).with_runner(
                        Arc::clone(provider_arc),
                        Arc::clone(&registry),
                        belief.clone(),
                        sandbox_profile,
                    ),
                ));
            } else {
                registry.register_deferred(Arc::new(crate::companion_tools::SendAgentTool::new(
                    bus.clone(),
                )));
            }
            registry.register_deferred(Arc::new(crate::companion_tools::StopAgentTool::new(
                bus.clone(),
            )));
            registry.register_deferred(Arc::new(crate::companion_tools::AgentReportTool));
            registry.register_deferred(Arc::new(crate::companion_tools::SyncMemoryTool));
            registry.register_deferred(Arc::new(crate::companion_tools::ExportDiagnosticsTool));
            registry.defer_core_tools(DEFERRED_SPECIALIZED_TOOLS);
        }
        if let Some(provider) = &provider {
            registry.register_deferred(Arc::new(BotRunTool::new(
                Arc::clone(provider),
                Arc::clone(&registry),
                bus.clone(),
                belief.clone(),
                sandbox_profile,
            )));
            registry.register_deferred(Arc::new(SubagentSpawnTool::new(
                Arc::clone(provider),
                Arc::clone(&registry),
                bus.clone(),
                belief.clone(),
                sandbox_profile,
            )));
        }
        if provider.is_some() {
            registry.register_deferred(Arc::new(HiveMessageTool));
            registry.register_deferred(Arc::new(HiveStatusTool));
            registry.register_deferred(Arc::new(CronCreateTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_deferred(Arc::new(CronUpdateTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_deferred(Arc::new(CronListTool {
                registry: cron.clone(),
            }));
            registry.register_deferred(Arc::new(CronDeleteTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_deferred(Arc::new(CronToggleTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_deferred(Arc::new(CronRunNowTool {
                registry: cron.clone(),
                submit_tx: submit_tx.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_deferred(Arc::new(SkillsListTool {
                skills: skills.clone(),
                memory: Some(memory.clone()),
                workspace_root: Some(workspace_root.clone()),
                vikram_home: home_dir.clone(),
            }));
            registry.register_deferred(Arc::new(SkillsReadTool {
                skills: skills.clone(),
                memory: Some(memory.clone()),
                workspace_root: Some(workspace_root.clone()),
                vikram_home: home_dir.clone(),
            }));
            registry.register_deferred(Arc::new(SkillCompileTool {
                memory: memory.clone(),
            }));
        }

        let mcp = Arc::new(
            McpClientManager::connect_and_register(
                &workspace_root,
                home_dir.as_deref(),
                &registry,
                sandbox_profile,
            )
            .await,
        );

        let plugin_host = Arc::new(WasmPluginHost::new());
        let plugin_report =
            load_verified_plugins(&plugin_host, &workspace_root, home_dir.as_deref());
        register_plugin_tools(&plugin_host, &registry);
        let skills_service = Arc::new(
            SkillService::new(
                workspace_root.clone(),
                home_dir.clone(),
                Arc::clone(&plugin_host),
            )
            .with_watcher_ignore(watcher_ignore),
        );
        let plugin_services = collect_plugin_services(&plugin_host);
        registry.register_deferred_with_source(
            Arc::new(SkillTool {
                service: Arc::clone(&skills_service),
                memory: Some(memory.clone()),
            }),
            ToolSource::Skill,
        );
        let memory_prefix = format_memory_prefix(&memory).await;

        let forwarder_cancel = CancellationToken::new();
        skills_service.spawn_watcher(forwarder_cancel.child_token());
        mcp.spawn_refresh_loop((*registry).clone(), forwarder_cancel.child_token());
        let (coordinator, forwarder_join, cron_join) = if let Some(provider) = provider.clone() {
            let stable_prefix = build_unified_stable_prefix(
                &workspace_root,
                home_dir.as_deref(),
                memory_prefix.as_ref(),
                &skills,
                &mcp.statuses,
            );

            let policy = attach_opt_in_critic(policy, sandbox_profile);
            let policy = attach_goal_check_runner(policy, sandbox_profile);
            let mut hooks = policy.hooks.clone();
            hooks.push(Arc::new(crate::companion_prompt::CompanionContextHook {
                store: store.clone(),
                cron: cron.clone(),
                gum: gum.clone(),
            }));
            hooks.push(Arc::clone(&plugin_host) as Arc<dyn LoopHook>);
            hooks.push(Arc::new(FormatterHook::new(
                workspace_root.clone(),
                sandbox_profile,
            )));
            hooks.push(Arc::new(SkillsDiffHook {
                service: Arc::clone(&skills_service),
            }));
            hooks.push(Arc::new(SessionResumeHook {
                memory: memory.graph.clone(),
                skills: skills.clone(),
                workspace_root: Some(workspace_root.clone()),
                vikram_home: home_dir.clone(),
                memory_fabric: Some(memory.clone()),
            }) as Arc<dyn LoopHook>);

            let config = CoordinatorConfig {
                workspace_root: workspace_root.clone(),
                stable_prefix,
                policy,
                channel_capacity: 64,
            };
            let coordinator = Arc::new(
                SessionCoordinator::new(
                    store.clone(),
                    bus.clone(),
                    belief.clone(),
                    provider,
                    Arc::clone(&registry),
                    Arc::new(PathLockTable::new()),
                    Arc::new(FileStampTracker::new()),
                    LcmManager::default(),
                    root_lease.clone(),
                    verify_runner,
                    config,
                )
                .with_question_registry(Arc::clone(&pending_questions))
                .with_background_notify(proc_mgr.background_notify())
                .with_hooks(hooks),
            );

            let fwd_cancel = forwarder_cancel.clone();
            let fwd_coord = Arc::clone(&coordinator);
            let fwd_questions = Arc::clone(&pending_questions);
            let fwd_bots = bots.clone();
            let fwd_hives = hives.clone();
            let forwarder_join = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = fwd_cancel.cancelled() => break,
                        maybe_sub = submit_rx.recv() => {
                            let Some(mut sub) = maybe_sub else { break; };
                            if let Op::AnswerAskUser { request_id, answer } = sub.op {
                                fwd_questions.answer(&request_id, answer);
                                continue;
                            }
                            if let Some(raw_bot) = sub.session_id.strip_prefix("bot-chat-") {
                                let bot_name = raw_bot.split("--").next().unwrap_or(raw_bot);
                                if let Op::UserPrompt { text, .. }
                                | Op::UserPromptMultimodal { text, .. } = &mut sub.op
                                    && !text.contains("[Bot Identity:")
                                    && let Ok(Some(bot)) = fwd_bots.get_bot_by_name(bot_name).await
                                {
                                    let soul = bot.soul_prompt.trim();
                                    if soul.is_empty() {
                                        *text = format!(
                                            "[Bot Identity: {} | role: {}]\n\n{}",
                                            bot.name, bot.role, text
                                        );
                                    } else {
                                        *text = format!(
                                            "[Bot Identity: {} | role: {}]\n{}\n\n{}",
                                            bot.name, bot.role, soul, text
                                        );
                                    }
                                }
                            } else if let Some(raw_hive) = sub.session_id.strip_prefix("hive-chat-") {
                                let hive_id = raw_hive.split("--").next().unwrap_or(raw_hive);
                                if let Op::UserPrompt { text, .. }
                                | Op::UserPromptMultimodal { text, .. } = &mut sub.op
                                    && !text.contains("[Hive Context:")
                                    && let Ok(Some(hive)) = fwd_hives.get_hive(hive_id).await
                                {
                                    let members = if hive.members.is_empty() {
                                        "none".to_owned()
                                    } else {
                                        hive.members
                                            .iter()
                                            .map(|m| format!("@{} ({})", m.id, m.role))
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    };
                                    *text = format!(
                                        "[Hive Context: {} | Members: {} | {}]\n\n{}",
                                        hive.name, members, hive.description, text
                                    );
                                }
                            }
                            if let Err(err) = fwd_coord.submit(sub).await {
                                eprintln!("submission rejected by coordinator; dropping it: {err}");
                                continue;
                            }
                        }
                    }
                }
            });
            let cron_join = spawn_scheduler(
                cron.clone(),
                submit_tx.clone(),
                Arc::clone(&cron_notify),
                forwarder_cancel.clone(),
            );
            (Some(coordinator), Some(forwarder_join), Some(cron_join))
        } else {
            let _ = (policy, verify_runner);
            drop(submit_rx);
            (None, None, None)
        };

        let talker = TalkerEngine::new(
            belief.clone(),
            Some(Arc::new(memory.graph.clone())),
            submit_tx.clone(),
        );

        let permissions_arc = Arc::new(std::sync::Mutex::new(initial_permissions));
        let mut gateway_state = GatewayState::new(
            bus.clone(),
            belief.clone(),
            store.clone(),
            Arc::clone(&registry),
            submit_tx.clone(),
            root_lease.clone(),
            workspace_root.clone(),
        )
        .with_permissions(Arc::clone(&permissions_arc));
        if let Some(coord) = &coordinator {
            let coord = Arc::clone(coord);
            gateway_state = gateway_state.with_permissions_listener(Arc::new(move |posture| {
                coord.set_permissions(posture);
            }));
        }

        let dream_scheduler = Arc::new(DreamScheduler::new());
        let dream_listener_join = spawn_dream_listener(
            Arc::clone(&dream_scheduler),
            store.clone(),
            memory.clone(),
            Arc::clone(&plugin_host),
            bus.clone(),
            forwarder_cancel.clone(),
        );

        bootstrap_cactus_plugin(home_dir.as_deref());

        Ok(Self {
            workspace_root,
            data_dir,
            store,
            bus,
            belief,
            registry,
            proc_mgr,
            memory,
            bots,
            hives,
            cron,
            skills,
            skills_service,
            plugin_services: std::sync::RwLock::new(plugin_services),
            plugin_warnings: std::sync::RwLock::new(plugin_report.warnings),
            memory_prefix,
            mcp,
            reflex,
            gum,
            talker,
            pet,
            announcement_window: Arc::new(std::sync::Mutex::new(
                vikram_presence::AnnouncementWindow::default(),
            )),
            root_lease,
            plugin_host,
            pending_questions,
            coordinator,
            gateway_state,
            provider,
            sandbox_profile,
            allow_code_mode,
            snapshots_enabled,
            permissions: permissions_arc,
            permission_policy: Arc::new(std::sync::Mutex::new(loaded_permissions.policy)),
            saved_permission_store: loaded_permissions.saved_store,
            workspace_permissions_trusted: loaded_permissions.trusted_workspace,
            configured_permission_rules: loaded_permissions.configured_rules,
            reasoning: Arc::new(std::sync::Mutex::new(initial_reasoning)),
            submit_tx,
            cron_notify,
            forwarder_cancel,
            forwarder_join: Mutex::new(forwarder_join),
            cron_join: Mutex::new(cron_join),
            dream_scheduler,
            dream_listener_join: Mutex::new(Some(dream_listener_join)),
        })
    }

    /// Reloads plugins from disk into the live catalog and refreshes the tool
    /// registry's plugin-sourced tool set without restarting.
    pub fn reload_plugins(&self) -> crate::extensions::PluginLoadReport {
        let report = reload_verified_plugins(
            &self.plugin_host,
            &self.workspace_root,
            vikram_home_dir().as_deref(),
        );
        self.registry.transform(|edit| {
            edit.remove_source(ToolSource::Plugin);
        });
        register_plugin_tools(&self.plugin_host, &self.registry);
        let services = collect_plugin_services(&self.plugin_host);
        *self
            .plugin_services
            .write()
            .unwrap_or_else(|e| e.into_inner()) = services;
        *self
            .plugin_warnings
            .write()
            .unwrap_or_else(|e| e.into_inner()) = report.warnings.clone();
        report
    }

    /// Returns a submission sender wired to `self.coordinator`.
    pub fn sender(&self) -> mpsc::Sender<Submission> {
        self.submit_tx.clone()
    }

    /// Current permission posture for this app.
    pub fn permission_posture(&self) -> PermissionPosture {
        *self.permissions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the permission posture for subsequent turns and persists it in the coordinator.
    pub fn set_permissions(&self, posture: PermissionPosture) {
        *self.permissions.lock().unwrap_or_else(|e| e.into_inner()) = posture;
        if let Some(coordinator) = &self.coordinator {
            coordinator.set_permissions(posture);
        }
    }

    /// Current ordered permission rule policy, if rules are configured or saved for this workspace.
    pub fn permission_policy(&self) -> Option<PermissionPolicy> {
        self.permission_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Persists an `AllowAlways` answer as a project-scoped saved permission rule for a trusted
    /// workspace and refreshes the live policy/canonical coordinator.
    pub fn record_saved_permission_approval(&self, action: &str, resource: &str) -> Result<bool> {
        let recorded = record_saved_permission_for_workspace(
            self.saved_permission_store.as_ref(),
            self.workspace_permissions_trusted,
            &self.workspace_root,
            action,
            resource,
        )
        .map_err(crate::runtime::OsError::Config)?;
        if recorded {
            self.refresh_permission_policy()?;
        }
        Ok(recorded)
    }

    fn refresh_permission_policy(&self) -> Result<()> {
        let saved_rules = if self.workspace_permissions_trusted {
            match self.saved_permission_store.as_ref() {
                Some(store) => {
                    let project_id =
                        SavedPermissionStore::project_id_for_root(&self.workspace_root);
                    match store.rules_for_project(&project_id) {
                        Ok(rules) => rules.0,
                        Err(err) => {
                            warn!(error = %err, "failed to reload saved permission rules");
                            Vec::new()
                        }
                    }
                }
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let policy = compose_permission_policy(&self.configured_permission_rules, saved_rules);
        *self
            .permission_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = policy.clone();
        if let Some(coordinator) = &self.coordinator {
            coordinator.set_permission_policy(policy);
        }
        Ok(())
    }

    /// Current thinking / reasoning mode for this app.
    pub fn reasoning_mode(&self) -> ReasoningMode {
        *self.reasoning.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the thinking / reasoning mode for subsequent turns and persists it in the coordinator.
    pub fn set_reasoning_mode(&self, reasoning: ReasoningMode) {
        *self.reasoning.lock().unwrap_or_else(|e| e.into_inner()) = reasoning;
        if let Some(coordinator) = &self.coordinator {
            coordinator.set_reasoning(reasoning);
        }
    }

    /// Wakes the background Cron & Heartbeat scheduler immediately after a schedule mutation.
    pub fn notify_cron(&self) {
        self.cron_notify.notify_one();
    }

    /// Builds an additional `SessionCoordinator` sharing this app's store, bus, belief,
    /// provider, registry, lease, instruction ladder, and Wasm plugin hooks.
    pub fn coordinator_with(
        &self,
        policy: TurnPolicyConfig,
        verify_runner: Option<Arc<dyn VerifyRunner>>,
    ) -> Result<SessionCoordinator> {
        self.coordinator_with_prefix(policy, verify_runner, None)
    }

    /// Builds an additional `SessionCoordinator` with an optional custom system prefix
    /// (used by `vikram companion` for the Roamies desktop-buddy persona).
    pub fn coordinator_with_prefix(
        &self,
        policy: TurnPolicyConfig,
        verify_runner: Option<Arc<dyn VerifyRunner>>,
        system_override: Option<Vec<ChatMessage>>,
    ) -> Result<SessionCoordinator> {
        let provider = self.require_provider()?;
        let home_dir = vikram_home_dir();
        let stable_prefix = match system_override {
            Some(mut override_prefix) => {
                if let Some(mem_files) = home_dir.as_deref().and_then(memory_files_block) {
                    override_prefix.push(bound_prefix_message(
                        mem_files,
                        2_000,
                        "… [truncated; use `memory.search` for older facts]",
                    ));
                }
                override_prefix
            }
            None => build_unified_stable_prefix(
                &self.workspace_root,
                home_dir.as_deref(),
                self.memory_prefix.as_ref(),
                &self.skills,
                &self.mcp.statuses,
            ),
        };

        let mut policy = attach_opt_in_critic(policy, self.sandbox_profile);
        policy.permissions = self.permission_posture();
        policy.permission_policy = self.permission_policy();
        policy.saved_permission_store = self.saved_permission_store.clone();
        policy.saved_permission_trusted = self.workspace_permissions_trusted;
        let policy = attach_goal_check_runner(policy, self.sandbox_profile);
        let mut hooks = policy.hooks.clone();
        hooks.push(Arc::new(crate::companion_prompt::CompanionContextHook {
            store: self.store.clone(),
            cron: self.cron.clone(),
            gum: self.gum.clone(),
        }));
        hooks.push(Arc::clone(&self.plugin_host) as Arc<dyn LoopHook>);
        hooks.push(Arc::new(FormatterHook::new(
            self.workspace_root.clone(),
            self.sandbox_profile,
        )));
        hooks.push(Arc::new(SkillsDiffHook {
            service: Arc::clone(&self.skills_service),
        }));
        hooks.push(Arc::new(SessionResumeHook {
            memory: self.memory.graph.clone(),
            skills: self.skills.clone(),
            workspace_root: Some(self.workspace_root.clone()),
            vikram_home: home_dir,
            memory_fabric: Some(self.memory.clone()),
        }) as Arc<dyn LoopHook>);

        let config = CoordinatorConfig {
            workspace_root: self.workspace_root.clone(),
            stable_prefix,
            policy,
            channel_capacity: 64,
        };

        Ok(SessionCoordinator::new(
            self.store.clone(),
            self.bus.clone(),
            self.belief.clone(),
            provider,
            Arc::clone(&self.registry),
            Arc::new(PathLockTable::new()),
            Arc::new(FileStampTracker::new()),
            LcmManager::default(),
            self.root_lease.clone(),
            verify_runner,
            config,
        )
        .with_question_registry(Arc::clone(&self.pending_questions))
        .with_hooks(hooks))
    }

    /// Gracefully shuts down the cron scheduler, submission forwarder, dream scheduler,
    /// MCP clients, session coordinator, memory graph, and store.
    pub async fn shutdown(&self) {
        self.forwarder_cancel.cancel();
        if let Some(join) = self.cron_join.lock().await.take() {
            let _ = join.await;
        }
        if let Some(join) = self.forwarder_join.lock().await.take() {
            let _ = join.await;
        }
        if let Some(join) = self.dream_listener_join.lock().await.take() {
            let _ = join.await;
        }
        self.dream_scheduler.shutdown().await;
        self.mcp.shutdown().await;
        if let Some(coordinator) = &self.coordinator {
            coordinator.shutdown().await;
        }
        let _ = self.memory.shutdown().await;
        let _ = self.store.shutdown().await;
    }
}

impl Drop for VikramOsApp {
    fn drop(&mut self) {
        self.forwarder_cancel.cancel();
    }
}

fn record_saved_permission_for_workspace(
    store: Option<&SavedPermissionStore>,
    trusted_workspace: bool,
    workspace_root: &Path,
    action: &str,
    resource: &str,
) -> std::result::Result<bool, String> {
    let action = action.trim();
    if action.is_empty() {
        return Err("permission action must not be empty".to_owned());
    }
    if !trusted_workspace {
        return Ok(false);
    }
    let Some(store) = store else {
        return Ok(false);
    };
    let resource = if resource.trim().is_empty() {
        "*".to_owned()
    } else {
        resource.to_owned()
    };
    store.record_for_workspace(workspace_root, true, action, &[resource])
}

/// Publish a [`vikram_presence::PetFrame`] onto `bus` as an ephemeral `pet_frame` event
/// for the companion overlay (`vikram-overlay`).
pub fn publish_pet_frame(bus: &EventBus, session_id: &str, frame: &vikram_presence::PetFrame) {
    if let Ok(mut payload) = serde_json::to_value(frame) {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "kind".to_owned(),
                serde_json::Value::String("pet_frame".to_owned()),
            );
        }
        bus.publish_ephemeral(session_id, payload);
    }
}

/// Publish a live mic or TTS RMS amplitude (`0..=1`) onto `bus` as an ephemeral `voice_level`
/// event for the companion overlay (`vikram-overlay`).
pub fn publish_voice_level(bus: &EventBus, session_id: &str, level: f32) {
    let clamped = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    bus.publish_ephemeral(
        session_id,
        serde_json::json!({
            "kind": "voice_level",
            "level": clamped,
        }),
    );
}

/// Spawns a background presence pump that folds live bus events into the pet state machine
/// and keeps [`GumStore`] updated with bus activity, idle timeouts, and active desktop window
/// observations.
///
/// The pump loads the latest belief snapshot for each event and stops cleanly when `cancel` is
/// cancelled or the event bus closes.
pub fn spawn_presence_pump(
    pet: Arc<Mutex<PetStateMachine>>,
    bus: EventBus,
    belief: SharedBeliefStore,
    gum: GumStore,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        const WINDOW_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
        const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

        let mut probe_interval = tokio::time::interval(WINDOW_PROBE_INTERVAL);
        probe_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate first tick so short-lived runs/tests don't spawn probes eagerly.
        probe_interval.tick().await;

        let mut last_activity = tokio::time::Instant::now();
        let mut last_window: Option<String> = None;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    let event = match recv {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "presence pump lagged; continuing");
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    if matches!(
                        event.msg,
                        vikram_kernel::EventMsg::TurnStarted
                            | vikram_kernel::EventMsg::TextDelta { .. }
                            | vikram_kernel::EventMsg::ToolCallStarted { .. }
                            | vikram_kernel::EventMsg::ToolCallCompleted { .. }
                            | vikram_kernel::EventMsg::TurnFinished { .. }
                    ) {
                        last_activity = tokio::time::Instant::now();
                        if gum.snapshot().await.flow_state == vikram_presence::FlowState::Idle {
                            gum.observe_flow(vikram_presence::FlowState::Active).await;
                        }
                    }
                    let snapshot = belief.load();
                    let frame = {
                        let mut guard = pet.lock().await;
                        guard.on_event(&event.msg, snapshot.as_ref())
                    };
                    publish_pet_frame(&bus, &event.session_id, &frame);
                }
                _ = probe_interval.tick() => {
                    if let Some(window) = probe_active_window().await {
                        if last_window.as_deref() != Some(window.as_str()) {
                            last_activity = tokio::time::Instant::now();
                            last_window = Some(window.clone());
                        }
                        gum.observe_window(window, None).await;
                    } else if last_activity.elapsed() >= IDLE_TIMEOUT
                        && gum.snapshot().await.flow_state == vikram_presence::FlowState::Active
                    {
                        gum.observe_flow(vikram_presence::FlowState::Idle).await;
                    }
                }
            }
        }
    })
}

/// Best-effort probe of the active desktop window via `hyprctl` or `xdotool`, returning `None`
/// in headless environments or when neither tool is available.
async fn probe_active_window() -> Option<String> {
    vikram_sandbox::host_ui("companion activity probe reads the host window manager");
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(400);

    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        && let Ok(Ok(output)) = tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio::process::Command::new("hyprctl")
                .args(["activewindow", "-j"])
                .output(),
        )
        .await
        && output.status.success()
        && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
    {
        let class = json
            .get("class")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let title = json
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let formatted = match (class.is_empty(), title.is_empty()) {
            (false, false) => Some(format!("{class}: {title}")),
            (false, true) => Some(class.to_owned()),
            (true, false) => Some(title.to_owned()),
            (true, true) => None,
        };
        if formatted.is_some() {
            return formatted;
        }
    }

    if std::env::var_os("DISPLAY").is_some()
        && let Ok(Ok(output)) = tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio::process::Command::new("xdotool")
                .args(["getactivewindow", "getwindowname"])
                .output(),
        )
        .await
        && output.status.success()
    {
        let title = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !title.is_empty() {
            return Some(title);
        }
    }

    None
}

fn is_real_session_id(session_id: &str) -> bool {
    !session_id.trim().is_empty()
}

fn spawn_dream_listener(
    scheduler: Arc<DreamScheduler>,
    store: KernelStore,
    memory: MemoryFabric,
    plugin_host: Arc<WasmPluginHost>,
    bus: EventBus,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => recv,
            };
            let event = match event {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "dream listener lagged; continuing");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };

            if !matches!(event.msg, vikram_kernel::EventMsg::TurnFinished { .. }) {
                continue;
            }
            if !is_real_session_id(&event.session_id) {
                continue;
            }

            let session_id = event.session_id.clone();
            let store = store.clone();
            let memory = memory.clone();
            let plugin_host = Arc::clone(&plugin_host);
            DreamScheduler::schedule(&scheduler, session_id.clone(), move |sid: String| {
                let store = store.clone();
                let memory = memory.clone();
                let plugin_host = Arc::clone(&plugin_host);
                async move {
                    let pre_payload = serde_json::json!({ "session_id": sid });
                    if let Ok(vikram_loop::HookDecision::Deny(reason)) = plugin_host
                        .dispatch_hook_27(vikram_tools::HookPoint27::PreDream, &pre_payload)
                    {
                        tracing::debug!(session_id = %sid, %reason, "dream skipped by plugin");
                        return;
                    }
                    let now = vikram_kernel::now_ms();
                    match memory.dream(&store, &sid, now).await {
                        Ok(report) => {
                            let post_payload = serde_json::json!({
                                "session_id": sid,
                                "facts_consolidated": report.facts_consolidated,
                                "gathered_events": report.gathered_events,
                            });
                            let _ = plugin_host.dispatch_hook_27(
                                vikram_tools::HookPoint27::PostDream,
                                &post_payload,
                            );
                            tracing::debug!(
                                session_id = %sid,
                                facts_consolidated = report.facts_consolidated,
                                gathered_events = report.gathered_events,
                                "dream completed"
                            );
                        }
                        Err(err) => {
                            error!(session_id = %sid, ?err, "dream failed");
                        }
                    }
                }
            })
            .await;
        }
    })
}

const MAX_SKILLS_PREFIX_CHARS: usize = 2_400;
const MAX_MCP_PREFIX_CHARS: usize = 1_200;
const MAX_MEMORY_FILES_PREFIX_CHARS: usize = 4_000;

const DEFERRED_SPECIALIZED_TOOLS: &[&str] = &[
    "lcm.expand",
    "lcm.describe",
    "lcm.grep",
    "goal.set",
    "goal.update",
    "fs.patch",
    "fs.stat",
    "fs.delete",
    "fs.move",
    "fs.copy",
    "output.read",
    "git.status",
    "git.diff",
    "git.log",
    "git.branch",
    "git.commit",
    "git.checkout",
    "checkpoint.list",
    "checkpoint.restore",
    "session.search",
    "code.symbols",
    "code.outline",
    "code.references",
    "code.repomap",
    "code.execute",
    "system.info",
    "verify.run",
    "process.spawn",
    "process.read",
    "process.write",
    "process.list",
    "process.kill",
    "browser.navigate",
    "browser.click",
    "browser.type",
    "browser.screenshot",
    "browser.eval",
    "browser.scroll",
    "browser.text",
    "browser.links",
    "browser.dom",
    "browser.tabs",
    "browser.console",
    "browser.stream",
    "browser.close",
    "computer.screenshot",
    "computer.windows",
    "computer.focus",
    "computer.click",
    "computer.type",
    "computer.key",
    "computer.guide",
    "computer.elements",
    "computer.scroll",
    "lsp.diagnostics",
    "lsp.definition",
    "lsp.hover",
    "lsp.references",
    "db.tables",
    "db.query",
    "ticket.create",
    "ticket.list",
    "ticket.update",
    "ticket.comment",
    "ticket.delete",
    "doc.read",
    "media.play",
    "media.stop",
    "media.status",
    "media.probe",
    "skill.create",
    "skill.delete",
];

fn bound_prefix_message(mut msg: ChatMessage, max_chars: usize, notice: &str) -> ChatMessage {
    if msg.content.chars().count() <= max_chars {
        return msg;
    }
    let mut out = String::new();
    let mut used_chars = 0usize;
    for line in msg.content.lines() {
        let line_chars = line.chars().count();
        let next_chars = if out.is_empty() {
            line_chars
        } else {
            used_chars + 1 + line_chars
        };
        if next_chars > max_chars {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
            used_chars += 1;
        }
        out.push_str(line);
        used_chars += line_chars;
    }
    if out.is_empty() {
        out = msg.content.chars().take(max_chars).collect();
    }
    if !notice.is_empty() {
        out.push('\n');
        out.push_str(notice);
    }
    msg.content = out;
    msg
}

/// Configured `instructions` paths/globs/URLs share the instruction-ladder budget so a large
/// user-supplied file cannot crowd out the identity and skill index.
const MAX_CONFIGURED_INSTRUCTIONS_PREFIX_CHARS: usize = 16_384;

fn configured_instruction_messages(
    workspace_root: &Path,
    home_dir: Option<&Path>,
) -> Vec<ChatMessage> {
    let config = match vikram_runtime::Config::load_in_workspace(workspace_root) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("vikram: configured instructions skipped: could not load config: {err}");
            return Vec::new();
        }
    };
    if config.instructions.is_empty() {
        return Vec::new();
    }
    let fallback_home = vikram_runtime::config::vikram_home();
    let cache_home = home_dir.unwrap_or(&fallback_home);
    let loaded =
        vikram_runtime::load_configured_instructions_for(workspace_root, &config, cache_home);
    let mut remaining = MAX_CONFIGURED_INSTRUCTIONS_PREFIX_CHARS;
    let mut messages = Vec::new();
    for instruction in loaded {
        if remaining == 0 {
            break;
        }
        let body = instruction.content.trim();
        if body.is_empty() {
            continue;
        }
        let total_chars = body.chars().count();
        let capped: String = body.chars().take(remaining).collect();
        let truncated = capped.chars().count() < total_chars;
        let text = if truncated {
            format!(
                "[{}]\n{}\n... [truncated; configured instruction budget reached]",
                instruction.source, capped
            )
        } else {
            format!("[{}]\n{}", instruction.source, capped)
        };
        remaining = remaining.saturating_sub(capped.chars().count());
        messages.push(ChatMessage::system(text));
    }
    messages
}

fn build_unified_stable_prefix(
    workspace_root: &Path,
    home_dir: Option<&Path>,
    memory_prefix: Option<&ChatMessage>,
    skills: &[SkillSummary],
    mcp_statuses: &[McpServerStatus],
) -> Vec<ChatMessage> {
    let persona = companion_persona(home_dir);
    let mut stable_prefix = unified_identity_prefix(workspace_root, Some(&persona));
    let bounded_skills = format_skills_prefix(skills).map(|msg| {
        bound_prefix_message(
            msg,
            MAX_SKILLS_PREFIX_CHARS,
            "… [truncated; call `skills.list` or `tools.search` for more]",
        )
    });
    let bounded_mcp = format_mcp_prefix(mcp_statuses).map(|msg| {
        bound_prefix_message(
            msg,
            MAX_MCP_PREFIX_CHARS,
            "… [truncated; call `tools.search` with `mcp.<server>`]",
        )
    });
    let mut instructions = load_instruction_ladder(workspace_root);
    instructions.extend(configured_instruction_messages(workspace_root, home_dir));
    extend_context_prefix(
        &mut stable_prefix,
        instructions,
        memory_prefix,
        bounded_skills,
        bounded_mcp,
    );
    if let Some(mem_files) = home_dir.and_then(memory_files_block) {
        stable_prefix.push(bound_prefix_message(
            mem_files,
            MAX_MEMORY_FILES_PREFIX_CHARS,
            "… [truncated; use `memory.search` for older facts]",
        ));
    }
    stable_prefix
}

fn format_mcp_prefix(statuses: &[McpServerStatus]) -> Option<ChatMessage> {
    let active: Vec<String> = statuses
        .iter()
        .filter(|s| s.error.is_none() && s.tool_count > 0)
        .map(|s| format!("- {} ({} tools)", s.name, s.tool_count))
        .collect();
    if active.is_empty() {
        return None;
    }
    Some(ChatMessage::system(format!(
        "Connected external MCP servers (tools are directly callable as `mcp.<server>.*`; call `tools.search` for schemas):\n{}",
        active.join("\n")
    )))
}

async fn format_memory_prefix(memory: &MemoryFabric) -> Option<ChatMessage> {
    let Ok(mut files) = memory.memfs.list_files().await else {
        return None;
    };
    if files.is_empty() {
        return None;
    }
    files.sort();
    // Prioritize MEMORY.md first, then up to 2 additional MemFS notes.
    if let Some(pos) = files.iter().position(|f| f == "MEMORY.md") {
        let mem = files.remove(pos);
        files.insert(0, mem);
    }

    let mut sections = Vec::new();
    let mut total_bytes = 0usize;
    for path in files.into_iter().take(3) {
        let Ok(raw) = memory.memfs.read(&path).await else {
            continue;
        };
        let filtered = vikram_memory::strip_greeting_memory_lines(&raw);
        let scrubbed = vikram_memory::scrub_secrets(&filtered);
        let trimmed = scrubbed.trim();
        if trimmed.is_empty() {
            continue;
        }
        let budget = 2048usize.saturating_sub(total_bytes);
        if budget < 32 {
            break;
        }
        let clipped = clip_utf8_bytes(trimmed, budget);
        total_bytes += clipped.len();
        sections.push(format!("### {path}\n{clipped}"));
    }

    if sections.is_empty() {
        None
    } else {
        Some(ChatMessage::system(format!(
            "Persistent workspace memory (MemFS):\n{}",
            sections.join("\n\n")
        )))
    }
}

fn clip_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn attach_opt_in_critic(
    mut policy: TurnPolicyConfig,
    sandbox_profile: SandboxProfile,
) -> TurnPolicyConfig {
    let enabled = std::env::var("VIKRAM_CRITIC").ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    });
    if enabled && policy.critic.is_none() {
        policy.critic = Some(Arc::new(vikram_hive::LoopCritic::new(sandbox_profile)));
    }
    policy
}

fn attach_goal_check_runner(
    mut policy: TurnPolicyConfig,
    sandbox_profile: SandboxProfile,
) -> TurnPolicyConfig {
    if policy.goal_check_runner.is_none() {
        policy.goal_check_runner = Some(Arc::new(CommandGoalCheckRunner::new(sandbox_profile)));
    }
    policy
}

const RESUME_STOPWORDS: &[&str] = &[
    "about", "could", "file", "files", "from", "have", "into", "just", "make", "need", "please",
    "should", "some", "task", "than", "that", "them", "then", "there", "they", "this", "want",
    "what", "when", "where", "which", "will", "with", "work", "would", "your",
];

fn resume_keywords(text: &str) -> Vec<String> {
    let mut words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|word| word.len() >= 4)
        .map(|word| word.to_ascii_lowercase())
        .filter(|word| !RESUME_STOPWORDS.contains(&word.as_str()))
        .collect();
    words.sort();
    words.dedup();
    words.truncate(6);
    words
}

fn matching_skill_names(
    skills: &[SkillSummary],
    keywords: &[String],
    lower_prompt: &str,
) -> Vec<String> {
    let mut names = Vec::new();
    for skill in skills {
        let name = skill.name.to_ascii_lowercase();
        let name_words = name.replace(['_', '-'], " ");
        let by_name =
            name.len() >= 3 && (lower_prompt.contains(&name) || lower_prompt.contains(&name_words));
        let by_haystack = if by_name {
            true
        } else {
            let haystack = format!("{} {}", skill.name, skill.description).to_ascii_lowercase();
            keywords
                .iter()
                .any(|keyword| haystack.contains(keyword.as_str()))
        };
        if by_haystack {
            names.push(skill.name.clone());
            if names.len() >= 3 {
                break;
            }
        }
    }
    names
}

/// Provides step-1 memory/skill sections to the loop's unified `[Session Resume]` block.
struct SessionResumeHook {
    memory: vikram_memory::BiTemporalStore,
    skills: Vec<SkillSummary>,
    workspace_root: Option<PathBuf>,
    vikram_home: Option<PathBuf>,
    memory_fabric: Option<MemoryFabric>,
}

#[async_trait]
impl LoopHook for SessionResumeHook {
    async fn session_resume_sections(
        &self,
        session_id: &str,
        last_user_message: &str,
        step_num: u32,
    ) -> std::result::Result<Option<Vec<String>>, LoopError> {
        if step_num > 1 {
            return Ok(None);
        }
        let keywords = resume_keywords(last_user_message);
        let skills = match &self.workspace_root {
            Some(workspace_root) => {
                let discovered = discover_skills(workspace_root, self.vikram_home.as_deref());
                match &self.memory_fabric {
                    Some(memory) => filter_quarantined_skills(discovered, memory).await,
                    None => discovered,
                }
            }
            None => self.skills.clone(),
        };
        if keywords.is_empty() && skills.is_empty() {
            return Ok(None);
        }

        let mut parts: Vec<String> = Vec::new();
        if !keywords.is_empty() {
            let query = keywords.join(" ");
            let mut scopes = vec![format!("session:{session_id}")];
            if let Some(workspace_root) = &self.workspace_root {
                scopes.push(workspace_memory_scope(workspace_root));
            }
            scopes.push("global".to_owned());
            if let Ok(facts) = self
                .memory
                .query_at_scoped(&query, vikram_kernel::now_ms(), 3, &scopes)
                .await
            {
                let lines: Vec<String> = facts
                    .iter()
                    .take(3)
                    .map(|fact| {
                        let line = format!("{} {} {}", fact.subject, fact.predicate, fact.object);
                        format!("- {}", vikram_memory::scrub_secrets(&line))
                    })
                    .filter(|line| !vikram_memory::is_greeting_memory_line(line))
                    .collect();
                if !lines.is_empty() {
                    let mut section = format!("Relevant memory:\n{}", lines.join("\n"));
                    if section.chars().count() > 320 {
                        section = section.chars().take(320).collect();
                    }
                    parts.push(section);
                }
            }
        }

        let lower_prompt = last_user_message.to_ascii_lowercase();
        let matchable: Vec<SkillSummary> = skills
            .iter()
            .filter(|skill| skill.activation != "manual")
            .cloned()
            .collect();
        let matched = matching_skill_names(&matchable, &keywords, &lower_prompt);
        if !matched.is_empty() {
            parts.push(format!(
                "Matching skills (load with skills.read): {}",
                matched.join(", ")
            ));
            let auto_skill = matched.iter().find_map(|name| {
                skills
                    .iter()
                    .find(|skill| &skill.name == name && skill.activation == "auto")
            });
            if let Some(auto_skill) = auto_skill
                && let Ok(document) = SkillLoader::load_body(auto_skill)
            {
                let mut body = document.body.trim().to_owned();
                if body.chars().count() > 600 {
                    body = body.chars().take(600).collect();
                }
                if !body.is_empty() {
                    parts.push(format!("Auto-loaded skill `{}`:\n{body}", auto_skill.name));
                }
            }
        }

        if parts.is_empty() {
            Ok(None)
        } else {
            Ok(Some(parts))
        }
    }
}

fn bootstrap_cactus_plugin(home_dir: Option<&Path>) {
    if cfg!(test) {
        return;
    }
    let cfg = CactusPluginConfig::load_from_home(home_dir);
    if !cfg.is_active() {
        return;
    }
    let engine_ready = plugin_status()
        .ok()
        .and_then(|st| st.get("engine")?.get("ready")?.as_bool())
        .unwrap_or(false);

    if cfg.mode == CactusMode::OnDemand && engine_ready {
        return;
    }

    tokio::spawn(async move {
        let res = tokio::task::spawn_blocking(move || {
            let slugs: Vec<String> = match cfg.mode {
                CactusMode::All => cfg.enabled_model_slugs(),
                CactusMode::OnDemand => {
                    if cfg.is_model_enabled(&cfg.default_text_model) {
                        vec![cfg.default_text_model.clone()]
                    } else if let Some(first) = cfg.enabled_model_slugs().into_iter().next() {
                        vec![first]
                    } else {
                        vec!["needle3".to_owned()]
                    }
                }
                CactusMode::Off => Vec::new(),
            };
            for slug in slugs {
                if let Err(err) = vikram_voice::pull_cactus(&slug, |_, _| {}) {
                    debug!(slug = %slug, error = %err, "cactus background bootstrap skipped");
                    break;
                }
            }
        })
        .await;
        if let Err(err) = res {
            debug!(error = %err, "cactus background bootstrap task failed");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn skill(name: &str, description: &str) -> SkillSummary {
        SkillSummary {
            name: name.to_owned(),
            description: description.to_owned(),
            globs: Vec::new(),
            path: PathBuf::from("/tmp/SKILL.md"),
            activation: "suggested".to_owned(),
        }
    }

    #[test]
    fn resume_keywords_drop_stopwords_and_deduplicate() {
        let words = resume_keywords("Please fix the cargo build, cargo test, and this thing");
        assert_eq!(words, vec!["build", "cargo", "test", "thing"]);
    }

    #[test]
    fn matching_skill_names_match_names_and_keywords() {
        let skills = vec![
            skill("rust-check", "Run cargo clippy and tests"),
            skill("deploy", "Ship releases"),
        ];
        let keywords = vec!["cargo".to_owned(), "parser".to_owned()];
        let names = matching_skill_names(&skills, &keywords, "fix the cargo parser");
        assert_eq!(names, vec!["rust-check"]);
        let poem_keywords = resume_keywords("write a poem");
        assert!(matching_skill_names(&skills, &poem_keywords, "write a poem").is_empty());
    }

    #[tokio::test]
    async fn session_resume_hook_injects_matching_memory_and_skill_on_first_step() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let memory = MemoryFabric::open(dir.path()).await.expect("memory fabric");
        let now = vikram_kernel::now_ms();
        memory
            .graph
            .assert_fact("cargo", "uses", "rust 1.89", 0.9, now, now, "test")
            .await
            .expect("assert fact");
        let hook = SessionResumeHook {
            memory: memory.graph.clone(),
            skills: vec![skill("rust-build", "Repair cargo builds")],
            workspace_root: None,
            vikram_home: None,
            memory_fabric: None,
        };

        let sections = hook
            .session_resume_sections("ses-resume", "Fix the cargo build for the rust project", 1)
            .await
            .expect("hook sections")
            .expect("sections");
        let joined = sections.join("\n");
        assert!(joined.contains("Relevant memory"), "{joined}");
        assert!(joined.contains("cargo"), "{joined}");
        assert!(joined.contains("rust-build"), "{joined}");
        assert!(joined.chars().count() <= 500, "{joined}");

        let no_match = hook
            .session_resume_sections("ses-resume", "Fix the cargo build", 2)
            .await
            .expect("hook sections");
        assert!(no_match.is_none());
        memory.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn session_resume_hook_recalls_own_and_global_facts_but_not_other_sessions() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let memory = MemoryFabric::open(dir.path()).await.expect("memory fabric");
        let now = vikram_kernel::now_ms();
        for (scope, object) in [
            ("session:other", "rust-other"),
            ("session:own", "rust-own"),
            ("global", "rust-global"),
        ] {
            memory
                .graph
                .assert_fact_scoped("cargo", "uses", object, 0.9, now, now, "test", scope, None)
                .await
                .expect("assert scoped fact");
        }
        let hook = SessionResumeHook {
            memory: memory.graph.clone(),
            skills: Vec::new(),
            workspace_root: None,
            vikram_home: None,
            memory_fabric: None,
        };

        let sections = hook
            .session_resume_sections("own", "Fix the cargo build for the rust project", 1)
            .await
            .expect("hook sections")
            .expect("sections");
        let joined = sections.join("\n");
        assert!(joined.contains("rust-own"), "{joined}");
        assert!(joined.contains("rust-global"), "{joined}");
        assert!(!joined.contains("rust-other"), "{joined}");
        assert!(joined.chars().count() <= 500, "{joined}");
        memory.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn resume_hook_auto_loads_auto_skills_and_skips_manual_skills() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let ws = dir.path().join("ws");
        let auto_dir = ws.join(".vikram/skills/auto-skill");
        std::fs::create_dir_all(&auto_dir).unwrap();
        std::fs::write(
            auto_dir.join("SKILL.md"),
            "---\nname: auto-skill\ndescription: \"Repair cargo builds\"\nactivation: auto\n---\n\nAUTO BODY",
        )
        .unwrap();
        let manual_dir = ws.join(".vikram/skills/manual-skill");
        std::fs::create_dir_all(&manual_dir).unwrap();
        std::fs::write(
            manual_dir.join("SKILL.md"),
            "---\nname: manual-skill\ndescription: \"Repair cargo builds\"\nactivation: manual\n---\n\nMANUAL BODY",
        )
        .unwrap();
        let memory = MemoryFabric::open(dir.path()).await.expect("memory");
        let hook = SessionResumeHook {
            memory: memory.graph.clone(),
            skills: Vec::new(),
            workspace_root: Some(ws),
            vikram_home: None,
            memory_fabric: Some(memory.clone()),
        };
        let sections = hook
            .session_resume_sections("ses-resume", "Fix the cargo build for the rust project", 1)
            .await
            .expect("hook sections")
            .expect("sections");
        let joined = sections.join("\n");
        assert!(joined.contains("auto-skill"), "{joined}");
        assert!(
            joined.contains("Auto-loaded skill `auto-skill`"),
            "{joined}"
        );
        assert!(joined.contains("AUTO BODY"), "{joined}");
        assert!(!joined.contains("manual-skill"), "{joined}");
        assert!(!joined.contains("MANUAL BODY"), "{joined}");
        memory.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn dream_scheduler_coalesces_without_overlap() {
        let scheduler = Arc::new(DreamScheduler::new());
        let started = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());

        let make_run = {
            let started = Arc::clone(&started);
            let completed = Arc::clone(&completed);
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            let gate = Arc::clone(&gate);
            move |_sid: String| {
                let started = Arc::clone(&started);
                let completed = Arc::clone(&completed);
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let gate = Arc::clone(&gate);
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(now, Ordering::SeqCst);
                    gate.notified().await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                }
            }
        };

        DreamScheduler::schedule(&scheduler, "s1".to_owned(), make_run.clone()).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while started.load(Ordering::SeqCst) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("first dream run started");

        // While first run is in flight, extra triggers coalesce into one pending rerun.
        DreamScheduler::schedule(&scheduler, "s1".to_owned(), make_run.clone()).await;
        DreamScheduler::schedule(&scheduler, "s1".to_owned(), make_run.clone()).await;
        DreamScheduler::schedule(&scheduler, "s1".to_owned(), make_run.clone()).await;

        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(completed.load(Ordering::SeqCst), 0);
        assert_eq!(
            scheduler.snapshot("s1").await,
            Some(DreamSessionState {
                in_flight: true,
                pending: true,
            })
        );

        // Release first run; coalesced rerun should start.
        gate.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while started.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("coalesced rerun started");

        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);

        // Release rerun; no third run should be scheduled.
        gate.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while completed.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("coalesced rerun completed");

        tokio::task::yield_now().await;
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(completed.load(Ordering::SeqCst), 2);
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.snapshot("s1").await, None);

        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn dream_scheduler_runs_sessions_independently() {
        let scheduler = Arc::new(DreamScheduler::new());
        let started = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Notify::new());

        let make_run = {
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            move |_sid: String| {
                let started = Arc::clone(&started);
                let gate = Arc::clone(&gate);
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    gate.notified().await;
                }
            }
        };

        DreamScheduler::schedule(&scheduler, "s1".to_owned(), make_run.clone()).await;
        DreamScheduler::schedule(&scheduler, "s2".to_owned(), make_run.clone()).await;

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while started.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both sessions started independently");

        gate.notify_waiters();
        scheduler.shutdown().await;
    }

    #[tokio::test]
    async fn presence_pump_updates_pet_from_bus_events() {
        let store = KernelStore::open_in_memory()
            .await
            .expect("in-memory store");
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::default();
        let gum = GumStore::with_flow(vikram_presence::FlowState::Idle);
        let pet = Arc::new(Mutex::new(PetStateMachine::new()));
        let cancel = CancellationToken::new();
        let handle = spawn_presence_pump(
            Arc::clone(&pet),
            bus.clone(),
            belief.clone(),
            gum.clone(),
            cancel.clone(),
        );

        bus.publish(
            "ses-1",
            0,
            vikram_kernel::EventMsg::TextDelta {
                text: "hello".to_owned(),
            },
        )
        .await
        .expect("publish");

        // Give the background pump time to fold the published event, then probe once.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            gum.snapshot().await.flow_state,
            vikram_presence::FlowState::Active
        );
        let frame = {
            let mut guard = pet.lock().await;
            guard.on_event(
                &vikram_kernel::EventMsg::TextDelta {
                    text: "!".to_owned(),
                },
                belief.load().as_ref(),
            )
        };
        assert_eq!(frame.speech_bubble.as_deref(), Some("hello!"));

        cancel.cancel();
        handle.await.expect("presence pump join");
    }

    #[test]
    fn apply_websearch_config_hides_disabled_and_overrides_provider() {
        let registry = ToolRegistry::with_builtins();
        registry.register_core(Arc::new(WebSearchTool::default()));
        assert!(registry.get("web.search").is_some());

        apply_websearch_config(
            &registry,
            Some(&vikram_runtime::WebSearchSelection::Disabled(false)),
        );
        assert!(registry.get("web.search").is_none());

        let provider =
            vikram_runtime::WebSearchSelection::Provider(vikram_runtime::WebSearchConfig {
                provider: "tavily".to_owned(),
                ..Default::default()
            });
        apply_websearch_config(&registry, Some(&provider));
        assert!(registry.get("web.search").is_some());
    }

    #[test]
    fn bound_prefix_message_caps_oversized_blocks_on_line_boundaries() {
        let lines = (0..100)
            .map(|i| format!("- skill-{i}: description for skill number {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let msg = ChatMessage::system(lines);
        let bounded = bound_prefix_message(msg, 300, "… [truncated]");
        assert!(bounded.content.len() <= 320);
        assert!(bounded.content.ends_with("… [truncated]"));
    }

    #[test]
    fn unified_identity_prefix_combines_companion_and_agent_guidance() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let prefix = unified_identity_prefix(tmp.path(), None);
        let joined = prefix
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("draw"));
        assert!(joined.contains("open"));
        assert!(joined.contains("tools.search"));
        assert!(joined.contains("All tools are directly callable"));
        assert!(joined.contains("companion"));
        assert!(!joined.contains("Deferred/MCP tools load"));
        assert!(joined.contains("Workspace root:"));
        assert!(
            joined.contains("memory.note"),
            "must name the durable note tool"
        );
        assert!(joined.contains("memory.search"));
        assert!(joined.contains("USER.md") || joined.contains("\"user\""));
        let est_tokens = joined.chars().count() / 4;
        assert!(
            (250..=450).contains(&est_tokens),
            "expected ~300-400 tokens, got {est_tokens}"
        );
    }

    #[tokio::test]
    async fn measure_tool_registry_token_budget() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = KernelStore::open_in_memory().await.expect("store");
        let bus = EventBus::new(store.clone());
        let memory = MemoryFabric::open(tmp.path().join("memory"))
            .await
            .expect("memory");
        let cron = CronRegistry::new(store.clone());
        let cron_notify = Arc::new(Notify::new());
        let (submit_tx, _submit_rx) = mpsc::channel::<Submission>(4);
        let skills = discover_skills(tmp.path(), None);

        let registry = Arc::new(ToolRegistry::with_builtins());
        let _proc_mgr = register_core_tools_with_handles(
            &registry,
            true,
            SandboxProfile::Off,
            Some(bus.clone()),
        );
        let pending_questions = Arc::new(PendingQuestionRegistry::new());
        registry.register_core(Arc::new(AskUserTool::new(pending_questions, bus.clone())));
        registry.register_core(Arc::new(MemorySearchTool::new(memory.graph.clone())));
        registry.register_core(Arc::new(MemoryNoteTool::new()));
        registry.register_deferred(Arc::new(MemoryAssertTool::new(memory.graph.clone())));
        registry.register_deferred(Arc::new(MemoryForgetTool::new(memory.graph.clone())));
        registry.register_deferred(Arc::new(BotListTool));
        registry.register_deferred(Arc::new(crate::companion_tools::DrawTool::new(bus.clone())));
        registry.register_deferred(Arc::new(crate::companion_tools::PlanStepsTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::OpenTool));
        registry.register_deferred(Arc::new(
            crate::companion_tools::RememberCommitmentTool::new(bus.clone()),
        ));
        registry.register_deferred(Arc::new(crate::companion_tools::UpdateCommitmentTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::ShowListTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::PinAvatarTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::SeePhotoTool));
        registry.register_deferred(Arc::new(crate::companion_tools::SnoozeReminderTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::ListCommitmentsTool));
        registry.register_deferred(Arc::new(crate::companion_tools::StartFocusTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::StopFocusTool));
        registry.register_deferred(Arc::new(crate::companion_tools::ScheduleJobTool));
        registry.register_deferred(Arc::new(crate::companion_tools::ListJobsTool));
        registry.register_deferred(Arc::new(crate::companion_tools::AboutCompanionTool));
        registry.register_deferred(Arc::new(crate::companion_tools::SendAgentTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::StopAgentTool::new(
            bus.clone(),
        )));
        registry.register_deferred(Arc::new(crate::companion_tools::AgentReportTool));
        registry.register_deferred(Arc::new(crate::companion_tools::SyncMemoryTool));
        registry.register_deferred(Arc::new(crate::companion_tools::ExportDiagnosticsTool));
        registry.defer_core_tools(DEFERRED_SPECIALIZED_TOOLS);
        registry.register_deferred(Arc::new(HiveMessageTool));
        registry.register_deferred(Arc::new(HiveStatusTool));
        registry.register_deferred(Arc::new(CronCreateTool {
            registry: cron.clone(),
            notify: Arc::clone(&cron_notify),
        }));
        registry.register_deferred(Arc::new(CronUpdateTool {
            registry: cron.clone(),
            notify: Arc::clone(&cron_notify),
        }));
        registry.register_deferred(Arc::new(CronListTool {
            registry: cron.clone(),
        }));
        registry.register_deferred(Arc::new(CronDeleteTool {
            registry: cron.clone(),
            notify: Arc::clone(&cron_notify),
        }));
        registry.register_deferred(Arc::new(CronToggleTool {
            registry: cron.clone(),
            notify: Arc::clone(&cron_notify),
        }));
        registry.register_deferred(Arc::new(CronRunNowTool {
            registry: cron,
            submit_tx,
            notify: cron_notify,
        }));
        registry.register_deferred(Arc::new(SkillsListTool {
            skills: skills.clone(),
            memory: Some(memory.clone()),
            workspace_root: Some(tmp.path().to_path_buf()),
            vikram_home: None,
        }));
        registry.register_deferred(Arc::new(SkillsReadTool {
            skills,
            memory: Some(memory.clone()),
            workspace_root: Some(tmp.path().to_path_buf()),
            vikram_home: None,
        }));
        registry.register_deferred(Arc::new(SkillCompileTool { memory }));

        let core_specs = registry.core_tool_specs();
        let core_json = serde_json::to_string(&core_specs).expect("serialize core");
        let all_specs: Vec<vikram_loop::ToolSpec> = registry
            .named_tools()
            .into_iter()
            .map(|(_, t)| vikram_loop::ToolSpec {
                name: t.name().to_owned(),
                description: t.description().to_owned(),
                input_schema: t.input_schema(),
            })
            .collect();
        let all_json = serde_json::to_string(&all_specs).expect("serialize all");

        // Every registered tool is exposed directly on each request.
        let active_names: Vec<String> = registry
            .active_tool_specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(active_names.len(), all_specs.len());
        for tool in [
            "tools.search",
            "draw",
            "open",
            "plan_steps",
            "pin_avatar",
            "see_photo",
            "sync_memory",
            "browser.navigate",
            "computer.focus",
        ] {
            assert!(
                registry.get(tool).is_some(),
                "measurement fixture missing {tool}"
            );
            assert!(
                active_names.iter().any(|name| name == tool),
                "active_tool_specs missing {tool}"
            );
        }
        assert!(active_names.iter().any(|name| name == "plan_steps"));
        assert!(active_names.iter().any(|name| name == "browser.navigate"));
        assert!(active_names.iter().any(|name| name == "computer.focus"));

        let unified_chars: usize = unified_identity_prefix(tmp.path(), None)
            .iter()
            .map(|m| m.content.chars().count())
            .sum();

        println!(
            "MEASUREMENT: core_count={} core_chars={} core_tokens_est={} | all_count={} all_chars={} all_tokens_est={} | unified_prefix_chars={} unified_prefix_tokens_est={}",
            core_specs.len(),
            core_json.chars().count(),
            core_json.chars().count() / 4,
            all_specs.len(),
            all_json.chars().count(),
            all_json.chars().count() / 4,
            unified_chars,
            unified_chars / 4,
        );
        println!(
            "CORE_TOOLS: {:?}",
            core_specs
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    fn write_permission_config(home: &Path, body: &str) {
        std::fs::create_dir_all(home).unwrap();
        std::fs::write(crate::settings::config_path(home), body).unwrap();
    }

    #[test]
    fn load_permission_config_parses_rules_and_layers_saved_fallback_only_when_trusted() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        write_permission_config(
            &home,
            r#"{
                "permission": [
                    {"action":"bash","resource":"git *","effect":"deny"},
                    {"action":"bash","resource":"echo *","effect":"ask"},
                    {"action":"bash","resource":"cargo *","effect":"allow"}
                ]
            }"#,
        );
        let saved = SavedPermissionStore::new(home.clone());
        saved
            .record_for_workspace(
                &workspace,
                true,
                "bash",
                &["echo hi".to_owned(), "git status".to_owned()],
            )
            .unwrap();

        // Untrusted workspace: saved file exists on disk but must not be loaded.
        let untrusted = load_permission_config(Some(&home), &workspace).unwrap();
        assert!(!untrusted.trusted_workspace);
        assert!(untrusted.saved_store.is_none());
        let policy = untrusted.policy.expect("configured rules present");
        assert_eq!(
            policy.evaluate("bash", "git status"),
            Some(vikram_loop::RuleEffect::Deny)
        );
        assert_eq!(
            policy.evaluate("bash", "echo hi"),
            Some(vikram_loop::RuleEffect::Ask)
        );
        assert_eq!(
            policy.evaluate("bash", "cargo test"),
            Some(vikram_loop::RuleEffect::Allow)
        );

        // Trusted workspace: saved allow settles the primary ask, while primary deny/allow win.
        crate::mcp_client::set_workspace_mcp_trusted(&workspace, &home, true).unwrap();
        let trusted = load_permission_config(Some(&home), &workspace).unwrap();
        assert!(trusted.trusted_workspace);
        assert!(trusted.saved_store.is_some());
        let policy = trusted.policy.expect("composed policy present");
        assert_eq!(
            policy.evaluate("bash", "git status"),
            Some(vikram_loop::RuleEffect::Deny),
            "primary deny must win over a saved allow"
        );
        assert_eq!(
            policy.evaluate("bash", "echo hi"),
            Some(vikram_loop::RuleEffect::Allow),
            "saved allow must settle the primary ask"
        );
        assert_eq!(
            policy.evaluate("bash", "cargo test"),
            Some(vikram_loop::RuleEffect::Allow)
        );
        assert_eq!(policy.evaluate("bash", "make"), None);
    }

    #[test]
    fn load_permission_config_applies_ordered_permissions_ruleset_last_match_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        write_permission_config(
            &home,
            r#"{
                "permission": [
                    {"action":"bash","resource":"git *","effect":"allow"}
                ],
                "permissions": [
                    {"action":"bash","resource":"git *","effect":"deny"},
                    {"action":"bash","resource":"cargo *","effect":"ask"},
                    {"action":"bash","resource":"cargo test","effect":"allow"}
                ]
            }"#,
        );
        let loaded = load_permission_config(Some(&home), &workspace).unwrap();
        assert_eq!(loaded.configured_rules.len(), 4);
        let policy = loaded.policy.expect("ruleset present");
        assert_eq!(
            policy.evaluate("bash", "git status"),
            Some(vikram_loop::RuleEffect::Deny),
            "later native permissions rule overrides legacy permission rule"
        );
        assert_eq!(
            policy.evaluate("bash", "cargo build"),
            Some(vikram_loop::RuleEffect::Ask)
        );
        assert_eq!(
            policy.evaluate("bash", "cargo test"),
            Some(vikram_loop::RuleEffect::Allow),
            "last matching rule wins"
        );
        assert_eq!(policy.evaluate("bash", "make"), None);

        // Legacy string posture under `permissions` is not treated as rules.
        let legacy_home = dir.path().join("legacy-home");
        write_permission_config(&legacy_home, r#"{"permissions":"auto"}"#);
        let loaded = load_permission_config(Some(&legacy_home), &workspace).unwrap();
        assert!(loaded.configured_rules.is_empty());
        assert!(loaded.policy.is_none());
    }

    #[test]
    fn record_saved_permission_helper_gates_on_trust_and_validates_action() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let store = SavedPermissionStore::new(home);
        assert!(
            !record_saved_permission_for_workspace(
                Some(&store),
                false,
                &workspace,
                "bash",
                "echo hi"
            )
            .unwrap(),
            "untrusted workspace must not persist workspace saved approvals"
        );
        assert!(
            store
                .load_for_workspace(&workspace, true)
                .unwrap()
                .map(|rules| rules.is_empty())
                .unwrap_or(true)
        );
        assert!(
            record_saved_permission_for_workspace(
                Some(&store),
                true,
                &workspace,
                "bash",
                "echo hi"
            )
            .unwrap()
        );
        let rules = store
            .load_for_workspace(&workspace, true)
            .unwrap()
            .expect("trusted workspace rules");
        assert_eq!(
            rules.evaluate("bash", "echo hi"),
            Some(vikram_loop::RuleEffect::Allow)
        );
        assert!(
            record_saved_permission_for_workspace(Some(&store), true, &workspace, "  ", "echo hi")
                .unwrap_err()
                .contains("must not be empty")
        );
    }

    #[test]
    fn load_permission_config_rejects_malformed_rules_and_unreadable_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        // Missing config is an empty permission configuration, not an error.
        let loaded =
            load_permission_config(Some(&dir.path().join("missing-home")), &workspace).unwrap();
        assert!(loaded.policy.is_none());
        assert!(loaded.configured_rules.is_empty());
        assert!(!loaded.trusted_workspace);

        for (name, body, expected) in [
            (
                "invalid-effect",
                r#"{"permission":[{"action":"bash","resource":"*","effect":"perhaps"}]}"#,
                "permission[0]",
            ),
            (
                "non-object-entry",
                r#"{"permission":["bash"]}"#,
                "permission[0]",
            ),
            (
                "missing-field",
                r#"{"permission":[{"action":"bash","resource":"*"}]}"#,
                "permission",
            ),
            (
                "non-array",
                r#"{"permission":{"action":"bash","resource":"*","effect":"allow"}}"#,
                "permission",
            ),
            (
                "empty-action",
                r#"{"permission":[{"action":"","resource":"*","effect":"allow"}]}"#,
                "non-empty",
            ),
            (
                "invalid-native-permissions-effect",
                r#"{"permissions":[{"action":"bash","resource":"*","effect":"perhaps"}]}"#,
                "permissions[0]",
            ),
            (
                "non-object-native-permissions-entry",
                r#"{"permissions":["bash"]}"#,
                "permissions[0]",
            ),
            ("malformed-json", "{not valid json", "is invalid"),
        ] {
            let home = dir.path().join(name);
            write_permission_config(&home, body);
            let err = load_permission_config(Some(&home), &workspace)
                .err()
                .expect("malformed permission config must fail loudly");
            assert!(
                err.contains(expected),
                "{name}: expected error containing `{expected}`, got `{err}`"
            );
        }

        // A non-NotFound read error (invalid UTF-8) is also surfaced as a config error.
        let unreadable_home = dir.path().join("unreadable");
        std::fs::create_dir_all(&unreadable_home).unwrap();
        std::fs::write(crate::settings::config_path(&unreadable_home), [0xff, 0xfe]).unwrap();
        let err = load_permission_config(Some(&unreadable_home), &workspace)
            .err()
            .expect("config read error must fail loudly");
        assert!(
            err.contains("cannot read config"),
            "unexpected read error: {err}"
        );
    }
}
