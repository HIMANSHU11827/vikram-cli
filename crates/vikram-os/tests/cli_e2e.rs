//! End-to-end tests for the `vikram` binary and its runtime wiring.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use vikram_kernel::{Event, EventMsg, KernelStore, TokenUsage, TurnOutcome, now_ms};
use vikram_loop::{
    ChatMessage, ProviderEvent, ScriptedProvider, ScriptedResponse, StopReason, ToolCall,
    ToolRegistry,
};
use vikram_os::render::EventRenderer;
use vikram_os::runtime::stable_prefix_for;
use vikram_sandbox::SandboxProfile;

const BIN: &str = env!("CARGO_BIN_EXE_vikram");

#[test]
fn renderer_signals_turn_finished_so_run_loop_can_exit() {
    // Regression guard: an earlier version discarded the match value and always returned false,
    // leaving `run` blocked until its 30-minute timeout after the turn had already completed.
    let renderer = EventRenderer::new(true);
    let finished = Event {
        seq: 1,
        session_id: "s".into(),
        epoch: 0,
        ts_ms: 0,
        msg: EventMsg::TurnFinished {
            outcome: TurnOutcome::Completed,
            usage: TokenUsage::default(),
        },
    };
    assert!(renderer.render(&finished));

    let text = Event {
        seq: 2,
        session_id: "s".into(),
        epoch: 0,
        ts_ms: 0,
        msg: EventMsg::TextDelta { text: "hi".into() },
    };
    assert!(!renderer.render(&text));
}

#[tokio::test]
async fn runtime_exposes_core_tools_and_scoped_lease() {
    let dir = tempfile::TempDir::new().unwrap();
    let app = vikram_os::VikramOsApp::open_kernel_only(
        dir.path(),
        dir.path().join(".vikram"),
        SandboxProfile::Off,
    )
    .await
    .expect("app opens without provider credentials");

    assert!(app.provider.is_none());
    assert!(app.require_provider().is_err());

    let tools: Vec<String> = app
        .registry
        .core_tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for expected in [
        "fs.read",
        "fs.write",
        "fs.edit",
        "search.glob",
        "search.grep",
        "shell.run",
        "tools.search",
        "lcm.expand",
    ] {
        assert!(
            tools.iter().any(|name| name == expected),
            "missing core tool {expected} in {tools:?}"
        );
    }

    assert!(
        app.root_lease
            .allows_write(&app.workspace_root.join("src/lib.rs"))
    );
    assert!(!app.root_lease.allows_write(&PathBuf::from("/etc/passwd")));

    // The L0 prefix must be stable across calls.
    let first = stable_prefix_for(&app.workspace_root, None);
    let second = stable_prefix_for(&app.workspace_root, None);
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );
    app.shutdown().await;
}

#[tokio::test]
async fn run_prompt_executes_streamed_tool_then_completes() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();

    let provider = ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("reading the file".into()),
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call-1".into(),
                name: "fs.read".into(),
                arguments: serde_json::json!({ "path": "main.rs" }),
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
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("main.rs is an empty main function.".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 20,
                    output_tokens: 8,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            },
        ]),
    ]);

    let provider: Arc<dyn vikram_loop::Provider> = Arc::new(provider);
    let app = vikram_os::VikramOsApp::open(
        dir.path(),
        dir.path().join(".vikram"),
        provider,
        SandboxProfile::Off,
    )
    .await
    .expect("app opens");

    // Guards the hang: without a working TurnFinished signal this would block for 30 minutes.
    tokio::time::timeout(
        Duration::from_secs(20),
        vikram_os::commands::run_app_prompt(&app, "what is in main.rs?", Some(8), false),
    )
    .await
    .expect("run_app_prompt must return once the turn finishes")
    .expect("run_app_prompt succeeds");
    app.shutdown().await;
}

#[tokio::test]
async fn run_persists_redacted_session_report_artifact() {
    let dir = tempfile::TempDir::new().unwrap();
    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta(
            "answer uses ghp_abcdefghijklmnopqrstuvwxyz0123456789 for auth".into(),
        ),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);
    let provider: Arc<dyn vikram_loop::Provider> = Arc::new(provider);
    let app = vikram_os::VikramOsApp::open(
        dir.path(),
        dir.path().join(".vikram"),
        provider,
        SandboxProfile::Off,
    )
    .await
    .expect("app opens");

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        vikram_os::commands::run_app_prompt_with_options(
            &app,
            vikram_os::commands::RunOptions {
                prompt: "say hello",
                images: &[],
                max_steps: Some(8),
                session_id: "run-report-1".into(),
                output_format: vikram_os::commands::RunOutputFormat::Json,
                verify_runner: None,
                cancel: None,
            },
        ),
    )
    .await
    .expect("run must finish")
    .expect("run succeeds");
    assert_eq!(result.report.session_id, "run-report-1");

    let tuples = app
        .store
        .query_tuples("session_reports", Some("report"), now_ms())
        .await
        .expect("query session reports");
    assert_eq!(tuples.len(), 1, "one report tuple expected: {tuples:?}");
    let tuple = &tuples[0];
    assert_eq!(tuple.id, "session-report:run-report-1");
    assert_eq!(tuple.payload["session_id"], "run-report-1");
    let uri = tuple.payload["artifact_uri"]
        .as_str()
        .expect("artifact_uri in tuple");
    let bytes = app
        .store
        .get_artifact(uri)
        .await
        .expect("get report artifact")
        .expect("report artifact exists");
    let stored: serde_json::Value = serde_json::from_slice(&bytes).expect("valid report JSON");
    assert_eq!(stored["session_id"], "run-report-1");
    assert_eq!(stored["outcome"], "completed");
    let text = stored["text"].as_str().expect("report text");
    assert!(
        text.contains("[REDACTED]"),
        "stored text not redacted: {text}"
    );
    assert!(
        !text.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        "stored text leaked secret: {text}"
    );

    let loaded = vikram_os::commands::load_session_report(&app, "run-report-1")
        .await
        .expect("load report")
        .expect("report exists for session");
    assert_eq!(loaded["session_id"], "run-report-1");
    assert_eq!(loaded["outcome"], "completed");
    assert!(loaded["usage"]["input_tokens"].is_number());
    assert!(
        vikram_os::commands::load_session_report(&app, "run-missing")
            .await
            .expect("load missing report")
            .is_none()
    );
    app.shutdown().await;
}

#[tokio::test]
async fn sessions_export_writes_canonical_redacted_bundle() {
    use vikram_kernel::{BlackboardTuple, ToolReceipt, TranscriptEntryKind};

    let dir = tempfile::TempDir::new().unwrap();
    let app = vikram_os::VikramOsApp::open_kernel_only(
        dir.path(),
        dir.path().join(".vikram"),
        SandboxProfile::Off,
    )
    .await
    .expect("app opens");
    let session = "ses-export";
    app.store
        .append_event(
            session,
            0,
            10,
            &EventMsg::TextDelta {
                text: "hello ghp_abcdefghijklmnopqrstuvwxyz0123456789".into(),
            },
        )
        .await
        .unwrap();
    app.store
        .save_session_state(
            session,
            3,
            r#"[{"role":"user","content":"secret ghp_abcdefghijklmnopqrstuvwxyz0123456789"}]"#,
            11,
        )
        .await
        .unwrap();
    app.store
        .append_transcript_entry(
            session,
            TranscriptEntryKind::Message,
            &serde_json::json!({"content": "transcript ghp_abcdefghijklmnopqrstuvwxyz0123456789"}),
            12,
        )
        .await
        .unwrap();
    app.store
        .put_tuple(BlackboardTuple {
            id: "plan-ses-export".into(),
            space: "plans".into(),
            kind: "plan".into(),
            payload: serde_json::json!({
                "session_id": session,
                "api_key": "plain-plan-secret",
                "note": "plan ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            }),
            owner: session.into(),
            expires_ms: i64::MAX as u64,
            created_ms: 13,
        })
        .await
        .unwrap();
    app.store
        .record_tool_receipt(
            session,
            &ToolReceipt::compute("lease-1", "fs.read", b"in", b"out", 14, true),
        )
        .await
        .unwrap();
    let report_bytes = serde_json::to_vec(&serde_json::json!({
        "session_id": session,
        "outcome": "completed",
        "text": "done",
    }))
    .unwrap();
    let artifact_uri = app.store.put_artifact(&report_bytes).await.unwrap();
    app.store
        .put_tuple(BlackboardTuple {
            id: format!("session-report:{session}"),
            space: "session_reports".into(),
            kind: "report".into(),
            payload: serde_json::json!({
                "session_id": session,
                "artifact_uri": artifact_uri,
                "saved_ms": 15,
            }),
            owner: "vikram".into(),
            expires_ms: i64::MAX as u64,
            created_ms: 15,
        })
        .await
        .unwrap();

    let out_one = dir.path().join("bundle-one.json");
    let out_two = dir.path().join("bundle-two.json");
    vikram_os::commands::sessions_export(&app, session, &out_one)
        .await
        .expect("first export succeeds");
    vikram_os::commands::sessions_export(&app, session, &out_two)
        .await
        .expect("second export succeeds");
    let bytes_one = std::fs::read(&out_one).unwrap();
    let bytes_two = std::fs::read(&out_two).unwrap();
    assert_eq!(bytes_one, bytes_two, "export must be byte-deterministic");
    let raw = String::from_utf8(bytes_one.clone()).unwrap();
    assert!(
        !raw.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        "export leaked inline secret: {raw}"
    );
    assert!(
        !raw.contains("plain-plan-secret"),
        "export leaked key: {raw}"
    );
    assert!(
        raw.contains("[REDACTED]"),
        "redaction marker missing: {raw}"
    );

    let bundle: serde_json::Value = serde_json::from_slice(&bytes_one).unwrap();
    assert_eq!(bundle["schema"], "vikram.session-bundle.v1");
    assert_eq!(bundle["session_id"], session);
    assert_eq!(bundle["report"]["session_id"], session);
    assert_eq!(bundle["state"]["next_step_seq"], 3);
    assert_eq!(bundle["events"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["transcript"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["plans"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["tool_receipts"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["diagnostics"].as_array().unwrap().len(), 0);
    app.shutdown().await;
}

#[tokio::test]
async fn sessions_export_reports_duplicate_report_index_entries() {
    use vikram_kernel::BlackboardTuple;

    let dir = tempfile::TempDir::new().unwrap();
    let app = vikram_os::VikramOsApp::open_kernel_only(
        dir.path(),
        dir.path().join(".vikram"),
        SandboxProfile::Off,
    )
    .await
    .expect("app opens");
    let session = "ses-dup";
    let artifact_uri = app
        .store
        .put_artifact(br#"{"session_id":"ses-dup","text":"ok"}"#)
        .await
        .unwrap();
    for (id, created_ms) in [
        ("session-report:ses-dup", 20),
        ("session-report:ses-dup-copy", 21),
    ] {
        app.store
            .put_tuple(BlackboardTuple {
                id: id.into(),
                space: "session_reports".into(),
                kind: "report".into(),
                payload: serde_json::json!({
                    "session_id": session,
                    "artifact_uri": artifact_uri,
                    "saved_ms": created_ms,
                }),
                owner: "vikram".into(),
                expires_ms: i64::MAX as u64,
                created_ms,
            })
            .await
            .unwrap();
    }

    let out = dir.path().join("dup.json");
    vikram_os::commands::sessions_export(&app, session, &out)
        .await
        .expect("export succeeds");
    let bundle: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    let diagnostics = bundle["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "diagnostics: {diagnostics:?}");
    assert_eq!(diagnostics[0]["code"], "duplicate_report_index");
    assert_eq!(diagnostics[0]["count"], 2);
    let detail = diagnostics[0]["detail"].as_str().unwrap();
    assert!(detail.contains("session-report:ses-dup"));
    assert!(detail.contains("session-report:ses-dup-copy"));
    app.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn sessions_export_refuses_symlink_output_and_preserves_target() {
    let dir = tempfile::TempDir::new().unwrap();
    let app = vikram_os::VikramOsApp::open_kernel_only(
        dir.path(),
        dir.path().join(".vikram"),
        SandboxProfile::Off,
    )
    .await
    .expect("app opens");
    app.store
        .append_event("ses-link", 0, 1, &EventMsg::TurnStarted)
        .await
        .unwrap();
    let target = dir.path().join("target.txt");
    std::fs::write(&target, "keep me").unwrap();
    let link = dir.path().join("bundle.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = vikram_os::commands::sessions_export(&app, "ses-link", &link)
        .await
        .expect_err("symlink output must be refused");
    assert!(err.to_string().contains("symlink"), "error: {err}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    app.shutdown().await;
}

#[test]
fn sessions_export_missing_session_is_a_config_error() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let out = dir.path().join("missing.json");
    let output = Command::new(BIN)
        .env_remove("VIKRAM_HOME")
        .env("HOME", &home)
        .arg("--workspace")
        .arg(&ws)
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .args(["sessions", "export", "ses-missing", "--output"])
        .arg(&out)
        .output()
        .expect("binary runs");
    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("not found"), "{stderr}");
    assert!(!out.exists(), "missing export must not create output");
}

#[test]
fn sessions_report_missing_is_a_config_error() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let output = Command::new(BIN)
        .env_remove("VIKRAM_HOME")
        .env("HOME", &home)
        .arg("--workspace")
        .arg(&ws)
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .args(["sessions", "report", "ses-missing"])
        .output()
        .expect("binary runs");
    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("report not found"), "{stderr}");
}

#[tokio::test]
async fn run_stream_json_emits_ordered_jsonl_with_terminal_event() {
    let dir = tempfile::TempDir::new().unwrap();
    let provider = ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("streamed answer".into()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]);
    let provider: Arc<dyn vikram_loop::Provider> = Arc::new(provider);
    let app = vikram_os::VikramOsApp::open(
        dir.path(),
        dir.path().join(".vikram"),
        provider,
        SandboxProfile::Off,
    )
    .await
    .expect("app opens");
    let mut output = Vec::new();

    tokio::time::timeout(
        Duration::from_secs(20),
        vikram_os::commands::run_app_prompt_with_format(
            &app,
            "say hello",
            Some(8),
            false,
            vikram_os::commands::RunOutputFormat::StreamJson,
            &mut output,
        ),
    )
    .await
    .expect("stream-json run must finish")
    .expect("stream-json run succeeds");
    app.shutdown().await;

    let stdout = String::from_utf8(output).expect("stream-json output is utf-8");
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
        .collect();
    assert!(!lines.is_empty(), "expected stream-json events");
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line["schemaVersion"], 1);
        assert_eq!(line["sequence"], (index + 1) as u64);
        assert_eq!(line["session_id"], lines[0]["session_id"]);
        assert!(line["type"].as_str().unwrap().contains('.'));
    }
    let terminal = lines.last().unwrap();
    assert_eq!(terminal["type"], "run.completed");
    assert_eq!(terminal["status"], "succeeded");
    assert_eq!(terminal["result"]["outcome"], "completed");
}

#[tokio::test]
async fn tool_registry_exposes_builtin_tools() {
    let registry = ToolRegistry::with_builtins();
    let names: Vec<String> = registry
        .active_tool_specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(names.iter().any(|name| name == "tools.search"));
    assert!(names.iter().any(|name| name == "lcm.expand"));
}

#[test]
fn doctor_warns_without_credentials_but_exits_zero() {
    let dir = tempfile::TempDir::new().unwrap();
    let empty_home = dir.path().join("empty-vikram-home");
    std::fs::create_dir_all(&empty_home).unwrap();
    let output = Command::new(BIN)
        .arg("--workspace")
        .arg(dir.path())
        .arg("doctor")
        .env("VIKRAM_HOME", &empty_home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("binary runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "doctor should exit 0 (WARN) when only the provider is missing: {stderr}"
    );
    assert!(
        stdout.contains("WARN no provider configured"),
        "expected WARN status line: {stdout}"
    );
    assert!(
        !stderr.contains("error:"),
        "WARN path must not print an error: {stderr}"
    );
    assert!(stdout.contains("sqlite wal"), "doctor ran: {stdout}");
    assert!(stdout.contains("core tools"), "doctor ran: {stdout}");
}

#[test]
fn cli_doctor_exits_one_on_real_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    let data_file = dir.path().join("not-a-directory");
    std::fs::write(&data_file, b"x").unwrap();
    let output = Command::new(BIN)
        .arg("--workspace")
        .arg(dir.path())
        .arg("--data-dir")
        .arg(&data_file)
        .arg("doctor")
        .env("VIKRAM_HOME", dir.path().join("home"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("binary runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "doctor should exit non-zero on a real failure (data-dir is a file)"
    );
    assert!(stderr.contains("error:"), "unexpected stderr: {stderr}");
}

#[test]
fn doctor_succeeds_with_dummy_credentials() {
    let dir = tempfile::TempDir::new().unwrap();
    let empty_home = dir.path().join("empty-vikram-home");
    std::fs::create_dir_all(&empty_home).unwrap();
    let output = Command::new(BIN)
        .arg("--workspace")
        .arg(dir.path())
        .arg("doctor")
        .env("VIKRAM_HOME", &empty_home)
        .env("OPENAI_API_KEY", "sk-test-not-a-real-key")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("binary runs");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("status        : OK"), "stdout: {stdout}");
}

#[test]
fn doctor_succeeds_from_vikram_home_nvidia_nim_config() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().join("vikram-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        r#"{"provider":"openai","base_url":"https://integrate.api.nvidia.com/v1","model":"nvidia/nemotron-3.5-super-vl-120b-a12b","api_key_env":"NVIDIA_API_KEY"}"#,
    )
    .unwrap();
    std::fs::write(home.join(".env"), "NVIDIA_API_KEY=nvapi-test-dummy-value\n").unwrap();

    let output = Command::new(BIN)
        .arg("--workspace")
        .arg(dir.path())
        .arg("doctor")
        .env("VIKRAM_HOME", &home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("binary runs");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("integrate.api.nvidia.com/v1"), "{stdout}");
    assert!(
        stdout.contains("nvidia/nemotron-3.5-super-vl-120b-a12b"),
        "{stdout}"
    );
    assert!(!stdout.contains("nvapi-test-dummy-value"), "secret leaked!");
    assert!(stdout.contains("status        : OK"), "{stdout}");
}

#[test]
fn unknown_subcommand_and_bad_sandbox_are_rejected() {
    let output = Command::new(BIN)
        .args(["--sandbox", "yolo", "doctor"])
        .output()
        .expect("binary runs");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown sandbox profile"));
}

#[test]
fn prefix_messages_are_system_role() {
    let prefix = stable_prefix_for(std::path::Path::new("/workspace"), None);
    assert!(
        prefix
            .iter()
            .all(|m| matches!(m.role, vikram_loop::Role::System))
    );
    assert!(matches!(prefix.len(), 2));
    let body = &prefix[0].content;
    assert!(body.contains("ask.user"), "{body}");
    assert!(body.contains("skill.create"), "{body}");
    assert!(body.contains("browser.*"), "{body}");
    assert!(body.contains("browser.stream"), "{body}");
    assert!(body.contains("computer.focus"), "{body}");
    let _ = ChatMessage::system("x");
}

#[test]
fn renderer_handles_ask_user_requested_without_terminating_turn() {
    let renderer = EventRenderer::new(true);
    let ask = Event {
        seq: 3,
        session_id: "s".into(),
        epoch: 0,
        ts_ms: 0,
        msg: EventMsg::AskUserRequested {
            request_id: "req-42".into(),
            question: "Which target should we deploy?".into(),
            choices: vec!["staging".into(), "production".into()],
        },
    };
    assert!(!renderer.render(&ask));
}

#[test]
fn cli_init_scaffolds_without_overwriting_and_never_creates_claude_md() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("project");
    std::fs::create_dir_all(&target).unwrap();

    let first = Command::new(BIN)
        .args(["init", target.to_str().unwrap()])
        .output()
        .expect("init runs");
    assert!(
        first.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&first.stdout);
    assert!(stdout1.contains("created"), "{stdout1}");

    let agents_md = target.join("AGENTS.md");
    let review_md = target.join(".vikram/commands/review.md");
    assert!(agents_md.is_file());
    assert!(review_md.is_file());
    assert!(!target.join("CLAUDE.md").exists());

    // Customize AGENTS.md and verify second `init` skips overwriting it.
    std::fs::write(&agents_md, "# Custom Agents Guide\n").unwrap();
    let second = Command::new(BIN)
        .args(["init", target.to_str().unwrap()])
        .output()
        .expect("second init runs");
    assert!(second.status.success());
    let stdout2 = String::from_utf8_lossy(&second.stdout);
    assert!(stdout2.contains("skipped"), "{stdout2}");
    assert_eq!(
        std::fs::read_to_string(&agents_md).unwrap(),
        "# Custom Agents Guide\n"
    );
}

#[test]
fn cli_completions_bash_generates_script() {
    let output = Command::new(BIN)
        .args(["completions", "bash"])
        .output()
        .expect("completions runs");
    assert!(
        output.status.success(),
        "completions failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("vikram"), "{stdout}");
    assert!(stdout.contains("completions"), "{stdout}");
}

#[tokio::test]
async fn cli_memory_list_search_forget_and_traversal_guard() {
    let dir = tempfile::TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();

    // Seed MemFS and KnowledgeGraph via MemoryFabric.
    let fabric = vikram_memory::MemoryFabric::open(data.join("memory"))
        .await
        .expect("open memory fabric");
    fabric
        .memfs
        .write_and_commit(
            "MEMORY.md",
            "# Notes\nGateway runs on port 7720\n",
            "seed memory",
        )
        .await
        .expect("write MEMORY.md");
    fabric
        .memfs
        .write_and_commit(
            "notes/deploy.md",
            "Use rolling deploys in staging\n",
            "seed deploy",
        )
        .await
        .expect("write deploy.md");
    fabric
        .graph
        .assert_fact(
            "gateway",
            "listen_port",
            "7720",
            0.95,
            now_ms(),
            now_ms(),
            "test://seed",
        )
        .await
        .expect("assert kg fact");
    fabric.shutdown().await.expect("shutdown memory fabric");

    // 1. memory list
    let list_out = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "memory",
            "list",
        ])
        .output()
        .expect("memory list runs");
    assert!(
        list_out.status.success(),
        "memory list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_stdout.contains("MEMORY.md"), "{list_stdout}");
    assert!(list_stdout.contains("notes/deploy.md"), "{list_stdout}");

    // 2. memory search (case-insensitive MemFS + KG)
    let search_out = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "memory",
            "search",
            "GATEWAY",
        ])
        .output()
        .expect("memory search runs");
    assert!(
        search_out.status.success(),
        "memory search failed: {}",
        String::from_utf8_lossy(&search_out.stderr)
    );
    let search_stdout = String::from_utf8_lossy(&search_out.stdout);
    assert!(
        search_stdout.contains("memfs:MEMORY.md:2:"),
        "{search_stdout}"
    );
    assert!(
        search_stdout.contains("kg:gateway listen_port 7720"),
        "{search_stdout}"
    );

    // 3. memory forget rejects absolute and .. traversal paths
    for bad in ["/etc/passwd", "../outside.md", "notes/../../secret.md"] {
        let bad_out = Command::new(BIN)
            .args([
                "--workspace",
                ws.to_str().unwrap(),
                "--data-dir",
                data.to_str().unwrap(),
                "memory",
                "forget",
                bad,
            ])
            .output()
            .expect("memory forget bad runs");
        assert!(
            !bad_out.status.success(),
            "expected failure for `{bad}`, got success"
        );
    }

    // 4. memory forget removes valid target, then reports not found on retry
    let forget_out = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "memory",
            "forget",
            "notes/deploy.md",
        ])
        .output()
        .expect("memory forget runs");
    assert!(forget_out.status.success());
    let forget_stdout = String::from_utf8_lossy(&forget_out.stdout);
    assert!(
        forget_stdout.contains("removed memory file `notes/deploy.md`"),
        "{forget_stdout}"
    );
    assert!(!data.join("memory/memfs/notes/deploy.md").exists());

    let missing_out = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "memory",
            "forget",
            "notes/deploy.md",
        ])
        .output()
        .expect("memory forget missing runs");
    assert!(missing_out.status.success());
    assert!(
        String::from_utf8_lossy(&missing_out.stdout).contains("not found"),
        "{}",
        String::from_utf8_lossy(&missing_out.stdout)
    );
}

#[tokio::test]
async fn cli_approvals_list_revoke_and_clear() {
    let dir = tempfile::TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let store = KernelStore::open(data.join("kernel.db"))
        .await
        .expect("open store");
    let created = now_ms();
    for tool in ["shell.run", "fs.write"] {
        store
            .put_tuple(vikram_kernel::BlackboardTuple {
                id: format!("approval_rule:{tool}"),
                space: "approval_rules".to_owned(),
                kind: "tool".to_owned(),
                payload: serde_json::json!({ "tool": tool, "created_ms": created }),
                owner: "test".to_owned(),
                expires_ms: i64::MAX as u64,
                created_ms: created,
            })
            .await
            .expect("put approval tuple");
    }
    store.shutdown().await.expect("shutdown store");

    // 1. list
    let list1 = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "approvals",
            "list",
        ])
        .output()
        .expect("approvals list");
    assert!(list1.status.success());
    let out1 = String::from_utf8_lossy(&list1.stdout);
    assert!(out1.contains("shell.run"), "{out1}");
    assert!(out1.contains("fs.write"), "{out1}");

    // 2. revoke one tool
    let revoke = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "approvals",
            "revoke",
            "shell.run",
        ])
        .output()
        .expect("approvals revoke");
    assert!(revoke.status.success());

    let list2 = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "approvals",
            "list",
        ])
        .output()
        .expect("approvals list after revoke");
    let out2 = String::from_utf8_lossy(&list2.stdout);
    assert!(!out2.contains("shell.run"), "{out2}");
    assert!(out2.contains("fs.write"), "{out2}");

    // 3. clear remaining
    let clear = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "approvals",
            "clear",
        ])
        .output()
        .expect("approvals clear");
    assert!(clear.status.success());
    assert!(
        String::from_utf8_lossy(&clear.stdout).contains("cleared 1"),
        "{}",
        String::from_utf8_lossy(&clear.stdout)
    );

    let list3 = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "approvals",
            "list",
        ])
        .output()
        .expect("approvals list after clear");
    assert!(
        String::from_utf8_lossy(&list3.stdout).contains("no active permanent"),
        "{}",
        String::from_utf8_lossy(&list3.stdout)
    );
}

#[test]
fn cli_doctor_fix_creates_dirs_and_tightens_env_permissions() {
    let dir = tempfile::TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("missing-data");
    let home = dir.path().join("vikram-home");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let env_file = home.join(".env");
    std::fs::write(&env_file, "OPENAI_API_KEY=sk-test-secret-do-not-print\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&env_file).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&env_file, perms).unwrap();
    }

    assert!(!data.exists());
    let output = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "doctor",
            "--fix",
        ])
        .env("VIKRAM_HOME", &home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("doctor --fix runs");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "doctor --fix failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(data.is_dir());
    assert!(data.join("memory").is_dir());
    assert!(
        stdout.contains("fix           : created directory"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("sk-test-secret-do-not-print"),
        "secret leaked!"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&env_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0o600, got {mode:04o}");
        assert!(stdout.contains("set 0600 permissions"), "{stdout}");
    }
    assert!(stdout.contains("status        : OK"), "{stdout}");
}

#[test]
fn run_image_validation_and_png_encoding() {
    let dir = tempfile::TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // Unknown extension rejected by CLI binary before needing provider credentials.
    let bad_ext = dir.path().join("photo.bmp");
    std::fs::write(&bad_ext, b"BM").unwrap();
    let out_bad_ext = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "run",
            "--image",
            bad_ext.to_str().unwrap(),
            "describe this",
        ])
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("run --image bad ext");
    assert!(!out_bad_ext.status.success());
    assert!(
        String::from_utf8_lossy(&out_bad_ext.stderr).contains("unsupported image format"),
        "{}",
        String::from_utf8_lossy(&out_bad_ext.stderr)
    );

    // Unreadable/missing PNG rejected cleanly.
    let missing_png = dir.path().join("missing.png");
    let out_missing = Command::new(BIN)
        .args([
            "--workspace",
            ws.to_str().unwrap(),
            "run",
            "--image",
            missing_png.to_str().unwrap(),
            "describe this",
        ])
        .output()
        .expect("run --image missing");
    assert!(!out_missing.status.success());
    assert!(
        String::from_utf8_lossy(&out_missing.stderr).contains("failed reading image"),
        "{}",
        String::from_utf8_lossy(&out_missing.stderr)
    );

    // Valid 1x1 PNG attachment encoding via helper.
    let png_path = dir.path().join("pixel.png");
    let png_bytes: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    std::fs::write(&png_path, png_bytes).unwrap();
    let attachments = vikram_os::commands::load_image_attachments(&[png_path]).unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].media_type, "image/png");
    assert_eq!(attachments[0].label.as_deref(), Some("pixel.png"));
    assert_eq!(attachments[0].data_base64, "iVBORw0KGgoAAAAN");
}

#[tokio::test]
async fn app_wires_ask_user_tool_and_multimodal_run() {
    let dir = tempfile::TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();

    let png_path = dir.path().join("sample.png");
    std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").unwrap();
    let attachments = vikram_os::commands::load_image_attachments(&[png_path]).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "ask-1".into(),
                name: "ask.user".into(),
                arguments: serde_json::json!({
                    "question": "Pick an option",
                    "choices": ["alpha", "beta"]
                }),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("done with alpha".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let app = vikram_os::VikramOsApp::open(
        &ws,
        &data,
        Arc::clone(&provider) as Arc<dyn vikram_loop::Provider>,
        SandboxProfile::Off,
    )
    .await
    .expect("open app");

    assert!(app.registry.get("ask.user").is_some());

    // Subscribe to events and answer the AskUserRequested via app.sender() (out-of-band forwarder).
    let mut rx = app.bus.subscribe();
    let sender = app.sender();
    let responder = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let EventMsg::AskUserRequested { request_id, .. } = ev.msg {
                sender
                    .send(vikram_kernel::Submission {
                        id: "ans-1".into(),
                        session_id: ev.session_id,
                        epoch: ev.epoch,
                        lease: None,
                        op: vikram_kernel::Op::AnswerAskUser {
                            request_id,
                            answer: "alpha".into(),
                        },
                    })
                    .await
                    .unwrap();
                break;
            }
        }
    });

    tokio::time::timeout(
        Duration::from_secs(10),
        vikram_os::commands::run_app_prompt_with_images(
            &app,
            "inspect image and ask",
            &attachments,
            Some(6),
            false,
        ),
    )
    .await
    .expect("run_app_prompt_with_images completes")
    .expect("run succeeds");

    responder.await.unwrap();
    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[0]
            .transcript
            .iter()
            .any(|m| !m.images.is_empty() && m.images[0].media_type == "image/png"),
        "expected multimodal image attachment in provider request"
    );

    app.shutdown().await;
}

#[test]
fn cli_web_subcommand_parses_bind_token_and_open() {
    let help = Command::new(BIN)
        .args(["web", "--help"])
        .output()
        .expect("web --help runs");
    assert!(
        help.status.success(),
        "web --help failed: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("--bind"), "{help_stdout}");
    assert!(help_stdout.contains("127.0.0.1:7890"), "{help_stdout}");
    assert!(help_stdout.contains("--token"), "{help_stdout}");
    assert!(help_stdout.contains("--open"), "{help_stdout}");

    // Valid flags pass clap parsing and reach provider resolution without leaking the token.
    let dir = tempfile::TempDir::new().unwrap();
    let empty_home = dir.path().join("empty-vikram-home");
    std::fs::create_dir_all(&empty_home).unwrap();
    let parsed_ok = Command::new(BIN)
        .args([
            "--workspace",
            dir.path().to_str().unwrap(),
            "web",
            "--bind",
            "127.0.0.1:8088",
            "--token",
            "secret-web-token",
            "--open",
        ])
        .env("VIKRAM_HOME", &empty_home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("web invocation runs");
    assert!(!parsed_ok.status.success());
    let stderr_ok = String::from_utf8_lossy(&parsed_ok.stderr);
    let stdout_ok = String::from_utf8_lossy(&parsed_ok.stdout);
    assert!(
        stderr_ok.contains("no LLM provider configured"),
        "expected clap to accept --bind/--token/--open and reach provider check, got stderr: {stderr_ok}"
    );
    assert!(!stderr_ok.contains("secret-web-token"), "token leaked!");
    assert!(!stdout_ok.contains("secret-web-token"), "token leaked!");

    // Invalid SocketAddr for --bind is rejected by clap.
    let bad_bind = Command::new(BIN)
        .args(["web", "--bind", "not-a-socket-addr"])
        .output()
        .expect("web bad bind runs");
    assert!(!bad_bind.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_bind.stderr);
    assert!(bad_stderr.contains("--bind"), "{bad_stderr}");
}

#[test]
fn completions_helper_writes_output_and_ignores_broken_pipe() {
    struct BrokenPipeWriter;
    impl std::io::Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut cmd = clap::Command::new("vikram")
        .subcommand(clap::Command::new("web"))
        .subcommand(clap::Command::new("doctor"));

    let mut out = Vec::new();
    vikram_os::commands::write_completions(clap_complete::Shell::Bash, &mut cmd, &mut out)
        .expect("write_completions succeeds");
    let script = String::from_utf8(out).expect("utf8 completion script");
    assert!(script.contains("vikram"), "{script}");
    assert!(script.contains("web"), "{script}");

    let mut broken = BrokenPipeWriter;
    vikram_os::commands::write_completions(clap_complete::Shell::Bash, &mut cmd, &mut broken)
        .expect("BrokenPipe must be ignored cleanly");
}

#[tokio::test]
async fn doctor_registers_85_core_tools_including_computer_focus_and_browser_stream() {
    let dir = tempfile::TempDir::new().unwrap();
    let empty_home = dir.path().join("empty-vikram-home");
    std::fs::create_dir_all(&empty_home).unwrap();

    // Runtime check: code_mode = false registers 85 core tools including the new ones.
    let app = vikram_os::VikramOsApp::open_kernel_only(
        dir.path(),
        dir.path().join(".vikram-rt"),
        SandboxProfile::Off,
    )
    .await
    .expect("open app");
    assert!(!app.allow_code_mode);
    let tool_names: Vec<String> = app
        .registry
        .core_tool_specs()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(tool_names.len(), 85, "tools: {tool_names:?}");
    assert!(tool_names.iter().any(|n| n == "computer.focus"));
    assert!(tool_names.iter().any(|n| n == "computer.guide"));
    assert!(tool_names.iter().any(|n| n == "computer.elements"));
    assert!(tool_names.iter().any(|n| n == "browser.stream"));
    assert!(tool_names.iter().any(|n| n == "skill.delete"));
    assert!(tool_names.iter().any(|n| n == "ticket.delete"));
    for expected in ["lcm.describe", "lcm.grep", "goal.set", "goal.update"] {
        assert!(
            tool_names.iter().any(|n| n == expected),
            "missing {expected}"
        );
    }
    app.shutdown().await;

    // CLI `doctor` check with dummy provider credentials.
    let output = Command::new(BIN)
        .arg("--workspace")
        .arg(dir.path())
        .arg("doctor")
        .env("VIKRAM_HOME", &empty_home)
        .env("OPENAI_API_KEY", "sk-test-not-a-real-key")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("NVIDIA_API_KEY")
        .output()
        .expect("doctor runs");
    assert!(
        output.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("core tools    : 85 ["), "{stdout}");
    assert!(stdout.contains("computer.focus"), "{stdout}");
    assert!(stdout.contains("browser.stream"), "{stdout}");
}

#[tokio::test]
async fn kernel_only_app_runs_crud_commands_without_credentials() {
    let dir = tempfile::TempDir::new().unwrap();
    let app = vikram_os::VikramOsApp::open_kernel_only(
        dir.path(),
        dir.path().join(".vikram"),
        SandboxProfile::Off,
    )
    .await
    .expect("kernel-only app opens without provider credentials");
    assert!(app.provider.is_none());
    assert!(app.require_provider().is_err());

    // Doctor must succeed without any provider secret.
    vikram_os::commands::doctor(&app).await.expect("doctor");

    // Bot CRUD.
    vikram_os::commands::bot_create(
        &app,
        "triage",
        "reviewer",
        "You review pull requests.",
        None,
        None,
    )
    .await
    .expect("bot create");
    vikram_os::commands::bot_list(&app, false)
        .await
        .expect("bot list");
    vikram_os::commands::bot_delete(&app, "triage")
        .await
        .expect("bot delete");

    // Cron CRUD: create a harmless daily 03:00 schedule, then remove it by id.
    vikram_os::commands::cron_add(&app, "nightly", "0 3 * * *", "summary", None)
        .await
        .expect("cron add");
    vikram_os::commands::cron_list(&app, false)
        .await
        .expect("cron list");
    let jobs = vikram_os::cron::CronRegistry::new(app.store.clone())
        .list()
        .await
        .expect("list cron jobs");
    assert_eq!(jobs.len(), 1);
    vikram_os::commands::cron_remove(&app, &jobs[0].id)
        .await
        .expect("cron remove");
    assert!(
        vikram_os::cron::CronRegistry::new(app.store.clone())
            .list()
            .await
            .expect("list cron jobs")
            .is_empty()
    );

    // Session/usage info commands work on an empty store.
    vikram_os::commands::sessions_list(&app, 10, false)
        .await
        .expect("sessions list");
    vikram_os::commands::usage(&app, 10, false)
        .await
        .expect("usage");

    app.shutdown().await;
}

#[test]
fn profile_flag_isolates_vikram_home_globally() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let set = Command::new(BIN)
        .env_remove("VIKRAM_HOME")
        .env("HOME", &home)
        .arg("--workspace")
        .arg(&ws)
        .args(["--profile", "alpha", "config", "set", "confinement", "none"])
        .output()
        .expect("binary runs");
    assert!(
        set.status.success(),
        "profile config set failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(
        home.join(".vikram-alpha/config.json").is_file(),
        "profile home should hold config.json"
    );
    assert!(
        !home.join(".vikram/config.json").exists(),
        "default home must stay untouched"
    );

    let get = Command::new(BIN)
        .env_remove("VIKRAM_HOME")
        .env("HOME", &home)
        .arg("--workspace")
        .arg(&ws)
        .args(["config", "get", "confinement", "--profile", "alpha"])
        .output()
        .expect("binary runs");
    assert!(
        get.status.success(),
        "global flag after subcommand failed: {}",
        String::from_utf8_lossy(&get.stderr)
    );
    let stdout = String::from_utf8_lossy(&get.stdout);
    assert!(stdout.contains("confinement = none"), "{stdout}");
}

#[test]
fn profile_flag_rejects_conflicts_and_bad_names() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let custom = dir.path().join("custom-home");
    let conflict = Command::new(BIN)
        .env("HOME", &home)
        .env("VIKRAM_HOME", &custom)
        .arg("--workspace")
        .arg(&ws)
        .args(["--profile", "alpha", "config", "list"])
        .output()
        .expect("binary runs");
    assert_eq!(conflict.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&conflict.stderr);
    assert!(stderr.contains("--profile"), "{stderr}");
    assert!(stderr.contains("VIKRAM_HOME"), "{stderr}");
    assert!(!custom.exists(), "conflict must not create a home");

    for bad in ["../escape", "..", "a/b", ".hidden", "bad name"] {
        let output = Command::new(BIN)
            .env_remove("VIKRAM_HOME")
            .env("HOME", &home)
            .arg("--workspace")
            .arg(&ws)
            .args(["--profile", bad, "config", "list"])
            .output()
            .expect("binary runs");
        assert_eq!(output.status.code(), Some(3), "profile {bad:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid profile name"), "{bad:?}: {stderr}");
    }
    assert!(!dir.path().join("escape").exists());
    assert!(!home.join(".vikram").exists());
}

#[test]
fn cli_mcp_add_list_trust_and_untrust_round_trip() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let run = |args: &[&str]| {
        Command::new(BIN)
            .env("VIKRAM_HOME", &home)
            .env("HOME", dir.path())
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("NVIDIA_API_KEY")
            .arg("--workspace")
            .arg(&ws)
            .args(args)
            .output()
            .expect("binary runs")
    };

    // Empty workspace: JSON list is `[]`, human list reports trust state.
    let list = run(&[
        "--sandbox",
        "off",
        "--confinement",
        "none",
        "mcp",
        "list",
        "--json",
    ]);
    assert!(
        list.status.success(),
        "mcp list failed: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&list.stdout).trim(), "[]");

    let trust = run(&["mcp", "trust"]);
    assert!(
        trust.status.success(),
        "mcp trust failed: {}",
        String::from_utf8_lossy(&trust.stderr)
    );
    let trust_stdout = String::from_utf8_lossy(&trust.stdout);
    assert!(trust_stdout.contains("is now trusted"), "{trust_stdout}");
    let trust_dir = home.join("mcp-trusted-workspaces");
    let markers: Vec<_> = std::fs::read_dir(&trust_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(markers.len(), 1);
    assert_eq!(std::fs::read_to_string(&markers[0]).unwrap(), "trusted\n");

    let human = run(&["--sandbox", "off", "--confinement", "none", "mcp", "list"]);
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human.status.success(), "{human_stdout}");
    assert!(
        human_stdout.contains("no external MCP servers configured"),
        "{human_stdout}"
    );
    assert!(human_stdout.contains("trusted=true"), "{human_stdout}");

    // Add a local and a remote server through the CLI.
    let add_local = run(&[
        "mcp",
        "add",
        "local",
        "--command",
        "/bin/true",
        "--arg",
        "server.js",
        "--env",
        "TOKEN=a=b",
        "--cwd",
        "sub",
        "--startup-timeout",
        "150",
        "--catalog-timeout",
        "250",
        "--execution-timeout",
        "350",
        "--protocol",
        "legacy",
        "--type",
        "local",
    ]);
    let add_local_stderr = String::from_utf8_lossy(&add_local.stderr);
    assert!(add_local.status.success(), "{add_local_stderr}");
    assert!(
        String::from_utf8_lossy(&add_local.stdout).contains("saved MCP server `local`"),
        "{}",
        String::from_utf8_lossy(&add_local.stdout)
    );

    let add_remote = run(&[
        "mcp",
        "add",
        "remote",
        "--url",
        "http://127.0.0.1:1/mcp",
        "--header",
        "Authorization=Bearer token",
        "--timeout",
        "120",
        "--protocol",
        "2026-07-28",
        "--type",
        "http",
    ]);
    let add_remote_stderr = String::from_utf8_lossy(&add_remote.stderr);
    assert!(add_remote.status.success(), "{add_remote_stderr}");

    let config_path = ws.join(".vikram").join("mcp.json");
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let local = &doc["mcpServers"]["local"];
    assert_eq!(local["command"], "/bin/true");
    assert_eq!(local["args"], serde_json::json!(["server.js"]));
    assert_eq!(local["env"]["TOKEN"], "a=b");
    assert_eq!(local["cwd"], "sub");
    assert_eq!(
        local["timeout"],
        serde_json::json!({"startup": 150, "catalog": 250, "execution": 350})
    );
    assert_eq!(local["protocol"], "legacy");
    assert!(local.get("type").is_none());
    assert!(local.get("disabled").is_none());

    let remote = &doc["mcpServers"]["remote"];
    assert_eq!(remote["url"], "http://127.0.0.1:1/mcp");
    assert_eq!(remote["headers"]["Authorization"], "Bearer token");
    assert_eq!(remote["timeout"], 120);
    assert_eq!(remote["protocol"], "2026-07-28");
    assert!(remote.get("type").is_none());

    // Invalid add is rejected without touching the saved file.
    let bad_add = run(&[
        "mcp",
        "add",
        "bad",
        "--command",
        "node",
        "--url",
        "http://127.0.0.1:1/mcp",
    ]);
    assert!(!bad_add.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_add.stderr);
    assert!(bad_stderr.contains("not both"), "{bad_stderr}");
    let after_bad: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(after_bad["mcpServers"].get("bad").is_none());

    // Trusted list reports both servers (connection failures included) with trust state.
    let listed = run(&[
        "--sandbox",
        "off",
        "--confinement",
        "none",
        "mcp",
        "list",
        "--json",
    ]);
    let listed_stderr = String::from_utf8_lossy(&listed.stderr);
    assert!(listed.status.success(), "{listed_stderr}");
    let items: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&listed.stdout)).unwrap();
    let items = items.as_array().expect("list JSON array");
    assert_eq!(items.len(), 2, "{items:?}");
    let names: Vec<&str> = items
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["local", "remote"]);
    assert_eq!(items[0]["transport"], "stdio");
    assert_eq!(items[1]["transport"], "http");
    for item in items {
        assert_eq!(item["tools"], 0);
        assert!(item["error"].is_string(), "{item}");
        assert_eq!(item["workspace_trusted"], true, "{item}");
    }

    let listed_human = run(&["--sandbox", "off", "--confinement", "none", "mcp", "list"]);
    let listed_human_stdout = String::from_utf8_lossy(&listed_human.stdout);
    assert!(listed_human.status.success(), "{listed_human_stdout}");
    assert!(
        listed_human_stdout.contains("trusted=true"),
        "{listed_human_stdout}"
    );

    let untrust = run(&["mcp", "untrust"]);
    let untrust_stderr = String::from_utf8_lossy(&untrust.stderr);
    assert!(untrust.status.success(), "{untrust_stderr}");
    assert!(
        String::from_utf8_lossy(&untrust.stdout).contains("is now untrusted"),
        "{}",
        String::from_utf8_lossy(&untrust.stdout)
    );
    assert!(!markers[0].exists());

    let untrusted_list = run(&[
        "--sandbox",
        "off",
        "--confinement",
        "none",
        "mcp",
        "list",
        "--json",
    ]);
    assert!(
        untrusted_list.status.success(),
        "{}",
        String::from_utf8_lossy(&untrusted_list.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&untrusted_list.stdout).trim(), "[]");

    let missing = dir.path().join("missing-workspace");
    let missing_trust = Command::new(BIN)
        .env("VIKRAM_HOME", &home)
        .env("HOME", dir.path())
        .arg("--workspace")
        .arg(&ws)
        .args(["mcp", "trust"])
        .arg(&missing)
        .output()
        .expect("binary runs");
    assert!(!missing_trust.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing_trust.stderr);
    assert!(
        missing_stderr.contains("cannot resolve workspace path"),
        "{missing_stderr}"
    );
}
