use ed25519_dalek::SigningKey;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use vikram_kernel::{CapabilityLease, KernelStore, LcmNodeRecord, now_ms};
use vikram_loop::{
    ChatMessage, CompletionRequest, FileStampTracker, LoopHook, PathLockTable, Tool, ToolCall,
    ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry, TurnPolicyConfig,
    TurnPolicyState,
};
use vikram_sandbox::SandboxProfile;
use vikram_tools::{
    BashVerdict, HookDecision, HookPoint6, PluginCatalog, PluginError, PluginManifest, SkillLoader,
    WasmPluginHost, analyze_command, looks_like_passing_test_command, register_core_tools,
    sign_manifest,
};

async fn make_ctx(ws: &TempDir, lease: CapabilityLease) -> ToolContext {
    let store = KernelStore::open_in_memory().await.unwrap();
    ToolContext {
        session_id: "test-session".to_owned(),
        step_seq: 1,
        workspace_root: ws.path().to_path_buf(),
        cancel: CancellationToken::new(),
        store,
        locks: Arc::new(PathLockTable::new()),
        stamps: Arc::new(FileStampTracker::new()),
        lease,
        pre_approved: false,
    }
}

fn default_lease(ws: &TempDir) -> CapabilityLease {
    CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2)
}

#[tokio::test]
async fn fs_tools_atomic_writes_stale_rejection_sorted_lock_and_lease_denial() {
    let ws = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, true, SandboxProfile::Off);

    let ctx = make_ctx(&ws, default_lease(&ws)).await;
    let fs_write = registry.get("fs.write").unwrap();
    let fs_read = registry.get("fs.read").unwrap();
    let fs_edit = registry.get("fs.edit").unwrap();
    let fs_patch = registry.get("fs.patch").unwrap();

    // 1. New file write succeeds atomically.
    let out = fs_write
        .execute(
            serde_json::json!({
                "path": "src/a.txt",
                "content": "alpha\nbeta\ngamma\n"
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(out.edited_paths.len(), 1);

    // 2. Overwrite fails if externally modified without re-reading (stale FileStamp).
    let file_a = ws.path().join("src/a.txt");
    std::fs::write(&file_a, b"external change\n").unwrap();
    let stale_err = fs_write
        .execute(
            serde_json::json!({
                "path": "src/a.txt",
                "content": "overwrite"
            }),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(stale_err, ToolError::ExecutionFailed(_)));

    // 3. Re-read refreshes stamp and formats lines.
    let read_out = fs_read
        .execute(
            serde_json::json!({ "path": "src/a.txt", "offset": 1, "limit": 10 }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(read_out.text, "L1: external change");

    // 4. fs.edit rejects 0 matches and >1 matches, succeeds on unique match.
    let zero_err = fs_edit
        .execute(
            serde_json::json!({
                "path": "src/a.txt",
                "target": "missing",
                "replacement": "x"
            }),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(zero_err, ToolError::ExecutionFailed(_)));

    fs_write
        .execute(
            serde_json::json!({
                "path": "src/b.txt",
                "content": "dup\ndup\n"
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    let multi_err = fs_edit
        .execute(
            serde_json::json!({
                "path": "src/b.txt",
                "target": "dup",
                "replacement": "unique"
            }),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(multi_err, ToolError::ExecutionFailed(_)));

    fs_edit
        .execute(
            serde_json::json!({
                "path": "src/a.txt",
                "target": "external change",
                "replacement": "edited a"
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "edited a\n");

    // 5. fs.patch applies multi-file edits (even reverse-ordered paths) atomically via sorted locks.
    fs_write
        .execute(
            serde_json::json!({ "path": "src/c.txt", "content": "hello c\n" }),
            ctx.clone(),
        )
        .await
        .unwrap();
    let patch_out = fs_patch
        .execute(
            serde_json::json!({
                "edits": [
                    { "path": "src/c.txt", "target": "hello c", "replacement": "patched c" },
                    { "path": "src/a.txt", "target": "edited a", "replacement": "patched a" }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(patch_out.edited_paths.len(), 2);
    assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "patched a\n");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("src/c.txt")).unwrap(),
        "patched c\n"
    );

    // 6. CapabilityLease denies writes outside writable root & workspace escapes.
    let outside_file = outside.path().join("escape.txt");
    let escape_err = fs_write
        .execute(
            serde_json::json!({
                "path": outside_file.display().to_string(),
                "content": "nope"
            }),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(escape_err, ToolError::CapabilityDenied(_)));

    let sub_root = ws.path().join("allowed_only");
    std::fs::create_dir_all(&sub_root).unwrap();
    let narrow_lease = CapabilityLease::new_root(0, u64::MAX, None, vec![sub_root], false, 1);
    let narrow_ctx = make_ctx(&ws, narrow_lease).await;
    let denied = fs_write
        .execute(
            serde_json::json!({
                "path": "src/denied.txt",
                "content": "blocked"
            }),
            narrow_ctx,
        )
        .await
        .unwrap_err();
    assert!(matches!(denied, ToolError::CapabilityDenied(_)));
}

#[tokio::test]
async fn search_glob_and_grep_respect_gitignore() {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();
    std::fs::create_dir_all(ws.path().join("ignored_dir")).unwrap();

    std::fs::write(
        ws.path().join("src/main.rs"),
        "fn main() {\n    println!(\"needle\");\n}\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join("ignored_dir/secret.rs"),
        "fn secret() { /* needle */ }\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("app.log"), "needle in log\n").unwrap();

    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    let glob_tool = registry.get("search.glob").unwrap();
    let glob_out = glob_tool
        .execute(serde_json::json!({ "pattern": "**/*.rs" }), ctx.clone())
        .await
        .unwrap();
    assert_eq!(glob_out.text.trim(), "src/main.rs");

    let grep_tool = registry.get("search.grep").unwrap();
    let grep_out = grep_tool
        .execute(serde_json::json!({ "pattern": "needle" }), ctx)
        .await
        .unwrap();
    assert!(grep_out.text.contains("src/main.rs:2:"));
    assert!(!grep_out.text.contains("ignored_dir"));
    assert!(!grep_out.text.contains("app.log"));
}

#[test]
fn bash_ast_fail_closed_corpus() {
    let ws = TempDir::new().unwrap();
    let lease = default_lease(&ws);

    assert!(matches!(
        analyze_command("echo $(rm -rf /)", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("echo `whoami`", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cat .git/hooks/pre-commit", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cat ../escape", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cat ~/.ssh/id_rsa", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cat .env", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cargo test || true", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cargo test; true", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cat <(ls)", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("eval 'echo hi'", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("source ./env.sh", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command(". ./env.sh", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("cat .git/config.worktree", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert!(matches!(
        analyze_command("echo x > ../outside.txt", ws.path(), &lease),
        BashVerdict::Deny { .. }
    ));
    assert_eq!(
        analyze_command("echo hi > out.txt", ws.path(), &lease),
        BashVerdict::WorkspaceMutation {
            paths: vec![std::fs::canonicalize(ws.path()).unwrap().join("out.txt")]
        }
    );

    let ws_canon = std::fs::canonicalize(ws.path()).unwrap();
    assert_eq!(
        analyze_command("cargo test", ws.path(), &lease),
        BashVerdict::WorkspaceMutation {
            paths: vec![ws_canon.clone()]
        }
    );
    assert_eq!(
        analyze_command("cargo test 2>&1", ws.path(), &lease),
        BashVerdict::WorkspaceMutation {
            paths: vec![ws_canon]
        }
    );
    assert!(looks_like_passing_test_command("cargo test", 0));
    assert!(!looks_like_passing_test_command("cargo test", 1));
    assert!(!looks_like_passing_test_command("cargo test || true", 0));
    assert!(!looks_like_passing_test_command("cargo test; true", 0));
}

#[test]
fn bash_ast_gate6_redirects_globs_flags_and_runner_reclassification() {
    let ws = TempDir::new().unwrap();
    let lease = default_lease(&ws);
    let ws_canon = std::fs::canonicalize(ws.path()).unwrap();

    for cmd in [
        "cat < $HOME/secret",
        "echo pwn > $TARGET",
        "cat > .env*",
        "cat < .e?v",
        "cat .env*",
        "cat .env.local",
        "cat .e?v",
        "cat .git/hook*",
        "cat .git/con*",
        "cat .ssh/id_*",
        "cat .*",
    ] {
        assert!(
            matches!(
                analyze_command(cmd, ws.path(), &lease),
                BashVerdict::Deny { .. }
            ),
            "expected Deny for `{cmd}`, got {:?}",
            analyze_command(cmd, ws.path(), &lease)
        );
    }

    for cmd in [
        "fd -x rm {}",
        "fd -X echo",
        "fd --exec-batch echo",
        "rg --pre ./script needle",
        "sort -o out.txt input.txt",
        "sort --output=out.txt input.txt",
    ] {
        assert!(
            matches!(
                analyze_command(cmd, ws.path(), &lease),
                BashVerdict::RequireApproval { .. }
            ),
            "expected RequireApproval for `{cmd}`, got {:?}",
            analyze_command(cmd, ws.path(), &lease)
        );
    }

    for cmd in [
        "cargo test",
        "cargo check",
        "cargo clippy",
        "cargo doc",
        "go test ./...",
        "npm test",
        "pytest",
        "jest",
        "rustc main.rs",
    ] {
        assert_eq!(
            analyze_command(cmd, ws.path(), &lease),
            BashVerdict::WorkspaceMutation {
                paths: vec![ws_canon.clone()]
            },
            "expected WorkspaceMutation for `{cmd}`"
        );
    }

    for cmd in [
        "cargo metadata",
        "ls *.rs",
        "ls src",
        "git status",
        "rg needle src",
    ] {
        assert_eq!(
            analyze_command(cmd, ws.path(), &lease),
            BashVerdict::ReadOnly,
            "expected ReadOnly for `{cmd}`, got {:?}",
            analyze_command(cmd, ws.path(), &lease)
        );
    }
}

#[tokio::test]
async fn shell_run_instant_cancellation_under_300ms() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let shell_tool = registry.get("shell.run").unwrap();

    let ctx = make_ctx(&ws, default_lease(&ws)).await;
    let cancel = ctx.cancel.clone();

    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
    });

    let started = Instant::now();
    let res = shell_tool
        .execute(serde_json::json!({ "command": "sleep 30" }), ctx)
        .await;
    let elapsed = started.elapsed();
    let _ = cancel_task.await;

    assert!(matches!(res, Err(ToolError::Cancelled)));
    assert!(
        elapsed < Duration::from_millis(300),
        "cancellation took {:?}, expected <300ms",
        elapsed
    );
}

#[tokio::test]
async fn output_read_and_plan_update_persist_in_kernel_store() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    let uri = ctx
        .store
        .put_artifact(b"line one\nERR: first\nline three\nERR: second\nline five\n")
        .await
        .unwrap();

    let output_read = registry.get("output.read").unwrap();
    let read_out = output_read
        .execute(
            serde_json::json!({
                "uri": uri,
                "find": "ERR:.*",
                "offset": 2,
                "limit": 1
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(read_out.text, "L4: ERR: second");

    let plan_update = registry.get("plan.update").unwrap();
    let plan_out = plan_update
        .execute(
            serde_json::json!({
                "steps": [
                    { "id": "s1", "title": "Read code", "status": "done" },
                    { "id": "s2", "title": "Write tests", "status": "in_progress" }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(!plan_out.is_error);
    assert!(plan_out.text.contains("[done] s1: Read code"));
    assert!(plan_out.text.contains("[in_progress] s2: Write tests"));

    let tuples = ctx
        .store
        .query_tuples("plans", Some("plan"), now_ms())
        .await
        .unwrap();
    assert_eq!(tuples.len(), 1);
    assert_eq!(tuples[0].space, "plans");
    assert_eq!(tuples[0].id, "plan-test-session");
    assert_eq!(tuples[0].payload["steps"][0]["id"], "s1");
    assert_eq!(tuples[0].payload["steps"][1]["status"], "in_progress");

    // A steps-only update must not create the plan document tuple.
    let docs = ctx
        .store
        .query_tuples("plans", Some("plan_doc"), now_ms())
        .await
        .unwrap();
    assert!(docs.is_empty());
}

const PLAN_TTL_MS_FOR_TEST: u64 = 24 * 60 * 60 * 1_000;

#[tokio::test]
async fn plan_update_document_only_stores_plan_doc_without_touching_checklist() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let ctx = make_ctx(&ws, default_lease(&ws)).await;
    let plan_update = registry.get("plan.update").unwrap();

    let document = "# Plan\n\n## Scope\n- output.rs";
    let doc_out = plan_update
        .execute(
            serde_json::json!({ "document": format!("  {document}\n\n") }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(!doc_out.is_error);
    assert_eq!(
        doc_out.text,
        format!("plan document stored ({} chars)", document.chars().count())
    );

    // The checklist tuple is neither created nor required.
    let checklist = ctx
        .store
        .query_tuples("plans", Some("plan"), now_ms())
        .await
        .unwrap();
    assert!(checklist.is_empty());

    let docs = ctx
        .store
        .query_tuples("plans", Some("plan_doc"), now_ms())
        .await
        .unwrap();
    assert_eq!(docs.len(), 1);
    let doc_tuple = &docs[0];
    assert_eq!(doc_tuple.id, "plan-doc-test-session");
    assert_eq!(doc_tuple.space, "plans");
    assert_eq!(doc_tuple.kind, "plan_doc");
    assert_eq!(doc_tuple.owner, "test-session");
    assert_eq!(doc_tuple.payload["session_id"], "test-session");
    assert_eq!(doc_tuple.payload["step_seq"], 1);
    assert_eq!(doc_tuple.payload["document"], document);
    assert!(doc_tuple.payload.get("steps").is_none());
    assert!(doc_tuple.created_ms > 0);
    assert_eq!(
        doc_tuple.expires_ms,
        doc_tuple.created_ms.saturating_add(PLAN_TTL_MS_FOR_TEST)
    );
    assert!(doc_tuple.expires_ms > now_ms());
    assert!(doc_tuple.expires_ms < u64::MAX);

    // Only the document tuple lives in the plans space so far.
    let all = ctx
        .store
        .query_tuples("plans", None, now_ms())
        .await
        .unwrap();
    assert_eq!(all.len(), 1);

    // Seed a checklist, then send another document-only update.
    let steps_out = plan_update
        .execute(
            serde_json::json!({
                "steps": [
                    { "id": "s1", "title": "Read code", "status": "in_progress" }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(steps_out.text.contains("[in_progress] s1: Read code"));
    let checklist_before = ctx
        .store
        .query_tuples("plans", Some("plan"), now_ms())
        .await
        .unwrap();
    assert_eq!(checklist_before.len(), 1);
    assert_eq!(checklist_before[0].id, "plan-test-session");

    let doc_out2 = plan_update
        .execute(serde_json::json!({ "document": "# Plan v2" }), ctx.clone())
        .await
        .unwrap();
    assert_eq!(
        doc_out2.text,
        format!(
            "plan document stored ({} chars)",
            "# Plan v2".chars().count()
        )
    );

    // The checklist tuple is untouched; the document tuple is overwritten in place.
    let checklist_after = ctx
        .store
        .query_tuples("plans", Some("plan"), now_ms())
        .await
        .unwrap();
    assert_eq!(checklist_after.len(), checklist_before.len());
    assert_eq!(checklist_after[0].id, checklist_before[0].id);
    assert_eq!(checklist_after[0].payload, checklist_before[0].payload);
    assert_eq!(checklist_after[0].owner, checklist_before[0].owner);
    assert_eq!(
        checklist_after[0].created_ms,
        checklist_before[0].created_ms
    );
    assert_eq!(
        checklist_after[0].expires_ms,
        checklist_before[0].expires_ms
    );

    let docs_after = ctx
        .store
        .query_tuples("plans", Some("plan_doc"), now_ms())
        .await
        .unwrap();
    assert_eq!(docs_after.len(), 1);
    assert_eq!(docs_after[0].payload["document"], "# Plan v2");
}

#[tokio::test]
async fn plan_update_steps_and_document_stores_both_tuples() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let ctx = make_ctx(&ws, default_lease(&ws)).await;
    let plan_update = registry.get("plan.update").unwrap();

    let document = "# Plan\n\n1. Read code\n2. Write tests";
    let out = plan_update
        .execute(
            serde_json::json!({
                "steps": [
                    { "id": "s1", "title": "Read code", "status": "done" },
                    { "id": "s2", "title": "Write tests", "status": "in_progress" }
                ],
                "document": format!("{document}\n")
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(!out.is_error);
    assert!(out.text.contains("[done] s1: Read code"));
    assert!(out.text.contains("[in_progress] s2: Write tests"));
    assert!(out.text.contains("plan document stored ("));
    assert!(
        out.text
            .contains(&format!("({} chars)", document.chars().count()))
    );

    let checklist = ctx
        .store
        .query_tuples("plans", Some("plan"), now_ms())
        .await
        .unwrap();
    assert_eq!(checklist.len(), 1);
    assert_eq!(checklist[0].id, "plan-test-session");
    assert_eq!(checklist[0].kind, "plan");
    assert_eq!(checklist[0].payload["steps"][0]["status"], "done");

    let docs = ctx
        .store
        .query_tuples("plans", Some("plan_doc"), now_ms())
        .await
        .unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].id, "plan-doc-test-session");
    assert_eq!(docs[0].kind, "plan_doc");
    assert_eq!(docs[0].owner, "test-session");
    assert_eq!(docs[0].payload["document"], document);

    let all = ctx
        .store
        .query_tuples("plans", None, now_ms())
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
}

#[tokio::test]
async fn plan_update_rejects_missing_fields_empty_and_oversized_document() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let ctx = make_ctx(&ws, default_lease(&ws)).await;
    let plan_update = registry.get("plan.update").unwrap();

    // Neither `steps` nor `document`.
    let missing_err = plan_update
        .execute(serde_json::json!({}), ctx.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &missing_err,
            ToolError::InvalidArguments(msg) if msg.contains("provide `steps` and/or `document`")
        ),
        "unexpected error: {missing_err:?}"
    );

    // Blank document.
    let empty_err = plan_update
        .execute(serde_json::json!({ "document": "   \n\t  " }), ctx.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &empty_err,
            ToolError::InvalidArguments(msg) if msg.contains("document") && msg.contains("empty")
        ),
        "unexpected error: {empty_err:?}"
    );

    // Document over the 8000 char cap.
    let oversized = "x".repeat(8_001);
    let long_err = plan_update
        .execute(serde_json::json!({ "document": oversized }), ctx.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &long_err,
            ToolError::InvalidArguments(msg) if msg.contains("8000") && msg.contains("8001")
        ),
        "unexpected error: {long_err:?}"
    );

    // No tuple may be written by a rejected call.
    let nothing = ctx
        .store
        .query_tuples("plans", None, now_ms())
        .await
        .unwrap();
    assert!(nothing.is_empty());

    // Exactly at the cap is accepted.
    let boundary = plan_update
        .execute(
            serde_json::json!({ "document": "y".repeat(8_000) }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(!boundary.is_error);
    assert_eq!(boundary.text, "plan document stored (8000 chars)");
}

#[tokio::test]
async fn code_execute_runs_3_parallel_reads_and_returns_distilled_summary() {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("f1.txt"), "alpha\nMATCH one\nomega\n").unwrap();
    std::fs::write(ws.path().join("f2.txt"), "nothing here\n").unwrap();
    std::fs::write(ws.path().join("f3.txt"), "MATCH two\nMATCH three\n").unwrap();

    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, true, SandboxProfile::Off);
    let code_exec = registry.get("code.execute").unwrap();
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    // Warm once? Even cold, 3 parallel reads should be <5ms (DSL overhead <1ms).
    let started = Instant::now();
    let out = code_exec
        .execute(
            serde_json::json!({
                "parallel": [
                    { "tool": "fs.read", "args": { "path": "f1.txt" } },
                    { "tool": "fs.read", "args": { "path": "f2.txt" } },
                    { "tool": "search.grep", "args": { "pattern": "MATCH", "path": "f3.txt" } }
                ],
                "transform": {
                    "filter_contains": "MATCH",
                    "count_only": true
                }
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();

    let parsed: serde_json::Value = serde_json::from_str(&out.text).unwrap();
    assert_eq!(parsed["total_calls"], 3);
    assert_eq!(parsed["total_lines"], 3);
    assert_eq!(parsed["results"][0]["line_count"], 1);
    assert_eq!(parsed["results"][1]["line_count"], 0);
    assert_eq!(parsed["results"][2]["line_count"], 2);
    assert!(parsed["results"][0].get("text").is_none());
    assert!(
        elapsed < Duration::from_millis(50),
        "code.execute took {:?}",
        elapsed
    );

    // Recursive code.execute must be refused.
    let rec_err = code_exec
        .execute(
            serde_json::json!({
                "parallel": [
                    { "tool": "code.execute", "args": {} }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(rec_err, ToolError::CapabilityDenied(_)));

    // Mutating tools inside code.execute must be refused unless allow_mutations is true.
    let mut_err = code_exec
        .execute(
            serde_json::json!({
                "steps": [
                    { "tool": "fs.write", "args": { "path": "x.txt", "content": "no" } }
                ]
            }),
            ctx,
        )
        .await
        .unwrap_err();
    assert!(matches!(mut_err, ToolError::CapabilityDenied(_)));
}

#[test]
fn wasmi_plugin_ed25519_verification_execution_and_fuel_exhaustion() {
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let verifying_key = signing_key.verifying_key();
    let host = WasmPluginHost::new();

    // 1. Valid .wat plugin returning Allow (0) for PreToolUse and Deny (1) for Stop.
    let allow_wat = br#"
        (module
            (func (export "on_hook") (param $hook i32) (result i32)
                (if (result i32) (i32.eq (local.get $hook) (i32.const 5))
                    (then (i32.const 1))
                    (else (i32.const 0))
                )
            )
        )
    "#;
    let mut manifest = PluginManifest {
        name: "policy-guard".to_owned(),
        version: "0.1.0".to_owned(),
        hooks: vec![HookPoint6::PreToolUse, HookPoint6::Stop],
        hooks_27: Vec::new(),
        fuel_limit: 10_000,
        sha256: String::new(),
        signature_hex: String::new(),
        api_version: 1,
        capabilities: Default::default(),
        memory_limit_bytes: None,
    };
    sign_manifest(&mut manifest, &signing_key, allow_wat);

    let catalog = PluginCatalog::new();
    catalog
        .load_and_verify(&host, manifest.clone(), allow_wat, &verifying_key)
        .unwrap();
    let loaded = catalog.plugins_for_hook(HookPoint6::PreToolUse);
    assert_eq!(loaded.len(), 1);

    let pre = host
        .execute_hook(&loaded[0], HookPoint6::PreToolUse, "{}")
        .unwrap();
    assert_eq!(pre.decision, HookDecision::Allow);
    assert!(pre.fuel_consumed > 0);

    let stop = host
        .execute_hook(&loaded[0], HookPoint6::Stop, "{}")
        .unwrap();
    assert!(matches!(stop.decision, HookDecision::Deny { .. }));

    // 2. Tampered signature or wrong key must be rejected before compile.
    let wrong_key = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
    let bad_sig = host.compile_verified(manifest.clone(), allow_wat, &wrong_key);
    assert!(matches!(bad_sig, Err(PluginError::SignatureInvalid(_))));

    let mut tampered = manifest;
    tampered.fuel_limit = 999_999;
    let tampered_res = host.compile_verified(tampered, allow_wat, &verifying_key);
    assert!(matches!(
        tampered_res,
        Err(PluginError::SignatureInvalid(_))
    ));

    // 3. Infinite loop .wat plugin must trap on fuel exhaustion.
    let spin_wat = br#"
        (module
            (func (export "on_hook") (param i32) (result i32)
                (loop $inf
                    (br $inf)
                )
                (i32.const 0)
            )
        )
    "#;
    let mut spin_manifest = PluginManifest {
        name: "spinner".to_owned(),
        version: "0.1.0".to_owned(),
        hooks: vec![HookPoint6::PreRequest],
        hooks_27: Vec::new(),
        fuel_limit: 500,
        sha256: String::new(),
        signature_hex: String::new(),
        api_version: 1,
        capabilities: Default::default(),
        memory_limit_bytes: None,
    };
    sign_manifest(&mut spin_manifest, &signing_key, spin_wat);

    let spin_plugin = host
        .compile_verified(spin_manifest, spin_wat, &verifying_key)
        .unwrap();
    let trap_err = host
        .execute_hook(&spin_plugin, HookPoint6::PreRequest, "{}")
        .unwrap_err();
    assert!(matches!(trap_err, PluginError::Wasm(_)));

    // 4. Progressive-disclosure SkillLoader only loads body when triggered.
    let dir = TempDir::new().unwrap();
    let skill_dir = dir.path().join("rust-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: rust-rules\ndescription: Rust guidelines\nglobs: [\"**/*.rs\"]\n---\nBODY_TEXT\n",
    )
    .unwrap();
    let summaries = SkillLoader::discover(dir.path()).unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].name, "rust-rules");
    let matched = SkillLoader::matching_for_paths(&summaries, &[PathBuf::from("src/lib.rs")]);
    assert_eq!(matched.len(), 1);
    let doc = SkillLoader::load_body(&matched[0]).unwrap();
    assert_eq!(doc.body, "BODY_TEXT");
}

#[tokio::test]
async fn shell_run_with_strict_sandbox_never_runs_unsandboxed() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Strict);
    let shell_tool = registry.get("shell.run").unwrap();
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    let enforced =
        vikram_sandbox::Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![])
            .is_enforced();
    let result = shell_tool
        .execute(
            serde_json::json!({ "command": "echo sandboxed-ok" }),
            ctx.clone(),
        )
        .await;
    if enforced {
        let ok_out = result.expect("enforced Strict host must run");
        assert!(!ok_out.is_error);
        assert!(ok_out.text.contains("sandboxed-ok"));
        assert!(!ok_out.verified_pass);
    } else {
        let err = result.expect_err("unenforced Strict host must refuse");
        assert!(
            matches!(err, ToolError::CapabilityDenied(ref r) if r.contains("not enforced")),
            "got {err:?}"
        );
    }

    let denied = shell_tool
        .execute(serde_json::json!({ "command": "cat .env" }), ctx)
        .await
        .unwrap_err();
    assert!(matches!(denied, ToolError::CapabilityDenied(_)));
}

#[tokio::test]
async fn fs_and_search_enforce_protected_subpaths() {
    let ws = TempDir::new().unwrap();
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
    std::fs::create_dir_all(ws.path().join(".ssh")).unwrap();
    std::fs::create_dir_all(ws.path().join(".vikram")).unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();

    // Even if .ignore un-ignores dotfiles, search.grep must still skip protected paths.
    std::fs::write(
        ws.path().join(".ignore"),
        "!.env\n!.env.local\n!.git/\n!.ssh/\n!.vikram/\n",
    )
    .unwrap();
    std::fs::write(ws.path().join(".env"), "API_KEY=SECRET_VALUE\n").unwrap();
    std::fs::write(ws.path().join(".env.local"), "LOCAL_KEY=SECRET_VALUE\n").unwrap();
    std::fs::write(
        ws.path().join(".git/hooks/pre-commit"),
        "#!/bin/sh\necho SECRET_VALUE\n",
    )
    .unwrap();
    std::fs::write(ws.path().join(".git/config"), "[core]\n\t# SECRET_VALUE\n").unwrap();
    std::fs::write(ws.path().join(".ssh/id_rsa"), "SECRET_VALUE\n").unwrap();
    std::fs::write(ws.path().join(".vikram/state.json"), "SECRET_VALUE\n").unwrap();
    std::fs::write(ws.path().join("src/lib.rs"), "// SECRET_VALUE in source\n").unwrap();

    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    let fs_read = registry.get("fs.read").unwrap();
    let fs_write = registry.get("fs.write").unwrap();
    let fs_edit = registry.get("fs.edit").unwrap();
    let fs_patch = registry.get("fs.patch").unwrap();
    let grep = registry.get("search.grep").unwrap();

    for protected in [
        ".env",
        ".env.local",
        ".git/hooks/pre-commit",
        ".git/config",
        ".ssh/id_rsa",
        ".vikram/state.json",
    ] {
        let read_err = fs_read
            .execute(serde_json::json!({ "path": protected }), ctx.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(read_err, ToolError::CapabilityDenied(_)),
            "fs.read should deny `{protected}`, got {read_err:?}"
        );

        let write_err = fs_write
            .execute(
                serde_json::json!({ "path": protected, "content": "x" }),
                ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(write_err, ToolError::CapabilityDenied(_)),
            "fs.write should deny `{protected}`, got {write_err:?}"
        );

        let edit_err = fs_edit
            .execute(
                serde_json::json!({ "path": protected, "target": "SECRET", "replacement": "X" }),
                ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(edit_err, ToolError::CapabilityDenied(_)),
            "fs.edit should deny `{protected}`, got {edit_err:?}"
        );

        let patch_err = fs_patch
            .execute(
                serde_json::json!({
                    "edits": [{ "path": protected, "target": "SECRET", "replacement": "X" }]
                }),
                ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(patch_err, ToolError::CapabilityDenied(_)),
            "fs.patch should deny `{protected}`, got {patch_err:?}"
        );

        let direct_grep_err = grep
            .execute(
                serde_json::json!({ "pattern": "SECRET_VALUE", "path": protected }),
                ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(direct_grep_err, ToolError::CapabilityDenied(_)),
            "search.grep direct path `{protected}` should deny, got {direct_grep_err:?}"
        );
    }

    let grep_out = grep
        .execute(serde_json::json!({ "pattern": "SECRET_VALUE" }), ctx)
        .await
        .unwrap();
    assert!(grep_out.text.contains("src/lib.rs:1:"));
    assert!(!grep_out.text.contains(".env"));
    assert!(!grep_out.text.contains(".git/hooks"));
    assert!(!grep_out.text.contains(".git/config"));
    assert!(!grep_out.text.contains(".ssh"));
    assert!(!grep_out.text.contains(".vikram"));
}

#[cfg(unix)]
#[test]
fn bash_ast_symlink_escape_destructive_approval_and_safe_git_readonly() {
    use std::os::unix::fs::symlink;

    let ws = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();
    std::fs::write(ws.path().join(".env"), "TOKEN=abc").unwrap();

    symlink(outside.path(), ws.path().join("escape_link")).unwrap();
    symlink(
        outside.path().join("missing.txt"),
        ws.path().join("dangling_link"),
    )
    .unwrap();
    symlink(ws.path().join(".env"), ws.path().join("env_link")).unwrap();

    let lease = default_lease(&ws);

    // Symlink escapes and protected symlinks must be denied.
    for cmd in [
        "cat escape_link",
        "cat escape_link/secret.txt",
        "echo pwn > escape_link/new.txt",
        "echo pwn > dangling_link",
        "cat env_link",
    ] {
        assert!(
            matches!(
                analyze_command(cmd, ws.path(), &lease),
                BashVerdict::Deny { .. }
            ),
            "expected Deny for `{cmd}`"
        );
    }

    // Destructive commands require approval instead of auto-allowing as WorkspaceMutation.
    for cmd in [
        "rm -rf src",
        "rm -r src",
        "git reset --hard",
        "git checkout -- .",
        "git clean -fd",
        "git clean -f",
    ] {
        assert!(
            matches!(
                analyze_command(cmd, ws.path(), &lease),
                BashVerdict::RequireApproval { .. }
            ),
            "expected RequireApproval for `{cmd}`"
        );
    }

    // Safe read-only git commands are ReadOnly.
    for cmd in [
        "git status",
        "git fetch",
        "git diff",
        "git log",
        "git branch --list",
        "git show",
    ] {
        assert_eq!(
            analyze_command(cmd, ws.path(), &lease),
            BashVerdict::ReadOnly,
            "expected ReadOnly for `{cmd}`"
        );
    }
}

#[tokio::test]
async fn shell_run_requires_approval_and_runs_when_pre_approved() {
    let ws = TempDir::new().unwrap();
    let target_dir = ws.path().join("scratch_dir");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("file.txt"), "hello").unwrap();

    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let shell_tool = registry.get("shell.run").unwrap();

    let mut ctx = make_ctx(&ws, default_lease(&ws)).await;
    let err = shell_tool
        .execute(
            serde_json::json!({ "command": "rm -rf scratch_dir" }),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::ApprovalRequired { ref preview } if preview.contains("shell.run: rm -rf scratch_dir")),
        "expected ApprovalRequired, got {err:?}"
    );
    assert!(target_dir.exists());

    ctx.pre_approved = true;
    let ok = shell_tool
        .execute(serde_json::json!({ "command": "rm -rf scratch_dir" }), ctx)
        .await
        .unwrap();
    assert!(!ok.is_error);
    assert!(!target_dir.exists());
}

#[tokio::test]
async fn fs_read_defaults_to_500_lines() {
    let ws = TempDir::new().unwrap();
    let lines: Vec<String> = (1..=600).map(|i| format!("line-{i}")).collect();
    std::fs::write(ws.path().join("big.txt"), lines.join("\n")).unwrap();

    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, false, SandboxProfile::Off);
    let fs_read = registry.get("fs.read").unwrap();
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    let out = fs_read
        .execute(serde_json::json!({ "path": "big.txt" }), ctx.clone())
        .await
        .unwrap();
    let read_lines: Vec<&str> = out.text.lines().collect();
    assert_eq!(read_lines.len(), 500);
    assert_eq!(read_lines[0], "L1: line-1");
    assert_eq!(read_lines[499], "L500: line-500");

    let tail = fs_read
        .execute(serde_json::json!({ "path": "big.txt", "offset": 501 }), ctx)
        .await
        .unwrap();
    let tail_lines: Vec<&str> = tail.text.lines().collect();
    assert_eq!(tail_lines.len(), 100);
    assert_eq!(tail_lines[0], "L501: line-501");
    assert_eq!(tail_lines[99], "L600: line-600");
}

struct MockTestTool;

#[async_trait::async_trait]
impl Tool for MockTestTool {
    fn name(&self) -> &str {
        "mock.verify"
    }
    fn description(&self) -> &str {
        "Mock test verifier tool"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": { "fail": { "type": "boolean" } } })
    }
    fn effect_class(&self, _input: &serde_json::Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }
    fn conflict_key(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if input.get("fail").and_then(|v| v.as_bool()).unwrap_or(false) {
            Ok(ToolOutput::error("failed").with_verified_pass(false))
        } else {
            Ok(ToolOutput::ok("all tests pass").with_verified_pass(true))
        }
    }
}

#[tokio::test]
async fn code_execute_propagates_verified_pass_only_when_no_step_failed() {
    let ws = TempDir::new().unwrap();
    let registry = ToolRegistry::with_builtins();
    register_core_tools(&registry, true, SandboxProfile::Off);
    registry.register_core(Arc::new(MockTestTool));

    let code_exec = registry.get("code.execute").unwrap();
    let ctx = make_ctx(&ws, default_lease(&ws)).await;

    let pass_out = code_exec
        .execute(
            serde_json::json!({
                "steps": [
                    { "tool": "mock.verify", "args": { "fail": false } }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(pass_out.verified_pass);

    let fail_out = code_exec
        .execute(
            serde_json::json!({
                "steps": [
                    { "tool": "mock.verify", "args": { "fail": false } },
                    { "tool": "mock.verify", "args": { "fail": true } }
                ]
            }),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert!(!fail_out.verified_pass);

    // Forward ctx.pre_approved to subtasks (shell.run requiring approval).
    let target_dir = ws.path().join("code_rm_target");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("a.txt"), "x").unwrap();

    let mut approved_ctx = ctx;
    approved_ctx.pre_approved = true;
    let pre_approved_out = code_exec
        .execute(
            serde_json::json!({
                "allow_mutations": true,
                "steps": [
                    { "tool": "shell.run", "args": { "command": "rm -rf code_rm_target" } }
                ]
            }),
            approved_ctx,
        )
        .await
        .unwrap();
    assert!(!pre_approved_out.is_error);
    assert!(!target_dir.exists());
}

#[test]
fn skill_loader_discovers_skills_subdir_flat_md_and_trigger_globs() {
    let dir = TempDir::new().unwrap();

    // 1. SkillCompiler-style <root>/skills/<name>/SKILL.md with `globs:`
    let compiled_dir = dir.path().join("skills/rust-clippy-fix");
    std::fs::create_dir_all(&compiled_dir).unwrap();
    std::fs::write(
        compiled_dir.join("SKILL.md"),
        "---\nname: rust-clippy-fix\nglobs: [\"*.rs\", \"Cargo.toml\"]\npass_rate: 1.00\ntoken_delta: 42\nsha256: deadbeef\n---\n\n# Rust Clippy Fix\nRun clippy.\n",
    )
    .unwrap();

    // 2. <root>/skills/<name>.md with `trigger_globs:`
    std::fs::write(
        dir.path().join("skills/python-lint.md"),
        "---\nname: python-lint\ndescription: Python checks\ntrigger_globs: [\"**/*.py\"]\n---\nRun ruff.\n",
    )
    .unwrap();

    // 3. <root>/<name>.md with YAML list `trigger_globs:`
    std::fs::write(
        dir.path().join("ts-rules.md"),
        "---\nname: ts-rules\ntrigger_globs:\n  - \"*.ts\"\n---\nUse strict mode.\n",
    )
    .unwrap();

    let summaries = SkillLoader::discover(dir.path()).unwrap();
    assert_eq!(summaries.len(), 3);

    let rust_matches = SkillLoader::matching_for_paths(&summaries, &[PathBuf::from("src/lib.rs")]);
    assert_eq!(rust_matches.len(), 1);
    assert_eq!(rust_matches[0].name, "rust-clippy-fix");

    let py_matches = SkillLoader::matching_for_paths(&summaries, &[PathBuf::from("pkg/app.py")]);
    assert_eq!(py_matches.len(), 1);
    assert_eq!(py_matches[0].name, "python-lint");

    let ts_matches = SkillLoader::matching_for_paths(&summaries, &[PathBuf::from("index.ts")]);
    assert_eq!(ts_matches.len(), 1);
    assert_eq!(ts_matches[0].name, "ts-rules");
}

#[tokio::test]
async fn wasm_plugin_host_invoked_as_loop_hook() {
    let signing_key = SigningKey::from_bytes(&[11u8; 32]);
    let verifying_key = signing_key.verifying_key();
    let host = WasmPluginHost::new();

    // Returns Annotate (2) with log "wasm-note" on PreRequest (0),
    // Allow (0) on PreToolUse/PostToolUse/PreCompact/PostCompact (1..=4),
    // and Deny (1) on Stop (5).
    let wat = br#"
        (module
            (import "vikram" "log" (func $log (param i32 i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "wasm-note")
            (func (export "on_hook") (param $hook i32) (result i32)
                (if (result i32) (i32.eq (local.get $hook) (i32.const 0))
                    (then
                        (call $log (i32.const 0) (i32.const 9))
                        (i32.const 2)
                    )
                    (else
                        (if (result i32) (i32.eq (local.get $hook) (i32.const 5))
                            (then (i32.const 1))
                            (else (i32.const 0))
                        )
                    )
                )
            )
        )
    "#;
    let mut manifest = PluginManifest {
        name: "loop-bridge".to_owned(),
        version: "0.1.0".to_owned(),
        hooks: vec![
            HookPoint6::PreRequest,
            HookPoint6::PreToolUse,
            HookPoint6::PostToolUse,
            HookPoint6::PreCompact,
            HookPoint6::PostCompact,
            HookPoint6::Stop,
        ],
        hooks_27: Vec::new(),
        fuel_limit: 10_000,
        sha256: String::new(),
        signature_hex: String::new(),
        api_version: 1,
        capabilities: Default::default(),
        memory_limit_bytes: None,
    };
    sign_manifest(&mut manifest, &signing_key, wat);
    host.load_and_verify(manifest, wat, &verifying_key).unwrap();

    let loop_hook: Arc<dyn LoopHook> = Arc::new(host);

    let mut req = CompletionRequest {
        session_id: "s1".to_owned(),
        prefix: Vec::new(),
        transcript: vec![ChatMessage::user("hi")],
        volatile_suffix: Vec::new(),
        tools: Vec::new(),
        max_output_tokens: 1024,
        reasoning: Default::default(),
    };
    let pre_req = loop_hook.on_pre_request("s1", 1, &mut req).await.unwrap();
    assert_eq!(
        pre_req,
        vikram_loop::HookDecision::ModifyText("wasm-note".to_owned())
    );

    let mut call = ToolCall {
        id: "c1".to_owned(),
        name: "fs.read".to_owned(),
        arguments: serde_json::json!({ "path": "Cargo.toml" }),
    };
    assert_eq!(
        loop_hook.on_pre_tool_use("s1", &mut call).await.unwrap(),
        vikram_loop::HookDecision::Continue
    );

    let mut out = ToolOutput::ok("ok");
    assert_eq!(
        loop_hook
            .on_post_tool_use("s1", &call, &mut out)
            .await
            .unwrap(),
        vikram_loop::HookDecision::Continue
    );

    assert_eq!(
        loop_hook
            .on_pre_compact("s1", &[ChatMessage::user("old")])
            .await
            .unwrap(),
        vikram_loop::HookDecision::Continue
    );

    let node = LcmNodeRecord {
        node_id: "n1".to_owned(),
        session_id: "s1".to_owned(),
        depth: 0,
        summary: "sum".to_owned(),
        child_ids: Vec::new(),
        raw_artifact_uri: "cas://abc".to_owned(),
        token_estimate: 10,
        created_ms: 0,
    };
    assert_eq!(
        loop_hook.on_post_compact("s1", &node).await.unwrap(),
        vikram_loop::HookDecision::Continue
    );

    let state = TurnPolicyState::from_config(&TurnPolicyConfig::default());
    let stop = loop_hook.on_stop("s1", "done", &state).await.unwrap();
    assert!(matches!(stop, vikram_loop::HookDecision::Deny(_)));
}

#[test]
fn bash_ast_security_review_regressions_are_not_readonly() {
    let ws = TempDir::new().unwrap();
    let lease = default_lease(&ws);

    for cmd in [
        "fd --exec=./prog.sh --max-depth 1 .",
        "fd --exec-batch=./prog.sh --max-depth 1 .",
        "sort -S 1K --compress-program=./prog.sh big.txt",
        "sort --out=pwn sortme",
        "tree --out=pwn .",
        "sed -n 'e echo pwned' f.txt",
        "sed 's/x/y/e' f.txt",
        "sed --in-place=.bak 's/x/y/' f.txt",
        "git grep --open-files-in-pager=./prog.sh MATCH",
        "git grep -O ./prog.sh MATCH",
        "find . -fprint0 overwrite.txt",
        "find . -fprintf0 overwrite.txt fmt",
    ] {
        assert!(
            matches!(
                analyze_command(cmd, ws.path(), &lease),
                BashVerdict::RequireApproval { .. }
            ),
            "expected RequireApproval for `{cmd}`, got {:?}",
            analyze_command(cmd, ws.path(), &lease)
        );
    }

    assert!(matches!(
        analyze_command("git branch newbranch", ws.path(), &lease),
        BashVerdict::WorkspaceMutation { .. }
    ));
}
