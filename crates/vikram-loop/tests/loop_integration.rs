use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    ApprovalDecision, BlackboardTuple, CapabilityLease, EventBus, EventMsg, KernelStore,
    LcmNodeRecord, Op, SessionState, SharedBeliefStore, Submission, TokenUsage, TurnOutcome,
    now_ms,
};
use vikram_loop::{
    ChatMessage, CompletionRequest, ContextAssembler, CoordinatorConfig, HookDecision, LcmManager,
    LoopError, LoopHook, PromptCacheGuard, ProviderEvent, Role, ScriptedItem, ScriptedProvider,
    ScriptedResponse, SessionCoordinator, StopChain, StopDecision, StopGate, StopReason,
    StreamingToolExecutor, Tool, ToolCall, ToolContext, ToolEffectClass, ToolError, ToolOutput,
    ToolRegistry, TurnContext, TurnPolicyConfig, TurnPolicyState, VerifyResult, VerifyRunner,
    load_instruction_ladder, run_step, run_turn,
};

fn permissive_lease(workspace: PathBuf) -> CapabilityLease {
    let now = now_ms();
    CapabilityLease::new_root(now, now + 3_600_000, None, vec![workspace], true, 3)
}

struct ReadWithTimestampsTool {
    name: String,
    started_at: Arc<std::sync::Mutex<Option<Instant>>>,
    finished_at: Arc<std::sync::Mutex<Option<Instant>>>,
}

#[async_trait]
impl Tool for ReadWithTimestampsTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "PureRead test tool recording start/finish instants"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        *self.started_at.lock().unwrap() = Some(Instant::now());
        tokio::time::sleep(Duration::from_millis(15)).await;
        *self.finished_at.lock().unwrap() = Some(Instant::now());
        Ok(ToolOutput::ok("read ok"))
    }
}

struct SerializedMutateTool {
    name: String,
    active: Arc<AtomicUsize>,
    max_concurrent_observed: Arc<AtomicUsize>,
    exec_count: Arc<AtomicUsize>,
    order_log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for SerializedMutateTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Mutating test tool verifying serialized execution"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let now_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent_observed
            .fetch_max(now_active, Ordering::SeqCst);
        let tag = input
            .get("tag")
            .and_then(|v| v.as_str())
            .unwrap_or("mut")
            .to_owned();
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.exec_count.fetch_add(1, Ordering::SeqCst);
        self.order_log.lock().unwrap().push(tag.clone());
        self.active.fetch_sub(1, Ordering::SeqCst);

        let edited_paths = input
            .get("edit_path")
            .and_then(|v| v.as_str())
            .map(|p| vec![PathBuf::from(p)])
            .unwrap_or_default();

        Ok(ToolOutput::ok(format!("mutated:{tag}")).with_edited_paths(edited_paths))
    }
}

struct ShellTestTool {
    name: String,
    delay: Duration,
    should_fail: bool,
    started_notify: Option<Arc<Notify>>,
}

#[async_trait]
impl Tool for ShellTestTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Shell test tool"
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
        _input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if let Some(n) = &self.started_notify {
            n.notify_one();
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
            _ = tokio::time::sleep(self.delay) => {
                if self.should_fail {
                    Ok(ToolOutput::error("command failed with exit 1"))
                } else {
                    Ok(ToolOutput::ok("command succeeded"))
                }
            }
        }
    }
}

struct VerifyTool;

#[async_trait]
impl Tool for VerifyTool {
    fn name(&self) -> &str {
        "verify.tests"
    }

    fn description(&self) -> &str {
        "Runs test suite and marks verification passing"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("all tests verified").with_verified_pass(true))
    }
}

struct AlwaysFailTool;

#[async_trait]
impl Tool for AlwaysFailTool {
    fn name(&self) -> &str {
        "flaky.op"
    }

    fn description(&self) -> &str {
        "Always returns a tool error"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::error("ECONNREFUSED: backend unreachable"))
    }
}

struct DeferredWeatherTool;

#[async_trait]
impl Tool for DeferredWeatherTool {
    fn name(&self) -> &str {
        "weather.lookup"
    }

    fn description(&self) -> &str {
        "Deferred tool to look up local weather forecast"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("sunny"))
    }
}

#[tokio::test]
async fn test_1_streaming_tool_execution_overlap_and_mutating_serialization() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());

    let read_started = Arc::new(std::sync::Mutex::new(None));
    let read_finished = Arc::new(std::sync::Mutex::new(None));
    let mut_active = Arc::new(AtomicUsize::new(0));
    let mut_max = Arc::new(AtomicUsize::new(0));
    let mut_count = Arc::new(AtomicUsize::new(0));
    let mut_order = Arc::new(std::sync::Mutex::new(Vec::new()));

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ReadWithTimestampsTool {
        name: "fs.read".into(),
        started_at: read_started.clone(),
        finished_at: read_finished.clone(),
    }));
    registry.register_core(Arc::new(SerializedMutateTool {
        name: "fs.write".into(),
        active: mut_active.clone(),
        max_concurrent_observed: mut_max.clone(),
        exec_count: mut_count.clone(),
        order_log: mut_order.clone(),
    }));

    // Stream emits PureRead immediately, then waits 140ms before emitting two Mutating calls
    // on the same conflict lane and finishing.
    let provider = ScriptedProvider::new(vec![ScriptedResponse::items(vec![
        ScriptedItem::event(ProviderEvent::ToolCallComplete(ToolCall {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        })),
        ScriptedItem::delayed(
            Duration::from_millis(140),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c2".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "a.rs", "tag": "first"}),
            }),
        ),
        ScriptedItem::event(ProviderEvent::ToolCallComplete(ToolCall {
            id: "c3".into(),
            name: "fs.write".into(),
            arguments: serde_json::json!({"path": "a.rs", "tag": "second"}),
        })),
        ScriptedItem::event(ProviderEvent::Finished {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        }),
    ])]);

    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let mut transcript = vec![ChatMessage::user("read and write")];
    let locks = Arc::new(vikram_loop::PathLockTable::new());
    let stamps = Arc::new(vikram_loop::FileStampTracker::new());
    let lease = permissive_lease(dir.path().to_path_buf());
    let cancel = CancellationToken::new();

    let step_start = Instant::now();
    let outcome = run_step(vikram_loop::StepParams {
        session_id: "ses-overlap",
        epoch: 1,
        step_num: 1,
        step_seq: 1,
        workspace_root: dir.path().to_path_buf(),
        provider: &provider,
        registry: &registry,
        assembler: &assembler,
        cache_guard: &mut cache_guard,
        volatile: &Default::default(),
        transcript: &mut transcript,
        store: &store,
        bus: &bus,
        belief: None,
        locks: &locks,
        stamps: &stamps,
        lease: &lease,
        approvals: None,
        permissions: vikram_loop::PermissionPosture::Bypass, // mechanics test: posture must not gate
        reasoning: Default::default(),
        hooks: &[],
        cancel: &cancel,
        disable_tools: false,
        wrap_up_prompt: None,
        stream_silence_timeout: Duration::from_secs(60),
        max_output_tokens: 512,
        max_concurrency: 8,
    })
    .await
    .unwrap();
    let step_elapsed = step_start.elapsed();

    let read_done_at = read_finished.lock().unwrap().expect("PureRead must finish");
    // PureRead took ~15ms and completed well before the 140ms stream delay + Finished.
    assert!(
        read_done_at.duration_since(step_start) < Duration::from_millis(100),
        "PureRead should complete before delayed stream finishes; elapsed={:?}",
        read_done_at.duration_since(step_start)
    );
    assert!(step_elapsed >= Duration::from_millis(140));

    // Mutating tools serialized strictly: max concurrency == 1 and deterministic order.
    assert_eq!(mut_max.load(Ordering::SeqCst), 1);
    assert_eq!(mut_count.load(Ordering::SeqCst), 2);
    assert_eq!(*mut_order.lock().unwrap(), vec!["first", "second"]);
    assert_eq!(outcome.tool_results.len(), 3);
    assert_eq!(outcome.tool_results[0].call_id, "c1");
    assert_eq!(outcome.tool_results[1].call_id, "c2");
    assert_eq!(outcome.tool_results[2].call_id, "c3");

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_2_shell_sibling_abort_cancels_slow_sibling_immediately() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());

    let slow_started = Arc::new(Notify::new());
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ShellTestTool {
        name: "shell.fail".into(),
        delay: Duration::from_millis(25),
        should_fail: true,
        started_notify: None,
    }));
    registry.register_core(Arc::new(ShellTestTool {
        name: "shell.slow".into(),
        delay: Duration::from_secs(5),
        should_fail: false,
        started_notify: Some(slow_started),
    }));

    let locks = Arc::new(vikram_loop::PathLockTable::new());
    let stamps = Arc::new(vikram_loop::FileStampTracker::new());
    let lease = permissive_lease(dir.path().to_path_buf());
    let parent_cancel = CancellationToken::new();

    let mut executor = StreamingToolExecutor::new(
        "ses-shell-abort",
        1,
        1,
        dir.path().to_path_buf(),
        registry,
        store.clone(),
        bus,
        locks,
        stamps,
        lease,
        parent_cancel.clone(),
        8,
    )
    .with_permissions(vikram_loop::PermissionPosture::Bypass); // mechanics test: posture must not gate

    let start = Instant::now();
    executor
        .enqueue(ToolCall {
            id: "s1".into(),
            name: "shell.slow".into(),
            arguments: serde_json::json!({}),
        })
        .await;
    executor
        .enqueue(ToolCall {
            id: "s2".into(),
            name: "shell.fail".into(),
            arguments: serde_json::json!({}),
        })
        .await;

    let results = timeout(Duration::from_secs(1), executor.finish_all())
        .await
        .expect("sibling shell must abort far faster than 5s sleep");

    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(!parent_cancel.is_cancelled());
    assert_eq!(results.len(), 2);
    assert!(results[0].aborted, "slow sibling should be marked aborted");
    assert!(
        results[1].output.is_error,
        "failing shell should report error"
    );

    let events = store.list_events("ses-shell-abort", 0).await.unwrap();
    assert!(
        events.iter().any(
            |e| matches!(&e.msg, EventMsg::ToolCallAborted { call_id, .. } if call_id == "s1")
        )
    );

    store.shutdown().await.unwrap();
}

async fn posture_shell_executor(
    posture: vikram_loop::PermissionPosture,
    session_id: &str,
) -> (
    StreamingToolExecutor,
    Arc<Notify>,
    KernelStore,
    EventBus,
    TempDir,
) {
    posture_shell_executor_with(posture, session_id, vikram_loop::SessionApprovals::new()).await
}

async fn posture_shell_executor_with(
    posture: vikram_loop::PermissionPosture,
    session_id: &str,
    approvals: vikram_loop::SessionApprovals,
) -> (
    StreamingToolExecutor,
    Arc<Notify>,
    KernelStore,
    EventBus,
    TempDir,
) {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let started = Arc::new(Notify::new());
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ShellTestTool {
        name: "shell.echo".into(),
        delay: Duration::from_millis(1),
        should_fail: false,
        started_notify: Some(Arc::clone(&started)),
    }));
    let lease = permissive_lease(dir.path().to_path_buf());
    let executor = StreamingToolExecutor::new(
        session_id,
        1,
        1,
        dir.path().to_path_buf(),
        registry,
        store.clone(),
        bus.clone(),
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        lease,
        CancellationToken::new(),
        8,
    )
    .with_approvals(approvals)
    .with_permissions(posture);
    (executor, started, store, bus, dir)
}

enum PostureCall {
    Ran(Vec<vikram_loop::ExecutedToolResult>),
    Asked {
        store: KernelStore,
        request_id: String,
        preview: String,
        finishing: tokio::task::JoinHandle<Vec<vikram_loop::ExecutedToolResult>>,
    },
}

impl PostureCall {
    async fn decide(self, decision: ApprovalDecision) -> Vec<vikram_loop::ExecutedToolResult> {
        match self {
            PostureCall::Ran(results) => results,
            PostureCall::Asked {
                store,
                request_id,
                finishing,
                ..
            } => {
                store
                    .resolve_awakeable(
                        &request_id,
                        serde_json::to_value(decision).unwrap(),
                        vikram_kernel::now_ms(),
                    )
                    .await
                    .unwrap();
                timeout(Duration::from_secs(2), finishing)
                    .await
                    .unwrap()
                    .unwrap()
            }
        }
    }
}

async fn run_posture_shell(
    approvals: &vikram_loop::SessionApprovals,
    session_id: &str,
    id: &str,
    command: &str,
) -> PostureCall {
    let (mut executor, _started, store, bus, _dir) = posture_shell_executor_with(
        vikram_loop::PermissionPosture::AcceptEdits,
        session_id,
        approvals.clone(),
    )
    .await;
    let mut rx = bus.subscribe();
    executor
        .enqueue(ToolCall {
            id: id.into(),
            name: "shell.echo".into(),
            arguments: serde_json::json!({ "command": command }),
        })
        .await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    match timeout(
        Duration::from_millis(200),
        next_approval_request_id(&mut rx),
    )
    .await
    {
        Ok((request_id, _, preview)) => PostureCall::Asked {
            store,
            request_id,
            preview,
            finishing,
        },
        Err(_) => {
            let results = timeout(Duration::from_secs(2), finishing)
                .await
                .unwrap()
                .unwrap();
            PostureCall::Ran(results)
        }
    }
}

#[tokio::test]
async fn a_session_approval_covers_the_tool_but_the_destructive_floor_only_its_exact_action() {
    let approvals = vikram_loop::SessionApprovals::new();

    // 1. The operator answers "session" for the safe command `echo hi`.
    let first = run_posture_shell(&approvals, "ses-scope", "sc1", "echo hi").await;
    assert!(matches!(first, PostureCall::Asked { .. }));
    let results = first.decide(ApprovalDecision::AllowSession).await;
    assert!(!results[0].aborted && !results[0].output.is_error);

    // 2. Another ordinary command of the same tool runs without asking (v1 parity).
    let second = run_posture_shell(&approvals, "ses-scope", "sc2", "echo bye").await;
    match second {
        PostureCall::Ran(results) => assert!(!results[0].aborted && !results[0].output.is_error),
        PostureCall::Asked { preview, .. } => {
            panic!("ordinary shell command should be covered by the session answer: {preview}")
        }
    }

    // 3. A destructive command still asks even though the tool is session-approved...
    let third = run_posture_shell(&approvals, "ses-scope", "sc3", "rm -rf build").await;
    let preview = match &third {
        PostureCall::Asked { preview, .. } => preview.clone(),
        PostureCall::Ran(_) => panic!("destructive command must not run silently"),
    };
    assert!(preview.contains("rm -rf build"), "{preview}");
    let results = third.decide(ApprovalDecision::AllowSession).await;
    assert!(!results[0].aborted && !results[0].output.is_error);

    // 4. ...the one exact destructive action answered for the session now runs...
    let fourth = run_posture_shell(&approvals, "ses-scope", "sc4", "rm -rf build").await;
    match fourth {
        PostureCall::Ran(results) => assert!(!results[0].aborted && !results[0].output.is_error),
        PostureCall::Asked { preview, .. } => {
            panic!("the answered destructive action should not re-ask: {preview}")
        }
    }

    // 5. ...and a different destructive action asks again.
    let fifth = run_posture_shell(&approvals, "ses-scope", "sc5", "rm -rf dist").await;
    match fifth {
        PostureCall::Asked { preview, .. } => {
            assert!(preview.contains("rm -rf dist"), "{preview}");
        }
        PostureCall::Ran(_) => panic!("a different destructive action must ask again"),
    }
}

#[tokio::test]
async fn permission_posture_denies_asks_and_bounds_bypass() {
    // Plan refuses a shell call before the tool runs.
    {
        let (mut executor, started, _store, _bus, _dir) =
            posture_shell_executor(vikram_loop::PermissionPosture::Plan, "ses-posture-plan").await;
        executor
            .enqueue(ToolCall {
                id: "p1".into(),
                name: "shell.echo".into(),
                arguments: serde_json::json!({"command": "echo hi"}),
            })
            .await;
        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .unwrap();
        assert!(results[0].aborted, "plan must refuse the shell call");
        assert!(
            results[0].output.text.contains("plan mode is read-only"),
            "{}",
            results[0].output.text
        );
        assert!(
            timeout(Duration::from_millis(50), started.notified())
                .await
                .is_err(),
            "the tool must not have started"
        );
    }

    // Accept edit asks before shell; approving once runs it.
    {
        let (mut executor, started, store, bus, _dir) = posture_shell_executor(
            vikram_loop::PermissionPosture::AcceptEdits,
            "ses-posture-ask",
        )
        .await;
        let mut rx = bus.subscribe();
        executor
            .enqueue(ToolCall {
                id: "p2".into(),
                name: "shell.echo".into(),
                arguments: serde_json::json!({"command": "echo hi"}),
            })
            .await;
        let finishing = tokio::spawn(async move { executor.finish_all().await });
        let (request_id, tool, preview) =
            timeout(Duration::from_secs(2), next_approval_request_id(&mut rx))
                .await
                .unwrap();
        assert_eq!(tool, "shell.echo");
        assert!(preview.contains("echo hi"), "{preview}");
        assert!(
            timeout(Duration::from_millis(50), started.notified())
                .await
                .is_err(),
            "the tool must wait for approval"
        );
        store
            .resolve_awakeable(
                &request_id,
                serde_json::to_value(ApprovalDecision::AllowOnce).unwrap(),
                vikram_kernel::now_ms(),
            )
            .await
            .unwrap();
        let results = timeout(Duration::from_secs(2), finishing)
            .await
            .unwrap()
            .unwrap();
        assert!(!results[0].aborted && !results[0].output.is_error);
        timeout(Duration::from_millis(50), started.notified())
            .await
            .unwrap();
    }

    // Bypass runs an ordinary shell command without asking...
    {
        let (mut executor, started, _store, _bus, _dir) =
            posture_shell_executor(vikram_loop::PermissionPosture::Bypass, "ses-posture-bypass")
                .await;
        executor
            .enqueue(ToolCall {
                id: "p3".into(),
                name: "shell.echo".into(),
                arguments: serde_json::json!({"command": "echo hi"}),
            })
            .await;
        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .unwrap();
        assert!(!results[0].aborted && !results[0].output.is_error);
        timeout(Duration::from_millis(50), started.notified())
            .await
            .unwrap();
    }

    // ...but bypass still cannot run a hardline command.
    {
        let (mut executor, started, _store, _bus, _dir) = posture_shell_executor(
            vikram_loop::PermissionPosture::Bypass,
            "ses-posture-hardline",
        )
        .await;
        executor
            .enqueue(ToolCall {
                id: "p4".into(),
                name: "shell.echo".into(),
                arguments: serde_json::json!({"command": "rm -rf /"}),
            })
            .await;
        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .unwrap();
        assert!(
            results[0].aborted,
            "hardline must be refused even under bypass"
        );
        assert!(
            results[0].output.text.contains("hardline"),
            "{}",
            results[0].output.text
        );
        assert!(
            timeout(Duration::from_millis(50), started.notified())
                .await
                .is_err(),
            "the tool must not have started"
        );
    }
}

#[tokio::test]
async fn test_3_prompt_cache_prefix_invariance_under_volatile_suffix_and_tool_search() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let registry = Arc::new(ToolRegistry::with_builtins());
    registry.register_core(Arc::new(SerializedMutateTool {
        name: "fs.write".into(),
        active: Arc::new(AtomicUsize::new(0)),
        max_concurrent_observed: Arc::new(AtomicUsize::new(0)),
        exec_count: Arc::new(AtomicUsize::new(0)),
        order_log: Arc::new(std::sync::Mutex::new(Vec::new())),
    }));
    registry.register_core(Arc::new(VerifyTool));
    registry.register_deferred(Arc::new(DeferredWeatherTool));

    let stable_prefix = vec![ChatMessage::system("Immutable L0 system instructions.")];
    let assembler = ContextAssembler::new(stable_prefix.clone());
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let locks = Arc::new(vikram_loop::PathLockTable::new());
    let stamps = Arc::new(vikram_loop::FileStampTracker::new());
    let lease = permissive_lease(dir.path().to_path_buf());

    // Step 1: mutate file (creates unverified edit) + tools.search (schema lookup)
    // Step 2: premature completion -> StopChain vetoes (UnverifiedEdits -> volatile_suffix)
    // Step 3: run verify.tests (clears unverified_edits)
    // Step 4: final EndTurn completion
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "t1".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "lib.rs", "edit_path": "lib.rs", "tag": "e1"}),
            }),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "t2".into(),
                name: "tools.search".into(),
                arguments: serde_json::json!({"query": "weather"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("All done!".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "t3".into(),
                name: "verify.tests".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Verified and complete.".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    store
        .put_tuple(BlackboardTuple {
            id: "plan-ses-cache".to_owned(),
            space: "plans".to_owned(),
            kind: "plan".to_owned(),
            payload: serde_json::json!({
                "session_id": "ses-cache",
                "step_seq": 1,
                "steps": [
                    { "id": "1", "title": "Edit lib.rs", "status": "done" },
                    { "id": "2", "title": "Run verify.tests", "status": "done" }
                ]
            }),
            owner: "ses-cache".to_owned(),
            expires_ms: i64::MAX as u64,
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    let mut transcript = vec![ChatMessage::user("edit lib.rs and verify")];
    let res = run_turn(
        TurnContext {
            session_id: "ses-cache".into(),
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
            locks,
            stamps,
            lease,
            cancel: CancellationToken::new(),
            config: TurnPolicyConfig {
                max_vetoes: 4,
                strict_completion: true,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);

    let events = store.list_events("ses-cache", 0).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.msg, EventMsg::CacheBreakDetected { .. })),
        "PromptCacheGuard must emit zero CacheBreakDetected events"
    );

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 4);
    for req in &reqs {
        assert_eq!(req.prefix, stable_prefix);
    }

    // Step 2 saw unverified edit reminder + active plan in volatile_suffix, never in prefix.
    let step2_suffix: String = reqs[1]
        .volatile_suffix
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(step2_suffix.contains("lib.rs"));
    assert!(step2_suffix.contains("[Active Plan]"));

    // Step 3 saw StopChain veto nudge in volatile_suffix, never in prefix.
    let step3_suffix: String = reqs[2]
        .volatile_suffix
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(step3_suffix.contains("[Completion Veto]"));

    // Deferred tools are reachable through tools.search/code.execute and are
    // not advertised as direct schemas; the direct tool list stays identical
    // across steps, including after tools.search.
    assert!(
        !reqs[0].tools.iter().any(|t| t.name == "weather.lookup"),
        "deferred tool must not be sent as a direct schema"
    );
    assert!(reqs[0].tools.iter().any(|t| t.name == "fs.write"));
    let first_tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    for req in &reqs[1..] {
        assert_eq!(
            req.tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            first_tool_names
        );
    }

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_4_lossless_lcm_fold_and_expand_round_trip() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());

    let original_messages = vec![
        ChatMessage::user("ALPHA_UNIQUE_PAYLOAD: configure database pool size to 32"),
        ChatMessage::assistant("BRAVO_UNIQUE_PAYLOAD: updated config.toml pool_size=32"),
        ChatMessage::user("CHARLIE_UNIQUE_PAYLOAD: run migration 0042"),
        ChatMessage::assistant("DELTA_UNIQUE_PAYLOAD: migration 0042 applied cleanly"),
        ChatMessage::user("latest question kept uncompacted"),
    ];
    let mut transcript = original_messages.clone();

    let lcm = LcmManager::default();
    let node = lcm
        .fold_oldest("ses-lcm", 1, &mut transcript, 1, &store, &bus)
        .await
        .unwrap()
        .expect("should fold oldest 4 messages");

    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[0].role, Role::System);
    assert!(transcript[0].content.contains(&node.node_id));
    assert!(transcript[0].content.contains("lcm.expand"));
    assert_eq!(transcript[1], original_messages[4]);

    let events = store.list_events("ses-lcm", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::ContextCompacted { node_id, folded_messages: 4, .. } if node_id == &node.node_id
    )));

    // Expand via lcm.expand tool and verify exact lossless recovery of all 4 folded messages.
    let registry = ToolRegistry::with_builtins();
    let expand_tool = registry.get("lcm.expand").expect("lcm.expand registered");
    let output = expand_tool
        .execute(
            serde_json::json!({ "node_id": node.node_id }),
            ToolContext {
                session_id: "ses-lcm".into(),
                step_seq: 1,
                workspace_root: dir.path().to_path_buf(),
                cancel: CancellationToken::new(),
                store: store.clone(),
                locks: Arc::new(vikram_loop::PathLockTable::new()),
                stamps: Arc::new(vikram_loop::FileStampTracker::new()),
                lease: permissive_lease(dir.path().to_path_buf()),
                pre_approved: false,
            },
        )
        .await
        .unwrap();

    assert!(!output.is_error);
    let recovered: Vec<ChatMessage> = serde_json::from_str(&output.text).unwrap();
    assert_eq!(recovered, original_messages[..4]);

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_5_durable_effect_log_crash_replay_and_awakeable_across_reopen() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("durable.db");
    let exec_count = Arc::new(AtomicUsize::new(0));

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(SerializedMutateTool {
        name: "fs.write".into(),
        active: Arc::new(AtomicUsize::new(0)),
        max_concurrent_observed: Arc::new(AtomicUsize::new(0)),
        exec_count: exec_count.clone(),
        order_log: Arc::new(std::sync::Mutex::new(Vec::new())),
    }));

    let locks = Arc::new(vikram_loop::PathLockTable::new());
    let stamps = Arc::new(vikram_loop::FileStampTracker::new());
    let lease = permissive_lease(dir.path().to_path_buf());
    let call = ToolCall {
        id: "call-mutate-1".into(),
        name: "fs.write".into(),
        arguments: serde_json::json!({"path": "main.rs", "tag": "once"}),
    };

    // Initial execution on step_seq = 1
    {
        let store = KernelStore::open(&db_path).await.unwrap();
        let phase1_last_seq = store
            .list_events("ses-aa-1", 0)
            .await
            .unwrap()
            .last()
            .map(|e| e.seq)
            .unwrap_or(0);
        let bus = EventBus::new(store.clone());
        let mut ex = StreamingToolExecutor::new(
            "ses-replay",
            1,
            1,
            dir.path().to_path_buf(),
            registry.clone(),
            store.clone(),
            bus,
            locks.clone(),
            stamps.clone(),
            lease.clone(),
            CancellationToken::new(),
            4,
        );
        ex.enqueue(call.clone()).await;
        let res = ex.finish_all().await;
        assert_eq!(res.len(), 1);
        assert!(!res[0].from_effect_log);
        assert_eq!(res[0].output.text, "mutated:once");
        assert_eq!(exec_count.load(Ordering::SeqCst), 1);
        store.shutdown().await.unwrap();
    }

    // Reopen SQLite WAL store (crash recovery) and replay step_seq = 1
    let awakeable_id = {
        let store = KernelStore::open(&db_path).await.unwrap();
        let phase1_last_seq = store
            .list_events("ses-aa-1", 0)
            .await
            .unwrap()
            .last()
            .map(|e| e.seq)
            .unwrap_or(0);
        let bus = EventBus::new(store.clone());
        let mut ex = StreamingToolExecutor::new(
            "ses-replay",
            1,
            1,
            dir.path().to_path_buf(),
            registry.clone(),
            store.clone(),
            bus.clone(),
            locks.clone(),
            stamps.clone(),
            lease.clone(),
            CancellationToken::new(),
            4,
        );
        ex.enqueue(call).await;
        let res = ex.finish_all().await;
        assert_eq!(res.len(), 1);
        assert!(
            res[0].from_effect_log,
            "must replay from durable effect_log"
        );
        assert_eq!(res[0].output.text, "mutated:once");
        assert_eq!(
            exec_count.load(Ordering::SeqCst),
            1,
            "mutating tool must NEVER re-execute on crash replay"
        );

        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            SharedBeliefStore::new(),
            Arc::new(ScriptedProvider::default()),
            registry.clone(),
            locks.clone(),
            stamps.clone(),
            LcmManager::default(),
            lease.clone(),
            None,
            CoordinatorConfig::new(dir.path().to_path_buf(), vec![]),
        );
        let awk_id = coord
            .suspend_awakeable("ses-replay", "human-signoff")
            .await
            .unwrap();
        coord.shutdown().await;
        store.shutdown().await.unwrap();
        awk_id
    };

    // Reopen again, resolve awakeable via SessionCoordinator, and verify payload delivery.
    let reopened = KernelStore::open(&db_path).await.unwrap();
    let reopened_bus = EventBus::new(reopened.clone());
    let coord = SessionCoordinator::new(
        reopened.clone(),
        reopened_bus,
        SharedBeliefStore::new(),
        Arc::new(ScriptedProvider::default()),
        registry,
        locks,
        stamps,
        LcmManager::default(),
        lease,
        None,
        CoordinatorConfig::new(dir.path().to_path_buf(), vec![]),
    );

    coord
        .submit(Submission {
            id: "sub-resolve".into(),
            session_id: "ses-replay".into(),
            epoch: 0,
            lease: None,
            op: Op::ResolveAwakeable {
                awakeable_id: awakeable_id.clone(),
                payload: serde_json::json!({"approved": true, "reviewer": "alice"}),
            },
        })
        .await
        .unwrap();

    let payload = coord.await_awakeable(&awakeable_id).await.unwrap();
    assert_eq!(
        payload,
        serde_json::json!({"approved": true, "reviewer": "alice"})
    );

    let events = reopened.list_events("ses-replay", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::AwakeableResolved { awakeable_id: id } if id == &awakeable_id
    )));

    coord.shutdown().await;
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_6_stop_chain_vetoes_unverified_edits_and_stuck_detector_guides() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(SerializedMutateTool {
        name: "fs.write".into(),
        active: Arc::new(AtomicUsize::new(0)),
        max_concurrent_observed: Arc::new(AtomicUsize::new(0)),
        exec_count: Arc::new(AtomicUsize::new(0)),
        order_log: Arc::new(std::sync::Mutex::new(Vec::new())),
    }));
    registry.register_core(Arc::new(AlwaysFailTool));
    registry.register_core(Arc::new(VerifyTool));

    let provider = ScriptedProvider::new(vec![
        // Step 1: edit a file
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c1".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "app.rs", "edit_path": "app.rs", "tag": "edit"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 2: attempt premature completion -> StopVetoed (unverified_edits)
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Finished editing app.rs.".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        // Steps 3, 4, 5: repeat identical failing tool call 3 times -> triggers StuckDetector
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "f1".into(),
                name: "flaky.op".into(),
                arguments: serde_json::json!({"target": "db"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "f2".into(),
                name: "flaky.op".into(),
                arguments: serde_json::json!({"target": "db"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "f3".into(),
                name: "flaky.op".into(),
                arguments: serde_json::json!({"target": "db"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 6: observe stuck guidance, run verify.tests
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "v1".into(),
                name: "verify.tests".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 7: complete cleanly
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Tests verified and passing.".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("update app.rs")];
    let res = run_turn(
        TurnContext {
            session_id: "ses-stop-stuck".into(),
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
            config: TurnPolicyConfig {
                max_vetoes: 4,
                strict_completion: true,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(res.steps_taken, 7);

    let events = store.list_events("ses-stop-stuck", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::StopVetoed { gate, .. } if gate == "unverified_edits"
    )));

    // Step 6 (index 5) must have received StuckDetector guidance in volatile_suffix.
    let reqs = provider.recorded_requests();
    let step6_suffix: String = reqs[5]
        .volatile_suffix
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        step6_suffix.contains("[Loop Guidance]"),
        "expected StuckDetector guidance in step 6 volatile_suffix, got: {step6_suffix}"
    );

    store.shutdown().await.unwrap();
}

async fn run_stalled_turn(config: TurnPolicyConfig) -> (TurnOutcome, Duration) {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let provider =
        ScriptedProvider::new(vec![ScriptedResponse::items(vec![ScriptedItem::delayed(
            Duration::from_secs(5),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        )])]);

    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("wait forever")];
    let started = Instant::now();
    let res = timeout(
        Duration::from_secs(2),
        run_turn(
            TurnContext {
                session_id: "ses-stalled".into(),
                epoch: 1,
                starting_step_seq: 0,
                workspace_root: dir.path().to_path_buf(),
                provider: &provider,
                registry: Arc::new(ToolRegistry::new()),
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
        ),
    )
    .await
    .expect("stalled turn must not hang")
    .unwrap();
    let elapsed = started.elapsed();
    store.shutdown().await.unwrap();
    (res.outcome, elapsed)
}

#[tokio::test]
async fn test_stream_silence_timeout_aborts_stalled_provider_stream() {
    let (outcome, elapsed) = run_stalled_turn(TurnPolicyConfig {
        stream_silence_timeout: Duration::from_millis(70),
        ..Default::default()
    })
    .await;

    match outcome {
        TurnOutcome::BudgetExhausted { reason } => assert!(
            reason.contains("stream silence")
                || reason.contains("silent")
                || reason.contains("silence"),
            "unexpected silence reason: {reason}"
        ),
        other => panic!("expected BudgetExhausted on stream silence, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(1),
        "stream silence timeout must fire promptly, elapsed={elapsed:?}"
    );
}

#[tokio::test]
async fn max_steps_runs_one_text_only_wrap_up_step_with_tools_disabled() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let exec_count = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(SerializedMutateTool {
        name: "fs.write".into(),
        active: Arc::new(AtomicUsize::new(0)),
        max_concurrent_observed: Arc::new(AtomicUsize::new(0)),
        exec_count: exec_count.clone(),
        order_log: Arc::new(std::sync::Mutex::new(Vec::new())),
    }));

    let provider = ScriptedProvider::new(vec![
        // Step 1 (the configured limit): executes a tool and continues.
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c1".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "a.rs", "tag": "edit"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ]),
        // Step 2: wrap-up step. Tools stay advertised but are disabled, so this
        // emitted tool call must be rejected without executing.
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c2".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "b.rs", "tag": "late-edit"}),
            }),
            ProviderEvent::TextDelta("Wrap-up summary".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 20,
                    output_tokens: 7,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ]),
    ]);

    let config = TurnPolicyConfig {
        max_steps: Some(1),
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("edit files")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-max-steps".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(res.steps_taken, 2, "configured limit plus one wrap-up step");
    assert_eq!(
        exec_count.load(Ordering::SeqCst),
        1,
        "wrap-up tool call must not execute"
    );
    assert_eq!(res.final_text, "Wrap-up summary");
    assert_eq!(
        res.usage.input_tokens + res.usage.output_tokens,
        10 + 5 + 20 + 7,
        "wrap-up usage must be accumulated"
    );

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[1].tools.is_empty(),
        "wrap-up keeps tool specs on the request"
    );
    assert!(
        requests[1]
            .transcript
            .iter()
            .any(|m| m.role == Role::Assistant
                && m.content.contains("CRITICAL - MAXIMUM STEPS REACHED")),
        "wrap-up prompt must be appended to the request transcript"
    );
    assert!(
        !res.transcript
            .iter()
            .any(|m| m.content.contains("CRITICAL - MAXIMUM STEPS REACHED")),
        "wrap-up prompt must never be persisted in the transcript"
    );
    let opts = provider.recorded_options();
    assert_eq!(opts[1].tool_choice, Some(vikram_loop::ToolChoice::None));

    assert!(
        res.transcript.iter().any(|m| m.role == Role::Tool
            && m.tool_call_id.as_deref() == Some("c2")
            && m.content == "Tools are disabled after the maximum agent steps"),
        "rejected wrap-up tool result must be recorded in the transcript"
    );

    store.shutdown().await.unwrap();
}

struct SkippedPassVerifyRunner;

#[async_trait]
impl VerifyRunner for SkippedPassVerifyRunner {
    async fn verify(
        &self,
        _workspace_root: &Path,
        edited_paths: &[PathBuf],
    ) -> Result<VerifyResult, LoopError> {
        Ok(VerifyResult {
            passed: true,
            skipped: true,
            summary: format!(
                "skipped verification: no matching checker for {} edited path(s)",
                edited_paths.len()
            ),
        })
    }
}

#[tokio::test]
async fn test_6b_skipped_verification_vetoes_unverified_edits_and_is_not_a_verified_pass() {
    let dir = TempDir::new().unwrap();
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        ..Default::default()
    };
    let mut state = TurnPolicyState::from_config(&config);
    let edited = dir.path().join("README.md");
    state.unverified_edits.insert(edited.clone());

    let runner = SkippedPassVerifyRunner;
    let chain = StopChain::new(config.max_vetoes, config.strict_completion);

    let decision = chain
        .evaluate(
            "done editing README.md",
            &mut state,
            Some(&runner),
            dir.path(),
        )
        .await
        .unwrap();

    assert!(
        matches!(
            &decision,
            StopDecision::Veto {
                gate: StopGate::UnverifiedEdits,
                ..
            }
        ),
        "skipped verification must veto at UnverifiedEdits, got: {decision:?}"
    );
    assert!(
        state.unverified_edits.contains(&edited),
        "skipped verification must not clear unverified edits"
    );
    assert!(
        !state.has_verified_pass,
        "skipped verification must not set has_verified_pass"
    );

    state.unverified_edits.clear();
    let claim_decision = chain
        .evaluate("All tests pass.", &mut state, Some(&runner), dir.path())
        .await
        .unwrap();

    assert!(
        matches!(
            &claim_decision,
            StopDecision::Veto {
                gate: StopGate::UnverifiedClaim,
                ..
            }
        ),
        "skipped verification must not satisfy strict completion claims, got: {claim_decision:?}"
    );
    assert!(!state.has_verified_pass);
}

#[tokio::test]
async fn test_6c_skipped_verification_config_refusal_does_not_burn_vetoes() {
    let dir = TempDir::new().unwrap();
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        ..Default::default()
    };
    let mut state = TurnPolicyState::from_config(&config);
    state.unverified_edits.insert(dir.path().join("README.md"));

    let runner = SkippedPassVerifyRunner;
    let chain = StopChain::new(config.max_vetoes, config.strict_completion);

    for _ in 0..(config.max_vetoes + 2) {
        let decision = chain
            .evaluate(
                "done editing README.md",
                &mut state,
                Some(&runner),
                dir.path(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                &decision,
                StopDecision::Veto {
                    gate: StopGate::UnverifiedEdits,
                    ..
                }
            ),
            "unverifiable configuration must keep refusing completion, got: {decision:?}"
        );
    }

    assert_eq!(
        state.veto_count, 0,
        "skipped verification due to configuration must not burn vetoes"
    );
    let advisory: Vec<&String> = state
        .extra_notes
        .iter()
        .filter(|note| note.contains("--sandbox build"))
        .collect();
    assert_eq!(
        advisory.len(),
        1,
        "the --sandbox build advisory must be surfaced exactly once: {:?}",
        state.extra_notes
    );
}

struct BarrierTool {
    name: String,
    started: Arc<Notify>,
    wait_cancel: bool,
    delay: Duration,
    completed_normally: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for BarrierTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Tool used to coordinate mid-turn steer and interrupt tests"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
    ) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        if self.wait_cancel {
            tokio::select! {
                _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                _ = tokio::time::sleep(self.delay) => {
                    self.completed_normally.store(true, Ordering::SeqCst);
                    Ok(ToolOutput::ok("finished slow"))
                }
            }
        } else {
            tokio::time::sleep(self.delay).await;
            self.completed_normally.store(true, Ordering::SeqCst);
            Ok(ToolOutput::ok("step1 ok"))
        }
    }
}

#[tokio::test]
async fn test_7_session_coordinator_mid_turn_steer_and_interrupt() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let step1_started = Arc::new(Notify::new());
    let completed_normally = Arc::new(AtomicBool::new(false));
    let slow_started = Arc::new(Notify::new());

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(BarrierTool {
        name: "work.step1".into(),
        started: step1_started.clone(),
        wait_cancel: false,
        delay: Duration::from_millis(60),
        completed_normally: Arc::new(AtomicBool::new(false)),
    }));
    registry.register_core(Arc::new(BarrierTool {
        name: "work.slow".into(),
        started: slow_started.clone(),
        wait_cancel: true,
        delay: Duration::from_secs(10),
        completed_normally: completed_normally.clone(),
    }));

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1, Step 1: invoke work.step1 (takes 60ms)
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "m1".into(),
                name: "work.step1".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Turn 1, Step 2: completes after seeing [Steer]
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Steered response complete.".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        // Turn 2, Step 1: invoke work.slow (10s unless interrupted)
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "m2".into(),
                name: "work.slow".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let coord = SessionCoordinator::new(
        store.clone(),
        bus,
        belief,
        provider.clone(),
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
    );

    // Part A: Mid-turn Op::Steer
    coord
        .submit(Submission {
            id: "sub-turn1".into(),
            session_id: "ses-coord".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "start task".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();

    step1_started.notified().await;
    coord
        .submit(Submission {
            id: "sub-steer-1".into(),
            session_id: "ses-coord".into(),
            epoch: 0,
            lease: None,
            op: Op::Steer {
                text: "Focus on error handling".into(),
            },
        })
        .await
        .unwrap();

    timeout(Duration::from_secs(2), coord.await_idle("ses-coord"))
        .await
        .expect("turn 1 should finish promptly");

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1]
            .transcript
            .iter()
            .any(|m| m.content.contains("[Steer]: Focus on error handling")),
        "Step 2 transcript must include mid-turn steered instruction"
    );

    // Part B: Mid-turn Op::Interrupt bumps epoch and cancels immediately
    let epoch_before = coord.session_epoch("ses-coord");
    coord
        .submit(Submission {
            id: "sub-turn2".into(),
            session_id: "ses-coord".into(),
            epoch: epoch_before,
            lease: None,
            op: Op::UserPrompt {
                text: "run slow job".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();

    slow_started.notified().await;
    let interrupt_start = Instant::now();
    coord
        .submit(Submission {
            id: "sub-interrupt".into(),
            session_id: "ses-coord".into(),
            epoch: epoch_before,
            lease: None,
            op: Op::Interrupt,
        })
        .await
        .unwrap();

    timeout(Duration::from_secs(1), coord.await_idle("ses-coord"))
        .await
        .expect("interrupt must cancel turn immediately without waiting 10s");

    assert!(interrupt_start.elapsed() < Duration::from_millis(500));
    assert!(!completed_normally.load(Ordering::SeqCst));
    assert_eq!(coord.session_epoch("ses-coord"), epoch_before + 1);

    let events = store.list_events("ses-coord", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::ToolCallAborted { tool, .. } if tool == "work.slow"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    )));

    coord.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_8_persistent_transcript_monotonic_step_seq_and_tool_receipts_across_restart() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("restart.db");
    let exec_count = Arc::new(AtomicUsize::new(0));

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(SerializedMutateTool {
        name: "fs.write".into(),
        active: Arc::new(AtomicUsize::new(0)),
        max_concurrent_observed: Arc::new(AtomicUsize::new(0)),
        exec_count: exec_count.clone(),
        order_log: Arc::new(std::sync::Mutex::new(Vec::new())),
    }));

    // Run 1: execute mutating tool call with identical args.
    let (saved_step_seq, saved_transcript) = {
        let store = KernelStore::open(&db_path).await.unwrap();
        let phase1_last_seq = store
            .list_events("ses-aa-1", 0)
            .await
            .unwrap()
            .last()
            .map(|e| e.seq)
            .unwrap_or(0);
        let bus = EventBus::new(store.clone());
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "c-r1".into(),
                    name: "fs.write".into(),
                    arguments: serde_json::json!({"path": "main.rs", "tag": "same"}),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("run1 complete".into()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]),
        ]));

        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            SharedBeliefStore::new(),
            provider,
            registry.clone(),
            Arc::new(vikram_loop::PathLockTable::new()),
            Arc::new(vikram_loop::FileStampTracker::new()),
            LcmManager::default(),
            permissive_lease(dir.path().to_path_buf()),
            None,
            CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
        );

        coord
            .submit(Submission {
                id: "sub-1".into(),
                session_id: "ses-persist".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: "first prompt".into(),
                    delivery: vikram_kernel::DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(2), coord.await_idle("ses-persist"))
            .await
            .unwrap();

        let seq = coord.session_step_seq("ses-persist");
        let transcript = coord.transcript("ses-persist");
        assert_eq!(seq, 2);
        assert_eq!(exec_count.load(Ordering::SeqCst), 1);

        let receipts = store.list_tool_receipts("ses-persist").await.unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].tool, "fs.write");
        assert!(receipts[0].ok);

        coord.shutdown().await;
        store.shutdown().await.unwrap();
        (seq, transcript)
    };

    // Run 2: reopen store & new SessionCoordinator; verify transcript + step_seq reload and
    // identical mutating tool call executes fresh (no effect_log step_seq collision!).
    let reopened = KernelStore::open(&db_path).await.unwrap();
    let reopened_bus = EventBus::new(reopened.clone());
    let provider2 = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c-r2".into(),
                name: "fs.write".into(),
                arguments: serde_json::json!({"path": "main.rs", "tag": "same"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("run2 complete".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let coord2 = SessionCoordinator::new(
        reopened.clone(),
        reopened_bus,
        SharedBeliefStore::new(),
        provider2.clone(),
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
    );

    coord2.attach_session("ses-persist").await.unwrap();
    assert_eq!(coord2.session_step_seq("ses-persist"), saved_step_seq);
    assert_eq!(coord2.transcript("ses-persist"), saved_transcript);

    coord2
        .submit(Submission {
            id: "sub-2".into(),
            session_id: "ses-persist".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "second prompt".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(2), coord2.await_idle("ses-persist"))
        .await
        .unwrap();

    assert_eq!(coord2.session_step_seq("ses-persist"), 4);
    assert_eq!(
        exec_count.load(Ordering::SeqCst),
        2,
        "restarted session must advance step_seq and not collide in effect_log"
    );
    let reqs = provider2.recorded_requests();
    assert!(
        reqs[0]
            .transcript
            .iter()
            .any(|m| m.content == "first prompt")
    );
    assert!(
        reqs[0]
            .transcript
            .iter()
            .any(|m| m.content == "run1 complete")
    );

    let receipts = reopened.list_tool_receipts("ses-persist").await.unwrap();
    assert_eq!(receipts.len(), 2);

    coord2.shutdown().await;
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_9_lcm_fold_oldest_preserves_assistant_tool_pairs() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let lcm = LcmManager::default();

    let call = ToolCall {
        id: "call-42".into(),
        name: "fs.read".into(),
        arguments: serde_json::json!({"path": "lib.rs"}),
    };
    let mut transcript = vec![
        ChatMessage::user("initial question"),
        ChatMessage::assistant_tool_calls("reading file", vec![call.clone()]),
        ChatMessage::tool_result("call-42", "fn main() {}"),
        ChatMessage::user("follow up"),
    ];

    // keep_recent = 2 would land raw split at index 2 (Role::Tool), splitting the pair.
    let node = lcm
        .fold_oldest("ses-pair", 1, &mut transcript, 2, &store, &bus)
        .await
        .unwrap()
        .expect("should fold initial question without splitting tool pair");

    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0].role, Role::System);
    assert!(transcript[0].content.contains(&node.node_id));
    assert_eq!(transcript[1].role, Role::Assistant);
    assert_eq!(transcript[1].tool_calls, vec![call]);
    assert_eq!(transcript[2].role, Role::Tool);
    assert_eq!(transcript[2].tool_call_id.as_deref(), Some("call-42"));
    assert_eq!(transcript[3].role, Role::User);

    store.shutdown().await.unwrap();
}

struct ApprovalGatedTool {
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for ApprovalGatedTool {
    fn name(&self) -> &str {
        "shell.gated"
    }

    fn description(&self) -> &str {
        "Tool requiring interactive approval unless pre_approved"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        if !ctx.pre_approved {
            let cmd = input
                .get("cmd")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(ToolError::ApprovalRequired {
                preview: format!("execute `{cmd}`"),
            });
        }
        self.executions.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("gated ok"))
    }
}

async fn next_approval_request_id(
    rx: &mut tokio::sync::broadcast::Receiver<vikram_kernel::Event>,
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

#[tokio::test]
async fn test_10_interactive_approval_flow_allow_once_deny_and_allow_session() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let mut rx = bus.subscribe();

    let executions = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ApprovalGatedTool {
        executions: executions.clone(),
    }));

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1, Step 1: AllowOnce
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "a1".into(),
                name: "shell.gated".into(),
                arguments: serde_json::json!({"cmd": "step1"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Turn 1, Step 2: Deny
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "a2".into(),
                name: "shell.gated".into(),
                arguments: serde_json::json!({"cmd": "step2"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Turn 1, Step 3: AllowSession
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "a3".into(),
                name: "shell.gated".into(),
                arguments: serde_json::json!({"cmd": "step3"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Turn 1, Step 4: Should execute without prompting again
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "a4".into(),
                name: "shell.gated".into(),
                arguments: serde_json::json!({"cmd": "step4"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("all approval paths verified".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let coord = SessionCoordinator::new(
        store.clone(),
        bus,
        belief.clone(),
        provider.clone(),
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
    );

    coord
        .submit(Submission {
            id: "sub-approve-flow".into(),
            session_id: "ses-approve".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "run gated tool".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();

    // 1. AllowOnce
    let (req1, tool1, preview1) =
        timeout(Duration::from_secs(2), next_approval_request_id(&mut rx))
            .await
            .unwrap();
    assert_eq!(tool1, "shell.gated");
    assert!(preview1.contains("step1"));
    assert_eq!(
        belief.load().active_sessions["ses-approve"].state,
        SessionState::WaitingApproval
    );
    coord
        .submit(Submission {
            id: "app-1".into(),
            session_id: "ses-approve".into(),
            epoch: 0,
            lease: None,
            op: Op::Approve {
                request_id: req1,
                decision: ApprovalDecision::AllowOnce,
            },
        })
        .await
        .unwrap();

    // 2. Deny
    let (req2, _, preview2) = timeout(Duration::from_secs(2), next_approval_request_id(&mut rx))
        .await
        .unwrap();
    assert!(preview2.contains("step2"));
    coord
        .submit(Submission {
            id: "app-2".into(),
            session_id: "ses-approve".into(),
            epoch: 0,
            lease: None,
            op: Op::Approve {
                request_id: req2,
                decision: ApprovalDecision::Deny {
                    reason: Some("unsafe command".into()),
                },
            },
        })
        .await
        .unwrap();

    // 3. AllowSession
    let (req3, _, preview3) = timeout(Duration::from_secs(2), next_approval_request_id(&mut rx))
        .await
        .unwrap();
    assert!(preview3.contains("step3"));
    coord
        .submit(Submission {
            id: "app-3".into(),
            session_id: "ses-approve".into(),
            epoch: 0,
            lease: None,
            op: Op::Approve {
                request_id: req3,
                decision: ApprovalDecision::AllowSession,
            },
        })
        .await
        .unwrap();

    timeout(Duration::from_secs(2), coord.await_idle("ses-approve"))
        .await
        .unwrap();

    // Executed for AllowOnce, AllowSession, and automatic 4th step (3 times total; Deny skipped).
    assert_eq!(executions.load(Ordering::SeqCst), 3);

    let events = store.list_events("ses-approve", 0).await.unwrap();
    let approval_count = events
        .iter()
        .filter(|e| matches!(e.msg, EventMsg::ApprovalRequested { .. }))
        .count();
    assert_eq!(
        approval_count, 3,
        "4th call must skip approval after AllowSession"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.msg, EventMsg::AwakeableResolved { .. }))
            .count(),
        3
    );

    let reqs = provider.recorded_requests();
    assert!(
        reqs[2]
            .transcript
            .iter()
            .any(|m| m.content.contains("[approval denied: unsafe command]"))
    );

    coord.shutdown().await;
    store.shutdown().await.unwrap();
}

struct RecordingHook {
    log: Arc<std::sync::Mutex<Vec<String>>>,
    stop_vetoes_remaining: AtomicUsize,
}

#[async_trait]
impl LoopHook for RecordingHook {
    async fn on_pre_request(
        &self,
        _session_id: &str,
        step_num: u32,
        _request: &mut CompletionRequest,
    ) -> Result<HookDecision, LoopError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("pre_request:{step_num}"));
        Ok(HookDecision::Continue)
    }

    async fn on_pre_tool_use(
        &self,
        _session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookDecision, LoopError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("pre_tool:{}", call.name));
        Ok(HookDecision::Continue)
    }

    async fn on_post_tool_use(
        &self,
        _session_id: &str,
        call: &ToolCall,
        output: &mut ToolOutput,
    ) -> Result<HookDecision, LoopError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("post_tool:{}", call.name));
        Ok(HookDecision::ModifyText(format!(
            "{} [hooked]",
            output.text
        )))
    }

    async fn on_pre_compact(
        &self,
        _session_id: &str,
        _transcript: &[ChatMessage],
    ) -> Result<HookDecision, LoopError> {
        self.log.lock().unwrap().push("pre_compact".into());
        Ok(HookDecision::Continue)
    }

    async fn on_post_compact(
        &self,
        _session_id: &str,
        node: &LcmNodeRecord,
    ) -> Result<HookDecision, LoopError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("post_compact:{}", node.node_id));
        Ok(HookDecision::Continue)
    }

    async fn on_stop(
        &self,
        _session_id: &str,
        _assistant_text: &str,
        _state: &TurnPolicyState,
    ) -> Result<HookDecision, LoopError> {
        self.log.lock().unwrap().push("on_stop".into());
        let remaining = self.stop_vetoes_remaining.load(Ordering::SeqCst);
        if remaining > 0 {
            self.stop_vetoes_remaining
                .store(remaining - 1, Ordering::SeqCst);
            Ok(HookDecision::ForceContinue("double check".into()))
        } else {
            Ok(HookDecision::Continue)
        }
    }
}

struct MockPlanUpdateTool;

#[async_trait]
impl Tool for MockPlanUpdateTool {
    fn name(&self) -> &str {
        "plan.update"
    }

    fn description(&self) -> &str {
        "Updates plan tuple in KernelStore"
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

    async fn execute(
        &self,
        input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let status = input
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("done");
        ctx.store
            .put_tuple(BlackboardTuple {
                id: format!("plan-{}", ctx.session_id),
                space: "plans".to_owned(),
                kind: "plan".to_owned(),
                payload: serde_json::json!({
                    "session_id": ctx.session_id,
                    "step_seq": ctx.step_seq,
                    "steps": [{ "id": "p1", "title": "Implement feature", "status": status }]
                }),
                owner: ctx.session_id,
                expires_ms: i64::MAX as u64,
                created_ms: now_ms(),
            })
            .await?;
        Ok(ToolOutput::ok(format!("plan {status}")))
    }
}

#[tokio::test]
async fn test_11_six_hooks_and_plan_update_tuple_drive_stop_gate() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let hook_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook = Arc::new(RecordingHook {
        log: hook_log.clone(),
        stop_vetoes_remaining: AtomicUsize::new(10),
    });

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(MockPlanUpdateTool));

    // Seed an in_progress plan tuple before the turn.
    store
        .put_tuple(BlackboardTuple {
            id: "plan-ses-hooks".to_owned(),
            space: "plans".to_owned(),
            kind: "plan".to_owned(),
            payload: serde_json::json!({
                "session_id": "ses-hooks",
                "step_seq": 1,
                "steps": [{ "id": "p1", "title": "Implement feature", "status": "in_progress" }]
            }),
            owner: "ses-hooks".to_owned(),
            expires_ms: i64::MAX as u64,
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    let provider = ScriptedProvider::new(vec![
        // Step 1: premature stop -> StopGate::IncompletePlan vetoes (veto 1)
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done early".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 2: update plan to done
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "p-done".into(),
                name: "plan.update".into(),
                arguments: serde_json::json!({"status": "done"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 3: stop -> on_stop hook ForceContinue vetoes (veto 2 == max_vetoes)
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done after plan".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 4: stop -> bounded by max_vetoes=2, terminates cleanly without infinite loop
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("final answer".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let config = TurnPolicyConfig {
        max_vetoes: 2,
        proactive_compact_tokens: Some(45),
        keep_recent_messages: 2,
        hooks: vec![hook],
        ..Default::default()
    };

    let ladder = load_instruction_ladder(dir.path());
    let assembler = ContextAssembler::new(ladder);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![
        ChatMessage::user("old msg 1 ".repeat(10)),
        ChatMessage::assistant("old msg 2 ".repeat(10)),
        ChatMessage::user("current task"),
    ];

    let res = run_turn(
        TurnContext {
            session_id: "ses-hooks".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);

    let reqs = provider.recorded_requests();
    let step1_suffix: String = reqs[0]
        .volatile_suffix
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(step1_suffix.contains("[Active Plan]"));
    assert!(step1_suffix.contains("in_progress"));

    let events = store.list_events("ses-hooks", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::StopVetoed { gate, .. } if gate == "incomplete_plan"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::StopVetoed { gate, .. } if gate == "hook_on_stop"
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e.msg, EventMsg::ContextCompacted { .. })),
        "proactive compaction should have fired before overflow"
    );

    let log = hook_log.lock().unwrap().clone();
    assert!(log.iter().any(|entry| entry.starts_with("pre_request:")));
    assert!(log.iter().any(|entry| entry == "pre_tool:plan.update"));
    assert!(log.iter().any(|entry| entry == "post_tool:plan.update"));
    assert!(log.iter().any(|entry| entry == "pre_compact"));
    assert!(log.iter().any(|entry| entry.starts_with("post_compact:")));
    assert!(log.iter().any(|entry| entry == "on_stop"));

    assert!(
        res.transcript
            .iter()
            .any(|m| m.role == Role::Tool && m.content.contains("[hooked]"))
    );

    store.shutdown().await.unwrap();
}

struct AlwaysBlockingStopHook {
    active_flags: std::sync::Mutex<Vec<bool>>,
}

#[async_trait]
impl LoopHook for AlwaysBlockingStopHook {
    async fn on_stop(
        &self,
        _session_id: &str,
        _assistant_text: &str,
        _state: &TurnPolicyState,
    ) -> Result<HookDecision, LoopError> {
        panic!("loop should call on_stop_with_active");
    }

    async fn on_stop_with_active(
        &self,
        _session_id: &str,
        _assistant_text: &str,
        _state: &TurnPolicyState,
        stop_hook_active: bool,
    ) -> Result<HookDecision, LoopError> {
        self.active_flags.lock().unwrap().push(stop_hook_active);
        Ok(HookDecision::Deny("stop hook says not yet".into()))
    }
}

#[tokio::test]
async fn test_stop_hook_blocks_are_capped_and_report_active_flag() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let hook = Arc::new(AlwaysBlockingStopHook {
        active_flags: std::sync::Mutex::new(Vec::new()),
    });
    let registry = Arc::new(ToolRegistry::new());
    let end_turn = || {
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("answer".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])
    };
    let provider = ScriptedProvider::new(vec![end_turn(), end_turn(), end_turn()]);
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        max_stop_hook_blocks: 2,
        hooks: vec![hook.clone()],
        ..Default::default()
    };

    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("do the thing")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-stop-cap".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(
        *hook.active_flags.lock().unwrap(),
        vec![false, true, true],
        "first stop sees false; retries after a block see true; cap then lets stop through"
    );
    let events = store.list_events("ses-stop-cap", 0).await.unwrap();
    let hook_vetoes = events
        .iter()
        .filter(|e| matches!(&e.msg, EventMsg::StopVetoed { gate, .. } if gate == "hook_on_stop"))
        .count();
    assert_eq!(hook_vetoes, 2);

    store.shutdown().await.unwrap();
}

struct ObserveBeliefTool {
    belief: SharedBeliefStore,
    observed_active_tools: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for ObserveBeliefTool {
    fn name(&self) -> &str {
        "fs.edit_probe"
    }

    fn description(&self) -> &str {
        "Observes live active_tools belief during execution and reports an edited path"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let snap = self.belief.load();
        if let Some(sess) = snap.active_sessions.get(&ctx.session_id) {
            *self.observed_active_tools.lock().unwrap() = sess.active_tools.clone();
        }
        Ok(ToolOutput::ok("edited".repeat(40))
            .with_edited_paths(vec![PathBuf::from("src/widget.rs")])
            .with_verified_pass(true))
    }
}

#[tokio::test]
async fn test_12_proactive_compaction_renders_recently_edited_files_and_tracks_active_tools() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let observed_active = Arc::new(std::sync::Mutex::new(Vec::new()));

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ObserveBeliefTool {
        belief: belief.clone(),
        observed_active_tools: observed_active.clone(),
    }));

    let provider = ScriptedProvider::new(vec![
        // Step 1: run tool that edits src/widget.rs and emits >50 tokens of output
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "e1".into(),
                name: "fs.edit_probe".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        // Step 2: should receive [recently_edited_files] in volatile_suffix after proactive fold
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("finished".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let config = TurnPolicyConfig {
        proactive_compact_tokens: Some(40),
        keep_recent_messages: 1,
        ..Default::default()
    };

    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("edit widget")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-proactive".into(),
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
            belief: belief.clone(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(
        *observed_active.lock().unwrap(),
        vec!["fs.edit_probe".to_owned()]
    );
    assert!(
        belief.load().active_sessions["ses-proactive"]
            .active_tools
            .is_empty()
    );

    let reqs = provider.recorded_requests();
    let step2_suffix: String = reqs[1]
        .volatile_suffix
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        step2_suffix.contains("[recently_edited_files] src/widget.rs"),
        "expected recently_edited_files reminder in volatile_suffix after compaction, got: {step2_suffix}"
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn tier1_micro_compact_prunes_old_tool_outputs_to_cas_while_keeping_recent() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let lcm = LcmManager::default();

    let big_old_1 = "old-tool-output-1-".repeat(200); // > 2000 chars
    let big_old_2 = "old-tool-output-2-".repeat(200); // > 2000 chars
    let big_recent = "recent-tool-output-".repeat(200); // > 2000 chars, inside keep_recent
    let small_old = "short-ok".to_owned();

    let tc_old = ToolCall {
        id: "call_old_1".into(),
        name: "fs.read".into(),
        arguments: serde_json::json!({"path": "old.rs"}),
    };
    let tc_recent = ToolCall {
        id: "call_recent".into(),
        name: "fs.read".into(),
        arguments: serde_json::json!({"path": "recent.rs"}),
    };

    let mut transcript = vec![
        ChatMessage::user("start"),
        ChatMessage::assistant_tool_calls("", vec![tc_old]),
        ChatMessage::tool_result("call_old_1", &big_old_1),
        ChatMessage::tool_result("call_old_2", &big_old_2),
        ChatMessage::tool_result("call_small", &small_old),
        ChatMessage::assistant_tool_calls("", vec![tc_recent]),
        ChatMessage::tool_result("call_recent", &big_recent),
        ChatMessage::user("latest follow-up"),
    ];

    // keep_recent = 2 -> raw split = 6 (Tool call_recent), backs up to 5 (Assistant(tc_recent)).
    // So indices 0..5 are pruned, preserving indices 5..8 intact.
    let (pruned, saved) = lcm
        .prune_stale_tool_outputs(&mut transcript, 2, 2_000, &store)
        .await
        .unwrap();

    assert_eq!(pruned, 2);
    assert_eq!(saved, big_old_1.len() + big_old_2.len());
    assert!(transcript[2].content.starts_with(&format!(
        "[auto-pruned tool output ({} chars) -> cas://",
        big_old_1.len()
    )));
    assert!(transcript[3].content.starts_with(&format!(
        "[auto-pruned tool output ({} chars) -> cas://",
        big_old_2.len()
    )));
    // Small old output and recent big output must remain untouched.
    assert_eq!(transcript[4].content, small_old);
    assert_eq!(transcript[6].content, big_recent);

    // Verify original payload is stored in CAS and recoverable.
    let uri = transcript[2]
        .content
        .split("-> ")
        .nth(1)
        .unwrap()
        .trim_end_matches(']');
    let raw = store.get_artifact(uri).await.unwrap().unwrap();
    assert_eq!(String::from_utf8(raw).unwrap(), big_old_1);

    // Idempotent second pass does not re-prune already pruned outputs.
    let (pruned_again, saved_again) = lcm
        .prune_stale_tool_outputs(&mut transcript, 2, 2_000, &store)
        .await
        .unwrap();
    assert_eq!(pruned_again, 0);
    assert_eq!(saved_again, 0);

    store.shutdown().await.unwrap();
}

struct NoopReadTool;

#[async_trait]
impl Tool for NoopReadTool {
    fn name(&self) -> &str {
        "fs.noop"
    }

    fn description(&self) -> &str {
        "Fast PureRead tool"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("ok"))
    }
}

#[tokio::test]
async fn tier2_auto_compact_triggers_on_real_usage_and_falls_back_keep_recent() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(NoopReadTool));

    // Step 1 emits tiny transcript (~40 est tokens) but reports real prompt usage of
    // 9_000 input + 2_000 cache_read = 11_000 > threshold (10_000).
    // Transcript length after step 1 is 3 ([User, Assistant(tc), Tool]), which is <= keep_recent=6,
    // forcing Tier 2 to fall back through keep_recent=3 to keep_recent=1.
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c1".into(),
                name: "fs.noop".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 9_000,
                    output_tokens: 50,
                    reasoning_tokens: 0,
                    cache_read_tokens: 2_000,
                    cache_write_tokens: 0,
                },
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done after real-usage compaction".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 500,
                    output_tokens: 20,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ]),
    ]);

    let config = TurnPolicyConfig {
        proactive_compact_tokens: Some(10_000),
        keep_recent_messages: 6,
        strict_completion: false,
        ..Default::default()
    };

    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("run noop")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-real-usage".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);

    let events = store.list_events("ses-real-usage", 0).await.unwrap();
    assert!(
        events.iter().any(|e| matches!(
            e.msg,
            EventMsg::ContextCompacted {
                folded_messages: 1,
                ..
            }
        )),
        "expected Tier 2 compaction triggered by real usage with keep_recent fallback, events={events:?}"
    );
    assert!(
        res.transcript
            .iter()
            .any(|m| m.role == Role::System && m.content.starts_with("[LCM node ")),
        "expected LCM summary node in transcript"
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn set_auto_compact_toggles_threshold_dynamically() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(NoopReadTool));

    // Turn 1 (auto-compact disabled): step 1 runs tool + huge prompt usage, step 2 finishes without compacting.
    // Turn 2 (auto-compact enabled @ 50 tokens): step 1 compacts old messages before calling provider.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "c1".into(),
                name: "fs.noop".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 100_000,
                    output_tokens: 20,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("turn1 done".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("turn2 done".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let mut cfg = CoordinatorConfig::new(
        dir.path().to_path_buf(),
        vec![ChatMessage::system("sys ".repeat(30))],
    );
    cfg.policy.proactive_compact_tokens = Some(10_000);
    cfg.policy.keep_recent_messages = 2;
    cfg.policy.strict_completion = false;

    let coordinator = SessionCoordinator::new(
        store.clone(),
        bus,
        belief,
        provider,
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        cfg,
    );
    assert_eq!(coordinator.auto_compact_threshold(), Some(10_000));

    // Disable auto-compaction dynamically.
    coordinator
        .submit(Submission {
            id: "sub-off".into(),
            session_id: "ses-toggle".into(),
            epoch: 0,
            lease: None,
            op: Op::SetAutoCompact {
                enabled: false,
                threshold_tokens: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(coordinator.auto_compact_threshold(), None);

    coordinator
        .submit(Submission {
            id: "sub-t1".into(),
            session_id: "ses-toggle".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "first prompt ".repeat(20),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
    coordinator.await_idle("ses-toggle").await;

    let events_after_t1 = store.list_events("ses-toggle", 0).await.unwrap();
    assert!(
        !events_after_t1
            .iter()
            .any(|e| matches!(e.msg, EventMsg::ContextCompacted { .. })),
        "compaction must not run while disabled"
    );

    // Enable with default fallback first (None -> max(default, 8000) == 10000), then explicit 50.
    coordinator
        .submit(Submission {
            id: "sub-on-default".into(),
            session_id: "ses-toggle".into(),
            epoch: 0,
            lease: None,
            op: Op::SetAutoCompact {
                enabled: true,
                threshold_tokens: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(coordinator.auto_compact_threshold(), Some(10_000));

    coordinator
        .submit(Submission {
            id: "sub-on-50".into(),
            session_id: "ses-toggle".into(),
            epoch: 0,
            lease: None,
            op: Op::SetAutoCompact {
                enabled: true,
                threshold_tokens: Some(50),
            },
        })
        .await
        .unwrap();
    assert_eq!(coordinator.auto_compact_threshold(), Some(50));

    coordinator
        .submit(Submission {
            id: "sub-t2".into(),
            session_id: "ses-toggle".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "second prompt".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
    coordinator.await_idle("ses-toggle").await;

    let events_after_t2 = store.list_events("ses-toggle", 0).await.unwrap();
    assert!(
        events_after_t2
            .iter()
            .any(|e| matches!(e.msg, EventMsg::ContextCompacted { .. })),
        "compaction must trigger once re-enabled with threshold 50"
    );

    coordinator.shutdown().await;
    store.shutdown().await.unwrap();
}

struct SlowReadTool {
    delay: Duration,
}

#[async_trait]
impl Tool for SlowReadTool {
    fn name(&self) -> &str {
        "fs.slow_read"
    }

    fn description(&self) -> &str {
        "PureRead tool that sleeps for a fixed delay"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &serde_json::Value) -> Option<String> {
        input
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(self.delay).await;
        let path = input
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        Ok(ToolOutput::ok(format!("read:{path}")))
    }
}

#[tokio::test]
async fn streaming_executor_runs_multiple_read_tools_concurrently_in_parallel() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(SlowReadTool {
        delay: Duration::from_millis(80),
    }));

    let mut executor = StreamingToolExecutor::new(
        "ses-parallel-reads",
        1,
        1,
        dir.path().to_path_buf(),
        registry,
        store.clone(),
        bus,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        permissive_lease(dir.path().to_path_buf()),
        CancellationToken::new(),
        4,
    );

    let start = Instant::now();
    executor
        .enqueue(ToolCall {
            id: "r1".into(),
            name: "fs.slow_read".into(),
            arguments: serde_json::json!({ "path": "same_or_diff.rs" }),
        })
        .await;
    executor
        .enqueue(ToolCall {
            id: "r2".into(),
            name: "fs.slow_read".into(),
            arguments: serde_json::json!({ "path": "same_or_diff.rs" }),
        })
        .await;
    let results = executor.finish_all().await;
    let elapsed = start.elapsed();

    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| !r.output.is_error));
    assert!(
        elapsed < Duration::from_millis(140),
        "expected two 80ms PureRead tools to overlap concurrently (<140ms), took {elapsed:?}"
    );

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn allow_always_persists_across_coordinator_and_store_reopen() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("allow-always.db");

    // Phase 1: Approve tool with ApprovalDecision::AllowAlways
    {
        let store = KernelStore::open(&db_path).await.unwrap();
        let phase1_last_seq = store
            .list_events("ses-aa-1", 0)
            .await
            .unwrap()
            .last()
            .map(|e| e.seq)
            .unwrap_or(0);
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();
        let mut rx = bus.subscribe();

        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(ApprovalGatedTool {
            executions: executions.clone(),
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "aa1".into(),
                    name: "shell.gated".into(),
                    arguments: serde_json::json!({"cmd": "first"}),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("done phase 1".into()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]),
        ]));

        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider,
            registry,
            Arc::new(vikram_loop::PathLockTable::new()),
            Arc::new(vikram_loop::FileStampTracker::new()),
            LcmManager::default(),
            permissive_lease(dir.path().to_path_buf()),
            None,
            CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
        );

        coord
            .submit(Submission {
                id: "sub-aa-1".into(),
                session_id: "ses-aa-1".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: "run gated".into(),
                    delivery: vikram_kernel::DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();

        let (req_id, tool, _) = timeout(Duration::from_secs(2), next_approval_request_id(&mut rx))
            .await
            .unwrap();
        assert_eq!(tool, "shell.gated");

        coord
            .submit(Submission {
                id: "app-aa-1".into(),
                session_id: "ses-aa-1".into(),
                epoch: 0,
                lease: None,
                op: Op::Approve {
                    request_id: req_id,
                    decision: ApprovalDecision::AllowAlways,
                },
            })
            .await
            .unwrap();

        timeout(Duration::from_secs(2), coord.await_idle("ses-aa-1"))
            .await
            .unwrap();
        assert_eq!(executions.load(Ordering::SeqCst), 1);

        coord.shutdown().await;
        store.shutdown().await.unwrap();
    }

    // Phase 2: Reopen KernelStore and start a brand-new SessionCoordinator & new session.
    {
        let store = KernelStore::open(&db_path).await.unwrap();
        let phase1_last_seq = store
            .list_events("ses-aa-1", 0)
            .await
            .unwrap()
            .last()
            .map(|e| e.seq)
            .unwrap_or(0);
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();

        let executions = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new());
        registry.register_core(Arc::new(ApprovalGatedTool {
            executions: executions.clone(),
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedResponse::events(vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "aa2".into(),
                    name: "shell.gated".into(),
                    arguments: serde_json::json!({"cmd": "second"}),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]),
            ScriptedResponse::events(vec![
                ProviderEvent::TextDelta("done phase 2".into()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]),
        ]));

        let coord = SessionCoordinator::new(
            store.clone(),
            bus,
            belief,
            provider,
            registry,
            Arc::new(vikram_loop::PathLockTable::new()),
            Arc::new(vikram_loop::FileStampTracker::new()),
            LcmManager::default(),
            permissive_lease(dir.path().to_path_buf()),
            None,
            CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
        );

        coord
            .submit(Submission {
                id: "sub-aa-2".into(),
                session_id: "ses-aa-1".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: "run gated again".into(),
                    delivery: vikram_kernel::DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();

        timeout(Duration::from_secs(2), coord.await_idle("ses-aa-1"))
            .await
            .unwrap();
        assert_eq!(executions.load(Ordering::SeqCst), 1);

        let events = store
            .list_events("ses-aa-1", phase1_last_seq)
            .await
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.msg, EventMsg::ApprovalRequested { .. })),
            "AllowAlways must hydrate across reopen and skip approval prompt"
        );

        coord.shutdown().await;
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn ask_user_tool_unblocks_via_answer_ask_user_and_falls_back_headless() {
    use vikram_loop::{AskUserTool, PendingQuestionRegistry, Tool, ToolContext};

    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let question_registry = Arc::new(PendingQuestionRegistry::new());

    let ask_tool = Arc::new(AskUserTool::new(question_registry.clone(), bus.clone()));

    // 1. Headless fallback when no subscribers are attached
    assert_eq!(bus.subscriber_count(), 0);
    let headless_out = ask_tool
        .execute(
            serde_json::json!({
                "question": "Pick a color",
                "choices": ["red", "blue"]
            }),
            ToolContext {
                session_id: "ses-headless".into(),
                step_seq: 1,
                workspace_root: dir.path().to_path_buf(),
                cancel: CancellationToken::new(),
                store: store.clone(),
                locks: Arc::new(vikram_loop::PathLockTable::new()),
                stamps: Arc::new(vikram_loop::FileStampTracker::new()),
                lease: permissive_lease(dir.path().to_path_buf()),
                pre_approved: false,
            },
        )
        .await
        .unwrap();
    let headless_json: serde_json::Value = serde_json::from_str(&headless_out.text).unwrap();
    assert_eq!(headless_json["answered"], serde_json::json!(false));
    assert_eq!(
        headless_json["reason"],
        serde_json::json!("no_interactive_listener")
    );
    assert!(headless_json["hint"].as_str().is_some());

    // 2. Interactive flow with subscriber + Op::AnswerAskUser via SessionCoordinator
    let mut rx = bus.subscribe();
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(ask_tool);

    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "ask-call-1".into(),
                name: "ask.user".into(),
                arguments: serde_json::json!({
                    "question": "Deploy target?",
                    "choices": ["staging", "prod"]
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("deploying to staging".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let coord = SessionCoordinator::new(
        store.clone(),
        bus,
        belief,
        provider.clone(),
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
    )
    .with_question_registry(question_registry);

    coord
        .submit(Submission {
            id: "sub-ask".into(),
            session_id: "ses-ask".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPromptMultimodal {
                text: "deploy app".into(),
                images: vec![vikram_kernel::ImageAttachment {
                    media_type: "image/png".into(),
                    data_base64: "AQID".into(),
                    label: Some("arch.png".into()),
                }],
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();

    let (ask_req_id, question, choices) = timeout(Duration::from_secs(2), async {
        loop {
            let ev = rx.recv().await.unwrap();
            if let EventMsg::AskUserRequested {
                request_id,
                question,
                choices,
            } = ev.msg
            {
                break (request_id, question, choices);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(question, "Deploy target?");
    assert_eq!(choices, vec!["staging".to_owned(), "prod".to_owned()]);

    coord
        .submit(Submission {
            id: "sub-ans".into(),
            session_id: "ses-ask".into(),
            epoch: 0,
            lease: None,
            op: Op::AnswerAskUser {
                request_id: ask_req_id,
                answer: "staging".into(),
            },
        })
        .await
        .unwrap();

    timeout(Duration::from_secs(2), coord.await_idle("ses-ask"))
        .await
        .unwrap();

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].transcript[0].images.len(), 1);
    assert_eq!(reqs[0].transcript[0].images[0].media_type, "image/png");
    assert!(
        reqs[1]
            .transcript
            .iter()
            .any(|m| m.content.contains("\"answered\":true") && m.content.contains("staging"))
    );

    coord.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn test_malformed_tool_call_rejection_preserves_sibling_calls_and_round() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ReadWithTimestampsTool {
        name: "fs.read".into(),
        started_at: Arc::new(std::sync::Mutex::new(None)),
        finished_at: Arc::new(std::sync::Mutex::new(None)),
    }));

    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::ToolCallRejected {
            call: ToolCall {
                id: "bad".into(),
                name: "fs.read".into(),
                arguments: serde_json::json!({}),
            },
            content: "the call to `fs.read` was not executed: invalid JSON. Re-issue the call with arguments as a JSON object.".into(),
        },
        ProviderEvent::ToolCallComplete(ToolCall {
            id: "good".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        }),
        ProviderEvent::Finished {
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage::default(),
        },
    ])]);

    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::new();
    let mut transcript = vec![ChatMessage::user("read a.rs")];
    let lease = permissive_lease(dir.path().to_path_buf());
    let cancel = CancellationToken::new();

    let outcome = run_step(vikram_loop::StepParams {
        session_id: "ses-rejected-tool",
        epoch: 1,
        step_num: 1,
        step_seq: 1,
        workspace_root: dir.path().to_path_buf(),
        provider: &provider,
        registry: &registry,
        assembler: &assembler,
        cache_guard: &mut cache_guard,
        volatile: &Default::default(),
        transcript: &mut transcript,
        store: &store,
        bus: &bus,
        belief: None,
        locks: &Arc::new(vikram_loop::PathLockTable::new()),
        stamps: &Arc::new(vikram_loop::FileStampTracker::new()),
        lease: &lease,
        approvals: None,
        permissions: vikram_loop::PermissionPosture::Bypass,
        reasoning: Default::default(),
        hooks: &[],
        cancel: &cancel,
        disable_tools: false,
        wrap_up_prompt: None,
        stream_silence_timeout: Duration::from_secs(60),
        max_output_tokens: 512,
        max_concurrency: 8,
    })
    .await
    .expect("rejected tool call must not abort the step");

    assert_eq!(
        outcome
            .tool_calls
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        vec!["bad", "good"]
    );
    assert_eq!(outcome.tool_results.len(), 2);
    assert_eq!(outcome.tool_results[0].call_id, "bad");
    assert!(outcome.tool_results[0].output.is_error);
    assert!(
        outcome.tool_results[0].output.text.contains("Re-issue"),
        "output: {:?}",
        outcome.tool_results[0].output
    );
    assert_eq!(outcome.tool_results[1].call_id, "good");
    assert!(!outcome.tool_results[1].output.is_error);
    assert_eq!(outcome.tool_results[1].output.text, "read ok");

    let assistant = transcript
        .iter()
        .find(|m| m.role == Role::Assistant)
        .expect("assistant tool-call message");
    assert_eq!(
        assistant
            .tool_calls
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        vec!["bad", "good"]
    );
    let tool_messages: Vec<_> = transcript.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(tool_messages.len(), 2);
    assert_eq!(tool_messages[0].tool_call_id.as_deref(), Some("bad"));
    assert!(tool_messages[0].content.contains("Re-issue"));
    assert_eq!(tool_messages[1].tool_call_id.as_deref(), Some("good"));
    assert_eq!(tool_messages[1].content, "read ok");

    store.shutdown().await.unwrap();
}

struct LeaseProbeTool;

#[async_trait]
impl Tool for LeaseProbeTool {
    fn name(&self) -> &str {
        "lease.probe"
    }
    fn description(&self) -> &str {
        "Reports the execution lease this call runs under."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(
            serde_json::json!({
                "allowed_tools": ctx.lease.allowed_tools,
                "writable_roots": ctx.lease.writable_roots,
                "allow_network": ctx.lease.allow_network,
            })
            .to_string(),
        ))
    }
}

#[tokio::test]
async fn test_submission_lease_attenuates_session_tools() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());

    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(LeaseProbeTool));

    let probe_step = || {
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "probe-1".into(),
                name: "lease.probe".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ])
    };
    let done_step = || {
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        probe_step(),
        done_step(),
        probe_step(),
        done_step(),
    ]));

    let coord = SessionCoordinator::new(
        store.clone(),
        bus,
        SharedBeliefStore::new(),
        provider,
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        CoordinatorConfig::new(dir.path().to_path_buf(), vec![ChatMessage::system("sys")]),
    );

    let now = now_ms();
    let attenuated = CapabilityLease::new_root(
        now,
        now + 3_600_000,
        Some(["lease.probe".to_owned()].into_iter().collect()),
        vec![],
        false,
        0,
    );

    coord
        .submit(Submission {
            id: "sub-attenuated".into(),
            session_id: "ses-lease-attenuated".into(),
            epoch: 0,
            lease: Some(attenuated),
            op: Op::UserPrompt {
                text: "probe lease".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
    timeout(
        Duration::from_secs(5),
        coord.await_idle("ses-lease-attenuated"),
    )
    .await
    .expect("attenuated turn should finish");

    let attenuated_transcript = coord.transcript("ses-lease-attenuated");
    let probe_output = attenuated_transcript
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("probe tool result")
        .content
        .clone();
    assert!(
        probe_output.contains("\"allow_network\":false"),
        "submission lease must shrink network: {probe_output}"
    );
    assert!(
        probe_output.contains("\"writable_roots\":[]"),
        "submission lease must shrink writable roots: {probe_output}"
    );
    assert!(
        probe_output.contains("lease.probe"),
        "submission lease must restrict tools: {probe_output}"
    );

    coord
        .submit(Submission {
            id: "sub-default".into(),
            session_id: "ses-lease-default".into(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "probe lease".into(),
                delivery: vikram_kernel::DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
    timeout(
        Duration::from_secs(5),
        coord.await_idle("ses-lease-default"),
    )
    .await
    .expect("default turn should finish");

    let default_transcript = coord.transcript("ses-lease-default");
    let default_output = default_transcript
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("probe tool result")
        .content
        .clone();
    assert!(
        default_output.contains("\"allow_network\":true"),
        "no submission lease keeps coordinator default: {default_output}"
    );
    assert!(
        default_output.contains("\"allowed_tools\":null"),
        "no submission lease keeps coordinator default tools: {default_output}"
    );

    coord.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_coordinator_uses_configured_model_context_window_for_compaction() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let registry = Arc::new(ToolRegistry::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("first turn complete".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("second turn complete".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let mut cfg = CoordinatorConfig::new(
        dir.path().to_path_buf(),
        vec![ChatMessage::system("sys ".repeat(30))],
    );
    cfg.policy.proactive_compact_tokens = Some(10_000);
    cfg.policy.keep_recent_messages = 1;
    cfg.policy.strict_completion = false;
    cfg.policy.model_context_window = Some(100);

    let coordinator = SessionCoordinator::new(
        store.clone(),
        bus,
        SharedBeliefStore::new(),
        provider,
        registry,
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        LcmManager::default(),
        permissive_lease(dir.path().to_path_buf()),
        None,
        cfg,
    );

    for (id, text) in [
        ("sub-window-1", "first prompt"),
        ("sub-window-2", "second prompt"),
    ] {
        coordinator
            .submit(Submission {
                id: id.into(),
                session_id: "ses-model-window".into(),
                epoch: 0,
                lease: None,
                op: Op::UserPrompt {
                    text: text.into(),
                    delivery: vikram_kernel::DeliveryMode::Queue,
                },
            })
            .await
            .unwrap();
        timeout(
            Duration::from_secs(5),
            coordinator.await_idle("ses-model-window"),
        )
        .await
        .expect("window-aware turn should finish");
    }

    let events = store.list_events("ses-model-window", 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event.msg, EventMsg::ContextCompacted { .. })),
        "model context window must lower the live compaction threshold below the static threshold"
    );

    coordinator.shutdown().await;
    store.shutdown().await.unwrap();
}

struct ClassMarkerTool {
    name: &'static str,
    effect: ToolEffectClass,
    shell: bool,
}

#[async_trait]
impl Tool for ClassMarkerTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "permission class marker tool"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        self.effect
    }

    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    fn is_shell(&self) -> bool {
        self.shell
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("ok"))
    }
}

struct DelegateLeaseProbe {
    captured: Arc<std::sync::Mutex<Option<CapabilityLease>>>,
}

#[async_trait]
impl Tool for DelegateLeaseProbe {
    fn name(&self) -> &str {
        "subagent.spawn"
    }

    fn description(&self) -> &str {
        "test delegate probe"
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

    async fn execute(
        &self,
        _input: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        *self.captured.lock().unwrap() = Some(ctx.lease.clone());
        Ok(ToolOutput::ok("delegated"))
    }
}

#[tokio::test]
async fn plan_posture_delegation_narrows_child_lease_to_read_and_meta() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let captured = Arc::new(std::sync::Mutex::new(None));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(ClassMarkerTool {
        name: "fs.read",
        effect: ToolEffectClass::PureRead,
        shell: false,
    }));
    registry.register_core(Arc::new(ClassMarkerTool {
        name: "fs.write",
        effect: ToolEffectClass::Mutating,
        shell: false,
    }));
    registry.register_core(Arc::new(ClassMarkerTool {
        name: "shell.run",
        effect: ToolEffectClass::Mutating,
        shell: true,
    }));
    registry.register_core(Arc::new(ClassMarkerTool {
        name: "goal.set",
        effect: ToolEffectClass::Mutating,
        shell: false,
    }));
    registry.register_core(Arc::new(DelegateLeaseProbe {
        captured: captured.clone(),
    }));
    let lease = permissive_lease(dir.path().to_path_buf());
    let mut executor = StreamingToolExecutor::new(
        "ses-plan-delegate",
        0,
        1,
        dir.path().to_path_buf(),
        registry,
        store.clone(),
        bus.clone(),
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        lease,
        CancellationToken::new(),
        1,
    )
    .with_permissions(vikram_loop::PermissionPosture::Plan);

    executor
        .enqueue(ToolCall {
            id: "d1".into(),
            name: "subagent.spawn".into(),
            arguments: serde_json::json!({}),
        })
        .await;
    let results = executor.finish_all().await;
    assert_eq!(results.len(), 1);
    assert!(!results[0].output.is_error, "{}", results[0].output.text);

    let child_lease = captured.lock().unwrap().clone().expect("delegate executed");
    let allowed = child_lease.allowed_tools.expect("child lease constrained");
    assert!(allowed.contains("fs.read"));
    assert!(allowed.contains("goal.set"));
    assert!(allowed.contains("subagent.spawn"));
    assert!(!allowed.contains("fs.write"));
    assert!(!allowed.contains("shell.run"));
    assert!(child_lease.writable_roots.is_empty());
}

struct PassingGoalCheckRunner {
    observed: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl vikram_loop::GoalCheckRunner for PassingGoalCheckRunner {
    fn checker_identity(&self) -> &str {
        "test-goal-checker"
    }

    async fn run_goal_check(
        &self,
        _workspace_root: &Path,
        check: &str,
    ) -> Result<VerifyResult, LoopError> {
        self.observed.lock().unwrap().push(check.to_owned());
        Ok(VerifyResult {
            passed: true,
            skipped: false,
            summary: format!("`{check}` passed"),
        })
    }
}

#[tokio::test]
async fn goal_with_check_requires_harness_attestation_before_satisfied() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::with_builtins());
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "g-set".into(),
                name: "goal.set".into(),
                arguments: serde_json::json!({
                    "condition": "tests pass",
                    "check": "cargo test"
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "g-self-report".into(),
                name: "goal.update".into(),
                arguments: serde_json::json!({"verification": "passed", "status": "satisfied"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done early".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "g-satisfy".into(),
                name: "goal.update".into(),
                arguments: serde_json::json!({"status": "satisfied"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("all work complete".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner = Arc::new(PassingGoalCheckRunner {
        observed: observed.clone(),
    });
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        goal_check_runner: Some(runner),
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("finish the task")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-goal-check".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(*observed.lock().unwrap(), vec!["cargo test".to_owned()]);
    let events = store.list_events("ses-goal-check", 0).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        &event.msg,
        EventMsg::StopVetoed { gate, .. } if gate == "goal_incomplete"
    )));
    let stored = vikram_loop::goal::load_session_goal(&store, "ses-goal-check")
        .await
        .unwrap()
        .expect("goal persisted");
    assert_eq!(stored.status(), vikram_loop::goal::GoalStatus::Satisfied);
    let provenance = stored
        .verification_provenance()
        .expect("harness provenance recorded");
    assert_eq!(provenance.checker, "test-goal-checker");
    assert_eq!(provenance.check, "cargo test");
    assert!(provenance.passed);
}

#[tokio::test]
async fn goal_contract_gates_final_reply_until_verified_satisfied() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::with_builtins());
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "g-set".into(),
                name: "goal.set".into(),
                arguments: serde_json::json!({"condition": "tests pass"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done early".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "g-done".into(),
                name: "goal.update".into(),
                arguments: serde_json::json!({"verification": "passed", "status": "satisfied"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("all work complete".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("finish the task")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-goal".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 4, "goal veto must force one extra step");
    let suffix: String = reqs[1]
        .volatile_suffix
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(suffix.contains("[Active Goal]"));
    assert!(suffix.contains("Active"));

    let events = store.list_events("ses-goal", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::StopVetoed { gate, .. } if gate == "goal_incomplete"
    )));

    let goal = vikram_loop::goal::load_session_goal(&store, "ses-goal")
        .await
        .unwrap()
        .expect("goal persisted");
    assert_eq!(goal.status(), vikram_loop::goal::GoalStatus::Satisfied);
    assert_eq!(
        goal.verification(),
        Some(vikram_loop::goal::GoalVerification::Passed)
    );
}

struct CapturingCritic {
    seen: Arc<std::sync::Mutex<Vec<Vec<PathBuf>>>>,
}

#[async_trait]
impl vikram_loop::CompletionCritic for CapturingCritic {
    async fn review(
        &self,
        request: vikram_loop::CriticRequest<'_>,
    ) -> Result<vikram_loop::CriticVerdict, vikram_loop::LoopError> {
        self.seen
            .lock()
            .unwrap()
            .push(request.edited_paths.to_vec());
        Ok(vikram_loop::CriticVerdict::Approve {
            notes: "approved".into(),
        })
    }
}

struct EditWithVerifyTool;

#[async_trait]
impl Tool for EditWithVerifyTool {
    fn name(&self) -> &str {
        "edit.probe"
    }

    fn description(&self) -> &str {
        "Edits a file and marks verification passing"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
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
        Ok(ToolOutput::ok("edited and verified")
            .with_edited_paths(vec![PathBuf::from("src/foo.rs")])
            .with_verified_pass(true))
    }
}

#[tokio::test]
async fn critic_receives_edited_paths_without_compaction_even_for_question_turns() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(EditWithVerifyTool));
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "e1".into(),
                name: "edit.probe".into(),
                arguments: serde_json::json!({}),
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
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let critic = Arc::new(CapturingCritic { seen: seen.clone() });
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        critic: Some(critic),
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("What does this project do?")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-critic-edit".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0], vec![PathBuf::from("src/foo.rs")]);
}

#[tokio::test]
async fn queued_steer_updates_task_class_for_the_next_request() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);
    store
        .enqueue_inbox(
            "steer-1",
            "ses-steer",
            vikram_kernel::DeliveryMode::Steer,
            "Refactor the sandbox gate across all crates",
            now_ms(),
        )
        .await
        .unwrap();
    store
        .put_tuple(BlackboardTuple {
            id: "plan-ses-steer".into(),
            space: "plans".into(),
            kind: "plan".into(),
            payload: serde_json::json!({
                "session_id": "ses-steer",
                "step_seq": 1,
                "steps": [{ "id": "p1", "title": "Done", "status": "done" }]
            }),
            owner: "ses-steer".into(),
            expires_ms: i64::MAX as u64,
            created_ms: now_ms(),
        })
        .await
        .unwrap();
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("finish the task")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-steer".into(),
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
            config: TurnPolicyConfig {
                max_vetoes: 4,
                strict_completion: true,
                proactive_compact_tokens: None,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    let suffix = requests[0]
        .volatile_suffix
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(suffix.contains("[Task Class] complex"), "{suffix}");
    assert!(
        transcript
            .iter()
            .any(|message| message.content.contains("[Steer]: Refactor"))
    );
}

struct FakeCritic {
    calls: Arc<AtomicUsize>,
}

impl vikram_loop::CompletionCritic for FakeCritic {
    fn review<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _request: vikram_loop::CriticRequest<'life1>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<vikram_loop::CriticVerdict, vikram_loop::LoopError>,
                > + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Ok(vikram_loop::CriticVerdict::Reject {
                    reasons: vec!["tests were not run".into()],
                })
            } else {
                Ok(vikram_loop::CriticVerdict::Approve {
                    notes: "verified".into(),
                })
            }
        })
    }
}

#[tokio::test]
async fn completion_critic_veto_reasks_agent_and_allows_after_approval() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("finished first".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("finished with verification".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);
    let critic = Arc::new(FakeCritic {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        critic: Some(critic.clone()),
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("finish the task")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-critic".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(critic.calls.load(Ordering::SeqCst), 2);
    assert_eq!(provider.recorded_requests().len(), 2);
    let events = store.list_events("ses-critic", 0).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.msg,
        EventMsg::StopVetoed { gate, reason }
            if gate == "critic_rejected" && reason.contains("tests were not run")
    )));
}

#[tokio::test]
async fn question_turn_skips_completion_critic_and_renders_task_class() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("it is a terminal agent runtime".into()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);
    let critic = Arc::new(FakeCritic {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        critic: Some(critic.clone()),
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user("What does this project do?")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-question".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(critic.calls.load(Ordering::SeqCst), 0);
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .volatile_suffix
            .iter()
            .any(|message| message.content.contains("[Task Class] question")),
        "volatile suffix: {:?}",
        requests[0].volatile_suffix
    );
}

#[tokio::test]
async fn complex_turn_renders_plan_guidance_and_runs_critic() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("first attempt".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("verified attempt".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);
    let critic = Arc::new(FakeCritic {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let config = TurnPolicyConfig {
        max_vetoes: 4,
        strict_completion: true,
        critic: Some(critic.clone()),
        proactive_compact_tokens: None,
        ..Default::default()
    };
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user(
        "Refactor the sandbox gate across all crates so every spawn is gated",
    )];
    store
        .put_tuple(BlackboardTuple {
            id: "plan-ses-complex".into(),
            space: "plans".into(),
            kind: "plan".into(),
            payload: serde_json::json!({
                "session_id": "ses-complex",
                "step_seq": 1,
                "steps": [{ "id": "p1", "title": "Done", "status": "done" }]
            }),
            owner: "ses-complex".into(),
            expires_ms: i64::MAX as u64,
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    let res = run_turn(
        TurnContext {
            session_id: "ses-complex".into(),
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

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert_eq!(critic.calls.load(Ordering::SeqCst), 2);
    let requests = provider.recorded_requests();
    assert!(
        requests[0].volatile_suffix.iter().any(|message| {
            message.content.contains("[Task Class] complex")
                && message.content.contains("plan.update")
        }),
        "volatile suffix: {:?}",
        requests[0].volatile_suffix
    );
    assert!(
        requests[0]
            .volatile_suffix
            .iter()
            .any(|message| message.content.contains("[Intent]")),
        "volatile suffix: {:?}",
        requests[0].volatile_suffix
    );
}

#[tokio::test]
async fn complex_turn_without_a_plan_is_vetoed_until_plan_update_records_steps() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(MockPlanUpdateTool));
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done early".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "plan-1".into(),
                name: "plan.update".into(),
                arguments: serde_json::json!({"status": "done"}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done with plan".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user(
        "Refactor the sandbox gate across all crates",
    )];

    let res = run_turn(
        TurnContext {
            session_id: "ses-plan-required".into(),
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
            config: TurnPolicyConfig {
                max_vetoes: 4,
                strict_completion: true,
                proactive_compact_tokens: None,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 3);
    let first_suffix = requests[0]
        .volatile_suffix
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        first_suffix.contains("[Intent] plan_required"),
        "{first_suffix}"
    );
    assert!(
        first_suffix.contains("plan.update"),
        "suggested capabilities should mention plan.update: {first_suffix}"
    );
    let events = store.list_events("ses-plan-required", 0).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        &event.msg,
        EventMsg::StopVetoed { gate, .. } if gate == "plan_required"
    )));
}

#[tokio::test]
async fn plan_document_satisfies_plan_requirement_and_renders_in_context() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = Arc::new(ToolRegistry::new());
    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("done".into()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);
    store
        .put_tuple(BlackboardTuple {
            id: "plan-doc-ses-plan-doc".into(),
            space: "plans".into(),
            kind: "plan_doc".into(),
            payload: serde_json::json!({
                "session_id": "ses-plan-doc",
                "step_seq": 1,
                "document": "# Plan\n- Scope: refactor sandbox gate"
            }),
            owner: "ses-plan-doc".into(),
            expires_ms: i64::MAX as u64,
            created_ms: now_ms(),
        })
        .await
        .unwrap();
    let assembler = ContextAssembler::new(load_instruction_ladder(dir.path()));
    let mut cache_guard = PromptCacheGuard::new();
    let lcm = LcmManager::default();
    let mut transcript = vec![ChatMessage::user(
        "Refactor the sandbox gate across all crates",
    )];

    let res = run_turn(
        TurnContext {
            session_id: "ses-plan-doc".into(),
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
            config: TurnPolicyConfig {
                proactive_compact_tokens: None,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    let suffix = requests[0]
        .volatile_suffix
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(suffix.contains("[Plan Document]"), "{suffix}");
    assert!(
        suffix.contains("# Plan") && suffix.contains("refactor sandbox gate"),
        "{suffix}"
    );
}

#[tokio::test]
async fn turn_claim_guard_reprompts_with_tool_choice_required_and_tracks_acted() {
    let dir = TempDir::new().unwrap();
    let registry = ToolRegistry::new();
    registry.register_core(Arc::new(EchoMutatingTool));
    let registry = Arc::new(registry);

    // Step 1: assistant claims it created a file without calling any tool.
    // Step 2: re-prompted with ToolChoice::Required, assistant calls echo_mutating.
    // Step 3: assistant finishes with "Done."
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("I've created the output file.".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_1".into(),
                name: "echo_mutating".into(),
                arguments: serde_json::json!({ "msg": "ok" }),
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

    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::default();
    let mut transcript = vec![ChatMessage::user("Create the output file")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-claim-guard".into(),
            epoch: 1,
            starting_step_seq: 0,
            workspace_root: dir.path().to_path_buf(),
            provider: &provider,
            registry,
            assembler: &assembler,
            cache_guard: &mut cache_guard,
            lcm: &LcmManager::default(),
            store,
            bus,
            belief: SharedBeliefStore::new(),
            locks: Arc::new(vikram_loop::PathLockTable::new()),
            stamps: Arc::new(vikram_loop::FileStampTracker::new()),
            lease: permissive_lease(dir.path().to_path_buf()),
            cancel: CancellationToken::new(),
            config: TurnPolicyConfig {
                proactive_compact_tokens: None,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert!(res.acted, "mutating tool executed so acted must be true");
    let opts = provider.recorded_options();
    assert_eq!(opts.len(), 3);
    assert_eq!(opts[0].tool_choice, None);
    assert!(!opts[0].failover_locked);
    assert_eq!(opts[1].tool_choice, Some(vikram_loop::ToolChoice::Required));
    assert!(!opts[1].failover_locked);
    assert!(
        opts[2].failover_locked,
        "failover must lock once acted == true"
    );
}

struct EchoMutatingTool;

#[async_trait::async_trait]
impl vikram_loop::Tool for EchoMutatingTool {
    fn name(&self) -> &str {
        "echo_mutating"
    }
    fn description(&self) -> &str {
        "Mutating test tool"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": { "msg": { "type": "string" } } })
    }
    fn effect_class(&self, _input: &serde_json::Value) -> vikram_loop::ToolEffectClass {
        vikram_loop::ToolEffectClass::Mutating
    }
    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: vikram_loop::ToolContext,
    ) -> Result<vikram_loop::ToolOutput, vikram_loop::ToolError> {
        Ok(vikram_loop::ToolOutput::ok("ok"))
    }
}

#[tokio::test]
async fn turn_surfaces_hidden_tool_failure_when_prose_omits_it() {
    let dir = TempDir::new().unwrap();
    let registry = ToolRegistry::new();
    registry.register_core(Arc::new(FailingTool));
    let registry = Arc::new(registry);

    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call_fail".into(),
                name: "failing_tool".into(),
                arguments: serde_json::json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Everything succeeded!".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let assembler = ContextAssembler::new(vec![ChatMessage::system("sys")]);
    let mut cache_guard = PromptCacheGuard::default();
    let mut transcript = vec![ChatMessage::user("Run the failing tool")];

    let res = run_turn(
        TurnContext {
            session_id: "ses-hidden-fail".into(),
            epoch: 1,
            starting_step_seq: 0,
            workspace_root: dir.path().to_path_buf(),
            provider: &provider,
            registry,
            assembler: &assembler,
            cache_guard: &mut cache_guard,
            lcm: &LcmManager::default(),
            store,
            bus,
            belief: SharedBeliefStore::new(),
            locks: Arc::new(vikram_loop::PathLockTable::new()),
            stamps: Arc::new(vikram_loop::FileStampTracker::new()),
            lease: permissive_lease(dir.path().to_path_buf()),
            cancel: CancellationToken::new(),
            config: TurnPolicyConfig {
                proactive_compact_tokens: None,
                ..Default::default()
            },
            verify_runner: None,
            auto_compact_override: None,
        },
        &mut transcript,
    )
    .await
    .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert!(res.hidden_failure_surfaced);
    assert!(
        res.final_text.contains("disk quota exceeded"),
        "expected real failure summary in final_text, got: {}",
        res.final_text
    );
}

struct FailingTool;

#[async_trait::async_trait]
impl vikram_loop::Tool for FailingTool {
    fn name(&self) -> &str {
        "failing_tool"
    }
    fn description(&self) -> &str {
        "Always returns an error"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    fn effect_class(&self, _input: &serde_json::Value) -> vikram_loop::ToolEffectClass {
        vikram_loop::ToolEffectClass::PureRead
    }
    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: vikram_loop::ToolContext,
    ) -> Result<vikram_loop::ToolOutput, vikram_loop::ToolError> {
        Ok(vikram_loop::ToolOutput::error("disk quota exceeded"))
    }
}
