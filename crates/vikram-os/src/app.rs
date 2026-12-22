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

use vikram_contracts::cactus_plugin::{CactusMode, CactusPluginConfig, plugin_status};
use vikram_gateway_v2::GatewayState;
use vikram_hive::{
    BotListTool, BotRegistry, BotRunTool, HiveMessageTool, HiveRegistry, HiveStatusTool,
    SubagentSpawnTool,
};
use vikram_kernel::{CapabilityLease, EventBus, KernelStore, Op, SharedBeliefStore, Submission};
use vikram_loop::{
    AskUserTool, ChatMessage, CoordinatorConfig, FileStampTracker, LcmManager, LoopError, LoopHook,
    PathLockTable, PendingQuestionRegistry, PermissionPosture, Provider, ReasoningMode,
    SessionCoordinator, ToolRegistry, TurnPolicyConfig, VerifyRunner, load_instruction_ladder,
};
use vikram_memory::MemoryFabric;
use vikram_presence::{GumStore, PetStateMachine, ReflexRouter, TalkerEngine};
use vikram_providers::vikram_home_dir;
use vikram_sandbox::SandboxProfile;
use vikram_tools::{
    ProcessManager, SkillLoader, SkillSummary, WasmPluginHost, register_core_tools_with_handles,
};

use crate::cron::{
    CronCreateTool, CronDeleteTool, CronListTool, CronRegistry, CronRunNowTool, CronToggleTool,
    CronUpdateTool, spawn_scheduler,
};
use crate::extensions::{
    SkillsListTool, SkillsReadTool, discover_skills, filter_quarantined_skills,
    format_skills_prefix, load_verified_plugins,
};
use crate::mcp_client::{McpClientManager, McpServerStatus};
use crate::memory_tools::{
    MemoryAssertTool, MemoryForgetTool, MemorySearchTool, workspace_memory_scope,
};
use crate::runtime::{
    KernelBase, Result, companion_persona, extend_context_prefix, memory_files_block,
    stable_prefix_for,
};
use crate::skill_compile::SkillCompileTool;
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
    pub plugin_warnings: Vec<String>,
    pub memory_prefix: Option<ChatMessage>,
    pub mcp: Arc<McpClientManager>,
    pub reflex: ReflexRouter,
    pub gum: GumStore,
    pub talker: TalkerEngine,
    pub pet: Arc<Mutex<PetStateMachine>>,
    pub root_lease: CapabilityLease,
    pub plugin_host: Arc<WasmPluginHost>,
    pub pending_questions: Arc<PendingQuestionRegistry>,
    pub coordinator: Option<Arc<SessionCoordinator>>,
    pub gateway_state: GatewayState,
    pub provider: Option<Arc<dyn Provider>>,
    pub sandbox_profile: SandboxProfile,
    pub allow_code_mode: bool,
    pub permissions: Arc<std::sync::Mutex<PermissionPosture>>,
    pub reasoning: Arc<std::sync::Mutex<ReasoningMode>>,
    submit_tx: mpsc::Sender<Submission>,
    cron_notify: Arc<Notify>,
    forwarder_cancel: CancellationToken,
    forwarder_join: Mutex<Option<JoinHandle<()>>>,
    cron_join: Mutex<Option<JoinHandle<()>>>,
    dream_scheduler: Arc<DreamScheduler>,
    dream_listener_join: Mutex<Option<JoinHandle<()>>>,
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
        policy: TurnPolicyConfig,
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
        let memory = MemoryFabric::open(data_dir.join("memory")).await?;
        let bots = BotRegistry::new(store.clone()).with_bus(bus.clone());
        let hives = HiveRegistry::new(store.clone()).with_bus(bus.clone());
        let cron = CronRegistry::new(store.clone());
        let cron_notify = Arc::new(Notify::new());
        let reflex = ReflexRouter::default();
        let gum = GumStore::new();
        let pet = Arc::new(Mutex::new(PetStateMachine::new()));

        let (submit_tx, mut submit_rx) = mpsc::channel::<Submission>(64);
        let home_dir = vikram_home_dir();
        let skills = discover_skills(&workspace_root, home_dir.as_deref());
        let skills = filter_quarantined_skills(skills, &memory).await;

        let registry = Arc::new(ToolRegistry::with_builtins());
        let proc_mgr = register_core_tools_with_handles(
            &registry,
            allow_code_mode,
            sandbox_profile,
            Some(bus.clone()),
        );
        let pending_questions = Arc::new(PendingQuestionRegistry::new());
        if provider.is_some() {
            registry.register_core(Arc::new(AskUserTool::new(
                Arc::clone(&pending_questions),
                bus.clone(),
            )));
            registry.register_core(Arc::new(MemorySearchTool::new(memory.graph.clone())));
            registry.register_core(Arc::new(MemoryAssertTool::new(memory.graph.clone())));
            registry.register_core(Arc::new(MemoryForgetTool::new(memory.graph.clone())));
            registry.register_core(Arc::new(BotListTool));
            registry.register_core(Arc::new(crate::companion_tools::DrawTool::new(bus.clone())));
            registry.register_core(Arc::new(crate::companion_tools::PlanStepsTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::OpenTool));
            registry.register_core(Arc::new(
                crate::companion_tools::RememberCommitmentTool::new(bus.clone()),
            ));
            registry.register_core(Arc::new(crate::companion_tools::UpdateCommitmentTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::ShowListTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::PinAvatarTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::SeePhotoTool));
            registry.register_core(Arc::new(crate::companion_tools::SnoozeReminderTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::ListCommitmentsTool));
            registry.register_core(Arc::new(crate::companion_tools::StartFocusTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::StopFocusTool));
            registry.register_core(Arc::new(crate::companion_tools::ScheduleJobTool));
            registry.register_core(Arc::new(crate::companion_tools::ListJobsTool));
            registry.register_core(Arc::new(crate::companion_tools::AboutCompanionTool));
            registry.register_core(Arc::new(crate::companion_tools::SendAgentTool::new(
                bus.clone(),
            )));
            registry.register_core(Arc::new(crate::companion_tools::StopAgentTool));
            registry.register_core(Arc::new(crate::companion_tools::AgentReportTool));
            registry.register_core(Arc::new(crate::companion_tools::SyncMemoryTool));
            registry.register_core(Arc::new(crate::companion_tools::ExportDiagnosticsTool));
        }
        if let Some(provider) = &provider {
            registry.register_core(Arc::new(BotRunTool::new(
                Arc::clone(provider),
                Arc::clone(&registry),
                bus.clone(),
                belief.clone(),
                sandbox_profile,
            )));
            registry.register_core(Arc::new(SubagentSpawnTool::new(
                Arc::clone(provider),
                Arc::clone(&registry),
                bus.clone(),
                belief.clone(),
                sandbox_profile,
            )));
        }
        if provider.is_some() {
            registry.register_core(Arc::new(HiveMessageTool));
            registry.register_core(Arc::new(HiveStatusTool));
            registry.register_core(Arc::new(CronCreateTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_core(Arc::new(CronUpdateTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_core(Arc::new(CronListTool {
                registry: cron.clone(),
            }));
            registry.register_core(Arc::new(CronDeleteTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_core(Arc::new(CronToggleTool {
                registry: cron.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_core(Arc::new(CronRunNowTool {
                registry: cron.clone(),
                submit_tx: submit_tx.clone(),
                notify: Arc::clone(&cron_notify),
            }));
            registry.register_core(Arc::new(SkillsListTool {
                skills: skills.clone(),
                memory: Some(memory.clone()),
                workspace_root: Some(workspace_root.clone()),
                vikram_home: home_dir.clone(),
            }));
            registry.register_core(Arc::new(SkillsReadTool {
                skills: skills.clone(),
                memory: Some(memory.clone()),
                workspace_root: Some(workspace_root.clone()),
                vikram_home: home_dir.clone(),
            }));
            registry.register_core(Arc::new(SkillCompileTool {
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
        let memory_prefix = format_memory_prefix(&memory).await;

        let forwarder_cancel = CancellationToken::new();
        let (coordinator, forwarder_join, cron_join) = if let Some(provider) = provider.clone() {
            let persona = companion_persona(home_dir.as_deref());
            let mut stable_prefix = stable_prefix_for(&workspace_root, Some(&persona));
            extend_context_prefix(
                &mut stable_prefix,
                load_instruction_ladder(&workspace_root),
                memory_prefix.as_ref(),
                format_skills_prefix(&skills),
                format_mcp_prefix(&mcp.statuses),
            );
            if let Some(mem_files) = home_dir.as_deref().and_then(memory_files_block) {
                stable_prefix.push(mem_files);
            }

            let policy = attach_opt_in_critic(policy, sandbox_profile);
            let policy = attach_goal_check_runner(policy, sandbox_profile);
            let mut hooks = policy.hooks.clone();
            hooks.push(Arc::clone(&plugin_host) as Arc<dyn LoopHook>);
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

        let gateway_state = GatewayState::new(
            bus.clone(),
            belief.clone(),
            store.clone(),
            Arc::clone(&registry),
            submit_tx.clone(),
            root_lease.clone(),
            workspace_root.clone(),
        );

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
            plugin_warnings: plugin_report.warnings,
            memory_prefix,
            mcp,
            reflex,
            gum,
            talker,
            pet,
            root_lease,
            plugin_host,
            pending_questions,
            coordinator,
            gateway_state,
            provider,
            sandbox_profile,
            allow_code_mode,
            permissions: Arc::new(std::sync::Mutex::new(initial_permissions)),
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
        let mut stable_prefix = system_override.unwrap_or_else(|| {
            let persona = companion_persona(vikram_home_dir().as_deref());
            stable_prefix_for(&self.workspace_root, Some(&persona))
        });
        extend_context_prefix(
            &mut stable_prefix,
            load_instruction_ladder(&self.workspace_root),
            self.memory_prefix.as_ref(),
            format_skills_prefix(&self.skills),
            format_mcp_prefix(&self.mcp.statuses),
        );
        if let Some(mem_files) = vikram_home_dir().as_deref().and_then(memory_files_block) {
            stable_prefix.push(mem_files);
        }

        let mut policy = attach_opt_in_critic(policy, self.sandbox_profile);
        policy.permissions = self.permission_posture();
        let policy = attach_goal_check_runner(policy, self.sandbox_profile);
        let mut hooks = policy.hooks.clone();
        hooks.push(Arc::clone(&self.plugin_host) as Arc<dyn LoopHook>);
        hooks.push(Arc::new(SessionResumeHook {
            memory: self.memory.graph.clone(),
            skills: self.skills.clone(),
            workspace_root: Some(self.workspace_root.clone()),
            vikram_home: vikram_home_dir(),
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

/// Spawns a background presence pump that folds live bus events into the pet state machine.
///
/// The pump loads the latest belief snapshot for each event and stops cleanly when `cancel` is
/// cancelled or the event bus closes.
pub fn spawn_presence_pump(
    pet: Arc<Mutex<PetStateMachine>>,
    bus: EventBus,
    belief: SharedBeliefStore,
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
                    warn!(skipped, "presence pump lagged; continuing");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let snapshot = belief.load();
            let mut guard = pet.lock().await;
            guard.on_event(&event.msg, snapshot.as_ref());
        }
    })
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
        "Connected external MCP servers (call `tools.search` with `mcp.<server>` to load deferred tools):\n{}",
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
        let scrubbed = vikram_memory::scrub_secrets(&raw);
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
        let pet = Arc::new(Mutex::new(PetStateMachine::new()));
        let cancel = CancellationToken::new();
        let handle = spawn_presence_pump(
            Arc::clone(&pet),
            bus.clone(),
            belief.clone(),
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
}
