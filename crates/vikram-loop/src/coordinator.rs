//! Per-session Tokio actor coordinator handling submissions, `Op::Steer`, `Op::Interrupt`,
//! `Op::CompactNow`, `Op::ResolveAwakeable`, and `Op::Shutdown`.

use crate::LoopError;
use crate::ask_user::PendingQuestionRegistry;
use crate::context::{ContextAssembler, LcmManager, PromptCacheGuard};
use crate::locks::{FileStampTracker, PathLockTable};
use crate::permissions::{PermissionPolicy, PermissionPosture, SavedPermissionStore};
use crate::policy::{HookDecision, LoopHook, TurnPolicyConfig, VerifyRunner};
use crate::provider::{
    ChatMessage, Provider, ReasoningMode, Role, sanitize_companion_transcript,
    strip_images_for_rest, transcript_without_images,
};
use crate::tool::{SessionApprovals, ToolRegistry};
use crate::turn::{TurnContext, run_turn_with_approvals};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use vikram_kernel::{
    CapabilityLease, DeliveryMode, EventBus, EventMsg, KernelStore, Op, PendingAwakeable,
    SessionBelief, SessionState, SharedBeliefStore, Submission, now_ms,
};

#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    pub workspace_root: PathBuf,
    pub stable_prefix: Vec<ChatMessage>,
    pub policy: TurnPolicyConfig,
    pub channel_capacity: usize,
}

impl CoordinatorConfig {
    pub fn new(workspace_root: PathBuf, stable_prefix: Vec<ChatMessage>) -> Self {
        Self {
            workspace_root,
            stable_prefix,
            policy: TurnPolicyConfig::default(),
            channel_capacity: 64,
        }
    }
}

struct SessionControl {
    epoch: u64,
    step_seq: u64,
    pending_ops: usize,
    idle_tx: watch::Sender<bool>,
    active_cancel: Option<CancellationToken>,
    transcript: Vec<ChatMessage>,
    step_transcript_lens: BTreeMap<u64, usize>,
    cache_guard: PromptCacheGuard,
    approvals: SessionApprovals,
}

fn mark_op_enqueued(control: &StdMutex<SessionControl>) {
    let mut ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
    ctrl.pending_ops = ctrl.pending_ops.saturating_add(1);
    let _ = ctrl.idle_tx.send(false);
}

fn mark_op_finished(control: &StdMutex<SessionControl>) {
    let mut ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
    ctrl.pending_ops = ctrl.pending_ops.saturating_sub(1);
    if ctrl.pending_ops == 0 {
        let _ = ctrl.idle_tx.send(true);
    }
}

struct SessionHandle {
    tx: mpsc::Sender<Submission>,
    idle_rx: watch::Receiver<bool>,
    loaded_rx: watch::Receiver<bool>,
    control: Arc<StdMutex<SessionControl>>,
    join: Option<JoinHandle<()>>,
}

/// Manages per-session Tokio actor tasks with zero-polling cancellation and
/// monotonic epoch tracking.
pub struct SessionCoordinator {
    store: KernelStore,
    bus: EventBus,
    belief: SharedBeliefStore,
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    locks: Arc<PathLockTable>,
    stamps: Arc<FileStampTracker>,
    lcm: LcmManager,
    default_lease: CapabilityLease,
    verify_runner: Option<Arc<dyn VerifyRunner>>,
    config: CoordinatorConfig,
    auto_compact_tokens: Arc<AtomicUsize>,
    default_auto_compact_tokens: usize,
    permissions: Arc<StdMutex<PermissionPosture>>,
    permission_policy: Arc<StdMutex<Option<PermissionPolicy>>>,
    reasoning: Arc<StdMutex<ReasoningMode>>,
    pending_questions: Option<Arc<PendingQuestionRegistry>>,
    background_notify: Option<Arc<Notify>>,
    sessions: Arc<StdMutex<HashMap<String, SessionHandle>>>,
}

impl SessionCoordinator {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: KernelStore,
        bus: EventBus,
        belief: SharedBeliefStore,
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        locks: Arc<PathLockTable>,
        stamps: Arc<FileStampTracker>,
        lcm: LcmManager,
        default_lease: CapabilityLease,
        verify_runner: Option<Arc<dyn VerifyRunner>>,
        config: CoordinatorConfig,
    ) -> Self {
        let default_auto_compact_tokens = config.policy.proactive_compact_tokens.unwrap_or(0);
        let auto_compact_tokens = Arc::new(AtomicUsize::new(default_auto_compact_tokens));
        let permissions = Arc::new(StdMutex::new(config.policy.permissions));
        let permission_policy = Arc::new(StdMutex::new(config.policy.permission_policy.clone()));
        let reasoning = Arc::new(StdMutex::new(config.policy.reasoning));
        Self {
            store,
            bus,
            belief,
            provider,
            registry,
            locks,
            stamps,
            lcm,
            default_lease,
            verify_runner,
            config,
            auto_compact_tokens,
            default_auto_compact_tokens,
            permissions,
            permission_policy,
            reasoning,
            pending_questions: None,
            background_notify: None,
            sessions: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub fn permissions(&self) -> PermissionPosture {
        *self.permissions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the permission posture used by subsequent turns in every active session.
    pub fn set_permissions(&self, permissions: PermissionPosture) {
        *self.permissions.lock().unwrap_or_else(|e| e.into_inner()) = permissions;
    }

    pub fn permission_policy(&self) -> Option<PermissionPolicy> {
        self.permission_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Changes the ordered permission rule policy used by subsequent turns in every active session.
    pub fn set_permission_policy(&self, policy: Option<PermissionPolicy>) {
        *self
            .permission_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = policy;
    }

    pub fn reasoning(&self) -> ReasoningMode {
        *self.reasoning.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the thinking / reasoning mode used by subsequent turns in every active session.
    pub fn set_reasoning(&self, reasoning: ReasoningMode) {
        *self.reasoning.lock().unwrap_or_else(|e| e.into_inner()) = reasoning;
    }

    pub fn with_question_registry(mut self, q: Arc<PendingQuestionRegistry>) -> Self {
        self.pending_questions = Some(q);
        self
    }

    pub fn with_background_notify(mut self, notify: Arc<Notify>) -> Self {
        self.background_notify = Some(notify);
        self
    }

    pub fn store(&self) -> &KernelStore {
        &self.store
    }

    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    pub fn belief(&self) -> &SharedBeliefStore {
        &self.belief
    }

    pub fn auto_compact_threshold(&self) -> Option<usize> {
        match self.auto_compact_tokens.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n),
        }
    }

    pub fn with_hooks(mut self, hooks: Vec<Arc<dyn LoopHook>>) -> Self {
        self.config.policy.hooks = hooks;
        self
    }

    /// Ensures the session actor is started and has finished loading persisted
    /// state (`transcript` and `step_seq`) from `KernelStore`.
    pub async fn attach_session(&self, session_id: &str) -> Result<(), LoopError> {
        let (_, _, mut loaded_rx, _) = self.ensure_session(session_id);
        if *loaded_rx.borrow() {
            return Ok(());
        }
        while loaded_rx.changed().await.is_ok() {
            if *loaded_rx.borrow() {
                return Ok(());
            }
        }
        Ok(())
    }

    pub fn session_epoch(&self, session_id: &str) -> u64 {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .map(|h| h.control.lock().unwrap_or_else(|e| e.into_inner()).epoch)
            .unwrap_or(0)
    }

    pub fn session_step_seq(&self, session_id: &str) -> u64 {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .map(|h| h.control.lock().unwrap_or_else(|e| e.into_inner()).step_seq)
            .unwrap_or(0)
    }

    pub fn transcript(&self, session_id: &str) -> Vec<ChatMessage> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .map(|h| {
                h.control
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .transcript
                    .clone()
            })
            .unwrap_or_default()
    }

    /// An awakeable may only be resolved by a submission naming the session it
    /// was created for; a mismatched session is refused before any resolution.
    async fn check_awakeable_session(
        &self,
        session_id: &str,
        awakeable_id: &str,
    ) -> Result<(), LoopError> {
        if let Some(record) = self.store.get_awakeable(awakeable_id).await?
            && record.session_id != session_id
        {
            return Err(LoopError::InvalidState(format!(
                "awakeable `{awakeable_id}` belongs to a different session"
            )));
        }
        Ok(())
    }

    /// Submits an operation to a session. Control operations (`Op::Interrupt`,
    /// `Op::Steer`, `Op::ResolveAwakeable`) take effect immediately without waiting
    /// behind an in-flight turn.
    pub async fn submit(&self, sub: Submission) -> Result<(), LoopError> {
        if let Op::AnswerAskUser { request_id, answer } = &sub.op {
            if let Some(q) = &self.pending_questions {
                q.answer(request_id, answer.clone());
            }
            return Ok(());
        }

        let (tx, idle_rx, _loaded_rx, control) = self.ensure_session(&sub.session_id);

        match &sub.op {
            Op::Interrupt => {
                let (new_epoch, active_cancel) = {
                    let mut ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
                    ctrl.epoch = ctrl.epoch.saturating_add(1);
                    (ctrl.epoch, ctrl.active_cancel.take())
                };
                if let Some(cancel) = active_cancel {
                    cancel.cancel();
                }
                self.belief.update(|snap| {
                    let entry = snap
                        .active_sessions
                        .entry(sub.session_id.clone())
                        .or_insert_with(|| SessionBelief {
                            session_id: sub.session_id.clone(),
                            epoch: new_epoch,
                            state: SessionState::Idle,
                            active_step: 0,
                            active_tools: Vec::new(),
                            summary: None,
                        });
                    entry.epoch = new_epoch;
                });
                Ok(())
            }
            Op::Steer { text } => {
                self.store
                    .enqueue_inbox(
                        &sub.id,
                        &sub.session_id,
                        DeliveryMode::Steer,
                        text,
                        now_ms(),
                    )
                    .await?;
                Ok(())
            }
            Op::ResolveAwakeable {
                awakeable_id,
                payload,
            } => {
                self.check_awakeable_session(&sub.session_id, awakeable_id)
                    .await?;
                let resolved = self
                    .store
                    .resolve_awakeable(awakeable_id, payload.clone(), now_ms())
                    .await?;
                if resolved {
                    let epoch = self.session_epoch(&sub.session_id);
                    self.belief.update(|snap| {
                        snap.pending_awakeables
                            .retain(|a| a.awakeable_id != *awakeable_id);
                    });
                    self.bus
                        .publish(
                            &sub.session_id,
                            epoch,
                            EventMsg::AwakeableResolved {
                                awakeable_id: awakeable_id.clone(),
                            },
                        )
                        .await?;
                }
                Ok(())
            }
            Op::Approve {
                request_id,
                decision,
            } => {
                self.check_awakeable_session(&sub.session_id, request_id)
                    .await?;
                let payload = serde_json::to_value(decision)?;
                let resolved = self
                    .store
                    .resolve_awakeable(request_id, payload, now_ms())
                    .await?;
                if resolved {
                    let epoch = self.session_epoch(&sub.session_id);
                    self.belief.update(|snap| {
                        snap.pending_awakeables
                            .retain(|a| a.awakeable_id != *request_id);
                        if let Some(sess) = snap.active_sessions.get_mut(&sub.session_id)
                            && sess.state == SessionState::WaitingApproval
                            && !snap
                                .pending_awakeables
                                .iter()
                                .any(|a| a.session_id == sub.session_id)
                        {
                            sess.state = SessionState::Running;
                        }
                    });
                    self.bus
                        .publish(
                            &sub.session_id,
                            epoch,
                            EventMsg::AwakeableResolved {
                                awakeable_id: request_id.clone(),
                            },
                        )
                        .await?;
                }
                Ok(())
            }
            Op::UserPrompt { text, delivery } | Op::UserPromptMultimodal { text, delivery, .. } => {
                if *delivery == DeliveryMode::Steer && !*idle_rx.borrow() {
                    self.store
                        .enqueue_inbox(
                            &sub.id,
                            &sub.session_id,
                            DeliveryMode::Steer,
                            text,
                            now_ms(),
                        )
                        .await?;
                    return Ok(());
                }
                mark_op_enqueued(&control);
                if tx.send(sub).await.is_err() {
                    mark_op_finished(&control);
                    return Err(LoopError::CoordinatorClosed);
                }
                Ok(())
            }
            Op::AnswerAskUser { request_id, answer } => {
                if let Some(q) = &self.pending_questions {
                    q.answer(request_id, answer.clone());
                }
                Ok(())
            }
            Op::CompactNow => {
                mark_op_enqueued(&control);
                if tx.send(sub).await.is_err() {
                    mark_op_finished(&control);
                    return Err(LoopError::CoordinatorClosed);
                }
                Ok(())
            }
            Op::SetAutoCompact {
                enabled,
                threshold_tokens,
            } => {
                let new_val = if *enabled {
                    threshold_tokens.unwrap_or(self.default_auto_compact_tokens.max(8_000))
                } else {
                    0
                };
                self.auto_compact_tokens.store(new_val, Ordering::Relaxed);
                Ok(())
            }
            Op::BackgroundActiveTool => {
                if let Some(notify) = &self.background_notify {
                    notify.notify_waiters();
                }
                Ok(())
            }
            Op::Rewind { .. } | Op::Branch { .. } => {
                mark_op_enqueued(&control);
                if tx.send(sub).await.is_err() {
                    mark_op_finished(&control);
                    return Err(LoopError::CoordinatorClosed);
                }
                Ok(())
            }
            Op::Shutdown => {
                let active_cancel = {
                    let mut ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
                    ctrl.active_cancel.take()
                };
                if let Some(cancel) = active_cancel {
                    cancel.cancel();
                }
                let _ = tx.send(sub).await;
                Ok(())
            }
        }
    }

    /// Creates a durable awakeable in `KernelStore`, updates belief state, and emits
    /// `EventMsg::AwakeableSuspended`.
    pub async fn suspend_awakeable(
        &self,
        session_id: &str,
        label: &str,
    ) -> Result<String, LoopError> {
        let created_ms = now_ms();
        let awakeable_id = self
            .store
            .create_awakeable(session_id, label, created_ms)
            .await?;
        let epoch = self.session_epoch(session_id);

        self.belief.update(|snap| {
            snap.pending_awakeables.push(PendingAwakeable {
                awakeable_id: awakeable_id.clone(),
                session_id: session_id.to_owned(),
                label: label.to_owned(),
                created_ms,
            });
            if let Some(sess) = snap.active_sessions.get_mut(session_id) {
                sess.state = SessionState::Suspended;
            }
        });

        self.bus
            .publish(
                session_id,
                epoch,
                EventMsg::AwakeableSuspended {
                    awakeable_id: awakeable_id.clone(),
                    label: label.to_owned(),
                },
            )
            .await?;

        Ok(awakeable_id)
    }

    /// Awaits an awakeable resolution directly from `KernelStore` without polling.
    pub async fn await_awakeable(
        &self,
        awakeable_id: &str,
    ) -> Result<serde_json::Value, LoopError> {
        Ok(self.store.await_awakeable(awakeable_id).await?)
    }

    /// Zero-polling wait until the session actor becomes idle.
    pub async fn await_idle(&self, session_id: &str) {
        let mut rx = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handle) = guard.get(session_id) else {
                return;
            };
            handle.idle_rx.clone()
        };

        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }

    /// Cancels active turns and gracefully terminates all session actor tasks.
    pub async fn shutdown(&self) {
        let handles: Vec<SessionHandle> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, h)| h).collect()
        };

        for mut handle in handles {
            let active_cancel = {
                let mut ctrl = handle.control.lock().unwrap_or_else(|e| e.into_inner());
                ctrl.active_cancel.take()
            };
            if let Some(cancel) = active_cancel {
                cancel.cancel();
            }
            let _ = handle
                .tx
                .send(Submission {
                    id: format!("shutdown-{}", uuid::Uuid::new_v4()),
                    session_id: String::new(),
                    epoch: 0,
                    lease: None,
                    op: Op::Shutdown,
                })
                .await;
            if let Some(join) = handle.join.take() {
                let _ = join.await;
            }
        }
    }

    fn ensure_session(
        &self,
        session_id: &str,
    ) -> (
        mpsc::Sender<Submission>,
        watch::Receiver<bool>,
        watch::Receiver<bool>,
        Arc<StdMutex<SessionControl>>,
    ) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = guard.get(session_id) {
            return (
                handle.tx.clone(),
                handle.idle_rx.clone(),
                handle.loaded_rx.clone(),
                handle.control.clone(),
            );
        }

        let (tx, rx) = mpsc::channel(self.config.channel_capacity.max(4));
        let (idle_tx, idle_rx) = watch::channel(true);
        let (loaded_tx, loaded_rx) = watch::channel(false);
        let control = Arc::new(StdMutex::new(SessionControl {
            epoch: 0,
            step_seq: 0,
            pending_ops: 0,
            idle_tx,
            active_cancel: None,
            transcript: Vec::new(),
            step_transcript_lens: BTreeMap::new(),
            cache_guard: PromptCacheGuard::new(),
            approvals: SessionApprovals::new(),
        }));

        let actor_ctx = SessionActorCtx {
            session_id: session_id.to_owned(),
            rx,
            loaded_tx,
            control: control.clone(),
            store: self.store.clone(),
            bus: self.bus.clone(),
            belief: self.belief.clone(),
            provider: self.provider.clone(),
            registry: self.registry.clone(),
            locks: self.locks.clone(),
            stamps: self.stamps.clone(),
            lcm: self.lcm.clone(),
            lease: self.default_lease.clone(),
            verify_runner: self.verify_runner.clone(),
            config: self.config.clone(),
            auto_compact_tokens: Arc::clone(&self.auto_compact_tokens),
            permissions: Arc::clone(&self.permissions),
            permission_policy: Arc::clone(&self.permission_policy),
            reasoning: Arc::clone(&self.reasoning),
        };

        let join = tokio::spawn(run_session_actor(actor_ctx));
        guard.insert(
            session_id.to_owned(),
            SessionHandle {
                tx: tx.clone(),
                idle_rx: idle_rx.clone(),
                loaded_rx: loaded_rx.clone(),
                control: control.clone(),
                join: Some(join),
            },
        );

        (tx, idle_rx, loaded_rx, control)
    }
}

struct SessionActorCtx {
    session_id: String,
    rx: mpsc::Receiver<Submission>,
    loaded_tx: watch::Sender<bool>,
    control: Arc<StdMutex<SessionControl>>,
    store: KernelStore,
    bus: EventBus,
    belief: SharedBeliefStore,
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    locks: Arc<PathLockTable>,
    stamps: Arc<FileStampTracker>,
    lcm: LcmManager,
    lease: CapabilityLease,
    verify_runner: Option<Arc<dyn VerifyRunner>>,
    config: CoordinatorConfig,
    auto_compact_tokens: Arc<AtomicUsize>,
    permissions: Arc<StdMutex<PermissionPosture>>,
    permission_policy: Arc<StdMutex<Option<PermissionPolicy>>>,
    reasoning: Arc<StdMutex<ReasoningMode>>,
}

async fn run_session_actor(mut ctx: SessionActorCtx) {
    let assembler = ContextAssembler::new(ctx.config.stable_prefix.clone());
    let assembler = if let Some(window) = ctx.config.policy.model_context_window {
        assembler.with_model_context_window(window)
    } else {
        assembler
    };

    match ctx.store.load_session_state(&ctx.session_id).await {
        Ok(Some((saved_step_seq, transcript_json))) => {
            match serde_json::from_str::<Vec<ChatMessage>>(&transcript_json) {
                Ok(saved_transcript) => {
                    let mut ctrl = ctx.control.lock().unwrap_or_else(|e| e.into_inner());
                    ctrl.step_seq = saved_step_seq;
                    // Persisted transcripts from older builds may still contain image attachments
                    // or stored startup greeting pairs; strip both on load.
                    let cleaned = transcript_without_images(&saved_transcript);
                    ctrl.transcript = sanitize_companion_transcript(&ctx.session_id, &cleaned);
                }
                Err(err) => {
                    warn!(session = %ctx.session_id, error = %err, "failed to deserialize saved transcript");
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            warn!(session = %ctx.session_id, error = %err, "failed to load session state");
        }
    }
    match ctx
        .store
        .query_tuples("approval_rules", None, now_ms())
        .await
    {
        Ok(tuples) => {
            let approvals = {
                let ctrl = ctx.control.lock().unwrap_or_else(|e| e.into_inner());
                ctrl.approvals.clone()
            };
            for tuple in tuples {
                if tuple.owner != ctx.session_id && tuple.owner != "global" {
                    continue;
                }
                if let Some(action) = tuple.payload.get("action").and_then(|v| v.as_str()) {
                    approvals.approve_action(action).await;
                } else if let Some(tool) = tuple.payload.get("tool").and_then(|v| v.as_str()) {
                    approvals.approve_tool(tool).await;
                }
            }
        }
        Err(err) => {
            warn!(session = %ctx.session_id, error = %err, "failed to hydrate approval rules");
        }
    }
    let _ = ctx.loaded_tx.send(true);

    while let Some(sub) = ctx.rx.recv().await {
        let sub_lease = sub.lease.clone();
        match sub.op {
            Op::Shutdown => break,
            Op::CompactNow => {
                let (epoch, step_seq, mut transcript) = {
                    let ctrl = ctx.control.lock().unwrap_or_else(|e| e.into_inner());
                    (ctrl.epoch, ctrl.step_seq, ctrl.transcript.clone())
                };
                let mut denied = false;
                for hook in &ctx.config.policy.hooks {
                    match hook.on_pre_compact(&ctx.session_id, &transcript).await {
                        Ok(HookDecision::Deny(_)) => {
                            denied = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(session = %ctx.session_id, error = %err, "pre_compact hook error");
                        }
                    }
                }
                if !denied {
                    match ctx
                        .lcm
                        .fold_oldest(
                            &ctx.session_id,
                            epoch,
                            &mut transcript,
                            ctx.config.policy.keep_recent_messages,
                            &ctx.store,
                            &ctx.bus,
                        )
                        .await
                    {
                        Err(err) => {
                            warn!(session = %ctx.session_id, error = %err, "compact_now failed");
                        }
                        Ok(maybe_node) => {
                            if let Some(ref node) = maybe_node {
                                for hook in &ctx.config.policy.hooks {
                                    let _ = hook.on_post_compact(&ctx.session_id, node).await;
                                }
                            }
                            {
                                let mut ctrl =
                                    ctx.control.lock().unwrap_or_else(|e| e.into_inner());
                                ctrl.transcript = transcript.clone();
                            }
                            if let Ok(json) =
                                serde_json::to_string(&transcript_without_images(&transcript))
                                && let Err(err) = ctx
                                    .store
                                    .save_session_state(&ctx.session_id, step_seq, &json, now_ms())
                                    .await
                            {
                                warn!(session = %ctx.session_id, error = %err, "failed to save session state after compact_now");
                            }
                        }
                    }
                }
                mark_op_finished(&ctx.control);
            }
            Op::UserPrompt { text, .. } => {
                run_user_prompt(&ctx, &assembler, ChatMessage::user(text), sub_lease).await;
            }
            Op::UserPromptMultimodal { text, images, .. } => {
                run_user_prompt(
                    &ctx,
                    &assembler,
                    ChatMessage::user_with_images(text, images),
                    sub_lease,
                )
                .await;
            }
            Op::Rewind { target_step_seq } => {
                match ctx
                    .store
                    .rewind_session(&ctx.session_id, target_step_seq)
                    .await
                {
                    Ok(target) => {
                        let (next_seq, truncated_transcript) = {
                            let mut ctrl = ctx.control.lock().unwrap_or_else(|e| e.into_inner());
                            ctrl.step_seq = target.saturating_add(1);
                            let exact_len = ctrl.step_transcript_lens.get(&target).copied();
                            ctrl.step_transcript_lens.retain(|seq, _| *seq <= target);
                            if let Some(keep) = exact_len {
                                if ctrl.transcript.len() > keep {
                                    ctrl.transcript.truncate(keep);
                                }
                            } else {
                                let mut t = std::mem::take(&mut ctrl.transcript);
                                truncate_transcript_to_step(&mut t, target);
                                ctrl.transcript = t;
                            }
                            (ctrl.step_seq, ctrl.transcript.clone())
                        };
                        if let Ok(json) =
                            serde_json::to_string(&transcript_without_images(&truncated_transcript))
                            && let Err(err) = ctx
                                .store
                                .save_session_state(&ctx.session_id, next_seq, &json, now_ms())
                                .await
                        {
                            warn!(session = %ctx.session_id, error = %err, "failed to persist rewound transcript");
                        }
                        tracing::info!(session = %ctx.session_id, target, "session rewound");
                    }
                    Err(err) => {
                        warn!(session = %ctx.session_id, error = %err, "rewind_session failed");
                    }
                }
                mark_op_finished(&ctx.control);
            }
            Op::Branch {
                new_session_id,
                from_step_seq,
            } => {
                if let Err(err) = ctx
                    .store
                    .branch_session(&ctx.session_id, &new_session_id, from_step_seq)
                    .await
                {
                    warn!(session = %ctx.session_id, error = %err, "branch_session failed");
                } else {
                    tracing::info!(session = %ctx.session_id, new_session_id = %new_session_id, "session branched");
                }
                mark_op_finished(&ctx.control);
            }
            Op::Interrupt
            | Op::Steer { .. }
            | Op::ResolveAwakeable { .. }
            | Op::Approve { .. }
            | Op::AnswerAskUser { .. }
            | Op::SetAutoCompact { .. }
            | Op::BackgroundActiveTool => {}
        }
    }
}

async fn run_user_prompt(
    ctx: &SessionActorCtx,
    assembler: &ContextAssembler,
    user_msg: ChatMessage,
    submission_lease: Option<CapabilityLease>,
) {
    // A submission lease can only shrink the session default, never widen it:
    // intersect() is monotonic on every axis even for a crafted lease value.
    let turn_lease = submission_lease
        .map(|lease| ctx.lease.intersect(&lease))
        .unwrap_or_else(|| ctx.lease.clone());
    let cancel = CancellationToken::new();
    let (turn_epoch, starting_step_seq, mut transcript, mut cache_guard, approvals) = {
        let mut ctrl = ctx.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.active_cancel = Some(cancel.clone());
        ctrl.transcript.push(user_msg);
        (
            ctrl.epoch,
            ctrl.step_seq,
            ctrl.transcript.clone(),
            ctrl.cache_guard.clone(),
            ctrl.approvals.clone(),
        )
    };

    let mut turn_policy = ctx.config.policy.clone();
    turn_policy.permissions = *ctx.permissions.lock().unwrap_or_else(|e| e.into_inner());
    let mut permission_policy = ctx
        .permission_policy
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if ctx.config.policy.saved_permission_trusted
        && let Some(store) = ctx.config.policy.saved_permission_store.as_ref()
    {
        let project_id = SavedPermissionStore::project_id_for_root(&ctx.config.workspace_root);
        match store.rules_for_project(&project_id) {
            Ok(saved) if !saved.is_empty() => {
                let base = permission_policy.unwrap_or_default();
                permission_policy = Some(PermissionPolicy::fallback(
                    base,
                    PermissionPolicy::from_rules(saved.0),
                ));
            }
            Ok(_) => {}
            Err(err) => {
                warn!(session = %ctx.session_id, error = %err, "failed to load saved permission rules");
            }
        }
    }
    turn_policy.permission_policy = permission_policy;
    turn_policy.reasoning = *ctx.reasoning.lock().unwrap_or_else(|e| e.into_inner());
    let turn_res = run_turn_with_approvals(
        TurnContext {
            session_id: ctx.session_id.clone(),
            epoch: turn_epoch,
            starting_step_seq,
            workspace_root: ctx.config.workspace_root.clone(),
            provider: ctx.provider.as_ref(),
            registry: ctx.registry.clone(),
            assembler,
            cache_guard: &mut cache_guard,
            lcm: &ctx.lcm,
            store: ctx.store.clone(),
            bus: ctx.bus.clone(),
            belief: ctx.belief.clone(),
            locks: ctx.locks.clone(),
            stamps: ctx.stamps.clone(),
            lease: turn_lease,
            cancel,
            config: turn_policy,
            verify_runner: ctx.verify_runner.as_deref(),
            auto_compact_override: Some(Arc::clone(&ctx.auto_compact_tokens)),
        },
        &mut transcript,
        approvals,
    )
    .await;

    let persisted_seq_from_store = if turn_res.is_err() {
        ctx.store
            .load_session_state(&ctx.session_id)
            .await
            .ok()
            .flatten()
            .map(|(seq, _)| seq)
    } else {
        None
    };

    let (latest_epoch, final_seq, final_transcript) = {
        let mut ctrl = ctx.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.active_cancel = None;
        ctrl.cache_guard = cache_guard;
        match turn_res {
            Ok(res) => {
                ctrl.step_seq = res.next_step_seq;
                ctrl.transcript = res.transcript;
                let seq = ctrl.step_seq;
                let len = ctrl.transcript.len();
                ctrl.step_transcript_lens.insert(seq, len);
            }
            Err(err) => {
                warn!(session = %ctx.session_id, error = %err, "turn execution failed");
                if let Some(seq) = persisted_seq_from_store {
                    ctrl.step_seq = ctrl.step_seq.max(seq);
                }
                ctrl.transcript = transcript;
            }
        }
        // The in-flight transcript kept images for all steps of this turn; once the turn
        // finishes, drop them (and their synthetic carrier messages) from the at-rest
        // transcript so later turns never re-send them.
        strip_images_for_rest(&mut ctrl.transcript);
        if ctx.session_id == "companion" {
            ctrl.transcript = sanitize_companion_transcript(&ctx.session_id, &ctrl.transcript);
        }
        (
            ctrl.epoch,
            ctrl.step_seq,
            transcript_without_images(&ctrl.transcript),
        )
    };

    if let Ok(json) = serde_json::to_string(&final_transcript)
        && let Err(err) = ctx
            .store
            .save_session_state(&ctx.session_id, final_seq, &json, now_ms())
            .await
    {
        warn!(session = %ctx.session_id, error = %err, "failed to persist session state");
    }

    if latest_epoch != turn_epoch {
        ctx.belief.update(|snap| {
            if let Some(sess) = snap.active_sessions.get_mut(&ctx.session_id) {
                sess.epoch = latest_epoch;
            }
        });
    }

    mark_op_finished(&ctx.control);
}

/// Truncates `transcript` to the end of `target_step_seq` without assuming `transcript.len() == step_seq`
/// and without splitting an `Assistant` `tool_calls` message from its `Tool` result messages.
fn truncate_transcript_to_step(transcript: &mut Vec<ChatMessage>, target_step_seq: u64) {
    if target_step_seq == 0 {
        let leading_sys = transcript
            .iter()
            .take_while(|m| matches!(m.role, Role::System))
            .count();
        transcript.truncate(leading_sys);
        return;
    }

    let mut steps_seen: u64 = 0;
    let mut keep = transcript.len();
    let mut i = 0;
    while i < transcript.len() {
        if matches!(transcript[i].role, Role::Assistant) {
            steps_seen += 1;
            if steps_seen == target_step_seq {
                let mut j = i + 1;
                while j < transcript.len() && matches!(transcript[j].role, Role::Tool) {
                    j += 1;
                }
                keep = j;
                break;
            }
        }
        i += 1;
    }
    transcript.truncate(keep);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{DeterministicSummarizer, LcmManager};
    use crate::provider::{ScriptedProvider, ScriptedResponse};
    use crate::tool::ToolRegistry;
    use vikram_kernel::{CapabilityLease, EventBus, KernelStore, SharedBeliefStore};

    #[tokio::test]
    async fn background_active_tool_notifies_background_hook() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let provider: Arc<dyn Provider> =
            Arc::new(ScriptedProvider::new(Vec::<ScriptedResponse>::new()));
        let lease = CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1);
        let notify = Arc::new(Notify::new());
        let notified = notify.clone();
        let mut notified_fut = Box::pin(notified.notified());
        notified_fut.as_mut().enable();
        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider,
            registry,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            LcmManager::new(Arc::new(DeterministicSummarizer)),
            lease,
            None,
            CoordinatorConfig::new(std::env::temp_dir(), vec![]),
        )
        .with_background_notify(notify);
        coord
            .submit(Submission {
                id: "s1".into(),
                session_id: "ses".into(),
                epoch: 0,
                lease: None,
                op: Op::BackgroundActiveTool,
            })
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), notified_fut)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn companion_session_uses_unified_stable_prefix() {
        use crate::provider::CompletionRequest;
        use std::sync::Mutex;

        #[derive(Default)]
        struct CaptureProvider {
            prefixes: Mutex<Vec<Vec<ChatMessage>>>,
        }

        #[async_trait::async_trait]
        impl Provider for CaptureProvider {
            async fn stream(
                &self,
                req: CompletionRequest,
                _cancel: CancellationToken,
            ) -> Result<crate::provider::ProviderStream, crate::provider::ProviderError>
            {
                self.prefixes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(req.prefix);
                Ok(Box::pin(futures_util::stream::iter(vec![
                    Ok(crate::provider::ProviderEvent::TextDelta("ok".into())),
                    Ok(crate::provider::ProviderEvent::Finished {
                        usage: vikram_kernel::TokenUsage::default(),
                        stop_reason: crate::provider::StopReason::EndTurn,
                    }),
                ])))
            }
        }

        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let provider = Arc::new(CaptureProvider::default());
        let lease = CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1);

        let cfg = CoordinatorConfig::new(
            std::env::temp_dir(),
            vec![ChatMessage::system("unified-identity-prefix")],
        );

        let coord = SessionCoordinator::new(
            store,
            bus,
            belief,
            provider.clone(),
            registry,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            LcmManager::new(Arc::new(DeterministicSummarizer)),
            lease,
            None,
            cfg,
        );

        coord
            .submit(Submission {
                id: "s-comp".into(),
                session_id: "companion-1".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: "hi".into(),
                    delivery: DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();
        coord.await_idle("companion-1").await;

        let captured = provider.prefixes.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0][0].content, "unified-identity-prefix");
        coord.shutdown().await;
    }

    #[tokio::test]
    async fn approval_rules_hydration_is_scoped_to_session_and_global() {
        use vikram_kernel::BlackboardTuple;

        let store = KernelStore::open_in_memory().await.unwrap();
        let created = now_ms();
        store
            .put_tuple(BlackboardTuple {
                id: "rule-ses-a".into(),
                space: "approval_rules".into(),
                kind: "tool".into(),
                payload: serde_json::json!({ "tool": "shell.a" }),
                owner: "ses-a".into(),
                expires_ms: i64::MAX as u64,
                created_ms: created,
            })
            .await
            .unwrap();
        store
            .put_tuple(BlackboardTuple {
                id: "rule-global".into(),
                space: "approval_rules".into(),
                kind: "tool".into(),
                payload: serde_json::json!({ "tool": "shell.global" }),
                owner: "global".into(),
                expires_ms: i64::MAX as u64,
                created_ms: created,
            })
            .await
            .unwrap();

        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let provider: Arc<dyn Provider> =
            Arc::new(ScriptedProvider::new(Vec::<ScriptedResponse>::new()));
        let lease = CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1);
        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider,
            registry,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            LcmManager::new(Arc::new(DeterministicSummarizer)),
            lease,
            None,
            CoordinatorConfig::new(std::env::temp_dir(), vec![]),
        );

        let (_tx_b, _idle_b, mut loaded_b, control_b) = coord.ensure_session("ses-b");
        while !*loaded_b.borrow() {
            loaded_b.changed().await.unwrap();
        }
        let approvals_b = {
            let ctrl = control_b.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.approvals.clone()
        };
        assert!(!approvals_b.is_tool_approved("shell.a").await);
        assert!(approvals_b.is_tool_approved("shell.global").await);

        let (_tx_a, _idle_a, mut loaded_a, control_a) = coord.ensure_session("ses-a");
        while !*loaded_a.borrow() {
            loaded_a.changed().await.unwrap();
        }
        let approvals_a = {
            let ctrl = control_a.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.approvals.clone()
        };
        assert!(approvals_a.is_tool_approved("shell.a").await);
        assert!(approvals_a.is_tool_approved("shell.global").await);

        coord.shutdown().await;
    }

    #[tokio::test]
    async fn rewind_and_branch_track_pending_ops_and_truncate_transcript_by_step() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                crate::provider::ProviderEvent::TextDelta("step1".into()),
                crate::provider::ProviderEvent::Finished {
                    usage: Default::default(),
                    stop_reason: crate::provider::StopReason::EndTurn,
                },
            ]),
            ScriptedResponse::events(vec![
                crate::provider::ProviderEvent::TextDelta("step2".into()),
                crate::provider::ProviderEvent::Finished {
                    usage: Default::default(),
                    stop_reason: crate::provider::StopReason::EndTurn,
                },
            ]),
        ]));
        let lease = CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1);
        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider,
            registry,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            LcmManager::new(Arc::new(DeterministicSummarizer)),
            lease,
            None,
            CoordinatorConfig::new(std::env::temp_dir(), vec![]),
        );

        coord
            .submit(Submission {
                id: "s1".into(),
                session_id: "ses-rw".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: "first".into(),
                    delivery: DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();
        coord.await_idle("ses-rw").await;

        // Simulate a multi-message step 1 (User + Assistant + 2 Tool messages = 4 messages)
        // followed by turn 2 (User + Assistant = 2 messages -> total 6).
        let (_tx, _idle, _loaded, control) = coord.ensure_session("ses-rw");
        {
            let mut ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.transcript = vec![
                ChatMessage::user("first"),
                ChatMessage::assistant_tool_calls(
                    "calling",
                    vec![
                        crate::provider::ToolCall {
                            id: "t1".into(),
                            name: "read".into(),
                            arguments: serde_json::json!({}),
                        },
                        crate::provider::ToolCall {
                            id: "t2".into(),
                            name: "read".into(),
                            arguments: serde_json::json!({}),
                        },
                    ],
                ),
                ChatMessage::tool_result("t1", "ok1"),
                ChatMessage::tool_result("t2", "ok2"),
                ChatMessage::user("second"),
                ChatMessage::assistant("step2"),
            ];
            ctrl.step_seq = 2;
            ctrl.step_transcript_lens.insert(1, 4);
            ctrl.step_transcript_lens.insert(2, 6);
        }

        coord
            .submit(Submission {
                id: "s-br".into(),
                session_id: "ses-rw".into(),
                epoch: 0,
                lease: None,
                op: Op::Branch {
                    new_session_id: "ses-rw-branch".into(),
                    from_step_seq: Some(1),
                },
            })
            .await
            .unwrap();
        coord.await_idle("ses-rw").await;

        coord
            .submit(Submission {
                id: "s-rw".into(),
                session_id: "ses-rw".into(),
                epoch: 0,
                lease: None,
                op: Op::Rewind {
                    target_step_seq: Some(1),
                },
            })
            .await
            .unwrap();
        coord.await_idle("ses-rw").await;

        let (pending_ops, step_seq, transcript_len) = {
            let ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
            (ctrl.pending_ops, ctrl.step_seq, ctrl.transcript.len())
        };
        assert_eq!(pending_ops, 0);
        assert_eq!(step_seq, 2);
        // Must keep all 4 messages of step 1 (User + Assistant + 2 Tool), NOT truncate to 2.
        assert_eq!(transcript_len, 4);

        // Also verify structural fallback when step_transcript_lens has no entry.
        let mut fallback_transcript = vec![
            ChatMessage::user("first"),
            ChatMessage::assistant_tool_calls(
                "calling",
                vec![crate::provider::ToolCall {
                    id: "t1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            ChatMessage::tool_result("t1", "ok1"),
            ChatMessage::user("second"),
            ChatMessage::assistant("step2"),
        ];
        truncate_transcript_to_step(&mut fallback_transcript, 1);
        assert_eq!(fallback_transcript.len(), 3);

        coord.shutdown().await;
    }

    fn sample_screenshot() -> crate::provider::ImageAttachment {
        crate::provider::ImageAttachment {
            media_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
            label: Some("desktop screenshot".into()),
        }
    }

    #[tokio::test]
    async fn loading_persisted_session_strips_image_attachments() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let provider: Arc<dyn Provider> =
            Arc::new(ScriptedProvider::new(Vec::<ScriptedResponse>::new()));
        let lease = CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1);

        let poisoned = vec![
            ChatMessage::user_with_images("look at my screen", vec![sample_screenshot()]),
            ChatMessage::assistant("here is what I see"),
        ];
        let poisoned_json = serde_json::to_string(&poisoned).unwrap();
        store
            .save_session_state("companion-poisoned", 4, &poisoned_json, now_ms())
            .await
            .unwrap();
        let (_, stored_json) = store
            .load_session_state("companion-poisoned")
            .await
            .unwrap()
            .unwrap();
        let stored: Vec<ChatMessage> = serde_json::from_str(&stored_json).unwrap();
        assert!(
            !stored[0].images.is_empty(),
            "fixture must contain an image in persisted state"
        );

        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider,
            registry,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            LcmManager::new(Arc::new(DeterministicSummarizer)),
            lease,
            None,
            CoordinatorConfig::new(std::env::temp_dir(), vec![]),
        );

        let (_tx, _idle, mut loaded, control) = coord.ensure_session("companion-poisoned");
        while !*loaded.borrow() {
            loaded.changed().await.unwrap();
        }
        let transcript = {
            let ctrl = control.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.transcript.clone()
        };
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[0].content, "look at my screen");
        assert!(
            transcript.iter().all(|m| m.images.is_empty()),
            "loaded transcript must not retain persisted images"
        );

        coord.shutdown().await;
    }

    #[tokio::test]
    async fn multimodal_image_is_available_during_turn_but_not_persisted_or_resent() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                crate::provider::ProviderEvent::TextDelta("first turn".into()),
                crate::provider::ProviderEvent::Finished {
                    usage: Default::default(),
                    stop_reason: crate::provider::StopReason::EndTurn,
                },
            ]),
            ScriptedResponse::events(vec![
                crate::provider::ProviderEvent::TextDelta("second turn".into()),
                crate::provider::ProviderEvent::Finished {
                    usage: Default::default(),
                    stop_reason: crate::provider::StopReason::EndTurn,
                },
            ]),
        ]));
        let lease = CapabilityLease::new_root(now_ms(), now_ms() + 60_000, None, vec![], false, 1);

        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider.clone(),
            registry,
            Arc::new(crate::locks::PathLockTable::new()),
            Arc::new(crate::locks::FileStampTracker::new()),
            LcmManager::new(Arc::new(DeterministicSummarizer)),
            lease,
            None,
            CoordinatorConfig::new(std::env::temp_dir(), vec![]),
        );

        coord
            .submit(Submission {
                id: "s-mm-1".into(),
                session_id: "companion-mm".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPromptMultimodal {
                    text: "what is on screen?".into(),
                    images: vec![sample_screenshot()],
                    delivery: DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();
        coord.await_idle("companion-mm").await;

        let requests = provider.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].transcript.iter().any(|m| !m.images.is_empty()),
            "the in-flight turn must still receive the attached screenshot"
        );

        let in_memory = coord.transcript("companion-mm");
        assert!(
            in_memory.iter().all(|m| m.images.is_empty()),
            "completed turn transcript at rest must not retain images"
        );

        let (_, saved_json) = store
            .load_session_state("companion-mm")
            .await
            .unwrap()
            .expect("session state should be persisted");
        let saved: Vec<ChatMessage> = serde_json::from_str(&saved_json).unwrap();
        assert!(
            saved
                .iter()
                .any(|m| m.role == Role::User && m.content == "what is on screen?"),
            "saved transcript should retain the user text"
        );
        assert!(
            saved.iter().all(|m| m.images.is_empty()),
            "persisted transcript must not contain images"
        );

        coord
            .submit(Submission {
                id: "s-mm-2".into(),
                session_id: "companion-mm".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: "continue".into(),
                    delivery: DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();
        coord.await_idle("companion-mm").await;

        let requests = provider.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].transcript.iter().all(|m| m.images.is_empty()),
            "later turns must not re-send images from an earlier turn"
        );

        coord.shutdown().await;
    }
}
