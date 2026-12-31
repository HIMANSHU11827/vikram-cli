//! Persistent collaborative Hives connecting Bots and Subagents on a shared DAG + blackboard.

use crate::bot::{BotRunner, intersect_writable_roots};
use crate::dag::{HiveTask, TaskGraph};
use crate::integrator::{SerialMergeIntegrator, WorkspaceCheck};
use crate::leases::PathLeaseRegistry;
use crate::subagent::{SubagentResult, SubagentRunner, SubagentSpec};
use crate::verifier::{AdversarialVerifier, Verdict};
use crate::worktree::GitWorktreeManager;
use crate::{HiveError, NEVER_EXPIRES_MS, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;
use vikram_kernel::{
    BlackboardTuple, CapabilityLease, EntityType, EventBus, EventMsg, KernelStore,
    RegistryChangeKind, SharedBeliefStore, TurnOutcome, now_ms,
};
use vikram_loop::{
    Provider, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry,
};
use vikram_sandbox::SandboxProfile;

pub const HIVES_SPACE: &str = "hives";
const HIVE_KIND: &str = "hive_definition";
const HIVE_STATUS_SPACE: &str = "hive_status";
const HIVE_STATUS_KIND: &str = "task_graph";
const HIVE_MSG_KIND: &str = "hive_message";
const DEFAULT_LEASE_TTL_MS: u64 = 600_000;

/// Kind of worker backing a member slot in a Hive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HiveMemberKind {
    Bot { bot_name: String },
    Subagent { spec: SubagentSpec },
}

/// A member participating in a collaborative [`HiveDefinition`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveMember {
    pub id: String,
    pub role: String,
    pub kind: HiveMemberKind,
}

/// Persistent definition of a collaborative Hive connecting Bots and/or Subagents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveDefinition {
    pub id: String,
    pub name: String,
    pub description: String,
    pub members: Vec<HiveMember>,
    pub created_ms: u64,
}

/// Blackboard peer message exchanged inside a Hive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveMessage {
    pub id: String,
    pub hive_id: String,
    pub from_member: String,
    pub to_member: Option<String>,
    pub body: String,
    pub artifact_uri: Option<String>,
    pub ts_ms: u64,
}

/// Per-task execution report inside a [`HiveMissionReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveTaskReport {
    pub task_id: String,
    pub member_id: String,
    pub result: SubagentResult,
    pub merged: bool,
}

/// Aggregate result produced by [`HiveOrchestrator::execute`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveMissionReport {
    pub hive_id: String,
    pub target_branch: String,
    pub base_head: String,
    pub final_head: String,
    pub task_reports: Vec<HiveTaskReport>,
    pub final_diff: String,
    pub verdict: Verdict,
    pub completed: bool,
}

/// Durable registry for Hives and Hive peer messages backed by `KernelStore` tuples.
#[derive(Debug, Clone)]
pub struct HiveRegistry {
    store: KernelStore,
    bus: Option<EventBus>,
}

impl HiveRegistry {
    /// Creates a [`HiveRegistry`] backed by `store`.
    pub fn new(store: KernelStore) -> Self {
        Self { store, bus: None }
    }

    /// Attaches an [`EventBus`] so registry mutations publish [`EventMsg::RegistryChanged`].
    pub fn with_bus(mut self, bus: EventBus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Saves or updates a [`HiveDefinition`] in tuple space `"hives"`.
    pub async fn save_hive(&self, hive: &HiveDefinition) -> Result<()> {
        if hive.id.trim().is_empty() || hive.name.trim().is_empty() {
            return Err(HiveError::InvalidInput(
                "hive id and name must not be empty".to_owned(),
            ));
        }
        let existed = self.get_hive(&hive.id).await?.is_some();
        let tuple = BlackboardTuple {
            id: format!("hive:{}", hive.id),
            space: HIVES_SPACE.to_owned(),
            kind: HIVE_KIND.to_owned(),
            payload: serde_json::to_value(hive)?,
            owner: hive.name.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: hive.created_ms,
        };
        self.store.put_tuple(tuple).await?;
        if let Some(ref bus) = self.bus {
            let _ = bus
                .publish(
                    "registry",
                    0,
                    EventMsg::RegistryChanged {
                        entity_type: EntityType::Hive,
                        entity_id: hive.id.clone(),
                        name: hive.name.clone(),
                        change: if existed {
                            RegistryChangeKind::Updated
                        } else {
                            RegistryChangeKind::Created
                        },
                    },
                )
                .await;
        }
        Ok(())
    }

    /// Soft-deletes a hive by setting its tuple expiration to 0.
    pub async fn delete_hive(&self, id: &str) -> Result<bool> {
        let tuples = self
            .store
            .query_tuples(HIVES_SPACE, Some(HIVE_KIND), now_ms())
            .await?;
        let target_id = format!("hive:{id}");
        for mut tuple in tuples {
            if tuple.id == target_id {
                let name = serde_json::from_value::<HiveDefinition>(tuple.payload.clone())
                    .map(|h| h.name)
                    .unwrap_or_else(|_| tuple.owner.clone());
                tuple.expires_ms = 0;
                self.store.put_tuple(tuple).await?;
                if let Some(ref bus) = self.bus {
                    let _ = bus
                        .publish(
                            "registry",
                            0,
                            EventMsg::RegistryChanged {
                                entity_type: EntityType::Hive,
                                entity_id: id.to_owned(),
                                name,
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

    /// Retrieves a [`HiveDefinition`] by `id`.
    pub async fn get_hive(&self, id: &str) -> Result<Option<HiveDefinition>> {
        let hives = self.list_hives().await?;
        Ok(hives.into_iter().find(|h| h.id == id))
    }

    /// Lists all persisted [`HiveDefinition`] entries.
    pub async fn list_hives(&self) -> Result<Vec<HiveDefinition>> {
        let tuples = self
            .store
            .query_tuples(HIVES_SPACE, Some(HIVE_KIND), now_ms())
            .await?;
        let mut hives = Vec::with_capacity(tuples.len());
        for tuple in tuples {
            hives.push(serde_json::from_value(tuple.payload)?);
        }
        Ok(hives)
    }

    /// Posts a peer message onto the Hive's blackboard space `"hive_msgs:<id>"`.
    pub async fn post_message(&self, msg: &HiveMessage) -> Result<()> {
        let space = message_space(&msg.hive_id);
        let id = if msg.id.trim().is_empty() {
            format!("hmsg-{}", Uuid::new_v4())
        } else {
            msg.id.clone()
        };
        let tuple = BlackboardTuple {
            id,
            space,
            kind: HIVE_MSG_KIND.to_owned(),
            payload: serde_json::to_value(msg)?,
            owner: msg.from_member.clone(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: msg.ts_ms,
        };
        self.store.put_tuple(tuple).await?;
        Ok(())
    }

    /// Reads messages from `"hive_msgs:<id>"`, optionally filtering for broadcasts or messages
    /// addressed to `recipient`.
    pub async fn read_messages(
        &self,
        hive_id: &str,
        recipient: Option<&str>,
    ) -> Result<Vec<HiveMessage>> {
        let space = message_space(hive_id);
        let tuples = self
            .store
            .query_tuples(&space, Some(HIVE_MSG_KIND), now_ms())
            .await?;
        let mut msgs = Vec::new();
        for tuple in tuples {
            let msg: HiveMessage = serde_json::from_value(tuple.payload)?;
            let keep = match recipient {
                None => true,
                Some(target) => msg.to_member.is_none() || msg.to_member.as_deref() == Some(target),
            };
            if keep {
                msgs.push(msg);
            }
        }
        Ok(msgs)
    }

    async fn save_graph_status(&self, hive_id: &str, graph: &TaskGraph) -> Result<()> {
        let tuple = BlackboardTuple {
            id: format!("hive_status:{hive_id}"),
            space: HIVE_STATUS_SPACE.to_owned(),
            kind: HIVE_STATUS_KIND.to_owned(),
            payload: serde_json::to_value(graph)?,
            owner: hive_id.to_owned(),
            expires_ms: NEVER_EXPIRES_MS,
            created_ms: now_ms(),
        };
        self.store.put_tuple(tuple).await?;
        Ok(())
    }

    async fn load_graph_status(&self, hive_id: &str) -> Result<Option<TaskGraph>> {
        let tuples = self
            .store
            .query_tuples(HIVE_STATUS_SPACE, Some(HIVE_STATUS_KIND), now_ms())
            .await?;
        let target_id = format!("hive_status:{hive_id}");
        for tuple in tuples {
            if tuple.id == target_id {
                return Ok(Some(serde_json::from_value(tuple.payload)?));
            }
        }
        Ok(None)
    }
}

fn message_space(hive_id: &str) -> String {
    format!("hive_msgs:{hive_id}")
}

/// Orchestrates a [`TaskGraph`] across a [`HiveDefinition`]'s Bots and Subagents.
#[derive(Debug, Default, Clone, Copy)]
pub struct HiveOrchestrator;

impl HiveOrchestrator {
    /// Executes `graph` for `hive`:
    /// 1. Validates DAG acyclicity and member references.
    /// 2. Runs ready tasks concurrently in isolated git worktrees (when mutating), guarded by
    ///    [`PathLeaseRegistry`] and enriched with Hive blackboard peer messages.
    /// 3. Feeds completed mutating branches into [`SerialMergeIntegrator`] + [`WorkspaceCheck`].
    /// 4. Runs [`AdversarialVerifier`] over the final diff before returning [`HiveMissionReport`].
    #[allow(clippy::too_many_arguments)]
    pub async fn execute(
        &self,
        hive: &HiveDefinition,
        graph: &mut TaskGraph,
        acceptance_criteria: &str,
        parent_lease: &CapabilityLease,
        repo_root: &Path,
        target_branch: &str,
        provider: &dyn Provider,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        belief_store: SharedBeliefStore,
        workspace_check: &dyn WorkspaceCheck,
        sandbox_profile: SandboxProfile,
        cancel: CancellationToken,
    ) -> Result<HiveMissionReport> {
        graph.validate_acyclic()?;

        let members_by_id: HashMap<&str, &HiveMember> =
            hive.members.iter().map(|m| (m.id.as_str(), m)).collect();
        for task in graph.tasks() {
            if !members_by_id.contains_key(task.member_id.as_str()) {
                return Err(HiveError::NotFound(format!(
                    "task `{}` references unknown hive member `{}`",
                    task.id, task.member_id
                )));
            }
        }

        let hive_registry = HiveRegistry::new(store.clone()).with_bus(bus.clone());
        hive_registry.save_hive(hive).await?;
        hive_registry.save_graph_status(&hive.id, graph).await?;

        let wt_mgr = GitWorktreeManager::new(sandbox_profile);
        let current_branch = wt_mgr.current_branch(repo_root).await?;
        if current_branch != target_branch {
            let status =
                crate::worktree::run_git(sandbox_profile, repo_root, &["status", "--porcelain"])
                    .await?;
            if !status.trim().is_empty() {
                return Err(HiveError::DirtyWorkspace(format!(
                    "refusing to switch from `{current_branch}` to `{target_branch}` in dirty workspace `{}`",
                    repo_root.display()
                )));
            }
            crate::worktree::run_git(sandbox_profile, repo_root, &["checkout", target_branch])
                .await?;
        }
        let base_head = wt_mgr.current_head(repo_root).await?;

        let lease_registry = PathLeaseRegistry::new(store.clone());
        let integrator = SerialMergeIntegrator::new(sandbox_profile);
        let mut task_reports = Vec::new();
        let mut merged_branches = Vec::new();

        while !graph.is_complete() {
            if cancel.is_cancelled() {
                return Err(HiveError::Cancelled);
            }

            let ready: Vec<HiveTask> = graph.ready_tasks().into_iter().cloned().collect();
            if ready.is_empty() {
                let blocked = graph.fail_blocked_tasks();
                hive_registry.save_graph_status(&hive.id, graph).await?;
                if blocked.is_empty() {
                    return Err(HiveError::InvalidInput(
                        "task graph stalled with no ready or blocked tasks".to_owned(),
                    ));
                }
                continue;
            }

            let mut wave_tasks = Vec::new();
            let mut first_conflict = None;
            let lease_now = now_ms();

            for task in ready {
                if task.writable_paths.is_empty() {
                    wave_tasks.push(task);
                    continue;
                }
                match lease_registry
                    .try_acquire_with_root(
                        repo_root,
                        &task.id,
                        &task.writable_paths,
                        DEFAULT_LEASE_TTL_MS,
                        lease_now,
                    )
                    .await
                {
                    Ok(_) => wave_tasks.push(task),
                    Err(err @ HiveError::LeaseConflict { .. }) => {
                        debug!(task_id = %task.id, "deferring ready task due to path lease conflict");
                        if first_conflict.is_none() {
                            first_conflict = Some(err);
                        }
                    }
                    Err(err) => return Err(err),
                }
            }

            let has_active_tasks = graph
                .tasks()
                .iter()
                .any(|t| t.status == crate::dag::TaskStatus::Running);
            if wave_tasks.is_empty() && !has_active_tasks {
                return Err(first_conflict.unwrap_or_else(|| {
                    HiveError::InvalidInput("no ready tasks could acquire path leases".to_owned())
                }));
            }

            for task in &wave_tasks {
                graph.mark_running(&task.id)?;
            }
            hive_registry.save_graph_status(&hive.id, graph).await?;

            // Prepare prompts with blackboard peer messages before launching the wave concurrently.
            let mut prepared = Vec::with_capacity(wave_tasks.len());
            for task in &wave_tasks {
                let member = members_by_id[task.member_id.as_str()];
                let msgs = hive_registry
                    .read_messages(&hive.id, Some(&member.id))
                    .await?;
                let enriched_prompt = format_task_prompt(&hive.id, task, member, &msgs);
                prepared.push((task, member, enriched_prompt));
            }

            let wave_results = {
                let futs: Vec<Pin<Box<dyn Future<Output = Result<SubagentResult>> + Send + '_>>> =
                    prepared
                        .into_iter()
                        .map(|(task, member, prompt)| {
                            let is_mutating = !task.writable_paths.is_empty();
                            let reg = registry.clone();
                            let st = store.clone();
                            let bs = bus.clone();
                            let bf = belief_store.clone();
                            let cn = cancel.clone();
                            let fut: Pin<
                                Box<dyn Future<Output = Result<SubagentResult>> + Send + '_>,
                            > = Box::pin(async move {
                                match &member.kind {
                                    HiveMemberKind::Bot { bot_name } => {
                                        BotRunner
                                            .run_bot_scoped(
                                                bot_name,
                                                &prompt,
                                                is_mutating,
                                                None,
                                                Some(&task.writable_paths),
                                                parent_lease,
                                                repo_root,
                                                provider,
                                                reg,
                                                st,
                                                bs,
                                                bf,
                                                sandbox_profile,
                                                cn,
                                            )
                                            .await
                                    }
                                    HiveMemberKind::Subagent { spec } => {
                                        let mut effective_spec = spec.clone();
                                        effective_spec.objective = prompt;
                                        effective_spec.use_worktree =
                                            spec.use_worktree || is_mutating;
                                        effective_spec.writable_roots = if !is_mutating {
                                            Vec::new()
                                        } else if effective_spec.writable_roots.is_empty() {
                                            task.writable_paths.clone()
                                        } else {
                                            intersect_writable_roots(
                                                &effective_spec.writable_roots,
                                                &task.writable_paths,
                                                repo_root,
                                            )
                                        };
                                        SubagentRunner
                                            .run(
                                                &effective_spec,
                                                parent_lease,
                                                repo_root,
                                                provider,
                                                reg,
                                                st,
                                                bs,
                                                bf,
                                                sandbox_profile,
                                                cn,
                                            )
                                            .await
                                    }
                                }
                            });
                            fut
                        })
                        .collect();

                join_all_concurrent(futs).await
            };

            let release_now = now_ms();
            for task in &wave_tasks {
                if !task.writable_paths.is_empty() {
                    let _ = lease_registry.release(&task.id, release_now).await;
                }
            }

            for (task, run_res) in wave_tasks.into_iter().zip(wave_results) {
                match run_res {
                    Err(err) => {
                        warn!(task_id = %task.id, error = %err, "hive task execution failed");
                        graph.mark_failed(&task.id, err.to_string())?;
                    }
                    Ok(sub_res) => {
                        if sub_res.outcome != TurnOutcome::Completed {
                            let reason = format!("task outcome {:?}", sub_res.outcome);
                            if let Some(ref branch) = sub_res.worktree_branch {
                                let _ = wt_mgr.delete_branch_if_exists(repo_root, branch).await;
                            }
                            graph.mark_failed(&task.id, reason)?;
                            task_reports.push(HiveTaskReport {
                                task_id: task.id.clone(),
                                member_id: task.member_id.clone(),
                                result: sub_res,
                                merged: false,
                            });
                            continue;
                        }

                        graph.mark_verifying(&task.id)?;
                        let _ = hive_registry
                            .post_message(&HiveMessage {
                                id: format!("hmsg-{}", Uuid::new_v4()),
                                hive_id: hive.id.clone(),
                                from_member: task.member_id.clone(),
                                to_member: None,
                                body: format!(
                                    "Task `{}` ({}) finished: {}",
                                    task.id, task.title, sub_res.assistant_text
                                ),
                                artifact_uri: Some(sub_res.artifact_uri.clone()),
                                ts_ms: now_ms(),
                            })
                            .await;

                        let member = members_by_id[task.member_id.as_str()];
                        let uses_worktree = match &member.kind {
                            HiveMemberKind::Bot { .. } => !task.writable_paths.is_empty(),
                            HiveMemberKind::Subagent { spec } => {
                                spec.use_worktree || !task.writable_paths.is_empty()
                            }
                        };
                        let merged = if let Some(ref branch) = sub_res.worktree_branch {
                            let has_changes = sub_res.diff_summary.is_some();
                            let merge_ok = if has_changes {
                                match integrator
                                    .merge_branch(repo_root, target_branch, branch, workspace_check)
                                    .await
                                {
                                    Ok(_) => {
                                        graph.mark_merged(&task.id)?;
                                        merged_branches.push(branch.clone());
                                        true
                                    }
                                    Err(err) => {
                                        warn!(
                                            task_id = %task.id,
                                            branch = %branch,
                                            error = %err,
                                            "serial merge failed and rolled back"
                                        );
                                        graph.mark_failed(&task.id, err.to_string())?;
                                        false
                                    }
                                }
                            } else {
                                graph.mark_failed(
                                    &task.id,
                                    "task produced no workspace changes".to_owned(),
                                )?;
                                false
                            };
                            let _ = wt_mgr.delete_branch_if_exists(repo_root, branch).await;
                            merge_ok
                        } else if task.writable_paths.is_empty() && !uses_worktree {
                            // Read-only task completed without a worktree branch; mark succeeded in the DAG
                            // so downstream tasks are unblocked while keeping `merged: false` on the report.
                            graph.mark_merged(&task.id)?;
                            false
                        } else {
                            graph.mark_failed(
                                &task.id,
                                "task produced no workspace changes".to_owned(),
                            )?;
                            false
                        };

                        task_reports.push(HiveTaskReport {
                            task_id: task.id.clone(),
                            member_id: task.member_id.clone(),
                            result: sub_res,
                            merged,
                        });
                    }
                }
            }

            hive_registry.save_graph_status(&hive.id, graph).await?;
        }

        let mut final_head = wt_mgr.current_head(repo_root).await?;
        let final_diff = if base_head != final_head {
            wt_mgr
                .diff_summary(repo_root, &base_head, &final_head)
                .await?
        } else {
            String::new()
        };

        let verdict = if merged_branches.is_empty() || final_diff.trim().is_empty() {
            Verdict::Reject {
                reasons: vec![
                    "no workspace changes merged; refusing to auto-approve an empty diff"
                        .to_owned(),
                ],
            }
        } else {
            let v = AdversarialVerifier
                .verify(
                    parent_lease,
                    repo_root,
                    &final_diff,
                    acceptance_criteria,
                    provider,
                    None,
                    store,
                    bus,
                    belief_store,
                    cancel,
                )
                .await?;
            if matches!(v, Verdict::Reject { .. }) {
                let status = crate::worktree::run_git(
                    sandbox_profile,
                    repo_root,
                    &["status", "--porcelain"],
                )
                .await?;
                if !status.trim().is_empty() {
                    return Err(HiveError::DirtyWorkspace(format!(
                        "refusing to roll back `{target_branch}` to `{base_head}` in dirty workspace `{}`:\n{}",
                        repo_root.display(),
                        status.trim()
                    )));
                }
                let cur_branch = wt_mgr.current_branch(repo_root).await?;
                if cur_branch != target_branch {
                    crate::worktree::run_git(
                        sandbox_profile,
                        repo_root,
                        &["checkout", target_branch],
                    )
                    .await?;
                }
                crate::worktree::run_git(
                    sandbox_profile,
                    repo_root,
                    &["reset", "--hard", &base_head],
                )
                .await?;
                final_head = wt_mgr.current_head(repo_root).await?;
                warn!(
                    hive_id = %hive.id,
                    target_branch,
                    base_head = %base_head,
                    "adversarial verifier rejected diff; rolled back target_branch to base_head"
                );
            }
            v
        };

        let completed = graph.all_merged() && matches!(verdict, Verdict::Approve { .. });
        info!(
            hive_id = %hive.id,
            completed,
            base_head = %base_head,
            final_head = %final_head,
            "hive mission finished"
        );

        Ok(HiveMissionReport {
            hive_id: hive.id.clone(),
            target_branch: target_branch.to_owned(),
            base_head,
            final_head,
            task_reports,
            final_diff,
            verdict,
            completed,
        })
    }
}

fn format_task_prompt(
    hive_id: &str,
    task: &HiveTask,
    member: &HiveMember,
    messages: &[HiveMessage],
) -> String {
    let mut out = format!(
        "[Hive `{hive_id}` | Task `{}`: {} | Member `{}` ({})]\n{}",
        task.id, task.title, member.id, member.role, task.prompt
    );
    if !messages.is_empty() {
        out.push_str("\n\n[Hive Blackboard Messages]");
        for msg in messages {
            let target = msg.to_member.as_deref().unwrap_or("all");
            out.push_str(&format!(
                "\n- {} -> {}: {}",
                msg.from_member, target, msg.body
            ));
            if let Some(ref uri) = msg.artifact_uri {
                out.push_str(&format!(" (artifact: {uri})"));
            }
        }
    }
    out
}

async fn join_all_concurrent<'a, T>(
    futs: Vec<Pin<Box<dyn Future<Output = T> + Send + 'a>>>,
) -> Vec<T> {
    let mut slots: Vec<Option<Pin<Box<dyn Future<Output = T> + Send + 'a>>>> =
        futs.into_iter().map(Some).collect();
    let mut results: Vec<Option<T>> = (0..slots.len()).map(|_| None).collect();

    std::future::poll_fn(|cx: &mut Context<'_>| {
        let mut all_done = true;
        for (idx, slot) in slots.iter_mut().enumerate() {
            if let Some(fut) = slot.as_mut() {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(val) => {
                        results[idx] = Some(val);
                        *slot = None;
                    }
                    Poll::Pending => {
                        all_done = false;
                    }
                }
            }
        }
        if all_done {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;

    results
        .into_iter()
        .map(|opt| opt.expect("every future slot must complete"))
        .collect()
}

/// Built-in tool `subagent.spawn` running an ephemeral subagent on `vikram_loop::run_turn`.
#[derive(Clone)]
pub struct SubagentSpawnTool {
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    bus: EventBus,
    belief_store: SharedBeliefStore,
    sandbox_profile: SandboxProfile,
}

impl std::fmt::Debug for SubagentSpawnTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentSpawnTool").finish()
    }
}

impl SubagentSpawnTool {
    /// Creates a `subagent.spawn` tool backed by `provider`, `registry`, `bus`, and
    /// `belief_store`, whose worktree `git` calls are gated by `sandbox_profile`.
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
impl Tool for SubagentSpawnTool {
    fn name(&self) -> &str {
        "subagent.spawn"
    }

    fn description(&self) -> &str {
        "Spawn an ephemeral one-shot subagent with narrowed capability lease and optional isolated git worktree. Use when exploration or intermediate output would flood context (4+ files to understand), for independent parallel subtasks, or for fresh-eyes review whose intermediate steps do not matter; do 1-3 file reads or sequential dependent work inline instead. Never reused: each spawn starts with fresh context."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "objective": { "type": "string" },
                "model_hint": { "type": "string" },
                "allowed_tools": { "type": "array", "items": { "type": "string" } },
                "writable_roots": { "type": "array", "items": { "type": "string" } },
                "use_worktree": { "type": "boolean", "default": false },
                "max_steps": { "type": "integer", "minimum": 1 }
            },
            "required": ["name", "objective"]
        })
    }

    fn effect_class(&self, input: &serde_json::Value) -> ToolEffectClass {
        let has_writes = input
            .get("writable_roots")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        let use_wt = input
            .get("use_worktree")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if has_writes || use_wt {
            ToolEffectClass::Mutating
        } else {
            ToolEffectClass::IdempotentDryRun
        }
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("name")
            .and_then(|v| v.as_str())
            .map(|n| format!("subagent:{n}"))
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let name = input
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments("missing string field `name`".to_owned()))?;
        let objective = input
            .get("objective")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `objective`".to_owned())
            })?;
        let model_hint = input
            .get("model_hint")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let allowed_tools: Option<HashSet<String>> = input
            .get("allowed_tools")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            });
        let writable_roots: Vec<PathBuf> = input
            .get("writable_roots")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(PathBuf::from))
                    .collect()
            })
            .unwrap_or_default();
        let use_worktree = input
            .get("use_worktree")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_steps = input
            .get("max_steps")
            .and_then(|v| v.as_u64())
            .map(|n| n.max(1) as u32);

        let spec = SubagentSpec {
            name: name.to_owned(),
            objective: objective.to_owned(),
            model_hint,
            allowed_tools,
            writable_roots,
            use_worktree,
            max_steps,
        };

        let result = SubagentRunner
            .run(
                &spec,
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

/// Built-in tool `hive.message` for posting or reading peer messages on a Hive blackboard.
#[derive(Debug, Default, Clone, Copy)]
pub struct HiveMessageTool;

#[async_trait]
impl Tool for HiveMessageTool {
    fn name(&self) -> &str {
        "hive.message"
    }

    fn description(&self) -> &str {
        "Post or read peer messages on a Hive's KernelStore blackboard. Use to coordinate with other Hive members when a shared Hive context exists; skip for one-off tasks with no Hive."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["post", "read"], "default": "post" },
                "hive_id": { "type": "string" },
                "from_member": { "type": "string" },
                "to_member": { "type": "string" },
                "recipient": { "type": "string" },
                "body": { "type": "string" },
                "artifact_uri": { "type": "string" }
            },
            "required": ["hive_id"]
        })
    }

    fn effect_class(&self, input: &serde_json::Value) -> ToolEffectClass {
        match input.get("action").and_then(|v| v.as_str()) {
            Some("read") => ToolEffectClass::PureRead,
            _ => ToolEffectClass::Mutating,
        }
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("hive_id")
            .and_then(|v| v.as_str())
            .map(|id| format!("hive_msgs:{id}"))
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let hive_id = input
            .get("hive_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `hive_id`".to_owned())
            })?;
        let action = input
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("post");

        let registry = HiveRegistry::new(ctx.store);
        match action {
            "read" => {
                let recipient = input
                    .get("recipient")
                    .or_else(|| input.get("to_member"))
                    .and_then(|v| v.as_str());
                let msgs = registry
                    .read_messages(hive_id, recipient)
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
                let out = serde_json::to_string_pretty(&msgs)
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
                Ok(ToolOutput::ok(out))
            }
            "post" => {
                let from_member = input
                    .get("from_member")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ToolError::InvalidArguments("missing string field `from_member`".to_owned())
                    })?;
                let body = input.get("body").and_then(|v| v.as_str()).ok_or_else(|| {
                    ToolError::InvalidArguments("missing string field `body`".to_owned())
                })?;
                let to_member = input
                    .get("to_member")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let artifact_uri = input
                    .get("artifact_uri")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);

                let msg = HiveMessage {
                    id: format!("hmsg-{}", Uuid::new_v4()),
                    hive_id: hive_id.to_owned(),
                    from_member: from_member.to_owned(),
                    to_member,
                    body: body.to_owned(),
                    artifact_uri,
                    ts_ms: now_ms(),
                };
                registry
                    .post_message(&msg)
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
                let out = serde_json::to_string_pretty(&msg)
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
                Ok(ToolOutput::ok(out))
            }
            other => Err(ToolError::InvalidArguments(format!(
                "unsupported hive.message action `{other}`"
            ))),
        }
    }
}

/// Built-in read-only tool `hive.status` inspecting a Hive definition, task graph, and message count.
#[derive(Debug, Default, Clone, Copy)]
pub struct HiveStatusTool;

#[async_trait]
impl Tool for HiveStatusTool {
    fn name(&self) -> &str {
        "hive.status"
    }

    fn description(&self) -> &str {
        "Inspect persisted Hive definition, task graph status, and blackboard message count. Use when coordinating or debugging a Hive task graph; skip for simple single-agent work."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "hive_id": { "type": "string" }
            },
            "required": ["hive_id"]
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
    ) -> std::result::Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let hive_id = input
            .get("hive_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing string field `hive_id`".to_owned())
            })?;

        let registry = HiveRegistry::new(ctx.store);
        let hive = registry
            .get_hive(hive_id)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let graph = registry
            .load_graph_status(hive_id)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        let messages = registry
            .read_messages(hive_id, None)
            .await
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

        let payload = serde_json::json!({
            "hive": hive,
            "task_graph": graph,
            "message_count": messages.len(),
        });
        let out = serde_json::to_string_pretty(&payload)
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        Ok(ToolOutput::ok(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use vikram_kernel::{SharedBeliefStore, TokenUsage};
    use vikram_loop::{
        CompletionRequest, ProviderError, ProviderEvent, ProviderStream, Role, ScriptedProvider,
        ScriptedResponse, StopReason, ToolCall,
    };
    use vikram_tools::{FsReadTool, FsWriteTool};

    fn init_temp_git_repo() -> TempDir {
        let dir = TempDir::new().expect("create temp dir");
        let root = dir.path();

        let run = |args: &[&str]| {
            let out = StdCommand::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "test@vikram.local"]);
        run(&["config", "user.name", "Vikram Test"]);
        std::fs::write(root.join("README.md"), "# Vikram Hive Test\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "initial commit"]);

        dir
    }

    fn tool_registry_fs() -> Arc<ToolRegistry> {
        let reg = ToolRegistry::with_builtins();
        reg.register_core(Arc::new(FsReadTool));
        reg.register_core(Arc::new(FsWriteTool));
        Arc::new(reg)
    }

    fn root_lease(repo_root: &Path) -> CapabilityLease {
        let now = now_ms();
        CapabilityLease::new_root(
            now,
            now + 600_000,
            None,
            vec![repo_root.to_path_buf()],
            true,
            4,
        )
    }

    struct PassWorkspaceCheck;

    #[async_trait]
    impl WorkspaceCheck for PassWorkspaceCheck {
        async fn verify(&self, _repo_root: &Path) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct DagTestProvider {
        calls: AtomicUsize,
    }

    impl DagTestProvider {
        async fn respond(
            req: CompletionRequest,
            cancel: CancellationToken,
            events: Vec<ProviderEvent>,
        ) -> std::result::Result<ProviderStream, ProviderError> {
            ScriptedProvider::new(vec![ScriptedResponse::events(events)])
                .stream(req, cancel)
                .await
        }
    }

    #[async_trait]
    impl Provider for DagTestProvider {
        async fn stream(
            &self,
            req: CompletionRequest,
            cancel: CancellationToken,
        ) -> std::result::Result<ProviderStream, ProviderError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let sys = req
                .prefix
                .first()
                .map(|m| m.content.as_str())
                .unwrap_or_default();
            let first_user = req
                .transcript
                .first()
                .map(|m| m.content.as_str())
                .unwrap_or_default();

            if sys.contains("adversarial code reviewer") {
                return Self::respond(
                    req,
                    cancel,
                    vec![
                        ProviderEvent::TextDelta(
                            r#"{"verdict":"approve","notes":"verified"}"#.to_owned(),
                        ),
                        ProviderEvent::Finished {
                            stop_reason: StopReason::EndTurn,
                            usage: TokenUsage::default(),
                        },
                    ],
                )
                .await;
            }

            let has_tool_result = req.transcript.iter().any(|m| m.role == Role::Tool);
            if has_tool_result {
                return Self::respond(
                    req,
                    cancel,
                    vec![
                        ProviderEvent::TextDelta("wrote file".to_owned()),
                        ProviderEvent::Finished {
                            stop_reason: StopReason::EndTurn,
                            usage: TokenUsage::default(),
                        },
                    ],
                )
                .await;
            }

            let header = first_user.lines().next().unwrap_or_default();
            if header.contains("Task `t-read`") {
                return Self::respond(
                    req,
                    cancel,
                    vec![
                        ProviderEvent::TextDelta("inspected repo".to_owned()),
                        ProviderEvent::Finished {
                            stop_reason: StopReason::EndTurn,
                            usage: TokenUsage::default(),
                        },
                    ],
                )
                .await;
            }

            let path = if header.contains("Task `t-a`") {
                "shared/a.txt"
            } else if header.contains("Task `t-b`") {
                "shared/sub.txt"
            } else {
                "out.txt"
            };

            Self::respond(
                req,
                cancel,
                vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: format!("call-{n}"),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": path,
                            "content": format!("written by {path}\n"),
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ],
            )
            .await
        }
    }

    #[tokio::test]
    async fn read_only_dag_task_unblocks_downstream_mutating_task() {
        let dir = init_temp_git_repo();
        let repo_root = dir.path();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::default();
        let lease = root_lease(repo_root);
        let reg = tool_registry_fs();

        let hive = HiveDefinition {
            id: "hive-ro-dag".to_owned(),
            name: "ro-dag".to_owned(),
            description: "Read-only task feeding downstream mutating task".to_owned(),
            members: vec![
                HiveMember {
                    id: "m-read".to_owned(),
                    role: "researcher".to_owned(),
                    kind: HiveMemberKind::Subagent {
                        spec: SubagentSpec {
                            name: "reader".to_owned(),
                            objective: String::new(),
                            model_hint: None,
                            allowed_tools: Some(HashSet::from(["fs.read".to_owned()])),
                            writable_roots: Vec::new(),
                            use_worktree: false,
                            max_steps: None,
                        },
                    },
                },
                HiveMember {
                    id: "m-write".to_owned(),
                    role: "writer".to_owned(),
                    kind: HiveMemberKind::Subagent {
                        spec: SubagentSpec {
                            name: "writer".to_owned(),
                            objective: String::new(),
                            model_hint: None,
                            allowed_tools: Some(HashSet::from(["fs.write".to_owned()])),
                            writable_roots: vec![PathBuf::from("out.txt")],
                            use_worktree: true,
                            max_steps: None,
                        },
                    },
                },
            ],
            created_ms: now_ms(),
        };

        let mut graph = TaskGraph::new();
        graph
            .add_task(HiveTask::new("t-read", "Inspect", "m-read", "Inspect repo"))
            .unwrap();
        graph
            .add_task(
                HiveTask::new("t-write", "Write", "m-write", "Write out.txt")
                    .with_depends_on(vec!["t-read".to_owned()])
                    .with_writable_paths(vec![PathBuf::from("out.txt")]),
            )
            .unwrap();

        let provider = DagTestProvider::default();
        let report = HiveOrchestrator
            .execute(
                &hive,
                &mut graph,
                "out.txt exists",
                &lease,
                repo_root,
                "main",
                &provider,
                reg,
                store.clone(),
                bus,
                belief,
                &PassWorkspaceCheck,
                SandboxProfile::Off,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(
            report.completed,
            "expected completed mission, got {report:?}"
        );
        assert!(matches!(report.verdict, Verdict::Approve { .. }));
        assert!(graph.all_merged());
        assert_eq!(report.task_reports.len(), 2);
        let read_rep = report
            .task_reports
            .iter()
            .find(|r| r.task_id == "t-read")
            .unwrap();
        let write_rep = report
            .task_reports
            .iter()
            .find(|r| r.task_id == "t-write")
            .unwrap();
        assert!(!read_rep.merged);
        assert!(write_rep.merged);
        assert!(repo_root.join("out.txt").exists());

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn overlapping_writable_paths_serialize_across_waves() {
        let dir = init_temp_git_repo();
        let repo_root = dir.path();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::default();
        let lease = root_lease(repo_root);
        let reg = tool_registry_fs();

        let make_writer = |id: &str| HiveMember {
            id: id.to_owned(),
            role: "writer".to_owned(),
            kind: HiveMemberKind::Subagent {
                spec: SubagentSpec {
                    name: id.to_owned(),
                    objective: String::new(),
                    model_hint: None,
                    allowed_tools: Some(HashSet::from(["fs.write".to_owned()])),
                    writable_roots: vec![PathBuf::from("shared")],
                    use_worktree: true,
                    max_steps: None,
                },
            },
        };

        let hive = HiveDefinition {
            id: "hive-lease-waves".to_owned(),
            name: "lease-waves".to_owned(),
            description: "Serialize overlapping writable paths across waves".to_owned(),
            members: vec![make_writer("m-a"), make_writer("m-b")],
            created_ms: now_ms(),
        };

        let mut graph = TaskGraph::new();
        graph
            .add_task(
                HiveTask::new("t-a", "Write A", "m-a", "Write shared/a.txt")
                    .with_writable_paths(vec![PathBuf::from("shared")]),
            )
            .unwrap();
        graph
            .add_task(
                HiveTask::new("t-b", "Write B", "m-b", "Write shared/sub.txt")
                    .with_writable_paths(vec![PathBuf::from("shared/sub.txt")]),
            )
            .unwrap();

        let provider = DagTestProvider::default();
        let report = HiveOrchestrator
            .execute(
                &hive,
                &mut graph,
                "Both shared/a.txt and shared/sub.txt exist",
                &lease,
                repo_root,
                "main",
                &provider,
                reg,
                store.clone(),
                bus,
                belief,
                &PassWorkspaceCheck,
                SandboxProfile::Off,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(
            report.completed,
            "expected completed mission, got {report:?}"
        );
        assert!(matches!(report.verdict, Verdict::Approve { .. }));
        assert!(graph.all_merged());
        assert_eq!(report.task_reports.len(), 2);
        assert!(report.task_reports.iter().all(|r| r.merged));
        assert!(repo_root.join("shared/a.txt").exists());
        assert!(repo_root.join("shared/sub.txt").exists());

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn hive_registry_with_bus_emits_created_updated_and_removed() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let mut rx = bus.subscribe();
        let registry = HiveRegistry::new(store.clone()).with_bus(bus);

        let mut hive = HiveDefinition {
            id: "hive-review".to_owned(),
            name: "review-hive".to_owned(),
            description: "Code review squad".to_owned(),
            members: Vec::new(),
            created_ms: 1_000,
        };

        registry.save_hive(&hive).await.unwrap();
        let ev1 = rx.recv().await.unwrap();
        assert_eq!(
            ev1.msg,
            EventMsg::RegistryChanged {
                entity_type: EntityType::Hive,
                entity_id: "hive-review".to_owned(),
                name: "review-hive".to_owned(),
                change: RegistryChangeKind::Created,
            }
        );

        hive.description = "Updated description".to_owned();
        registry.save_hive(&hive).await.unwrap();
        let ev2 = rx.recv().await.unwrap();
        assert_eq!(
            ev2.msg,
            EventMsg::RegistryChanged {
                entity_type: EntityType::Hive,
                entity_id: "hive-review".to_owned(),
                name: "review-hive".to_owned(),
                change: RegistryChangeKind::Updated,
            }
        );

        assert!(registry.delete_hive("hive-review").await.unwrap());
        let ev3 = rx.recv().await.unwrap();
        assert_eq!(
            ev3.msg,
            EventMsg::RegistryChanged {
                entity_type: EntityType::Hive,
                entity_id: "hive-review".to_owned(),
                name: "review-hive".to_owned(),
                change: RegistryChangeKind::Removed,
            }
        );
        assert!(registry.get_hive("hive-review").await.unwrap().is_none());

        store.shutdown().await.unwrap();
    }
}
