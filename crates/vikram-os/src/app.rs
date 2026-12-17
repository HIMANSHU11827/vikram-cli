//! Full 4-Plane scoped runtime container (`VikramOsApp`) wiring Kernel, Loop,
//! Tools, Memory, Hive, Presence, Gateway, and Wasm plugins without globals.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use vikram_gateway_v2::GatewayState;
use vikram_hive::{
    BotListTool, BotRegistry, BotRunTool, HiveMessageTool, HiveRegistry, HiveStatusTool,
    SubagentSpawnTool,
};
use vikram_kernel::{CapabilityLease, EventBus, KernelStore, Op, SharedBeliefStore, Submission};
use vikram_loop::{
    AskUserTool, ChatMessage, CoordinatorConfig, FileStampTracker, LcmManager, LoopHook,
    PathLockTable, PendingQuestionRegistry, PermissionPosture, Provider, SessionCoordinator,
    ToolRegistry, TurnPolicyConfig, VerifyRunner, load_instruction_ladder,
};
use vikram_memory::MemoryFabric;
use vikram_presence::{GumStore, PetStateMachine, ReflexRouter, TalkerEngine};
use vikram_providers::vikram_home_dir;
use vikram_sandbox::SandboxProfile;
use vikram_tools::{
    ProcessManager, SkillSummary, WasmPluginHost, register_core_tools_with_handles,
};

use crate::cron::{
    CronCreateTool, CronDeleteTool, CronListTool, CronRegistry, CronRunNowTool, CronToggleTool,
    spawn_scheduler,
};
use crate::extensions::{
    SkillsListTool, SkillsReadTool, discover_skills, filter_quarantined_skills,
    format_skills_prefix, load_verified_plugins,
};
use crate::mcp_client::{McpClientManager, McpServerStatus};
use crate::memory_tools::{MemoryAssertTool, MemorySearchTool};
use crate::runtime::{KernelBase, Result, stable_prefix_for};
use crate::verify::CargoCheckRunner;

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
    pub pet: PetStateMachine,
    pub root_lease: CapabilityLease,
    pub plugin_host: Arc<WasmPluginHost>,
    pub pending_questions: Arc<PendingQuestionRegistry>,
    pub coordinator: Option<Arc<SessionCoordinator>>,
    pub gateway_state: GatewayState,
    pub provider: Option<Arc<dyn Provider>>,
    pub sandbox_profile: SandboxProfile,
    pub permissions: PermissionPosture,
    submit_tx: mpsc::Sender<Submission>,
    cron_notify: Arc<Notify>,
    forwarder_cancel: CancellationToken,
    forwarder_join: Mutex<Option<JoinHandle<()>>>,
    cron_join: Mutex<Option<JoinHandle<()>>>,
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

    /// Builds a lightweight [`AppRuntime`] view over this app's shared kernel state.
    ///
    /// Enables CRUD/info command handlers that take `&AppRuntime` to reuse an already-open
    /// full app without opening a second store.
    pub fn to_runtime(&self) -> crate::runtime::AppRuntime {
        crate::runtime::AppRuntime {
            workspace_root: self.workspace_root.clone(),
            data_dir: self.data_dir.clone(),
            store: self.store.clone(),
            bus: self.bus.clone(),
            belief: self.belief.clone(),
            registry: Arc::clone(&self.registry),
            provider: self.provider.clone(),
            lease: self.root_lease.clone(),
            sandbox: self.sandbox_profile,
            allow_code_mode: false,
            permissions: self.permissions,
        }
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
        let permissions = policy.permissions;
        let memory = MemoryFabric::open(data_dir.join("memory")).await?;
        let bots = BotRegistry::new(store.clone()).with_bus(bus.clone());
        let hives = HiveRegistry::new(store.clone()).with_bus(bus.clone());
        let cron = CronRegistry::new(store.clone());
        let cron_notify = Arc::new(Notify::new());
        let reflex = ReflexRouter::default();
        let gum = GumStore::new();
        let pet = PetStateMachine::new();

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
            registry.register_core(Arc::new(BotListTool));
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
            }));
            registry.register_core(Arc::new(SkillsReadTool {
                skills: skills.clone(),
                memory: Some(memory.clone()),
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
            let mut stable_prefix = stable_prefix_for(&workspace_root);
            stable_prefix.extend(load_instruction_ladder(&workspace_root));
            if let Some(mem_msg) = &memory_prefix {
                stable_prefix.push(mem_msg.clone());
            }
            if let Some(skills_msg) = format_skills_prefix(&skills) {
                stable_prefix.push(skills_msg);
            }
            if let Some(mcp_msg) = format_mcp_prefix(&mcp.statuses) {
                stable_prefix.push(mcp_msg);
            }

            let mut hooks = policy.hooks.clone();
            hooks.push(Arc::clone(&plugin_host) as Arc<dyn LoopHook>);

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
                .with_hooks(hooks),
            );

            let fwd_cancel = forwarder_cancel.clone();
            let fwd_coord = Arc::clone(&coordinator);
            let fwd_proc_mgr = Arc::clone(&proc_mgr);
            let fwd_questions = Arc::clone(&pending_questions);
            let fwd_bots = bots.clone();
            let fwd_hives = hives.clone();
            let forwarder_join = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = fwd_cancel.cancelled() => break,
                        maybe_sub = submit_rx.recv() => {
                            let Some(mut sub) = maybe_sub else { break; };
                            if matches!(sub.op, Op::BackgroundActiveTool) {
                                fwd_proc_mgr.request_background_active();
                                continue;
                            }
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
            permissions,
            submit_tx,
            cron_notify,
            forwarder_cancel,
            forwarder_join: Mutex::new(forwarder_join),
            cron_join: Mutex::new(cron_join),
        })
    }

    /// Returns a submission sender wired to `self.coordinator`.
    pub fn sender(&self) -> mpsc::Sender<Submission> {
        self.submit_tx.clone()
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
        let provider = self.require_provider()?;
        let mut stable_prefix = stable_prefix_for(&self.workspace_root);
        stable_prefix.extend(load_instruction_ladder(&self.workspace_root));
        if let Some(mem_msg) = &self.memory_prefix {
            stable_prefix.push(mem_msg.clone());
        }
        if let Some(skills_msg) = format_skills_prefix(&self.skills) {
            stable_prefix.push(skills_msg);
        }
        if let Some(mcp_msg) = format_mcp_prefix(&self.mcp.statuses) {
            stable_prefix.push(mcp_msg);
        }

        let mut hooks = policy.hooks.clone();
        hooks.push(Arc::clone(&self.plugin_host) as Arc<dyn LoopHook>);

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

    /// Gracefully shuts down the cron scheduler, submission forwarder, MCP clients,
    /// session coordinator, memory graph, and store.
    pub async fn shutdown(&self) {
        self.forwarder_cancel.cancel();
        if let Some(join) = self.cron_join.lock().await.take() {
            let _ = join.await;
        }
        if let Some(join) = self.forwarder_join.lock().await.take() {
            let _ = join.await;
        }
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
