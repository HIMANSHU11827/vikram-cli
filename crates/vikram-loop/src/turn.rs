//! Explicit turn-level state machine coordinating steps, overflow compaction,
//! truncation continuation, `Steer` injection, `StuckDetector`, and `StopChain`.

use crate::LoopError;
use crate::context::{
    AdaptiveCompaction, ContextAssembler, LcmManager, PromptCacheGuard, resolve_context_budget,
};
use crate::decider::{DecisionContext, DecisionQuestion, FastDecider, LocalHeuristicDecider};
use crate::intent::classify_intent_for;
use crate::locks::{FileStampTracker, PathLockTable};
use crate::lookahead::{
    LookaheadStep, LookaheadVerdict, OutputAnomaly, classify_output_anomalies,
    evaluate_two_step_branch,
};
use crate::policy::{
    ClaimGuardOutcome, CriticRequest, CriticVerdict, HookDecision, LoopHook, StopChain,
    StopDecision, TurnPolicyConfig, TurnPolicyState, VerificationProvenance, VerifyRunner,
    check_claim_vs_execution,
};
use crate::provider::{
    ChatMessage, Provider, ProviderError, RequestOptions, Role, StopReason, ToolCall, ToolChoice,
    transcript_without_images,
};
use crate::stall::{StallMonitor, TurnTelemetry, is_mutating_edit_tool, is_verify_tool};
use crate::step::{StepOutcome, StepParams, run_step_with_options};
use crate::tool::{SessionApprovals, ToolEffectClass, ToolRegistry};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    ActivityState, CapabilityLease, DeliveryMode, EntityActivityEvent, EventBus, EventMsg,
    KernelStore, LcmNodeRecord, OutcomeSummary, SessionBelief, SessionState, SharedBeliefStore,
    TokenUsage, TurnOutcome, classify_session_entity, now_ms,
};
use vikram_policy::TaintState;

#[derive(Debug, Clone)]
pub enum StepTransition {
    NextStep,
    RecoverOverflow,
    ContinueTruncated,
    VetoAndContinue(String),
    Terminate(TurnOutcome),
}

#[derive(Debug, Clone)]
pub struct TurnState {
    pub session_id: String,
    pub epoch: u64,
    pub step_num: u32,
    pub step_seq: u64,
    pub overflow_retries: u32,
    pub truncation_continues: u32,
    pub step_continuations: u32,
    pub last_continuation_step: u32,
    pub adaptive_compaction: Option<AdaptiveCompaction>,
    pub stop_hook_blocks: u32,
    pub cumulative_usage: TokenUsage,
    pub last_prompt_tokens: u64,
    pub policy: TurnPolicyState,
    pub last_assistant_text: String,
    pub edited_paths: Vec<PathBuf>,
    pub has_compacted: bool,
    pub acted: bool,
    pub taint: Arc<StdMutex<TaintState>>,
}

impl TurnState {
    pub fn new(
        session_id: impl Into<String>,
        epoch: u64,
        starting_step_seq: u64,
        config: &TurnPolicyConfig,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            epoch,
            step_num: 0,
            step_seq: starting_step_seq,
            overflow_retries: 0,
            truncation_continues: 0,
            step_continuations: 0,
            last_continuation_step: 0,
            adaptive_compaction: None,
            stop_hook_blocks: 0,
            cumulative_usage: TokenUsage::default(),
            last_prompt_tokens: 0,
            policy: TurnPolicyState::from_config(config),
            last_assistant_text: String::new(),
            edited_paths: Vec::new(),
            has_compacted: false,
            acted: false,
            taint: Arc::new(StdMutex::new(TaintState::new())),
        }
    }

    pub fn record_edited_paths(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if !self.edited_paths.contains(path) {
                self.edited_paths.push(path.clone());
            }
        }
        if self.has_compacted {
            self.policy.recently_edited_files = self.edited_paths.clone();
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub outcome: TurnOutcome,
    pub usage: TokenUsage,
    pub steps_taken: u32,
    pub next_step_seq: u64,
    pub final_text: String,
    pub transcript: Vec<ChatMessage>,
    pub safety: SafetyTelemetry,
    pub verification_provenance: Option<VerificationProvenance>,
    pub telemetry: TurnTelemetry,
    pub output_anomalies: Vec<OutputAnomaly>,
    pub lookahead_warnings: Vec<String>,
    pub needs_replan: bool,
    pub acted: bool,
    pub claim_guard_triggered: bool,
    pub hidden_failure_surfaced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyTelemetry {
    pub stuck_signal_counts: BTreeMap<String, u32>,
    pub veto_reasons: Vec<String>,
}

impl SafetyTelemetry {
    pub fn from_policy(state: &TurnPolicyState) -> Self {
        Self {
            stuck_signal_counts: state.stuck_detector.signal_counts(),
            veto_reasons: state.veto_reasons.clone(),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let signal_fired = self.stuck_signal_counts.values().any(|count| *count > 0)
            || !self.veto_reasons.is_empty();
        serde_json::json!({
            "outcome": if signal_fired {
                "safety_signal_fired"
            } else {
                "no_safety_signal"
            },
            "stuck_signal_counts": self.stuck_signal_counts,
            "veto_reasons": self.veto_reasons,
        })
    }
}

pub struct TurnContext<'a> {
    pub session_id: String,
    pub epoch: u64,
    pub starting_step_seq: u64,
    pub workspace_root: PathBuf,
    pub provider: &'a dyn Provider,
    pub registry: Arc<ToolRegistry>,
    pub assembler: &'a ContextAssembler,
    pub cache_guard: &'a mut PromptCacheGuard,
    pub lcm: &'a LcmManager,
    pub store: KernelStore,
    pub bus: EventBus,
    pub belief: SharedBeliefStore,
    pub locks: Arc<PathLockTable>,
    pub stamps: Arc<FileStampTracker>,
    pub lease: CapabilityLease,
    pub cancel: CancellationToken,
    pub config: TurnPolicyConfig,
    pub verify_runner: Option<&'a dyn VerifyRunner>,
    pub auto_compact_override: Option<Arc<AtomicUsize>>,
}

/// Executes one complete agent turn as an explicit state machine until completion,
/// budget exhaustion, refusal, failure, or cancellation.
pub async fn run_turn(
    ctx: TurnContext<'_>,
    transcript: &mut Vec<ChatMessage>,
) -> Result<TurnResult, LoopError> {
    run_turn_with_approvals(ctx, transcript, SessionApprovals::new()).await
}

/// Executes one complete agent turn using a shared per-session [`SessionApprovals`] cache.
pub async fn run_turn_with_approvals(
    ctx: TurnContext<'_>,
    transcript: &mut Vec<ChatMessage>,
    approvals: SessionApprovals,
) -> Result<TurnResult, LoopError> {
    let deadline = Instant::now() + ctx.config.turn_timeout;
    let mut state = TurnState::new(
        ctx.session_id.clone(),
        ctx.epoch,
        ctx.starting_step_seq,
        &ctx.config,
    );
    let conversational = ctx
        .config
        .hooks
        .iter()
        .any(|hook| hook.is_conversational(&ctx.session_id));
    let intent = transcript
        .iter()
        .rev()
        .find(|message| matches!(message.role, Role::User))
        .map(|message| classify_intent_for(&message.content, conversational))
        .unwrap_or_default();
    state.policy.apply_intent(intent);

    let stop_chain = StopChain::new(ctx.config.max_vetoes, ctx.config.strict_completion);
    let mut stall_monitor = StallMonitor::default();
    let mut telemetry = TurnTelemetry::default();
    let mut lookahead_warnings: Vec<String> = Vec::new();

    if let Some(text) = transcript
        .iter()
        .rev()
        .find(|message| matches!(message.role, Role::User))
        .map(|message| message.content.clone())
    {
        state.policy.last_user_prompt = Some(text.clone());
        state
            .taint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe_owner_prompt(&text);
        ctx.bus
            .publish(&ctx.session_id, ctx.epoch, EventMsg::UserPrompt { text })
            .await?;
    }

    ctx.bus
        .publish(&ctx.session_id, ctx.epoch, EventMsg::TurnStarted)
        .await?;

    let (entity_type, entity_id, display_name) = classify_session_entity(&ctx.session_id);
    ctx.bus
        .publish(
            &ctx.session_id,
            ctx.epoch,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id: entity_id.clone(),
                display_name: display_name.clone(),
                entity_type,
                activity: ActivityState::Thinking,
                task: None,
                timestamp_ms: now_ms(),
            }),
        )
        .await?;

    update_session_belief(
        &ctx.belief,
        &ctx.session_id,
        ctx.epoch,
        SessionState::Running,
        0,
        None,
    );

    let outcome = loop {
        if ctx.cancel.is_cancelled() {
            break TurnOutcome::Cancelled;
        }
        if Instant::now() >= deadline {
            break TurnOutcome::BudgetExhausted {
                reason: "turn deadline exceeded".to_owned(),
            };
        }
        if max_steps_reached(state.step_num, effective_step_budget(&state, &ctx.config)) {
            if step_budget_continuation_allowed(&state, &ctx.config) {
                state.step_continuations += 1;
                state.last_continuation_step = state.step_num;
                transcript.push(ChatMessage::user(STEP_BUDGET_CONTINUATION_PROMPT));
            } else {
                break TurnOutcome::BudgetExhausted {
                    reason: format!("max_steps ({}) reached", ctx.config.max_steps),
                };
            }
        }

        let steers = drain_steers_into_transcript(&ctx.store, &ctx.session_id, transcript).await?;
        if let Some(last) = steers.last() {
            state.policy.last_user_prompt = Some(last.clone());
            state.policy.apply_intent(classify_intent_for(last, conversational));
        }

        let threshold = match &ctx.auto_compact_override {
            Some(atom) => match atom.load(Ordering::Relaxed) {
                0 => None,
                n => Some(n),
            },
            None => ctx.config.proactive_compact_tokens,
        };
        let threshold = resolve_context_budget(
            ctx.assembler.model_context_window(),
            threshold,
            ctx.config.max_output_tokens,
        );

        if let Some(limit) = threshold {
            let mut est_tokens = LcmManager::estimate_tokens(ctx.assembler.stable_prefix())
                + LcmManager::estimate_tokens(transcript);
            let mut adaptive = state
                .adaptive_compaction
                .take()
                .unwrap_or_else(|| AdaptiveCompaction::new(limit));
            adaptive.observe(est_tokens);
            let micro_trigger = adaptive.micro_trigger();
            let full_trigger = adaptive.full_trigger();
            state.adaptive_compaction = Some(adaptive);

            // Tier 1: Micro-compaction at the adaptive trigger (70% nominal, earlier
            // when the context grows quickly, tighter after an overflow recovery).
            if est_tokens > micro_trigger || state.last_prompt_tokens > micro_trigger {
                let (pruned, _saved) = ctx
                    .lcm
                    .prune_stale_tool_outputs(
                        transcript,
                        ctx.config.keep_recent_messages,
                        2_000,
                        &ctx.store,
                    )
                    .await?;
                if pruned > 0 {
                    persist_session_state(&ctx.store, &ctx.session_id, state.step_seq, transcript)
                        .await?;
                    est_tokens = LcmManager::estimate_tokens(ctx.assembler.stable_prefix())
                        + LcmManager::estimate_tokens(transcript);
                    if let Some(a) = state.adaptive_compaction.as_mut() {
                        a.observe(est_tokens);
                    }
                }
            }

            // Tier 2: Full LCM Auto-Compaction at the adaptive full trigger
            // (100% nominal, 90% after an overflow recovery).
            if est_tokens > full_trigger || state.last_prompt_tokens > full_trigger {
                let mut folded = compact_with_hooks(
                    &ctx.session_id,
                    ctx.epoch,
                    ctx.lcm,
                    transcript,
                    ctx.config.keep_recent_messages,
                    &ctx.store,
                    &ctx.bus,
                    &ctx.config.hooks,
                    &mut state,
                )
                .await?;
                if folded.is_none() && transcript.len() > 2 {
                    let fallback_keep = (ctx.config.keep_recent_messages / 2).max(2);
                    folded = compact_with_hooks(
                        &ctx.session_id,
                        ctx.epoch,
                        ctx.lcm,
                        transcript,
                        fallback_keep,
                        &ctx.store,
                        &ctx.bus,
                        &ctx.config.hooks,
                        &mut state,
                    )
                    .await?;
                }
                if folded.is_none() && transcript.len() > 1 {
                    folded = compact_with_hooks(
                        &ctx.session_id,
                        ctx.epoch,
                        ctx.lcm,
                        transcript,
                        1,
                        &ctx.store,
                        &ctx.bus,
                        &ctx.config.hooks,
                        &mut state,
                    )
                    .await?;
                }
                if folded.is_some() {
                    state.last_prompt_tokens = 0;
                    let after = LcmManager::estimate_tokens(ctx.assembler.stable_prefix())
                        + LcmManager::estimate_tokens(transcript);
                    if let Some(a) = state.adaptive_compaction.as_mut() {
                        a.note_compacted(after);
                    }
                    persist_session_state(&ctx.store, &ctx.session_id, state.step_seq, transcript)
                        .await?;
                }
            }
        }

        state.step_num += 1;
        state.step_seq += 1;

        ctx.bus
            .publish(
                &ctx.session_id,
                ctx.epoch,
                EventMsg::StepStarted {
                    step: state.step_num,
                },
            )
            .await?;

        update_session_belief(
            &ctx.belief,
            &ctx.session_id,
            ctx.epoch,
            SessionState::Running,
            state.step_num,
            None,
        );

        sync_plan_from_store(
            &ctx.store,
            &ctx.session_id,
            ctx.starting_step_seq,
            &mut state.policy,
        )
        .await?;
        sync_goal_from_store(&ctx.store, &ctx.session_id, &mut state.policy).await?;
        if let Some(reason) =
            consume_goal_step(&ctx.store, &ctx.session_id, &mut state.policy).await?
        {
            break TurnOutcome::BudgetExhausted { reason };
        }

        if state.step_num == 1 {
            let last_user = transcript
                .iter()
                .rev()
                .find(|message| matches!(message.role, Role::User))
                .map(|message| message.content.as_str())
                .unwrap_or_default();
            let resume = build_session_resume_note(
                &ctx.store,
                &ctx.session_id,
                &state.policy,
                &ctx.config.hooks,
                last_user,
            )
            .await?;
            state.policy.resume_note = resume;
        } else {
            state.policy.resume_note = None;
        }

        let volatile = state.policy.to_volatile_context();
        let req_options = RequestOptions {
            tool_choice: (state.policy.require_tool_choice_next_step
                && !ctx.registry.active_tool_specs().is_empty())
            .then_some(ToolChoice::Required),
            response_format: None,
            failover_locked: state.acted,
        };
        state.policy.require_tool_choice_next_step = false;
        let step_res = crate::streaming_executor::scope_turn_taint(
            Arc::clone(&state.taint),
            run_step_with_options(
                StepParams {
                    session_id: &ctx.session_id,
                    epoch: ctx.epoch,
                    step_num: state.step_num,
                    step_seq: state.step_seq,
                    workspace_root: ctx.workspace_root.clone(),
                    provider: ctx.provider,
                    registry: &ctx.registry,
                    assembler: ctx.assembler,
                    cache_guard: ctx.cache_guard,
                    volatile: &volatile,
                    transcript,
                    store: &ctx.store,
                    bus: &ctx.bus,
                    belief: Some(&ctx.belief),
                    locks: &ctx.locks,
                    stamps: &ctx.stamps,
                    lease: &ctx.lease,
                    approvals: Some(&approvals),
                    permissions: ctx.config.permissions,
                    reasoning: ctx.config.reasoning,
                    hooks: &ctx.config.hooks,
                    cancel: &ctx.cancel,
                    deadline: Some(deadline),
                    stream_silence_timeout: ctx.config.stream_silence_timeout,
                    max_output_tokens: ctx.config.max_output_tokens,
                    max_concurrency: ctx.config.max_concurrency,
                },
                req_options,
            ),
        )
        .await;

        persist_session_state(&ctx.store, &ctx.session_id, state.step_seq, transcript).await?;

        let transition = match step_res {
            Err(LoopError::Cancelled) => StepTransition::Terminate(TurnOutcome::Cancelled),
            Err(LoopError::Timeout(reason)) => {
                StepTransition::Terminate(TurnOutcome::BudgetExhausted { reason })
            }
            Err(LoopError::Provider(ProviderError::ContextOverflow(_))) => {
                StepTransition::RecoverOverflow
            }
            Err(LoopError::Provider(ProviderError::Refused(_))) => {
                StepTransition::Terminate(TurnOutcome::Refused)
            }
            Err(err) => StepTransition::Terminate(TurnOutcome::Failed {
                error: err.to_string(),
            }),
            Ok(step_out) => {
                state.cumulative_usage = state.cumulative_usage.saturating_add(&step_out.usage);
                state.last_prompt_tokens = step_out
                    .usage
                    .input_tokens
                    .saturating_add(step_out.usage.cache_read_tokens);
                state.policy.clear_step_nudges();
                state
                    .policy
                    .observe_tool_results(&step_out.tool_calls, &step_out.tool_results);
                for res in &step_out.tool_results {
                    state.record_edited_paths(&res.output.edited_paths);
                    if !res.output.edited_paths.is_empty() {
                        state.acted = true;
                    }
                }
                if !state.acted {
                    for call in &step_out.tool_calls {
                        if ctx
                            .registry
                            .get(&call.name)
                            .is_some_and(|t| {
                                t.effect_class(&call.arguments) == ToolEffectClass::Mutating
                            })
                        {
                            state.acted = true;
                            break;
                        }
                    }
                }
                collect_lookahead_warnings(
                    &step_out.tool_calls,
                    &ctx.registry,
                    telemetry.tool_failures,
                    &mut lookahead_warnings,
                );
                for (call, res) in step_out.tool_calls.iter().zip(step_out.tool_results.iter()) {
                    telemetry.record_call();
                    let is_error = res.output.is_error;
                    if is_error {
                        telemetry.record_failure();
                    }
                    let is_mutating_edit = is_mutating_edit_tool(&call.name);
                    let is_verify =
                        is_verify_tool(&call.name, &call.arguments, res.output.verified_pass);
                    if let Some(reason) = stall_monitor.observe_tool_call(
                        &call.name,
                        &call.arguments,
                        is_error,
                        is_mutating_edit,
                        is_verify,
                    ) {
                        telemetry.record_intervention();
                        transcript.push(StallMonitor::escalation_message(&reason));
                        let reason_label = format!("{reason:?}");
                        for hook in &ctx.config.hooks {
                            match hook.on_stall(&ctx.session_id, &reason_label).await? {
                                HookDecision::Continue | HookDecision::ForceContinue(_) => {}
                                HookDecision::ModifyText(note) if !note.trim().is_empty() => {
                                    transcript.push(ChatMessage::user(note));
                                }
                                HookDecision::ModifyText(_) => {}
                                HookDecision::Deny(deny_reason) => {
                                    return Err(LoopError::InvalidState(format!(
                                        "on_stall hook aborted turn: {deny_reason}"
                                    )));
                                }
                            }
                        }
                    }
                }
                if !step_out.assistant_text.is_empty() {
                    state.last_assistant_text = step_out.assistant_text.clone();
                }

                sync_plan_from_store(
                    &ctx.store,
                    &ctx.session_id,
                    ctx.starting_step_seq,
                    &mut state.policy,
                )
                .await?;
                sync_goal_from_store(&ctx.store, &ctx.session_id, &mut state.policy).await?;

                evaluate_step_transition(&step_out, &mut state, &ctx, &stop_chain, transcript)
                    .await?
            }
        };

        match transition {
            StepTransition::NextStep => continue,
            StepTransition::VetoAndContinue(_reason) => continue,
            StepTransition::ContinueTruncated => {
                state.truncation_continues += 1;
                state.policy.push_reminder(
                    "turn.truncation_continue",
                    "Your previous response reached max_output_tokens. Continue directly from where you left off.",
                );
                continue;
            }
            StepTransition::RecoverOverflow => {
                if state.overflow_retries < ctx.config.max_overflow_retries {
                    state.overflow_retries += 1;
                    if let Some(adaptive) = state.adaptive_compaction.as_mut() {
                        adaptive.tighten();
                    }
                    let mut folded = compact_with_hooks(
                        &ctx.session_id,
                        ctx.epoch,
                        ctx.lcm,
                        transcript,
                        ctx.config.keep_recent_messages,
                        &ctx.store,
                        &ctx.bus,
                        &ctx.config.hooks,
                        &mut state,
                    )
                    .await?;
                    if folded.is_none() && transcript.len() > 1 {
                        folded = compact_with_hooks(
                            &ctx.session_id,
                            ctx.epoch,
                            ctx.lcm,
                            transcript,
                            1,
                            &ctx.store,
                            &ctx.bus,
                            &ctx.config.hooks,
                            &mut state,
                        )
                        .await?;
                    }
                    if folded.is_some() {
                        state.last_prompt_tokens = 0;
                    }
                    persist_session_state(&ctx.store, &ctx.session_id, state.step_seq, transcript)
                        .await?;
                    continue;
                }
                break TurnOutcome::BudgetExhausted {
                    reason: "context overflow persisted after compaction retries".to_owned(),
                };
            }
            StepTransition::Terminate(outcome) => break outcome,
        }
    };

    persist_session_state(&ctx.store, &ctx.session_id, state.step_seq, transcript).await?;

    let final_session_state = match &outcome {
        TurnOutcome::Completed => SessionState::Completed,
        TurnOutcome::Cancelled => SessionState::Idle,
        TurnOutcome::BudgetExhausted { .. } | TurnOutcome::Refused | TurnOutcome::Failed { .. } => {
            SessionState::Failed
        }
    };

    let version = ctx.belief.update(|snap| {
        snap.active_sessions.insert(
            ctx.session_id.clone(),
            SessionBelief {
                session_id: ctx.session_id.clone(),
                epoch: ctx.epoch,
                state: final_session_state,
                active_step: state.step_num,
                active_tools: Vec::new(),
                summary: (!state.last_assistant_text.is_empty())
                    .then(|| state.last_assistant_text.chars().take(160).collect()),
            },
        );
        snap.push_outcome(OutcomeSummary {
            session_id: ctx.session_id.clone(),
            epoch: ctx.epoch,
            outcome: outcome.clone(),
            ts_ms: now_ms(),
        });
    });

    ctx.bus
        .publish(
            &ctx.session_id,
            ctx.epoch,
            EventMsg::TurnFinished {
                outcome: outcome.clone(),
                usage: state.cumulative_usage,
            },
        )
        .await?;

    let terminal_activity = match &outcome {
        TurnOutcome::Completed => ActivityState::Completed,
        TurnOutcome::Cancelled => ActivityState::Cancelled,
        TurnOutcome::BudgetExhausted { .. } | TurnOutcome::Refused | TurnOutcome::Failed { .. } => {
            ActivityState::Failed
        }
    };
    ctx.bus
        .publish(
            &ctx.session_id,
            ctx.epoch,
            EventMsg::EntityActivity(EntityActivityEvent {
                entity_id,
                display_name,
                entity_type,
                activity: terminal_activity,
                task: None,
                timestamp_ms: now_ms(),
            }),
        )
        .await?;

    ctx.bus
        .publish(
            &ctx.session_id,
            ctx.epoch,
            EventMsg::BeliefUpdated { version },
        )
        .await?;

    let output_anomalies = if matches!(outcome, TurnOutcome::Completed) {
        classify_output_anomalies(&state.last_assistant_text)
    } else {
        Vec::new()
    };

    let decider = LocalHeuristicDecider;
    let decision_ctx = DecisionContext {
        recent_errors: telemetry.tool_failures,
        consecutive_stalls: telemetry.stall_interventions,
        unverified_edits: state.edited_paths.len(),
        screen_changed: None,
        action_destructive: false,
        text: state.last_assistant_text.clone(),
    };
    let needs_replan = decider
        .decide(&[DecisionQuestion::needs_replan()], &decision_ctx)
        .await
        .into_iter()
        .next()
        .and_then(|ans| ans.predicate)
        .unwrap_or(false);

    Ok(TurnResult {
        outcome,
        usage: state.cumulative_usage,
        steps_taken: state.step_num,
        next_step_seq: state.step_seq,
        final_text: state.last_assistant_text,
        transcript: transcript.clone(),
        safety: SafetyTelemetry::from_policy(&state.policy),
        verification_provenance: state.policy.verification_provenance.clone(),
        telemetry,
        output_anomalies,
        lookahead_warnings,
        needs_replan,
        acted: state.acted,
        claim_guard_triggered: state.policy.claim_guard_triggered,
        hidden_failure_surfaced: state.policy.hidden_failure_surfaced,
    })
}

fn collect_lookahead_warnings(
    tool_calls: &[ToolCall],
    registry: &ToolRegistry,
    recent_failures: u32,
    out: &mut Vec<String>,
) {
    if tool_calls.is_empty() {
        return;
    }

    let steps: Vec<LookaheadStep> = tool_calls
        .iter()
        .map(|call| {
            let is_mutating = is_mutating_edit_tool(&call.name)
                || registry.get(&call.name).is_some_and(|tool| {
                    tool.effect_class(&call.arguments) == ToolEffectClass::Mutating
                });
            let target_path = call
                .arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned);
            LookaheadStep {
                tool_name: call.name.clone(),
                is_mutating,
                target_path,
                has_rollback_snapshot: false,
            }
        })
        .collect();

    let mut record_verdict = |verdict: LookaheadVerdict| match verdict {
        LookaheadVerdict::Warn(msg) | LookaheadVerdict::RequireVerification(msg) => {
            out.push(msg);
        }
        LookaheadVerdict::Proceed => {}
    };

    if steps.len() == 1 {
        record_verdict(evaluate_two_step_branch(&steps[0], None, recent_failures));
    } else {
        for pair in steps.windows(2) {
            record_verdict(evaluate_two_step_branch(
                &pair[0],
                Some(&pair[1]),
                recent_failures,
            ));
        }
    }
}

async fn evaluate_step_transition(
    step_out: &StepOutcome,
    state: &mut TurnState,
    ctx: &TurnContext<'_>,
    stop_chain: &StopChain,
    transcript: &mut Vec<ChatMessage>,
) -> Result<StepTransition, LoopError> {
    match step_out.stop_reason {
        StopReason::ContextOverflow => return Ok(StepTransition::RecoverOverflow),
        StopReason::Refused => return Ok(StepTransition::Terminate(TurnOutcome::Refused)),
        StopReason::MaxTokens => {
            if state.truncation_continues < ctx.config.max_truncation_continues {
                return Ok(StepTransition::ContinueTruncated);
            }
            return Ok(StepTransition::Terminate(TurnOutcome::BudgetExhausted {
                reason: "max_truncation_continues exceeded".to_owned(),
            }));
        }
        StopReason::ToolUse => return Ok(StepTransition::NextStep),
        StopReason::EndTurn => {}
    }

    if !step_out.tool_calls.is_empty() {
        return Ok(StepTransition::NextStep);
    }

            let steers = drain_steers_into_transcript(&ctx.store, &ctx.session_id, transcript).await?;
    if let Some(last) = steers.last() {
        state.policy.last_user_prompt = Some(last.clone());
        let conversational = ctx
            .config
            .hooks
            .iter()
            .any(|hook| hook.is_conversational(&ctx.session_id));
        state.policy.apply_intent(classify_intent_for(last, conversational));
    }
    if !steers.is_empty() {
        return Ok(StepTransition::NextStep);
    }

    run_goal_check_if_needed(state, ctx).await?;

    match stop_chain
        .evaluate(
            &step_out.assistant_text,
            &mut state.policy,
            ctx.verify_runner,
            &ctx.workspace_root,
        )
        .await?
    {
        StopDecision::Veto { gate, reason } => {
            ctx.bus
                .publish(
                    &ctx.session_id,
                    ctx.epoch,
                    EventMsg::StopVetoed {
                        gate: gate.as_str().to_owned(),
                        reason: reason.clone(),
                    },
                )
                .await?;
            Ok(StepTransition::VetoAndContinue(reason))
        }
        StopDecision::Allow => {
            if ctx.config.max_stop_hook_blocks > 0
                && state.policy.veto_count < stop_chain.max_vetoes
            {
                let stop_hook_active = state.stop_hook_blocks > 0;
                for hook in &ctx.config.hooks {
                    match hook
                        .on_stop_with_active(
                            &ctx.session_id,
                            &step_out.assistant_text,
                            &state.policy,
                            stop_hook_active,
                        )
                        .await?
                    {
                        HookDecision::Continue => {}
                        HookDecision::ModifyText(text) => {
                            state.last_assistant_text = text;
                        }
                        HookDecision::ForceContinue(reason) | HookDecision::Deny(reason) => {
                            if state.stop_hook_blocks >= ctx.config.max_stop_hook_blocks {
                                // Cap reached: let the stop through instead of looping forever.
                                state.stop_hook_blocks = 0;
                                break;
                            }
                            state.stop_hook_blocks += 1;
                            state.policy.record_veto(reason.clone());
                            ctx.bus
                                .publish(
                                    &ctx.session_id,
                                    ctx.epoch,
                                    EventMsg::StopVetoed {
                                        gate: "hook_on_stop".to_owned(),
                                        reason: reason.clone(),
                                    },
                                )
                                .await?;
                            return Ok(StepTransition::VetoAndContinue(reason));
                        }
                    }
                }
                state.stop_hook_blocks = 0;
            }
            if state.policy.veto_count < stop_chain.max_vetoes {
                let critic_applies = state.policy.task_class.runs_completion_critic()
                    || !state.edited_paths.is_empty();
                if critic_applies && let Some(critic) = &ctx.config.critic {
                    let verdict = critic
                        .review(CriticRequest {
                            session_id: &ctx.session_id,
                            workspace_root: &ctx.workspace_root,
                            assistant_text: &state.last_assistant_text,
                            edited_paths: &state.edited_paths,
                            lease: &ctx.lease,
                            store: &ctx.store,
                            bus: &ctx.bus,
                            belief: &ctx.belief,
                            provider: ctx.provider,
                            cancel: &ctx.cancel,
                        })
                        .await?;
                    if let CriticVerdict::Reject { reasons } = verdict {
                        let reason = if reasons.is_empty() {
                            "completion critic rejected the final reply".to_owned()
                        } else {
                            format!(
                                "completion critic rejected the final reply: {}",
                                reasons.join("; ")
                            )
                        };
                        state.policy.record_veto(reason.clone());
                        ctx.bus
                            .publish(
                                &ctx.session_id,
                                ctx.epoch,
                                EventMsg::StopVetoed {
                                    gate: "critic_rejected".to_owned(),
                                    reason: reason.clone(),
                                },
                            )
                            .await?;
                        return Ok(StepTransition::VetoAndContinue(reason));
                    }
                }
            }
            match check_claim_vs_execution(&state.last_assistant_text, &state.policy) {
                ClaimGuardOutcome::Ok => {}
                ClaimGuardOutcome::UnverifiedActionClaim => {
                    if state.policy.claim_guard_retries == 0
                        && !ctx.registry.active_tool_specs().is_empty()
                        && state.policy.veto_count < stop_chain.max_vetoes
                    {
                        state.policy.claim_guard_retries = 1;
                        state.policy.require_tool_choice_next_step = true;
                        let reason =
                            "assistant claimed an action occurred without any verified tool call"
                                .to_owned();
                        state.policy.push_reminder(
                            "policy.claim_guard",
                            "[System Guard] Your previous response claimed an action occurred, but no tool ran. Call the appropriate tool now, or if no tool fits, state plainly that the action has not been done.",
                        );
                        state.policy.record_veto(reason.clone());
                        ctx.bus
                            .publish(
                                &ctx.session_id,
                                ctx.epoch,
                                EventMsg::StopVetoed {
                                    gate: "claim_vs_execution".to_owned(),
                                    reason: reason.clone(),
                                },
                            )
                            .await?;
                        return Ok(StepTransition::VetoAndContinue(reason));
                    }
                    state.policy.claim_guard_triggered = true;
                    state.last_assistant_text =
                        "I haven't done that — no tool ran. Please state the action directly or try again."
                            .to_owned();
                }
                ClaimGuardOutcome::HiddenFailure { failure_summary } => {
                    state.policy.hidden_failure_surfaced = true;
                    if state.policy.verified_tool_calls == 0 {
                        state.last_assistant_text =
                            format!("I couldn't do that. {failure_summary}");
                    } else {
                        let base = state.last_assistant_text.trim_end();
                        state.last_assistant_text = if base.is_empty() {
                            format!("One part didn't work: {failure_summary}")
                        } else {
                            format!("{base}\n\nNote: one part didn't work: {failure_summary}")
                        };
                    }
                }
            }
            Ok(StepTransition::Terminate(TurnOutcome::Completed))
        }
    }
}

async fn run_goal_check_if_needed(
    state: &mut TurnState,
    ctx: &TurnContext<'_>,
) -> Result<(), LoopError> {
    let Some(check) = state
        .policy
        .active_goal
        .as_ref()
        .filter(|goal| matches!(goal.status(), crate::goal::GoalStatus::Active))
        .and_then(|goal| goal.check())
        .map(str::to_owned)
    else {
        return Ok(());
    };
    let already_attested = state.policy.active_goal.as_ref().is_some_and(|goal| {
        matches!(
            goal.verification(),
            Some(crate::goal::GoalVerification::Passed)
        ) && goal
            .verification_provenance()
            .is_some_and(|provenance| provenance.passed && provenance.check == check)
    });
    if already_attested {
        return Ok(());
    }
    let unchanged_failed = matches!(
        state
            .policy
            .active_goal
            .as_ref()
            .map(|goal| goal.verification()),
        Some(Some(crate::goal::GoalVerification::Failed))
    ) && state.policy.goal_check_attempt.as_ref()
        == Some(&(check.clone(), state.edited_paths.len()));
    if unchanged_failed {
        return Ok(());
    }
    let Some(runner) = ctx.config.goal_check_runner.as_ref() else {
        return Ok(());
    };
    let result = runner.run_goal_check(&ctx.workspace_root, &check).await;
    let Some(mut stored) = crate::goal::load_session_goal(&ctx.store, &ctx.session_id).await?
    else {
        return Ok(());
    };
    if !matches!(stored.status(), crate::goal::GoalStatus::Active) {
        return Ok(());
    }
    let (verification, summary) = match result {
        Ok(res) if res.passed && !res.skipped => {
            (crate::goal::GoalVerification::Passed, res.summary)
        }
        Ok(res) if res.skipped => (crate::goal::GoalVerification::Skipped, res.summary),
        Ok(res) => (crate::goal::GoalVerification::Failed, res.summary),
        Err(err) => (
            crate::goal::GoalVerification::Failed,
            format!("goal check could not run: {err}"),
        ),
    };
    let passed = matches!(verification, crate::goal::GoalVerification::Passed);
    let provenance = crate::goal::GoalVerificationProvenance {
        checker: runner.checker_identity().to_owned(),
        check: check.clone(),
        passed,
        summary,
        checked_at_ms: now_ms(),
    };
    let epoch = stored.epoch();
    if stored
        .record_harness_verification(epoch, verification, provenance)
        .is_ok()
    {
        crate::goal::save_session_goal(&ctx.store, &ctx.session_id, &stored).await?;
        state.policy.active_goal = Some(stored);
    }
    state.policy.goal_check_attempt = Some((check, state.edited_paths.len()));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn compact_with_hooks(
    session_id: &str,
    epoch: u64,
    lcm: &LcmManager,
    transcript: &mut Vec<ChatMessage>,
    keep_recent: usize,
    store: &KernelStore,
    bus: &EventBus,
    hooks: &[Arc<dyn LoopHook>],
    state: &mut TurnState,
) -> Result<Option<LcmNodeRecord>, LoopError> {
    for hook in hooks {
        if let HookDecision::Deny(_) = hook.on_pre_compact(session_id, transcript).await? {
            return Ok(None);
        }
    }

    let maybe_node = lcm
        .fold_oldest(session_id, epoch, transcript, keep_recent, store, bus)
        .await?;

    if let Some(ref node) = maybe_node {
        state.has_compacted = true;
        if !state.edited_paths.is_empty() {
            state.policy.recently_edited_files = state.edited_paths.clone();
        }
        for hook in hooks {
            if let HookDecision::ModifyText(note) = hook.on_post_compact(session_id, node).await? {
                state
                    .policy
                    .push_reminder("hook.post_compact.modify_text", note);
            }
        }
    }

    Ok(maybe_node)
}

async fn persist_session_state(
    store: &KernelStore,
    session_id: &str,
    next_step_seq: u64,
    transcript: &[ChatMessage],
) -> Result<(), LoopError> {
    // Strip image payloads from the persisted copy only. The live `transcript` keeps them
    // so remaining steps of the active turn can still see attached screenshots.
    let persisted = transcript_without_images(transcript);
    let transcript_json = serde_json::to_string(&persisted)?;
    store
        .save_session_state(session_id, next_step_seq, &transcript_json, now_ms())
        .await?;
    Ok(())
}

async fn sync_plan_from_store(
    store: &KernelStore,
    session_id: &str,
    turn_start_step_seq: u64,
    policy: &mut TurnPolicyState,
) -> Result<(), LoopError> {
    policy.active_plan = None;
    policy.plan_incomplete = false;
    policy.plan_document = None;

    let doc_tuples = store
        .query_tuples("plans", Some("plan_doc"), now_ms())
        .await?;
    let expected_doc_id = format!("plan-doc-{session_id}");
    let latest_doc = doc_tuples
        .into_iter()
        .filter(|t| {
            t.owner == session_id
                || t.id == expected_doc_id
                || t.payload.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
        })
        .filter(|t| {
            t.payload
                .get("step_seq")
                .and_then(|v| v.as_u64())
                .is_some_and(|seq| seq > turn_start_step_seq)
        })
        .max_by_key(|t| {
            let seq = t
                .payload
                .get("step_seq")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            (t.created_ms, seq)
        });
    if let Some(tuple) = latest_doc
        && let Some(document) = tuple
            .payload
            .get("document")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|document| !document.is_empty())
    {
        let mut document = document.to_owned();
        if document.chars().count() > MAX_PLAN_DOCUMENT_CHARS {
            document = document.chars().take(MAX_PLAN_DOCUMENT_CHARS).collect();
            document.push_str("\n... [truncated]");
        }
        policy.plan_document = Some(document);
    }

    let tuples = store.query_tuples("plans", Some("plan"), now_ms()).await?;
    let expected_id = format!("plan-{session_id}");
    let latest = tuples
        .into_iter()
        .filter(|t| {
            t.owner == session_id
                || t.id == expected_id
                || t.payload.get("session_id").and_then(|v| v.as_str()) == Some(session_id)
        })
        .filter(|t| {
            t.payload
                .get("step_seq")
                .and_then(|v| v.as_u64())
                .is_some_and(|seq| seq > turn_start_step_seq)
        })
        .max_by_key(|t| {
            let seq = t
                .payload
                .get("step_seq")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            (t.created_ms, seq)
        });

    let Some(tuple) = latest else {
        return Ok(());
    };
    let Some(steps) = tuple.payload.get("steps").and_then(|v| v.as_array()) else {
        return Ok(());
    };

    if steps.is_empty() {
        return Ok(());
    }

    let mut lines = Vec::with_capacity(steps.len());
    let mut incomplete = false;
    for step in steps {
        let id = step.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let title = step.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let status = step
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        let is_incomplete = matches!(status, "pending" | "in_progress");
        if is_incomplete {
            incomplete = true;
        }
        let box_mark = if is_incomplete { "[ ]" } else { "[x]" };
        lines.push(format!("- {box_mark} ({status}) {id}: {title}"));
    }

    policy.active_plan = Some(lines.join("\n"));
    policy.plan_incomplete = incomplete;
    Ok(())
}

const MAX_RESUME_CHARS: usize = 1400;
const MAX_PLAN_DOCUMENT_CHARS: usize = 8000;

async fn collect_open_tickets(store: &KernelStore) -> Result<Vec<String>, LoopError> {
    let tuples = store
        .query_tuples("tickets", Some("ticket"), now_ms())
        .await?;
    let mut tickets: Vec<(u64, String)> = Vec::new();
    for tuple in tuples {
        let status = tuple
            .payload
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("open");
        if status == "done" {
            continue;
        }
        let id = tuple
            .payload
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(&tuple.id);
        let title = tuple
            .payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if title.is_empty() {
            continue;
        }
        tickets.push((tuple.created_ms, format!("- {id} [{status}] {title}")));
    }
    tickets.sort_by_key(|ticket| std::cmp::Reverse(ticket.0));
    Ok(tickets.into_iter().take(3).map(|(_, line)| line).collect())
}

async fn build_session_resume_note(
    store: &KernelStore,
    session_id: &str,
    policy: &TurnPolicyState,
    hooks: &[Arc<dyn LoopHook>],
    last_user: &str,
) -> Result<Option<String>, LoopError> {
    let mut sections: Vec<String> = Vec::new();
    for hook in hooks {
        if let Some(hook_sections) = hook
            .session_resume_sections(session_id, last_user, 1)
            .await?
        {
            sections.extend(hook_sections);
        }
    }
    let ticket_lines = collect_open_tickets(store).await?;
    if !ticket_lines.is_empty() {
        sections.push(format!(
            "Open workspace tickets (check ticket.list for details):\n{}",
            ticket_lines.join("\n")
        ));
    }
    if let Some(goal) = policy.active_goal.as_ref() {
        sections.push(format!(
            "[Active Goal]\n{}",
            crate::goal::format_goal_summary(goal)
        ));
    }
    if let Some(plan) = policy.active_plan.as_deref()
        && !plan.trim().is_empty()
    {
        sections.push(format!("[Active Plan]\n{plan}"));
    }
    if let Some(document) = policy.plan_document.as_deref()
        && !document.trim().is_empty()
    {
        sections.push(format!("[Plan Document]\n{document}"));
    }
    if sections.is_empty() {
        return Ok(None);
    }
    let mut note = format!("[Session Resume]\n{}", sections.join("\n"));
    if note.chars().count() > MAX_RESUME_CHARS {
        let bounded: String = note.chars().take(MAX_RESUME_CHARS).collect();
        note = format!("{bounded}\n... [resume truncated]");
    }
    Ok(Some(note))
}

async fn sync_goal_from_store(
    store: &KernelStore,
    session_id: &str,
    policy: &mut TurnPolicyState,
) -> Result<(), LoopError> {
    policy.active_goal = crate::goal::load_session_goal(store, session_id).await?;
    Ok(())
}

async fn consume_goal_step(
    store: &KernelStore,
    session_id: &str,
    policy: &mut TurnPolicyState,
) -> Result<Option<String>, LoopError> {
    let Some(goal) = policy.active_goal.as_mut() else {
        return Ok(None);
    };
    if !matches!(goal.status(), crate::goal::GoalStatus::Active) {
        return Ok(None);
    }
    let epoch = goal.epoch();
    match goal.consume_step(epoch) {
        Ok(()) => {
            crate::goal::save_session_goal(store, session_id, goal).await?;
            Ok(None)
        }
        Err(crate::goal::GoalError::BudgetExhausted { limit, used }) => {
            let epoch = goal.epoch();
            let _ = goal.mark_failed(epoch);
            crate::goal::save_session_goal(store, session_id, goal).await?;
            Ok(Some(format!("goal step budget exhausted ({used}/{limit})")))
        }
        Err(err) => Ok(Some(format!("goal step could not be consumed: {err}"))),
    }
}

async fn drain_steers_into_transcript(
    store: &KernelStore,
    session_id: &str,
    transcript: &mut Vec<ChatMessage>,
) -> Result<Vec<String>, LoopError> {
    const LEASE_MS: u64 = 30_000;
    let claimant = format!("loop-turn:{session_id}");
    let mut drained = Vec::new();
    while let Some(item) = store
        .claim_next_inbox_filtered(
            session_id,
            Some(DeliveryMode::Steer),
            &claimant,
            LEASE_MS,
            now_ms(),
        )
        .await?
    {
        transcript.push(ChatMessage::user(format!("[Steer]: {}", item.text)));
        store
            .settle_claimed_inbox(&item.id, &claimant, true)
            .await?;
        drained.push(item.text);
    }
    Ok(drained)
}

fn max_steps_reached(step_num: u32, max_steps: u32) -> bool {
    step_num >= max_steps
}

const STEP_BUDGET_CONTINUATION_PROMPT: &str = "[Step budget] You reached the step limit for this \
window and were continued automatically. Do not repeat completed work; resume from where you \
stopped and finish the task.";

/// Total step budget available to a turn, including granted continuation windows.
fn effective_step_budget(state: &TurnState, config: &TurnPolicyConfig) -> u32 {
    config
        .max_steps
        .saturating_mul(state.step_continuations.saturating_add(1))
}

/// A continuation is granted only when the configured allowance is not exhausted and at least
/// one step ran since the previous boundary (so a turn that made progress keeps going).
fn step_budget_continuation_allowed(state: &TurnState, config: &TurnPolicyConfig) -> bool {
    state.step_continuations < config.max_budget_continuations
        && state.step_num > state.last_continuation_step
        && state.step_num > 0
}

fn update_session_belief(
    belief: &SharedBeliefStore,
    session_id: &str,
    epoch: u64,
    state: SessionState,
    active_step: u32,
    summary: Option<String>,
) {
    belief.update(|snap| {
        snap.active_sessions.insert(
            session_id.to_owned(),
            SessionBelief {
                session_id: session_id.to_owned(),
                epoch,
                state,
                active_step,
                active_tools: Vec::new(),
                summary,
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;
    use crate::streaming_executor::ExecutedToolResult;
    use crate::tool::ToolOutput;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "shell.run".to_owned(),
            arguments: serde_json::json!({"command": "pwd"}),
        }
    }

    fn result(call: &ToolCall, output: ToolOutput) -> ExecutedToolResult {
        ExecutedToolResult {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            output,
            duration_ms: 0,
            artifact_uri: None,
            from_effect_log: false,
            aborted: false,
        }
    }

    #[test]
    fn safety_telemetry_explicitly_reports_when_no_signal_fired() {
        let config = TurnPolicyConfig::default();
        let state = TurnPolicyState::from_config(&config);
        let telemetry = SafetyTelemetry::from_policy(&state);
        let json = telemetry.to_json();

        assert_eq!(json["outcome"], "no_safety_signal");
        assert_eq!(json["stuck_signal_counts"]["repeating_action"], 0);
        assert_eq!(
            json["stuck_signal_counts"]["unchanged_verified_progress"],
            0
        );
        assert_eq!(json["veto_reasons"], serde_json::json!([]));
    }

    #[test]
    fn safety_telemetry_reports_stuck_counts_and_keeps_veto_reasons() {
        let config = TurnPolicyConfig::default();
        let mut state = TurnPolicyState::from_config(&config);
        let repeated = call("1");
        for output in ["one", "two", "three"] {
            state.observe_tool_results(
                std::slice::from_ref(&repeated),
                &[result(&repeated, ToolOutput::ok(output))],
            );
        }
        state.record_veto("operator denied completion".to_owned());
        state.clear_step_nudges();

        let telemetry = SafetyTelemetry::from_policy(&state);
        let json = telemetry.to_json();
        assert_eq!(json["outcome"], "safety_signal_fired");
        assert_eq!(json["stuck_signal_counts"]["repeating_action"], 1);
        assert_eq!(
            json["veto_reasons"],
            serde_json::json!(["operator denied completion"])
        );
    }

    #[test]
    fn the_hard_max_steps_wall_stops_at_the_configured_limit() {
        assert!(!max_steps_reached(2, 3));
        assert!(max_steps_reached(3, 3));
        assert!(max_steps_reached(4, 3));
    }

    #[test]
    fn step_budget_continuation_extends_budget_only_with_progress_and_allowance() {
        let config = TurnPolicyConfig {
            max_steps: 3,
            max_budget_continuations: 2,
            ..Default::default()
        };
        let mut state = TurnState::new("ses", 1, 0, &config);
        assert_eq!(state.step_num, 0);
        assert!(!step_budget_continuation_allowed(&state, &config));

        state.step_num = 3;
        assert_eq!(effective_step_budget(&state, &config), 3);
        assert!(step_budget_continuation_allowed(&state, &config));

        state.step_continuations = 1;
        state.last_continuation_step = 3;
        assert_eq!(effective_step_budget(&state, &config), 6);
        // No progress since the last boundary: do not continue again.
        assert!(!step_budget_continuation_allowed(&state, &config));

        state.step_num = 6;
        assert!(step_budget_continuation_allowed(&state, &config));
        state.step_continuations = 2;
        state.last_continuation_step = 6;
        state.step_num = 9;
        assert!(!step_budget_continuation_allowed(&state, &config));
        assert_eq!(effective_step_budget(&state, &config), 9);

        let disabled = TurnPolicyConfig {
            max_steps: 3,
            max_budget_continuations: 0,
            ..Default::default()
        };
        let mut fresh = TurnState::new("ses", 1, 0, &disabled);
        fresh.step_num = 3;
        assert!(!step_budget_continuation_allowed(&fresh, &disabled));
    }

    #[tokio::test]
    async fn open_tickets_become_a_bounded_turn_start_reminder() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .put_tuple(vikram_kernel::BlackboardTuple {
                id: "tkt-1".into(),
                space: "tickets".into(),
                kind: "ticket".into(),
                payload: serde_json::json!({
                    "id": "tkt-1",
                    "title": "Fix flaky test",
                    "status": "open"
                }),
                owner: "ses".into(),
                expires_ms: i64::MAX as u64,
                created_ms: now_ms(),
            })
            .await
            .unwrap();
        store
            .put_tuple(vikram_kernel::BlackboardTuple {
                id: "tkt-done".into(),
                space: "tickets".into(),
                kind: "ticket".into(),
                payload: serde_json::json!({
                    "id": "tkt-done",
                    "title": "Already finished",
                    "status": "done"
                }),
                owner: "ses".into(),
                expires_ms: i64::MAX as u64,
                created_ms: now_ms(),
            })
            .await
            .unwrap();

        let config = TurnPolicyConfig::default();
        let mut policy = TurnPolicyState::from_config(&config);
        policy.active_plan = Some("- [ ] (open) p1: Ship it".to_owned());
        let note = build_session_resume_note(&store, "ses", &policy, &[], "")
            .await
            .unwrap()
            .expect("resume note");
        assert!(note.contains("[Session Resume]"), "{note}");
        assert!(
            note.contains("tkt-1") && note.contains("Fix flaky test"),
            "{note}"
        );
        assert!(!note.contains("tkt-done"), "{note}");
        assert!(
            note.contains("[Active Plan]") && note.contains("Ship it"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn plan_from_a_previous_turn_does_not_leak_into_a_new_turn() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let mut policy = TurnPolicyState::from_config(&TurnPolicyConfig::default());

        store
            .put_tuple(vikram_kernel::BlackboardTuple {
                id: "plan-ses-plan".into(),
                space: "plans".into(),
                kind: "plan".into(),
                payload: serde_json::json!({
                    "session_id": "ses-plan",
                    "step_seq": 1,
                    "steps": [{ "id": "p1", "title": "Old step", "status": "in_progress" }]
                }),
                owner: "ses-plan".into(),
                expires_ms: i64::MAX as u64,
                created_ms: now_ms(),
            })
            .await
            .unwrap();

        policy.active_plan = Some("stale plan".into());
        policy.plan_incomplete = true;
        sync_plan_from_store(&store, "ses-plan", 1, &mut policy)
            .await
            .unwrap();
        assert!(policy.active_plan.is_none());
        assert!(!policy.plan_incomplete);

        store
            .put_tuple(vikram_kernel::BlackboardTuple {
                id: "plan-ses-plan".into(),
                space: "plans".into(),
                kind: "plan".into(),
                payload: serde_json::json!({
                    "session_id": "ses-plan",
                    "step_seq": 2,
                    "steps": [{ "id": "p2", "title": "New step", "status": "in_progress" }]
                }),
                owner: "ses-plan".into(),
                expires_ms: i64::MAX as u64,
                created_ms: now_ms(),
            })
            .await
            .unwrap();
        sync_plan_from_store(&store, "ses-plan", 1, &mut policy)
            .await
            .unwrap();
        assert!(policy.plan_incomplete);
        assert!(
            policy
                .active_plan
                .as_deref()
                .is_some_and(|plan| plan.contains("New step"))
        );
    }

    struct FlakyTestTool {
        remaining_failures: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::tool::Tool for FlakyTestTool {
        fn name(&self) -> &str {
            "test.flaky"
        }

        fn description(&self) -> &str {
            "Test tool that fails a fixed number of times before succeeding"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }

        fn effect_class(&self, _input: &serde_json::Value) -> crate::tool::ToolEffectClass {
            crate::tool::ToolEffectClass::PureRead
        }

        fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
            None
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: crate::tool::ToolContext,
        ) -> Result<ToolOutput, crate::tool::ToolError> {
            let prev =
                self.remaining_failures
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                        if v > 0 { Some(v - 1) } else { None }
                    });
            if prev.is_ok() {
                Ok(ToolOutput::error("simulated failure"))
            } else {
                Ok(ToolOutput::ok("recovered"))
            }
        }
    }

    #[tokio::test]
    async fn turn_telemetry_tracks_calls_failures_and_stall_interventions() {
        use crate::provider::{ProviderEvent, ScriptedProvider, ScriptedResponse, ToolCall};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();

        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(FlakyTestTool {
            remaining_failures: AtomicUsize::new(3),
        }));

        let assembler = ContextAssembler::new(vec![ChatMessage::system("test system")]);
        let mut cache_guard = PromptCacheGuard::new();
        let lcm = LcmManager::default();
        let locks = Arc::new(PathLockTable::new());
        let stamps = Arc::new(FileStampTracker::new());
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 3_600_000,
            None,
            vec![dir.path().to_path_buf()],
            true,
            3,
        );

        let failing_call = |id: &str| ToolCall {
            id: id.into(),
            name: "test.flaky".into(),
            arguments: serde_json::json!({"target": "same"}),
        };

        let provider = ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(failing_call("c1")),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(failing_call("c2")),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(failing_call("c3")),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "c4".into(),
                    name: "test.flaky".into(),
                    arguments: serde_json::json!({"target": "different"}),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("Done.".into()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]),
        ]);

        let mut transcript = vec![ChatMessage::user("run flaky tool")];
        let res = run_turn(
            TurnContext {
                session_id: "ses-telemetry".into(),
                epoch: 1,
                starting_step_seq: 0,
                workspace_root: dir.path().to_path_buf(),
                provider: &provider,
                registry,
                assembler: &assembler,
                cache_guard: &mut cache_guard,
                lcm: &lcm,
                store,
                bus,
                belief,
                locks,
                stamps,
                lease,
                cancel: CancellationToken::new(),
                config: TurnPolicyConfig::default(),
                verify_runner: None,
                auto_compact_override: None,
            },
            &mut transcript,
        )
        .await
        .unwrap();

        assert_eq!(res.outcome, TurnOutcome::Completed);
        assert_eq!(res.telemetry.tool_calls, 4);
        assert_eq!(res.telemetry.tool_failures, 3);
        assert_eq!(res.telemetry.stall_interventions, 1);
    }

    #[tokio::test]
    async fn completed_turn_captures_output_anomalies_for_secret_pattern() {
        use crate::provider::{ProviderEvent, ScriptedProvider, ScriptedResponse};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let registry = Arc::new(ToolRegistry::new());
        let assembler = ContextAssembler::new(vec![ChatMessage::system("test system")]);
        let mut cache_guard = PromptCacheGuard::new();
        let lcm = LcmManager::default();
        let locks = Arc::new(PathLockTable::new());
        let stamps = Arc::new(FileStampTracker::new());
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 3_600_000,
            None,
            vec![dir.path().to_path_buf()],
            true,
            3,
        );

        let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Here is the token: ghp_1234567890abcdefghijklmnop".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])]);

        let mut transcript = vec![ChatMessage::user("print token")];
        let res = run_turn(
            TurnContext {
                session_id: "ses-anomaly".into(),
                epoch: 1,
                starting_step_seq: 0,
                workspace_root: dir.path().to_path_buf(),
                provider: &provider,
                registry,
                assembler: &assembler,
                cache_guard: &mut cache_guard,
                lcm: &lcm,
                store,
                bus,
                belief,
                locks,
                stamps,
                lease,
                cancel: CancellationToken::new(),
                config: TurnPolicyConfig::default(),
                verify_runner: None,
                auto_compact_override: None,
            },
            &mut transcript,
        )
        .await
        .unwrap();

        assert_eq!(res.outcome, TurnOutcome::Completed);
        assert_eq!(res.output_anomalies.len(), 1);
        assert_eq!(
            res.output_anomalies[0].kind,
            crate::lookahead::AnomalyKind::GitHubToken
        );
        assert_eq!(res.output_anomalies[0].label, "github_token");
        assert_eq!(res.output_anomalies[0].line, 1);
    }

    struct MutatingTestTool;

    #[async_trait::async_trait]
    impl crate::tool::Tool for MutatingTestTool {
        fn name(&self) -> &str {
            "test.mutate"
        }

        fn description(&self) -> &str {
            "Test mutating tool"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }

        fn effect_class(&self, _input: &serde_json::Value) -> crate::tool::ToolEffectClass {
            crate::tool::ToolEffectClass::Mutating
        }

        fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
            input
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: crate::tool::ToolContext,
        ) -> Result<ToolOutput, crate::tool::ToolError> {
            Ok(ToolOutput::ok("mutated"))
        }
    }

    #[tokio::test]
    async fn step_with_two_mutating_tool_calls_populates_lookahead_warnings() {
        use crate::permissions::PermissionPosture;
        use crate::provider::{ProviderEvent, ScriptedProvider, ScriptedResponse, ToolCall};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();

        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(MutatingTestTool));

        let assembler = ContextAssembler::new(vec![ChatMessage::system("test system")]);
        let mut cache_guard = PromptCacheGuard::new();
        let lcm = LcmManager::default();
        let locks = Arc::new(PathLockTable::new());
        let stamps = Arc::new(FileStampTracker::new());
        let now = now_ms();
        let lease = CapabilityLease::new_root(
            now,
            now + 3_600_000,
            None,
            vec![dir.path().to_path_buf()],
            true,
            3,
        );

        let provider = ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "m1".into(),
                    name: "test.mutate".into(),
                    arguments: serde_json::json!({ "path": "a.txt" }),
                }),
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "m2".into(),
                    name: "test.mutate".into(),
                    arguments: serde_json::json!({ "path": "b.txt" }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("done".into()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]),
        ]);

        let config = TurnPolicyConfig {
            permissions: PermissionPosture::Auto,
            ..TurnPolicyConfig::default()
        };

        let mut transcript = vec![ChatMessage::user("mutate two files")];
        let res = run_turn(
            TurnContext {
                session_id: "ses-lookahead".into(),
                epoch: 1,
                starting_step_seq: 0,
                workspace_root: dir.path().to_path_buf(),
                provider: &provider,
                registry,
                assembler: &assembler,
                cache_guard: &mut cache_guard,
                lcm: &lcm,
                store,
                bus,
                belief,
                locks,
                stamps,
                lease,
                cancel: CancellationToken::new(),
                config,
                verify_runner: None,
                auto_compact_override: None,
            },
            &mut transcript,
        )
        .await
        .unwrap();

        assert_eq!(res.outcome, TurnOutcome::Completed);
        assert_eq!(res.lookahead_warnings.len(), 1);
        assert!(res.lookahead_warnings[0].contains("test.mutate"));
    }
}
