use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{
    ApprovalDecision, CapabilityLease, Event, EventBus, EventMsg, KernelStore, now_ms,
};
use vikram_loop::permissions::{
    PermissionLayers, PermissionPolicy, PermissionRule, RuleEffect, SavedPermissionStore,
};
use vikram_loop::{
    PermissionPosture, SessionApprovals, StreamingToolExecutor, Tool, ToolCall, ToolContext,
    ToolEffectClass, ToolError, ToolOutput, ToolRegistry,
};
use vikram_policy::TaintState;

fn permissive_lease(workspace: PathBuf) -> CapabilityLease {
    let now = now_ms();
    CapabilityLease::new_root(now, now + 3_600_000, None, vec![workspace], true, 3)
}

struct RecordingShellTool {
    name: String,
    executions: Arc<AtomicUsize>,
    started: Arc<Notify>,
}

#[async_trait]
impl Tool for RecordingShellTool {
    fn name(&self) -> &str {
        &self.name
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
        ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        self.executions.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        let command = input
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        Ok(ToolOutput::ok(format!("ran: {command}")))
    }
}

struct Harness {
    executor: StreamingToolExecutor,
    started: Arc<Notify>,
    executions: Arc<AtomicUsize>,
    store: KernelStore,
    bus: EventBus,
    /// Keeps the workspace directory alive for the lease.
    #[allow(dead_code)]
    dir: TempDir,
}

async fn build_executor(
    posture: PermissionPosture,
    session_id: &str,
    configure: impl FnOnce(StreamingToolExecutor) -> StreamingToolExecutor,
    approvals: SessionApprovals,
    taint: Option<Arc<Mutex<TaintState>>>,
) -> Harness {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let started = Arc::new(Notify::new());
    let executions = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(ToolRegistry::new());
    registry.register_core(Arc::new(RecordingShellTool {
        name: "shell.echo".into(),
        executions: executions.clone(),
        started: started.clone(),
    }));
    let mut executor = StreamingToolExecutor::new(
        session_id,
        1,
        1,
        dir.path().to_path_buf(),
        registry,
        store.clone(),
        bus.clone(),
        Arc::new(vikram_loop::PathLockTable::new()),
        Arc::new(vikram_loop::FileStampTracker::new()),
        permissive_lease(dir.path().to_path_buf()),
        CancellationToken::new(),
        8,
    )
    .with_approvals(approvals)
    .with_permissions(posture);
    if let Some(taint) = taint {
        executor = executor.with_taint(taint);
    }
    let executor = configure(executor);
    Harness {
        executor,
        started,
        executions,
        store,
        bus,
        dir,
    }
}

fn shell_call(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "shell.echo".into(),
        arguments: serde_json::json!({ "command": command }),
    }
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

async fn approval_requests(store: &KernelStore, session_id: &str) -> Vec<(String, String, String)> {
    store
        .list_events(session_id, 0)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|ev| match ev.msg {
            EventMsg::ApprovalRequested {
                request_id,
                tool,
                preview,
            } => Some((request_id, tool, preview)),
            _ => None,
        })
        .collect()
}

async fn settle_approval(store: &KernelStore, request_id: &str, decision: ApprovalDecision) {
    store
        .resolve_awakeable(
            request_id,
            serde_json::to_value(decision).unwrap(),
            now_ms(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn allow_rule_skips_posture_approval_and_unmatched_calls_fall_back() {
    // AcceptEdits asks for shell commands by default; a matching allow rule settles that ask.
    let harness = build_executor(
        PermissionPosture::AcceptEdits,
        "ses-rule-allow",
        |ex| ex.with_permission_rules([PermissionRule::allow("bash", "echo *")]),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        store,
        ..
    } = harness;
    executor.enqueue(shell_call("c1", "echo hi")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(!results[0].aborted);
    assert!(!results[0].output.is_error, "{}", results[0].output.text);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(results[0].output.text.contains("ran: echo hi"));
    timeout(Duration::from_millis(100), started.notified())
        .await
        .expect("matching allow rule runs the tool");
    assert!(
        approval_requests(&store, "ses-rule-allow").await.is_empty(),
        "an allow rule must not raise an approval request"
    );

    // An unmatched command falls back to the AcceptEdits posture ask and waits for approval.
    let harness = build_executor(
        PermissionPosture::AcceptEdits,
        "ses-rule-fallback",
        |ex| ex.with_permission_rules([PermissionRule::allow("bash", "echo *")]),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        store,
        bus,
        ..
    } = harness;
    let mut rx = bus.subscribe();
    executor.enqueue(shell_call("c2", "make")).await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    let (request_id, tool, preview) =
        timeout(Duration::from_secs(2), next_approval_request(&mut rx))
            .await
            .expect("unmatched command falls back to posture ask");
    assert_eq!(tool, "shell.echo");
    assert_eq!(preview, "make");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(50), started.notified())
            .await
            .is_err(),
        "tool must wait for approval when no rule matched"
    );
    settle_approval(&store, &request_id, ApprovalDecision::AllowOnce).await;
    let results = timeout(Duration::from_secs(2), finishing)
        .await
        .unwrap()
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn deny_rule_produces_the_posture_denial_shape_without_executing() {
    let harness = build_executor(
        PermissionPosture::Bypass,
        "ses-rule-deny",
        |ex| ex.with_permission_rules([PermissionRule::deny("bash", "git *")]),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        store,
        ..
    } = harness;
    executor.enqueue(shell_call("d1", "git status")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].aborted, "deny rule must abort the call");
    assert!(results[0].output.is_error);
    assert!(
        results[0].output.text.contains("denied by permission rule"),
        "{}",
        results[0].output.text
    );
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(50), started.notified())
            .await
            .is_err(),
        "denied call must not execute"
    );
    assert!(
        approval_requests(&store, "ses-rule-deny").await.is_empty(),
        "deny must not raise an approval request"
    );

    // Compare shape with an ordinary posture denial (Plan refuses shell before execution).
    let harness = build_executor(
        PermissionPosture::Plan,
        "ses-rule-plan",
        |ex| ex,
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        executions,
        ..
    } = harness;
    executor.enqueue(shell_call("d2", "git status")).await;
    let plan_results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert_eq!(plan_results[0].aborted, results[0].aborted);
    assert_eq!(plan_results[0].output.is_error, results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ask_rule_creates_approval_and_allow_session_settles_followups() {
    let approvals = SessionApprovals::new();
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-ask",
        |ex| ex.with_permission_rules([PermissionRule::ask("bash", "git *")]),
        approvals.clone(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        store,
        bus,
        ..
    } = harness;
    let mut rx = bus.subscribe();
    executor.enqueue(shell_call("a1", "git status")).await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    let (request_id, tool, preview) =
        timeout(Duration::from_secs(2), next_approval_request(&mut rx))
            .await
            .expect("ask rule must create an approval request");
    assert_eq!(tool, "shell.echo");
    assert_eq!(preview, "git status");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(50), started.notified())
            .await
            .is_err(),
        "ask rule must hold execution until approval"
    );

    settle_approval(&store, &request_id, ApprovalDecision::AllowSession).await;
    let results = timeout(Duration::from_secs(2), finishing)
        .await
        .unwrap()
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);

    // The session answer for the exact action settles the same ask rule next time.
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-ask-session",
        |ex| ex.with_permission_rules([PermissionRule::ask("bash", "git *")]),
        approvals,
        None,
    )
    .await;
    let Harness {
        mut executor,
        executions,
        store,
        ..
    } = harness;
    executor.enqueue(shell_call("a2", "git status")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(
        approval_requests(&store, "ses-rule-ask-session")
            .await
            .is_empty(),
        "AllowSession must settle a rule ask for the exact action"
    );
}

#[tokio::test]
async fn layered_saved_fallback_settles_agent_ask_in_executor() {
    let layers = PermissionLayers::new()
        .with_agent([PermissionRule::ask("bash", "*")])
        .with_saved([PermissionRule::allow("bash", "cargo *")]);
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-layers",
        |ex| ex.with_permission_layers(layers),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        executions,
        store,
        ..
    } = harness;
    executor.enqueue(shell_call("l1", "cargo test")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(
        approval_requests(&store, "ses-rule-layers")
            .await
            .is_empty(),
        "saved fallback allow should settle the agent ask"
    );

    // A command outside the saved rule still asks.
    let layers = PermissionLayers::new()
        .with_agent([PermissionRule::ask("bash", "*")])
        .with_saved([PermissionRule::allow("bash", "cargo *")]);
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-layers-ask",
        |ex| ex.with_permission_layers(layers),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        executions,
        store,
        bus,
        ..
    } = harness;
    let mut rx = bus.subscribe();
    executor.enqueue(shell_call("l2", "git status")).await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    let (request_id, _, preview) = timeout(Duration::from_secs(2), next_approval_request(&mut rx))
        .await
        .expect("unsaved command remains an ask");
    assert_eq!(preview, "git status");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    settle_approval(&store, &request_id, ApprovalDecision::AllowOnce).await;
    let results = timeout(Duration::from_secs(2), finishing)
        .await
        .unwrap()
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
}

#[tokio::test]
async fn allow_rule_cannot_bypass_taint_downgrade_or_destructive_floor() {
    // Tainted run: the allow rule's Allow is downgraded to an approval with the existing preview.
    let taint = Arc::new(Mutex::new(TaintState::new()));
    taint.lock().unwrap().mark_tainted();
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-taint",
        |ex| ex.with_permission_rules([PermissionRule::allow("bash", "*")]),
        SessionApprovals::new(),
        Some(taint),
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        store,
        bus,
        ..
    } = harness;
    let mut rx = bus.subscribe();
    executor.enqueue(shell_call("t1", "git status")).await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    let (request_id, _, preview) = timeout(Duration::from_secs(2), next_approval_request(&mut rx))
        .await
        .expect("taint downgrade must still require approval");
    assert!(
        preview.starts_with("[taint-downgraded] "),
        "taint preview shape changed: {preview}"
    );
    assert!(preview.ends_with("git status"), "{preview}");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(50), started.notified())
            .await
            .is_err()
    );
    settle_approval(&store, &request_id, ApprovalDecision::AllowOnce).await;
    let results = timeout(Duration::from_secs(2), finishing)
        .await
        .unwrap()
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);

    // Destructive command: an allow rule cannot lift the destructive floor silently.
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-destructive",
        |ex| ex.with_permission_rules([PermissionRule::allow("bash", "rm -rf *")]),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        store,
        bus,
        ..
    } = harness;
    let mut rx = bus.subscribe();
    executor.enqueue(shell_call("t2", "rm -rf build")).await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    let (request_id, _, preview) = timeout(Duration::from_secs(2), next_approval_request(&mut rx))
        .await
        .expect("destructive command must still ask even with an allow rule");
    assert_eq!(preview, "rm -rf build");
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(50), started.notified())
            .await
            .is_err()
    );
    settle_approval(&store, &request_id, ApprovalDecision::AllowOnce).await;
    let results = timeout(Duration::from_secs(2), finishing)
        .await
        .unwrap()
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn allow_rule_cannot_widen_hardline_plan_or_unattended_denials() {
    // Hardline: no posture or rule runs it, including bypass + blanket allow.
    let harness = build_executor(
        PermissionPosture::Bypass,
        "ses-rule-hardline",
        |ex| ex.with_permission_rules([PermissionRule::allow("*", "*")]),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        started,
        executions,
        ..
    } = harness;
    executor.enqueue(shell_call("h1", "rm -rf /")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert!(results[0].aborted);
    assert!(results[0].output.is_error);
    assert!(
        results[0].output.text.contains("hardline"),
        "expected hardline refusal, got: {}",
        results[0].output.text
    );
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(50), started.notified())
            .await
            .is_err()
    );

    // Plan and Unattended refusals are not widened by an allow rule.
    for (posture, expected) in [
        (PermissionPosture::Plan, "plan mode is read-only"),
        (
            PermissionPosture::Unattended,
            "unattended refuses anything that would need a human",
        ),
    ] {
        let harness = build_executor(
            posture,
            "ses-rule-denial",
            |ex| ex.with_permission_rules([PermissionRule::allow("*", "*")]),
            SessionApprovals::new(),
            None,
        )
        .await;
        let Harness {
            mut executor,
            started,
            executions,
            ..
        } = harness;
        executor.enqueue(shell_call("h2", "git status")).await;
        let results = timeout(Duration::from_secs(2), executor.finish_all())
            .await
            .unwrap();
        assert!(
            results[0].aborted,
            "{} must keep refusing",
            posture.as_str()
        );
        assert!(results[0].output.is_error);
        assert!(
            results[0].output.text.contains(expected),
            "{}: {}",
            posture.as_str(),
            results[0].output.text
        );
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        assert!(
            timeout(Duration::from_millis(50), started.notified())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn permission_policy_builder_and_saved_store_rules_work_together() {
    // A generic PermissionPolicy (override then fallback) can be attached directly.
    let policy = PermissionPolicy::fallback(
        PermissionPolicy::from_rule(PermissionRule::ask("bash", "*")),
        PermissionPolicy::from_rule(PermissionRule::allow("bash", "echo *")),
    );
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-policy",
        |ex| ex.with_permission_policy(policy),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        executions,
        store,
        ..
    } = harness;
    executor.enqueue(shell_call("p1", "echo hi")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(
        approval_requests(&store, "ses-rule-policy")
            .await
            .is_empty()
    );

    // The saved-approval store round-trips rules with serde JSON and fallback semantics.
    let dir = TempDir::new().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let saved = SavedPermissionStore::new(dir.path().join("vikram_home"));
    saved
        .record_for_workspace(&workspace, true, "bash", &["echo hi".to_owned()])
        .unwrap();
    let rules = saved
        .load_for_workspace(&workspace, true)
        .unwrap()
        .expect("trusted workspace has saved rules");
    assert_eq!(rules.evaluate("bash", "echo hi"), Some(RuleEffect::Allow));
    let policy = saved
        .fallback_policy_for_project(
            PermissionPolicy::from_rule(PermissionRule::ask("bash", "*")),
            &SavedPermissionStore::project_id_for_root(&workspace),
        )
        .unwrap();
    assert_eq!(policy.evaluate("bash", "echo hi"), Some(RuleEffect::Allow));
    assert_eq!(policy.evaluate("bash", "make"), Some(RuleEffect::Ask));
}

#[tokio::test]
async fn allow_always_persists_saved_rule_only_for_trusted_store_and_settles_followup() {
    let home = TempDir::new().unwrap();
    let saved = SavedPermissionStore::new(home.path().to_path_buf());
    let saved_for_executor = saved.clone();
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-allow-always",
        move |ex| {
            ex.with_permission_rules([PermissionRule::ask("bash", "*")])
                .with_saved_permissions(saved_for_executor)
        },
        SessionApprovals::new(),
        None,
    )
    .await;
    let workspace_root = harness.dir.path().to_path_buf();
    let Harness {
        mut executor,
        executions,
        store,
        bus,
        ..
    } = harness;
    let mut rx = bus.subscribe();
    executor.enqueue(shell_call("aa1", "git status")).await;
    let finishing = tokio::spawn(async move { executor.finish_all().await });
    let (request_id, _, preview) = timeout(Duration::from_secs(2), next_approval_request(&mut rx))
        .await
        .expect("ask rule raises approval before AllowAlways persistence");
    assert_eq!(preview, "git status");
    settle_approval(&store, &request_id, ApprovalDecision::AllowAlways).await;
    let results = timeout(Duration::from_secs(2), finishing)
        .await
        .unwrap()
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);

    // AllowAlways persisted a project-scoped saved allow rule for exactly the approved resource.
    let saved_rules = saved
        .load_for_workspace(&workspace_root, true)
        .unwrap()
        .expect("trusted workspace has saved rules");
    assert_eq!(
        saved_rules.evaluate("shell.echo", "git status"),
        Some(RuleEffect::Allow)
    );
    assert_eq!(
        saved_rules.evaluate("shell.echo", "git push"),
        None,
        "saved AllowAlways must not cover a different command"
    );

    // Saved rules layer as a fallback that settles the primary ask without being reloaded from
    // the store by the follow-up executor.
    let fallback_policy = PermissionPolicy::fallback(
        PermissionPolicy::from_rule(PermissionRule::ask("bash", "*")),
        PermissionPolicy::from_rules(saved_rules.0),
    );
    let harness = build_executor(
        PermissionPosture::Auto,
        "ses-rule-allow-always-followup",
        move |ex| ex.with_permission_policy(fallback_policy),
        SessionApprovals::new(),
        None,
    )
    .await;
    let Harness {
        mut executor,
        executions,
        store,
        ..
    } = harness;
    executor.enqueue(shell_call("aa2", "git status")).await;
    let results = timeout(Duration::from_secs(2), executor.finish_all())
        .await
        .unwrap();
    assert!(!results[0].aborted && !results[0].output.is_error);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert!(
        approval_requests(&store, "ses-rule-allow-always-followup")
            .await
            .is_empty(),
        "saved fallback allow must settle the primary ask"
    );
}
