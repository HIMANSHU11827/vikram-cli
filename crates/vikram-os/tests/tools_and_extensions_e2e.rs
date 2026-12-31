//! Real end-to-end tests exercising every core tool, Git, Time, Memory, Cron scheduler,
//! Skills discovery, signed Wasm plugins, Stdio/HTTP MCP servers, and Bots/Subagents/Hives.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvVarGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvVarGuard {
    fn set(key: &'static str, val: &Path) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os(key);
        unsafe { std::env::set_var(key, val) };
        Self {
            key,
            prev,
            _lock: lock,
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use vikram_gateway_v2::{GatewayAuth, GatewayServer};
use vikram_hive::{BotDefinition, HiveDefinition, HiveMember, HiveMemberKind};
use vikram_kernel::{
    CapabilityLease, DeliveryMode, EventMsg, Op, Submission, TokenUsage, TurnOutcome, now_ms,
};
use vikram_loop::{
    FileStampTracker, PathLockTable, ProviderEvent, ScriptedProvider, ScriptedResponse, StopReason,
    ToolCall, ToolContext, ToolError, ToolRegistry, TurnPolicyConfig,
};
use vikram_os::VikramOsApp;
use vikram_os::cron::{CronRegistry, spawn_scheduler};
use vikram_os::mcp_client::{
    McpClientManager, McpProtocol, McpServerConfig, McpServerTransport, McpTimeouts,
};
use vikram_sandbox::SandboxProfile;
use vikram_tools::{
    HookPoint6, PluginCapabilities, PluginManifest, SigningKey, sha256_hex, sign_manifest,
};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git executes");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init"]);
    git(dir, &["config", "user.name", "Vikram Test"]);
    git(dir, &["config", "user.email", "test@vikram.local"]);
    git(dir, &["checkout", "-b", "main"]);
}

fn tool_ctx(app: &VikramOsApp, session_id: &str) -> ToolContext {
    ToolContext {
        session_id: session_id.to_owned(),
        step_seq: 1,
        workspace_root: app.workspace_root.clone(),
        cancel: CancellationToken::new(),
        store: app.store.clone(),
        locks: Arc::new(PathLockTable::new()),
        stamps: Arc::new(FileStampTracker::new()),
        lease: CapabilityLease::new_root(
            now_ms(),
            now_ms() + 600_000,
            None,
            vec![app.workspace_root.clone()],
            true,
            4,
        ),
        pre_approved: true,
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[tokio::test]
async fn core_fs_search_shell_output_plan_and_time_tools_work_end_to_end() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let app = VikramOsApp::open(&ws, &data, provider, SandboxProfile::Off)
        .await
        .expect("app opens");
    let ctx = tool_ctx(&app, "ses-core");

    // time.now
    let time_out = app
        .registry
        .get("time.now")
        .unwrap()
        .execute(json!({}), ctx.clone())
        .await
        .unwrap();
    let time_val: Value = serde_json::from_str(&time_out.text).unwrap();
    assert!(
        time_val["utc_date"].as_str().unwrap().len() == 10,
        "unexpected utc_date: {time_val}"
    );
    assert!(time_val["unix_secs"].as_u64().unwrap() > 1_700_000_000);

    // fs.write -> fs.read -> fs.edit -> fs.patch
    let fs_write = app.registry.get("fs.write").unwrap();
    let fs_read = app.registry.get("fs.read").unwrap();
    let fs_edit = app.registry.get("fs.edit").unwrap();
    let fs_patch = app.registry.get("fs.patch").unwrap();
    let fs_list = app.registry.get("fs.list").unwrap();
    let fs_move = app.registry.get("fs.move").unwrap();
    let fs_delete = app.registry.get("fs.delete").unwrap();

    fs_write
        .execute(
            json!({ "path": "src/demo.rs", "content": "pub fn add(a: i32) -> i32 { a + 1 }\n" }),
            ctx.clone(),
        )
        .await
        .unwrap();

    let read1 = fs_read
        .execute(json!({ "path": "src/demo.rs" }), ctx.clone())
        .await
        .unwrap();
    assert!(read1.text.contains("a + 1"));

    fs_edit
        .execute(
            json!({ "path": "src/demo.rs", "target": "a + 1", "replacement": "a + 2" }),
            ctx.clone(),
        )
        .await
        .unwrap();

    fs_patch
        .execute(
            json!({
                "edits": [
                    { "path": "src/demo.rs", "target": "add(a: i32)", "replacement": "inc2(a: i32)" }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();

    // fs.list
    let list_out = fs_list
        .execute(json!({ "path": ".", "max_depth": 3 }), ctx.clone())
        .await
        .unwrap();
    let list_json: Value = serde_json::from_str(&list_out.text).unwrap();
    assert!(
        list_json["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "src/demo.rs" && e["kind"] == "file")
    );

    // search.glob & search.grep
    let glob_out = app
        .registry
        .get("search.glob")
        .unwrap()
        .execute(json!({ "pattern": "**/*.rs" }), ctx.clone())
        .await
        .unwrap();
    assert!(glob_out.text.contains("src/demo.rs"));

    let grep_out = app
        .registry
        .get("search.grep")
        .unwrap()
        .execute(json!({ "pattern": "inc2" }), ctx.clone())
        .await
        .unwrap();
    assert!(grep_out.text.contains("src/demo.rs"));

    // fs.move & fs.delete + protected path / escape checks
    fs_move
        .execute(
            json!({ "from": "src/demo.rs", "to": "src/renamed.rs" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(!ws.join("src/demo.rs").exists());
    assert!(ws.join("src/renamed.rs").exists());

    let escape_err = fs_list
        .execute(json!({ "path": "../outside" }), ctx.clone())
        .await
        .unwrap_err();
    assert!(matches!(escape_err, ToolError::CapabilityDenied(_)));

    let root_del_err = fs_delete
        .execute(json!({ "path": ".", "recursive": true }), ctx.clone())
        .await
        .unwrap_err();
    assert!(matches!(root_del_err, ToolError::CapabilityDenied(_)));

    let prot_del_err = fs_delete
        .execute(json!({ "path": ".git/config" }), ctx.clone())
        .await
        .unwrap_err();
    assert!(matches!(prot_del_err, ToolError::CapabilityDenied(_)));

    fs_delete
        .execute(json!({ "path": "src/renamed.rs" }), ctx.clone())
        .await
        .unwrap();
    assert!(!ws.join("src/renamed.rs").exists());

    // shell.run + output.read + plan.update
    let shell_out = app
        .registry
        .get("shell.run")
        .unwrap()
        .execute(
            json!({ "command": "printf 'hello-shell-e2e\\n'" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(shell_out.text.contains("hello-shell-e2e"));

    let cas_uri = ctx
        .store
        .put_artifact(b"line1\nhello-cas-e2e\nline3\n")
        .await
        .unwrap();
    let output_out = app
        .registry
        .get("output.read")
        .unwrap()
        .execute(
            json!({ "uri": cas_uri, "find": "hello-cas-e2e" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(output_out.text.contains("hello-cas-e2e"));

    let plan_out = app
        .registry
        .get("plan.update")
        .unwrap()
        .execute(
            json!({
                "steps": [
                    { "id": "s1", "title": "Verify build", "status": "completed" }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(plan_out.text.contains("[completed] s1: Verify build"));

    app.shutdown().await;
}

#[tokio::test]
async fn git_tools_status_diff_and_log_work_on_real_repo() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("repo");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();
    init_git_repo(&ws);
    std::fs::write(ws.join("README.md"), "# Vikram\n").unwrap();
    git(&ws, &["add", "README.md"]);
    git(&ws, &["commit", "-m", "initial commit"]);

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let app = VikramOsApp::open(&ws, &data, provider, SandboxProfile::Off)
        .await
        .unwrap();
    let ctx = tool_ctx(&app, "ses-git");

    std::fs::write(ws.join("README.md"), "# Vikram v2\n").unwrap();
    std::fs::write(ws.join("notes.txt"), "staged note\n").unwrap();
    git(&ws, &["add", "notes.txt"]);

    let status_out = app
        .registry
        .get("git.status")
        .unwrap()
        .execute(json!({}), ctx.clone())
        .await
        .unwrap();
    let status_json: Value = serde_json::from_str(&status_out.text).unwrap();
    assert_eq!(status_json["branch"], "main");
    assert_eq!(status_json["clean"], false);
    assert_eq!(status_json["staged"][0]["path"], "notes.txt");
    assert_eq!(status_json["unstaged"][0]["path"], "README.md");

    let diff_unstaged = app
        .registry
        .get("git.diff")
        .unwrap()
        .execute(json!({ "path": "README.md" }), ctx.clone())
        .await
        .unwrap();
    assert!(diff_unstaged.text.contains("Vikram v2"));

    let diff_staged = app
        .registry
        .get("git.diff")
        .unwrap()
        .execute(json!({ "staged": true }), ctx.clone())
        .await
        .unwrap();
    assert!(diff_staged.text.contains("staged note"));

    let log_out = app
        .registry
        .get("git.log")
        .unwrap()
        .execute(json!({ "limit": 5 }), ctx.clone())
        .await
        .unwrap();
    let log_json: Value = serde_json::from_str(&log_out.text).unwrap();
    assert_eq!(log_json["commits"][0]["subject"], "initial commit");

    app.shutdown().await;
}

#[tokio::test]
async fn memory_and_cron_tools_and_live_scheduler_work_end_to_end() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::events(vec![
        ProviderEvent::TextDelta("cron fired ok".into()),
        ProviderEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        },
    ])]));
    let app = VikramOsApp::open(&ws, &data, provider, SandboxProfile::Off)
        .await
        .unwrap();
    let ctx = tool_ctx(&app, "ses-mem-cron");

    // memory.assert -> memory.search
    let assert_out = app
        .registry
        .get("memory.assert")
        .unwrap()
        .execute(
            json!({
                "subject": "vikram",
                "predicate": "uses_transport",
                "object": "nvidia_nim_sse"
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(assert_out.text.contains("uses_transport"));

    let search_out = app
        .registry
        .get("memory.search")
        .unwrap()
        .execute(json!({ "query": "nvidia_nim_sse" }), ctx.clone())
        .await
        .unwrap();
    assert!(search_out.text.contains("nvidia_nim_sse"));

    // cron.* tools
    let create_out = app
        .registry
        .get("cron.create")
        .unwrap()
        .execute(
            json!({
                "name": "nightly-check",
                "schedule": "@every 60s",
                "prompt": "check health"
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    let job_json: Value = serde_json::from_str(&create_out.text).unwrap();
    let job_id = job_json["id"].as_str().unwrap().to_owned();

    let list_out = app
        .registry
        .get("cron.list")
        .unwrap()
        .execute(json!({}), ctx.clone())
        .await
        .unwrap();
    assert!(list_out.text.contains("nightly-check"));

    app.registry
        .get("cron.toggle")
        .unwrap()
        .execute(json!({ "id": job_id, "enabled": false }), ctx.clone())
        .await
        .unwrap();

    // cron.run_now dispatches to coordinator
    let mut rx = app.bus.subscribe();
    let run_out = app
        .registry
        .get("cron.run_now")
        .unwrap()
        .execute(json!({ "id": "nightly-check" }), ctx.clone())
        .await
        .unwrap();
    assert!(run_out.text.contains("cron-"));

    // Wait for TurnFinished on the cron session.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_finish = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(ev) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
            && let Ok(ev) = ev
            && matches!(ev.msg, EventMsg::TurnFinished { .. })
            && ev.session_id.starts_with("cron-")
        {
            saw_finish = true;
            break;
        }
    }
    assert!(saw_finish, "cron.run_now did not complete coordinator turn");

    // Due job scheduler dispatch test
    let sched_reg = CronRegistry::new(app.store.clone());
    let mut due_job = sched_reg
        .create(
            "due-once",
            &format!("@once {}", now_ms().saturating_sub(1000)),
            "hi once",
            None,
        )
        .await
        .unwrap();
    due_job.next_run_ms = Some(now_ms().saturating_sub(500));
    sched_reg.save(&due_job).await.unwrap();

    let (sub_tx, mut sub_rx) = tokio::sync::mpsc::channel(8);
    let notify = Arc::new(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let join = spawn_scheduler(
        sched_reg.clone(),
        sub_tx,
        Arc::clone(&notify),
        cancel.clone(),
    );
    notify.notify_one();
    let sub = tokio::time::timeout(Duration::from_secs(5), sub_rx.recv())
        .await
        .expect("scheduler fires due job")
        .expect("submission received");
    assert!(sub.session_id.starts_with("cron-"));
    cancel.cancel();
    let _ = join.await;

    let del_out = app
        .registry
        .get("cron.delete")
        .unwrap()
        .execute(json!({ "id": "nightly-check" }), ctx.clone())
        .await
        .unwrap();
    assert!(del_out.text.contains("true"));

    app.shutdown().await;
}

#[tokio::test]
async fn skills_and_signed_wasm_plugins_work_and_tampered_plugins_fail_closed() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let _env = EnvVarGuard::set("VIKRAM_HOME", &home);

    // 1. Skill in .vikram/skills/audit/SKILL.md
    let skill_dir = ws.join(".vikram").join("skills").join("audit");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: audit\ndescription: Security audit checklist\nglobs: [\"**/*.rs\"]\n---\nAlways check SQLite WAL and Ed25519 signatures.\n",
    )
    .unwrap();

    // 2. Two signed Wasm plugins:
    //    - allow-ok: allows PreToolUse (returns 0)
    //    - guard-deny: logs denial reason & denies PreToolUse (returns 1)
    let plugins_dir = ws.join(".vikram").join("plugins");
    let allow_dir = plugins_dir.join("allow-ok");
    let guard_dir = plugins_dir.join("guard-deny");
    let tamper_dir = plugins_dir.join("tampered");
    std::fs::create_dir_all(&allow_dir).unwrap();
    std::fs::create_dir_all(&guard_dir).unwrap();
    std::fs::create_dir_all(&tamper_dir).unwrap();

    let sign_and_write = |plug_dir: &Path, name: &str, hooks: Vec<HookPoint6>, wat: &str| {
        let mut seed = [0u8; 32];
        seed[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        seed[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        let sk = SigningKey::from_bytes(&seed);
        let bytes = wat.as_bytes();
        let mut manifest = PluginManifest {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            hooks,
            hooks_27: Vec::new(),
            fuel_limit: 50_000,
            sha256: sha256_hex(bytes),
            signature_hex: String::new(),
            api_version: 1,
            capabilities: Default::default(),
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &sk, bytes);
        std::fs::write(plug_dir.join("plugin.wat"), bytes).unwrap();
        let pub_hex = format!("{}\n", to_hex(sk.verifying_key().as_bytes()));
        std::fs::write(plug_dir.join("public_key.hex"), &pub_hex).unwrap();
        let pinned = home.join("plugin-keys");
        std::fs::create_dir_all(&pinned).unwrap();
        std::fs::write(pinned.join(format!("{name}.hex")), &pub_hex).unwrap();
        std::fs::write(
            plug_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    };

    sign_and_write(
        &allow_dir,
        "allow-ok",
        vec![HookPoint6::PreRequest],
        "(module (memory (export \"memory\") 1) (func (export \"on_hook\") (param i32) (result i32) i32.const 0))",
    );
    sign_and_write(
        &guard_dir,
        "guard-deny",
        vec![HookPoint6::PreToolUse],
        r#"(module
          (import "vikram" "log" (func $log (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "blocked by e2e guard plugin")
          (func (export "on_hook") (param i32) (result i32)
            i32.const 0
            i32.const 27
            call $log
            i32.const 1)
        )"#,
    );
    sign_and_write(
        &tamper_dir,
        "tampered",
        vec![HookPoint6::PreToolUse],
        "(module (memory (export \"memory\") 1) (func (export \"on_hook\") (param i32) (result i32) i32.const 0))",
    );
    // Tamper plugin.wat after signing.
    std::fs::write(
        tamper_dir.join("plugin.wat"),
        "(module (memory (export \"memory\") 1) (func (export \"on_hook\") (param i32) (result i32) i32.const 1))",
    )
    .unwrap();

    // Scripted turn tries to call time.now -> blocked by guard-deny PreToolUse hook -> finishes cleanly.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::ToolCallComplete(ToolCall {
                id: "call-1".into(),
                name: "time.now".into(),
                arguments: json!({}),
            }),
            ProviderEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("tool was denied as expected".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let app = VikramOsApp::open_with_options(
        &ws,
        &data,
        provider,
        SandboxProfile::Off,
        false,
        TurnPolicyConfig::default(),
        None,
    )
    .await
    .unwrap();

    // Tampered plugin refused fail-closed into warnings; 2 signed plugins loaded.
    assert!(
        app.plugin_warnings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|w| w.contains("tampered")),
        "expected tampered plugin warning, got: {:?}",
        app.plugin_warnings
            .read()
            .unwrap_or_else(|e| e.into_inner())
    );
    assert_eq!(app.plugin_host.catalog().manifests().len(), 2);

    // Skill discovered & readable via skills.list / skills.read.
    assert_eq!(app.skills.len(), 1);
    let ctx = tool_ctx(&app, "ses-ext");
    let list_out = app
        .registry
        .get("skills.list")
        .unwrap()
        .execute(json!({}), ctx.clone())
        .await
        .unwrap();
    assert!(list_out.text.contains("audit"));
    let read_out = app
        .registry
        .get("skills.read")
        .unwrap()
        .execute(json!({ "name": "audit" }), ctx.clone())
        .await
        .unwrap();
    assert!(read_out.text.contains("SQLite WAL and Ed25519 signatures"));

    // Run turn through coordinator and observe ToolCallCompleted { ok: false } from Wasm PreToolUse denial.
    let mut rx = app.bus.subscribe();
    let sub = Submission {
        id: Uuid::new_v4().to_string(),
        session_id: "ses-plugin-turn".to_owned(),
        epoch: 0,
        lease: None,
        op: Op::UserPrompt {
            text: "check time".to_owned(),
            delivery: DeliveryMode::Queue,
        },
    };
    app.coordinator
        .as_ref()
        .expect("coordinator")
        .submit(sub)
        .await
        .unwrap();

    let mut saw_denied = false;
    let mut saw_finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
            && ev.session_id == "ses-plugin-turn"
        {
            match ev.msg {
                EventMsg::ToolCallAborted { reason, .. }
                    if reason.contains("blocked by e2e guard plugin") =>
                {
                    saw_denied = true;
                }
                EventMsg::TurnFinished { outcome, .. } => {
                    assert!(matches!(outcome, TurnOutcome::Completed));
                    saw_finished = true;
                    break;
                }
                _ => {}
            }
        }
    }
    assert!(saw_denied, "expected PreToolUse Wasm guard to deny call");
    assert!(saw_finished);

    app.shutdown().await;
}

#[tokio::test]
async fn reload_plugins_refreshes_tools_services_and_warnings() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let _env = EnvVarGuard::set("VIKRAM_HOME", &home);
    let plugins_dir = ws.join(".vikram").join("plugins");

    let write_plugin = |dir_name: &str, name: &str, seed: u8, registrations: serde_json::Value| {
        let plug_dir = plugins_dir.join(dir_name);
        std::fs::create_dir_all(&plug_dir).unwrap();
        let describe = registrations.to_string();
        let wat = format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 0) "{desc_wat}")
  (func (export "alloc") (param i32) (result i32) i32.const 1024)
  (func (export "describe") (result i64) (i64.const {desc_len}))
  (func (export "invoke") (param i32 i32 i32) (result i64) i64.const 0)
)"#,
            desc_wat = describe.replace('"', "\\\""),
            desc_len = describe.len(),
        );
        let sk = SigningKey::from_bytes(&[seed; 32]);
        let bytes = wat.as_bytes();
        let mut manifest = PluginManifest {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            hooks: Vec::new(),
            hooks_27: Vec::new(),
            fuel_limit: 50_000,
            sha256: String::new(),
            signature_hex: String::new(),
            api_version: 2,
            capabilities: PluginCapabilities {
                tools: true,
                skills: true,
                commands: true,
                agents: true,
                config: true,
                ..Default::default()
            },
            memory_limit_bytes: None,
        };
        sign_manifest(&mut manifest, &sk, bytes);
        std::fs::write(plug_dir.join("plugin.wat"), bytes).unwrap();
        std::fs::write(
            plug_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let pinned = home.join("plugin-keys");
        std::fs::create_dir_all(&pinned).unwrap();
        std::fs::write(
            pinned.join(format!("{name}.hex")),
            format!("{}\n", to_hex(sk.verifying_key().as_bytes())),
        )
        .unwrap();
    };

    write_plugin(
        "first",
        "first",
        41,
        json!({
            "tools": [{
                "name": "echo",
                "description": "first echo",
                "input_schema": {"type": "object"},
                "effect": "pure_read",
                "idempotent": true
            }],
            "skills": [{"name": "first-skill", "description": "first skill"}],
            "commands": [{"name": "first-cmd", "description": "first command"}],
            "agents": [{"name": "first-agent", "description": "first agent"}],
            "config": [{"key": "first-key", "description": "first key", "default": true}]
        }),
    );

    let app = VikramOsApp::open_kernel_only(&ws, &data, SandboxProfile::Off)
        .await
        .expect("app opens");
    assert!(
        app.plugin_warnings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    assert!(app.registry.get("plugin.first.echo").is_some());
    {
        let services = app
            .plugin_services
            .read()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(services.skills.len(), 1);
        assert_eq!(services.skills[0].name, "first-skill");
        assert_eq!(services.commands.len(), 1);
        assert_eq!(services.commands[0].name, "first-cmd");
        assert_eq!(services.agents.len(), 1);
        assert_eq!(services.agents[0].name, "first-agent");
        assert_eq!(services.config.len(), 1);
        assert_eq!(services.config[0].key, "first-key");
    }

    std::fs::remove_dir_all(plugins_dir.join("first")).unwrap();
    let broken = plugins_dir.join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("manifest.json"), "{not valid json").unwrap();
    let report = app.reload_plugins();
    assert!(report.loaded.is_empty(), "loaded: {:?}", report.loaded);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("broken") && w.contains("invalid manifest JSON")),
        "warnings: {:?}",
        report.warnings
    );
    let warnings = app
        .plugin_warnings
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(warnings, report.warnings);
    assert!(app.registry.get("plugin.first.echo").is_none());
    assert_eq!(app.plugin_host.catalog().manifests().len(), 0);
    {
        let services = app
            .plugin_services
            .read()
            .unwrap_or_else(|e| e.into_inner());
        assert!(services.skills.is_empty());
        assert!(services.commands.is_empty());
        assert!(services.agents.is_empty());
        assert!(services.config.is_empty());
    }

    std::fs::remove_dir_all(&broken).unwrap();
    write_plugin(
        "second",
        "second",
        42,
        json!({
            "tools": [{
                "name": "run",
                "description": "second run",
                "input_schema": {"type": "object"},
                "effect": "pure_read",
                "idempotent": true
            }],
            "skills": [{"name": "second-skill", "description": "second skill"}],
            "commands": [{"name": "second-cmd", "description": "second command"}],
            "agents": [{"name": "second-agent", "description": "second agent"}],
            "config": [{"key": "second-key", "description": "second key", "default": false}]
        }),
    );
    let report = app.reload_plugins();
    assert_eq!(report.loaded, vec!["second".to_owned()]);
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );
    assert!(
        app.plugin_warnings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    assert!(app.registry.get("plugin.first.echo").is_none());
    assert!(app.registry.get("plugin.second.run").is_some());
    assert_eq!(app.plugin_host.catalog().manifests().len(), 1);
    {
        let services = app
            .plugin_services
            .read()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(services.skills.len(), 1);
        assert_eq!(services.skills[0].name, "second-skill");
        assert_eq!(services.commands.len(), 1);
        assert_eq!(services.commands[0].name, "second-cmd");
        assert_eq!(services.agents.len(), 1);
        assert_eq!(services.agents[0].name, "second-agent");
        assert_eq!(services.config.len(), 1);
        assert_eq!(services.config[0].key, "second-key");
    }

    app.shutdown().await;
}

#[tokio::test]
async fn mcp_stdio_and_http_servers_work_end_to_end() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    let home = dir.path().join("home");
    std::fs::create_dir_all(ws.join(".vikram")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let _env = EnvVarGuard::set("VIKRAM_HOME", &home);
    let canonical_ws = std::fs::canonicalize(&ws).unwrap();
    let trust_key: String = canonical_ws
        .to_string_lossy()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let trust_dir = home.join("mcp-trusted-workspaces");
    std::fs::create_dir_all(&trust_dir).unwrap();
    std::fs::write(
        trust_dir.join(trust_key),
        b"trusted
",
    )
    .unwrap();

    // Real Python3 JSON-RPC 2.0 Stdio MCP server requiring `notifications/initialized`
    // and emitting server `notifications/message` lines on stdout before responses.
    let py_script = ws.join("py_mcp.py");
    std::fs::write(
        &py_script,
        r#"import sys, json

initialized = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "notifications/initialized":
        initialized = True
        continue
    if method == "initialize":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "pydemo", "version": "1.0"}
            }
        }), flush=True)
        continue
    if not initialized:
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": msg_id,
            "error": {"code": -32002, "message": "not initialized"}
        }), flush=True)
        continue
    # Emit notification before actual reply to verify notification skipping.
    print(json.dumps({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {"level": "info", "data": f"handling {method}"}
    }), flush=True)
    if method == "tools/list":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "add",
                    "description": "Add two integers",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}},
                        "required": ["a", "b"]
                    }
                }]
            }
        }), flush=True)
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        total = int(args.get("a", 0)) + int(args.get("b", 0))
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": f"sum={total}"}],
                "isError": False
            }
        }), flush=True)
"#,
    )
    .unwrap();

    std::fs::write(
        ws.join(".vikram").join("mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "pydemo": {
                    "command": "python3",
                    "args": [py_script.to_string_lossy()]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let app = VikramOsApp::open(&ws, &data, provider, SandboxProfile::Off)
        .await
        .unwrap();

    assert_eq!(app.mcp.statuses.len(), 1);
    assert_eq!(app.mcp.statuses[0].name, "pydemo");
    assert_eq!(app.mcp.statuses[0].tool_count, 1);
    assert!(
        app.mcp.statuses[0].error.is_none(),
        "{:?}",
        app.mcp.statuses
    );

    // The MCP tool is directly exposed and tools.search returns its schema.
    assert!(
        app.registry
            .active_tool_specs()
            .iter()
            .any(|s| s.name == "mcp.pydemo.add"),
        "registered MCP tool must be exposed directly"
    );
    let ctx = tool_ctx(&app, "ses-mcp");
    let search_out = app
        .registry
        .get("tools.search")
        .unwrap()
        .execute(json!({ "query": "pydemo" }), ctx.clone())
        .await
        .unwrap();
    assert!(search_out.text.contains("mcp.pydemo.add"));

    let call_out = app
        .registry
        .get("mcp.pydemo.add")
        .unwrap()
        .execute(json!({ "a": 19, "b": 23 }), ctx.clone())
        .await
        .unwrap();
    assert_eq!(call_out.text, "sum=42");

    // HTTP MCP test against a real bound `GatewayServer`.
    let gw_state = app.gateway_state.clone().with_auth(GatewayAuth {
        bearer_token: None,
        allow_unauthenticated_loopback: true,
    });
    let gw = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), gw_state)
        .await
        .unwrap();
    let gw_url = format!("http://{}/mcp", gw.local_addr());

    let http_registry = ToolRegistry::with_builtins();
    let mgr = McpClientManager::connect_configs(
        vec![McpServerConfig {
            name: "gw".to_owned(),
            transport: McpServerTransport::Http {
                url: gw_url,
                headers: Default::default(),
            },
            timeouts: McpTimeouts::default(),
            protocol: McpProtocol::Auto,
        }],
        &http_registry,
        SandboxProfile::Off,
        std::path::Path::new("."),
    )
    .await;
    assert_eq!(mgr.statuses.len(), 1);
    assert!(mgr.statuses[0].tool_count >= 1);
    assert!(mgr.statuses[0].error.is_none(), "{:?}", mgr.statuses);

    let gw_time = http_registry
        .get("mcp.gw.time.now")
        .expect("gateway exposes time.now over /mcp");
    let time_out = gw_time.execute(json!({}), ctx.clone()).await.unwrap();
    assert!(time_out.text.contains("utc_date"));

    mgr.shutdown().await;
    gw.shutdown().await;
    app.shutdown().await;
}

#[tokio::test]
async fn bots_subagents_and_hives_tools_work_end_to_end() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();

    // Two scripted responses: one for bot.run, one for subagent.spawn.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("reviewer bot report: ok".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
        ScriptedResponse::events(vec![
            ProviderEvent::TextDelta("ephemeral subagent finished".into()),
            ProviderEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage::default(),
            },
        ]),
    ]));

    let app = VikramOsApp::open(&ws, &data, provider, SandboxProfile::Off)
        .await
        .unwrap();

    // Persist a specialist Bot and a Hive.
    app.bots
        .save_bot(&BotDefinition {
            id: "bot-rev".to_owned(),
            name: "reviewer".to_owned(),
            role: "reviewer".to_owned(),
            soul_prompt: "Audit carefully.".to_owned(),
            preferred_model: None,
            allowed_tools: None,
            writable_roots: vec![ws.clone()],
            allow_network: false,
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    app.hives
        .save_hive(&HiveDefinition {
            id: "hive-alpha".to_owned(),
            name: "alpha".to_owned(),
            description: "Coordination hive".to_owned(),
            members: vec![HiveMember {
                id: "m1".to_owned(),
                role: "reviewer".to_owned(),
                kind: HiveMemberKind::Bot {
                    bot_name: "reviewer".to_owned(),
                },
            }],
            created_ms: now_ms(),
        })
        .await
        .unwrap();

    let ctx = tool_ctx(&app, "ses-hive");

    // bot.list & bot.run
    let list_out = app
        .registry
        .get("bot.list")
        .unwrap()
        .execute(json!({}), ctx.clone())
        .await
        .unwrap();
    assert!(list_out.text.contains("reviewer"));

    let bot_out = app
        .registry
        .get("bot.run")
        .unwrap()
        .execute(
            json!({ "bot_name": "reviewer", "objective": "check repo" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(bot_out.text.contains("reviewer bot report: ok"));

    // subagent.spawn
    let sub_out = app
        .registry
        .get("subagent.spawn")
        .unwrap()
        .execute(
            json!({ "name": "worker-1", "objective": "inspect module" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(sub_out.text.contains("ephemeral subagent finished"));

    // hive.message (post & read) + hive.status
    app.registry
        .get("hive.message")
        .unwrap()
        .execute(
            json!({
                "action": "post",
                "hive_id": "hive-alpha",
                "from_member": "m1",
                "body": "ready for integration"
            }),
            ctx.clone(),
        )
        .await
        .unwrap();

    let msg_read = app
        .registry
        .get("hive.message")
        .unwrap()
        .execute(
            json!({ "action": "read", "hive_id": "hive-alpha" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(msg_read.text.contains("ready for integration"));

    let status_out = app
        .registry
        .get("hive.status")
        .unwrap()
        .execute(json!({ "hive_id": "hive-alpha" }), ctx.clone())
        .await
        .unwrap();
    assert!(status_out.text.contains("hive-alpha"));

    app.shutdown().await;
}

#[tokio::test]
async fn skill_compile_is_provider_gated() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    let kernel_data = dir.path().join("kernel-data");
    std::fs::create_dir_all(&ws).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let app = VikramOsApp::open(&ws, &data, provider, SandboxProfile::Off)
        .await
        .expect("app opens");
    assert!(app.registry.get("skill.compile").is_some());
    assert!(app.registry.get("skills.list").is_some());
    app.shutdown().await;

    let kernel_only = VikramOsApp::open_kernel_only(&ws, &kernel_data, SandboxProfile::Off)
        .await
        .expect("kernel-only app opens");
    assert!(kernel_only.registry.get("skill.compile").is_none());
    assert!(kernel_only.registry.get("skills.list").is_none());
    kernel_only.shutdown().await;
}
