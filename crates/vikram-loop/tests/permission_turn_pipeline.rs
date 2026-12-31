use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    ApprovalDecision, CapabilityLease, Event, EventBus, EventMsg, KernelStore, Op,
    SharedBeliefStore, Submission, TokenUsage, TurnOutcome, now_ms,
};
use vikram_loop::{
    ChatMessage, ContextAssembler, CoordinatorConfig, LcmManager, PermissionPolicy,
    PermissionPosture, PermissionRule, PromptCacheGuard, ProviderEvent, SavedPermissionStore,
    ScriptedProvider, ScriptedResponse, SessionCoordinator, StopReason, Tool, ToolCall,
    ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry, TurnContext,
    TurnPolicyConfig, TurnPolicyState, run_turn,
};

fn permissive_lease(workspace: PathBuf) -> CapabilityLease {
    let now = now_ms();
    CapabilityLease::new_root(now, now + 3_600_000, None, vec![workspace], true, 3)
}

struct RecordingShellTool {
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for RecordingShellTool {
    fn name(&self) -> &str {
        "shell.echo"
    }

    fn description(&self) -> &str {
        "Shell test tool recording executions"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::IdempotentDryRun
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    fn is_shell(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        let command = input
            .get("command")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        Ok(ToolOutput::ok(format!("ran: {command}")))
    }
}

fn shell_call(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "shell.echo".into(),
        arguments: serde_json::json!({ "command": command }),
    }
}

fn tool_then_end(call_id: &str, command: &str, final_text: &str) -> Vec<ScriptedResponse> {
    vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(shell_call(call_id, command)),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta(final_text.into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]
}

async fn next_approval_request(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
) -> (String, String, String) {
    loop {
        let ev = rx.recv().await.expect("event bus open");
        if let EventMsg::ApprovalRequested {
            request_id,
            tool,
            preview,
        } = ev.msg
        {
            return (request_id, tool, preview);
        }
    }
}

async fn submit_prompt(coord: &SessionCoordinator, id: &str, session_id: &str, text: &str) {
    coord
        .submit(Submission {
            id: id.into(),
            session_id: session_id.into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: text.into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn turn_policy_config_propagates_permission_rules_to_step_executor() {
    // Allow rule settles AcceptEdits' shell ask without invoking approval.
    let allow_policy = PermissionPolicy::from_rule(PermissionRule::allow("bash", "echo *"));
    let config = TurnPolicyConfig {
        permissions: PermissionPosture::AcceptEdits,
        permission_policy: Some(allow_policy.clone()),
        ..Default::default()
    };
    assert_eq!(
        TurnPolicyState::from_config(&config).permission_policy,
        allow_policy,
        "TurnPolicyState must carry the ordered policy into every step"
    );

    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let executions = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(RecordingShellTool {
        executions: executions.clone(),
    }));
    let provider = ScriptedProvider::new(tool_then_end("p1", "echo hi", "allow done"));
    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("run echo")];

    let result = run_turn(
        TurnContext {
            session_id: "ses-pipeline-allow".into(),
            epoch: 1,
            starting_step_seq: 0,
            workspace_root: dir.path().to_path_buf(),
            provider: &provider,
            registry: registry.clone(),
            assembler: &assembler,
            cache_guard: &mut cache_guard,
            lcm: &lcm,
            store: store.clone(),
            bus: bus.clone(),
            belief: belief.clone(),
            locks: Arc::new(vikram_loop::PathLockTable::new()),
            stamps: Arc::new(vikram_loop::FileStampTracker::new()),
            lease: permissive_lease(dir.path().to_path_buf()),
            cancel: CancellationToken::new(),
            config: config.clone(),
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(result.outcome, TurnOutcome::Completed);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    let events = store.list_events("ses-pipeline-allow", 0).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::ApprovalRequested { .. })),
        "matching turn rule must not raise an approval request"
    );
    store.shutdown().await.unwrap();

    // Deny rule overrides the Bypass posture in the same turn pipeline.
    let deny_policy = PermissionPolicy::from_rule(PermissionRule::deny("bash", "git *"));
    let config = TurnPolicyConfig {
        permissions: PermissionPosture::Bypass,
        permission_policy: Some(deny_policy.clone()),
        ..Default::default()
    };
    assert_eq!(
        TurnPolicyState::from_config(&config).permission_policy,
        deny_policy
    );
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let executions = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(RecordingShellTool {
        executions: executions.clone(),
    }));
    let provider = ScriptedProvider::new(tool_then_end("p2", "git status", "deny done"));
    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("run git")];

    let result = run_turn(
        TurnContext {
            session_id: "ses-pipeline-deny".into(),
            epoch: 1,
            starting_step_seq: 0,
            workspace_root: dir.path().to_path_buf(),
            provider: &provider,
            registry,
            assembler: &assembler,
            cache_guard: &mut cache_guard,
            lcm: &lcm,
            store: store.clone(),
            bus,
            belief,
            locks: Arc::new(vikram_loop::PathLockTable::new()),
            stamps: Arc::new(vikram_loop::FileStampTracker::new()),
            lease: permissive_lease(dir.path().to_path_buf()),
            cancel: CancellationToken::new(),
            config,
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(result.outcome, TurnOutcome::Completed);
    assert_eq!(
        executions.load(Ordering::SeqCst),
        0,
        "deny rule must prevent execution even under Bypass"
    );
    assert!(
        result
            .transcript
            .iter()
            .any(|message| message.content.contains("denied by permission rule")),
        "denial must be surfaced in the turn transcript: {:?}",
        result.transcript
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn coordinator_re_evaluates_rules_against_updated_posture_between_turns() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let executions = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(RecordingShellTool {
        executions: executions.clone(),
    }));
    let mut responses = tool_then_end("d1", "echo hi", "turn one done");
    responses.extend(tool_then_end("d2", "echo hi", "turn two done"));
    let provider = Arc::new(ScriptedProvider::new(responses));
    let config = CoordinatorConfig {
        workspace_root: dir.path().to_path_buf(),
        stable_prefix: vec![ChatMessage::system("sys")],
        policy: TurnPolicyConfig {
            permissions: PermissionPosture::Plan,
            permission_policy: Some(PermissionPolicy::from_rule(PermissionRule::allow(
                "bash", "echo *",
            ))),
            ..Default::default()
        },
        channel_capacity: 64,
    };
    let coord = SessionCoordinator::new(
        store.clone(),
        bus.clone(),
        SharedBeliefStore::new(),
        provider.clone(),
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        config,
    );

    // Turn 1: Plan refuses shell even though an allow rule matches.
    submit_prompt(&coord, "sub-dyn-1", "ses-dyn", "run echo").await;
    timeout(Duration::from_secs(2), coord.await_idle("ses-dyn"))
        .await
        .expect("turn 1 should finish");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        coord
            .transcript("ses-dyn")
            .iter()
            .any(|message| message.content.contains("plan mode is read-only")),
        "plan posture must refuse before the rule can widen it: {:?}",
        coord.transcript("ses-dyn")
    );

    // Turn 2: updating posture between turns re-evaluates the same rule against the new posture.
    coord.set_permissions(PermissionPosture::Bypass);
    submit_prompt(&coord, "sub-dyn-2", "ses-dyn", "run echo again").await;
    timeout(Duration::from_secs(2), coord.await_idle("ses-dyn"))
        .await
        .expect("turn 2 should finish");
    assert_eq!(
        executions.load(Ordering::SeqCst),
        1,
        "after set_permissions(Bypass) the matching rule should allow execution"
    );
    assert!(
        coord
            .transcript("ses-dyn")
            .iter()
            .any(|message| message.content.contains("ran: echo hi")),
        "turn 2 tool output missing: {:?}",
        coord.transcript("ses-dyn")
    );

    coord.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn coordinator_loads_saved_permission_fallback_only_for_trusted_workspace() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let saved = SavedPermissionStore::new(home.path().to_path_buf());
    saved
        .record_for_workspace(workspace.path(), true, "bash", &["echo hi".to_owned()])
        .unwrap();

    let run = |trusted: bool, session_id: &'static str, action_tool: &'static str| {
        let workspace_root = workspace.path().to_path_buf();
        let saved = saved.clone();
        async move {
            let store = KernelStore::open_in_memory().await.unwrap();
            let bus = EventBus::new(store.clone());
            let executions = Arc::new(AtomicUsize::new(0));
            let registry = Arc::new(ToolRegistry::new());
            registry.register_core(Arc::new(RecordingShellTool {
                executions: executions.clone(),
            }));
            let provider = Arc::new(ScriptedProvider::new(tool_then_end(
                "s1",
                "echo hi",
                "saved done",
            )));
            let config = CoordinatorConfig {
                workspace_root: workspace_root.clone(),
                stable_prefix: vec![ChatMessage::system("sys")],
                policy: TurnPolicyConfig {
                    permissions: PermissionPosture::AcceptEdits,
                    permission_policy: Some(PermissionPolicy::from_rule(PermissionRule::ask(
                        "bash", "*",
                    ))),
                    saved_permission_store: Some(saved),
                    saved_permission_trusted: trusted,
                    ..Default::default()
                },
                channel_capacity: 64,
            };
            let coord = SessionCoordinator::new(
                store.clone(),
                bus.clone(),
                SharedBeliefStore::new(),
                provider,
                registry,
                Arc::new(vikram_loop::PathLockTable::new()),
                Arc::new(vikram_loop::FileStampTracker::new()),
                LcmManager::default(),
                permissive_lease(workspace_root),
                None,
                config,
            );
            let mut rx = bus.subscribe();
            submit_prompt(&coord, "sub-saved", session_id, "run saved command").await;
            if trusted {
                timeout(Duration::from_secs(2), coord.await_idle(session_id))
                    .await
                    .expect("trusted saved fallback should run without approval");
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    1,
                    "{action_tool} should execute via saved fallback"
                );
                assert!(
                    timeout(Duration::from_millis(100), next_approval_request(&mut rx))
                        .await
                        .is_err(),
                    "trusted saved fallback must not raise an approval request"
                );
            } else {
                let (request_id, tool, preview) =
                    timeout(Duration::from_secs(2), next_approval_request(&mut rx))
                        .await
                        .expect("untrusted workspace must not auto-apply saved approvals");
                assert_eq!(tool, "shell.echo");
                assert_eq!(preview, "echo hi");
                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    0,
                    "untrusted workspace must wait for approval before executing"
                );
                coord
                    .submit(Submission {
                        id: "approve-saved".into(),
                        session_id: session_id.into(),
                        epoch: 0,
                        lease: None,
                        op: Op::Approve {
                            request_id,
                            decision: ApprovalDecision::AllowOnce,
                        },
                    })
                    .await
                    .unwrap();
                timeout(Duration::from_secs(2), coord.await_idle(session_id))
                    .await
                    .expect("approved turn should finish");
                assert_eq!(executions.load(Ordering::SeqCst), 1);
            }
            coord.shutdown().await;
            store.shutdown().await.unwrap();
        }
    };

    run(true, "ses-saved-trusted", "trusted").await;
    run(false, "ses-saved-untrusted", "untrusted").await;
}
