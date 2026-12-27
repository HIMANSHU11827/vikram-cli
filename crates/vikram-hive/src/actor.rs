//! Unified `MissionActor` contract across Workers, Bots, Subagents, and Verifiers.

use crate::bot::{BotRegistry, intersect_writable_roots};
use crate::subagent::{AgentTurnRequest, SubagentResult, execute_agent_turn};
use crate::verifier::VERIFIER_READONLY_TOOLS;
use crate::{HiveError, NEVER_EXPIRES_MS, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    BlackboardTuple, CapabilityLease, EventBus, KernelStore, SharedBeliefStore, now_ms,
};
use vikram_loop::{ChatMessage, Provider, ToolRegistry};
use vikram_sandbox::SandboxProfile;

/// Default `KernelStore` `blackboard_tuples` space where `MissionActor::dispatch` publishes
/// completion discoveries.
pub const MISSION_DISCOVERY_SPACE: &str = "mission_discovery";

/// Default TTL (1 hour) for discovery tuples published by `MissionActor::dispatch`.
pub const DEFAULT_DISCOVERY_TTL_MS: u64 = 3_600_000;

/// Uniform actor role across all `vikram-hive` execution modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionRole {
    Worker,
    Bot,
    Subagent,
    Verifier,
}

impl MissionRole {
    /// Stable lowercase role label used for session IDs, blackboard kinds, and artifacts.
    pub fn kind_label(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Bot => "bot",
            Self::Subagent => "subagent",
            Self::Verifier => "verifier",
        }
    }
}

/// Specification for dispatching any actor through [`MissionActor::dispatch`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionSpec {
    pub actor_name: String,
    pub role: MissionRole,
    pub task_prompt: String,
    pub parent_lease: CapabilityLease,
    pub writable_paths: Option<Vec<PathBuf>>,
    pub use_worktree: bool,
    pub system_prompt: Option<String>,
    pub allowed_tools: Option<HashSet<String>>,
    pub allow_network: bool,
    pub max_steps: u32,
    pub parent_prefix: Option<Vec<ChatMessage>>,
    pub discovery_space: Option<String>,
    pub discovery_ttl_ms: Option<u64>,
}

impl MissionSpec {
    /// Creates a [`MissionSpec`] with sensible defaults for `role`.
    pub fn new(
        actor_name: impl Into<String>,
        role: MissionRole,
        task_prompt: impl Into<String>,
        parent_lease: CapabilityLease,
    ) -> Self {
        let max_steps = match role {
            MissionRole::Verifier => 8,
            _ => 12,
        };
        Self {
            actor_name: actor_name.into(),
            role,
            task_prompt: task_prompt.into(),
            parent_lease,
            writable_paths: None,
            use_worktree: false,
            system_prompt: None,
            allowed_tools: None,
            allow_network: false,
            max_steps,
            parent_prefix: None,
            discovery_space: None,
            discovery_ttl_ms: None,
        }
    }

    pub fn with_writable_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.writable_paths = Some(paths);
        self
    }

    pub fn with_worktree(mut self, use_worktree: bool) -> Self {
        self.use_worktree = use_worktree;
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    pub fn with_allowed_tools(mut self, tools: HashSet<String>) -> Self {
        self.allowed_tools = Some(tools);
        self
    }

    pub fn with_allow_network(mut self, allow_network: bool) -> Self {
        self.allow_network = allow_network;
        self
    }

    pub fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.max_steps = max_steps;
        self
    }

    pub fn with_discovery_space(mut self, space: impl Into<String>) -> Self {
        self.discovery_space = Some(space.into());
        self
    }

    pub fn with_discovery_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.discovery_ttl_ms = Some(ttl_ms);
        self
    }
}

/// Unified actor dispatcher wrapping [`execute_agent_turn`] and `KernelStore`
/// `blackboard_tuples` discovery publishing.
#[derive(Debug, Default, Clone, Copy)]
pub struct MissionActor;

impl MissionActor {
    /// Dispatches `spec` through [`execute_agent_turn`] with role-appropriate confinement
    /// and publishes a discovery tuple into `KernelStore` (`blackboard_tuples`).
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch(
        spec: &MissionSpec,
        repo_root: &Path,
        provider: &dyn Provider,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
        cancel: CancellationToken,
    ) -> Result<SubagentResult> {
        if spec.actor_name.trim().is_empty() {
            return Err(HiveError::InvalidInput(
                "actor_name must not be empty".to_owned(),
            ));
        }

        let resolved = resolve_actor_params(spec, repo_root, &store).await?;

        let result = execute_agent_turn(AgentTurnRequest {
            kind_label: spec.role.kind_label(),
            agent_name: &spec.actor_name,
            system_prompt: &resolved.system_prompt,
            user_prompt: &spec.task_prompt,
            parent_prefix: spec.parent_prefix.clone(),
            allowed_tools: resolved.allowed_tools.as_ref(),
            writable_roots: &resolved.writable_roots,
            allow_network: resolved.allow_network,
            use_worktree: resolved.use_worktree,
            max_steps: spec.max_steps.max(1),
            parent_lease: &spec.parent_lease,
            repo_root,
            provider,
            registry,
            store: store.clone(),
            bus,
            belief_store,
            sandbox_profile,
            cancel,
        })
        .await?;

        publish_discovery(&store, spec, &result).await?;
        Ok(result)
    }

    /// Queries active discovery tuples published by [`MissionActor::dispatch`].
    pub async fn list_discoveries(
        store: &KernelStore,
        space: Option<&str>,
        role: Option<MissionRole>,
    ) -> Result<Vec<BlackboardTuple>> {
        let space = space.unwrap_or(MISSION_DISCOVERY_SPACE);
        let kind = role.map(MissionRole::kind_label);
        Ok(store.query_tuples(space, kind, now_ms()).await?)
    }
}

struct ResolvedActorParams {
    system_prompt: String,
    allowed_tools: Option<HashSet<String>>,
    writable_roots: Vec<PathBuf>,
    allow_network: bool,
    use_worktree: bool,
}

async fn resolve_actor_params(
    spec: &MissionSpec,
    repo_root: &Path,
    store: &KernelStore,
) -> Result<ResolvedActorParams> {
    match spec.role {
        MissionRole::Verifier => {
            let readonly_tools = narrow_verifier_tools(&spec.parent_lease, spec.allowed_tools.as_ref());
            let system_prompt = spec.system_prompt.clone().unwrap_or_else(|| {
                "You are an adversarial code reviewer. Evaluate ONLY the supplied diff and \
                 acceptance criteria from a fresh read-only context."
                    .to_owned()
            });
            Ok(ResolvedActorParams {
                system_prompt,
                allowed_tools: Some(readonly_tools),
                writable_roots: Vec::new(),
                allow_network: false,
                use_worktree: false,
            })
        }
        MissionRole::Bot => {
            let bot = BotRegistry::new(store.clone())
                .get_bot_by_name(&spec.actor_name)
                .await?;
            if let Some(bot) = bot {
                let model_note = bot
                    .preferred_model
                    .as_deref()
                    .map(|m| format!("\nPreferred model: {m}"))
                    .unwrap_or_default();
                let system_prompt = spec.system_prompt.clone().unwrap_or_else(|| {
                    format!(
                        "You are permanent specialist bot `{}` (role: {}).{model_note}\n\n{}",
                        bot.name, bot.role, bot.soul_prompt
                    )
                });
                let writable_roots = match &spec.writable_paths {
                    Some(task_paths) => {
                        intersect_writable_roots(&bot.writable_roots, task_paths, repo_root)
                    }
                    None => bot.writable_roots,
                };
                let allowed_tools = match (&bot.allowed_tools, &spec.allowed_tools) {
                    (Some(a), Some(b)) => Some(a.intersection(b).cloned().collect()),
                    (Some(a), None) => Some(a.clone()),
                    (None, Some(b)) => Some(b.clone()),
                    (None, None) => None,
                };
                Ok(ResolvedActorParams {
                    system_prompt,
                    allowed_tools,
                    writable_roots,
                    allow_network: bot.allow_network && spec.allow_network,
                    use_worktree: spec.use_worktree,
                })
            } else {
                Ok(ResolvedActorParams {
                    system_prompt: spec.system_prompt.clone().unwrap_or_else(|| {
                        format!(
                            "You are specialist bot `{}`.\nTask: {}",
                            spec.actor_name, spec.task_prompt
                        )
                    }),
                    allowed_tools: spec.allowed_tools.clone(),
                    writable_roots: spec.writable_paths.clone().unwrap_or_default(),
                    allow_network: spec.allow_network,
                    use_worktree: spec.use_worktree,
                })
            }
        }
        MissionRole::Subagent | MissionRole::Worker => {
            let system_prompt = spec.system_prompt.clone().unwrap_or_else(|| {
                format!(
                    "You are {} `{}`.\nObjective: {}",
                    spec.role.kind_label(),
                    spec.actor_name,
                    spec.task_prompt
                )
            });
            Ok(ResolvedActorParams {
                system_prompt,
                allowed_tools: spec.allowed_tools.clone(),
                writable_roots: spec.writable_paths.clone().unwrap_or_default(),
                allow_network: spec.allow_network,
                use_worktree: spec.use_worktree,
            })
        }
    }
}

fn narrow_verifier_tools(
    parent_lease: &CapabilityLease,
    requested: Option<&HashSet<String>>,
) -> HashSet<String> {
    let base: HashSet<String> = VERIFIER_READONLY_TOOLS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let after_parent = match &parent_lease.allowed_tools {
        Some(allowed) => base.intersection(allowed).cloned().collect(),
        None => base,
    };
    match requested {
        Some(req) => after_parent.intersection(req).cloned().collect(),
        None => after_parent,
    }
}

async fn publish_discovery(
    store: &KernelStore,
    spec: &MissionSpec,
    result: &SubagentResult,
) -> Result<()> {
    let now = now_ms();
    let ttl = spec.discovery_ttl_ms.unwrap_or(DEFAULT_DISCOVERY_TTL_MS);
    let expires_ms = now.saturating_add(ttl).min(NEVER_EXPIRES_MS);
    let space = spec
        .discovery_space
        .as_deref()
        .unwrap_or(MISSION_DISCOVERY_SPACE);
    let tuple = BlackboardTuple {
        id: format!("mission:{}:{}", spec.role.kind_label(), result.session_id),
        space: space.to_owned(),
        kind: spec.role.kind_label().to_owned(),
        payload: serde_json::json!({
            "session_id": result.session_id,
            "role": spec.role,
            "actor_name": spec.actor_name,
            "outcome": result.outcome,
            "assistant_text": result.assistant_text,
            "artifact_uri": result.artifact_uri,
            "worktree_branch": result.worktree_branch,
            "diff_summary": result.diff_summary,
        }),
        owner: spec.actor_name.clone(),
        expires_ms,
        created_ms: now,
    };
    store.put_tuple(tuple).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::BotDefinition;
    use async_trait::async_trait;
    use tempfile::TempDir;
    use vikram_kernel::{TokenUsage, TurnOutcome};
    use vikram_loop::provider::StopReason;
    use vikram_loop::{
        CompletionRequest, ProviderError, ProviderEvent, ProviderStream, ScriptedProvider,
        ScriptedResponse,
    };

    struct EchoActorProvider;

    #[async_trait]
    impl Provider for EchoActorProvider {
        async fn stream(
            &self,
            req: CompletionRequest,
            cancel: CancellationToken,
        ) -> std::result::Result<ProviderStream, ProviderError> {
            let sys = req
                .prefix
                .first()
                .map(|m| m.content.as_str())
                .unwrap_or_default()
                .to_owned();
            let user = req
                .transcript
                .first()
                .map(|m| m.content.as_str())
                .unwrap_or_default()
                .to_owned();
            ScriptedProvider::new(vec![ScriptedResponse::events(vec![
                ProviderEvent::TextDelta(format!("sys={sys} | user={user}")),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ])])
            .stream(req, cancel)
            .await
        }
    }

    fn root_lease(repo_root: &Path) -> CapabilityLease {
        let now = now_ms();
        CapabilityLease::new_root(
            now,
            now + 600_000,
            None,
            vec![repo_root.to_path_buf()],
            true,
            3,
        )
    }

    #[tokio::test]
    async fn mission_actor_dispatches_all_roles_and_publishes_blackboard_discoveries() {
        let ws = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::default();
        let registry = Arc::new(ToolRegistry::with_readonly_builtins());
        let provider = EchoActorProvider;
        let lease = root_lease(ws.path());

        // Persist a permanent bot to verify Bot role picks up its soul_prompt.
        BotRegistry::new(store.clone())
            .save_bot(&BotDefinition {
                id: "bot-1".to_owned(),
                name: "rust-bot".to_owned(),
                role: "reviewer".to_owned(),
                soul_prompt: "SOUL: check rust lifetimes".to_owned(),
                preferred_model: None,
                allowed_tools: None,
                writable_roots: vec![ws.path().to_path_buf()],
                allow_network: false,
                created_ms: now_ms(),
            })
            .await
            .unwrap();

        let worker_spec = MissionSpec::new(
            "alpha-worker",
            MissionRole::Worker,
            "inspect crate layout",
            lease.clone(),
        )
        .with_writable_paths(vec![ws.path().to_path_buf()]);
        let worker_res = MissionActor::dispatch(
            &worker_spec,
            ws.path(),
            &provider,
            registry.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(worker_res.outcome, TurnOutcome::Completed);
        assert!(worker_res.session_id.starts_with("worker-alpha-worker-"));
        assert!(worker_res.assistant_text.contains("inspect crate layout"));

        let bot_spec = MissionSpec::new("rust-bot", MissionRole::Bot, "audit actor", lease.clone());
        let bot_res = MissionActor::dispatch(
            &bot_spec,
            ws.path(),
            &provider,
            registry.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(bot_res.outcome, TurnOutcome::Completed);
        assert!(bot_res.session_id.starts_with("bot-rust-bot-"));
        assert!(bot_res.assistant_text.contains("SOUL: check rust lifetimes"));

        let subagent_spec = MissionSpec::new(
            "scout",
            MissionRole::Subagent,
            "find references",
            lease.clone(),
        );
        let sub_res = MissionActor::dispatch(
            &subagent_spec,
            ws.path(),
            &provider,
            registry.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(sub_res.outcome, TurnOutcome::Completed);
        assert!(sub_res.session_id.starts_with("subagent-scout-"));

        // Verifier must ignore writable_paths / use_worktree and run read-only.
        let verifier_spec = MissionSpec::new(
            "gatekeeper",
            MissionRole::Verifier,
            "verify diff",
            lease.clone(),
        )
        .with_writable_paths(vec![ws.path().to_path_buf()])
        .with_worktree(true);
        let ver_res = MissionActor::dispatch(
            &verifier_spec,
            ws.path(),
            &provider,
            registry,
            store.clone(),
            bus,
            belief,
            SandboxProfile::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(ver_res.outcome, TurnOutcome::Completed);
        assert!(ver_res.session_id.starts_with("verifier-gatekeeper-"));
        assert!(ver_res.worktree_branch.is_none());

        // All 4 discoveries are published in blackboard_tuples.
        let all_discoveries = MissionActor::list_discoveries(&store, None, None)
            .await
            .unwrap();
        assert_eq!(all_discoveries.len(), 4);

        let bot_discoveries =
            MissionActor::list_discoveries(&store, None, Some(MissionRole::Bot))
                .await
                .unwrap();
        assert_eq!(bot_discoveries.len(), 1);
        assert_eq!(bot_discoveries[0].owner, "rust-bot");
        assert_eq!(bot_discoveries[0].payload["session_id"], bot_res.session_id);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn mission_actor_rejects_empty_name_and_exhausted_depth() {
        let ws = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::default();
        let registry = Arc::new(ToolRegistry::with_readonly_builtins());
        let provider = EchoActorProvider;

        let empty_name = MissionSpec::new("  ", MissionRole::Worker, "noop", root_lease(ws.path()));
        let err = MissionActor::dispatch(
            &empty_name,
            ws.path(),
            &provider,
            registry.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, HiveError::InvalidInput(_)));

        let now = now_ms();
        let zero_depth =
            CapabilityLease::new_root(now, now + 60_000, None, vec![], false, 0);
        let exhausted = MissionSpec::new("w1", MissionRole::Subagent, "noop", zero_depth);
        let err = MissionActor::dispatch(
            &exhausted,
            ws.path(),
            &provider,
            registry,
            store.clone(),
            bus,
            belief,
            SandboxProfile::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, HiveError::Kernel(_)));

        store.shutdown().await.unwrap();
    }
}
