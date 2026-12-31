use async_trait::async_trait;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use vikram_hive::{
    AdversarialVerifier, BotDefinition, BotListTool, BotRegistry, BotRunTool, BotRunner,
    CommandWorkspaceCheck, HiveDefinition, HiveError, HiveMember, HiveMemberKind, HiveMessageTool,
    HiveOrchestrator, HiveRegistry, HiveStatusTool, HiveTask, PathLeaseRegistry,
    SerialMergeIntegrator, SubagentRunner, SubagentSpawnTool, SubagentSpec, TaskGraph, TaskStatus,
    VERIFIER_READONLY_TOOLS, Verdict, WorkspaceCheck,
};
use vikram_kernel::{
    CapabilityLease, EventBus, KernelStore, SharedBeliefStore, TokenUsage, TurnOutcome, now_ms,
};
use vikram_loop::{
    ChatMessage, CompletionRequest, Provider, ProviderError, ProviderEvent, ProviderStream,
    ScriptedProvider, ScriptedResponse, StopReason, Tool, ToolCall, ToolContext, ToolEffectClass,
    ToolRegistry, locks::FileStampTracker, locks::PathLockTable,
};
use vikram_sandbox::SandboxProfile;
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

#[test]
fn dag_rejects_cycles_and_orders_dependencies() {
    // 1. Valid diamond DAG: a -> b, a -> c, (b, c) -> d
    let mut dag = TaskGraph::new();
    dag.add_task(HiveTask::new("a", "Root", "m1", "step a"))
        .unwrap();
    dag.add_task(HiveTask::new("b", "Left", "m2", "step b").with_depends_on(vec!["a".to_owned()]))
        .unwrap();
    dag.add_task(HiveTask::new("c", "Right", "m3", "step c").with_depends_on(vec!["a".to_owned()]))
        .unwrap();
    dag.add_task(
        HiveTask::new("d", "Join", "m4", "step d")
            .with_depends_on(vec!["b".to_owned(), "c".to_owned()]),
    )
    .unwrap();

    dag.validate_acyclic().unwrap();
    assert!(!dag.is_complete());

    let ready_ids = |g: &TaskGraph| -> Vec<String> {
        g.ready_tasks().into_iter().map(|t| t.id.clone()).collect()
    };

    assert_eq!(ready_ids(&dag), vec!["a"]);
    dag.mark_running("a").unwrap();
    assert!(ready_ids(&dag).is_empty());
    dag.mark_verifying("a").unwrap();
    dag.mark_merged("a").unwrap();

    assert_eq!(ready_ids(&dag), vec!["b", "c"]);
    dag.mark_running("b").unwrap();
    dag.mark_running("c").unwrap();
    dag.mark_merged("b").unwrap();
    // d still blocked until c is also Merged
    assert!(ready_ids(&dag).is_empty());

    dag.mark_merged("c").unwrap();
    assert_eq!(ready_ids(&dag), vec!["d"]);
    dag.mark_running("d").unwrap();
    dag.mark_merged("d").unwrap();
    assert!(dag.is_complete());
    assert!(dag.all_merged());

    // 2. Cyclic DAG: x -> y -> z -> x
    let mut cyclic = TaskGraph::new();
    cyclic
        .add_task(HiveTask::new("x", "X", "m1", "x").with_depends_on(vec!["z".to_owned()]))
        .unwrap();
    cyclic
        .add_task(HiveTask::new("y", "Y", "m1", "y").with_depends_on(vec!["x".to_owned()]))
        .unwrap();
    cyclic
        .add_task(HiveTask::new("z", "Z", "m1", "z").with_depends_on(vec!["y".to_owned()]))
        .unwrap();
    assert!(matches!(
        cyclic.validate_acyclic(),
        Err(HiveError::CycleDetected(_))
    ));

    // 3. Self-cycle: s -> s
    let mut self_cycle = TaskGraph::new();
    self_cycle
        .add_task(HiveTask::new("s", "S", "m1", "s").with_depends_on(vec!["s".to_owned()]))
        .unwrap();
    assert!(matches!(
        self_cycle.validate_acyclic(),
        Err(HiveError::CycleDetected(_))
    ));
}

#[tokio::test]
async fn path_leases_block_overlapping_writes_and_expire_on_ttl() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let leases = PathLeaseRegistry::new(store.clone());

    let acquired = leases
        .try_acquire(
            "holder-a",
            &[PathBuf::from("./crates/vikram-hive/src")],
            5_000,
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(acquired.len(), 1);
    assert_eq!(acquired[0].path, PathBuf::from("crates/vikram-hive/src"));

    // Child path conflict for another holder
    let child_err = leases
        .try_acquire(
            "holder-b",
            &[PathBuf::from("crates/vikram-hive/src/lib.rs")],
            5_000,
            2_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(child_err, HiveError::LeaseConflict { .. }));

    // Parent path conflict for another holder
    let parent_err = leases
        .try_acquire(
            "holder-b",
            &[PathBuf::from("crates/vikram-hive")],
            5_000,
            2_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(parent_err, HiveError::LeaseConflict { .. }));

    // Non-overlapping sibling path succeeds
    leases
        .try_acquire(
            "holder-b",
            &[PathBuf::from("crates/vikram-hive/tests/a.rs")],
            5_000,
            2_000,
        )
        .await
        .unwrap();

    // Same holder re-acquiring succeeds
    leases
        .try_acquire(
            "holder-a",
            &[PathBuf::from("crates/vikram-hive/src/dag.rs")],
            5_000,
            2_000,
        )
        .await
        .unwrap();

    // Explicit release frees holder-a's leases immediately
    let released = leases.release("holder-a", 2_500).await.unwrap();
    assert_eq!(released, 2);

    // Now holder-b can acquire crates/vikram-hive/src/lib.rs with short TTL=500ms
    leases
        .try_acquire(
            "holder-b",
            &[PathBuf::from("crates/vikram-hive/src/lib.rs")],
            500,
            3_000,
        )
        .await
        .unwrap();

    // Still conflicting at 3_499ms
    assert!(matches!(
        leases
            .try_acquire(
                "holder-c",
                &[PathBuf::from("crates/vikram-hive/src/lib.rs")],
                1_000,
                3_499,
            )
            .await,
        Err(HiveError::LeaseConflict { .. })
    ));

    // Expired at 3_500ms: holder-c succeeds
    leases
        .try_acquire(
            "holder-c",
            &[PathBuf::from("crates/vikram-hive/src/lib.rs")],
            1_000,
            3_500,
        )
        .await
        .unwrap();

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn subagent_runs_on_loop_in_isolated_worktree_and_returns_cas_artifact() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();

    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = tool_registry_fs();
    let parent_lease = root_lease(repo_root);

    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "tc-1".to_owned(),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "src/feature.txt",
                    "content": "hello from isolated worktree\n"
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Implemented src/feature.txt in worktree.".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let spec = SubagentSpec {
        name: "feature-writer".to_owned(),
        objective: "Write src/feature.txt".to_owned(),
        model_hint: Some("grok-fast".to_owned()),
        allowed_tools: Some(HashSet::from(["fs.read".to_owned(), "fs.write".to_owned()])),
        writable_roots: vec![PathBuf::from("src")],
        use_worktree: true,
        max_steps: None,
    };

    let result = SubagentRunner
        .run(
            &spec,
            &parent_lease,
            repo_root,
            &provider,
            registry.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(result.outcome, TurnOutcome::Completed);
    assert!(result.artifact_uri.starts_with("cas://"));
    let branch = result
        .worktree_branch
        .clone()
        .expect("worktree branch must be present");
    let diff = result.diff_summary.clone().expect("diff summary present");
    assert!(diff.contains("src/feature.txt"), "diff was: {diff}");

    // Main working tree remains completely clean because edits happened in isolated worktree.
    assert!(!repo_root.join("src/feature.txt").exists());

    // CAS artifact contains full transcript and output.
    let artifact_bytes = store
        .get_artifact(&result.artifact_uri)
        .await
        .unwrap()
        .expect("CAS artifact must exist");
    let artifact_json: serde_json::Value = serde_json::from_slice(&artifact_bytes).unwrap();
    assert_eq!(artifact_json["session_id"], result.session_id);
    assert!(artifact_json["transcript"].as_array().unwrap().len() >= 3);

    // Also exercise SubagentSpawnTool on a read-only subagent.
    let spawn_tool = SubagentSpawnTool::new(
        Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("read-only check ok".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ])])),
        registry,
        bus,
        belief,
        SandboxProfile::Off,
    );
    let spawn_out = vikram_loop::Tool::execute(
        &spawn_tool,
        serde_json::json!({
            "name": "ro-checker",
            "objective": "Check repo",
            "use_worktree": false
        }),
        ToolContext {
            session_id: "parent-ses".to_owned(),
            step_seq: 1,
            workspace_root: repo_root.to_path_buf(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: parent_lease,
            pre_approved: false,
        },
    )
    .await
    .unwrap();
    assert!(!spawn_out.is_error);
    assert!(spawn_out.text.contains("read-only check ok"));

    // Silence unused branch warning & ensure branch exists in git.
    let show = StdCommand::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", &branch])
        .output()
        .unwrap();
    assert!(show.status.success());

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn bot_persists_in_store_and_executes_reusably_with_scoped_lease() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let db_dir = TempDir::new().unwrap();
    let db_path = db_dir.path().join("bots.db");

    // 1. Persist permanent bot in file-backed KernelStore, then shut down and reopen.
    {
        let store = KernelStore::open(&db_path).await.unwrap();
        let registry = BotRegistry::new(store.clone());
        let bot = BotDefinition {
            id: "bot-grok-auditor".to_owned(),
            name: "grok-auditor".to_owned(),
            role: "security-auditor".to_owned(),
            soul_prompt: "SOUL: You are Grok Auditor; never mutate files.".to_owned(),
            preferred_model: Some("grok-3".to_owned()),
            allowed_tools: Some(HashSet::from(["fs.read".to_owned(), "bot.list".to_owned()])),
            writable_roots: Vec::new(),
            allow_network: false,
            created_ms: now_ms(),
        };
        registry.save_bot(&bot).await.unwrap();
        store.shutdown().await.unwrap();
    }

    let store = KernelStore::open(&db_path).await.unwrap();
    let bot_reg = BotRegistry::new(store.clone());
    let loaded = bot_reg
        .get_bot_by_name("grok-auditor")
        .await
        .unwrap()
        .expect("bot must persist across store restart");
    assert_eq!(loaded.role, "security-auditor");
    assert_eq!(bot_reg.list_bots().await.unwrap().len(), 1);

    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let tool_reg = tool_registry_fs();
    tool_reg.register_core(Arc::new(BotListTool));
    let parent_lease = root_lease(repo_root);

    // 2. Run 1: bot attempts `fs.write` (denied by scoped lease!) then answers.
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "b-tc-1".to_owned(),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "hacked.txt",
                    "content": "nope"
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Audit run 1 complete (write denied).".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        // Run 2: reusable second invocation of the same persisted bot
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "b-tc-2".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "README.md" }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("Audit run 2 complete.".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let run1 = BotRunner
        .run_bot(
            "grok-auditor",
            "Audit README.md",
            false,
            None,
            &parent_lease,
            repo_root,
            &provider,
            tool_reg.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(run1.outcome, TurnOutcome::Completed);
    assert!(!repo_root.join("hacked.txt").exists());

    // Invoke second time via BotRunTool
    let bot_run_tool = BotRunTool::new(
        Arc::new(provider.clone()),
        tool_reg.clone(),
        bus,
        belief,
        SandboxProfile::Off,
    );
    let run2_out = vikram_loop::Tool::execute(
        &bot_run_tool,
        serde_json::json!({
            "bot_name": "grok-auditor",
            "objective": "Second audit pass"
        }),
        ToolContext {
            session_id: "caller-ses".to_owned(),
            step_seq: 1,
            workspace_root: repo_root.to_path_buf(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: parent_lease,
            pre_approved: false,
        },
    )
    .await
    .unwrap();
    assert!(!run2_out.is_error);
    assert!(run2_out.text.contains("Audit run 2 complete."));

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[0].prefix[0]
            .content
            .contains("SOUL: You are Grok Auditor")
    );
    // Verify `fs.write` tool call in run 1 was denied by capability lease in transcript
    assert!(reqs[1].transcript.iter().any(|m| {
        m.content
            .contains("capability lease denies tool `fs.write`")
    }));

    store.shutdown().await.unwrap();
}

struct BadMarkerWorkspaceCheck;

#[async_trait]
impl WorkspaceCheck for BadMarkerWorkspaceCheck {
    async fn verify(&self, repo_root: &Path) -> Result<(), String> {
        let bad_path = repo_root.join("bad_module.rs");
        if bad_path.exists() {
            let content = std::fs::read_to_string(&bad_path).unwrap_or_default();
            if content.contains("BAD_MARKER") {
                return Err("forbidden BAD_MARKER detected".to_owned());
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct HiveRoutingProvider {
    verifier_requests: Mutex<Vec<CompletionRequest>>,
    observed_blackboard_in_downstream: Mutex<bool>,
}

impl HiveRoutingProvider {
    async fn respond(
        req: CompletionRequest,
        cancel: CancellationToken,
        events: Vec<ProviderEvent>,
    ) -> Result<ProviderStream, ProviderError> {
        ScriptedProvider::new(vec![ScriptedResponse::events(events)])
            .stream(req, cancel)
            .await
    }
}

#[async_trait]
impl Provider for HiveRoutingProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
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
        let has_tool_result = req
            .transcript
            .iter()
            .any(|m| m.role == vikram_loop::Role::Tool);

        if sys.contains("adversarial code reviewer") {
            self.verifier_requests.lock().unwrap().push(req.clone());
            let diff_section = first_user
                .split("Diff to Evaluate:")
                .nth(1)
                .unwrap_or_default();
            let has_bot = diff_section.contains("bot_output.rs");
            let has_good = diff_section.contains("good_module.rs");
            let has_bad = diff_section.contains("bad_module.rs");
            let json = if has_bot && has_good && !has_bad {
                r#"{"verdict":"approve","notes":"Verified bot_output.rs and good_module.rs; bad_module.rs cleanly rolled back."}"#
            } else {
                r#"{"verdict":"reject","reasons":["unexpected diff contents"]}"#
            };
            return Self::respond(
                req,
                cancel,
                vec![
                    ProviderEvent::TextDelta(json.to_owned()),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ],
            )
            .await;
        }

        if first_user.contains("| Task `t-bot`:") {
            let events = if !has_tool_result {
                vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: "tc-bot".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "bot_output.rs",
                            "content": "pub fn bot_fn() -> i32 { 1 }\n"
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ]
            } else {
                vec![
                    ProviderEvent::TextDelta("bot_output.rs implemented".to_owned()),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ]
            };
            return Self::respond(req, cancel, events).await;
        }

        if first_user.contains("| Task `t-good`:") {
            let events = if !has_tool_result {
                vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: "tc-good".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "good_module.rs",
                            "content": "pub fn good_fn() -> i32 { 2 }\n"
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ]
            } else {
                vec![
                    ProviderEvent::TextDelta("good_module.rs implemented".to_owned()),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ]
            };
            return Self::respond(req, cancel, events).await;
        }

        if first_user.contains("| Task `t-bad`:") {
            if first_user.contains("[Hive Blackboard Messages]")
                && first_user.contains("bot_output.rs implemented")
                && first_user.contains("good_module.rs implemented")
            {
                *self.observed_blackboard_in_downstream.lock().unwrap() = true;
            }
            let events = if !has_tool_result {
                vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: "tc-bad".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "bad_module.rs",
                            "content": "// BAD_MARKER\npub fn broken() {}\n"
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ]
            } else {
                vec![
                    ProviderEvent::TextDelta("bad_module.rs written".to_owned()),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ]
            };
            return Self::respond(req, cancel, events).await;
        }

        Err(ProviderError::Stream("unexpected prompt".to_owned()))
    }
}

#[tokio::test]
async fn hive_connects_bots_and_subagents_merges_parallel_worktrees_rolls_back_bad_merge_and_runs_adversarial_verifier()
 {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();

    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let tool_reg = tool_registry_fs();
    tool_reg.register_core(Arc::new(HiveMessageTool));
    tool_reg.register_core(Arc::new(HiveStatusTool));
    let parent_lease = root_lease(repo_root);

    // Register permanent specialist Bot
    BotRegistry::new(store.clone())
        .save_bot(&BotDefinition {
            id: "bot-coder".to_owned(),
            name: "coder-bot".to_owned(),
            role: "rust-coder".to_owned(),
            soul_prompt: "Write clean Rust modules.".to_owned(),
            preferred_model: None,
            allowed_tools: Some(HashSet::from(["fs.read".to_owned(), "fs.write".to_owned()])),
            writable_roots: vec![repo_root.to_path_buf()],
            allow_network: false,
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    // Collaborative Hive connecting permanent Bot + ephemeral Subagents
    let hive = HiveDefinition {
        id: "hive-alpha".to_owned(),
        name: "Alpha Hive".to_owned(),
        description: "Parallel Bot + Subagent code hive".to_owned(),
        members: vec![
            HiveMember {
                id: "m-bot".to_owned(),
                role: "bot-engineer".to_owned(),
                kind: HiveMemberKind::Bot {
                    bot_name: "coder-bot".to_owned(),
                },
            },
            HiveMember {
                id: "m-sub-good".to_owned(),
                role: "sub-good-engineer".to_owned(),
                kind: HiveMemberKind::Subagent {
                    spec: SubagentSpec {
                        name: "good-sub".to_owned(),
                        objective: String::new(),
                        model_hint: None,
                        allowed_tools: Some(HashSet::from([
                            "fs.read".to_owned(),
                            "fs.write".to_owned(),
                        ])),
                        writable_roots: vec![PathBuf::from("good_module.rs")],
                        use_worktree: true,
                        max_steps: None,
                    },
                },
            },
            HiveMember {
                id: "m-sub-bad".to_owned(),
                role: "sub-bad-engineer".to_owned(),
                kind: HiveMemberKind::Subagent {
                    spec: SubagentSpec {
                        name: "bad-sub".to_owned(),
                        objective: String::new(),
                        model_hint: None,
                        allowed_tools: Some(HashSet::from([
                            "fs.read".to_owned(),
                            "fs.write".to_owned(),
                        ])),
                        writable_roots: vec![PathBuf::from("bad_module.rs")],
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
        .add_task(
            HiveTask::new(
                "t-bot",
                "Write bot_output.rs",
                "m-bot",
                "Create bot_output.rs",
            )
            .with_writable_paths(vec![PathBuf::from("bot_output.rs")]),
        )
        .unwrap();
    graph
        .add_task(
            HiveTask::new(
                "t-good",
                "Write good_module.rs",
                "m-sub-good",
                "Create good_module.rs",
            )
            .with_writable_paths(vec![PathBuf::from("good_module.rs")]),
        )
        .unwrap();
    graph
        .add_task(
            HiveTask::new(
                "t-bad",
                "Write bad_module.rs",
                "m-sub-bad",
                "Create bad_module.rs",
            )
            .with_depends_on(vec!["t-bot".to_owned(), "t-good".to_owned()])
            .with_writable_paths(vec![PathBuf::from("bad_module.rs")]),
        )
        .unwrap();

    let provider = HiveRoutingProvider::default();
    let report = HiveOrchestrator
        .execute(
            &hive,
            &mut graph,
            "bot_output.rs and good_module.rs must merge; bad_module.rs must NOT land.",
            &parent_lease,
            repo_root,
            "main",
            &provider,
            tool_reg.clone(),
            store.clone(),
            bus,
            belief,
            &BadMarkerWorkspaceCheck,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Parallel Bot + Subagent tasks merged cleanly; bad task failed & rolled back
    assert_eq!(graph.get("t-bot").unwrap().status, TaskStatus::Merged);
    assert_eq!(graph.get("t-good").unwrap().status, TaskStatus::Merged);
    assert!(matches!(
        graph.get("t-bad").unwrap().status,
        TaskStatus::Failed { .. }
    ));
    assert!(!report.completed); // t-bad failed, even though verifier approved clean main

    assert!(repo_root.join("bot_output.rs").exists());
    assert!(repo_root.join("good_module.rs").exists());
    assert!(!repo_root.join("bad_module.rs").exists());

    // Downstream task saw upstream Hive blackboard messages
    assert!(*provider.observed_blackboard_in_downstream.lock().unwrap());
    let msgs = HiveRegistry::new(store.clone())
        .read_messages("hive-alpha", None)
        .await
        .unwrap();
    assert_eq!(msgs.len(), 3);

    // Final diff & AdversarialVerifier assertions
    assert!(report.final_diff.contains("bot_output.rs"));
    assert!(report.final_diff.contains("good_module.rs"));
    assert!(!report.final_diff.contains("bad_module.rs"));
    assert!(matches!(report.verdict, Verdict::Approve { .. }));

    // Verifier ran in fresh context (only 1 user message, zero generator transcript)
    {
        let verifier_reqs = provider.verifier_requests.lock().unwrap();
        assert_eq!(verifier_reqs.len(), 1);
        assert_eq!(verifier_reqs[0].transcript.len(), 1);
    }

    // Verify SerialMergeIntegrator rolls back cleanly on git merge conflict as well
    let integrator = SerialMergeIntegrator::new(SandboxProfile::Off);
    let head_before_conflict = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    // Create two conflicting edits on a side branch vs main
    let run_git_sync = |args: &[&str]| {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git_sync(&["checkout", "-b", "conflict-branch", &head_before_conflict]);
    std::fs::write(repo_root.join("README.md"), "# Side Branch Change\n").unwrap();
    run_git_sync(&["add", "README.md"]);
    run_git_sync(&["commit", "-m", "side edit"]);
    run_git_sync(&["checkout", "main"]);
    std::fs::write(repo_root.join("README.md"), "# Main Branch Change\n").unwrap();
    run_git_sync(&["add", "README.md"]);
    run_git_sync(&["commit", "-m", "main edit"]);
    let pre_conflict_head = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    let conflict_err = integrator
        .merge_branch(
            repo_root,
            "main",
            "conflict-branch",
            &BadMarkerWorkspaceCheck,
        )
        .await
        .unwrap_err();
    assert!(matches!(conflict_err, HiveError::MergeConflict { .. }));
    let post_rollback_head = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    assert_eq!(pre_conflict_head, post_rollback_head);
    assert_eq!(
        std::fs::read_to_string(repo_root.join("README.md")).unwrap(),
        "# Main Branch Change\n"
    );

    // Exercise HiveStatusTool and HiveMessageTool
    let status_out = vikram_loop::Tool::execute(
        &HiveStatusTool,
        serde_json::json!({ "hive_id": "hive-alpha" }),
        ToolContext {
            session_id: "status-ses".to_owned(),
            step_seq: 1,
            workspace_root: repo_root.to_path_buf(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: parent_lease.clone(),
            pre_approved: false,
        },
    )
    .await
    .unwrap();
    assert!(!status_out.is_error);
    assert!(status_out.text.contains("Alpha Hive"));

    let read_msgs_out = vikram_loop::Tool::execute(
        &HiveMessageTool,
        serde_json::json!({ "action": "read", "hive_id": "hive-alpha" }),
        ToolContext {
            session_id: "msg-ses".to_owned(),
            step_seq: 1,
            workspace_root: repo_root.to_path_buf(),
            cancel: CancellationToken::new(),
            store: store.clone(),
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: parent_lease,
            pre_approved: false,
        },
    )
    .await
    .unwrap();
    assert!(!read_msgs_out.is_error);
    assert!(read_msgs_out.text.contains("bot_output.rs implemented"));

    let _verifier = AdversarialVerifier;

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn integrator_refuses_dirty_repo_without_clobbering_uncommitted_files() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let run_git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // Create a clean commit on a candidate branch
    run_git(&["checkout", "-b", "candidate"]);
    std::fs::write(repo_root.join("feature.txt"), "from candidate\n").unwrap();
    run_git(&["add", "feature.txt"]);
    run_git(&["commit", "-m", "candidate commit"]);

    run_git(&["checkout", "main"]);
    let head_before = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();

    // Dirty the working tree with both a tracked modification and an untracked file
    std::fs::write(repo_root.join("README.md"), "# Uncommitted User Edit\n").unwrap();
    std::fs::write(repo_root.join("scratch_notes.txt"), "do not lose me\n").unwrap();

    let integrator = SerialMergeIntegrator::new(SandboxProfile::Off);
    let err = integrator
        .merge_branch(repo_root, "main", "candidate", &BadMarkerWorkspaceCheck)
        .await
        .unwrap_err();
    assert!(matches!(err, HiveError::DirtyWorkspace(_)));

    // Verify HEAD and uncommitted files were completely untouched
    let head_after = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    assert_eq!(head_before, head_after);
    assert_eq!(
        std::fs::read_to_string(repo_root.join("README.md")).unwrap(),
        "# Uncommitted User Edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo_root.join("scratch_notes.txt")).unwrap(),
        "do not lose me\n"
    );
    assert!(!repo_root.join("feature.txt").exists());
}

#[tokio::test]
async fn command_workspace_check_executes_real_command_in_repo_root() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let run_git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
    };

    // Passing check: test -f README.md runs in repo_root
    let pass_check = CommandWorkspaceCheck::new(
        "sh",
        vec!["-c".to_owned(), "test -f README.md".to_owned()],
        SandboxProfile::Off,
    );
    pass_check.verify(repo_root).await.unwrap();

    // Failing check triggers rollback in SerialMergeIntegrator
    run_git(&["checkout", "-b", "cand-fail"]);
    std::fs::write(repo_root.join("new_file.txt"), "hello\n").unwrap();
    run_git(&["add", "new_file.txt"]);
    run_git(&["commit", "-m", "add new_file"]);
    run_git(&["checkout", "main"]);
    let pre_head = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();

    let fail_check = CommandWorkspaceCheck::new(
        "sh",
        vec!["-c".to_owned(), "test -f must_exist.txt".to_owned()],
        SandboxProfile::Off,
    );
    let err = SerialMergeIntegrator::new(SandboxProfile::Off)
        .merge_branch(repo_root, "main", "cand-fail", &fail_check)
        .await
        .unwrap_err();
    assert!(matches!(err, HiveError::VerificationFailed { .. }));
    assert!(!repo_root.join("new_file.txt").exists());
    let post_head = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    assert_eq!(pre_head, post_head);
}

#[tokio::test]
async fn command_workspace_check_times_out_and_bounds_output() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();

    let hanging = CommandWorkspaceCheck::new(
        "sh",
        vec!["-c".to_owned(), "sleep 5".to_owned()],
        SandboxProfile::Off,
    )
    .with_timeout(Duration::from_millis(150));
    let started = Instant::now();
    let err = hanging.verify(repo_root).await.unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "check must time out promptly, took {:?}",
        started.elapsed()
    );
    assert!(err.contains("timed out"), "unexpected error: {err}");

    let noisy = CommandWorkspaceCheck::new(
        "sh",
        vec![
            "-c".to_owned(),
            "head -c 1048576 /dev/zero | tr '\\0' x >&2; exit 1".to_owned(),
        ],
        SandboxProfile::Off,
    );
    let err = noisy.verify(repo_root).await.unwrap_err();
    assert!(
        err.len() < 64 * 1024,
        "workspace check error must be bounded, got {} bytes",
        err.len()
    );
    assert!(
        err.contains("truncated"),
        "bounded capture should report truncation: {err}"
    );
}

#[tokio::test]
async fn hive_rejects_worktree_task_that_produces_no_changes() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let tool_reg = tool_registry_fs();
    let parent_lease = root_lease(repo_root);

    let hive = HiveDefinition {
        id: "hive-noop".to_owned(),
        name: "No-op Hive".to_owned(),
        description: "Worktree task without changes must not be merged".to_owned(),
        members: vec![HiveMember {
            id: "m-noop".to_owned(),
            role: "writer".to_owned(),
            kind: HiveMemberKind::Subagent {
                spec: SubagentSpec {
                    name: "noop-sub".to_owned(),
                    objective: String::new(),
                    model_hint: None,
                    allowed_tools: Some(HashSet::from([
                        "fs.read".to_owned(),
                        "fs.write".to_owned(),
                    ])),
                    writable_roots: vec![PathBuf::from("noop.txt")],
                    use_worktree: true,
                    max_steps: None,
                },
            },
        }],
        created_ms: now_ms(),
    };
    let mut graph = TaskGraph::new();
    graph
        .add_task(
            HiveTask::new("t-noop", "Do nothing", "m-noop", "Say hello")
                .with_writable_paths(vec![PathBuf::from("noop.txt")]),
        )
        .unwrap();

    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("nothing to change".to_owned()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);
    let report = HiveOrchestrator
        .execute(
            &hive,
            &mut graph,
            "Change something",
            &parent_lease,
            repo_root,
            "main",
            &provider,
            tool_reg,
            store.clone(),
            bus,
            belief,
            &BadMarkerWorkspaceCheck,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!report.completed);
    assert!(matches!(report.verdict, Verdict::Reject { .. }));
    assert!(report.task_reports.iter().all(|task| !task.merged));
    assert!(!graph.all_merged());

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn adversarial_verifier_enforces_explicit_readonly_allowlist_when_parent_tools_none() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();

    // Unrestricted parent lease (`allowed_tools: None`) + full writable_roots
    let now = now_ms();
    let unrestricted_parent = CapabilityLease::new_root(
        now,
        now + 600_000,
        None,
        vec![repo_root.to_path_buf()],
        true,
        4,
    );

    // Custom registry containing mutating `fs.write` and `hive.message` alongside `fs.read`
    let reg = tool_registry_fs();
    reg.register_core(Arc::new(HiveMessageTool));

    // Verifier model tries `fs.write` (must be denied!), then `fs.read` (must succeed!), then approves.
    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "v-tc-1".to_owned(),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "pwned.txt",
                    "content": "should not exist"
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "v-tc-2".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "README.md" }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta(r#"{"verdict":"approve","notes":"read-only ok"}"#.to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let verdict = AdversarialVerifier
        .verify(
            &unrestricted_parent,
            repo_root,
            "diff --git a/README.md b/README.md",
            "Check changes",
            &provider,
            Some(reg),
            store.clone(),
            bus,
            belief,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(matches!(verdict, Verdict::Approve { .. }));
    assert!(!repo_root.join("pwned.txt").exists());

    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[1].transcript.iter().any(|m| {
        m.content
            .contains("capability lease denies tool `fs.write`")
    }));
    assert!(
        reqs[2]
            .transcript
            .iter()
            .any(|m| m.content.contains("# Vikram Hive Test"))
    );
    assert!(VERIFIER_READONLY_TOOLS.contains(&"fs.read"));
    assert!(!VERIFIER_READONLY_TOOLS.contains(&"fs.write"));

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn hive_rolls_back_target_branch_on_verifier_reject_and_skips_empty_diff() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let tool_reg = tool_registry_fs();
    let parent_lease = root_lease(repo_root);

    // 1. Mutating task merges, then AdversarialVerifier returns Reject -> rolls back main to base_head
    let hive = HiveDefinition {
        id: "hive-reject".to_owned(),
        name: "Reject Hive".to_owned(),
        description: "Verify rollback on reject".to_owned(),
        members: vec![HiveMember {
            id: "m1".to_owned(),
            role: "writer".to_owned(),
            kind: HiveMemberKind::Subagent {
                spec: SubagentSpec {
                    name: "writer-sub".to_owned(),
                    objective: String::new(),
                    model_hint: None,
                    allowed_tools: Some(HashSet::from([
                        "fs.read".to_owned(),
                        "fs.write".to_owned(),
                    ])),
                    writable_roots: vec![PathBuf::from("rejected.txt")],
                    use_worktree: true,
                    max_steps: None,
                },
            },
        }],
        created_ms: now_ms(),
    };

    let mut graph = TaskGraph::new();
    graph
        .add_task(
            HiveTask::new("t-write", "Write rejected.txt", "m1", "Create rejected.txt")
                .with_writable_paths(vec![PathBuf::from("rejected.txt")]),
        )
        .unwrap();

    #[derive(Default)]
    struct RejectingVerifierProvider {
        verifier_calls: Mutex<usize>,
    }

    #[async_trait]
    impl Provider for RejectingVerifierProvider {
        async fn stream(
            &self,
            req: CompletionRequest,
            cancel: CancellationToken,
        ) -> Result<ProviderStream, ProviderError> {
            let sys = req.prefix.first().map(|m| m.content.as_str()).unwrap_or("");
            let has_tool_result = req
                .transcript
                .iter()
                .any(|m| m.role == vikram_loop::Role::Tool);
            if sys.contains("adversarial code reviewer") {
                *self.verifier_calls.lock().unwrap() += 1;
                return ScriptedProvider::new(vec![ScriptedResponse::events(vec![
                    ProviderEvent::TextDelta(
                        r#"{"verdict":"reject","reasons":["missing tests"]}"#.to_owned(),
                    ),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ])])
                .stream(req, cancel)
                .await;
            }
            let events = if !has_tool_result {
                vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: "tc-rej".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "rejected.txt",
                            "content": "should be rolled back\n"
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ]
            } else {
                vec![
                    ProviderEvent::TextDelta("wrote rejected.txt".to_owned()),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ]
            };
            ScriptedProvider::new(vec![ScriptedResponse::events(events)])
                .stream(req, cancel)
                .await
        }
    }

    let provider = RejectingVerifierProvider::default();
    let report = HiveOrchestrator
        .execute(
            &hive,
            &mut graph,
            "Must include tests",
            &parent_lease,
            repo_root,
            "main",
            &provider,
            tool_reg.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            &BadMarkerWorkspaceCheck,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(!report.completed);
    assert!(matches!(report.verdict, Verdict::Reject { .. }));
    assert_eq!(report.final_head, report.base_head);
    assert!(!repo_root.join("rejected.txt").exists());
    assert_eq!(*provider.verifier_calls.lock().unwrap(), 1);

    let live_head = String::from_utf8_lossy(
        &StdCommand::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned();
    assert_eq!(live_head, report.base_head);

    // 2. Read-only task (zero merged branches / empty diff) skips AdversarialVerifier completely
    let ro_hive = HiveDefinition {
        id: "hive-ro".to_owned(),
        name: "ReadOnly Hive".to_owned(),
        description: "Verify empty diff skips verifier".to_owned(),
        members: vec![HiveMember {
            id: "m-ro".to_owned(),
            role: "reader".to_owned(),
            kind: HiveMemberKind::Subagent {
                spec: SubagentSpec {
                    name: "ro-sub".to_owned(),
                    objective: String::new(),
                    model_hint: None,
                    allowed_tools: Some(HashSet::from(["fs.read".to_owned()])),
                    writable_roots: Vec::new(),
                    use_worktree: false,
                    max_steps: None,
                },
            },
        }],
        created_ms: now_ms(),
    };
    let mut ro_graph = TaskGraph::new();
    ro_graph
        .add_task(HiveTask::new("t-ro", "Inspect", "m-ro", "Inspect repo"))
        .unwrap();

    let ro_provider = RejectingVerifierProvider::default();
    let ro_report = HiveOrchestrator
        .execute(
            &ro_hive,
            &mut ro_graph,
            "Read only",
            &parent_lease,
            repo_root,
            "main",
            &ro_provider,
            tool_reg,
            store.clone(),
            bus,
            belief,
            &BadMarkerWorkspaceCheck,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        !ro_report.completed,
        "a hive that merged no workspace changes must not report completed"
    );
    assert!(
        matches!(ro_report.verdict, Verdict::Reject { .. }),
        "empty diff must fail closed instead of auto-approving, got {:?}",
        ro_report.verdict
    );
    assert_eq!(*ro_provider.verifier_calls.lock().unwrap(), 0);
    assert!(ro_report.task_reports.iter().all(|task| !task.merged));
    assert!(ro_graph.all_merged());

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn path_lease_registry_detects_relative_vs_absolute_overlap() {
    let dir = TempDir::new().unwrap();
    let repo_root = dir.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let leases = PathLeaseRegistry::new(store.clone());

    assert!(PathLeaseRegistry::paths_overlap(
        Path::new("src/lib.rs"),
        &repo_root.join("src/lib.rs"),
        Some(repo_root),
    ));
    assert!(PathLeaseRegistry::paths_overlap(
        &repo_root.join("src"),
        Path::new("src/lib.rs"),
        Some(repo_root),
    ));
    assert!(!PathLeaseRegistry::paths_overlap(
        Path::new("src/lib.rs"),
        &repo_root.join("tests/lib.rs"),
        Some(repo_root),
    ));

    // holder-a acquires relative `src/lib.rs`
    leases
        .try_acquire_with_root(
            repo_root,
            "holder-a",
            &[PathBuf::from("src/lib.rs")],
            5_000,
            1_000,
        )
        .await
        .unwrap();

    // holder-b requests absolute `<repo_root>/src/lib.rs` -> conflict
    let abs_err = leases
        .try_acquire_with_root(
            repo_root,
            "holder-b",
            &[repo_root.join("src/lib.rs")],
            5_000,
            2_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(abs_err, HiveError::LeaseConflict { .. }));

    // holder-b requests `.` -> conflict
    let dot_err = leases
        .try_acquire_with_root(repo_root, "holder-b", &[PathBuf::from(".")], 5_000, 2_000)
        .await
        .unwrap_err();
    assert!(matches!(dot_err, HiveError::LeaseConflict { .. }));

    // holder-c acquires absolute `<repo_root>/tests/a.rs`, holder-d tries relative `tests/a.rs`
    leases
        .try_acquire_with_root(
            repo_root,
            "holder-c",
            &[repo_root.join("tests/a.rs")],
            5_000,
            2_000,
        )
        .await
        .unwrap();
    let rel_err = leases
        .try_acquire_with_root(
            repo_root,
            "holder-d",
            &[PathBuf::from("tests/a.rs")],
            5_000,
            2_500,
        )
        .await
        .unwrap_err();
    assert!(matches!(rel_err, HiveError::LeaseConflict { .. }));

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn hive_confines_bot_task_to_task_writable_paths_and_classifies_bot_run_mutating() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let tool_reg = tool_registry_fs();
    let parent_lease = root_lease(repo_root);

    // Check BotRunTool::effect_class is conservatively Mutating
    let bot_run_tool = BotRunTool::new(
        Arc::new(ScriptedProvider::new(Vec::new())),
        tool_reg.clone(),
        bus.clone(),
        belief.clone(),
        SandboxProfile::Off,
    );
    assert_eq!(
        bot_run_tool.effect_class(&serde_json::json!({
            "bot_name": "broad-bot",
            "objective": "write"
        })),
        ToolEffectClass::Mutating
    );

    // Register a bot with broad repo_root write permissions
    BotRegistry::new(store.clone())
        .save_bot(&BotDefinition {
            id: "bot-broad".to_owned(),
            name: "broad-bot".to_owned(),
            role: "generalist".to_owned(),
            soul_prompt: "Write files as instructed.".to_owned(),
            preferred_model: None,
            allowed_tools: Some(HashSet::from(["fs.read".to_owned(), "fs.write".to_owned()])),
            writable_roots: vec![repo_root.to_path_buf()],
            allow_network: false,
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    let hive = HiveDefinition {
        id: "hive-confine".to_owned(),
        name: "Confine Hive".to_owned(),
        description: "Confine bot to task.writable_paths".to_owned(),
        members: vec![HiveMember {
            id: "m-bot".to_owned(),
            role: "engineer".to_owned(),
            kind: HiveMemberKind::Bot {
                bot_name: "broad-bot".to_owned(),
            },
        }],
        created_ms: now_ms(),
    };

    let mut graph = TaskGraph::new();
    graph
        .add_task(
            HiveTask::new("t-bot", "Write allowed.txt", "m-bot", "Write allowed.txt")
                .with_writable_paths(vec![PathBuf::from("allowed.txt")]),
        )
        .unwrap();

    struct ConfineBotProvider {
        saw_forbidden_denial: Mutex<bool>,
    }

    #[async_trait]
    impl Provider for ConfineBotProvider {
        async fn stream(
            &self,
            req: CompletionRequest,
            cancel: CancellationToken,
        ) -> Result<ProviderStream, ProviderError> {
            let sys = req.prefix.first().map(|m| m.content.as_str()).unwrap_or("");
            if sys.contains("adversarial code reviewer") {
                return ScriptedProvider::new(vec![ScriptedResponse::events(vec![
                    ProviderEvent::TextDelta(
                        r#"{"verdict":"approve","notes":"confined"}"#.to_owned(),
                    ),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ])])
                .stream(req, cancel)
                .await;
            }

            if req
                .transcript
                .iter()
                .any(|m| m.content.contains("capability lease denies write"))
            {
                *self.saw_forbidden_denial.lock().unwrap() = true;
            }

            let tool_results = req
                .transcript
                .iter()
                .filter(|m| m.role == vikram_loop::Role::Tool)
                .count();
            let events = match tool_results {
                0 => vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: "tc-forbid".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "forbidden.txt",
                            "content": "should be denied\n"
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ],
                1 => vec![
                    ProviderEvent::ToolCallComplete(ToolCall {
                        id: "tc-allow".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "allowed.txt",
                            "content": "allowed write\n"
                        }),
                    }),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ],
                _ => vec![
                    ProviderEvent::TextDelta("wrote allowed.txt".to_owned()),
                    ProviderEvent::Finished {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ],
            };
            ScriptedProvider::new(vec![ScriptedResponse::events(events)])
                .stream(req, cancel)
                .await
        }
    }

    let provider = ConfineBotProvider {
        saw_forbidden_denial: Mutex::new(false),
    };
    let report = HiveOrchestrator
        .execute(
            &hive,
            &mut graph,
            "Only allowed.txt should exist",
            &parent_lease,
            repo_root,
            "main",
            &provider,
            tool_reg,
            store.clone(),
            bus,
            belief,
            &BadMarkerWorkspaceCheck,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(report.completed);
    assert!(*provider.saw_forbidden_denial.lock().unwrap());
    assert!(repo_root.join("allowed.txt").exists());
    assert!(!repo_root.join("forbidden.txt").exists());

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn subagent_worktree_maps_subdir_parent_lease_and_lives_outside_dot_git() {
    let repo = init_temp_git_repo();
    let repo_root = repo.path();
    std::fs::create_dir_all(repo_root.join("src")).unwrap();

    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = tool_registry_fs();

    // Parent lease is restricted to `src` subdir only!
    let now = now_ms();
    let subdir_parent = CapabilityLease::new_root(
        now,
        now + 600_000,
        None,
        vec![repo_root.join("src")],
        false,
        4,
    );

    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "tc-sub".to_owned(),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "src/sub.rs",
                    "content": "pub fn sub() {}\n"
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("wrote src/sub.rs".to_owned()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]);

    let spec = SubagentSpec {
        name: "subdir-worker".to_owned(),
        objective: "Write src/sub.rs".to_owned(),
        model_hint: None,
        allowed_tools: Some(HashSet::from(["fs.read".to_owned(), "fs.write".to_owned()])),
        writable_roots: vec![PathBuf::from("src/sub.rs")],
        use_worktree: true,
        max_steps: None,
    };

    let res = SubagentRunner
        .run(
            &spec,
            &subdir_parent,
            repo_root,
            &provider,
            registry.clone(),
            store.clone(),
            bus.clone(),
            belief.clone(),
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(res.outcome, TurnOutcome::Completed);
    assert!(res.diff_summary.unwrap_or_default().contains("src/sub.rs"));
    assert!(!repo_root.join(".git/vikram-worktrees").exists());

    // Attempting to request a root outside parent's `src` subdir must still be rejected
    let escape_spec = SubagentSpec {
        name: "escape-worker".to_owned(),
        objective: "Try writing outside src".to_owned(),
        model_hint: None,
        allowed_tools: Some(HashSet::from(["fs.write".to_owned()])),
        writable_roots: vec![PathBuf::from("other/escape.rs")],
        use_worktree: true,
        max_steps: None,
    };
    let escape_err = SubagentRunner
        .run(
            &escape_spec,
            &subdir_parent,
            repo_root,
            &provider,
            registry,
            store.clone(),
            bus,
            belief,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(escape_err, HiveError::Kernel(_)));

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn subagent_rejects_zero_delegation_depth() {
    let dir = init_temp_git_repo();
    let repo_root = dir.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = tool_registry_fs();
    let provider = ScriptedProvider::new(vec![]);

    let now = now_ms();
    let zero_depth_lease = CapabilityLease::new_root(
        now,
        now + 600_000,
        None,
        vec![repo_root.to_path_buf()],
        false,
        0,
    );
    let spec = SubagentSpec {
        name: "depth-exhausted".to_owned(),
        objective: "Should fail before execution".to_owned(),
        model_hint: None,
        allowed_tools: None,
        writable_roots: vec![],
        use_worktree: false,
        max_steps: None,
    };

    let err = SubagentRunner
        .run(
            &spec,
            &zero_depth_lease,
            repo_root,
            &provider,
            registry,
            store.clone(),
            bus,
            belief,
            SandboxProfile::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        HiveError::Kernel(vikram_kernel::KernelError::InvalidCapability(_))
    ));
    assert!(provider.recorded_requests().is_empty());

    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn subagent_with_parent_prefix_uses_fork_cache_aligned_prefix() {
    let dir = init_temp_git_repo();
    let repo_root = dir.path();
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::new();
    let registry = tool_registry_fs();
    let parent_lease = root_lease(repo_root);

    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("done".to_owned()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);

    let parent_prefix = vec![
        ChatMessage::system("Parent system prompt"),
        ChatMessage::user("Shared repo summary"),
        ChatMessage::assistant("Understood"),
    ];
    let spec = SubagentSpec {
        name: "prefix-worker".to_owned(),
        objective: "Inspect README.md".to_owned(),
        model_hint: None,
        allowed_tools: Some(HashSet::from(["fs.read".to_owned()])),
        writable_roots: vec![],
        use_worktree: false,
        max_steps: None,
    };

    let res = SubagentRunner
        .run_with_prefix(
            &spec,
            &parent_lease,
            repo_root,
            &provider,
            registry,
            store.clone(),
            bus,
            belief,
            SandboxProfile::Off,
            CancellationToken::new(),
            Some(parent_prefix.clone()),
        )
        .await
        .unwrap();
    assert_eq!(res.outcome, TurnOutcome::Completed);

    let recorded = provider.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].prefix.is_empty());
    assert_eq!(recorded[0].transcript.len(), parent_prefix.len() + 1);
    assert_eq!(
        &recorded[0].transcript[..parent_prefix.len()],
        &parent_prefix
    );
    assert_eq!(
        recorded[0].transcript.last().unwrap(),
        &ChatMessage::user("Inspect README.md")
    );

    store.shutdown().await.unwrap();
}
