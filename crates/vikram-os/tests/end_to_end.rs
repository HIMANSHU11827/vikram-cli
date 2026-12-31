//! Full-stack 4-Plane End-to-End Proof Suite for `vikram`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use vikram_gateway_v2::{GatewayAuth, GatewayServer};
use vikram_hive::{
    BotDefinition, CommandWorkspaceCheck, HiveDefinition, HiveMember, HiveMemberKind, HiveMessage,
    HiveOrchestrator, SubagentSpec, TaskGraph, Verdict,
};
use vikram_kernel::{DeliveryMode, EventMsg, Op, Submission, TokenUsage, TurnOutcome, now_ms};
use vikram_loop::{
    CompletionRequest, FileStampTracker, PathLockTable, PermissionPosture, Provider, ProviderError,
    ProviderEvent, ProviderStream, Role, StopReason, StreamingToolExecutor, ToolCall,
    TurnPolicyConfig,
};
use vikram_memory::{CandidateSkill, HoldoutCase, ReplaySkillEvaluator, SkillDecision};
use vikram_os::VikramOsApp;
use vikram_presence::{
    AmbientEvent, AmbientSource, AttentionGate, FlowState, GateDecision, PetMood, ReflexAction,
    TalkerState,
};
use vikram_providers::{OpenAiConfig, OpenAiProvider};
use vikram_sandbox::SandboxProfile;
use vikram_tools::SkillLoader;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command executes");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init"]);
    git(dir, &["config", "user.name", "Vikram E2E"]);
    git(dir, &["config", "user.email", "e2e@vikram.local"]);
    git(dir, &["checkout", "-b", "main"]);
}

async fn read_http_request(stream: &mut TcpStream) -> (String, HashMap<String, String>, Value) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await.expect("read headers");
        assert!(n > 0, "unexpected EOF while reading headers");
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let req_line = lines.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut tmp).await.expect("read body");
        assert!(n > 0, "unexpected EOF while reading body");
        buf.extend_from_slice(&tmp[..n]);
    }

    let body_slice = &buf[body_start..body_start + content_len];
    let body = if body_slice.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body_slice).expect("valid json request body")
    };
    (req_line, headers, body)
}

async fn write_sse_response(stream: &mut TcpStream, sse_body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );
    stream.write_all(resp.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

fn sse_tool_call_chunk(call_id: &str, name: &str, args: &Value, cached_tokens: u64) -> String {
    let args_str = serde_json::to_string(&args.to_string()).unwrap();
    let name_str = serde_json::to_string(name).unwrap();
    let id_str = serde_json::to_string(call_id).unwrap();
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":{id_str},\"type\":\"function\",\"function\":{{\"name\":{name_str},\"arguments\":{args_str}}}}}]}}}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
         data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20,\"prompt_tokens_details\":{{\"cached_tokens\":{cached_tokens}}}}}}}\n\n\
         data: [DONE]\n\n"
    )
}

fn sse_text_chunk(text: &str, cached_tokens: u64) -> String {
    let text_json = serde_json::to_string(text).unwrap();
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text_json}}}}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":24,\"prompt_tokens_details\":{{\"cached_tokens\":{cached_tokens}}}}}}}\n\n\
         data: [DONE]\n\n"
    )
}

#[tokio::test]
async fn e2e_coding_turn_over_real_openai_sse_with_tools_cache_stop_and_restart() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let ws = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    init_git_repo(ws.path());

    std::fs::write(
        ws.path().join("Cargo.toml"),
        "[package]\nname = \"mini-math\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(ws.path().join(".gitignore"), "/target/\nCargo.lock\n").unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();
    std::fs::write(ws.path().join("src/lib.rs"), "pub mod math;\n").unwrap();
    std::fs::write(
        ws.path().join("src/math.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a - b }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn test_add() {\n\
                 assert_eq!(super::add(2, 3), 5);\n\
             }\n\
         }\n",
    )
    .unwrap();
    git(ws.path(), &["add", "-A"]);
    git(ws.path(), &["commit", "-m", "add buggy math"]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded_srv = Arc::clone(&recorded_bodies);

    let srv = tokio::spawn(async move {
        let edit_args = json!({
            "path": "src/math.rs",
            "target": "pub fn add(a: i32, b: i32) -> i32 { a - b }",
            "replacement": "pub fn add(a: i32, b: i32) -> i32 { a + b }"
        });
        let responses = [
            // Round 1a: read src/math.rs
            sse_tool_call_chunk("call_1", "fs.read", &json!({ "path": "src/math.rs" }), 0),
            // Round 1b: edit a - b -> a + b
            sse_tool_call_chunk("call_2", "fs.edit", &edit_args, 80),
            // Round 2: try to stop without verification -> StopChain vetoes!
            sse_text_chunk("Updated add in src/math.rs. All tests pass.", 90),
            // Round 3a: run verification (and emit a secret token in stdout to test redaction)
            sse_tool_call_chunk(
                "call_3",
                "shell.run",
                &json!({ "command": "echo sk-live-secret123456 && cargo test" }),
                96,
            ),
            // Round 3b: complete turn (include a secret in text to verify EventBus + Journal redaction)
            sse_text_chunk(
                "Fixed src/math.rs and cargo test passed! Leak guard test: sk-ant-api03-supersecret99999",
                100,
            ),
            // Post-restart turn on resumed coordinator
            sse_text_chunk("Resumed session cleanly without replaying step 1.", 100),
        ];

        for sse in responses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (req_line, _headers, body) = read_http_request(&mut sock).await;
            assert!(
                req_line.starts_with("POST /v1/chat/completions "),
                "unexpected request line: {req_line}"
            );
            recorded_srv.lock().unwrap().push(body);
            write_sse_response(&mut sock, &sse).await;
        }
    });

    let provider = Arc::new(OpenAiProvider::new(OpenAiConfig::new(
        "sk-test-openai-key",
        format!("http://{addr}/v1"),
        "gpt-4o",
    )));

    // Use verify_runner = None so StopChain's UnverifiedEdits gate triggers on Round 2 before
    // `shell.run` `cargo test` sets `verified_pass = true` in Round 3.
    // The scripted provider issues `shell.run`, which the default `accept edit` posture asks
    // about; this test has no approval surface, so give it an explicit hands-off posture.
    let policy = TurnPolicyConfig {
        permissions: PermissionPosture::Bypass,
        // Stop gates are opt-in; this test exercises the UnverifiedEdits veto round.
        max_vetoes: 4,
        strict_completion: true,
        ..TurnPolicyConfig::default()
    };
    let app = VikramOsApp::open_with_options(
        ws.path(),
        data.path(),
        provider.clone(),
        SandboxProfile::Off,
        false,
        policy.clone(),
        None,
    )
    .await
    .unwrap();

    let session_id = "ses-e2e-1";
    app.coordinator
        .as_ref()
        .expect("coordinator")
        .submit(Submission {
            id: "sub-1".to_owned(),
            session_id: session_id.to_owned(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "Fix src/math.rs so add(a, b) returns a + b, then verify.".to_owned(),
                delivery: DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();

    app.coordinator
        .as_ref()
        .expect("coordinator")
        .await_idle(session_id)
        .await;

    // 1. Verify file on disk was actually edited.
    let updated_math = std::fs::read_to_string(ws.path().join("src/math.rs")).unwrap();
    assert!(
        updated_math.contains("a + b"),
        "src/math.rs: {updated_math}"
    );
    assert!(
        !updated_math.contains("a - b"),
        "src/math.rs: {updated_math}"
    );

    // 2. Verify journal events: StopVetoed present, 0 CacheBreakDetected, Completed, secrets redacted.
    let events = app.store.list_events(session_id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e.msg, EventMsg::StopVetoed { .. })),
        "expected StopVetoed event, got {events:#?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.msg, EventMsg::CacheBreakDetected { .. }))
            .count(),
        0,
        "expected 0 CacheBreakDetected events"
    );
    assert!(
        events.iter().any(|e| matches!(
            e.msg,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                ..
            }
        )),
        "expected TurnFinished(Completed)"
    );
    for ev in &events {
        let serialized = serde_json::to_string(ev).unwrap();
        assert!(
            !serialized.contains("sk-ant-api03-supersecret99999"),
            "secret leaked into journal event: {serialized}"
        );
        assert!(
            !serialized.contains("sk-live-secret123456"),
            "secret leaked into journal event: {serialized}"
        );
    }
    assert!(
        events.iter().any(|e| match &e.msg {
            EventMsg::TextDelta { text } => text.contains("[REDACTED]"),
            _ => false,
        }),
        "expected [REDACTED] marker in redacted TextDelta"
    );

    // 3. Verify durable ToolReceipts persisted in KernelStore.
    let receipts = app.store.list_tool_receipts(session_id).await.unwrap();
    let receipt_tools: Vec<&str> = receipts.iter().map(|r| r.tool.as_str()).collect();
    assert!(
        receipt_tools.contains(&"fs.read"),
        "receipts: {receipt_tools:?}"
    );
    assert!(
        receipt_tools.contains(&"fs.edit"),
        "receipts: {receipt_tools:?}"
    );
    assert!(
        receipt_tools.contains(&"shell.run"),
        "receipts: {receipt_tools:?}"
    );
    assert!(receipts.iter().all(|r| r.ok), "all receipts must be ok");

    // 4. Verify effect_log replay prevents re-executing Step 2's mutating fs.edit.
    let prev_step_seq = app
        .coordinator
        .as_ref()
        .expect("coordinator")
        .session_step_seq(session_id);
    assert!(
        prev_step_seq >= 4,
        "expected >= 4 steps, got {prev_step_seq}"
    );

    let edit_args = json!({
        "path": "src/math.rs",
        "target": "pub fn add(a: i32, b: i32) -> i32 { a - b }",
        "replacement": "pub fn add(a: i32, b: i32) -> i32 { a + b }"
    });
    let mut replay_exec = StreamingToolExecutor::new(
        session_id,
        0,
        2, // step_seq of fs.edit
        app.workspace_root.clone(),
        app.registry.clone(),
        app.store.clone(),
        app.bus.clone(),
        Arc::new(PathLockTable::new()),
        Arc::new(FileStampTracker::new()),
        app.root_lease.clone(),
        CancellationToken::new(),
        4,
    );
    replay_exec
        .enqueue(ToolCall {
            id: "replay-call-2".to_owned(),
            name: "fs.edit".to_owned(),
            arguments: edit_args,
        })
        .await;
    let replay_results = replay_exec.finish_all().await;
    assert_eq!(replay_results.len(), 1);
    assert!(
        replay_results[0].from_effect_log,
        "fs.edit at step_seq=2 must replay from effect_log instead of failing on already-edited file"
    );
    assert!(!replay_results[0].output.is_error);

    // 5. Restart a fresh VikramOsApp / SessionCoordinator on the SAME KernelStore and verify monotonic step_seq.
    app.shutdown().await;

    let app2 = VikramOsApp::open_with_options(
        ws.path(),
        data.path(),
        provider,
        SandboxProfile::Off,
        false,
        policy.clone(),
        None,
    )
    .await
    .unwrap();

    app2.coordinator
        .as_ref()
        .expect("coordinator")
        .attach_session(session_id)
        .await
        .unwrap();
    assert_eq!(
        app2.coordinator
            .as_ref()
            .expect("coordinator")
            .session_step_seq(session_id),
        prev_step_seq
    );

    app2.coordinator
        .as_ref()
        .expect("coordinator")
        .submit(Submission {
            id: "sub-2".to_owned(),
            session_id: session_id.to_owned(),
            epoch: 0,
            lease: None,
            op: Op::UserPrompt {
                text: "Confirm status after restart.".to_owned(),
                delivery: DeliveryMode::Queue,
            },
        })
        .await
        .unwrap();
    app2.coordinator
        .as_ref()
        .expect("coordinator")
        .await_idle(session_id)
        .await;

    let resumed_step_seq = app2
        .coordinator
        .as_ref()
        .expect("coordinator")
        .session_step_seq(session_id);
    assert!(
        resumed_step_seq > prev_step_seq,
        "expected monotonic step_seq > {prev_step_seq}, got {resumed_step_seq}"
    );

    srv.await.unwrap();
    assert_eq!(recorded_bodies.lock().unwrap().len(), 6);
    app2.shutdown().await;
}

/// Deterministic prompt-routing provider for concurrent multi-plane tests (zero queue races).
#[derive(Debug, Default)]
struct TestFourPlaneProvider;

#[async_trait]
impl Provider for TestFourPlaneProvider {
    async fn stream(
        &self,
        req: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let prefix_text: String = req
            .prefix
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let transcript_text: String = req
            .transcript
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let has_tool_result = req.transcript.iter().any(|m| m.role == Role::Tool);

        let events = if prefix_text.contains("adversarial code reviewer") {
            vec![
                ProviderEvent::TextDelta(
                    r#"{"verdict":"approve","notes":"Both alpha and beta modules verified."}"#
                        .to_owned(),
                ),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]
        } else if (prefix_text.contains("bot-alpha") || transcript_text.contains("Task `t1`"))
            && !has_tool_result
        {
            vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "call-alpha".to_owned(),
                    name: "fs.write".to_owned(),
                    arguments: json!({
                        "path": "src/alpha.rs",
                        "content": "pub fn alpha() -> u32 { 1 }\n"
                    }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]
        } else if (prefix_text.contains("subagent-beta") || transcript_text.contains("Task `t2`"))
            && !has_tool_result
        {
            vec![
                ProviderEvent::ToolCallComplete(ToolCall {
                    id: "call-beta".to_owned(),
                    name: "fs.write".to_owned(),
                    arguments: json!({
                        "path": "src/beta.rs",
                        "content": "pub fn beta() -> u32 { 2 }\n"
                    }),
                }),
                ProviderEvent::Finished {
                    stop_reason: StopReason::ToolUse,
                    usage: TokenUsage::default(),
                },
            ]
        } else if transcript_text.contains("fix the HTTP status handler") {
            vec![
                ProviderEvent::TextDelta(
                    "HTTP status handler updated and verified cleanly.".to_owned(),
                ),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage {
                        input_tokens: 40,
                        output_tokens: 12,
                        reasoning_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    },
                },
            ]
        } else {
            vec![
                ProviderEvent::TextDelta("Task completed cleanly.".to_owned()),
                ProviderEvent::Finished {
                    stop_reason: StopReason::EndTurn,
                    usage: TokenUsage::default(),
                },
            ]
        };

        let items: Vec<Result<ProviderEvent, ProviderError>> = events.into_iter().map(Ok).collect();
        let s: Pin<
            Box<dyn futures_util::Stream<Item = Result<ProviderEvent, ProviderError>> + Send>,
        > = Box::pin(stream::iter(items));
        Ok(s)
    }
}

#[tokio::test]
async fn e2e_full_four_plane_hive_presence_memory_and_gateway() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let ws = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    init_git_repo(ws.path());

    std::fs::write(
        ws.path().join("Cargo.toml"),
        "[package]\nname = \"hive-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(ws.path().join(".gitignore"), "/target/\nCargo.lock\n").unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();
    std::fs::write(
        ws.path().join("src/lib.rs"),
        "pub fn ping() -> &'static str { \"pong\" }\n",
    )
    .unwrap();
    git(ws.path(), &["add", "-A"]);
    git(ws.path(), &["commit", "-m", "initial crate"]);

    let provider: Arc<dyn Provider> = Arc::new(TestFourPlaneProvider);
    let app = VikramOsApp::open(ws.path(), data.path(), provider, SandboxProfile::Off)
        .await
        .unwrap();

    // -----------------------------------------------------------------------
    // Plane 2 (vikram-hive): Bot + Subagent + Blackboard + Parallel Worktrees
    //                        + SerialMergeIntegrator + CommandWorkspaceCheck
    //                        + AdversarialVerifier
    // -----------------------------------------------------------------------
    let bot = BotDefinition {
        id: "bot:bot-alpha".to_owned(),
        name: "bot-alpha".to_owned(),
        role: "backend".to_owned(),
        soul_prompt: "You are bot-alpha. Implement alpha module.".to_owned(),
        preferred_model: None,
        allowed_tools: None,
        writable_roots: vec![app.workspace_root.clone()],
        allow_network: false,
        created_ms: now_ms(),
    };
    app.bots.save_bot(&bot).await.unwrap();

    let hive = HiveDefinition {
        id: "hive:four-plane".to_owned(),
        name: "four-plane".to_owned(),
        description: "Parallel alpha + beta hive".to_owned(),
        members: vec![
            HiveMember {
                id: "m1-alpha".to_owned(),
                role: "backend".to_owned(),
                kind: HiveMemberKind::Bot {
                    bot_name: "bot-alpha".to_owned(),
                },
            },
            HiveMember {
                id: "m2-beta".to_owned(),
                role: "frontend".to_owned(),
                kind: HiveMemberKind::Subagent {
                    spec: SubagentSpec {
                        name: "subagent-beta".to_owned(),
                        objective: String::new(),
                        model_hint: None,
                        allowed_tools: None,
                        writable_roots: vec![app.workspace_root.clone()],
                        use_worktree: true,
                        max_steps: None,
                    },
                },
            },
        ],
        created_ms: now_ms(),
    };
    app.hives.save_hive(&hive).await.unwrap();

    // Exchange peer blackboard message before execution.
    app.hives
        .post_message(&HiveMessage {
            id: "msg-coord-1".to_owned(),
            hive_id: hive.id.clone(),
            from_member: "m1-alpha".to_owned(),
            to_member: Some("m2-beta".to_owned()),
            body: "I own src/alpha.rs; you own src/beta.rs.".to_owned(),
            artifact_uri: None,
            ts_ms: now_ms(),
        })
        .await
        .unwrap();
    let msgs_for_beta = app
        .hives
        .read_messages(&hive.id, Some("m2-beta"))
        .await
        .unwrap();
    assert_eq!(msgs_for_beta.len(), 1);
    assert!(msgs_for_beta[0].body.contains("src/beta.rs"));

    let mut graph = TaskGraph::new();
    graph
        .add_task(
            vikram_hive::HiveTask::new("t1", "Create alpha.rs", "m1-alpha", "Create src/alpha.rs")
                .with_writable_paths(vec![PathBuf::from("src/alpha.rs")]),
        )
        .unwrap();
    graph
        .add_task(
            vikram_hive::HiveTask::new("t2", "Create beta.rs", "m2-beta", "Create src/beta.rs")
                .with_writable_paths(vec![PathBuf::from("src/beta.rs")]),
        )
        .unwrap();

    let check = CommandWorkspaceCheck::new(
        "cargo",
        vec!["check".into(), "--quiet".into()],
        app.sandbox_profile,
    );
    let report = HiveOrchestrator
        .execute(
            &hive,
            &mut graph,
            "Both src/alpha.rs and src/beta.rs must be created in disjoint worktrees and pass cargo check.",
            &app.root_lease,
            &app.workspace_root,
            "main",
            app.provider.as_ref().expect("provider configured").as_ref(),
            app.registry.clone(),
            app.store.clone(),
            app.bus.clone(),
            app.belief.clone(),
            &check,
            app.sandbox_profile,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(report.completed, "hive mission must complete: {report:?}");
    assert!(
        matches!(report.verdict, Verdict::Approve { .. }),
        "expected Approve verdict, got {:?}",
        report.verdict
    );
    assert_eq!(report.task_reports.len(), 2);
    assert!(report.task_reports.iter().all(|t| t.merged));
    assert!(app.workspace_root.join("src/alpha.rs").is_file());
    assert!(app.workspace_root.join("src/beta.rs").is_file());

    // -----------------------------------------------------------------------
    // Plane 0/1 (vikram-presence): TalkerEngine + AttentionGate + PetStateMachine
    // -----------------------------------------------------------------------
    let mut presence_bus_rx = app.bus.subscribe();

    let status_resp = app
        .talker
        .handle_utterance("ses-presence", "what are the workers doing?")
        .await
        .unwrap();
    assert_eq!(status_resp.state, TalkerState::Speaking);
    assert_eq!(status_resp.delegated_epoch, None);
    assert!(
        status_resp.elapsed_us < 5_000,
        "status query took {}us (>= 5ms)",
        status_resp.elapsed_us
    );

    let dispatch_resp = app
        .talker
        .handle_utterance("ses-presence", "fix the HTTP status handler")
        .await
        .unwrap();
    assert_eq!(dispatch_resp.state, TalkerState::FastDispatch);
    assert!(dispatch_resp.delegated_epoch.is_some());

    // Fold live EventMsgs into PetStateMachine as they stream from EventBus until TurnFinished.
    app.gum.observe_flow(FlowState::DeepFocus).await;
    let gum_snap = app.gum.snapshot().await;
    let signal = match app.reflex.evaluate(AmbientEvent {
        id: "amb-1".to_owned(),
        source: AmbientSource::CiWebhook,
        summary: "critical prod error on status handler".to_owned(),
        urgency: 95,
        payload: json!({ "critical": true }),
        ts_ms: now_ms(),
        is_routine_heartbeat: false,
    }) {
        ReflexAction::PromoteSignal(sig) => sig,
        other => panic!("expected PromoteSignal, got {other:?}"),
    };

    let mut folded_events = 0usize;
    let mut final_pet_frame = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = presence_bus_rx.recv().await.unwrap();
            if ev.session_id == "ses-presence" {
                folded_events += 1;
                let snap = app.belief.load();
                let is_done = matches!(ev.msg, EventMsg::TurnFinished { .. });
                final_pet_frame = Some({
                    let mut pet = app.pet.lock().await;
                    pet.on_event(&ev.msg, &snap)
                });
                if is_done {
                    break;
                }
            }
        }
    })
    .await
    .expect("ses-presence must emit TurnFinished");

    app.coordinator
        .as_ref()
        .expect("coordinator")
        .await_idle("ses-presence")
        .await;
    let belief_snap = app.belief.load();
    let gate_decision = AttentionGate::decide(&signal, &gum_snap, &belief_snap);
    assert!(matches!(gate_decision, GateDecision::InterruptNow { .. }));

    assert!(folded_events >= 2, "expected live events for ses-presence");
    let frame = final_pet_frame.unwrap();
    assert!(matches!(frame.mood, PetMood::Happy | PetMood::Calm));

    // -----------------------------------------------------------------------
    // Plane 3 (vikram-memory): 2x idempotent Dreamer + SkillCompiler + SkillLoader
    // -----------------------------------------------------------------------
    let dream1 = app
        .memory
        .dream(&app.store, "ses-presence", now_ms())
        .await
        .unwrap();
    assert!(
        dream1.facts_consolidated > 0,
        "expected consolidated facts in dream1: {dream1:?}"
    );
    assert!(dream1.git_commit_sha.is_some());

    let dream2 = app
        .memory
        .dream(&app.store, "ses-presence", now_ms())
        .await
        .unwrap();
    assert_eq!(dream2.gathered_events, 0);
    assert_eq!(dream2.facts_consolidated, 0);
    assert!(dream2.git_commit_sha.is_none());

    let skill_decision = app
        .memory
        .compile_skill(
            &CandidateSkill {
                name: "http-status-fix".to_owned(),
                trigger_globs: vec!["src/**/*.rs".to_owned()],
                playbook_md: "Inspect HTTP status handlers and verify with `cargo test`.\n"
                    .to_owned(),
                holdout_cases: vec![HoldoutCase {
                    id: "h1".to_owned(),
                    input: "fix HTTP status handler".to_owned(),
                    expected_contains: "cargo test".to_owned(),
                }],
            },
            &ReplaySkillEvaluator::new(),
        )
        .await
        .unwrap();
    assert!(
        matches!(skill_decision, SkillDecision::Admitted { .. }),
        "expected skill admission, got {skill_decision:?}"
    );

    let skills_root = app.memory.memfs.root().join("skills");
    let discovered = SkillLoader::discover(&skills_root).unwrap();
    assert!(
        discovered.iter().any(|s| s.name == "http-status-fix"),
        "expected SkillLoader to discover http-status-fix in {discovered:?}"
    );

    // -----------------------------------------------------------------------
    // Gateway (vikram-gateway-v2): Bearer Auth + /health + /mcp + /a2a + /v2/events SSE
    // -----------------------------------------------------------------------
    let bearer = "e2e-gateway-token";
    let gw_state = app.gateway_state.clone().with_auth(GatewayAuth {
        bearer_token: Some(bearer.to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let gw_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), gw_state)
        .await
        .unwrap();
    let base_url = format!("http://{}", gw_handle.local_addr());

    let client = reqwest::Client::new();

    // GET /health (public)
    let health_resp: Value = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health_resp["ok"], json!(true));

    // Unauthenticated POST /mcp must be 401
    let unauth = client
        .post(format!("{base_url}/mcp"))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Authenticated POST /mcp tools/call memory.search finding the dreamed fact!
    let mcp_resp: Value = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth(bearer)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "memory.search",
                "arguments": { "query": "HTTP status handler", "limit": 5 }
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mcp_resp["result"]["isError"], json!(false));
    let mcp_text = mcp_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("mcp text content");
    assert!(
        mcp_text.contains("HTTP status handler"),
        "expected dreamed fact in MCP memory.search output, got: {mcp_text}"
    );

    // Open SSE GET /v2/events?session_id=ses-a2a before sending A2A message/send.
    let sse_resp = client
        .get(format!("{base_url}/v2/events?session_id=ses-a2a"))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut sse_stream = sse_resp.bytes_stream();

    // Submit A2A message/send
    let a2a_resp: Value = client
        .post(format!("{base_url}/a2a"))
        .bearer_auth(bearer)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "message/send",
            "params": {
                "id": "task-a2a-1",
                "sessionId": "ses-a2a",
                "message": {
                    "parts": [{ "text": "hello from a2a" }]
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(a2a_resp["result"]["id"], json!("task-a2a-1"));

    // Read live SSE frames until turn_finished arrives for ses-a2a.
    let mut sse_buf = String::new();
    let observed_finish = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = sse_stream.next().await {
            let bytes = chunk.unwrap();
            sse_buf.push_str(&String::from_utf8_lossy(&bytes));
            if sse_buf.contains("\"turn_finished\"") && sse_buf.contains("\"ses-a2a\"") {
                return true;
            }
        }
        false
    })
    .await
    .expect("SSE stream must deliver ses-a2a turn_finished within timeout");
    assert!(observed_finish, "SSE buffer: {sse_buf}");

    app.coordinator
        .as_ref()
        .expect("coordinator")
        .await_idle("ses-a2a")
        .await;
    gw_handle.shutdown().await;
    app.shutdown().await;
}
