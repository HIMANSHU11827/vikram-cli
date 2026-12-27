//! Single reasoning + streaming tool execution step.

use crate::LoopError;
use crate::context::{ContextAssembler, PromptCacheGuard, VolatileContext};
use crate::locks::{FileStampTracker, PathLockTable};
use crate::permissions::PermissionPosture;
use crate::policy::{HookDecision, LoopHook};
use crate::provider::{
    ChatMessage, Provider, ProviderEvent, ProviderStreamHandle, ReasoningMode, RequestOptions,
    StopReason, ToolCall,
};
use crate::streaming_executor::{ExecutedToolResult, StreamingToolExecutor};
use crate::tool::{SessionApprovals, ToolOutput, ToolRegistry};
use futures_util::StreamExt;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    CapabilityLease, EventBus, EventMsg, KernelStore, SharedBeliefStore, TokenUsage,
};

#[derive(Debug, Clone)]
pub struct StepOutcome {
    pub assistant_text: String,
    pub thinking_text: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_results: Vec<ExecutedToolResult>,
    pub usage: TokenUsage,
    pub stop_reason: StopReason,
}

pub struct StepParams<'a> {
    pub session_id: &'a str,
    pub epoch: u64,
    pub step_num: u32,
    pub step_seq: u64,
    pub workspace_root: PathBuf,
    pub provider: &'a dyn Provider,
    pub registry: &'a Arc<ToolRegistry>,
    pub assembler: &'a ContextAssembler,
    pub cache_guard: &'a mut PromptCacheGuard,
    pub volatile: &'a VolatileContext,
    pub transcript: &'a mut Vec<ChatMessage>,
    pub store: &'a KernelStore,
    pub bus: &'a EventBus,
    pub belief: Option<&'a SharedBeliefStore>,
    pub locks: &'a Arc<PathLockTable>,
    pub stamps: &'a Arc<FileStampTracker>,
    pub lease: &'a CapabilityLease,
    pub approvals: Option<&'a SessionApprovals>,
    /// Whether calls run without a human. Independent of the confinement mode.
    pub permissions: PermissionPosture,
    /// Thinking / reasoning effort sent to the provider for this step.
    pub reasoning: ReasoningMode,
    pub hooks: &'a [Arc<dyn LoopHook>],
    pub cancel: &'a CancellationToken,
    pub deadline: Option<Instant>,
    pub stream_silence_timeout: std::time::Duration,
    pub max_output_tokens: u32,
    pub max_concurrency: usize,
}

/// Runs a single provider completion stream and executes emitted tools mid-stream.
pub async fn run_step(params: StepParams<'_>) -> Result<StepOutcome, LoopError> {
    run_step_with_options(params, RequestOptions::default()).await
}

/// Runs a single provider completion stream with explicit [`RequestOptions`]
/// (`tool_choice`, `response_format`, `failover_locked`).
pub async fn run_step_with_options(
    params: StepParams<'_>,
    options: RequestOptions,
) -> Result<StepOutcome, LoopError> {
    let active_tools = params.registry.active_tool_specs();
    let core_tools = params.registry.core_tool_specs();
    let mut req = params.assembler.assemble(
        params.session_id,
        params.transcript,
        params.volatile,
        active_tools,
        params.max_output_tokens,
    );
    req.reasoning = params.reasoning;

    for hook in params.hooks {
        match hook
            .on_pre_request(params.session_id, params.step_num, &mut req)
            .await?
        {
            HookDecision::Continue | HookDecision::ForceContinue(_) => {}
            HookDecision::ModifyText(note) => {
                let mut note = note;
                if note.chars().count() > 512 {
                    note = note.chars().take(512).collect();
                }
                if !note.trim().is_empty() {
                    req.volatile_suffix.push(ChatMessage::user(note));
                }
            }
            HookDecision::Deny(reason) => {
                return Err(LoopError::InvalidState(format!(
                    "pre_request hook denied: {reason}"
                )));
            }
        }
    }

    let _cache_break = params
        .cache_guard
        .check_and_emit(
            params.step_num,
            &req.prefix,
            &core_tools,
            params.session_id,
            params.epoch,
            params.bus,
        )
        .await?;

    let stream_cancel = params.cancel.child_token();
    let mut stream = ProviderStreamHandle::new(
        params
            .provider
            .stream_with_options(req, options, stream_cancel.clone())
            .await?,
        stream_cancel,
    );

    let mut executor = StreamingToolExecutor::new(
        params.session_id,
        params.epoch,
        params.step_seq,
        params.workspace_root,
        params.registry.clone(),
        params.store.clone(),
        params.bus.clone(),
        params.locks.clone(),
        params.stamps.clone(),
        params.lease.clone(),
        params.cancel.clone(),
        params.max_concurrency,
    );
    if let Some(approvals) = params.approvals {
        executor = executor.with_approvals(approvals.clone());
    }
    executor = executor.with_permissions(params.permissions);
    if let Some(belief) = params.belief {
        executor = executor.with_belief(belief.clone());
    }
    if !params.hooks.is_empty() {
        executor = executor.with_hooks(params.hooks.to_vec());
    }

    let mut assistant_text = String::new();
    let mut thinking_text = String::new();
    let mut tool_calls = Vec::new();
    let mut rejected_outputs: Vec<Option<String>> = Vec::new();
    let mut usage = TokenUsage::default();
    let mut stop_reason: Option<StopReason> = None;
    let silence = tokio::time::sleep(params.stream_silence_timeout);
    tokio::pin!(silence);

    loop {
        let turn_deadline = async {
            match params.deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = params.cancel.cancelled() => {
                stream.close();
                executor.abort_all().await;
                clear_active_tools(params.belief, params.session_id);
                return Err(LoopError::Cancelled);
            }
            _ = turn_deadline => {
                stream.close();
                preserve_partial_text(params.transcript, &assistant_text);
                executor.abort_all().await;
                clear_active_tools(params.belief, params.session_id);
                return Err(LoopError::Timeout("turn deadline exceeded".to_owned()));
            }
            _ = &mut silence => {
                stream.close();
                preserve_partial_text(params.transcript, &assistant_text);
                executor.abort_all().await;
                clear_active_tools(params.belief, params.session_id);
                return Err(LoopError::Timeout(format!(
                    "provider stream silent for {}ms",
                    params.stream_silence_timeout.as_millis()
                )));
            }
            maybe_item = stream.next() => {
                match maybe_item {
                    Some(Ok(event)) => {
                        silence.as_mut().reset(
                            Instant::now() + params.stream_silence_timeout,
                        );
                        match event {
                            ProviderEvent::TextDelta(delta) => {
                                assistant_text.push_str(&delta);
                                params.bus.publish(
                                    params.session_id,
                                    params.epoch,
                                    EventMsg::TextDelta { text: delta },
                                ).await?;
                                let _ = executor.drain_completed();
                            }
                            ProviderEvent::ThinkingDelta(delta) => {
                                thinking_text.push_str(&delta);
                                params.bus.publish(
                                    params.session_id,
                                    params.epoch,
                                    EventMsg::ThinkingDelta { text: delta },
                                ).await?;
                                let _ = executor.drain_completed();
                            }
                            ProviderEvent::ToolCallComplete(call) => {
                                tool_calls.push(call.clone());
                                rejected_outputs.push(None);
                                executor.enqueue(call).await;
                                let _ = executor.drain_completed();
                            }
                            ProviderEvent::ToolCallRejected { call, content } => {
                                tool_calls.push(call);
                                rejected_outputs.push(Some(content));
                            }
                            ProviderEvent::Finished { stop_reason: sr, usage: u } => {
                                stop_reason = Some(sr);
                                usage = u;
                                break;
                            }
                        }
                    }
                    Some(Err(err)) => {
                        stream.close();
                        preserve_partial_text(params.transcript, &assistant_text);
                        executor.abort_all().await;
                        clear_active_tools(params.belief, params.session_id);
                        return Err(LoopError::Provider(err));
                    }
                    None => {
                        break;
                    }
                }
            }
        }
    }

    stream.close();

    if params.cancel.is_cancelled() {
        executor.abort_all().await;
        clear_active_tools(params.belief, params.session_id);
        return Err(LoopError::Cancelled);
    }

    let raw_results = if let Some(deadline) = params.deadline {
        match tokio::time::timeout_at(deadline, executor.finish_all()).await {
            Ok(results) => results,
            Err(_) => {
                clear_active_tools(params.belief, params.session_id);
                return Err(LoopError::Timeout("turn deadline exceeded".to_owned()));
            }
        }
    } else {
        executor.finish_all().await
    };
    clear_active_tools(params.belief, params.session_id);

    let mut runnable_results = raw_results.into_iter();
    let tool_results: Vec<ExecutedToolResult> = tool_calls
        .iter()
        .zip(rejected_outputs)
        .map(|(call, rejection)| {
            if let Some(content) = rejection {
                ExecutedToolResult {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    output: ToolOutput::error(content),
                    duration_ms: 0,
                    artifact_uri: None,
                    from_effect_log: false,
                    aborted: false,
                }
            } else {
                runnable_results
                    .next()
                    .unwrap_or_else(|| ExecutedToolResult {
                        call_id: call.id.clone(),
                        tool: call.name.clone(),
                        output: ToolOutput::error("tool execution result missing"),
                        duration_ms: 0,
                        artifact_uri: None,
                        from_effect_log: false,
                        aborted: true,
                    })
            }
        })
        .collect();
    let resolved_stop = stop_reason.unwrap_or({
        if tool_calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        }
    });

    for hook in params.hooks {
        if let HookDecision::Deny(reason) = hook
            .on_post_model(
                params.session_id,
                params.step_num,
                &assistant_text,
                &tool_calls,
                resolved_stop,
            )
            .await?
        {
            return Err(LoopError::InvalidState(format!(
                "post_model hook denied: {reason}"
            )));
        }
    }

    if !matches!(
        resolved_stop,
        StopReason::ContextOverflow | StopReason::Refused
    ) {
        if !assistant_text.is_empty() || !tool_calls.is_empty() {
            params.transcript.push(ChatMessage::assistant_tool_calls(
                assistant_text.clone(),
                tool_calls.clone(),
            ));
        }
        for res in &tool_results {
            params
                .transcript
                .push(ChatMessage::tool_result(&res.call_id, &res.output.text));
        }
    }

    Ok(StepOutcome {
        assistant_text,
        thinking_text,
        tool_calls,
        tool_results,
        usage,
        stop_reason: resolved_stop,
    })
}

/// Keeps assistant text that was already streamed to the user when a step fails
/// mid-stream, so a retry or the next turn does not drop what the user has seen.
fn preserve_partial_text(transcript: &mut Vec<ChatMessage>, assistant_text: &str) {
    if !assistant_text.trim().is_empty() {
        transcript.push(ChatMessage::assistant(assistant_text));
    }
}

fn clear_active_tools(belief: Option<&SharedBeliefStore>, session_id: &str) {
    if let Some(store) = belief {
        store.update(|snap| {
            if let Some(sess) = snap.active_sessions.get_mut(session_id) {
                sess.active_tools.clear();
            }
        });
    }
}

#[cfg(test)]
mod partial_text_tests {
    use super::*;
    use crate::provider::Role;

    #[test]
    fn preserve_partial_text_appends_non_empty_assistant_text() {
        let mut transcript = vec![ChatMessage::user("hello")];
        preserve_partial_text(&mut transcript, "   ");
        assert_eq!(transcript.len(), 1);
        preserve_partial_text(&mut transcript, "partial answer");
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[1].role, Role::Assistant);
        assert_eq!(transcript[1].content, "partial answer");
    }
}
