use super::*;
use crate::mcp::McpRegistry;
use crate::tools::web::search_tool_output;
use serde_json::{Value, json};
use std::sync::Arc;
use vikram_contracts::SideEffect;
use vikram_contracts::{ActionKind, Trust, VikramError};

fn ctx() -> (tempfile::TempDir, ToolContext) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext {
        workspace_root: dir.path().to_path_buf(),
        sandbox: crate::sandbox::Sandbox::disabled("test context"),
        spill: crate::spill::Spill::disabled(),
        runtime: None,
        session: None,
        agent: None,
        bot: None,
        cancel: None,
    };
    (dir, ctx)
}

#[test]
fn write_then_read_round_trips_inside_the_workspace() {
    let (_dir, ctx) = ctx();
    let write = WriteFile;
    let read = ReadFile;
    let out = write
        .run(&json!({"path": "notes/a.txt", "content": "hello"}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    let back = read.run(&json!({"path": "notes/a.txt"}), &ctx).unwrap();
    assert_eq!(back.content, "    1| hello\n");
}

#[test]
fn writes_outside_the_workspace_are_refused_before_execution() {
    let (_dir, ctx) = ctx();
    let err = ReadFile
        .run(&json!({"path": "../../etc/passwd"}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
}

#[test]
fn terminal_tool_is_registered() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry.get("terminal").expect("terminal registered");
    let spec = tool.spec();
    assert_eq!(spec.name, "terminal");
    assert!(spec.schema["properties"]["action"].is_object());
}

#[test]
fn terminal_declares_execute_permission() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry.get("terminal").unwrap();
    let req = tool.permission(&json!({"action": "list"})).unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "terminal");
}

#[test]
fn computer_status_is_registered() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry
        .get("computer.status")
        .expect("computer.status registered");
    assert_eq!(tool.spec().name, "computer.status");
    // Registration must not depend on the desktop helpers actually being installed.
    for name in [
        "computer.screenshot",
        "computer.click",
        "computer.type",
        "computer.key",
        "computer.scroll",
        "computer.windows",
    ] {
        assert!(registry.names().contains(&name.to_string()), "{name}");
    }
}

#[test]
fn every_builtin_declares_a_permission_shape() {
    let registry = ToolRegistry::with_builtins();
    for tool in registry.all() {
        let spec = tool.spec();
        assert!(!spec.name.is_empty());
        let sample = match spec.name.as_str() {
            "fs.write" => json!({"path": "a", "content": "b"}),
            "fs.edit" => json!({"path": "a", "old_string": "b", "new_string": "c"}),
            "search.text" => json!({"query": "x"}),
            "shell.run" => json!({"command": "echo hi"}),
            "git" => json!({"subcommand": "status"}),
            "git_commit" | "git.commit" => json!({"message": "m"}),
            "git_branch" | "git.branch" => json!({"name": "b"}),
            "git_stash" | "git.stash" => json!({"action": "push"}),
            "build.run" => json!({}),
            "test.run" => json!({}),
            "memory.save" => json!({"key": "k", "value": "v"}),
            "memory.search" => json!({"query": "x"}),
            "memory.list" => json!({}),
            "memory.delete" => json!({"key": "k"}),
            "memory.note" => json!({"note": "x"}),
            "memory.consolidate" => json!({"action": "run"}),
            "web.search" => json!({"query": "x"}),
            "hive.create" => json!({"name": "t"}),
            "hive.list" => json!({}),
            "hive.show" => json!({"name": "t"}),
            "hive.delegate" => json!({"hive": "t", "task": "x"}),
            "hive.add_member" => json!({"hive": "t", "bot": "b"}),
            "hive.remove_member" => json!({"hive": "t", "bot": "b"}),
            "hive.delete" => json!({"name": "t"}),
            "bot.list" => json!({}),
            "bot.show" => json!({"name": "t"}),
            "bot.create" => json!({"name": "t", "role": "r", "description": "d"}),
            "bot.run" => json!({"bot": "b", "task": "x"}),
            "skill.list" => json!({}),
            "skill.load" => json!({"name": "x"}),
            "skill.search" => json!({"query": "x"}),
            "skill.read" => json!({"name": "x", "path": "r"}),
            "diagnostics.collect" => json!({}),
            "process" => json!({"action": "list"}),
            "process.start" | "process_start" => json!({"command": "sleep 1"}),
            "process.restart" | "process_restart" | "process.signal" | "process_signal" => {
                json!({"pid": 1})
            }
            "db.query" => json!({"path": "db.sqlite", "query": "select 1"}),
            "task" => json!({"action": "list"}),
            "ask_user" => json!({"question": "q"}),
            "browser.fetch" => json!({"url": "https://example.com"}),
            "browser.dom" | "browser.links" => json!({"url": "https://example.com"}),
            "browser.screenshot" => json!({"url": "https://example.com", "path": "shot.png"}),
            "browser.console" | "browser.network" | "browser.perf" | "browser.heap"
            | "browser.lighthouse" => json!({"session": "browser-1"}),
            "browser.open" => json!({"url": "https://example.com"}),
            "browser.navigate" => {
                json!({"session": "browser-1", "url": "https://example.com"})
            }
            "browser.eval" => json!({"session": "browser-1", "js": "document.title"}),
            "browser.click" => json!({"session": "browser-1", "selector": "#go"}),
            "browser.type" => json!({"session": "browser-1", "selector": "#q", "text": "hi"}),
            "browser.scroll" => json!({"session": "browser-1", "x": 0, "y": 200}),
            "browser.text" | "browser.close" => json!({"session": "browser-1"}),
            "browser.sessions" => json!({}),
            "browser.tabs" | "browser.a11y" => json!({"session": "browser-1"}),
            "browser.tab.open" => {
                json!({"session": "browser-1", "url": "https://example.com"})
            }
            "browser.tab.close" | "browser.tab.switch" => {
                json!({"session": "browser-1", "target": "T1"})
            }
            "browser.find" => json!({"session": "browser-1", "query": "needle"}),
            "browser.select" => {
                json!({"session": "browser-1", "selector": "#lang", "value": "en"})
            }
            "browser.submit" => json!({"session": "browser-1", "selector": "#search"}),
            "browser.upload" => {
                json!({"session": "browser-1", "selector": "#file", "files": ["a.txt"]})
            }
            "media.play" => json!({"query": "lofi beats"}),
            "media.stop" | "media.status" => json!({}),
            "code.review" => json!({}),
            "codeindex" => json!({"action": "search", "query": "x"}),
            "spawn_worker" => json!({"objective": "do the thing"}),
            "worker.collect" => json!({"id": "wrk-test"}),
            "worker.note" => json!({"to": "wrk-test", "text": "the report is in artifacts/"}),
            "worker.notes" => json!({"worker": "wrk-test"}),
            "kanban.create" => json!({"title": "audit the board"}),
            "kanban.list" => json!({}),
            "kanban.claim" | "kanban.update" | "kanban.show" => json!({"id": "kanban-1"}),
            "ticket.create" => json!({"title": "coordinate the fix"}),
            "ticket.list" => json!({}),
            "ticket.show" => json!({"id": "tkt-1"}),
            "ticket.message" => json!({"id": "tkt-1", "content": "on it"}),
            "ticket.add_participant" => json!({"id": "tkt-1", "key": "bot:worker"}),
            "ticket.remove_participant" => json!({"id": "tkt-1", "key": "bot:worker"}),
            "ticket.assign" => json!({"id": "tkt-1", "assignee": "bot:worker", "title": "fix it"}),
            "ticket.assignments" => json!({"id": "tkt-1"}),
            "cross_check" => json!({"question": "is rust async supported?", "other_model": "m"}),
            "session.search" => json!({"query": "x"}),
            "session.read" => json!({"session": "s"}),
            "plugin.execute" => json!({"plugin": "p", "args": "x"}),
            "plugin.list" => json!({}),
            "plugin.install" | "plugin.validate" => json!({"path": "plugins/p"}),
            "plugin.uninstall" | "plugin.enable" | "plugin.disable" | "plugin.inspect" => {
                json!({"plugin": "p"})
            }
            "plugin.deps" => json!({}),
            "permission.check" => json!({"verb": "v", "resource": "r"}),
            "terminal" => json!({"action": "list"}),
            "terminal.exec" => {
                json!({"backend": "docker", "image": "ubuntu:22.04", "command": "id"})
            }
            "computer.screenshot" => json!({"path": "shot.png"}),
            "computer.click" => json!({"x": 10, "y": 20}),
            "computer.type" => json!({"text": "hello"}),
            "computer.key" => json!({"keys": "ctrl+l"}),
            "computer.scroll" => json!({"direction": "down"}),
            "computer.windows" | "computer.status" | "computer.clipboard_read" => json!({}),
            "computer.clipboard_write" => json!({"text": "hello"}),
            "computer.notify" => json!({"title": "t"}),
            "draw" => json!({"points": [[0, 0], [10, 10]]}),
            "lsp.hover" | "lsp.definition" | "lsp.references" => {
                json!({"path": "a.rs", "line": 0, "column": 0})
            }
            "lsp.symbols" | "lsp.diagnostics" => json!({"path": "a.rs"}),
            "fs.move" | "fs.copy" | "db.backup" => json!({"path": ".", "to": "."}),
            _ => json!({"path": "."}),
        };
        let req = tool.permission(&sample).unwrap();
        assert_eq!(req.originating_trust, Trust::Model);
    }
}

#[test]
fn plugin_lifecycle_tools_are_registered() {
    let registry = ToolRegistry::with_builtins();
    let names = registry.names();
    for name in [
        "plugin.execute",
        "plugin.list",
        "plugin.install",
        "plugin.uninstall",
        "plugin.enable",
        "plugin.disable",
        "plugin.validate",
        "plugin.inspect",
        "plugin.deps",
    ] {
        assert!(
            names.contains(&name.to_string()),
            "{name} is not registered"
        );
    }
    assert_eq!(
        registry.get("plugin.install").unwrap().spec().schema["required"][0],
        "path"
    );
    assert_eq!(
        registry.get("plugin.inspect").unwrap().spec().schema["required"][0],
        "plugin"
    );
}

#[test]
fn plugin_lifecycle_tools_declare_permission_shapes() {
    let registry = ToolRegistry::with_builtins();
    let cases: [(&str, Value, ActionKind, SideEffect); 7] = [
        (
            "plugin.install",
            json!({"path": "plugins/p"}),
            ActionKind::Write,
            SideEffect::Destructive,
        ),
        (
            "plugin.uninstall",
            json!({"plugin": "p"}),
            ActionKind::Write,
            SideEffect::Destructive,
        ),
        (
            "plugin.enable",
            json!({"plugin": "p"}),
            ActionKind::Write,
            SideEffect::Destructive,
        ),
        (
            "plugin.disable",
            json!({"plugin": "p"}),
            ActionKind::Write,
            SideEffect::LocalMutation,
        ),
        (
            "plugin.validate",
            json!({"path": "plugins/p"}),
            ActionKind::Read,
            SideEffect::None,
        ),
        (
            "plugin.inspect",
            json!({"plugin": "p"}),
            ActionKind::Read,
            SideEffect::None,
        ),
        ("plugin.deps", json!({}), ActionKind::Read, SideEffect::None),
    ];
    for (name, sample, action, side_effect) in cases {
        let tool = registry
            .get(name)
            .unwrap_or_else(|| panic!("{name} registered"));
        let req = tool.permission(&sample).unwrap();
        assert_eq!(req.action, action, "{name}");
        assert_eq!(req.verb, name, "{name}");
        assert_eq!(req.side_effect, side_effect, "{name}");
        assert_eq!(req.originating_trust, Trust::Model, "{name}");
    }
}

#[test]
fn plugin_install_rejects_a_directory_without_a_manifest() {
    let (_dir, ctx) = ctx();
    let out = PluginInstall
        .run(&json!({"path": "plugins/absent"}), &ctx)
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("no plugin.json"), "{}", out.content);
}

#[test]
fn plugin_uninstall_reports_an_unknown_plugin() {
    let (_dir, ctx) = ctx();
    let out = PluginUninstall
        .run(&json!({"plugin": "definitely-not-installed-9f3a"}), &ctx)
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("plugin not found"), "{}", out.content);
}

#[test]
fn plugin_inspect_reports_an_unknown_plugin() {
    let (_dir, ctx) = ctx();
    let out = PluginInspect
        .run(&json!({"plugin": "definitely-not-installed-9f3a"}), &ctx)
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("plugin not found"), "{}", out.content);
}

#[test]
fn plugin_validate_reports_manifest_problems() {
    let (dir, ctx) = ctx();
    std::fs::create_dir_all(dir.path().join("plugins/bad")).unwrap();
    std::fs::write(
        dir.path().join("plugins/bad/plugin.json"),
        r#"{"name":"bad","version":"1.0"}"#,
    )
    .unwrap();
    let out = PluginValidate
        .run(&json!({"path": "plugins/bad"}), &ctx)
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("not semver"), "{}", out.content);
    assert!(out.content.contains("no `entry`"), "{}", out.content);
}

#[test]
fn plugin_validate_accepts_a_clean_manifest() {
    let (dir, ctx) = ctx();
    std::fs::create_dir_all(dir.path().join("plugins/good")).unwrap();
    std::fs::write(
        dir.path().join("plugins/good/plugin.json"),
        r#"{"name":"good","version":"1.0.0","description":"d","entry":"main.sh"}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("plugins/good/main.sh"), "#!/bin/sh\n").unwrap();
    let out = PluginValidate
        .run(&json!({"path": "plugins/good"}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("no problems found"), "{}", out.content);
}

#[test]
fn plugin_deps_answers_for_the_workspace() {
    let (_dir, ctx) = ctx();
    let out = PluginDeps.run(&json!({}), &ctx).unwrap();
    assert!(out.ok);
    assert!(!out.content.is_empty());
}

#[test]
fn shell_declares_an_execute_side_effect() {
    let req = RunShell
        .permission(&json!({"command": "echo hello"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "shell.run");
    // Shell commands are unbounded, so Auto must not auto-allow them as routine
    // local mutations; a destructive one escalates one tier further.
    assert_eq!(req.side_effect, SideEffect::ExternalChange);
}

#[test]
fn edit_replaces_exact_string() {
    let (_dir, ctx) = ctx();
    let write = WriteFile;
    let edit = EditFile;
    let read = ReadFile;
    write
        .run(&json!({"path": "a.txt", "content": "hello world"}), &ctx)
        .unwrap();
    let out = edit
        .run(
            &json!({"path": "a.txt", "old_string": "world", "new_string": "rust"}),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    let back = read.run(&json!({"path": "a.txt"}), &ctx).unwrap();
    assert_eq!(back.content, "    1| hello rust\n");
}

#[test]
fn edit_old_string_not_found_returns_false() {
    let (_dir, ctx) = ctx();
    let write = WriteFile;
    let edit = EditFile;
    write
        .run(&json!({"path": "a.txt", "content": "hello world"}), &ctx)
        .unwrap();
    let out = edit
        .run(
            &json!({"path": "a.txt", "old_string": "nope", "new_string": "rust"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok);
    assert_eq!(
        out.content,
        "old_string not found in file; no line in the file resembles its first line"
    );
}

#[test]
fn edit_old_string_multiple_returns_false() {
    let (_dir, ctx) = ctx();
    let write = WriteFile;
    let edit = EditFile;
    write
        .run(&json!({"path": "a.txt", "content": "aa"}), &ctx)
        .unwrap();
    let out = edit
        .run(
            &json!({"path": "a.txt", "old_string": "a", "new_string": "b"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.content, "old_string appears 2 times, must be unique");
}

#[test]
fn delete_removes_file_and_reports_content() {
    let (_dir, ctx) = ctx();
    let write = WriteFile;
    let delete = DeleteFile;
    let read = ReadFile;
    write
        .run(&json!({"path": "a.txt", "content": "goodbye"}), &ctx)
        .unwrap();
    let out = delete.run(&json!({"path": "a.txt"}), &ctx).unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("deleted a.txt"));
    assert!(out.content.contains("--- deleted content ---"));
    assert!(out.content.contains("goodbye"));
    let back = read.run(&json!({"path": "a.txt"}), &ctx).unwrap();
    assert!(!back.ok);
}

#[test]
fn delete_nonexistent_returns_false() {
    let (_dir, ctx) = ctx();
    let delete = DeleteFile;
    let out = delete.run(&json!({"path": "nope.txt"}), &ctx).unwrap();
    assert!(!out.ok);
}

#[test]
fn edit_and_delete_outside_workspace_are_refused() {
    let (_dir, ctx) = ctx();
    let edit = EditFile;
    let delete = DeleteFile;
    let err = edit
        .run(
            &json!({"path": "../../etc/passwd", "old_string": "a", "new_string": "b"}),
            &ctx,
        )
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
    let err = delete
        .run(&json!({"path": "../../etc/passwd"}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
}

#[test]
fn edit_and_delete_declare_write_permission() {
    let edit_req = EditFile
        .permission(&json!({"path": "a", "old_string": "b", "new_string": "c"}))
        .unwrap();
    assert_eq!(edit_req.action, ActionKind::Write);
    assert_eq!(edit_req.verb, "fs.edit");
    assert_eq!(edit_req.side_effect, SideEffect::LocalMutation);
    let del_req = DeleteFile.permission(&json!({"path": "a"})).unwrap();
    assert_eq!(del_req.action, ActionKind::Write);
    assert_eq!(del_req.verb, "fs.delete");
    assert_eq!(del_req.side_effect, SideEffect::Destructive);
}

#[test]
fn web_search_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"web.search".to_string()));
}

#[test]
fn git_status_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"git".to_string()));
}

#[test]
fn build_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"build.run".to_string()));
}

#[test]
fn test_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"test.run".to_string()));
}

#[test]
fn git_status_declares_read_permission() {
    let req = Git.permission(&json!({"subcommand": "status"})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "git");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn build_declares_execute_permission() {
    let req = BuildRun.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "build.run");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn test_declares_execute_permission() {
    let req = TestRun.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "test.run");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn diagnostics_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(
        registry
            .names()
            .contains(&"diagnostics.collect".to_string())
    );
}

#[test]
fn process_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"process".to_string()));
}

#[test]
fn task_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"task".to_string()));
}

#[test]
fn diagnostics_declares_execute_permission() {
    // cargo check runs build scripts — code execution, not a read.
    let req = Diagnostics.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "diagnostics.collect");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn process_declares_execute_permission() {
    let req = Process.permission(&json!({"action": "list"})).unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "process");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn process_kill_is_destructive_and_refuses_own_pid() {
    // A pid that cannot be this process, its group, or an ancestor.
    let req = Process
        .permission(&json!({"action": "kill", "pid": 999_999}))
        .unwrap();
    assert_eq!(req.side_effect, SideEffect::Destructive);
    assert_eq!(req.resource, "process kill pid=999999");
    let own = std::process::id() as i64;
    assert!(
        Process
            .permission(&json!({"action": "kill", "pid": own}))
            .is_err(),
        "killing the runtime itself must be refused before any prompt"
    );
    let (_dir, ctx) = ctx();
    let out = Process
        .run(&json!({"action": "kill", "pid": own}), &ctx)
        .unwrap_err();
    assert!(matches!(out, VikramError::ProviderRejected(_)));
}

#[test]
fn task_declares_write_permission() {
    let req = Task.permission(&json!({"action": "list"})).unwrap();
    assert_eq!(req.action, ActionKind::Write);
    assert_eq!(req.verb, "task");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn mcp_tool_name_formats_with_prefix() {
    assert_eq!(mcp_tool_name("fs", "read"), "mcp.fs.read");
    assert_eq!(mcp_tool_name("git", "status"), "mcp.git.status");
}

#[test]
fn mcp_tool_declares_execute_network_permission() {
    use std::sync::Mutex;
    let tool = McpTool {
        server: "fs".into(),
        tool: "read".into(),
        description: "read".into(),
        schema: json!({"type": "object"}),
        annotations: Default::default(),
        registry: Arc::new(Mutex::new(McpRegistry::load(
            crate::config::McpConfig::default().into_specs(),
        ))),
        visibility: Arc::new(Mutex::new(vikram_mcp::visibility::VisibilityManager::new())),
    };
    let spec = tool.spec();
    assert_eq!(spec.name, "mcp.fs.read");
    let req = tool.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Execute);
    assert_eq!(req.verb, "mcp.call");
    assert_eq!(
        req.side_effect,
        SideEffect::ExternalChange,
        "a server that publishes no hints is not a local file mutation"
    );
}

#[test]
fn web_search_declares_network_permission() {
    let req = WebSearch.permission(&json!({"query": "rust"})).unwrap();
    assert_eq!(req.action, ActionKind::Network);
    assert_eq!(req.verb, "web.search");
    assert_eq!(req.resource, "rust");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn web_search_reports_a_backend_failure_instead_of_an_empty_success() {
    let out = search_tool_output(
        Err(crate::search::SearchError::Status {
            backend: "bing",
            status: 503,
            detail: "service unavailable".into(),
        }),
        &ToolContext::default(),
    );
    assert!(!out.ok);
    assert!(out.content.contains("503"), "{}", out.content);
    assert!(out.content.contains("web search failed"), "{}", out.content);
}

#[test]
fn web_search_treats_zero_parsed_results_as_a_failure() {
    let out = search_tool_output(Ok(Vec::new()), &ToolContext::default());
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("zero results"), "{}", out.content);
}

#[test]
fn web_search_renders_title_url_and_snippet_for_the_model() {
    let out = search_tool_output(
        Ok(vec![crate::search::SearchResult {
            title: "Rust".into(),
            url: "https://www.rust-lang.org/".into(),
            snippet: "A fast language.".into(),
        }]),
        &ToolContext::default(),
    );
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("1. Rust"), "{}", out.content);
    assert!(
        out.content.contains("URL: https://www.rust-lang.org/"),
        "{}",
        out.content
    );
    assert!(out.content.contains("A fast language."), "{}", out.content);
}

#[test]
fn browser_fetch_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"browser.fetch".to_string()));
}

#[test]
fn code_review_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"code.review".to_string()));
}

#[test]
fn browser_fetch_declares_network_permission() {
    let req = BrowserFetch
        .permission(&json!({"url": "https://example.com"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Network);
    assert_eq!(req.verb, "browser.fetch");
    assert_eq!(req.resource, "https://example.com");
    assert_eq!(req.side_effect, SideEffect::None);
}

// --- DOM-aware browser tools ---------------------------------------------------------------
//
// No test here starts a browser: `--dump-dom` needs a network page to be worth anything, and a
// unit test must not depend on either. What is tested is the tool surface, the permission
// shape, and the refusals that happen before a browser is ever looked for.

#[test]
fn browser_dom_is_registered() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry.get("browser.dom").expect("browser.dom registered");
    assert_eq!(tool.spec().name, "browser.dom");
    assert!(tool.spec().schema["properties"]["url"].is_object());
}

#[test]
fn browser_links_is_registered() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry
        .get("browser.links")
        .expect("browser.links registered");
    assert_eq!(tool.spec().name, "browser.links");
    assert!(tool.spec().schema["properties"]["url"].is_object());
}

#[test]
fn browser_screenshot_is_registered() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry
        .get("browser.screenshot")
        .expect("browser.screenshot registered");
    assert_eq!(tool.spec().name, "browser.screenshot");
    for field in ["url", "path"] {
        assert!(
            tool.spec().schema["properties"][field].is_object(),
            "browser.screenshot must document `{field}`"
        );
    }
}

#[test]
fn browser_dom_declares_network_permission() {
    let req = BrowserDom
        .permission(&json!({"url": "https://example.com"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Network);
    assert_eq!(req.verb, "browser.dom");
    assert_eq!(req.resource, "https://example.com");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn browser_links_declares_network_permission() {
    let req = BrowserLinks
        .permission(&json!({"url": "https://example.com"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Network);
    assert_eq!(req.verb, "browser.links");
    assert_eq!(req.resource, "https://example.com");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn browser_screenshot_declares_a_local_mutation() {
    let req = BrowserScreenshot
        .permission(&json!({"url": "https://example.com", "path": "shots/home.png"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Network);
    assert_eq!(req.verb, "browser.screenshot");
    assert_eq!(req.resource, "shots/home.png");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn browser_tools_refuse_a_permission_without_a_url() {
    assert!(BrowserDom.permission(&json!({})).is_err());
    assert!(BrowserLinks.permission(&json!({})).is_err());
    assert!(
        BrowserScreenshot
            .permission(&json!({"path": "shot.png"}))
            .is_err()
    );
    assert!(
        BrowserScreenshot
            .permission(&json!({"url": "https://example.com"}))
            .is_err()
    );
}

#[test]
fn browser_screenshot_refuses_a_path_outside_the_workspace() {
    let (_dir, ctx) = ctx();
    let err = BrowserScreenshot
        .run(
            &json!({"url": "https://example.com", "path": "../escape.png"}),
            &ctx,
        )
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
}

// --- interactive browser tools -------------------------------------------------------------
//
// As above: nothing here launches a browser. What is tested is the tool surface, the permission
// shape each call declares, and the refusals that happen before a browser is looked for.

#[test]
fn interactive_browser_tools_are_registered() {
    let registry = ToolRegistry::with_builtins();
    let names = registry.names();
    for name in [
        "browser.open",
        "browser.navigate",
        "browser.eval",
        "browser.click",
        "browser.type",
        "browser.scroll",
        "browser.text",
        "browser.close",
        "browser.sessions",
    ] {
        assert!(
            names.contains(&name.to_string()),
            "{name} is not registered"
        );
    }
}

#[test]
fn interactive_browser_tools_document_the_arguments_they_need() {
    let registry = ToolRegistry::with_builtins();
    let expected: [(&str, &[&str]); 9] = [
        ("browser.open", &["url"]),
        ("browser.navigate", &["session", "url"]),
        ("browser.eval", &["session", "js"]),
        ("browser.click", &["session", "selector"]),
        ("browser.type", &["session", "selector", "text"]),
        ("browser.scroll", &["session"]),
        ("browser.text", &["session"]),
        ("browser.close", &["session"]),
        ("browser.sessions", &[]),
    ];
    for (name, fields) in expected {
        let tool = registry
            .get(name)
            .unwrap_or_else(|| panic!("{name} registered"));
        let schema = tool.spec().schema;
        for field in fields {
            assert!(
                schema["properties"][*field].is_object(),
                "{name} must document `{field}`"
            );
        }
    }
}

#[test]
fn interactive_browser_tools_declare_their_permission_shapes() {
    let registry = ToolRegistry::with_builtins();
    let cases: [(&str, Value, ActionKind, SideEffect); 9] = [
        (
            "browser.open",
            json!({"url": "https://example.com"}),
            ActionKind::Network,
            SideEffect::None,
        ),
        (
            "browser.navigate",
            json!({"session": "browser-1", "url": "https://example.com"}),
            ActionKind::Network,
            SideEffect::None,
        ),
        (
            "browser.eval",
            json!({"session": "browser-1", "js": "1"}),
            ActionKind::Execute,
            SideEffect::LocalMutation,
        ),
        (
            "browser.click",
            json!({"session": "browser-1", "selector": "#go"}),
            ActionKind::Execute,
            SideEffect::LocalMutation,
        ),
        (
            "browser.type",
            json!({"session": "browser-1", "selector": "#q", "text": "hi"}),
            ActionKind::Execute,
            SideEffect::LocalMutation,
        ),
        (
            "browser.scroll",
            json!({"session": "browser-1", "y": 10}),
            ActionKind::Execute,
            SideEffect::None,
        ),
        (
            "browser.text",
            json!({"session": "browser-1"}),
            ActionKind::Read,
            SideEffect::None,
        ),
        (
            "browser.close",
            json!({"session": "browser-1"}),
            ActionKind::Execute,
            SideEffect::None,
        ),
        (
            "browser.sessions",
            json!({}),
            ActionKind::Read,
            SideEffect::None,
        ),
    ];
    for (name, args, action, side_effect) in cases {
        let tool = registry
            .get(name)
            .unwrap_or_else(|| panic!("{name} registered"));
        let req = tool
            .permission(&args)
            .unwrap_or_else(|e| panic!("{name} refused its own sample: {e}"));
        assert_eq!(req.action, action, "{name}");
        assert_eq!(req.verb, name, "{name}");
        assert_eq!(req.side_effect, side_effect, "{name}");
        assert_eq!(req.originating_trust, Trust::Model, "{name}");
    }
}

#[test]
fn an_interaction_names_its_session_and_arguments_as_the_resource() {
    let registry = ToolRegistry::with_builtins();
    // The resource must show what the call will do, not just which session it targets.
    for (name, expected) in [
        ("browser.click", "browser-7: #a"),
        ("browser.type", "browser-7: #a = t"),
        ("browser.text", "browser-7"),
    ] {
        let tool = registry.get(name).unwrap();
        let req = tool
            .permission(&json!({"session": "browser-7", "selector": "#a", "text": "t"}))
            .unwrap();
        assert_eq!(req.resource, expected, "{name}");
    }
    let req = BrowserOpen
        .permission(&json!({"url": "https://example.com/x"}))
        .unwrap();
    assert_eq!(req.resource, "https://example.com/x");
    assert_eq!(req.action, ActionKind::Network);

    // Navigation names both the session it moves and where it is going.
    let req = BrowserNavigate
        .permission(&json!({"session": "browser-7", "url": "https://example.com/x"}))
        .unwrap();
    assert_eq!(req.resource, "browser-7: https://example.com/x");
    assert_eq!(req.action, ActionKind::Network);
}

#[test]
fn interactive_browser_tools_refuse_a_permission_without_their_arguments() {
    assert!(BrowserOpen.permission(&json!({})).is_err());
    // Navigation cannot be described to policy without both the session and the URL.
    assert!(
        BrowserNavigate
            .permission(&json!({"url": "https://example.com"}))
            .is_err()
    );
    assert!(
        BrowserNavigate
            .permission(&json!({"session": "browser-1"}))
            .is_err()
    );
    assert!(BrowserEval.permission(&json!({"js": "1"})).is_err());
    assert!(BrowserClick.permission(&json!({"selector": "#a"})).is_err());
    // The resource names the text being typed, so a call without `text` cannot be described
    // to policy and is refused here rather than described vaguely.
    assert!(
        BrowserType
            .permission(&json!({"session": "browser-1", "selector": "#a"}))
            .is_err()
    );
    assert!(BrowserScroll.permission(&json!({})).is_err());
    assert!(BrowserText.permission(&json!({})).is_err());
    assert!(BrowserClose.permission(&json!({})).is_err());
    // `browser.sessions` needs nothing at all.
    assert!(BrowserSessions.permission(&json!({})).is_ok());
}

#[test]
fn an_interaction_with_an_unknown_session_fails_without_a_browser() {
    let tool = ToolRegistry::with_builtins()
        .get("browser.text")
        .expect("browser.text registered");
    let (_dir, ctx) = ctx();
    let output = tool
        .run(&json!({"session": "browser-does-not-exist"}), &ctx)
        .unwrap();
    assert!(!output.ok, "{output:?}");
    assert!(
        output.content.contains("unknown browser session"),
        "{}",
        output.content
    );
}

#[test]
fn an_interaction_with_an_empty_selector_is_refused_before_the_browser() {
    let (_dir, ctx) = ctx();
    let output = BrowserClick
        .run(
            &json!({"session": "browser-does-not-exist", "selector": "  "}),
            &ctx,
        )
        .unwrap();
    assert!(!output.ok, "{output:?}");
    assert!(
        output.content.contains("must not be empty"),
        "{}",
        output.content
    );
}

#[test]
fn a_scroll_without_an_offset_is_refused() {
    let (_dir, ctx) = ctx();
    let output = BrowserScroll
        .run(&json!({"session": "browser-does-not-exist"}), &ctx)
        .unwrap();
    assert!(!output.ok, "{output:?}");
    assert!(
        output.content.contains("both `x` and `y` are zero"),
        "{}",
        output.content
    );
}

#[test]
fn browser_sessions_lists_nothing_when_nothing_is_open() {
    let (_dir, ctx) = ctx();
    let output = BrowserSessions.run(&json!({}), &ctx).unwrap();
    assert!(output.ok, "{output:?}");
    assert!(
        output.content.contains("no browser sessions"),
        "{}",
        output.content
    );
}

// --- browser.navigate ---------------------------------------------------------------------
//
// Navigation reuses a live CDP session, so nothing here launches a browser: the session-lookup
// and the landed-URL reporting go through a fake session, and every other case is a refusal that
// happens before the registry is consulted.

#[test]
fn browser_navigate_is_registered_with_its_arguments() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry
        .get("browser.navigate")
        .expect("browser.navigate registered");
    let spec = tool.spec();
    assert_eq!(spec.name, "browser.navigate");
    assert!(spec.schema["properties"]["session"].is_object());
    assert!(spec.schema["properties"]["url"].is_object());
    let required = spec.schema["required"].as_array().expect("required list");
    for field in ["session", "url"] {
        assert!(
            required.iter().any(|value| value == field),
            "browser.navigate must require `{field}`"
        );
    }
}

#[test]
fn browser_navigate_refuses_malformed_arguments() {
    let (_dir, ctx) = ctx();
    for args in [
        json!({"session": "browser-1"}),
        json!({"url": "https://example.com"}),
        json!({"session": 7, "url": "https://example.com"}),
        json!({"session": "browser-1", "url": false}),
    ] {
        let err = BrowserNavigate.run(&args, &ctx).unwrap_err();
        assert!(
            matches!(err, VikramError::ToolInput(_)),
            "{args} must be a tool-input error, got {err}"
        );
    }
}

#[test]
fn browser_navigate_with_an_unknown_session_fails_without_a_browser() {
    let (_dir, ctx) = ctx();
    let output = BrowserNavigate
        .run(
            &json!({"session": "browser-navigate-missing", "url": "https://example.com"}),
            &ctx,
        )
        .unwrap();
    assert!(!output.ok, "{output:?}");
    assert!(
        output.content.contains("unknown browser session"),
        "{}",
        output.content
    );
}

#[test]
fn browser_navigate_refuses_a_forbidden_scheme_before_the_session_lookup() {
    let (_dir, ctx) = ctx();
    for url in [
        "file:///etc/passwd",
        "data:text/html,<p>x</p>",
        "javascript:alert(1)",
    ] {
        let output = BrowserNavigate
            .run(
                &json!({"session": "browser-navigate-missing", "url": url}),
                &ctx,
            )
            .unwrap();
        assert!(!output.ok, "{url}: {output:?}");
        assert!(
            output.content.contains("not a URL the browser may load"),
            "{url}: {}",
            output.content
        );
        assert!(
            !output.content.contains("unknown browser session"),
            "the scheme is refused before the session is looked up: {}",
            output.content
        );
    }
}

#[test]
#[cfg(unix)]
fn browser_navigate_moves_the_callers_session_and_reports_the_landed_url() {
    crate::browser::cdp::insert_fake_session_landing_on(
        "bot:navigate-ok",
        "browser-navigate-ok",
        "https://example.com/final",
    );
    let ctx = ToolContext {
        bot: Some("navigate-ok".to_owned()),
        ..ToolContext::default()
    };

    let output = BrowserNavigate
        .run(
            &json!({"session": "browser-navigate-ok", "url": "http://example.com"}),
            &ctx,
        )
        .unwrap();
    assert!(output.ok, "{}", output.content);
    assert!(
        output.content.contains("https://example.com/final"),
        "the redirect target is what a caller needs: {}",
        output.content
    );

    // Another entity cannot drive the session by id, so the page stays its owner's.
    let other = ToolContext {
        bot: Some("navigate-other".to_owned()),
        ..ToolContext::default()
    };
    let output = BrowserNavigate
        .run(
            &json!({"session": "browser-navigate-ok", "url": "https://example.com"}),
            &other,
        )
        .unwrap();
    assert!(!output.ok, "{output:?}");
    assert!(
        output.content.contains("unknown browser session"),
        "{}",
        output.content
    );

    crate::browser::close_for("bot:navigate-ok", "browser-navigate-ok").unwrap();
}

#[test]
#[cfg(unix)]
fn browser_navigate_refuses_a_landing_the_scheme_policy_forbids() {
    crate::browser::cdp::insert_fake_session_landing_on(
        "bot:navigate-off",
        "browser-navigate-off",
        "file:///etc/passwd",
    );
    let ctx = ToolContext {
        bot: Some("navigate-off".to_owned()),
        ..ToolContext::default()
    };

    let output = BrowserNavigate
        .run(
            &json!({"session": "browser-navigate-off", "url": "https://example.com"}),
            &ctx,
        )
        .unwrap();
    assert!(!output.ok, "{output:?}");
    assert!(
        output.content.contains("not a URL the browser may load"),
        "{}",
        output.content
    );

    // The refusal is protocol-level, so the session survives and can still be closed.
    crate::browser::close_for("bot:navigate-off", "browser-navigate-off").unwrap();
}

// --- browser tabs, page search, accessibility, form controls -------------------------------
//
// The fake session answers CDP requests over a real loopback socket, so these tests drive the same
// code path a browser would: the tool, the registry lookup, the request, and the rendering of the
// answer. Nothing here needs Chromium installed.

#[test]
fn the_tab_and_page_tools_are_registered_with_their_arguments() {
    let registry = ToolRegistry::with_builtins();
    let expected: [(&str, &[&str]); 9] = [
        ("browser.tabs", &["session"]),
        ("browser.tab.open", &["session", "url"]),
        ("browser.tab.close", &["session", "target"]),
        ("browser.tab.switch", &["session", "target"]),
        ("browser.find", &["session", "query", "limit"]),
        ("browser.a11y", &["session"]),
        (
            "browser.select",
            &["session", "selector", "value", "checked"],
        ),
        ("browser.submit", &["session", "selector"]),
        ("browser.upload", &["session", "selector", "files"]),
    ];
    for (name, fields) in expected {
        let tool = registry
            .get(name)
            .unwrap_or_else(|| panic!("{name} registered"));
        assert_eq!(tool.spec().name, name);
        for field in fields {
            assert!(
                tool.spec().schema["properties"][*field].is_object(),
                "{name} must document `{field}`"
            );
        }
    }
}

#[test]
fn the_tab_and_page_tools_declare_their_permission_shapes() {
    let registry = ToolRegistry::with_builtins();
    let cases: [(&str, Value, ActionKind, SideEffect); 9] = [
        (
            "browser.tabs",
            json!({"session": "browser-1"}),
            ActionKind::Read,
            SideEffect::None,
        ),
        (
            "browser.tab.open",
            json!({"session": "browser-1", "url": "https://example.com"}),
            ActionKind::Network,
            SideEffect::None,
        ),
        (
            "browser.tab.close",
            json!({"session": "browser-1", "target": "T1"}),
            ActionKind::Execute,
            SideEffect::None,
        ),
        (
            "browser.tab.switch",
            json!({"session": "browser-1", "target": "T1"}),
            ActionKind::Execute,
            SideEffect::None,
        ),
        (
            "browser.find",
            json!({"session": "browser-1", "query": "needle"}),
            ActionKind::Read,
            SideEffect::None,
        ),
        (
            "browser.a11y",
            json!({"session": "browser-1"}),
            ActionKind::Read,
            SideEffect::None,
        ),
        (
            "browser.select",
            json!({"session": "browser-1", "selector": "#lang", "value": "en"}),
            ActionKind::Execute,
            SideEffect::LocalMutation,
        ),
        (
            "browser.submit",
            json!({"session": "browser-1", "selector": "#search"}),
            ActionKind::Execute,
            SideEffect::ExternalChange,
        ),
        (
            "browser.upload",
            json!({"session": "browser-1", "selector": "#file", "files": ["a.txt", "b.txt"]}),
            ActionKind::Execute,
            SideEffect::ExternalChange,
        ),
    ];
    for (name, args, action, side_effect) in cases {
        let tool = registry.get(name).unwrap_or_else(|| panic!("{name}"));
        let req = tool.permission(&args).unwrap();
        assert_eq!(req.action, action, "{name}");
        assert_eq!(req.verb, name, "{name}");
        assert_eq!(req.side_effect, side_effect, "{name}");
        assert_eq!(req.originating_trust, Trust::Model, "{name}");
    }

    // The resource says what the call will do, not just which session it names.
    let req = BrowserTabOpen
        .permission(&json!({"session": "browser-7", "url": "https://example.com/x"}))
        .unwrap();
    assert_eq!(req.resource, "browser-7: https://example.com/x");
    let req = BrowserUpload
        .permission(&json!({"session": "browser-7", "selector": "#f", "files": ["a", "b"]}))
        .unwrap();
    assert_eq!(req.resource, "browser-7: #f <- 2 file(s)");
    let req = BrowserTabClose
        .permission(&json!({"session": "browser-7"}))
        .unwrap();
    assert_eq!(req.resource, "browser-7: close the active page");
}

#[test]
fn the_tab_and_page_tools_refuse_a_permission_without_their_arguments() {
    for err in [
        BrowserTabs.permission(&json!({})).unwrap_err(),
        BrowserTabOpen
            .permission(&json!({"session": "browser-1"}))
            .unwrap_err(),
        BrowserTabOpen
            .permission(&json!({"url": "https://example.com"}))
            .unwrap_err(),
        BrowserTabClose.permission(&json!({})).unwrap_err(),
        BrowserTabSwitch
            .permission(&json!({"session": "browser-1"}))
            .unwrap_err(),
        BrowserFind
            .permission(&json!({"session": "browser-1"}))
            .unwrap_err(),
        BrowserA11y.permission(&json!({})).unwrap_err(),
        BrowserSelect
            .permission(&json!({"session": "browser-1"}))
            .unwrap_err(),
        BrowserSubmit
            .permission(&json!({"session": "browser-1"}))
            .unwrap_err(),
        BrowserUpload
            .permission(&json!({"session": "browser-1", "selector": "#f"}))
            .unwrap_err(),
    ] {
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
    }
}

#[test]
#[cfg(unix)]
fn a_tabs_listing_shows_only_the_callers_own_browser() {
    crate::browser::cdp::insert_fake_session_with("bot:tabs-a", "browser-tabs-a", |request| {
        match request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "Target.getTargets" => json!({"targetInfos": [
                {"targetId": "T1", "type": "page", "url": "https://example.com/", "title": "Example"}
            ]}),
            "Target.getTargetInfo" => json!({"targetInfo": {"targetId": "T1"}}),
            _ => json!({}),
        }
    });
    let (_dir, ctx) = ctx();
    let owner = ToolContext {
        bot: Some("tabs-a".to_owned()),
        ..ctx.clone()
    };
    let out = BrowserTabs
        .run(&json!({"session": "browser-tabs-a"}), &owner)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(
        out.content.contains("active target `T1`"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("Example — https://example.com/"),
        "{}",
        out.content
    );

    // Another bot cannot list the browser, and cannot switch inside it either.
    let other = ToolContext {
        bot: Some("tabs-b".to_owned()),
        ..ctx
    };
    let out = BrowserTabs
        .run(&json!({"session": "browser-tabs-a"}), &other)
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("unknown browser session"),
        "{}",
        out.content
    );
    let out = BrowserTabSwitch
        .run(
            &json!({"session": "browser-tabs-a", "target": "T1"}),
            &other,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("unknown browser session"),
        "{}",
        out.content
    );

    crate::browser::close_for("bot:tabs-a", "browser-tabs-a").unwrap();
}

#[test]
#[cfg(unix)]
fn closing_the_last_page_fails_and_says_how_to_get_another() {
    crate::browser::cdp::insert_fake_session_with("bot:tab-close", "browser-tab-close", |_| {
        json!({"targetInfos": [
            {"targetId": "T1", "type": "page", "url": "about:blank", "title": ""}
        ]})
    });
    let (_dir, ctx) = ctx();
    let ctx = ToolContext {
        bot: Some("tab-close".to_owned()),
        ..ctx
    };

    let out = BrowserTabClose
        .run(&json!({"session": "browser-tab-close"}), &ctx)
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("last page"), "{}", out.content);
    assert!(out.content.contains("browser.tab.open"), "{}", out.content);

    crate::browser::close_for("bot:tab-close", "browser-tab-close").unwrap();
}

#[test]
#[cfg(unix)]
fn a_page_search_returns_the_count_and_a_snippet_per_hit() {
    crate::browser::cdp::insert_fake_session_with("bot:find-a", "browser-find-a", |request| {
        if request.get("method").and_then(Value::as_str) == Some("Runtime.evaluate") {
            return json!({"result": {"type": "object", "value": {
                "count": 2,
                "matches": [
                    {"index": 1, "snippet": "…alpha needle one…"},
                    {"index": 2, "snippet": "needle two"}
                ]
            }}});
        }
        json!({})
    });
    let (_dir, ctx) = ctx();
    let ctx = ToolContext {
        bot: Some("find-a".to_owned()),
        ..ctx
    };

    let out = BrowserFind
        .run(
            &json!({"session": "browser-find-a", "query": "needle"}),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(
        out.content.contains("2 match(es) for `needle`"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("1. …alpha needle one…"),
        "{}",
        out.content
    );

    // An empty query is refused before the page is asked anything.
    let out = BrowserFind
        .run(&json!({"session": "browser-find-a", "query": "   "}), &ctx)
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("must not be empty"), "{}", out.content);

    crate::browser::close_for("bot:find-a", "browser-find-a").unwrap();
}

#[test]
#[cfg(unix)]
fn an_accessibility_snapshot_names_roles_and_values() {
    crate::browser::cdp::insert_fake_session_with("bot:ax-a", "browser-ax-a", |request| {
        if request.get("method").and_then(Value::as_str) == Some("Accessibility.getFullAXTree") {
            return json!({"nodes": [
                {"nodeId": "1", "ignored": false, "role": {"value": "RootWebArea"}, "name": {"value": "Demo"}, "childIds": ["2"]},
                {"nodeId": "2", "ignored": false, "role": {"value": "textbox"}, "name": {"value": "Email"}, "value": {"value": "a@b.c"}, "backendDOMNodeId": 7, "childIds": []}
            ]});
        }
        json!({})
    });
    let (_dir, ctx) = ctx();
    let ctx = ToolContext {
        bot: Some("ax-a".to_owned()),
        ..ctx
    };

    let out = BrowserA11y
        .run(&json!({"session": "browser-ax-a"}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(
        out.content.contains("2 accessibility node(s)"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("RootWebArea \"Demo\""),
        "{}",
        out.content
    );
    assert!(
        out.content
            .contains("textbox \"Email\" = \"a@b.c\" (backend #7)"),
        "{}",
        out.content
    );

    crate::browser::close_for("bot:ax-a", "browser-ax-a").unwrap();
}

#[test]
#[cfg(unix)]
fn selecting_an_option_reports_what_the_control_now_holds() {
    crate::browser::cdp::insert_fake_session_with(
        "bot:select-a",
        "browser-select-a",
        |_| json!({"result": {"type": "object", "value": {"status": "selected", "value": "fr"}}}),
    );
    let (_dir, ctx) = ctx();
    let ctx = ToolContext {
        bot: Some("select-a".to_owned()),
        ..ctx
    };

    let out = BrowserSelect
        .run(
            &json!({"session": "browser-select-a", "selector": "#lang", "value": "fr"}),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert_eq!(out.content, "selected `fr` in #lang");

    // Neither a value nor a checked flag is a call that cannot be described or run.
    let out = BrowserSelect
        .run(
            &json!({"session": "browser-select-a", "selector": "#lang"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("`value`"), "{}", out.content);

    crate::browser::close_for("bot:select-a", "browser-select-a").unwrap();
}

#[test]
#[cfg(unix)]
fn submitting_a_form_reports_where_it_went() {
    crate::browser::cdp::insert_fake_session_with(
        "bot:submit-a",
        "browser-submit-a",
        |_| json!({"result": {"type": "object", "value": {"status": "submitted", "action": "/search"}}}),
    );
    let (_dir, ctx) = ctx();
    let ctx = ToolContext {
        bot: Some("submit-a".to_owned()),
        ..ctx
    };

    let out = BrowserSubmit
        .run(
            &json!({"session": "browser-submit-a", "selector": "#q"}),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(
        out.content
            .contains("submitted the form containing #q (action /search)"),
        "{}",
        out.content
    );

    crate::browser::close_for("bot:submit-a", "browser-submit-a").unwrap();
}

#[test]
#[cfg(unix)]
fn an_upload_sets_the_files_and_never_leaves_the_workspace() {
    crate::browser::cdp::insert_fake_session_with("bot:upload-a", "browser-upload-a", |request| {
        match request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "Runtime.evaluate" => json!({"result": {"type": "string", "value": "file"}}),
            "DOM.getDocument" => json!({"root": {"nodeId": 1}}),
            "DOM.querySelector" => json!({"nodeId": 4}),
            _ => json!({}),
        }
    });
    let (dir, ctx) = ctx();
    std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
    let ctx = ToolContext {
        bot: Some("upload-a".to_owned()),
        ..ctx
    };

    let out = BrowserUpload
        .run(
            &json!({"session": "browser-upload-a", "selector": "#file", "files": ["note.txt"]}),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(
        out.content.contains("set 1 file(s) on #file"),
        "{}",
        out.content
    );

    // A path outside the workspace is a policy refusal, not a browser failure.
    let err = BrowserUpload
        .run(
            &json!({"session": "browser-upload-a", "selector": "#file", "files": ["../escape.txt"]}),
            &ctx,
        )
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }), "{err:?}");

    // A file that is not there is reported, with the path it resolved to.
    let out = BrowserUpload
        .run(
            &json!({"session": "browser-upload-a", "selector": "#file", "files": ["missing.txt"]}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("cannot read"), "{}", out.content);

    // So is a directory, which is never something a file input can hold.
    std::fs::create_dir_all(dir.path().join("folder")).unwrap();
    let out = BrowserUpload
        .run(
            &json!({"session": "browser-upload-a", "selector": "#file", "files": ["folder"]}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("is not a file"), "{}", out.content);

    // An empty list is a call that would do nothing.
    let out = BrowserUpload
        .run(
            &json!({"session": "browser-upload-a", "selector": "#file", "files": []}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("no files"), "{}", out.content);

    crate::browser::close_for("bot:upload-a", "browser-upload-a").unwrap();
}

#[test]
#[cfg(unix)]
fn a_session_screenshot_captures_the_live_page_and_writes_it() {
    crate::browser::cdp::insert_fake_session_with("bot:shot-a", "browser-shot-a", |request| {
        if request.get("method").and_then(Value::as_str) == Some("Page.captureScreenshot") {
            return json!({"data": "aGVsbG8="});
        }
        json!({})
    });
    let (dir, ctx) = ctx();
    let ctx = ToolContext {
        bot: Some("shot-a".to_owned()),
        ..ctx
    };

    let out = BrowserScreenshot
        .run(
            &json!({
                "session": "browser-shot-a",
                "path": "shots/live.png",
                "full_page": true,
                "format": "png"
            }),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("IMAGE:"), "{}", out.content);
    assert_eq!(
        std::fs::read(dir.path().join("shots/live.png")).unwrap(),
        b"hello"
    );

    // A session capture reads a page that is already open, so it declares a read.
    let req = BrowserScreenshot
        .permission(&json!({"session": "browser-shot-a", "path": "shots/live.png"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.side_effect, SideEffect::LocalMutation);

    crate::browser::close_for("bot:shot-a", "browser-shot-a").unwrap();
}

#[test]
fn a_screenshot_asks_for_exactly_one_of_a_url_or_a_session() {
    let (_dir, ctx) = ctx();

    let err = BrowserScreenshot
        .run(&json!({"path": "shot.png"}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
    assert!(
        BrowserScreenshot
            .permission(&json!({"path": "shot.png"}))
            .is_err()
    );

    let out = BrowserScreenshot
        .run(
            &json!({"url": "https://example.com", "session": "browser-1", "path": "shot.png"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("not both"), "{}", out.content);

    // A one-shot render is a browser that loads one page and leaves; it cannot extend the page
    // and it cannot write JPEG, so asking for either is refused rather than silently downgraded.
    let out = BrowserScreenshot
        .run(
            &json!({"url": "https://example.com", "path": "shot.png", "full_page": true}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("live `session`"), "{}", out.content);

    let out = BrowserScreenshot
        .run(
            &json!({"url": "https://example.com", "path": "shot.jpg", "format": "jpeg"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("PNG only"), "{}", out.content);

    let out = BrowserScreenshot
        .run(
            &json!({"session": "browser-1", "path": "shot.webp", "format": "webp"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("use png or jpeg"), "{}", out.content);
}

#[test]
fn a_screenshot_of_an_unknown_session_fails_before_a_browser_is_looked_for() {
    let (_dir, ctx) = ctx();
    let out = BrowserScreenshot
        .run(
            &json!({"session": "browser-does-not-exist", "path": "shot.png"}),
            &ctx,
        )
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("unknown browser session"),
        "{}",
        out.content
    );
}

#[test]
fn code_review_declares_read_permission() {
    let req = CodeReview.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "code.review");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn ask_user_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"ask_user".to_string()));
}

#[test]
fn permission_check_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"permission.check".to_string()));
}

#[test]
fn ask_user_declares_read_permission() {
    let req = AskUser.permission(&json!({"question": "q"})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "ask_user");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn ask_user_returns_structured_question() {
    let (_dir, ctx) = ctx();
    let out = AskUser
        .run(&json!({"question": "What is your name?"}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.starts_with("QUESTION:"));
    assert!(out.content.contains("What is your name?"));
    assert!(out.content.contains("Status: awaiting_user_response"));
}

#[test]
fn ask_user_includes_choices_as_json() {
    let (_dir, ctx) = ctx();
    let out = AskUser
        .run(
            &json!({"question": "Pick one", "choices": ["yes", "no"]}),
            &ctx,
        )
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("yes"));
    assert!(out.content.contains("no"));
    assert!(out.content.contains("Choices: [\"yes\",\"no\"]"));
}

#[test]
fn ask_user_generates_unique_request_ids() {
    let (_dir, ctx) = ctx();
    let a = AskUser.run(&json!({"question": "q1"}), &ctx).unwrap();
    let b = AskUser.run(&json!({"question": "q2"}), &ctx).unwrap();
    let id_a = a
        .content
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("QUESTION:");
    let id_b = b
        .content
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("QUESTION:");
    assert_ne!(id_a, id_b);
    assert!(!id_a.is_empty());
    assert!(!id_b.is_empty());
}

#[test]
fn permission_check_declares_read_permission() {
    let req = PermissionCheck
        .permission(&json!({"verb": "v", "resource": "r"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "permission.check");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn hive_create_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"hive.create".to_string()));
}

#[test]
fn hive_list_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"hive.list".to_string()));
}

#[test]
fn hive_show_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"hive.show".to_string()));
}

#[test]
fn hive_delegate_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"hive.delegate".to_string()));
}

#[test]
fn hive_delete_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"hive.delete".to_string()));
}

#[test]
fn hive_create_declares_write_permission() {
    let req = HiveCreate.permission(&json!({"name": "t"})).unwrap();
    assert_eq!(req.action, ActionKind::Write);
    assert_eq!(req.verb, "hive.create");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn hive_list_declares_read_permission() {
    let req = HiveList.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "hive.list");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn hive_show_declares_read_permission() {
    let req = HiveShow.permission(&json!({"name": "t"})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "hive.show");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn hive_delegate_declares_delegate_permission() {
    let req = HiveDelegate
        .permission(&json!({"hive": "t", "task": "x"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Delegate);
    assert_eq!(req.verb, "hive.delegate");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

#[test]
fn hive_delete_declares_write_permission() {
    let req = HiveDelete.permission(&json!({"name": "t"})).unwrap();
    assert_eq!(req.action, ActionKind::Write);
    assert_eq!(req.verb, "hive.delete");
    assert_eq!(req.side_effect, SideEffect::Destructive);
}

#[test]
fn bot_list_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"bot.list".to_string()));
}

#[test]
fn bot_show_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"bot.show".to_string()));
}

#[test]
fn bot_create_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"bot.create".to_string()));
}

#[test]
fn the_agent_aliases_of_bot_list_and_show_are_not_registered() {
    // `agent.list`/`agent.show` were exact duplicates of `bot.list`/`bot.show` — same store,
    // same rows — under a second vocabulary. They are gone; `bot.*` is the one spelling.
    let registry = ToolRegistry::with_builtins();
    let names = registry.names();
    assert!(!names.contains(&"agent.list".to_string()));
    assert!(!names.contains(&"agent.show".to_string()));
    assert!(names.contains(&"bot.list".to_string()));
    assert!(names.contains(&"bot.show".to_string()));
}

#[test]
fn bot_list_declares_read_permission() {
    let req = BotList.permission(&json!({})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "bot.list");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn bot_show_declares_read_permission() {
    let req = BotShow.permission(&json!({"name": "t"})).unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "bot.show");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn bot_create_declares_write_permission() {
    let req = BotCreate
        .permission(&json!({"name": "t", "role": "r", "description": "d"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Write);
    assert_eq!(req.verb, "bot.create");
    assert_eq!(req.side_effect, SideEffect::LocalMutation);
}

// --- language server tools -----------------------------------------------------------------
//
// No test here starts a language server: servers may not be installed, and a unit test that
// depended on rust-analyzer would pass or fail on the tester's machine. What is tested is the
// part that must never change — the tool surface and the permission shape — plus the failure
// paths that need no server at all.

#[test]
fn lsp_hover_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"lsp.hover".to_string()));
}

#[test]
fn lsp_definition_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"lsp.definition".to_string()));
}

#[test]
fn lsp_references_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"lsp.references".to_string()));
}

#[test]
fn lsp_symbols_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"lsp.symbols".to_string()));
}

#[test]
fn lsp_diagnostics_is_registered() {
    let registry = ToolRegistry::with_builtins();
    assert!(registry.names().contains(&"lsp.diagnostics".to_string()));
}

#[test]
fn lsp_position_tools_require_a_path_a_line_and_a_column() {
    let registry = ToolRegistry::with_builtins();
    for name in ["lsp.hover", "lsp.definition", "lsp.references"] {
        let spec = registry.get(name).expect(name).spec();
        assert_eq!(spec.schema["type"], "object");
        let required = spec.schema["required"].as_array().expect("required list");
        for field in ["path", "line", "column"] {
            assert!(
                required.iter().any(|value| value == field),
                "`{name}` must require `{field}`"
            );
            assert!(
                spec.schema["properties"][field].is_object(),
                "`{name}` must document `{field}`"
            );
        }
    }
}

#[test]
fn lsp_file_tools_require_only_a_path() {
    let registry = ToolRegistry::with_builtins();
    for name in ["lsp.symbols", "lsp.diagnostics"] {
        let spec = registry.get(name).expect(name).spec();
        let required = spec.schema["required"].as_array().expect("required list");
        assert_eq!(required.len(), 1, "`{name}` requires exactly `path`");
        assert_eq!(required[0], "path");
    }
}

#[test]
fn lsp_hover_declares_read_permission() {
    let req = LspHover
        .permission(&json!({"path": "src/main.rs", "line": 3, "column": 7}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "lsp.hover");
    assert_eq!(req.resource, "src/main.rs");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn lsp_definition_declares_read_permission() {
    let req = LspDefinition
        .permission(&json!({"path": "src/main.rs", "line": 3, "column": 7}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "lsp.definition");
    assert_eq!(req.resource, "src/main.rs");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn lsp_references_declares_read_permission() {
    let req = LspReferences
        .permission(&json!({"path": "src/main.rs", "line": 3, "column": 7}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "lsp.references");
    assert_eq!(req.resource, "src/main.rs");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn lsp_symbols_declares_read_permission() {
    let req = LspSymbols
        .permission(&json!({"path": "src/main.rs"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "lsp.symbols");
    assert_eq!(req.resource, "src/main.rs");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn lsp_diagnostics_declares_read_permission() {
    let req = LspDiagnostics
        .permission(&json!({"path": "src/main.rs"}))
        .unwrap();
    assert_eq!(req.action, ActionKind::Read);
    assert_eq!(req.verb, "lsp.diagnostics");
    assert_eq!(req.resource, "src/main.rs");
    assert_eq!(req.side_effect, SideEffect::None);
}

#[test]
fn lsp_tools_refuse_a_permission_without_a_path() {
    assert!(
        LspHover
            .permission(&json!({"line": 0, "column": 0}))
            .is_err()
    );
    assert!(LspSymbols.permission(&json!({})).is_err());
    assert!(LspDiagnostics.permission(&json!({})).is_err());
}

#[test]
fn lsp_tools_refuse_paths_outside_the_workspace() {
    let (_dir, ctx) = ctx();
    let err = LspHover
        .run(
            &json!({"path": "../../etc/passwd", "line": 0, "column": 0}),
            &ctx,
        )
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
    let err = LspSymbols
        .run(&json!({"path": "../../etc/passwd"}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
    let err = LspDiagnostics
        .run(&json!({"path": "/etc/passwd"}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::PolicyDenied { .. }));
}

#[test]
fn lsp_tools_report_a_missing_file_without_starting_a_server() {
    let (_dir, ctx) = ctx();
    let out = LspDefinition
        .run(&json!({"path": "nope.rs", "line": 0, "column": 0}), &ctx)
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("is not a readable file"),
        "{}",
        out.content
    );
    let out = LspSymbols.run(&json!({"path": "nope.rs"}), &ctx).unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("is not a readable file"),
        "{}",
        out.content
    );
}

#[test]
fn lsp_tools_reject_a_missing_or_non_integer_position() {
    let (_dir, ctx) = ctx();
    WriteFile
        .run(&json!({"path": "a.rs", "content": "fn main() {}"}), &ctx)
        .unwrap();
    let err = LspHover
        .run(&json!({"path": "a.rs", "column": 0}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
    assert!(err.to_string().contains("`line`"), "{err}");
    assert!(err.to_string().contains("missing"), "{err}");
    let err = LspHover
        .run(&json!({"path": "a.rs", "line": "0", "column": 0}), &ctx)
        .unwrap_err();
    assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
    assert!(err.to_string().contains("`line`"), "{err}");
    assert!(
        err.to_string().contains("string"),
        "a present wrong type says what arrived: {err}"
    );
    let err = LspHover
        .run(
            &json!({"path": "a.rs", "line": u32::MAX as u64 + 1, "column": 0}),
            &ctx,
        )
        .unwrap_err();
    assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
    assert!(err.to_string().contains("`line`"), "{err}");
    assert!(
        err.to_string().contains(&u32::MAX.to_string()),
        "the range is named: {err}"
    );
}

#[test]
fn lsp_on_an_unsupported_extension_names_the_override_variable() {
    let (_dir, ctx) = ctx();
    WriteFile
        .run(&json!({"path": "notes.txt", "content": "hello"}), &ctx)
        .unwrap();
    let out = LspHover
        .run(&json!({"path": "notes.txt", "line": 0, "column": 0}), &ctx)
        .unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("no language server for .txt"),
        "{}",
        out.content
    );
    assert!(out.content.contains("VIKRAM_LSP_TXT"), "{}", out.content);
}

// Real execution, not shape checks: each of these runs the tool and then looks at what it did
// to the filesystem, the shell or the network, so a tool that answers but does nothing fails.
#[test]
fn the_file_tools_create_edit_list_and_delete_for_real() {
    let (dir, ctx) = ctx();
    let written = WriteFile
        .run(
            &json!({"path": "notes/todo.md", "content": "# one\n"}),
            &ctx,
        )
        .unwrap();
    assert!(written.ok, "{}", written.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes/todo.md")).unwrap(),
        "# one\n",
        "the bytes are on disk, not only in the answer"
    );

    let edited = EditFile
        .run(
            &json!({"path": "notes/todo.md", "old_string": "# one", "new_string": "# two"}),
            &ctx,
        )
        .unwrap();
    assert!(edited.ok, "{}", edited.content);
    assert_eq!(
        ReadFile
            .run(&json!({"path": "notes/todo.md"}), &ctx)
            .unwrap()
            .content,
        "    1| # two\n",
        "reading back shows the edit, not the original"
    );

    let listed = ListDir.run(&json!({"path": "notes"}), &ctx).unwrap();
    assert!(listed.content.contains("todo.md"), "{}", listed.content);

    let deleted = DeleteFile
        .run(&json!({"path": "notes/todo.md"}), &ctx)
        .unwrap();
    assert!(deleted.ok, "{}", deleted.content);
    assert!(
        !dir.path().join("notes/todo.md").exists(),
        "the file is gone from disk, not just from the answer"
    );
}

#[test]
fn an_edit_that_cannot_find_its_old_string_fails_instead_of_guessing() {
    let (dir, ctx) = ctx();
    WriteFile
        .run(&json!({"path": "a.txt", "content": "alpha\n"}), &ctx)
        .unwrap();
    let out = EditFile.run(
        &json!({"path": "a.txt", "old_string": "nothing like this", "new_string": "beta"}),
        &ctx,
    );
    let failed = match out {
        Err(_) => true,
        Ok(output) => !output.ok,
    };
    assert!(failed, "an edit with no match must not report success");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "alpha\n",
        "a failed edit leaves the file alone"
    );
}

#[test]
fn a_shell_command_returns_its_real_output_and_exit_code() {
    let (_dir, ctx) = ctx();
    let out = RunShell
        .run(&json!({"command": "printf hello; exit 3"}), &ctx)
        .unwrap();
    assert!(out.content.contains("hello"), "{}", out.content);
    assert!(out.content.contains("[exit 3]"), "{}", out.content);
    assert!(!out.ok, "a non-zero exit is a failure, not a success");
}

#[test]
fn search_finds_the_text_the_file_tools_wrote() {
    let (_dir, ctx) = ctx();
    WriteFile
        .run(
            &json!({"path": "src/lib.rs", "content": "pub fn marker_xyz() {}\n"}),
            &ctx,
        )
        .unwrap();
    let out = SearchText
        .run(&json!({"query": "marker_xyz"}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("lib.rs"), "{}", out.content);
}

#[test]
fn git_status_runs_against_a_real_repository() {
    let (dir, ctx) = ctx();
    let init = RunShell
        .run(&json!({"command": "git init -q ."}), &ctx)
        .unwrap();
    assert!(init.ok, "{}", init.content);
    WriteFile
        .run(&json!({"path": "untracked.txt", "content": "x"}), &ctx)
        .unwrap();
    let out = Git.run(&json!({"subcommand": "status"}), &ctx).unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(
        out.content.contains("untracked.txt"),
        "status lists the file that is not committed yet: {}",
        out.content
    );
    assert!(dir.path().join(".git").exists());
}

#[test]
fn the_terminal_tool_drives_a_real_pty() {
    let (_dir, ctx) = ctx();
    let opened = TerminalTool
        .run(&json!({"action": "open", "session": "smoke"}), &ctx)
        .unwrap();
    assert!(opened.ok, "{}", opened.content);
    TerminalTool
        .run(
            &json!({"action": "write", "session": "smoke", "input": "echo pty-works\n"}),
            &ctx,
        )
        .unwrap();
    let mut seen = String::new();
    for _ in 0..40 {
        let read = TerminalTool
            .run(&json!({"action": "read", "session": "smoke"}), &ctx)
            .unwrap();
        seen.push_str(&read.content);
        if seen.contains("pty-works") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = TerminalTool.run(&json!({"action": "close", "session": "smoke"}), &ctx);
    assert!(
        seen.contains("pty-works"),
        "a real PTY echoes back what was typed: {seen}"
    );
}

#[test]
fn web_search_returns_sources_or_says_why_it_could_not() {
    let (_dir, ctx) = ctx();
    let out = WebSearch
        .run(
            &json!({"query": "rust programming language", "limit": 3}),
            &ctx,
        )
        .unwrap();
    if out.ok {
        assert!(
            out.content.contains("http"),
            "a successful search carries links: {}",
            out.content
        );
    } else {
        assert!(
            out.content.trim().len() > 10,
            "a failed search explains itself: {}",
            out.content
        );
    }
}

#[test]
fn memory_and_tasks_round_trip_through_their_own_store() {
    let dir = tempfile::tempdir().unwrap();
    let _env = crate::config::lock_security_env();
    unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
    let ctx = ToolContext {
        workspace_root: dir.path().to_path_buf(),
        sandbox: crate::sandbox::Sandbox::disabled("test context"),
        spill: crate::spill::Spill::disabled(),
        runtime: None,
        session: None,
        agent: None,
        bot: None,
        cancel: None,
    };

    let saved = MemorySave
        .run(&json!({"key": "tool-probe", "value": "remembered"}), &ctx)
        .unwrap();
    assert!(saved.ok, "{}", saved.content);
    let found = MemorySearch
        .run(&json!({"query": "remembered"}), &ctx)
        .unwrap();
    assert!(
        found.content.contains("tool-probe"),
        "a saved key is findable by what it says: {}",
        found.content
    );
    let listed = MemoryList.run(&json!({}), &ctx).unwrap();
    assert!(listed.content.contains("tool-probe"), "{}", listed.content);
    let removed = MemoryDelete
        .run(&json!({"key": "tool-probe"}), &ctx)
        .unwrap();
    assert!(removed.ok, "{}", removed.content);
    let after = MemoryList.run(&json!({}), &ctx).unwrap();
    assert!(
        !after.content.contains("tool-probe"),
        "a deleted key is gone from the listing: {}",
        after.content
    );

    let created = Task
        .run(&json!({"action": "create", "title": "probe"}), &ctx)
        .unwrap();
    assert!(created.ok, "{}", created.content);
    let tasks = Task.run(&json!({"action": "list"}), &ctx).unwrap();
    assert!(tasks.content.contains("probe"), "{}", tasks.content);
}

fn relation_ctx() -> (
    tempfile::TempDir,
    ToolContext,
    vikram_store::Store,
    std::sync::MutexGuard<'static, ()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let env = crate::config::lock_security_env();
    unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
    let store = vikram_store::Store::open(&crate::config::database_path()).unwrap();
    let ctx = ToolContext {
        workspace_root: dir.path().to_path_buf(),
        sandbox: crate::sandbox::Sandbox::disabled("test context"),
        spill: crate::spill::Spill::disabled(),
        runtime: None,
        session: None,
        agent: None,
        bot: None,
        cancel: None,
    };
    (dir, ctx, store, env)
}

#[test]
fn relation_tool_round_trips_scoped_to_the_active_identity() {
    let (_dir, ctx, store, _env) = relation_ctx();
    let user = store.create_user("alice", 1).unwrap();
    let profile = store.create_profile(&user.id, "default", 1).unwrap();
    store
        .set_active_identity(&vikram_store::ActiveIdentity {
            user: Some(user.id.clone()),
            profile: Some(profile.id.clone()),
            main_agent: None,
        })
        .unwrap();
    // Another user's relation must never surface through this identity's calls.
    let other = store.create_user("bob", 1).unwrap();
    let other_profile = store.create_profile(&other.id, "default", 1).unwrap();
    store
        .upsert_relation(&other.id, &other_profile.id, "person", "Mallory", 1)
        .unwrap();

    let saved = Relation
        .run(
            &json!({"action": "save", "kind": "person", "name": "Mom", "aliases": ["mother"], "closeness": 250}),
            &ctx,
        )
        .unwrap();
    assert!(saved.ok, "{}", saved.content);
    assert!(saved.content.contains("Mom"), "{}", saved.content);

    let got = Relation
        .run(
            &json!({"action": "get", "kind": "PERSON", "name": "mom"}),
            &ctx,
        )
        .unwrap();
    assert!(got.ok, "{}", got.content);
    assert!(got.content.contains("mother"), "{}", got.content);

    let row = store
        .get_relation(&user.id, &profile.id, "person", "Mom")
        .unwrap()
        .expect("saved row exists");
    assert_eq!(row.closeness, 100, "closeness is clamped to -100..=100");

    let listed = Relation.run(&json!({"action": "list"}), &ctx).unwrap();
    assert!(listed.content.contains("Mom"), "{}", listed.content);
    assert!(
        !listed.content.contains("Mallory"),
        "another user's relation must not list: {}",
        listed.content
    );

    let foreign_delete = Relation
        .run(
            &json!({"action": "delete", "kind": "person", "name": "Mallory"}),
            &ctx,
        )
        .unwrap();
    assert!(!foreign_delete.ok, "{}", foreign_delete.content);
    assert!(
        store
            .get_relation(&other.id, &other_profile.id, "person", "Mallory")
            .unwrap()
            .is_some(),
        "a scoped delete cannot reach another user's row"
    );

    let deleted = Relation
        .run(
            &json!({"action": "delete", "kind": "person", "name": "Mom"}),
            &ctx,
        )
        .unwrap();
    assert!(deleted.ok, "{}", deleted.content);
    let after = Relation.run(&json!({"action": "list"}), &ctx).unwrap();
    assert!(!after.content.contains("Mom"), "{}", after.content);
}

#[test]
fn relation_tool_records_and_reads_facts() {
    let (_dir, ctx, store, _env) = relation_ctx();
    let user = store.create_user("alice", 1).unwrap();
    let profile = store.create_profile(&user.id, "default", 1).unwrap();
    store
        .set_active_identity(&vikram_store::ActiveIdentity {
            user: Some(user.id.clone()),
            profile: Some(profile.id.clone()),
            main_agent: None,
        })
        .unwrap();
    Relation
        .run(
            &json!({"action": "save", "kind": "person", "name": "Mom"}),
            &ctx,
        )
        .unwrap();

    // A fact on a relation that does not exist is refused, not silently created.
    let missing = Relation
        .run(
            &json!({"action": "fact", "kind": "person", "name": "Nobody", "key": "k", "value": "v"}),
            &ctx,
        )
        .unwrap();
    assert!(!missing.ok, "{}", missing.content);

    let fact = Relation
        .run(
            &json!({"action": "fact", "kind": "person", "name": "Mom", "key": "allergic_to", "value": "shellfish", "source": "told"}),
            &ctx,
        )
        .unwrap();
    assert!(fact.ok, "{}", fact.content);

    let facts = Relation
        .run(
            &json!({"action": "facts", "kind": "person", "name": "Mom"}),
            &ctx,
        )
        .unwrap();
    assert!(
        facts.content.contains("allergic_to: shellfish"),
        "{}",
        facts.content
    );

    let got = Relation
        .run(
            &json!({"action": "get", "kind": "person", "name": "Mom"}),
            &ctx,
        )
        .unwrap();
    assert!(
        got.content.contains("allergic_to: shellfish"),
        "{}",
        got.content
    );

    let touched = Relation
        .run(
            &json!({"action": "touch", "kind": "person", "name": "Mom"}),
            &ctx,
        )
        .unwrap();
    assert!(touched.ok, "{}", touched.content);
    let row = store
        .get_relation(&user.id, &profile.id, "person", "Mom")
        .unwrap()
        .expect("row exists");
    assert!(row.last_seen_ms.is_some(), "touch stamps last_seen");

    // Oversized facts are refused before they reach the store.
    let huge = Relation
        .run(
            &json!({"action": "fact", "kind": "person", "name": "Mom", "key": "k", "value": "x".repeat(600)}),
            &ctx,
        )
        .unwrap_err();
    assert!(matches!(huge, VikramError::ToolInput(_)), "{huge:?}");
}

#[test]
fn relation_tool_denies_without_an_active_identity() {
    let (_dir, ctx, _store, _env) = relation_ctx();
    for action in ["list", "get", "save", "delete"] {
        let mut args = json!({"action": action});
        if action != "list" {
            args["kind"] = json!("person");
            args["name"] = json!("Mom");
        }
        let err = Relation.run(&args, &ctx).unwrap_err();
        assert!(
            matches!(err, VikramError::PolicyDenied { .. }),
            "{action} must deny-first without identity, got {err:?}"
        );
    }
}

#[test]
fn code_search_is_registered() {
    let registry = ToolRegistry::with_builtins();
    let tool = registry.get("code_search").expect("code_search registered");
    assert_eq!(tool.spec().name, "code_search");
    assert_eq!(tool.spec().schema["required"][0], "query");
}

#[test]
fn code_search_without_index_returns_helpful_error() {
    let (_dir, ctx) = ctx();
    let out = CodeSearch.run(&json!({"query": "foo"}), &ctx).unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(out.content.contains("no index"));
}

#[test]
fn code_search_with_index_returns_ranked_context() {
    let (dir, ctx) = ctx();
    std::fs::create_dir_all(dir.path().join(".vikram")).unwrap();
    let db = dir.path().join(".vikram").join("codeindex.db");
    std::fs::write(dir.path().join("a.rs"), "fn foo() {}\nstruct Bar {}\n").unwrap();
    let mut idx = vikram_codeindex::CodeIndex::open(dir.path(), &db).unwrap();
    idx.index(&[]).unwrap();
    let out = CodeSearch
        .run(&json!({"query": "foo", "limit": 5}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("foo"));
}

#[test]
fn the_host_inspection_tools_answer_without_a_model() {
    let (_dir, ctx) = ctx();
    let answers = vec![
        (
            "process",
            Process.run(&json!({"action": "list"}), &ctx).unwrap(),
        ),
        ("skill.list", SkillList.run(&json!({}), &ctx).unwrap()),
        ("plugin.list", PluginList.run(&json!({}), &ctx).unwrap()),
    ];
    for (name, out) in answers {
        assert!(out.ok, "{name} failed: {}", out.content);
        assert!(!out.content.trim().is_empty(), "{name} answered nothing");
    }
}

#[cfg(unix)]
#[test]
fn list_dir_handles_non_utf8_filenames() {
    use std::os::unix::ffi::OsStringExt;
    let (dir, ctx) = ctx();
    let bad = std::ffi::OsString::from_vec(vec![b'n', b'o', b'n', b'u', b't', b'f', 0xff, b'8']);
    std::fs::write(dir.path().join(&bad), "x").unwrap();
    let out = ListDir
        .run(&serde_json::json!({"path": "."}), &ctx)
        .unwrap();
    assert!(out.ok, "{}", out.content);
    let expected = bad.to_string_lossy();
    assert!(
        out.content.contains(expected.as_ref()),
        "expected lossy name in listing: {}",
        out.content
    );
}

#[test]
fn truncation_keeps_the_tail_and_names_what_was_dropped() {
    let mut text = String::new();
    for index in 0..1_500 {
        text.push_str(&format!("filler line {index:04}\n"));
    }
    text.push_str("error[E0308]: mismatched types in the last line\n");
    let cut = truncated(text.clone());
    assert!(
        cut.contains("error[E0308]: mismatched types in the last line"),
        "the tail — the reason the command ran — must survive: {}",
        &cut[cut.len().saturating_sub(200)..]
    );
    assert!(
        cut.contains("filler line 0000"),
        "the head survives too, so ordering context is not lost"
    );
    assert!(
        cut.contains("bytes elided"),
        "truncation is marked and names the elided span, never silent"
    );
    let marker_line = cut
        .lines()
        .find(|line| line.contains("bytes elided"))
        .expect("the marker is on its own line");
    let named: usize = marker_line
        .split(|c: char| !c.is_ascii_digit())
        .find(|token| !token.is_empty())
        .and_then(|digits| digits.parse().ok())
        .expect("the marker carries a byte count");
    assert!(named > 0, "the elided span is nonzero");
}
