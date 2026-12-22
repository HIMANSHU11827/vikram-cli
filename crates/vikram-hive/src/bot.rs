//! Permanent, reusable specialist Bots persisted in `KernelStore` and executed on `vikram-loop`.

use crate::leases::normalize_for_root;
use crate::subagent::{AgentTurnRequest, SubagentResult, execute_agent_turn};
use crate::{HiveError, NEVER_EXPIRES_MS, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use vikram_kernel::{
    BlackboardTuple, CapabilityLease, EntityType, EventBus, EventMsg, KernelStore,
    RegistryChangeKind, SharedBeliefStore, TurnOutcome, now_ms,
};
use vikram_loop::{
    Provider, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry,
};
use vikram_sandbox::SandboxProfile;

pub const BOTS_SPACE: &str = "bots";
const BOT_KIND: &str = "bot_definition";

/// Permanent, reusable specialist Bot persisted in `KernelStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDefinition {
    pub id: String,
    pub name: String,
    pub role: String,
    pub soul_prompt: String,
    pub preferred_model: Option<String>,
    pub allowed_tools: Option<HashSet<String>>,
    pub writable_roots: Vec<PathBuf>,
    pub allow_network: bool,
    pub created_ms: u64,
}

/// Durable CRUD registry for permanent [`BotDefinition`] records in `KernelStore`.
#[derive(Debug, Clone)]
pub struct BotRegistry {
    store: KernelStore,
    bus: Option<EventBus>,
}

impl BotRegistry {
    /// Creates a registry backed by `store` under `blackboard_tuples` space `"bots"`.
    pub fn new(store: KernelStore) -> Self {
        Self { store, bus: None }
    }

    /// Attaches an [`EventBus`] so registry mutations publish [`EventMsg::RegistryChanged`].
    pub fn with_bus(mut self, bus: EventBus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Saves or updates a [`BotDefinition`] durably in `KernelStore`.
    pub async fn save_bot(&self, bot: &BotDefinition) -> Result<()> {
        if bot.name.trim().is_empty() {
            return Err(HiveError::InvalidInput(
                "bot name must not be empty".to_owned(),
            ));
        }
        let existed = self.get_bot_by_name(&bot.name).await?.is_some();
        let tuple = BlackboardTuple {
            id: format!("bot:{}", bot.name),
            space: BOTS_SPACE.to_owned(),
            kind: BOT_KIND.to_owned(),
            payload: serde_json::to_value(bot)?,
            owner: bot.name.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: bot.created_ms,
        };
        self.store.put_tuple(tuple).await?;
        if let Some(ref bus) = self.bus {
            let _ = bus
                .publish(
                    "registry",
                    0,
                    EventMsg::RegistryChanged {
                        entity_type: EntityType::Bot,
                        entity_id: bot.name.clone(),
                        name: bot.name.clone(),
                        change: if existed {
                            RegistryChangeKind::Updated
                        } else {
                            RegistryChangeKind::Created
                        },
                    },
                )
                .await;
        }
        debug!(bot = %bot.name, role = %bot.role, "saved permanent bot definition");
        Ok(())
    }

    /// Fetches a permanent bot by unique `name`.
    pub async fn get_bot_by_name(&self, name: &str) -> Result<Option<BotDefinition>> {
        let bots = self.list_bots().await?;
        Ok(bots.into_iter().find(|b| b.name == name))
    }

    /// Lists all persisted bots in creation order.
    pub async fn list_bots(&self) -> Result<Vec<BotDefinition>> {
        let tuples = self
            .store
            .query_tuples(BOTS_SPACE, Some(BOT_KIND), now_ms())
            .await?;
        let mut bots = Vec::with_capacity(tuples.len());
        for tuple in tuples {
            bots.push(serde_json::from_value(tuple.payload)?);
        }
        Ok(bots)
    }

    /// Soft-deletes a bot by setting its tuple expiration to 0.
    pub async fn delete_bot(&self, name: &str) -> Result<bool> {
        let tuples = self
            .store
            .query_tuples(BOTS_SPACE, Some(BOT_KIND), now_ms())
            .await?;
        let target_id = format!("bot:{name}");
        for mut tuple in tuples {
            if tuple.id == target_id {
                tuple.expires_ms = 0;
                self.store.put_tuple(tuple).await?;
                if let Some(ref bus) = self.bus {
                    let _ = bus
                        .publish(
                            "registry",
                            0,
                            EventMsg::RegistryChanged {
                                entity_type: EntityType::Bot,
                                entity_id: name.to_owned(),
                                name: name.to_owned(),
                                change: RegistryChangeKind::Removed,
                            },
                        )
                        .await;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Executes a permanent [`BotDefinition`] on `vikram_loop::run_turn`.
#[derive(Debug, Default, Clone, Copy)]
pub struct BotRunner;

impl BotRunner {
    /// Looks up `bot_name` in [`BotRegistry`], binds its persistent `soul_prompt` into the
    /// immutable `L0` prefix and narrows its [`CapabilityLease`], executes on `vikram_loop::run_turn`,
    /// and returns [`SubagentResult`].
    #[allow(clippy::too_many_arguments)]
    pub async fn run_bot(
        &self,
        bot_name: &str,
        objective: &str,
        use_worktree: bool,
        max_steps: u32,
        parent_lease: &CapabilityLease,
        repo_root: &Path,
        provider: &dyn Provider,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
        cancel: CancellationToken,
    ) -> Result<SubagentResult> {
        self.run_bot_scoped(
            bot_name,
            objective,
            use_worktree,
            max_steps,
            None,
            parent_lease,
            repo_root,
            provider,
            registry,
            store,
            bus,
            belief_store,
            sandbox_profile,
            cancel,
        )
        .await
    }

    /// Executes `bot_name` optionally confining its `writable_roots` to the intersection with
    /// `task_writable_paths` (e.g., when executing a [`HiveTask`](crate::HiveTask)).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_bot_scoped(
        &self,
        bot_name: &str,
        objective: &str,
        use_worktree: bool,
        max_steps: u32,
        task_writable_paths: Option<&[PathBuf]>,
        parent_lease: &CapabilityLease,
        repo_root: &Path,
        provider: &dyn Provider,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
        cancel: CancellationToken,
    ) -> Result<SubagentResult> {
        let bot = BotRegistry::new(store.clone())
            .get_bot_by_name(bot_name)
            .await?
            .ok_or_else(|| HiveError::NotFound(format!("bot `{bot_name}` not found")))?;

        let model_note = bot
            .preferred_model
            .as_deref()
            .map(|m| format!("\nPreferred model: {m}"))
            .unwrap_or_default();
        let system_prompt = format!(
            "You are permanent specialist bot `{}` (role: {}).{model_note}\n\n{}",
            bot.name, bot.role, bot.soul_prompt
        );

        let effective_roots = match task_writable_paths {
            Some(task_paths) => {
                intersect_writable_roots(&bot.writable_roots, task_paths, repo_root)
            }
            None => bot.writable_roots.clone(),
        };

        execute_agent_turn(AgentTurnRequest {
            kind_label: "bot",
            agent_name: &bot.name,
            system_prompt: &system_prompt,
            user_prompt: objective,
            parent_prefix: None,
            allowed_tools: bot.allowed_tools.as_ref(),
            writable_roots: &effective_roots,
            allow_network: bot.allow_network,
            use_worktree,
            max_steps,
            parent_lease,
            repo_root,
            provider,
            registry,
            store,
            bus,
            belief_store,
            sandbox_profile,
            cancel,
        })
        .await
    }
}

/// Computes the intersection of `allowed_a` and `allowed_b` normalized against `repo_root`.
pub(crate) fn intersect_writable_roots(
    allowed_a: &[PathBuf],
    allowed_b: &[PathBuf],
    repo_root: &Path,
) -> Vec<PathBuf> {
    if allowed_a.is_empty() || allowed_b.is_empty() {
        return Vec::new();
    }
    let norm_a: Vec<PathBuf> = allowed_a
        .iter()
        .map(|p| normalize_for_root(p, Some(repo_root)))
        .collect();
    let norm_b: Vec<PathBuf> = allowed_b
        .iter()
        .map(|p| normalize_for_root(p, Some(repo_root)))
        .collect();

    let mut out = Vec::new();
    for a in &norm_a {
        for b in &norm_b {
            let narrowed = if b.starts_with(a) {
                Some(b.clone())
            } else if a.starts_with(b) {
                Some(a.clone())
            } else {
                None
            };
            if let Some(path) = narrowed
                && !out.contains(&path)
            {
                out.push(path);
            }
        }
    }
    out
}

/// Built-in read-only tool `bot.list` listing persisted specialist bots.
#[derive(Debug, Default, Clone, Copy)]
pub struct BotListTool;

#[async_trait]
impl Tool for BotListTool {
    fn name(&self) -> &str {
        "bot.list"
    }

    fn description(&self) -> &str {
        "List permanent specialist bots persisted in KernelStore. Use before bot.run to find an existing specialist by name; skip for one-off work that has no persisted bot (use subagent.spawn)."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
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
        _input: serde_json::Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let bots = BotRegistry::new(ctx.store)
            .list_bots()
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let body = serde_json::to_string_pretty(&bots)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(ToolOutput::ok(body))
    }
}

/// Built-in tool `bot.run` delegating an objective to a permanent specialist bot.
#[derive(Clone)]
pub struct BotRunTool {
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    bus: EventBus,
    belief_store: SharedBeliefStore,
    sandbox_profile: SandboxProfile,
}

impl std::fmt::Debug for BotRunTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotRunTool").finish()
    }
}

impl BotRunTool {
    /// Creates a `bot.run` tool backed by `provider`, `registry`, `bus`, and `belief_store`,
    /// whose worktree `git` calls are gated by `sandbox_profile`.
    pub fn new(
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        sandbox_profile: SandboxProfile,
    ) -> Self {
        Self {
            provider,
            registry,
            bus,
            belief_store,
            sandbox_profile,
        }
    }
}

#[async_trait]
impl Tool for BotRunTool {
    fn name(&self) -> &str {
        "bot.run"
    }

    fn description(&self) -> &str {
        "Invoke a permanent specialist bot by name with a delegated objective. Use when a persisted specialist role already fits the task (check bot.list first); prefer subagent.spawn for one-off work that has no existing bot."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "bot_name": { "type": "string", "description": "Name of the persisted specialist bot" },
                "objective": { "type": "string", "description": "Task or query for the specialist bot" },
                "use_worktree": { "type": "boolean", "default": false },
                "max_steps": { "type": "integer", "minimum": 1, "default": 12 }
            },
            "required": ["bot_name", "objective"]
        })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        // Persisted BotDefinition::writable_roots is resolved asynchronously in `execute()`,
        // so `bot.run` must conservatively be treated as Mutating unless proven otherwise.
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("bot_name")
            .and_then(|v| v.as_str())
            .map(|n| format!("bot:{n}"))
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let bot_name = input
            .get("bot_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `bot_name`".to_owned())
            })?;
        let objective = input
            .get("objective")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `objective`".to_owned())
            })?;
        let use_worktree = input
            .get("use_worktree")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_steps = input
            .get("max_steps")
            .and_then(|v| v.as_u64())
            .map(|n| n.max(1) as u32)
            .unwrap_or(12);

        let result = BotRunner
            .run_bot(
                bot_name,
                objective,
                use_worktree,
                max_steps,
                &ctx.lease,
                &ctx.workspace_root,
                self.provider.as_ref(),
                self.registry.clone(),
                ctx.store,
                self.bus.clone(),
                self.belief_store.clone(),
                self.sandbox_profile,
                ctx.cancel,
            )
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let body = serde_json::to_string_pretty(&result)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        if result.outcome == TurnOutcome::Completed {
            Ok(ToolOutput::ok(body))
        } else {
            Ok(ToolOutput::error(body))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bot_registry_with_bus_emits_created_updated_and_removed() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let mut rx = bus.subscribe();
        let registry = BotRegistry::new(store.clone()).with_bus(bus);

        let mut bot = BotDefinition {
            id: "bot-coder".to_owned(),
            name: "coder".to_owned(),
            role: "developer".to_owned(),
            soul_prompt: "Write clean Rust.".to_owned(),
            preferred_model: None,
            allowed_tools: None,
            writable_roots: Vec::new(),
            allow_network: false,
            created_ms: 1_000,
        };

        registry.save_bot(&bot).await.unwrap();
        let ev1 = rx.recv().await.unwrap();
        assert_eq!(
            ev1.msg,
            EventMsg::RegistryChanged {
                entity_type: EntityType::Bot,
                entity_id: "coder".to_owned(),
                name: "coder".to_owned(),
                change: RegistryChangeKind::Created,
            }
        );

        bot.role = "senior developer".to_owned();
        registry.save_bot(&bot).await.unwrap();
        let ev2 = rx.recv().await.unwrap();
        assert_eq!(
            ev2.msg,
            EventMsg::RegistryChanged {
                entity_type: EntityType::Bot,
                entity_id: "coder".to_owned(),
                name: "coder".to_owned(),
                change: RegistryChangeKind::Updated,
            }
        );

        assert!(registry.delete_bot("coder").await.unwrap());
        let ev3 = rx.recv().await.unwrap();
        assert_eq!(
            ev3.msg,
            EventMsg::RegistryChanged {
                entity_type: EntityType::Bot,
                entity_id: "coder".to_owned(),
                name: "coder".to_owned(),
                change: RegistryChangeKind::Removed,
            }
        );
        assert!(registry.get_bot_by_name("coder").await.unwrap().is_none());

        store.shutdown().await.unwrap();
    }
}
