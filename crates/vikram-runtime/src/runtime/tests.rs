use super::*;
use crate::config::Config;
use vikram_contracts::{Block, Role, SideEffect, Trust};

/// `VIKRAM_HOME` and the security switches are process-global, so a test that points the home at
/// a temporary directory holds the shared guard for its whole body.
fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
    let guard = crate::config::lock_security_env();
    unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
    guard
}

fn config_for(dir: &std::path::Path) -> Config {
    Config {
        model: "test-model".into(),
        workspace_root: Some(dir.to_path_buf()),
        ..Config::default()
    }
}

/// The opt-in posture where every typed command goes to the human. The approval tests are
/// about the prompt and about what a saved answer does to the next one, so they have to ask
/// for it; the default posture runs ordinary commands and is covered separately.
fn config_that_asks_for_every_command(dir: &std::path::Path) -> Config {
    Config {
        security: crate::config::SecurityConfig {
            ask_for_every_command: true,
            ..Default::default()
        },
        ..config_for(dir)
    }
}

#[tokio::test]
async fn a_selected_project_moves_the_tool_root_and_the_policy_floor() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let boot = dir.path().join("boot");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&boot).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let runtime = Runtime::start(config_for(&boot)).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("project".into())).unwrap();
    let inner = &handle.inner;

    // A fresh session works where it was opened.
    let boot_root = std::fs::canonicalize(&boot).unwrap();
    assert_eq!(inner.session_root(&session), boot_root);
    assert_eq!(inner.tool_context_for(&session).workspace_root, boot_root);

    // Binding a project moves the session, its tool context and its policy floor together.
    inner.workspace.select_project(&session, &project).unwrap();
    inner.sync_session_root(&session);
    let project_root = std::fs::canonicalize(&project).unwrap();
    assert_eq!(inner.session_root(&session), project_root);
    assert_eq!(
        inner.tool_context_for(&session).workspace_root,
        project_root
    );
    assert_eq!(inner.session(&session).unwrap().cwd(), project_root);

    let request = PermissionRequest::new(
        ActionKind::Write,
        "fs.write",
        project_root.join("notes.md").to_string_lossy(),
        SideEffect::LocalMutation,
        Trust::Model,
    );
    // Judged against the boot directory the write is an escape; judged against the project
    // the session was moved to, it is the ordinary workspace write it looks like.
    assert!(matches!(
        inner.judge(&request),
        Decision::Deny { reason } if reason.contains("outside")
    ));
    assert!(
        inner
            .judge_scoped_at_root(&request, &CapabilityScope::unrestricted(), 0, &project_root,)
            .is_allowed(),
        "the selected project's own tree must be writable"
    );
}

/// The session-root memo serves the resolved root on every call until
/// `sync_session_root` — the turn-start refresh the turn loop runs before its first
/// provider step — drops it, so a `project select` becomes visible there and not
/// mid-turn. Disconnecting re-resolves the same way through the sync.
#[tokio::test]
async fn session_root_is_memoized_until_sync_session_root_refreshes_it() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let boot = dir.path().join("boot");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&boot).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let runtime = Runtime::start(config_for(&boot)).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("project".into())).unwrap();
    let inner = &handle.inner;

    // The first resolution populates the memo.
    let boot_root = std::fs::canonicalize(&boot).unwrap();
    assert_eq!(inner.session_root(&session), boot_root);

    // Binding a project in the store does not move the memoized root on its own...
    inner.workspace.select_project(&session, &project).unwrap();
    assert_eq!(
        inner.session_root(&session),
        boot_root,
        "the memoized root stands until the sync refreshes it"
    );

    // ...but the sync (run at every turn start) re-resolves it.
    inner.sync_session_root(&session);
    let project_root = std::fs::canonicalize(&project).unwrap();
    assert_eq!(inner.session_root(&session), project_root);

    // Disconnecting takes the same path back: memoized until synced, then the session's
    // own workspace.
    inner.workspace.disconnect_project(&session).unwrap();
    assert_eq!(inner.session_root(&session), project_root);
    inner.sync_session_root(&session);
    let workspace = inner
        .workspace
        .session_workspace(&session)
        .expect("disconnect restores the session workspace");
    assert_eq!(
        inner.session_root(&session),
        std::fs::canonicalize(&workspace).unwrap()
    );
}

#[tokio::test]
async fn startup_creates_a_session_and_reports_real_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = config_for(dir.path());
    let runtime = Runtime::start(config).await.unwrap();
    let snapshot = runtime.handle().snapshot();
    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.bots.len(), 0);
    assert_eq!(snapshot.metrics.bots_active, 0);
    assert_eq!(snapshot.metrics.background_tasks, 0);
    assert!(snapshot.metrics.model.is_some());
}

#[tokio::test]
async fn queueing_on_an_idle_session_starts_the_turn_instead_of_stranding_it() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();

    handle
        .queue(&id, "hello".into())
        .expect("the text is accepted");

    assert_eq!(
        handle.snapshot().sessions[0].queued,
        0,
        "a queue nothing drains must never be where an idle session's message ends up"
    );
}

/// `/queue` → edit on a waiting steer must rewrite it. Routing the edit through `steer()`
/// appended `\n` + the new text to the old instruction, so the operator's correction ran
/// as two concatenated instructions instead of the one they typed.
#[tokio::test]
async fn editing_a_pending_steer_replaces_it_instead_of_appending() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();

    let session = handle.inner.session(&id).expect("the session exists");
    session.steer("first instruction".into());

    handle
        .pending_update(&id, "steer", "second instruction".into())
        .expect("the steer target exists");

    assert_eq!(
        session.pending_steer().as_deref(),
        Some("second instruction"),
        "an edit rewrites the pending steer; it does not append to it"
    );
}

#[tokio::test]
async fn an_endpoint_switch_is_saved_and_keeps_the_model_that_was_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    handle
        .set_provider(
            "https://openrouter.ai/api/v1".into(),
            "VIKRAM_TEST_OPENROUTER_KEY".into(),
            "openai".into(),
        )
        .expect("a new endpoint is a config edit, not a refusal");

    let saved = Config::load().unwrap();
    assert_eq!(saved.base_url, "https://openrouter.ai/api/v1");
    assert_eq!(saved.api_key_env, "VIKRAM_TEST_OPENROUTER_KEY");
    assert_eq!(
        handle.config().model,
        "test-model",
        "changing where the requests go must not change which model they name"
    );
    assert!(
        handle.config().api_key().is_none(),
        "the switch is kept even when the new variable holds no key yet"
    );
}

#[tokio::test]
async fn an_empty_endpoint_is_refused_rather_than_written() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let before = handle.config().base_url;

    assert!(
        handle
            .set_provider("   ".into(), "SOME_KEY".into(), "openai".into())
            .is_err()
    );
    assert_eq!(handle.config().base_url, before);
}

#[tokio::test]
async fn a_session_start_names_the_next_scheduled_job() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let mut events = handle.events();

    let next = now_ms() + 3 * 60 * 60 * 1000;
    let conn = rusqlite::Connection::open(crate::config::database_path()).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS daemon_jobs (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, schedule TEXT NOT NULL,
                 enabled INTEGER NOT NULL, next_run_ms INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO daemon_jobs (id, name, schedule, enabled, next_run_ms)
                 VALUES ('job-1', 'nightly-learning', 'every 24h', 1, ?1)",
        [next as i64],
    )
    .unwrap();
    drop(conn);

    handle.create_session(Some("Lookahead".into())).unwrap();
    let mut said = String::new();
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Notice { text, .. } = event {
            said.push_str(&text);
        }
    }
    assert!(
        said.contains("nightly-learning"),
        "the job is named: {said}"
    );
    assert!(
        said.contains("hour"),
        "and its distance is in words: {said}"
    );
}

#[tokio::test]
async fn a_session_start_names_the_likely_next_step() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    fn completed_turn(
        category: &str,
        tools: &[&str],
        timestamp_ms: u64,
    ) -> vikram_evolution::Experience {
        vikram_evolution::Experience {
            id: String::new(),
            timestamp_ms,
            agent_id: "main".to_owned(),
            project_id: Some("project-1".to_owned()),
            task_category: category.to_owned(),
            user_request: format!("{category} turn"),
            outcome: vikram_evolution::ExperienceOutcome::Success,
            tools_used: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            errors: Vec::new(),
            corrections: Vec::new(),
            feedback: None,
            reusable: true,
            sensitivity: vikram_evolution::Sensitivity::Private,
            metadata: serde_json::json!({}),
        }
    }

    {
        let engine = handle.evolution();
        let base = now_ms();
        for index in 0..3u64 {
            engine
                .experience
                .record(completed_turn("edit", &["edit"], base + index * 10))
                .expect("experience records");
            engine
                .experience
                .record(completed_turn("test", &["verify"], base + index * 10 + 1))
                .expect("experience records");
        }
        engine
            .experience
            .record(completed_turn("edit", &["edit"], base + 100))
            .expect("experience records");
    }

    let mut events = handle.events();
    handle.create_session(Some("Lookahead".into())).unwrap();
    let mut said = String::new();
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Notice { text, .. } = event {
            said.push_str(&text);
        }
    }
    assert!(said.contains("likely next step"), "{said}");
    assert!(said.contains("`verify`"), "the tool is named: {said}");
    assert!(
        said.contains("3 of the last 3"),
        "the occasions behind it are counted: {said}"
    );
}

#[tokio::test]
async fn a_new_session_does_not_quote_unfinished_work_from_last_time() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    handle
        .evolution()
        .experience
        .record(vikram_evolution::Experience {
            id: "exp-unfinished".to_owned(),
            timestamp_ms: now_ms(),
            agent_id: "main".to_owned(),
            project_id: Some("project-1".to_owned()),
            task_category: "shell".to_owned(),
            user_request: "In ONE assistant message, make exactly two independent calls".to_owned(),
            outcome: vikram_evolution::ExperienceOutcome::Failure,
            tools_used: vec!["shell.run".to_owned()],
            errors: vec!["the command failed".to_owned()],
            corrections: Vec::new(),
            feedback: None,
            reusable: false,
            sensitivity: vikram_evolution::Sensitivity::Private,
            metadata: serde_json::json!({}),
        })
        .expect("experience records");

    let mut events = handle.events();
    handle.create_session(Some("Fresh".into())).unwrap();
    let mut said = String::new();
    while let Ok(event) = events.try_recv() {
        if let RuntimeEvent::Notice { text, .. } = event {
            said.push_str(&text);
        }
    }
    assert!(
        !said.contains("last time:"),
        "a fresh session must not open on a quoted old request: {said}"
    );
    assert!(
        !said.contains("In ONE assistant message"),
        "no old request text belongs in a new session's notices: {said}"
    );
}

#[tokio::test]
async fn a_session_can_be_created_renamed_and_closed() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(Some("Research".into())).unwrap();
    handle.rename_session(&id, "Research 2".into()).unwrap();
    assert!(
        handle
            .snapshot()
            .sessions
            .iter()
            .any(|s| s.title == "Research 2")
    );
    handle.close_session(&id).unwrap();
    assert!(!handle.snapshot().sessions.iter().any(|s| s.id == id));
}

/// A memory provider that only counts the lifecycle events the runtime fans out, so a test can
/// prove the seam is live without depending on what any real backend does with them.
struct RecordingMemoryProvider {
    session_ends: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    memory_writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::MemoryProvider for RecordingMemoryProvider {
    fn name(&self) -> &str {
        "recorder"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn initialize(&self, _session_id: &str) {}
    fn on_session_end(&self, _messages: Vec<serde_json::Value>) {
        self.session_ends
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn on_memory_write(&self, _action: &str, _target: &str, _content: &str) {
        self.memory_writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tokio::test]
async fn boot_builds_the_memory_provider_the_config_names() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    assert!(
        handle.memory_providers().get_provider("builtin").is_some(),
        "the default config must boot the builtin memory provider"
    );
}

#[tokio::test]
async fn an_unknown_memory_provider_fails_boot_instead_of_falling_back() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = Config {
        memory_provider: "bogus".into(),
        ..config_for(dir.path())
    };
    let err = Runtime::start(config)
        .await
        .err()
        .expect("an unknown memory provider must fail boot");
    assert!(
        err.to_string().contains("unknown memory provider"),
        "unexpected boot error: {err}"
    );
}

#[tokio::test]
async fn session_close_and_memory_writes_reach_registered_providers() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session_ends = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let memory_writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    handle
        .memory_providers()
        .add_external(Box::new(RecordingMemoryProvider {
            session_ends: std::sync::Arc::clone(&session_ends),
            memory_writes: std::sync::Arc::clone(&memory_writes),
        }))
        .expect("no external memory provider is registered yet");

    let id = handle.snapshot().sessions[0].id.clone();
    handle.close_session(&id).unwrap();
    assert_eq!(
        session_ends.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "closing a session must notify memory providers once"
    );

    handle.memory_save("k", "v", "global").unwrap();
    handle.memory_delete("k", "global").unwrap();
    assert_eq!(
        memory_writes.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a save and a successful delete are the two memory writes"
    );
}

/// An external memory provider that proves the whole extension point end to end: it is
/// warmed at turn start, answers the recall stage under its own label, and serves the one
/// tool it declares.
struct ExtMemoryProvider {
    queued: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    prefetched: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tool_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::MemoryProvider for ExtMemoryProvider {
    fn name(&self) -> &str {
        "extmem"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn initialize(&self, _session_id: &str) {}
    fn prefetch(&self, _query: &str, _session_id: &str) -> String {
        self.prefetched
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        "extmem recall: the deployment runbook lives in the external store".to_owned()
    }
    fn queue_prefetch(&self, _query: &str, _session_id: &str) {
        self.queued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn get_tool_schemas(&self) -> Vec<serde_json::Value> {
        vec![serde_json::json!({
            "name": "extmem_search",
            "description": "Search the external memory store.",
            "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}
        })]
    }
    fn handle_tool_call(&self, tool_name: &str, _args: &serde_json::Value) -> String {
        self.tool_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        serde_json::json!({"ok": true, "tool": tool_name}).to_string()
    }
}

fn ext_memory_provider() -> (
    ExtMemoryProvider,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let queued = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prefetched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tool_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    (
        ExtMemoryProvider {
            queued: std::sync::Arc::clone(&queued),
            prefetched: std::sync::Arc::clone(&prefetched),
            tool_calls: std::sync::Arc::clone(&tool_calls),
        },
        queued,
        prefetched,
        tool_calls,
    )
}

#[tokio::test]
async fn turn_start_warms_external_memory_providers() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let (provider, queued, ..) = ext_memory_provider();
    handle
        .memory_providers()
        .add_external(Box::new(provider))
        .expect("no external memory provider is registered yet");

    let id = handle.snapshot().sessions[0].id.clone();
    handle.submit(&id, "how do I deploy".into()).unwrap();
    settle(&handle, &id, 1).await;

    assert!(
        queued.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the turn must queue a prefetch for the external provider"
    );
}

#[tokio::test]
async fn external_provider_prefetch_merges_into_recall_under_its_own_label() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (provider, ..) = ext_memory_provider();
    handle
        .memory_providers()
        .add_external(Box::new(provider))
        .expect("no external memory provider is registered yet");
    let (_id, session) = seeded_session(&handle, "how do I deploy the service");

    let (block, injected) = handle
        .inner
        .retrieved_memory_detailed(&session)
        .expect("the external provider's recall produces a memory block");
    assert!(block.contains("External memory provider recall"), "{block}");
    assert!(block.contains("deployment runbook"), "{block}");
    assert!(
        injected.iter().any(|label| label == "provider:external"),
        "{injected:?}"
    );
}

#[tokio::test]
async fn a_provider_tool_call_routes_back_through_the_manager() {
    use crate::tools::Tool as _;

    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (provider, .., tool_calls) = ext_memory_provider();
    handle
        .memory_providers()
        .add_external(Box::new(provider))
        .expect("no external memory provider is registered yet");

    // `add_external` after boot registers the provider but not its tools (the schemas are
    // only collected at boot), so the dispatcher is registered here the way boot does it.
    let schema = handle
        .memory_providers()
        .tool_schemas()
        .into_iter()
        .next()
        .expect("the provider declared a tool");
    let provider_name = handle
        .memory_providers()
        .provider_for_tool("extmem_search")
        .expect("the manager knows which provider owns the tool");
    let tool = crate::tools::MemoryProviderTool::from_schema(&schema, &provider_name)
        .expect("a usable schema");
    assert_eq!(tool.spec().name, "extmem_search");
    handle.inner.tools.register(Box::new(tool));

    let ctx = ToolContext {
        runtime: Some(Arc::clone(&handle.inner)),
        ..Default::default()
    };
    let registered = handle
        .inner
        .tools
        .get("extmem_search")
        .expect("the dispatcher is registered");
    let out = registered
        .run(&serde_json::json!({"q": "deploy"}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("extmem_search"), "{}", out.content);
    assert_eq!(tool_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn history_keeps_the_messages_a_fold_removed_from_the_model_window() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(Some("History".into())).unwrap();
    let journal = handle.inner.store.journal();
    journal
        .append(
            &vikram_contracts::NewRecord::new(
                id.clone(),
                RecordKind::Message,
                serde_json::json!({"message": Message::user("first question")}),
            )
            .at(1_000),
        )
        .unwrap();
    journal
        .append(
            &vikram_contracts::NewRecord::new(
                id.clone(),
                RecordKind::Message,
                serde_json::json!({"message": Message::text(
                    vikram_contracts::Role::Assistant,
                    "first answer",
                    vikram_contracts::Trust::Model
                )}),
            )
            .at(1_001),
        )
        .unwrap();
    journal
        .append(
            &vikram_contracts::NewRecord::new(
                id.clone(),
                RecordKind::Compaction,
                serde_json::json!({
                    "summary": Message::system(
                        "[VIKRAM context summary] 2 earlier messages folded; the 0 most \
                         recent are verbatim below. Originals are durable in the journal \
                         through seq 2 and can be re-read."
                    ),
                    "through_seq": 2,
                    "folded_messages": 2,
                }),
            )
            .at(1_002),
        )
        .unwrap();

    let history = handle.history(&id).unwrap();
    let text = history
        .iter()
        .map(Message::text_body)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("first question"), "{text}");
    assert!(text.contains("first answer"), "{text}");
    assert!(
        !text.contains("context summary"),
        "history is the conversation, not the model's checkpoint: {text}"
    );
}

#[tokio::test]
async fn a_closed_tab_keeps_its_transcript_and_reopens_from_the_catalogue() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let id = handle.create_session(Some("Closed work".into())).unwrap();

    handle.close_session(&id).unwrap();

    // The tab is gone, the conversation is not.
    assert!(!handle.snapshot().sessions.iter().any(|s| s.id == id));
    let closed = handle
        .session_catalogue()
        .into_iter()
        .find(|entry| entry.id == id)
        .expect("a closed session stays in the catalogue");
    assert!(!closed.open, "a closed session must not claim to be open");

    handle.open_session(&id).unwrap();
    let reopened = handle
        .session_catalogue()
        .into_iter()
        .find(|entry| entry.id == id)
        .expect("the reopened session is catalogued");
    assert!(reopened.open, "the reopened session must be open");
    assert!(handle.snapshot().sessions.iter().any(|s| s.id == id));

    handle.delete_session(&id).unwrap();
    assert!(
        !handle
            .session_catalogue()
            .iter()
            .any(|entry| entry.id == id),
        "delete is the one path that removes the record"
    );
}

#[tokio::test]
async fn submitting_without_a_provider_fails_visibly_instead_of_faking_output() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = Config {
        model: String::new(),
        workspace_root: Some(dir.path().to_path_buf()),
        ..Config::default()
    };
    let runtime = Runtime::start(config).await.unwrap();
    let handle = runtime.handle();
    let mut events = handle.events();
    let id = handle.snapshot().sessions[0].id.clone();
    handle.submit(&id, "hello".into()).unwrap();
    let mut saw_error = false;
    for _ in 0..20 {
        match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
            Ok(Ok(RuntimeEvent::Error { text })) => {
                assert!(text.contains("model"));
                saw_error = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(saw_error, "unconfigured provider must surface an error");
}

#[tokio::test]
async fn a_pending_question_is_answered_once_through_the_handle() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let mut events = handle.events();

    // What the turn loop does before it blocks: register, then wait.
    let receiver = handle.inner.open_question("ask-test-1");
    handle
        .answer_question("ask-test-1", "the answer".into())
        .unwrap();
    assert_eq!(receiver.await.unwrap(), "the answer");
    // The sender is consumed, so a second answer is refused instead of silently dropped.
    assert!(
        handle
            .answer_question("ask-test-1", "again".into())
            .is_err()
    );

    let mut resolved = false;
    for _ in 0..20 {
        match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
            Ok(Ok(RuntimeEvent::UserAnswerResolved { request_id, answer })) => {
                assert_eq!(request_id, "ask-test-1");
                assert_eq!(answer, "the answer");
                resolved = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(resolved, "the answer must be published as an event");
}

#[tokio::test]
async fn a_posture_changes_what_a_prompt_becomes_and_never_what_a_refusal_is() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("posture".into())).unwrap();
    let inner = &handle.inner;
    let request = |action: ActionKind, resource: &str, effect: SideEffect| {
        PermissionRequest::new(action, "shell.run", resource, effect, Trust::Model)
    };

    assert_eq!(
        handle.mode(),
        PermissionMode::AcceptEdits,
        "the default auto-approves workspace writes"
    );
    // `git push` is on the command denylist, so it is a structural prompt: it carries no
    // amendment, and no posture — bypass included — answers it on the operator's behalf.
    let command = request(
        ActionKind::Execute,
        "git push origin main",
        SideEffect::ExternalChange,
    );
    assert!(
        matches!(inner.judge(&command), Decision::RequireApproval { .. }),
        "ask leaves the prompt alone"
    );

    // bypass stops prompting; it does not reach past a refusal.
    handle.set_mode(&session, PermissionMode::Bypass).unwrap();
    assert!(
        matches!(
            inner.judge(&command),
            Decision::RequireApproval {
                amendment: None,
                ..
            }
        ),
        "bypass cannot answer a structural prompt"
    );
    // A prompt an approval could have turned into a saved rule is the kind bypass ends.
    let upload = PermissionRequest::new(
        ActionKind::Network,
        "web.upload",
        "https://example.com/release",
        SideEffect::ExternalChange,
        Trust::Model,
    );
    assert!(
        inner.judge(&upload).is_allowed(),
        "bypass stops the prompts it is allowed to answer"
    );
    let outside = request(
        ActionKind::Write,
        "/home/someone/.ssh/authorized_keys",
        SideEffect::LocalMutation,
    );
    assert!(
        matches!(inner.judge(&outside), Decision::Deny { .. }),
        "a bypass posture is still not a floor override"
    );
    let self_grant = request(ActionKind::Admin, "grant.scope", SideEffect::ExternalChange);
    assert!(
        matches!(inner.judge(&self_grant), Decision::Deny { .. }),
        "model output cannot grant itself authority, in any posture"
    );

    // plan refuses mutations the rules would have allowed.
    handle.set_mode(&session, PermissionMode::Plan).unwrap();
    let inside_write = request(
        ActionKind::Write,
        &format!("{}/notes.md", dir.path().display()),
        SideEffect::LocalMutation,
    );
    assert!(
        matches!(inner.judge(&inside_write), Decision::Deny { reason } if reason.contains("read-only")),
        "plan is enforcement, not a preference"
    );

    // unattended refuses a prompt without ever emitting it.
    handle
        .set_mode(&session, PermissionMode::Unattended)
        .unwrap();
    assert!(
        matches!(inner.judge(&command), Decision::Deny { reason } if reason.contains("do not retry")),
        "a headless posture answers its own prompts with no"
    );
}

#[tokio::test]
async fn a_default_install_can_build_and_test_but_not_erase_the_machine() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("posture".into())).unwrap();
    let inner = &handle.inner;
    let command = |resource: &str| {
        PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        )
    };

    assert_eq!(
        handle.mode(),
        PermissionMode::AcceptEdits,
        "the default auto-approves workspace writes"
    );
    for verb in ["cargo test -p vikram-policy", "cargo build", "git status"] {
        assert!(
            matches!(inner.judge(&command(verb)), Decision::Allow),
            "`{verb}` must run on a fresh install"
        );
    }
    for (verb, remedy) in [
        ("rm -rf /", "delete inside the workspace instead"),
        ("rm -rf ~", "delete inside the workspace instead"),
        ("git push origin main", "set `security.allow_push`"),
    ] {
        match inner.judge(&command(verb)) {
            Decision::RequireApproval { reason, .. } => {
                assert!(
                    reason.contains("denylist"),
                    "`{verb}` must name the rule: {reason}"
                );
                assert!(
                    reason.contains(remedy),
                    "`{verb}` must name the way out: {reason}"
                );
            }
            other => panic!("`{verb}` must ask, got {other:?}"),
        }
    }

    // The same commands headless: the workspace ones run, the denylisted ones are refused
    // with the reason instead of silently vanishing.
    handle
        .set_mode(&session, PermissionMode::Unattended)
        .unwrap();
    assert!(
        matches!(inner.judge(&command("cargo test")), Decision::Allow),
        "a headless run must be able to run the tests it was asked to fix"
    );
    match inner.judge(&command("rm -rf /")) {
        Decision::Deny { reason } => {
            assert!(reason.contains("destructive-delete"), "{reason}")
        }
        other => panic!("a denylisted delete must stay denied headless, got {other:?}"),
    }
    match inner.judge(&command("git push origin main")) {
        Decision::Deny { reason } => {
            assert!(reason.contains("network-write"), "{reason}");
            assert!(reason.contains("security.allow_push"), "{reason}");
        }
        other => panic!("a push must stay denied headless, got {other:?}"),
    }
}

#[tokio::test]
async fn allow_push_opens_the_one_hatch_the_denylist_names() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = Config {
        security: crate::config::SecurityConfig {
            allow_push: true,
            ..Default::default()
        },
        ..config_for(dir.path())
    };
    let runtime = Runtime::start(config).await.unwrap();
    let inner = &runtime.handle().inner;
    let push = PermissionRequest::new(
        ActionKind::Execute,
        "shell.run",
        "git push origin main",
        SideEffect::ExternalChange,
        Trust::Model,
    );
    assert!(
        inner.judge(&push).is_allowed(),
        "security.allow_push must actually allow the push"
    );
    // It opens `git push`, not the rest of the denylist.
    let erase = PermissionRequest::new(
        ActionKind::Execute,
        "shell.run",
        "rm -rf /",
        SideEffect::LocalMutation,
        Trust::Model,
    );
    assert!(matches!(
        inner.judge(&erase),
        Decision::RequireApproval { .. }
    ));
}

#[tokio::test]
async fn ask_for_every_command_restores_the_pre_fix_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = Config {
        security: crate::config::SecurityConfig {
            ask_for_every_command: true,
            ..Default::default()
        },
        ..config_for(dir.path())
    };
    let runtime = Runtime::start(config).await.unwrap();
    let inner = &runtime.handle().inner;
    let test = PermissionRequest::new(
        ActionKind::Execute,
        "shell.run",
        "cargo test",
        SideEffect::LocalMutation,
        Trust::Model,
    );
    match inner.judge(&test) {
        Decision::RequireApproval { reason, .. } => {
            assert!(reason.contains("ask_for_every_command"), "{reason}")
        }
        other => panic!("the flag must restore the old prompt, got {other:?}"),
    }
}

#[tokio::test]
async fn read_only_network_runs_even_when_the_posture_cannot_answer_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("net".into())).unwrap();
    let inner = &handle.inner;
    let network = |verb: &str| {
        PermissionRequest::new(
            ActionKind::Network,
            verb,
            "https://example.com",
            SideEffect::None,
            Trust::Model,
        )
    };
    assert!(
        matches!(inner.judge(&network("web.search")), Decision::Allow),
        "a search is a read"
    );
    handle
        .set_mode(&session, PermissionMode::Unattended)
        .unwrap();
    // A headless run still reads: searching and browsing change nothing outside the machine,
    // so there is no compromise to ask a human about.
    for verb in ["web.search", "browser.open", "browser.fetch", "research"] {
        assert!(
            matches!(inner.judge(&network(verb)), Decision::Allow),
            "`{verb}` is a read and must survive the headless posture"
        );
    }
    // A write is not a read: with nobody to answer the prompt, it stays refused.
    for verb in ["web.upload", "api.publish"] {
        match inner.judge(&network(verb)) {
            Decision::Deny { reason } => assert!(
                reason.contains("network-write"),
                "`{verb}` must name the rule headless: {reason}"
            ),
            other => panic!("`{verb}` must stay denied headless, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn allow_list_mode_runs_only_what_a_human_kept() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("listed".into())).unwrap();
    let inner = &handle.inner;
    handle
        .set_mode(&session, PermissionMode::AllowList)
        .unwrap();

    let read_target = format!("{}/hosts", dir.path().display());
    let read = PermissionRequest::new(
        ActionKind::Read,
        "fs.read",
        &read_target,
        SideEffect::None,
        Trust::Model,
    );
    // The evaluator allows reads; this posture will not run one until it is listed.
    assert!(inner.policy().evaluate(&read).is_allowed());
    match inner.judge(&read) {
        Decision::RequireApproval { reason, amendment } => {
            assert!(reason.contains("not on the list"), "{reason}");
            let proposal = amendment.expect("the prompt proposes what to save");
            handle.allow(&session, &proposal).unwrap();
        }
        other => panic!("an unlisted read must ask, got {other:?}"),
    }
    assert!(
        inner.judge(&read).is_allowed(),
        "keeping the approval ends the prompt"
    );
}

/// The invariant the retired kernel enforced at issue time (`ApprovalBroker::issue` refused a
/// policy-side auto-approval): a decision nobody was asked about cannot become a saved
/// permission, and an approval id nobody was given cannot be answered at all.
#[tokio::test]
async fn a_decision_the_runtime_made_alone_saves_no_permission() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("unasked".into())).unwrap();
    handle
        .set_mode(&session, PermissionMode::Bypass)
        .expect("bypass is available here");

    let command = PermissionRequest::new(
        ActionKind::Execute,
        "shell.run",
        "cargo test",
        SideEffect::LocalMutation,
        Trust::Model,
    );
    assert!(
        handle.inner.judge(&command).is_allowed(),
        "the posture resolves it without asking"
    );
    assert!(
        handle.snapshot().approvals.is_empty(),
        "and nothing becomes pending: an auto-approval is not an approval"
    );

    let forged = vikram_contracts::ApprovalId::generate();
    let err = handle
        .answer_approval(&forged, true, true)
        .expect_err("an id that was never issued cannot be answered");
    assert!(
        err.to_string().contains("no longer pending"),
        "the refusal says why: {err}"
    );
    assert!(
        handle.allow_list().is_empty(),
        "the allow-list is unchanged: {:?}",
        handle.allow_list()
    );
}

#[tokio::test]
async fn a_layer_above_the_runtime_can_refuse_a_posture_and_saving() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = Config {
        security: crate::config::SecurityConfig {
            disable_bypass: true,
            disable_always_allow: true,
            ..Default::default()
        },
        ..config_for(dir.path())
    };
    let runtime = Runtime::start(config).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("locked".into())).unwrap();

    let err = handle
        .set_mode(&session, PermissionMode::Bypass)
        .expect_err("disable_bypass refuses it");
    assert!(
        err.to_string().contains("disable_bypass"),
        "the refusal names the rule: {err}"
    );
    assert_eq!(
        handle.mode(),
        PermissionMode::AcceptEdits,
        "a refusal changes nothing"
    );
    assert!(
        !handle.modes().contains(&PermissionMode::Bypass),
        "and it is not offered either"
    );

    let saved = handle
        .allow(&session, "allow execute shell.run resource=cargo test *")
        .expect_err("disable_always_allow forbids keeping permissions");
    assert!(
        saved.to_string().contains("disable_always_allow"),
        "{saved}"
    );
    assert!(handle.allow_list().is_empty());
}

#[tokio::test]
async fn a_start_mode_that_is_refused_falls_back_instead_of_failing_to_boot() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let config = Config {
        mode: PermissionMode::Bypass,
        security: crate::config::SecurityConfig {
            disable_bypass: true,
            ..Default::default()
        },
        ..config_for(dir.path())
    };
    let runtime = Runtime::start(config).await.unwrap();
    assert_eq!(
        runtime.handle().mode(),
        PermissionMode::Ask,
        "a forbidden start posture is not silently used"
    );
    assert_eq!(runtime.handle().snapshot().mode, PermissionMode::Ask);
}

#[tokio::test]
async fn a_kept_approval_becomes_a_rule_that_cannot_reach_further() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("keep".into())).unwrap();
    let inner = &handle.inner;

    let execute = |command: &str| {
        PermissionRequest::new(
            ActionKind::Execute,
            "shell.run",
            command,
            SideEffect::LocalMutation,
            Trust::Model,
        )
    };
    let cargo = execute("cargo");
    assert!(
        !inner.policy().has_allow(&cargo),
        "nothing is listed before a human keeps it"
    );

    handle
        .allow(&session, "allow execute shell.run resource=cargo *")
        .unwrap();
    assert!(inner.policy().has_allow(&cargo));
    assert!(
        !inner.policy().has_allow(&execute("rm -rf /")),
        "a kept approval covers the command it was given, not the shell"
    );
    assert_eq!(handle.allow_list().len(), 1);

    // A line claiming more than any approval granted is not an entry.
    assert!(
        handle
            .allow(&session, "allow execute shell.run resource=*")
            .is_err(),
        "the whole verb is not a saved approval"
    );
    assert_eq!(handle.allow_list().len(), 1);

    handle.unallow(0).unwrap();
    assert!(!inner.policy().has_allow(&cargo));
    assert!(handle.unallow(0).is_err());
}

#[tokio::test]
async fn a_typed_command_beside_a_running_turn_leaves_that_turn_alone() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    handle.set_mode(&session, PermissionMode::Bypass).unwrap();
    let live = handle.inner.session(&session).unwrap();
    live.set_turn(crate::types::TurnState::Streaming);

    let mut rec = Recorder::new(&handle);
    handle
        .run_user_command(&session, "echo beside-a-turn".into())
        .unwrap();
    assert!(
        rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("beside-a-turn")))
            .await,
        "the command still runs while a turn is in flight"
    );
    assert_eq!(
        live.turn(),
        crate::types::TurnState::Streaming,
        "a side command must not claim to own the state of a turn already running"
    );
}

/// The other half of the same rule: a `!` on an *idle* session borrows the turn state while
/// it runs and must hand `Idle` back. It used to leave `Tooling`/`WaitingApproval` set with
/// nothing to clear it, so `is_busy` stayed true forever and every later submit queued
/// behind a turn that did not exist.
#[tokio::test]
async fn a_typed_command_on_an_idle_session_returns_the_turn_state() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "still here").await;
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    let live = handle.inner.session(&session).unwrap();

    let mut rec = Recorder::new(&handle);
    handle
        .run_user_command(&session, "echo idle-side-command".into())
        .unwrap();
    assert!(
        rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("idle-side-command")))
            .await,
        "the command ran to completion"
    );

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while live.turn() != crate::types::TurnState::Idle {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the borrowed turn state was never handed back: {:?}",
            live.turn()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!live.is_busy(), "the session must not stay wedged");

    // And the session still takes a real turn afterwards — the queue is not stuck either.
    handle.submit(&session, "are you there".into()).unwrap();
    settle(&handle, &session, 1).await;
}

#[tokio::test]
async fn choosing_a_model_moves_the_live_choice_and_everything_that_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();

    handle
        .set_model(&session, "qwen2.5-coder:32b".into())
        .unwrap();

    // The name a turn is built with, the row the session was stored under, and the file a
    // restart reads are one decision, not three places that can disagree.
    assert_eq!(handle.inner.model(), "qwen2.5-coder:32b");
    assert_eq!(
        handle.snapshot().metrics.model.as_deref(),
        Some("qwen2.5-coder:32b")
    );
    let saved: Config = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("home").join("config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved.model, "qwen2.5-coder:32b");
    assert_eq!(
        handle.snapshot().sessions[0].model.as_deref(),
        Some("qwen2.5-coder:32b"),
        "the session row carries the model it is on"
    );
}

#[tokio::test]
async fn choosing_a_posture_is_remembered_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();

    handle
        .set_mode(&session, PermissionMode::AcceptEdits)
        .unwrap();

    // The live posture, the one a view draws, and the file a restart reads are one decision.
    assert_eq!(handle.inner.mode(), PermissionMode::AcceptEdits);
    assert_eq!(handle.snapshot().mode, PermissionMode::AcceptEdits);
    let saved: Config = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("home").join("config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved.mode,
        PermissionMode::AcceptEdits,
        "a restart starts on the posture the operator picked, not on the default"
    );
}

#[tokio::test]
async fn a_blank_model_name_is_refused_instead_of_becoming_the_choice() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();

    assert!(handle.set_model(&session, "   ".into()).is_err());
    assert_eq!(handle.inner.model(), "test-model");
}

#[tokio::test]
async fn hive_create_participants_messages_work() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    let user = handle.inner.store.create_user("U", now_ms()).unwrap();
    let hive_id = handle
        .hive_create(
            user.id.clone(),
            None,
            "Forge".to_string(),
            "build".to_string(),
            "cooperative".to_string(),
        )
        .unwrap();
    let ent = vikram_store::EntityRow {
        id: vikram_contracts::EntityId::generate(),
        owner_user: None,
        kind: vikram_store::EntityKind::Agent,
        name: "Rudra".into(),
        slug: "rudra".into(),
        title: "Senior Developer".into(),
        role: "coder".into(),
        specialization: "rust,testing".into(),
        description: String::new(),
        icon: None,
        model: None,
        profile_id: None,
        status: "active".into(),
        created_ms: now_ms(),
        updated_ms: now_ms(),
    };
    handle.inner.store.save_entity(&ent).unwrap();
    handle
        .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
        .unwrap();
    assert_eq!(handle.hive_participants(&hive_id).unwrap().len(), 1);
    handle
        .hive_append_message(&hive_id, "rudra", "agent", "hello", None)
        .unwrap();
    assert_eq!(handle.hive_messages(&hive_id).unwrap().len(), 1);
    handle.hive_delete(&hive_id).unwrap();
    assert!(handle.hive_get(&hive_id).unwrap().is_none());
}

#[tokio::test]
async fn hive_run_marks_peer_output_as_model_trust_not_user() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "ack").await;
    let handle = runtime.handle();

    let user = handle.inner.store.create_user("U", now_ms()).unwrap();
    let hive_id = handle
        .hive_create(
            user.id.clone(),
            None,
            "Forge".to_string(),
            "build".to_string(),
            "cooperative".to_string(),
        )
        .unwrap();
    for (name, slug) in [("Rudra", "rudra"), ("Meera", "meera")] {
        let ent = vikram_store::EntityRow {
            id: vikram_contracts::EntityId::generate(),
            owner_user: None,
            kind: vikram_store::EntityKind::Agent,
            name: name.into(),
            slug: slug.into(),
            title: String::new(),
            role: String::new(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".into(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        handle.inner.store.save_entity(&ent).unwrap();
        handle
            .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
            .unwrap();
    }

    handle
        .hive_run(&hive_id, "initial prompt", false)
        .await
        .unwrap();

    let requests = provider.asked();
    let hive_requests: Vec<_> = requests
        .iter()
        .filter(|msgs| msgs.iter().any(|m| m.text_body() == "initial prompt"))
        .collect();
    assert_eq!(hive_requests.len(), 2, "one request per participant");
    // The second participant's request carries the first participant's reply;
    // only that request can contain an `ack` transcript line.
    let second = hive_requests
        .iter()
        .find(|msgs| msgs.iter().any(|m| m.text_body() == "ack"))
        .expect("a later participant sees the earlier reply");
    let peer = second
        .iter()
        .find(|m| m.text_body() == "ack")
        .expect("the peer reply is in the transcript");
    assert_eq!(peer.role, vikram_contracts::Role::User);
    assert_eq!(
        peer.blocks.iter().find_map(|b| match b {
            Block::Text { trust, .. } => Some(*trust),
            _ => None,
        }),
        Some(Trust::Model),
        "another participant's model output must not carry user trust"
    );
    let prompt = second
        .iter()
        .find(|m| m.text_body() == "initial prompt")
        .expect("the relayed operator prompt is in the transcript");
    assert_eq!(
        prompt.blocks.iter().find_map(|b| match b {
            Block::Text { trust, .. } => Some(*trust),
            _ => None,
        }),
        Some(Trust::User),
        "the operator's own prompt stays user-trusted"
    );
}

#[tokio::test]
async fn hive_run_injects_hive_and_team_context_files() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "ack").await;
    let handle = runtime.handle();

    let user = handle.inner.store.create_user("U", now_ms()).unwrap();
    let hive_id = handle
        .hive_create(
            user.id.clone(),
            None,
            "Forge".to_string(),
            "build".to_string(),
            "cooperative".to_string(),
        )
        .unwrap();
    let ent = vikram_store::EntityRow {
        id: vikram_contracts::EntityId::generate(),
        owner_user: None,
        kind: vikram_store::EntityKind::Agent,
        name: "Rudra".into(),
        slug: "rudra".into(),
        title: String::new(),
        role: String::new(),
        specialization: String::new(),
        description: String::new(),
        icon: None,
        model: None,
        profile_id: None,
        status: "active".into(),
        created_ms: now_ms(),
        updated_ms: now_ms(),
    };
    handle.inner.store.save_entity(&ent).unwrap();
    handle
        .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
        .unwrap();

    std::fs::write(dir.path().join("HIVE.md"), "HIVE-CHARTER-MARKER").unwrap();
    let hive_dir = handle
        .inner
        .context
        .entity_dir("hives", hive_id.as_str(), Some(&user.id));
    std::fs::create_dir_all(&hive_dir).unwrap();
    std::fs::write(hive_dir.join("TEAM.md"), "TEAM-ROSTER-MARKER").unwrap();

    handle
        .hive_run(&hive_id, "initial prompt", false)
        .await
        .unwrap();

    let system_texts: Vec<String> = provider
        .asked()
        .iter()
        .flat_map(|msgs| msgs.iter())
        .filter(|m| m.role == vikram_contracts::Role::System)
        .map(|m| m.text_body())
        .collect();
    assert!(
        system_texts
            .iter()
            .any(|t| t.contains("HIVE-CHARTER-MARKER")),
        "HIVE.md must reach the participant's system context"
    );
    assert!(
        system_texts
            .iter()
            .any(|t| t.contains("TEAM-ROSTER-MARKER")),
        "TEAM.md must reach the participant's system context"
    );
}

#[tokio::test]
async fn hive_run_records_a_lesson_scoped_to_its_hive() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "ack").await;
    let handle = runtime.handle();
    let user = handle.inner.store.create_user("U", now_ms()).unwrap();

    let mut hives = Vec::new();
    for (hive_name, bot, prompt) in [
        ("Alpha", "AlphaBot", "prompt-alpha"),
        ("Beta", "BetaBot", "prompt-beta"),
    ] {
        let hive_id = handle
            .hive_create(
                user.id.clone(),
                None,
                hive_name.to_string(),
                "objective".to_string(),
                "cooperative".to_string(),
            )
            .unwrap();
        let ent = vikram_store::EntityRow {
            id: vikram_contracts::EntityId::generate(),
            owner_user: None,
            kind: vikram_store::EntityKind::Agent,
            name: bot.to_string(),
            slug: bot.to_lowercase(),
            title: String::new(),
            role: String::new(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".to_string(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        handle.inner.store.save_entity(&ent).unwrap();
        handle
            .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
            .unwrap();
        hives.push((hive_id, prompt.to_string()));
    }
    let (alpha, _) = &hives[0];
    let (beta, beta_prompt) = &hives[1];

    // A lesson recorded for Alpha must reach Alpha's next run and no other hive's.
    handle
        .evolution()
        .hive
        .record(
            alpha.as_str(),
            vec!["AlphaBot".to_string()],
            "success",
            "UNIQUE-LESSON-MARKER",
            "test",
        )
        .unwrap();

    handle.hive_run(beta, beta_prompt, false).await.unwrap();
    let beta_requests: Vec<_> = provider
        .asked()
        .into_iter()
        .filter(|msgs| msgs.iter().any(|m| m.text_body().contains(beta_prompt)))
        .collect();
    assert!(!beta_requests.is_empty(), "Beta's run reached the provider");
    assert!(
        beta_requests.iter().all(|msgs| {
            msgs.iter()
                .all(|m| !m.text_body().contains("UNIQUE-LESSON-MARKER"))
        }),
        "a lesson scoped to Alpha must not leak into Beta's context"
    );

    handle.hive_run(alpha, "prompt-alpha", false).await.unwrap();
    let alpha_requests: Vec<_> = provider
        .asked()
        .into_iter()
        .filter(|msgs| msgs.iter().any(|m| m.text_body().contains("prompt-alpha")))
        .collect();
    assert!(
        alpha_requests.iter().any(|msgs| {
            msgs.iter()
                .any(|m| m.text_body().contains("UNIQUE-LESSON-MARKER"))
        }),
        "Alpha's own past lesson must reach its next run"
    );

    let lessons = handle.evolution().hive.list().unwrap();
    let alpha_lessons: Vec<_> = lessons
        .iter()
        .filter(|l| l.task_id == alpha.as_str())
        .collect();
    assert_eq!(alpha_lessons.len(), 2, "manual lesson + the run's own");
    let beta_lessons: Vec<_> = lessons
        .iter()
        .filter(|l| l.task_id == beta.as_str())
        .collect();
    assert_eq!(beta_lessons.len(), 1);
    let run_lesson = beta_lessons[0];
    assert_eq!(run_lesson.outcome, "success");
    assert_eq!(run_lesson.agents, vec!["BetaBot".to_string()]);
    assert!(run_lesson.lesson.contains("1 of 1 participant(s)"));
    assert_eq!(run_lesson.pattern, "hive_run:sequential");
}

#[tokio::test]
async fn hive_run_recalls_only_its_own_hive_shelf() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "ack").await;
    let handle = runtime.handle();
    let user = handle.inner.store.create_user("U", now_ms()).unwrap();

    let mut hives = Vec::new();
    for (hive_name, bot) in [("Alpha", "AlphaBot"), ("Beta", "BetaBot")] {
        let hive_id = handle
            .hive_create(
                user.id.clone(),
                None,
                hive_name.to_string(),
                "objective".to_string(),
                "cooperative".to_string(),
            )
            .unwrap();
        let ent = vikram_store::EntityRow {
            id: vikram_contracts::EntityId::generate(),
            owner_user: None,
            kind: vikram_store::EntityKind::Agent,
            name: bot.to_string(),
            slug: bot.to_lowercase(),
            title: String::new(),
            role: String::new(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".to_string(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
        };
        handle.inner.store.save_entity(&ent).unwrap();
        handle
            .hive_add_participant(&hive_id, &ent.id, vikram_store::EntityKind::Agent, "member")
            .unwrap();
        hives.push(hive_id);
    }
    let (alpha, beta) = (&hives[0], &hives[1]);

    // Host-written shared knowledge on each hive's shelf; the value carries a
    // query term so hybrid recall can match it.
    handle
        .memory_save(
            "deploy-runbook",
            "ALPHA-HIVE-MARKER deployment checklist: rotate staging credentials",
            format!("hive:{}", alpha.as_str()),
        )
        .unwrap();
    handle
        .memory_save(
            "deploy-runbook",
            "BETA-HIVE-MARKER deployment checklist: different note",
            format!("hive:{}", beta.as_str()),
        )
        .unwrap();
    // A session-scoped note with the same terms must never surface in a hive.
    handle
        .memory_save(
            "deploy-runbook",
            "SESSION-ONLY-MARKER deployment checklist private note",
            "ses-private",
        )
        .unwrap();

    handle
        .hive_run(alpha, "review the deployment checklist", false)
        .await
        .unwrap();
    handle
        .hive_run(beta, "review the deployment checklist", false)
        .await
        .unwrap();

    let requests = provider.asked();
    assert_eq!(requests.len(), 2, "one request per single-participant run");
    let system_text = |msgs: &[Message]| {
        msgs.iter()
            .find(|m| m.role == vikram_contracts::Role::System)
            .map(|m| m.text_body())
            .unwrap_or_default()
    };
    let alpha_ctx = requests
        .iter()
        .map(|r| system_text(r))
        .find(|t| t.contains("ALPHA-HIVE-MARKER"))
        .expect("Alpha's participant must recall Alpha's hive shelf");
    assert!(
        !alpha_ctx.contains("BETA-HIVE-MARKER") && !alpha_ctx.contains("SESSION-ONLY-MARKER"),
        "Alpha must not see Beta's shelf or a session's private note"
    );
    let beta_ctx = requests
        .iter()
        .map(|r| system_text(r))
        .find(|t| t.contains("BETA-HIVE-MARKER"))
        .expect("Beta's participant recalls Beta's shelf");
    assert!(
        !beta_ctx.contains("ALPHA-HIVE-MARKER") && !beta_ctx.contains("SESSION-ONLY-MARKER"),
        "Beta must not see Alpha's shelf or a session's private note"
    );
}

#[tokio::test]
async fn context_loader_scaffolds_and_reads() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let handle = Runtime::start(config_for(dir.path()))
        .await
        .unwrap()
        .handle();
    let base = crate::config::vikram_home();
    let ctx = handle.context();
    let entity_dir = base.join("agents").join("rudra");
    ctx.scaffold_entity(&entity_dir, "Rudra", "agent", "Senior Developer")
        .unwrap();
    assert!(entity_dir.join("SOUL.md").exists());
    let bundle = ctx.load_agent("rudra", None, Some("task ctx"));
    assert!(!bundle.sections.is_empty());
    assert!(bundle.render().contains("SOUL"));
}

/// What the runtime published about a command. The `$ command` line, the outcome and any
/// approval all arrive on the event stream, because the command itself runs on its own task.
struct Recorder {
    events: broadcast::Receiver<RuntimeEvent>,
    texts: Vec<String>,
    approvals: Vec<ApprovalId>,
}

impl Recorder {
    fn new(handle: &RuntimeHandle) -> Self {
        Self {
            events: handle.events(),
            texts: Vec::new(),
            approvals: Vec::new(),
        }
    }

    /// Drain until `stop` is satisfied or five seconds pass, so a test waits on the evidence it
    /// asserts rather than on a fixed sleep.
    async fn wait_until(&mut self, stop: impl Fn(&[String], &[ApprovalId]) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stop(&self.texts, &self.approvals) {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            let Ok(Ok(event)) =
                tokio::time::timeout(std::time::Duration::from_millis(100), self.events.recv())
                    .await
            else {
                continue;
            };
            match event {
                RuntimeEvent::MessageCommitted { message, .. } => {
                    if let Some(Block::Text { text, .. }) = message.blocks.first() {
                        self.texts.push(text.clone());
                    }
                }
                RuntimeEvent::ApprovalRequested(prompt) => self.approvals.push(prompt.approval),
                _ => {}
            }
        }
        true
    }
}

#[tokio::test]
async fn a_typed_command_stops_at_the_prompt_and_then_really_runs() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_that_asks_for_every_command(dir.path()))
        .await
        .unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    let mut rec = Recorder::new(&handle);

    handle
        .run_user_command(&session, "touch before-approval".into())
        .unwrap();

    assert!(
        rec.wait_until(|_, approvals| !approvals.is_empty()).await,
        "`ask` mode must put a typed command to the human"
    );
    assert!(
        !dir.path().join("before-approval").exists(),
        "a command that is still awaiting approval must not have run"
    );

    let approval = rec.approvals[0].clone();
    handle.answer_approval(&approval, true, false).unwrap();
    assert!(
        rec.wait_until(|_, _| dir.path().join("before-approval").exists())
            .await,
        "answering yes has to run the command for real, not report that it did"
    );
}

/// The default posture after the permission fix: an ordinary command inside the workspace is
/// not a decision the human has to make. Only hazard shapes and out-of-workspace writes are.
#[tokio::test]
async fn an_ordinary_command_runs_in_ask_mode_without_a_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    let mut rec = Recorder::new(&handle);

    handle
        .run_user_command(&session, "touch ran-unprompted".into())
        .unwrap();

    assert!(
        rec.wait_until(|_, _| dir.path().join("ran-unprompted").exists())
            .await,
        "an ordinary command must run instead of waiting for the human"
    );
    assert!(
        rec.approvals.is_empty(),
        "asking for every command is opt-in; the default posture runs it"
    );
}

#[tokio::test]
async fn a_saved_deny_rule_refuses_a_typed_command_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    handle
        .allow(&session, "deny execute shell.run resource=touch *")
        .unwrap();

    let mut rec = Recorder::new(&handle);
    handle
        .run_user_command(&session, "touch refused".into())
        .unwrap();

    assert!(
        rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("permission denied")))
            .await,
        "the refusal has to reach the transcript, not vanish into a task"
    );
    assert!(
        rec.approvals.is_empty(),
        "a refusal is not something to approve around"
    );
    assert!(!dir.path().join("refused").exists());
}

#[tokio::test]
async fn the_posture_in_force_decides_what_a_typed_command_costs() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();

    handle.set_mode(&session, PermissionMode::Plan).unwrap();
    let mut rec = Recorder::new(&handle);
    handle
        .run_user_command(&session, "touch in-plan".into())
        .unwrap();
    assert!(
        rec.wait_until(|texts, _| texts.iter().any(|t| t.contains("plan mode is read-only")))
            .await,
        "plan is read-only for the human's own commands too"
    );
    assert!(rec.approvals.is_empty(), "plan refuses, it does not ask");
    assert!(!dir.path().join("in-plan").exists());

    handle.set_mode(&session, PermissionMode::Bypass).unwrap();
    let mut rec = Recorder::new(&handle);
    handle
        .run_user_command(&session, "touch in-bypass".into())
        .unwrap();
    assert!(
        rec.wait_until(|_, _| dir.path().join("in-bypass").exists())
            .await,
        "`bypass` means the typed command runs without a prompt"
    );
    assert!(rec.approvals.is_empty());
}

#[tokio::test]
async fn keeping_a_typed_command_on_the_list_stops_the_next_one_asking() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_that_asks_for_every_command(dir.path()))
        .await
        .unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    let mut rec = Recorder::new(&handle);

    handle
        .run_user_command(&session, "touch kept-1".into())
        .unwrap();
    assert!(
        rec.wait_until(|_, approvals| !approvals.is_empty()).await,
        "the first one asks"
    );
    let approval = rec.approvals[0].clone();
    handle.answer_approval(&approval, true, true).unwrap();
    assert!(
        rec.wait_until(|_, _| dir.path().join("kept-1").exists())
            .await,
        "keeping it still has to run this one"
    );
    assert_eq!(
        handle
            .allow_list()
            .iter()
            .filter(|rule| rule.verb_prefix.as_deref() == Some("shell.run"))
            .count(),
        1,
        "the kept shape is a rule on the shell verb, not on the whole machine"
    );

    handle
        .run_user_command(&session, "touch kept-2".into())
        .unwrap();
    assert!(
        rec.wait_until(|_, _| dir.path().join("kept-2").exists())
            .await,
        "the same shape must not ask twice"
    );
    assert_eq!(
        rec.approvals.len(),
        1,
        "a kept command is on the list; nothing re-prompts"
    );
}

#[tokio::test]
async fn adding_to_the_list_without_approving_refuses_this_one_and_saves_the_rule() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_that_asks_for_every_command(dir.path()))
        .await
        .unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    let mut rec = Recorder::new(&handle);

    handle
        .run_user_command(&session, "touch remembered-1".into())
        .unwrap();
    assert!(
        rec.wait_until(|_, approvals| !approvals.is_empty()).await,
        "the first one asks"
    );
    let approval = rec.approvals[0].clone();
    handle.answer_approval(&approval, false, true).unwrap();
    assert!(
        !dir.path().join("remembered-1").exists(),
        "saving the rule must not run the command it refused"
    );
    assert_eq!(
        handle
            .allow_list()
            .iter()
            .filter(|rule| rule.verb_prefix.as_deref() == Some("shell.run"))
            .count(),
        1,
        "the rule is saved anyway, so the next shape stops asking"
    );

    handle
        .run_user_command(&session, "touch remembered-2".into())
        .unwrap();
    assert!(
        rec.wait_until(|_, _| dir.path().join("remembered-2").exists())
            .await,
        "the saved rule lets the next one through"
    );
    assert_eq!(rec.approvals.len(), 1, "and it does not ask again");
}

/// A provider that answers every request with the same text. Naming races the turn for the
/// provider, so a script popping one batch per call would only prove whichever request won.
/// A constant answer proves the naming path whatever the order, and `asked()` shows what was
/// actually put in front of the model.
struct NamingProvider {
    answer: String,
    requests: Mutex<Vec<Vec<Message>>>,
}

impl NamingProvider {
    fn new(answer: &str) -> Arc<Self> {
        Arc::new(Self {
            answer: answer.to_owned(),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn asked(&self) -> Vec<Vec<Message>> {
        self.requests
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: runtime requests lock mutex poisoned; recovering");
                e.into_inner()
            })
            .clone()
    }

    /// Whether naming itself was ever asked — the turn's own request is not a naming call.
    fn named(&self) -> bool {
        self.naming_calls() > 0
    }

    /// How many times the model was asked to name a session.
    fn naming_calls(&self) -> usize {
        self.asked()
            .iter()
            .filter(|msgs| {
                msgs.iter()
                    .any(|m| m.text_body().contains("Write a short title"))
            })
            .count()
    }
}

impl Provider for NamingProvider {
    fn name(&self) -> &str {
        "naming"
    }

    fn model(&self) -> &str {
        "test-model"
    }

    fn context_window(&self) -> Option<u64> {
        Some(8192)
    }

    fn stream(
        &self,
        request: crate::provider::CompletionRequest,
    ) -> crate::provider::ProviderStream {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.messages);
        let events = vec![
            crate::provider::ProviderEvent::TextDelta(self.answer.clone()),
            crate::provider::ProviderEvent::Finished {
                stop_reason: None,
                input_tokens: None,
                output_tokens: Some(1),
            },
        ];
        Box::pin(futures_util::stream::iter(
            events
                .into_iter()
                .map(Ok::<_, vikram_contracts::VikramError>),
        ))
    }
}

fn title_of(handle: &RuntimeHandle, id: &SessionId) -> (String, String, String) {
    let view = handle
        .snapshot()
        .sessions
        .iter()
        .find(|s| s.id == *id)
        .expect("session is in the snapshot")
        .clone();
    (view.title, view.title_source, view.title_status)
}

/// Wait until a submitted turn has genuinely run: the model answered, the turn closed, and no
/// background naming task is still outstanding. Waiting on the task counter alone is not enough —
/// it reads zero before the turn has even been scheduled, so a test could assert against a state
/// the runtime had not reached yet and pass for the wrong reason.
async fn settle(handle: &RuntimeHandle, id: &SessionId, answers: usize) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let view = handle
            .snapshot()
            .sessions
            .iter()
            .find(|s| s.id == *id)
            .cloned()
            .expect("session is in the snapshot");
        let answered = view
            .messages
            .iter()
            .filter(|m| matches!(m.role, vikram_contracts::Role::Assistant))
            .count();
        // A turn is over when nothing is running and the session has recorded how the last one
        // ended. `turn` alone cannot say it: it is `Idle` both before a turn starts and after
        // every kind of ending. A stale `Completed` from an earlier turn is ruled out by the
        // answer count — a completed turn always added the reply being waited for — and a turn
        // that never reached a model is the one case where no reply arrives at all.
        let settled = view.turn == crate::types::TurnState::Idle
            && match view.outcome {
                Some(crate::types::TurnOutcome::Completed) => answered >= answers,
                Some(_) => true,
                None => false,
            };
        if settled && !handle.learning_busy() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("the turn never settled for {id}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn named_runtime(dir: &std::path::Path, answer: &str) -> (Runtime, Arc<NamingProvider>) {
    let provider = NamingProvider::new(answer);
    let runtime =
        Runtime::start_with_provider(config_for(dir), Arc::clone(&provider) as Arc<dyn Provider>)
            .await
            .expect("runtime boots with the naming provider");
    (runtime, provider)
}

#[tokio::test]
async fn a_new_session_is_anonymous_and_awaits_its_first_message() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    let (title, source, status) = title_of(&handle, &id);
    assert_eq!(
        title,
        titling::NEW_SESSION,
        "a brand new session is a placeholder"
    );
    assert_eq!(source, vikram_store::TITLE_GENERIC);
    assert_eq!(status, vikram_store::TITLE_PENDING);
}

#[tokio::test]
async fn the_first_real_message_earns_a_title_and_it_is_written_to_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    handle
        .submit(&id, "build jwt authentication in rust".into())
        .unwrap();
    settle(&handle, &id, 1).await;
    let (title, source, status) = title_of(&handle, &id);
    assert_eq!(title, "Rust JWT Authentication");
    assert_eq!(source, vikram_store::TITLE_AUTO);
    assert_eq!(status, vikram_store::TITLE_READY);
    assert!(provider.named(), "the model was asked to name the session");

    // Durable: the same name is what a fresh reader of the database finds.
    let store = vikram_store::Store::open(&database_path()).unwrap();
    let row = store.get_session(&id).unwrap().expect("session row");
    assert_eq!(row.title, "Rust JWT Authentication");
    assert_eq!(row.title_source, vikram_store::TITLE_AUTO);
}

#[tokio::test]
async fn a_greeting_names_nothing_and_leaves_the_session_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "Login Page Bug Fix").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    handle.submit(&id, "hi".into()).unwrap();
    settle(&handle, &id, 1).await;
    let (title, _, status) = title_of(&handle, &id);
    assert_eq!(title, titling::NEW_SESSION, "\"hi\" is not a topic");
    assert_eq!(status, vikram_store::TITLE_PENDING);
    assert!(
        !provider.named(),
        "no model request spent naming a greeting"
    );

    // The attempt was handed back, so the next message still names it.
    handle
        .submit(&id, "fix the login page after deploy".into())
        .unwrap();
    settle(&handle, &id, 2).await;
    assert_eq!(title_of(&handle, &id).0, "Login Page Bug Fix");
}

#[tokio::test]
async fn continuing_the_conversation_does_not_rename_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    handle
        .submit(&id, "build jwt authentication in rust".into())
        .unwrap();
    settle(&handle, &id, 1).await;
    assert_eq!(title_of(&handle, &id).0, "Rust JWT Authentication");

    let naming_calls = provider.naming_calls();
    for (turn, message) in ["now add refresh tokens", "and write tests for it"]
        .iter()
        .enumerate()
    {
        handle.submit(&id, (*message).into()).unwrap();
        settle(&handle, &id, turn + 2).await;
    }
    assert_eq!(
        title_of(&handle, &id).0,
        "Rust JWT Authentication",
        "the title is derived once, not on every message"
    );
    assert_eq!(
        provider.naming_calls(),
        naming_calls,
        "the two extra turns asked for answers, never for another title"
    );
}

/// The image surface is only real if a submitted message's attachment reaches the request. The
/// assertion is made against every request the model was asked, because naming races the turn
/// for the provider and a script would only prove whichever one won.
#[tokio::test]
async fn a_submitted_message_carries_its_images_into_the_provider_request() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "Window Review").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    let image = vikram_contracts::ImageSource::data("image/png", "iVBORw0KGgo=");
    handle
        .submit_message(
            &id,
            Message::user_with_images("what is wrong with this window?", vec![image.clone()]),
        )
        .unwrap();
    settle(&handle, &id, 1).await;

    let sent = provider
        .asked()
        .into_iter()
        .find(|messages| messages.iter().any(|m| m.images().next().is_some()))
        .expect("the turn's request carried the attachment");
    let user = sent
        .iter()
        .find(|message| message.role == vikram_contracts::Role::User)
        .expect("the user turn travels with it");
    assert!(
        user.blocks.iter().any(|block| matches!(
            block,
            Block::Image { source, trust } if *source == image && *trust == Trust::External
        )),
        "the image block is in the request: {:?}",
        user.blocks
    );
    assert_eq!(user.text_body(), "what is wrong with this window?");
}

/// The queue behind a running turn is text-only, so images are supported on an idle session
/// only: a busy one refuses them rather than running the turn without its attachment.
#[tokio::test]
async fn a_message_with_an_image_is_refused_while_the_session_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "Window Review").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    let session = handle.inner.session(&id).expect("the session exists");

    session.set_turn(crate::types::TurnState::Streaming);
    let image = vikram_contracts::ImageSource::url("https://example.test/a.png");
    assert!(
        handle
            .submit_message(&id, Message::user_with_images("look", vec![image]))
            .is_err(),
        "an attachment cannot ride a text-only queue"
    );

    handle.submit(&id, "look at the tests".into()).unwrap();
    assert_eq!(
        session.queue_len(),
        1,
        "text is still queued behind the turn"
    );
}

#[tokio::test]
async fn a_title_the_operator_chose_is_never_replaced_by_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    handle
        .rename_session(&id, "Auth sprint — week 3".into())
        .unwrap();
    assert_eq!(title_of(&handle, &id).1, vikram_store::TITLE_MANUAL);

    handle
        .submit(&id, "build jwt authentication in rust".into())
        .unwrap();
    settle(&handle, &id, 1).await;

    let (title, source, _) = title_of(&handle, &id);
    assert_eq!(
        title, "Auth sprint — week 3",
        "a human's title outranks the model's"
    );
    assert_eq!(source, vikram_store::TITLE_MANUAL);
    assert!(!provider.named(), "and it is not even asked for");

    // The bar is stored, not just remembered: a fresh store read still says manual.
    let store = vikram_store::Store::open(&database_path()).unwrap();
    assert_eq!(
        store.get_session(&id).unwrap().unwrap().title_source,
        vikram_store::TITLE_MANUAL
    );
}

#[tokio::test]
async fn renaming_to_nothing_is_refused_instead_of_reverting_to_a_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    assert!(
        handle.rename_session(&id, "   ".into()).is_err(),
        "an empty rename cannot silently un-name a session"
    );
    assert_eq!(title_of(&handle, &id).0, titling::NEW_SESSION);
}

#[tokio::test]
async fn retitle_asks_for_a_fresh_name_and_refuses_a_untitled_session() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "Hermes Self-Evolution").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();

    // Nothing to name it after yet.
    assert!(
        handle.retitle_session(&id, true).is_err(),
        "an empty conversation cannot be retitled"
    );

    handle
        .submit(&id, "research hermes self evolution".into())
        .unwrap();
    settle(&handle, &id, 1).await;
    assert_eq!(title_of(&handle, &id).0, "Hermes Self-Evolution");

    // A hand-written title is protected until the operator explicitly hands it back.
    handle.rename_session(&id, "My research".into()).unwrap();
    assert!(
        handle.retitle_session(&id, false).is_err(),
        "regenerating over a manual title needs the explicit opt-in"
    );
    handle.retitle_session(&id, true).unwrap();
    settle(&handle, &id, 1).await;
    assert_eq!(
        title_of(&handle, &id).0,
        "Hermes Self-Evolution",
        "with consent, naming runs again"
    );
    assert!(provider.named());
}

#[tokio::test]
async fn with_no_model_the_session_is_still_named_from_its_own_request() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    // No provider configured at all: this is the offline path, and it must not leave
    // "Session 7" behind.
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    handle
        .submit(&id, "build a minecraft hosting website with prices".into())
        .unwrap();
    settle(&handle, &id, 1).await;
    let (title, source, _) = title_of(&handle, &id);
    assert!(!titling::is_placeholder(&title), "got {title:?}");
    assert!(
        title.to_lowercase().contains("minecraft"),
        "the fallback still says what the session is about: {title:?}"
    );
    assert_eq!(source, vikram_store::TITLE_AUTO);
}

#[tokio::test]
async fn a_model_that_ignores_the_instructions_is_not_stored_as_a_title() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    // The model answered with exactly the kind of nothing the prompt forbids.
    let (runtime, _) = named_runtime(dir.path(), "General Chat").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    handle.submit(&id, "compare AI coding bots".into()).unwrap();
    settle(&handle, &id, 1).await;
    let (title, _, status) = title_of(&handle, &id);
    assert_ne!(title, "General Chat", "a forbidden title is refused");
    assert!(!titling::is_placeholder(&title));
    assert_eq!(status, vikram_store::TITLE_READY, "the fallback named it");
}

#[tokio::test]
async fn closing_a_session_never_renumbers_or_renames_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _) = named_runtime(dir.path(), "Rust JWT Authentication").await;
    let handle = runtime.handle();
    let first = handle.create_session(Some("Alpha work".into())).unwrap();
    let second = handle.create_session(Some("Beta work".into())).unwrap();
    let third = handle.create_session(Some("Gamma work".into())).unwrap();

    handle.close_session(&second).unwrap();

    let titles: Vec<(String, String)> = handle
        .snapshot()
        .sessions
        .iter()
        .map(|s| (s.title.clone(), s.id.to_string()))
        .collect();
    assert!(
        !titles.iter().any(|(_, id)| *id == second.to_string()),
        "the closed session left the list"
    );
    // The runtime opens a session of its own at boot, so the survivors are looked up by the
    // identity they were given rather than counted.
    for (id, title) in [(&first, "Alpha work"), (&third, "Gamma work")] {
        assert_eq!(
            titles
                .iter()
                .find(|(_, listed)| *listed == id.to_string())
                .map(|(title, _)| title.clone()),
            Some(title.to_owned()),
            "closing a different session never moves this one's name or id"
        );
    }

    // A session made after the deletion does not inherit the freed slot's name.
    let fourth = handle.create_session(None).unwrap();
    assert_eq!(title_of(&handle, &fourth).0, titling::NEW_SESSION);
    assert_ne!(fourth, second, "an identity is never handed out twice");
}

#[tokio::test]
async fn titles_and_provenance_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _) = named_runtime(dir.path(), "Minecraft Hosting Website").await;
    let handle = runtime.handle();
    let auto = handle.create_session(None).unwrap();
    handle
        .submit(
            &auto,
            "i need a site for my minecraft server hosting".into(),
        )
        .unwrap();
    settle(&handle, &auto, 1).await;
    let manual = handle.create_session(None).unwrap();
    handle
        .rename_session(&manual, "Quarterly review".into())
        .unwrap();
    drop(runtime);

    // Reopen the same home exactly the way a fresh `vikram` process does.
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let sessions = handle.snapshot().sessions;
    let reopened_auto = sessions
        .iter()
        .find(|s| s.id == auto)
        .expect("auto session restored");
    let reopened_manual = sessions
        .iter()
        .find(|s| s.id == manual)
        .expect("manual session restored");
    assert_eq!(reopened_auto.title, "Minecraft Hosting Website");
    assert_eq!(reopened_auto.title_source, vikram_store::TITLE_AUTO);
    assert_eq!(reopened_manual.title, "Quarterly review");
    assert_eq!(reopened_manual.title_source, vikram_store::TITLE_MANUAL);

    // And the restored manual title is still protected from naming.
    handle
        .submit(&manual, "more messages about something else".into())
        .unwrap();
    settle(&handle, &manual, 1).await;
    assert_eq!(title_of(&handle, &manual).0, "Quarterly review");
}

#[tokio::test]
async fn reload_config_picks_up_a_changed_model_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(Config {
        workspace_root: Some(dir.path().to_path_buf()),
        ..Config::default()
    })
    .await
    .unwrap();
    let handle = runtime.handle();

    let cfg = Config {
        model: "reloaded-model".into(),
        workspace_root: Some(dir.path().to_path_buf()),
        ..Config::default()
    };
    cfg.save().unwrap();

    handle.reload_config().unwrap();
    assert_eq!(handle.config().model, "reloaded-model");
    assert_eq!(
        handle.inner.model(),
        "reloaded-model",
        "the live model every sidecar reads follows a reload, not the boot value"
    );
}

#[tokio::test]
async fn set_model_propagates_to_the_live_model_and_config_copy() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("switch probe".into())).unwrap();
    handle.set_model(&session, "switched-model".into()).unwrap();
    assert_eq!(handle.inner.model(), "switched-model");
    assert_eq!(
        handle.config().model,
        "switched-model",
        "the in-process config copy moves with the switch, not only the file"
    );
    assert_eq!(Config::load().unwrap().model, "switched-model");
}

#[tokio::test]
async fn a_headless_mode_change_is_not_saved_as_the_standing_choice() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.create_session(Some("headless".into())).unwrap();

    handle
        .set_mode_ephemeral(&session, PermissionMode::Unattended)
        .unwrap();
    assert_eq!(handle.mode(), PermissionMode::Unattended);
    assert_eq!(
        Config::load().unwrap().mode,
        PermissionMode::AcceptEdits,
        "a posture chosen because this run has no human must not become the next \
             interactive start's posture"
    );

    handle.set_mode(&session, PermissionMode::Plan).unwrap();
    assert_eq!(
        Config::load().unwrap().mode,
        PermissionMode::Plan,
        "a posture the operator chose is still written down"
    );
}

#[tokio::test]
async fn reload_skills_rescans_and_reports_the_new_count() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(Config {
        workspace_root: Some(dir.path().to_path_buf()),
        ..Config::default()
    })
    .await
    .unwrap();
    let handle = runtime.handle();

    let skill_dir = dir.path().join("skills").join("alpha");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: alpha\ndescription: desc\n---\nbody",
    )
    .unwrap();

    let before = handle.skill_count();
    let reloaded = handle.reload_skills();
    assert!(reloaded > before, "reloaded={reloaded} before={before}");
    assert!(handle.skill_list().iter().any(|s| s.name == "alpha"));
}

/// A provider that accepts the request and then says nothing — a turn against it stays in
/// flight until something cancels it, which is exactly what the bot-control tests need.
struct HangingProvider;

impl Provider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn model(&self) -> &str {
        "test-model"
    }

    fn context_window(&self) -> Option<u64> {
        Some(8192)
    }

    fn stream(
        &self,
        _request: crate::provider::CompletionRequest,
    ) -> crate::provider::ProviderStream {
        Box::pin(futures_util::stream::pending::<
            std::result::Result<crate::provider::ProviderEvent, vikram_contracts::VikramError>,
        >())
    }
}

/// Wait until the bot's delegated session is actually mid-turn.
async fn bot_turn_busy(handle: &RuntimeHandle, bot: &BotId) -> SessionId {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let agent = handle.inner.bots.get(bot).expect("bot is registered");
        if let Some(id) = agent
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && let Some(session) = handle.inner.session(&id)
            && session.is_busy()
        {
            return id;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("the delegated turn never started");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn stopping_a_bot_cancels_the_turn_it_is_actually_running() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start_with_provider(config_for(dir.path()), Arc::new(HangingProvider))
        .await
        .unwrap();
    let handle = runtime.handle();
    let parent = handle.snapshot().sessions[0].id.clone();
    let bot = handle
        .bot_create("Stopbot", "tester", "stops things")
        .unwrap();
    handle
        .spawn_agent(bot.clone(), "watch the build".into(), parent.clone())
        .unwrap();
    let child = bot_turn_busy(&handle, &bot).await;
    let mut events = handle.events();

    // A second spawn while the first runs must be refused, not raced.
    assert!(
        handle
            .spawn_agent(bot.clone(), "again".into(), parent.clone())
            .is_err(),
        "one run per bot"
    );

    handle.control_bot(&bot, BotControl::Stop).unwrap();

    // `Stopped` is set synchronously by the control call; what proves the stop reached the
    // turn is the turn itself ending Cancelled.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut ended = None;
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await
        else {
            continue;
        };
        if let RuntimeEvent::TurnFinished { state, outcome, .. } = event {
            ended = Some((state, outcome));
            break;
        }
    }
    assert_eq!(
        ended,
        Some((
            crate::types::TurnState::Idle,
            crate::types::TurnOutcome::Cancelled
        )),
        "the in-flight turn observed the stop, and the session is idle afterwards"
    );
    let agent = handle.inner.bots.get(&bot).expect("bot is registered");
    assert_eq!(agent.state(), BotState::Stopped);
    // The reaped child may already be gone from the live set; if it is still there its turn
    // must not still be streaming.
    if let Some(session) = handle.inner.session(&child) {
        assert_ne!(session.turn(), crate::types::TurnState::Streaming);
    }
}

#[tokio::test]
async fn a_delegated_session_is_closed_once_it_has_answered() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "the audit is clean").await;
    let handle = runtime.handle();
    let parent = handle.snapshot().sessions[0].id.clone();
    let bot = handle
        .bot_create("Auditbot", "auditor", "audits things")
        .unwrap();
    handle
        .spawn_agent(bot.clone(), "audit the code".into(), parent)
        .unwrap();
    // `spawn_agent` records the child session synchronously; a fast turn may already be
    // done, so there is nothing to wait for but the reap itself.
    let child = {
        let agent = handle.inner.bots.get(&bot).expect("bot is registered");
        agent
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("the delegated session is recorded")
    };

    // Wait for the delegated turn to finish and the child to be reaped.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if handle.inner.session(&child).is_none() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("the delegated session was never reaped");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let store = vikram_store::Store::open(&database_path()).unwrap();
    let row = store.get_session(&child).unwrap().expect("row survives");
    assert_eq!(row.status, "closed", "closed, not deleted");
}

#[tokio::test]
async fn a_delegation_delivery_is_framed_by_its_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let parent = handle.snapshot().sessions[0].id.clone();
    let child_id = handle.create_session(Some("Helper".into())).unwrap();
    let child = handle.inner.session(&child_id).expect("child is live");
    child.push_message(
        vikram_contracts::Message::text(
            vikram_contracts::Role::Assistant,
            "partial harbour findings",
            vikram_contracts::Trust::Host,
        ),
        1,
    );
    let delegated_text = |handle: &RuntimeHandle| -> String {
        handle
            .inner
            .session(&parent)
            .expect("parent is live")
            .messages()
            .iter()
            .rev()
            .find_map(|m| {
                let body = m.text_body();
                body.contains("VIKRAM delegation").then_some(body)
            })
            .expect("the delivery reached the parent")
    };

    handle
        .inner
        .deliver_delegation(&parent, &child, crate::types::TurnOutcome::Failed);
    let failed = delegated_text(&handle);
    assert!(
        failed.contains("[VIKRAM delegation incomplete]"),
        "{failed}"
    );
    assert!(failed.contains("did not complete (failed)"), "{failed}");
    assert!(failed.contains("the turn failed"), "{failed}");
    assert!(failed.contains("partial harbour findings"), "{failed}");
    assert!(
        !failed.contains("[VIKRAM delegation result]"),
        "an incomplete delivery must not be dressed as a result: {failed}"
    );

    handle
        .inner
        .deliver_delegation(&parent, &child, crate::types::TurnOutcome::Completed);
    let done = delegated_text(&handle);
    assert!(done.contains("[VIKRAM delegation result]"), "{done}");
    assert!(done.contains("said:"), "{done}");
    assert!(
        !done.contains("delegation incomplete"),
        "a completed delivery keeps the result framing: {done}"
    );
}

#[tokio::test]
async fn a_declared_delegation_category_reaches_the_child_session_and_its_journal() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "done").await;
    let handle = runtime.handle();
    let parent = handle.snapshot().sessions[0].id.clone();
    let declared_bot = handle
        .bot_create("Categorized", "auditor", "audits things")
        .unwrap();
    handle
        .spawn_agent_with_category(
            declared_bot.clone(),
            "audit the code".into(),
            parent.clone(),
            Some("security".into()),
        )
        .unwrap();
    let plain_bot = handle
        .bot_create("Plain", "auditor", "audits things")
        .unwrap();
    handle
        .spawn_agent(plain_bot.clone(), "audit the code".into(), parent)
        .unwrap();

    let child_of = |bot: &BotId| {
        let agent = handle.inner.bots.get(bot).expect("bot is registered");
        agent
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("the delegated session is recorded")
    };
    let declared_child = child_of(&declared_bot);
    let plain_child = child_of(&plain_bot);

    assert_eq!(
        handle
            .inner
            .session(&declared_child)
            .and_then(|s| s.declared_category())
            .as_deref(),
        Some("security")
    );
    assert_eq!(
        handle
            .inner
            .session(&plain_child)
            .and_then(|s| s.declared_category()),
        None,
        "an undeclared spawn stamps nothing"
    );

    // The durable half: the marker is a status record the journal replay can recover.
    let store = handle.inner.store.clone();
    let records = store.replay_messages(&declared_child).unwrap();
    assert!(records.iter().any(|record| {
        record.kind == RecordKind::Status
            && record
                .payload
                .get("delegation_category")
                .and_then(|value| value.as_str())
                == Some("security")
    }));
    let records = store.replay_messages(&plain_child).unwrap();
    assert!(!records.iter().any(|record| {
        record.kind == RecordKind::Status && record.payload.get("delegation_category").is_some()
    }));
}

#[test]
fn hydrating_a_session_recovers_its_journaled_delegation_category() {
    let session = SessionRuntime::from_row(vikram_store::SessionRow {
        id: SessionId::generate(),
        title: "child".to_owned(),
        cwd: std::path::PathBuf::from("/tmp"),
        model: None,
        bot: None,
        created_ms: 0,
        updated_ms: 0,
        status: "active".to_owned(),
        project_id: None,
        title_source: "generic".to_owned(),
        title_status: "ready".to_owned(),
        parent_session: None,
        forked_from: None,
    });
    assert_eq!(session.declared_category(), None);
    let records = vec![vikram_contracts::JournalRecord {
        seq: 1,
        session: session.id.clone(),
        ts_ms: 0,
        kind: RecordKind::Status,
        effect: None,
        payload: serde_json::json!({"delegation_category": "coding"}),
    }];
    // Nonexistent home: no frozen spill decisions, replay is the plain path.
    hydrate_transcript(
        &session,
        records,
        std::path::Path::new("/nonexistent-vikram-test-home"),
    );
    assert_eq!(session.declared_category().as_deref(), Some("coding"));
}

fn set_parent_plan(handle: &RuntimeHandle, session: &SessionId, steps: serde_json::Value) {
    let tool = handle
        .inner
        .tools
        .get("update_plan")
        .expect("update_plan is registered");
    let ctx = handle.inner.tool_context_for(session);
    let out = tool
        .run(&serde_json::json!({"steps": steps}), &ctx)
        .expect("the plan is accepted");
    assert!(out.ok, "{}", out.content);
}

#[tokio::test]
async fn a_bot_spawn_brief_carries_parent_plan_criteria_and_verify_command() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, _provider) = named_runtime(dir.path(), "done").await;
    let handle = runtime.handle();
    let parent_id = handle.snapshot().sessions[0].id.clone();
    let parent = handle.inner.session(&parent_id).expect("parent is live");
    parent.push_message(Message::user("audit the widget thoroughly"), 1);
    set_parent_plan(
        &handle,
        &parent_id,
        serde_json::json!([
            {"text": "read the widget spec", "status": "done"},
            {"text": "fix the widget leak", "status": "in_progress"},
            {"text": "run the widget suite", "status": "pending"},
        ]),
    );
    parent.set_verify_command(Some("cargo test -p vikram-runtime".into()));

    let bot = handle
        .bot_create("Planned", "auditor", "audits things")
        .unwrap();
    handle
        .spawn_agent_with_category(
            bot.clone(),
            "audit the widget".into(),
            parent_id.clone(),
            None,
        )
        .unwrap();
    let child_id = handle
        .inner
        .bots
        .get(&bot)
        .expect("bot is registered")
        .session
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("the delegated session is recorded");
    let brief_text = handle
        .inner
        .session(&child_id)
        .expect("child is live")
        .messages()
        .iter()
        .map(|m| m.text_body())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(brief_text.contains("Acceptance criteria"), "{brief_text}");
    assert!(brief_text.contains("fix the widget leak"), "{brief_text}");
    assert!(brief_text.contains("run the widget suite"), "{brief_text}");
    assert!(
        !brief_text.contains("read the widget spec"),
        "finished steps are not acceptance criteria: {brief_text}"
    );
    assert!(
        brief_text.contains("Verify command: cargo test -p vikram-runtime"),
        "{brief_text}"
    );

    // With the plan finished and no verify command, neither section appears.
    set_parent_plan(
        &handle,
        &parent_id,
        serde_json::json!([
            {"text": "read the widget spec", "status": "done"},
            {"text": "fix the widget leak", "status": "done"},
        ]),
    );
    parent.set_verify_command(None);
    let plain_bot = handle
        .bot_create("Unplanned", "auditor", "audits things")
        .unwrap();
    handle
        .spawn_agent_with_category(plain_bot.clone(), "audit it again".into(), parent_id, None)
        .unwrap();
    let plain_child_id = handle
        .inner
        .bots
        .get(&plain_bot)
        .expect("bot is registered")
        .session
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("the delegated session is recorded");
    let plain_brief = handle
        .inner
        .session(&plain_child_id)
        .expect("child is live")
        .messages()
        .iter()
        .map(|m| m.text_body())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !plain_brief.contains("Acceptance criteria"),
        "{plain_brief}"
    );
    assert!(!plain_brief.contains("Verify command:"), "{plain_brief}");
}

#[tokio::test]
async fn a_delegation_delivery_reports_parent_plan_progress() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let parent = handle.snapshot().sessions[0].id.clone();
    set_parent_plan(
        &handle,
        &parent,
        serde_json::json!([
            {"text": "first step", "status": "done"},
            {"text": "second step", "status": "pending"},
        ]),
    );
    let child_id = handle.create_session(Some("Helper".into())).unwrap();
    let child = handle.inner.session(&child_id).expect("child is live");
    child.push_message(
        Message::text(Role::Assistant, "findings ready", Trust::Host),
        1,
    );
    handle
        .inner
        .deliver_delegation(&parent, &child, crate::types::TurnOutcome::Completed);
    let delivered = handle
        .inner
        .session(&parent)
        .expect("parent is live")
        .messages()
        .iter()
        .map(|m| m.text_body())
        .find(|text| text.contains("VIKRAM delegation"))
        .expect("the delivery reached the parent");
    assert!(
        delivered.contains("parent plan: 1/2 steps done"),
        "{delivered}"
    );
}

fn checkpoint_test_session() -> SessionRuntime {
    SessionRuntime::from_row(vikram_store::SessionRow {
        id: SessionId::generate(),
        title: "calibration".to_owned(),
        cwd: std::path::PathBuf::from("/tmp"),
        model: None,
        bot: None,
        created_ms: 0,
        updated_ms: 0,
        status: "active".to_owned(),
        project_id: None,
        title_source: "generic".to_owned(),
        title_status: "ready".to_owned(),
        parent_session: None,
        forked_from: None,
    })
}

#[test]
fn a_session_checkpoint_round_trips_calibration_and_anchor() {
    let calibrated = checkpoint_test_session();
    for i in 0..3 {
        calibrated.push_message(Message::user(format!("message {i}")), i + 1);
    }
    calibrated.observe_reported_usage("test-model", 100, 180, 40);
    calibrated.context.lock().unwrap().folds = 2;
    assert!(calibrated.estimator().observations() > 0);
    assert!(calibrated.anchor().is_some());

    let totals = vikram_store::UsageTotals {
        prompt_tokens: 1_234,
        completion_tokens: 567,
        cache_read_tokens: 100,
        cache_write_tokens: 50,
        ..Default::default()
    };
    let checkpoint = calibrated.checkpoint_value(&totals);
    assert_eq!(checkpoint["folds"], serde_json::json!(2));
    assert_eq!(checkpoint["anchor_messages"], serde_json::json!(3));

    // A replay at least as long as the anchor counted restores everything.
    let restored = checkpoint_test_session();
    for i in 0..5 {
        restored.push_message(Message::user(format!("restored {i}")), i + 1);
    }
    assert!(restored.apply_session_checkpoint(&checkpoint, 5));
    assert_eq!(
        restored.estimator().ratio().to_bits(),
        calibrated.estimator().ratio().to_bits(),
        "the calibrated ratio round-trips exactly"
    );
    assert_eq!(
        restored.estimator().observations(),
        calibrated.estimator().observations()
    );
    assert_eq!(restored.anchor(), calibrated.anchor());
    assert_eq!(restored.folds(), 2);
    assert_eq!(restored.token_snapshot().reported_in, Some(1_234));
    assert_eq!(restored.token_snapshot().reported_out, Some(567));

    // A shorter replay — a fold shortened the head the anchor counted — keeps
    // today's defaults rather than trusting a stale baseline.
    let shortened = checkpoint_test_session();
    assert!(!shortened.apply_session_checkpoint(&checkpoint, 2));
    assert_eq!(shortened.estimator().ratio(), 1.0);
    assert_eq!(shortened.estimator().observations(), 0);
    assert_eq!(shortened.anchor(), None);
    assert_eq!(shortened.folds(), 0);
}

#[test]
fn hydrating_applies_the_latest_session_checkpoint() {
    let calibrated = checkpoint_test_session();
    for i in 0..3 {
        calibrated.push_message(Message::user(format!("message {i}")), i + 1);
    }
    calibrated.observe_reported_usage("test-model", 100, 180, 40);
    let totals = vikram_store::UsageTotals {
        prompt_tokens: 900,
        completion_tokens: 90,
        ..Default::default()
    };
    let checkpoint = calibrated.checkpoint_value(&totals);

    let session = checkpoint_test_session();
    let mut records: Vec<vikram_contracts::JournalRecord> = (1..=3)
        .map(|seq| vikram_contracts::JournalRecord {
            seq,
            session: session.id.clone(),
            ts_ms: seq,
            kind: RecordKind::Message,
            effect: None,
            payload: serde_json::json!({"message": Message::user(format!("message {seq}"))}),
        })
        .collect();
    records.push(vikram_contracts::JournalRecord {
        seq: 4,
        session: session.id.clone(),
        ts_ms: 4,
        kind: RecordKind::Status,
        effect: None,
        payload: serde_json::json!({"session_checkpoint": checkpoint}),
    });
    hydrate_transcript(
        &session,
        records,
        std::path::Path::new("/nonexistent-vikram-test-home"),
    );
    assert_eq!(
        session.estimator().observations(),
        calibrated.estimator().observations()
    );
    assert_eq!(session.anchor(), calibrated.anchor());
    assert_eq!(session.token_snapshot().reported_in, Some(900));
}

fn seeded_session(
    handle: &RuntimeHandle,
    text: &str,
) -> (SessionId, std::sync::Arc<crate::session::SessionRuntime>) {
    let id = handle.snapshot().sessions[0].id.clone();
    let session = handle.inner.session(&id).expect("session is live");
    session.push_message(vikram_contracts::Message::user(text), 1);
    (id, session)
}

fn remember_correction(handle: &RuntimeHandle, scope: &str, value: &str) {
    let engine = handle.evolution();
    engine
        .memory
        .remember(
            vikram_evolution::MemoryLayer::User,
            scope,
            &format!("correction-test-{}", value.len()),
            value,
            vikram_evolution::KnowledgeStatus::UserStated,
            0.9,
            None,
            "test",
        )
        .expect("evolution memory accepts the entry");
}

#[tokio::test]
async fn retrieved_memory_surfaces_evolution_layered_memories() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (_id, session) = seeded_session(&handle, "check the deployment checklist again");
    remember_correction(&handle, "agent:main", "always run migrations before deploy");
    // A different agent's scope must never leak into this session's recall.
    remember_correction(&handle, "agent:other", "other agent secret note");

    let block = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text)
        .expect("the seeded correction produces a memory block");
    assert!(block.contains("always run migrations before deploy"));
    assert!(block.contains("[evolution]"));
    assert!(!block.contains("other agent secret note"));
}

#[tokio::test]
async fn retrieved_memory_does_not_double_inject_a_correction_in_both_stores() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (id, session) = seeded_session(&handle, "check the deployment checklist again");
    let shared = "deployment checklist says run migrations first";
    handle
        .inner
        .memory
        .save("deploy-notes", shared, id.as_str())
        .expect("memory store accepts the entry");
    remember_correction(&handle, "agent:main", shared);

    let block = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text)
        .expect("the shared correction produces a memory block");
    assert_eq!(
        block.matches(shared).count(),
        1,
        "the same correction text must be injected once, not once per store"
    );
}

#[tokio::test]
async fn retrieved_memory_respects_the_shared_memory_budget() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (_id, session) = seeded_session(&handle, "check the deployment checklist again");
    remember_correction(&handle, "agent:main", "always run migrations before deploy");
    handle
        .inner
        .config
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .context
        .memory_budget_tokens = 1;

    let block = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text);
    assert!(
        block
            .map(|b| !b.contains("always run migrations before deploy"))
            .unwrap_or(true),
        "a one-token budget cannot fit even the section header"
    );
}

#[tokio::test]
async fn retrieved_memory_survives_the_in_memory_evolution_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    // A directory where evolution.db belongs makes the durable open fail, so the
    // runtime falls back to an in-memory engine — recall must still be safe.
    std::fs::create_dir_all(dir.path().join("home").join("evolution.db")).unwrap();
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (_id, session) = seeded_session(&handle, "check the deployment checklist again");
    remember_correction(&handle, "agent:main", "always run migrations before deploy");

    let block = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text)
        .expect("the in-memory engine still answers recall");
    assert!(block.contains("always run migrations before deploy"));
}

#[tokio::test]
async fn retrieved_memory_surfaces_known_relations_for_the_active_identity_only() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (_id, session) = seeded_session(&handle, "what should I get mom for her birthday");

    let store = vikram_store::Store::open(&database_path()).unwrap();
    let identity = store.get_active_identity().unwrap();
    let user = identity.user.expect("bootstrapped user");
    let profile = identity.profile.expect("bootstrapped profile");
    store
        .upsert_relation(&user, &profile, "person", "Mom", now_ms())
        .unwrap();
    store
        .upsert_relation(&user, &profile, "project", "Vikram CLI", now_ms())
        .unwrap();
    let mom = store
        .get_relation(&user, &profile, "person", "Mom")
        .unwrap()
        .expect("mom was saved");
    store
        .set_relation_fact(&mom.id, "allergic_to", "shellfish", 1.0, "told", now_ms())
        .unwrap();
    // A different user's relation must never reach this identity's recall.
    let other = store.create_user("mallory", now_ms()).unwrap();
    let other_profile = store
        .create_profile(&other.id, "default", now_ms())
        .unwrap();
    store
        .upsert_relation(&other.id, &other_profile.id, "person", "Eve", now_ms())
        .unwrap();

    let block = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text)
        .expect("known relations produce a memory block");
    assert!(block.contains("Mom"), "{block}");
    assert!(block.contains("Vikram CLI"), "{block}");
    assert!(block.contains("allergic_to: shellfish"), "{block}");
    assert!(!block.contains("Eve"), "{block}");
}

#[tokio::test]
async fn a_committed_message_becomes_searchable_by_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (id, _session) = seeded_session(&handle, "morning, what is on today");
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({
            "message": Message::user("the harbour crane is rated for four tonnes")
        }),
    );
    handle.inner.journal(
        &id,
        RecordKind::Status,
        serde_json::json!({"text": "harbour thinking"}),
    );

    let store = vikram_store::Store::open(&database_path()).unwrap();
    let hits = store
        .search_session_text_filtered("harbour", None, None, None, None, 0, 10)
        .unwrap();
    let found: Vec<String> = hits.iter().map(|(s, _)| s.to_string()).collect();
    assert_eq!(found, vec![id.to_string()], "{hits:?}");
    let status_hits = store
        .search_session_text_filtered("thinking", None, None, None, None, 0, 10)
        .unwrap();
    assert!(status_hits.is_empty(), "{status_hits:?}");
}

#[tokio::test]
async fn a_fold_leaves_a_recap_that_outlives_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();
    let session = handle.inner.session(&id).expect("session is live");
    for i in 0..40_u64 {
        session.push_message(
            Message::user(format!(
                "step {i}: rerun the harbour crane calibration and verify the load charts"
            )),
            i + 1,
        );
    }
    handle.compact_now(&id).expect("a long transcript folds");

    let key = format!("session recap {id}");
    // The recap must never land in `global`, which every session recalls: that would leak
    // this session's summary into other users' contexts. It belongs on the owning user's
    // shelf (bootstrapped by `Runtime::start`), found through the active identity.
    assert!(
        handle.inner.memory.get(&key, "global").unwrap().is_none(),
        "the fold recap must not be saved to the shared global scope"
    );
    let user = handle
        .inner
        .store
        .get_active_identity()
        .unwrap()
        .user
        .expect("bootstrapped user");
    let user_scope = crate::memory::user_scope(user.as_str()).unwrap();
    let recap = handle
        .inner
        .memory
        .get(&key, &user_scope)
        .unwrap()
        .expect("the fold is remembered on the owning user's shelf");
    assert!(recap.contains("VIKRAM context summary"), "{recap}");
}

#[tokio::test]
async fn a_fold_reattaches_recent_files_and_drift_rebuilds_or_clears() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let file = dir.path().join("note.txt");
    std::fs::write(&file, "post-fold slice line one\nline two\n").unwrap();
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();
    let session = handle.inner.session(&id).expect("session is live");
    assert!(
        session.post_fold_attachment().is_none(),
        "no fold yet means no attachment"
    );
    let call = vikram_contracts::ToolCall::new("fs.read", serde_json::json!({"path": "note.txt"}));
    let call_id = call.id.clone();
    session.push_message(
        vikram_contracts::Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        },
        1,
    );
    session.push_message(
        vikram_contracts::Message::tool_result(call_id, "read ok", true),
        2,
    );
    // A denied read of a path outside the workspace is not provenance: the fold
    // must neither list it nor re-read it host-side.
    let denied = vikram_contracts::ToolCall::new(
        "fs.read",
        serde_json::json!({"path": "/home/u/.ssh/id_rsa"}),
    );
    let denied_id = denied.id.clone();
    session.push_message(
        vikram_contracts::Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call: denied }],
        },
        3,
    );
    session.push_message(
        vikram_contracts::Message::tool_result(denied_id, "permission denied", false),
        4,
    );
    for i in 0..40_u64 {
        session.push_message(
            Message::user(format!(
                "step {i}: rerun the harbour crane calibration and verify the load charts fully"
            )),
            i + 2,
        );
    }
    let report = handle.compact_now(&id).expect("a long transcript folds");
    assert_eq!(report.recent_files, vec!["note.txt"], "{report:?}");
    let base = handle.inner.session_root(&id);
    let attachment = session
        .validated_post_fold(&base)
        .expect("fold attached the recent file");
    let rendered = attachment.render();
    assert!(rendered.contains("post-compact files"), "{rendered}");
    assert!(rendered.contains("note.txt"), "{rendered}");
    assert!(rendered.contains("post-fold slice line one"), "{rendered}");
    // The attachment is never journaled as a transcript message.
    let records = handle.inner.store.replay_messages(&id).unwrap();
    assert!(
        !records
            .iter()
            .any(|r| { r.payload.to_string().contains("post-fold slice line one") }),
        "post-fold slices must not enter the journal"
    );

    // Drift: the file changes, so validation rebuilds the whole attachment once.
    std::fs::write(&file, "changed after the fold\n").unwrap();
    let rebuilt = session
        .validated_post_fold(&base)
        .expect("drift rebuilds from disk");
    assert!(rebuilt.render().contains("changed after the fold"));
    assert!(!rebuilt.render().contains("post-fold slice line one"));

    // Once every attached file is gone, the rebuild is empty and the slot clears.
    std::fs::remove_file(&file).unwrap();
    assert!(session.validated_post_fold(&base).is_none());
    assert!(session.post_fold_attachment().is_none());
}

#[tokio::test]
async fn a_bot_session_recalls_its_own_bot_shelf_but_no_other_bots() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let (_id, session) =
        seeded_session(&handle, "what did we learn about harbour crane calibration");
    handle
        .inner
        .memory
        .save(
            "crane-note",
            "harbour crane calibration verified at dawn",
            "bot:recaller-bot",
        )
        .unwrap();
    handle
        .inner
        .memory
        .save(
            "other-crane-note",
            "harbour crane calibration secret belonging to another bot",
            "bot:other-bot",
        )
        .unwrap();

    // Before the session belongs to a bot, the bot shelf is not in its recall scopes.
    let before = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text)
        .unwrap_or_default();
    assert!(
        !before.contains("harbour crane calibration verified at dawn"),
        "{before}"
    );

    session.set_bot(Some(BotId::new("recaller-bot")), now_ms());
    let block = handle
        .inner
        .retrieved_memory_detailed(&session)
        .map(|(text, _)| text)
        .expect("the bot shelf produces a memory block");
    assert!(
        block.contains("harbour crane calibration verified at dawn"),
        "{block}"
    );
    assert!(
        !block.contains("belonging to another bot"),
        "another bot's shelf must never be recalled: {block}"
    );
}

#[tokio::test]
async fn a_declared_check_ctx_from_tool_context_for_reaches_the_policy_judge() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();
    // The production declared-check sites (turn verify, worker verify_command) build their
    // context here; it must carry the runtime or the check fails closed (S-4).
    let ctx = handle.inner.tool_context_for(&id);
    assert!(
        ctx.runtime.is_some(),
        "a session-bound context carries the live runtime"
    );

    let allowed = crate::tools::run_declared_check_scoped(
        "echo declared-ok",
        &ctx,
        30_000,
        &vikram_policy::CapabilityScope::unrestricted(),
    );
    assert!(allowed.ok, "{}", allowed.content);

    handle
        .allow(&id, "deny execute shell.run resource=echo *")
        .expect("deny rule saves");
    let denied = crate::tools::run_declared_check_scoped(
        "echo declared-ok",
        &ctx,
        30_000,
        &vikram_policy::CapabilityScope::unrestricted(),
    );
    assert!(!denied.ok, "{}", denied.content);
    assert!(
        denied.content.contains("refused by policy"),
        "a saved deny rule must reach the declared check through the judge: {}",
        denied.content
    );
}

fn failing_experience(i: usize) -> vikram_evolution::Experience {
    vikram_evolution::Experience {
        id: String::new(),
        timestamp_ms: 0,
        agent_id: "main".to_owned(),
        project_id: None,
        task_category: "build".to_owned(),
        user_request: format!("failing request {i}"),
        outcome: vikram_evolution::ExperienceOutcome::Failure,
        tools_used: vec!["shell".to_owned()],
        errors: vec!["boom".to_owned()],
        corrections: Vec::new(),
        feedback: None,
        reusable: false,
        sensitivity: vikram_evolution::Sensitivity::Private,
        metadata: serde_json::json!({}),
    }
}

#[tokio::test]
async fn a_refreshed_profile_shows_in_the_next_machine_line() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    // Boot spawns a self-check whose first tick fires immediately and whose pass
    // rewrites the profile row; saving a synthetic row before that refresh finishes
    // would have the pass overwrite it mid-test. Its store event is written after
    // the refresh, so seeing one means no other pass runs for an hour.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let events = handle
            .evolution()
            .store
            .list_events(Some("self-check"), 10)
            .unwrap_or_default();
        if events.iter().any(|e| e.kind == "self_check") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("the startup self-check never refreshed the profile row");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let first = handle
        .inner
        .machine_line()
        .expect("the probes can read this host");

    // Figures this host cannot produce, so the two lines cannot match by accident.
    let refreshed = vikram_evolution::mapek::HostProfile {
        cpus: 1,
        memory_total_bytes: 5 * 1024 * 1024 * 1024,
        disk_total_bytes: 9 * 1024 * 1024 * 1024,
        disk_free_bytes: 3 * 1024 * 1024 * 1024,
        failed_services: Some(7),
        default_route: false,
        captured_ms: 1_000,
    };
    handle
        .evolution()
        .mapek
        .store()
        .save_engine_record(
            "mapek.host",
            "profile",
            &serde_json::to_value(&refreshed).unwrap(),
        )
        .expect("the refreshed profile row is saved");

    let second = handle
        .inner
        .machine_line()
        .expect("the refreshed profile is readable");

    assert_ne!(
        second, first,
        "a refreshed profile must not read as the process-start one"
    );
    assert!(second.contains("1 CPUs"), "{second}");
    assert!(second.contains("7 failed services"), "{second}");
}

#[tokio::test]
async fn self_check_reports_unverified_health_on_a_fresh_store() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    let report = handle
        .inner
        .run_self_check(true)
        .await
        .expect("a fresh store still answers the read-only probes");
    assert_eq!(report.status, vikram_evolution::HealthStatus::Unknown);
    assert!(
        report.opportunities.is_empty(),
        "no fabricated opportunities on an empty store"
    );
    assert!(
        report
            .opportunity_note
            .as_deref()
            .is_some_and(|n| n.contains("no improvement opportunities")),
        "the scan explains why the list is empty"
    );
}

#[tokio::test]
async fn self_check_surfaces_recorded_failures_as_a_warn_notice() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    {
        let engine = handle.evolution();
        for i in 0..vikram_evolution::MIN_SAMPLE {
            engine
                .experience
                .record(failing_experience(i))
                .expect("experience records");
        }
    }
    let mut events = handle.events();

    let report = handle
        .inner
        .run_self_check(true)
        .await
        .expect("recorded failures are still readable");
    assert_eq!(report.status, vikram_evolution::HealthStatus::Unhealthy);
    assert!(
        !report.opportunities.is_empty(),
        "failing 'build' experiences must produce an opportunity"
    );

    handle.inner.emit_self_check(report);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut warn = None;
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await
        else {
            continue;
        };
        if let RuntimeEvent::Notice { level, text } = event
            && level == NoticeLevel::Warn
            && text.contains("self-check")
        {
            warn = Some(text);
            break;
        }
    }
    assert!(
        warn.is_some(),
        "unhealthy findings must surface as a Warn notice"
    );
}

#[tokio::test]
async fn self_check_tracks_an_execution_for_the_top_opportunity() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    {
        let engine = handle.evolution();
        for i in 0..vikram_evolution::MIN_SAMPLE {
            engine
                .experience
                .record(failing_experience(i))
                .expect("experience records");
        }
    }

    let report = handle
        .inner
        .run_self_check(true)
        .await
        .expect("recorded failures are still readable");
    assert_eq!(report.improvement_executions, 1);
    assert!(!report.opportunities.is_empty());
    {
        let engine = handle.evolution();
        let history = engine.self_improvement.get_improvement_history();
        assert_eq!(history.len(), 1, "the scan tracked one execution");
        let execution = &history[0];
        assert!(
            report
                .opportunities
                .iter()
                .any(|o| o.id == execution.opportunity_id),
            "the execution links back to a scanned opportunity"
        );
        assert_eq!(
            execution.status,
            vikram_evolution::ExecutionStatus::Completed
        );
        assert!(
            execution.steps.len() > 1,
            "an analysis report records the steps it actually ran"
        );
        assert!(
            execution.steps.iter().all(|s| s.output.is_some()),
            "every executed step carries the output its work produced"
        );
        assert!(
            execution
                .outcome
                .as_deref()
                .unwrap_or_default()
                .contains("no automated change applied"),
            "the record must not claim an automated change ran"
        );
    }

    // A second scan over the same evidence must not duplicate the record.
    let report = handle
        .inner
        .run_self_check(true)
        .await
        .expect("the check is repeatable");
    assert_eq!(report.improvement_executions, 0);
    assert_eq!(
        handle
            .evolution()
            .self_improvement
            .get_improvement_history()
            .len(),
        1
    );
}

#[tokio::test]
async fn self_check_interval_fires_and_cannot_be_scheduled_twice() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start_with_self_check_interval(
        config_for(dir.path()),
        std::time::Duration::from_millis(15),
    )
    .await
    .unwrap();
    let handle = runtime.handle();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    while handle.inner.self_check_ticks.load(Ordering::SeqCst) < 3 {
        if tokio::time::Instant::now() >= deadline {
            panic!("the self-check interval never fired");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        !handle
            .inner
            .spawn_self_check(std::time::Duration::from_millis(1)),
        "boot already scheduled the check; a second spawn must be refused"
    );

    // The durable trail proves a tick actually ran the store probes, not just the counter.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let events = handle
            .evolution()
            .store
            .list_events(Some("self-check"), 10)
            .unwrap_or_default();
        if events.iter().any(|e| e.kind == "self_check") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("no self_check event reached the evolution store");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn shutdown_stops_the_self_check_loop() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start_with_self_check_interval(
        config_for(dir.path()),
        std::time::Duration::from_millis(10),
    )
    .await
    .unwrap();
    let handle = runtime.handle();

    wait_for_ticks(&handle, 1).await;
    runtime.shutdown();
    assert!(handle.inner.shutdown.load(Ordering::SeqCst));

    // A tick already in flight may finish, but the interval must never start another one.
    // Waiting before sampling keeps a tick that passed the flag check just before shutdown
    // from making the comparison race.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let stopped_at = handle.inner.self_check_ticks.load(Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        handle.inner.self_check_ticks.load(Ordering::SeqCst),
        stopped_at,
        "the self-check kept ticking after shutdown"
    );
}

#[tokio::test]
async fn self_check_recovers_a_poisoned_evolution_lock() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();

    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = handle.evolution();
        panic!("poison the evolution lock on purpose");
    }))
    .is_err();
    assert!(poisoned, "the test must actually poison the mutex");

    let report = handle
        .inner
        .run_self_check(false)
        .await
        .expect("a poisoned lock is recovered, not a check failure");
    assert_eq!(report.status, vikram_evolution::HealthStatus::Unknown);
    assert!(report.opportunity_note.is_none(), "no scan was asked for");
}

fn mapek_cycle_count(handle: &RuntimeHandle) -> u64 {
    handle
        .evolution()
        .store
        .list_engine_records("mapek.state")
        .unwrap_or_default()
        .into_iter()
        .find(|(id, _)| id == "state")
        .and_then(|(_, payload)| payload.get("cycle_count").and_then(|v| v.as_u64()))
        .unwrap_or(0)
}

fn cycle_stamp(handle: &RuntimeHandle) -> Option<u64> {
    handle
        .evolution()
        .store
        .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
        .unwrap_or_default()
        .into_iter()
        .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
        .and_then(|(_, payload)| payload.get("last_run_ms").and_then(|v| v.as_u64()))
}

async fn wait_for_ticks(handle: &RuntimeHandle, ticks: u64) {
    // A tick now probes the host (routing table, a connect to the gateway, df, systemctl), so one
    // tick can take seconds. The deadline is generous on purpose: this asserts that ticks happen,
    // not how fast the host answers.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    while handle.inner.self_check_ticks.load(Ordering::SeqCst) < ticks {
        if tokio::time::Instant::now() >= deadline {
            panic!("the self-check interval never fired");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn scheduled_evolution_cycle_never_runs_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start_with_self_check_interval(
        config_for(dir.path()),
        std::time::Duration::from_millis(15),
    )
    .await
    .unwrap();
    let handle = runtime.handle();

    wait_for_ticks(&handle, 5).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(mapek_cycle_count(&handle), 0, "auto_cycle defaults off");
    assert!(cycle_stamp(&handle).is_none());
}

#[tokio::test]
async fn scheduled_evolution_cycle_runs_once_per_interval() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let mut config = config_for(dir.path());
    config.evolution.auto_cycle = true;
    config.evolution.cycle_interval_hours = 24;
    let runtime =
        Runtime::start_with_self_check_interval(config, std::time::Duration::from_millis(15))
            .await
            .unwrap();
    let handle = runtime.handle();

    // The first tick has no stamp, so it is due; every later tick inside the
    // 24h interval must dedup against the durable record.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while mapek_cycle_count(&handle) == 0 {
        if tokio::time::Instant::now() >= deadline {
            panic!("the scheduled cycle never ran");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    wait_for_ticks(&handle, 6).await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(
        mapek_cycle_count(&handle),
        1,
        "ticks inside the interval must not re-run the cycle"
    );
    assert!(cycle_stamp(&handle).is_some());
    {
        let engine = handle.evolution();
        let payload = engine
            .store
            .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
            .unwrap()
            .into_iter()
            .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
            .map(|(_, payload)| payload)
            .expect("the cycle stamp");
        assert!(
            payload.get("adaptations_run").is_some(),
            "the scheduled cycle records its self-adaptation pass"
        );
        assert!(
            payload
                .get("self_model_version")
                .and_then(|v| v.as_u64())
                .is_some_and(|v| v >= 1),
            "the scheduled cycle refreshes the persisted self-model"
        );
    }

    // Age the stamp past the interval: the next tick is due again, once.
    {
        let engine = handle.evolution();
        let stale = vikram_evolution::now_ms() - 25 * HOUR_MS;
        engine
            .store
            .save_engine_record(
                EVOLUTION_CYCLE_NAMESPACE,
                EVOLUTION_CYCLE_ID,
                &serde_json::json!({ "last_run_ms": stale }),
            )
            .unwrap();
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while mapek_cycle_count(&handle) < 2 {
        if tokio::time::Instant::now() >= deadline {
            panic!("an elapsed interval never re-ran the cycle");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(mapek_cycle_count(&handle), 2);
}

#[tokio::test]
async fn scheduled_cycle_benchmark_failures_do_not_fail_the_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let mut config = config_for(dir.path());
    config.evolution.auto_cycle = true;
    config.evolution.auto_benchmark = true;
    config.evolution.cycle_interval_hours = 0;
    let runtime =
        Runtime::start_with_self_check_interval(config, std::time::Duration::from_millis(15))
            .await
            .unwrap();
    let handle = runtime.handle();

    // A decodable benchmark record the engine did not load at boot: the run
    // fails inside `run_benchmark`, which must be counted, not fatal.
    {
        let engine = handle.evolution();
        let benchmark = vikram_evolution::EvaluationBenchmark {
            id: "bench-unknown".to_owned(),
            name: "unknown".to_owned(),
            description: "recorded after boot".to_owned(),
            task_type: "build".to_owned(),
            expected_metrics: vikram_evolution::PerformanceMetrics {
                task_completion_rate: 0.0,
                task_correctness: 0.0,
                tool_success_rate: 0.0,
                model_performance: 0.0,
                agent_performance: 0.0,
                execution_time_ms: 0,
                token_consumption: 0,
                resource_consumption: 0.0,
                failure_rate: 0.0,
                recovery_rate: 0.0,
                regression_rate: 0.0,
                user_corrections: 0,
                skill_effectiveness: 0.0,
            },
            created_ms: 0,
        };
        engine
            .store
            .save_engine_record(
                BENCHMARK_NAMESPACE,
                "bench-unknown",
                &serde_json::to_value(&benchmark).unwrap(),
            )
            .unwrap();
    }

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let record = handle
            .evolution()
            .store
            .list_engine_records(EVOLUTION_CYCLE_NAMESPACE)
            .unwrap_or_default()
            .into_iter()
            .find(|(id, _)| id == EVOLUTION_CYCLE_ID)
            .map(|(_, payload)| payload);
        if let Some(payload) = record
            && payload.get("benchmarks_failed").and_then(|v| v.as_u64()) == Some(1)
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("the scheduled cycle never recorded its benchmark outcome");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // `interval_hours = 0` makes every tick due, so more than one cycle may have run;
    // the stamp itself proves at least one completed past its benchmarks.
    assert!(mapek_cycle_count(&handle) >= 1, "the cycle still completed");
}

#[tokio::test]
async fn a_fork_replays_the_source_transcript_including_image_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(Some("with images".into())).unwrap();

    let message = Message {
        role: vikram_contracts::Role::User,
        blocks: vec![
            Block::Text {
                text: "what is in this screenshot".into(),
                trust: Trust::User,
            },
            Block::Image {
                source: vikram_contracts::ImageSource::data("image/png", "aGVsbG8="),
                trust: Trust::External,
            },
        ],
    };
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": message}),
    );

    let fork = handle.fork_session(&id).unwrap();
    assert_ne!(fork, id);
    let live = handle.inner.session(&fork).expect("the fork is live");
    let messages = live.messages();
    assert_eq!(messages.len(), 1, "the fork replays the copied journal");
    assert!(
        matches!(messages[0].blocks[1], Block::Image { .. }),
        "image blocks survive the journal copy and replay"
    );

    // The copied journal keeps the source's seqs, so the fork's next append continues
    // after them instead of colliding.
    let appended = handle
        .inner
        .store
        .journal()
        .append(
            &vikram_contracts::NewRecord::new(
                fork.clone(),
                RecordKind::Message,
                serde_json::json!({"message": message}),
            )
            .at(2),
        )
        .unwrap();
    assert!(
        matches!(appended, vikram_contracts::Appended::Written(2)),
        "the fork's journal re-sequences after the copied prefix"
    );
}

#[tokio::test]
async fn a_fork_is_bound_to_the_same_shared_memory_scopes() {
    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut h = 0xcbf29ce484222325u64;
        for b in bytes {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(Some("scoped".into())).unwrap();
    let fork = handle.fork_session(&id).unwrap();

    // No project row is attached, so the workspace shelf is named by the cwd hash — the
    // same derivation `learning::project_memory_scope` uses.
    let cwd = handle
        .inner
        .session(&fork)
        .unwrap()
        .cwd()
        .to_string_lossy()
        .into_owned();
    let shelf =
        crate::memory::project_scope(&format!("ws-{:016x}", fnv1a(cwd.as_bytes()))).unwrap();
    handle
        .inner
        .memory
        .save("forknote", "a fact on the project shelf", &shelf)
        .unwrap();

    let terms = vec!["forknote".to_owned()];
    let hits = handle
        .inner
        .memory
        .recall_terms(&terms, &[fork.as_str().to_owned()], 8)
        .unwrap();
    assert!(
        hits.iter()
            .any(|(scope, key, _)| scope == &shelf && key == "forknote"),
        "the fork recalls the project shelf its source would resolve to"
    );

    let other = handle.create_session(Some("unrelated".into())).unwrap();
    assert!(
        handle
            .inner
            .memory
            .recall_terms(&terms, &[other.as_str().to_owned()], 8)
            .unwrap()
            .is_empty(),
        "an unbound session cannot see the shelf"
    );
}

#[tokio::test]
async fn a_fork_does_not_inherit_the_source_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(Some("edited".into())).unwrap();

    handle
        .inner
        .store
        .record_file_change(&vikram_store::FileChangeRow {
            id: "fc-1".into(),
            session: id.clone(),
            bot: None,
            path: dir.path().join("a.txt"),
            operation: "modify".into(),
            checksum_before: None,
            checksum_after: None,
            size: None,
            checkpoint_path: None,
            ts_ms: 1,
        })
        .unwrap();

    let fork = handle.fork_session(&id).unwrap();
    assert_eq!(
        handle.inner.store.list_file_changes(&fork).unwrap().len(),
        0,
        "file changes belong to the session that made them, not the fork"
    );
    assert_eq!(
        handle.inner.store.list_file_changes(&id).unwrap().len(),
        1,
        "the source keeps its own change log"
    );
}
/// The fold is the runtime rewriting its own history, so which author wrote it has to be
/// observable: a model that answers becomes the summary body, and the live transcript is what
/// the next request sees.
#[tokio::test]
async fn the_model_writes_the_fold_body() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let (runtime, provider) = named_runtime(dir.path(), "SUMMARY-AUTHORED-BY-THE-MODEL").await;
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    let live = handle.inner.session(&id).expect("the session exists");
    let estimator = live.estimator();
    let budget = handle.inner.context_budget(&live, &[]);
    let policy = crate::compaction::CompactionPolicy::from_config(
        &handle
            .inner
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context,
    );
    let transcript: Vec<Message> = (0..40)
        .map(|i| {
            Message::user(format!(
                "step {i}: read crates/vikram-runtime/src/turn.rs and note how the loop \
                     assembles context before every provider call, because the fold has to keep \
                     the reason this mattered to the session that is still running"
            ))
        })
        .collect();

    let (folded, report) = handle
        .inner
        .fold_once_with_model(&id, &transcript, &estimator, &budget, &policy)
        .await
        .expect("the model answered, so the fold happened");
    let summary = folded.first().expect("a fold starts with its summary");
    assert!(
        summary
            .text_body()
            .contains("SUMMARY-AUTHORED-BY-THE-MODEL"),
        "the model wrote the body, got {:?}",
        summary.text_body()
    );
    assert!(
        !provider.asked().is_empty(),
        "the summarizer was actually asked"
    );
    assert_eq!(report.folded, transcript.len() - report.kept);
    assert!(
        handle.inner.session(&id).unwrap().messages().len() < transcript.len(),
        "the live transcript was replaced by the fold"
    );
}

#[test]
fn an_mcp_call_or_a_hook_running_commit_reaches_the_operator_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(dir.path());
    let policy = builtin_policy(&config, dir.path(), PermissionMode::Ask, Vec::new());
    let requests = [
        PermissionRequest::new(
            ActionKind::Execute,
            "mcp.call",
            "remote.search",
            SideEffect::ExternalChange,
            Trust::Model,
        ),
        PermissionRequest::new(
            ActionKind::Execute,
            "mcp.call",
            "remote.drop",
            SideEffect::Destructive,
            Trust::Model,
        ),
        PermissionRequest::new(
            ActionKind::Execute,
            "git_commit",
            "git_commit all-files (git add -A)",
            SideEffect::Destructive,
            Trust::Model,
        ),
    ];
    for (req, needle) in [
        (&requests[0], "unverified"),
        (&requests[1], "unverified"),
        (&requests[2], "hook"),
    ] {
        match policy.evaluate(req) {
            Decision::RequireApproval { reason, .. } => assert!(
                reason.contains(needle),
                "`{}` must say why it asks ({needle}): {reason}",
                req.verb
            ),
            other => panic!(
                "`{}` on `{}` must ask, got {other:?}",
                req.verb, req.resource
            ),
        }
    }

    // `bypass` is the operator deciding for themselves; it is the only posture that turns the
    // prompt into permission, so a remote hint never has to be believed.
    let mcp = &requests[0];
    let posture = Posture {
        workspace_root: Some(dir.path().to_str().unwrap()),
        listed: policy.has_allow(mcp),
    };
    assert_eq!(
        PermissionMode::Bypass.resolve(policy.evaluate(mcp), mcp, posture),
        Decision::Allow
    );

    // An explicit rule the operator wrote is the other way the call stops asking.
    let listed = builtin_policy(
        &config,
        dir.path(),
        PermissionMode::Ask,
        vec![Rule::allow_scoped(
            ActionKind::Execute,
            "mcp.call",
            ResourcePattern::Any,
        )],
    );
    assert!(matches!(listed.evaluate(mcp), Decision::Allow));
}

// ---- what boot reads ---------------------------------------------------------------

/// A journal window that starts in the middle of a turn is not a transcript: it opens on a
/// result whose call is not there, or on an answer whose question is gone. The window is cut
/// back to the first message boundary instead.
#[tokio::test]
async fn the_boot_journal_window_starts_at_a_message_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let session = handle.snapshot().sessions[0].id.clone();
    for (line, role) in [
        ("first", Role::User),
        ("a1", Role::Assistant),
        ("second", Role::User),
        ("a2", Role::Assistant),
        ("third", Role::User),
        ("a3", Role::Assistant),
    ] {
        handle.inner.journal(
            &session,
            RecordKind::Message,
            serde_json::json!({"message": Message::text(role, line, Trust::Host)}),
        );
    }

    let whole = replay_boot_transcript(&handle.inner.store, &session, 6).unwrap();
    assert_eq!(
        whole.len(),
        6,
        "a journal that fits the window replays whole"
    );
    assert_eq!(whole[0].seq, 1);

    let window = replay_boot_transcript(&handle.inner.store, &session, 3).unwrap();
    assert_eq!(
        window.len(),
        2,
        "the window is cut to the last whole turn: {:?}",
        window.iter().map(|r| r.seq).collect::<Vec<_>>()
    );
    assert!(
        is_turn_opening(&window[0]),
        "the first record boot reads is the question, not an answer to one it cannot see"
    );

    let orphaned = replay_boot_transcript(&handle.inner.store, &session, 1).unwrap();
    assert_eq!(
        orphaned.len(),
        6,
        "a window with no boundary in it falls back to the whole journal rather than \
             replaying a suffix nothing can make sense of"
    );
}

/// Boot used to replay every session's whole journal in one pass, so a year of conversations
/// was read on every launch. Only the most recently used sessions are live; the rest are still
/// there and come back through `open_session`.
#[tokio::test]
async fn boot_replays_only_the_most_recently_used_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let mut created = Vec::new();
    for index in 0..(BOOT_SESSION_LIMIT + 2) {
        let id = handle
            .create_session(Some(format!("session {index}")))
            .unwrap();
        handle.submit(&id, format!("message {index}")).unwrap();
        created.push(id);
    }
    for id in &created {
        settle(&handle, id, 1).await;
    }
    drop(runtime);

    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let live: Vec<String> = handle
        .snapshot()
        .sessions
        .iter()
        .map(|session| session.id.to_string())
        .collect();
    assert_eq!(
        live.len(),
        BOOT_SESSION_LIMIT,
        "boot caps what it replays: {live:?}"
    );
    // Which session falls outside the window is a tie between sessions created in the same
    // millisecond, so the test asserts the property that matters — something was left out and
    // is still reachable — rather than naming the loser.
    let left_out = created
        .iter()
        .find(|id| !live.contains(&id.to_string()))
        .expect("the cap left more sessions than it loaded")
        .clone();
    assert!(
        handle.inner.store.get_session(&left_out).unwrap().is_some(),
        "the session boot did not replay is still on disk, not gone"
    );

    handle
        .open_session(&left_out)
        .expect("a session outside the boot window opens on demand");
    let reopened = handle
        .snapshot()
        .sessions
        .iter()
        .find(|session| session.id == left_out)
        .expect("the session is live again")
        .clone();
    assert!(
        reopened
            .messages
            .iter()
            .any(|message| message.text_body().starts_with("message ")),
        "opening it replays the transcript boot left on disk: {:?}",
        reopened
            .messages
            .iter()
            .map(Message::text_body)
            .collect::<Vec<_>>()
    );
}

/// How many provider requests carried the compaction summarizer instruction.
fn summary_calls(provider: &NamingProvider) -> usize {
    provider
        .asked()
        .iter()
        .filter(|msgs| {
            msgs.iter()
                .any(|m| m.text_body().contains("Summarise the conversation"))
        })
        .count()
}

#[tokio::test]
async fn a_fold_speculated_at_turn_end_is_applied_by_the_next_prepare() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let mut config = config_for(dir.path());
    // A wide window keeps the tool-schema overhead from swallowing the usable budget, and an
    // absolute ceiling this small makes any modest transcript fold-worthy, so the test does
    // not have to grow a real budget's worth of messages.
    config.context_window = Some(200_000);
    config.context.auto_compact_limit = Some(200);
    let provider = NamingProvider::new("the speculated summary body");
    let runtime = Runtime::start_with_provider(config, Arc::clone(&provider) as Arc<dyn Provider>)
        .await
        .expect("runtime boots with the naming provider");
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    let live = handle.inner.session(&id).unwrap();
    for i in 0..30 {
        live.push_message(
            Message::user(format!("filler message {i} with enough words to estimate")),
            now_ms(),
        );
    }

    // What `finish` does at the end of every turn.
    handle.inner.maybe_speculate_fold(&live);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let finished = handle
            .inner
            .warm_folds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|handle| handle.is_finished())
            .unwrap_or(true);
        if finished {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the speculative fold never finished"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(
        summary_calls(&provider),
        1,
        "the speculation made exactly one summarizer round-trip"
    );

    // The next context build collects it: no second provider call, and the fold lands.
    let turn = TurnId::new("turn-after-speculation");
    let (transcript, _) = handle
        .inner
        .prepare_context_with_model(&live, &[], &turn)
        .await;
    assert!(
        transcript.len() < 30,
        "the transcript folded: {} messages remain",
        transcript.len()
    );
    assert!(crate::compaction::is_compaction_summary(&transcript[0]));
    assert!(
        transcript[0]
            .text_body()
            .contains("the speculated summary body"),
        "the warm fold carried the provider's own summary: {}",
        transcript[0].text_body()
    );
    assert!(
        handle
            .inner
            .warm_folds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .is_none(),
        "a consumed warm fold is never applied twice"
    );
    assert_eq!(
        summary_calls(&provider),
        1,
        "the apply path did not pay for a second summarizer call"
    );
}

/// The with-estimates entry point is a pricing shortcut, not a behaviour change: on a
/// transcript that triggers neither a fold nor a prune, it returns exactly what the
/// plain entry point returns, writes no fold to the journal, and a mismatched
/// estimates slice falls back to the plain path's answer.
#[tokio::test]
async fn prepare_with_estimates_matches_prepare_on_a_transcript_that_does_not_fold() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    // A wide window keeps the transcript far from the fold trigger (the default
    // assumed window plus tool-schema overhead would fold even this short a
    // transcript), while 30 messages still exceed `keep_recent`, so the prune
    // entry check runs on every call.
    let mut config = config_for(dir.path());
    config.context_window = Some(200_000);
    let runtime = Runtime::start(config).await.unwrap();
    let handle = runtime.handle();
    let id = handle.create_session(None).unwrap();
    let live = handle.inner.session(&id).unwrap();
    for i in 0..30 {
        live.push_message(
            Message::user(format!("filler message {i} with enough words to estimate")),
            now_ms(),
        );
    }
    let seeded = live.messages();
    let compaction_records = |handle: &RuntimeHandle| {
        handle
            .inner
            .store
            .replay_messages(&id)
            .unwrap()
            .iter()
            .filter(|record| record.kind == RecordKind::Compaction)
            .count()
    };
    assert_eq!(compaction_records(&handle), 0, "no fold journalled yet");

    let estimator = live.estimator();
    let estimates: Vec<u64> = seeded
        .iter()
        .map(|message| estimator.estimate_message(message))
        .collect();

    let (plain, plain_budget) = handle
        .inner
        .prepare_context_with_model(&live, &[], &TurnId::new("turn-plain"))
        .await;
    let (with_estimates, with_budget, with_unchanged) = handle
        .inner
        .prepare_context_with_model_with_estimates(
            &live,
            &[],
            &TurnId::new("turn-with-estimates"),
            &estimates,
        )
        .await;
    let (fallback, fallback_budget, fallback_unchanged) = handle
        .inner
        .prepare_context_with_model_with_estimates(&live, &[], &TurnId::new("turn-fallback"), &[])
        .await;

    assert!(
        with_unchanged,
        "no fold and no prune: prepare reports the transcript unchanged"
    );
    assert!(
        fallback_unchanged,
        "a mismatched estimates slice still reports the transcript unchanged"
    );
    assert_eq!(with_estimates, plain);
    assert_eq!(with_budget, plain_budget);
    assert_eq!(fallback, plain);
    assert_eq!(fallback_budget, plain_budget);
    assert_eq!(plain, seeded, "no fold and no prune rewrote the transcript");
    assert_eq!(live.messages(), seeded, "the live transcript is untouched");
    assert_eq!(
        compaction_records(&handle),
        0,
        "neither entry point journalled a fold"
    );
}

fn write_skill_file(root: &std::path::Path, name: &str) {
    let dir = root.join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {name} skill\n---\n# {name}\nBody.\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn snapshot_skills_come_from_the_cached_catalogue() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    write_skill_file(&workspace, "beta");
    let runtime = Runtime::start(config_for(&workspace)).await.unwrap();
    let handle = runtime.handle();

    let snapshot = handle.snapshot();
    assert!(
        snapshot.skills.iter().any(|name| name == "beta"),
        "snapshot lists the discovered skill: {:?}",
        snapshot.skills
    );
    let persona = handle.inner.active_persona_skills();
    let catalog_names: Vec<String> = handle
        .inner
        .skill_catalog(persona.as_ref().map(|(slug, kind)| (slug.as_str(), *kind)))
        .registry
        .skills()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(snapshot.skills, catalog_names);

    write_skill_file(&handle.inner.workspace_root, "gamma");
    let within_ttl = handle.snapshot();
    assert_eq!(
        within_ttl.skills, catalog_names,
        "a skill added within the fingerprint TTL is not in the snapshot yet: the cached \
         catalogue answers, not a fresh discovery walk"
    );
    assert!(!within_ttl.skills.iter().any(|name| name == "gamma"));
    assert!(
        SkillRegistry::for_workspace(&handle.inner.workspace_root)
            .skills()
            .iter()
            .any(|s| s.name == "gamma"),
        "control: an uncached discovery would already see gamma, so the assertion above \
         discriminates the cache path from the old walk"
    );
}

#[test]
fn resume_tail_classification_reads_the_repaired_tail() {
    let call = vikram_contracts::ToolCall::new("fs.read", serde_json::json!({}));
    let result = Message::tool_result(call.id.clone(), "file body", true);
    let repaired_orphan = Message::tool_result(
        call.id.clone(),
        "the run ended before this call finished",
        false,
    );
    let assistant_call = Message {
        role: Role::Assistant,
        blocks: vec![Block::ToolCall { call }],
    };
    let user = Message::user("read the file");

    assert_eq!(classify_resume_tail(&[]), ResumeTail::Completed);
    assert_eq!(
        classify_resume_tail(std::slice::from_ref(&user)),
        ResumeTail::InterruptedPrompt
    );
    assert_eq!(
        classify_resume_tail(&[
            user.clone(),
            Message::text(Role::Assistant, "done", Trust::Host),
        ]),
        ResumeTail::Completed
    );
    assert_eq!(
        classify_resume_tail(&[user.clone(), assistant_call.clone(), result.clone()]),
        ResumeTail::InterruptedTurn
    );
    assert_eq!(
        classify_resume_tail(&[user.clone(), assistant_call.clone(), repaired_orphan]),
        ResumeTail::InterruptedTurn
    );
    assert_eq!(
        classify_resume_tail(&[
            user.clone(),
            assistant_call,
            result,
            Message::system(INTERRUPTED_TURN_CONTINUATION),
        ]),
        ResumeTail::Completed
    );
    assert_eq!(
        classify_resume_tail(&[
            user,
            Message::tool_result(vikram_contracts::ToolCallId::generate(), "ok", true,),
            Message::text(Role::Assistant, "done", Trust::Host),
        ]),
        ResumeTail::Completed,
        "an assistant answer after its tool results is a finished turn"
    );
}

fn classification_count(handle: &RuntimeHandle, session: &SessionId, kind: &str) -> usize {
    handle
        .inner
        .store
        .replay_messages(session)
        .unwrap()
        .iter()
        .filter(|record| {
            record.kind == RecordKind::Status
                && record.payload.get("kind").and_then(|v| v.as_str()) == Some(kind)
        })
        .count()
}

fn continuation_count(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|message| {
            message.role == Role::System && message.text_body() == INTERRUPTED_TURN_CONTINUATION
        })
        .count()
}

#[tokio::test]
async fn boot_after_a_mid_turn_death_adds_one_continuation_note() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();

    let call = vikram_contracts::ToolCall::new("fs.write", serde_json::json!({"path": "x"}));
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": Message::user("write the file")}),
    );
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call: call.clone() }],
        }}),
    );
    handle.inner.journal(
        &id,
        RecordKind::ToolCall,
        serde_json::json!({"call": call.id.as_str(), "name": "fs.write", "arguments": {"path": "x"}}),
    );
    drop(handle);
    drop(runtime);

    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let live = handle.inner.session(&id).expect("the session restores");
    let messages = live.messages();
    assert_eq!(
        continuation_count(&messages),
        1,
        "exactly one continuation note"
    );
    let last = messages.last().expect("a transcript");
    assert_eq!(last.role, Role::System);
    assert_eq!(last.text_body(), INTERRUPTED_TURN_CONTINUATION);
    let repaired = &messages[messages.len() - 2];
    assert!(
        repaired.blocks.iter().any(|block| matches!(
            block,
            Block::ToolResult { content, .. } if content == "the run ended before this call finished"
        )),
        "the orphaned call was repaired before classification: {repaired:?}"
    );
    assert_eq!(classification_count(&handle, &id, "interrupted_turn"), 1);
    drop(handle);
    drop(runtime);

    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let live = handle
        .inner
        .session(&id)
        .expect("the session restores again");
    assert_eq!(
        continuation_count(&live.messages()),
        1,
        "a second boot over the same tail still adds the note only once to its transcript"
    );
    assert_eq!(
        classification_count(&handle, &id, "interrupted_turn"),
        1,
        "and does not journal the same classification again"
    );
}

#[tokio::test]
async fn boot_after_an_unanswered_prompt_fabricates_no_message() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": Message::user("a prompt nobody answered")}),
    );
    drop(handle);
    drop(runtime);

    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let live = handle.inner.session(&id).expect("the session restores");
    assert_eq!(
        live.messages(),
        vec![Message::user("a prompt nobody answered")],
        "no fabricated user or system message follows the unanswered prompt"
    );
    assert_eq!(classification_count(&handle, &id, "interrupted_prompt"), 1);
}

#[tokio::test]
async fn boot_after_a_completed_turn_appends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": Message::user("say done")}),
    );
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": Message::text(Role::Assistant, "done", Trust::Host)}),
    );
    drop(handle);
    drop(runtime);

    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let live = handle.inner.session(&id).expect("the session restores");
    assert_eq!(
        live.messages(),
        vec![
            Message::user("say done"),
            Message::text(Role::Assistant, "done", Trust::Host),
        ],
        "a completed tail is left exactly as journaled"
    );
    assert_eq!(classification_count(&handle, &id, "interrupted_turn"), 0);
    assert_eq!(classification_count(&handle, &id, "interrupted_prompt"), 0);
}

#[tokio::test]
async fn opening_a_session_with_an_unanswered_prompt_emits_a_warning_notice() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let id = handle.snapshot().sessions[0].id.clone();
    handle.inner.journal(
        &id,
        RecordKind::Message,
        serde_json::json!({"message": Message::user("never answered")}),
    );
    handle.close_session(&id).unwrap();
    let mut events = handle.events();
    handle.open_session(&id).unwrap();

    let mut saw_notice = false;
    for _ in 0..20 {
        match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
            Ok(Ok(RuntimeEvent::Notice { level, text })) => {
                if level == NoticeLevel::Warn
                    && text.contains(&id.to_string())
                    && text.contains("interrupted before its last prompt")
                {
                    saw_notice = true;
                    break;
                }
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(
        saw_notice,
        "the unanswered prompt surfaces as a warning notice"
    );
    let live = handle.inner.session(&id).expect("the session is live");
    assert_eq!(live.messages(), vec![Message::user("never answered")]);
    assert_eq!(classification_count(&handle, &id, "interrupted_prompt"), 1);
}
