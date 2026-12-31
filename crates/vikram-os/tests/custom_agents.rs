use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use tempfile::TempDir;
use vikram_os::custom_agents::{
    AgentDiscoveryIssue, AgentError, AgentIssueKind, AgentMode, AgentModel, AgentRegistry,
    CustomAgent, discover_agent_registry_with_home, discover_agent_registry_with_roots,
    discover_custom_agents_report_with_roots, discover_custom_agents_with_home,
    discover_custom_agents_with_roots, is_valid_agent_name, parse_config_agents,
    parse_custom_agent, validate_agent_name, validate_agents,
};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn names(agents: &[CustomAgent]) -> Vec<&str> {
    agents.iter().map(|agent| agent.name.as_str()).collect()
}

#[test]
fn parses_markdown_agent_fields_and_preserves_extras() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let file = ws.join(".vikram/agents/reviewer.md");
    write_file(
        &file,
        r##"---
description: "Review staged changes" # trailing comment
mode: subagent
model:
  providerID: openrouter
  model: openai/gpt-5
  variant: high
temperature: 0.25
top_p: 0.9
tools:
  read: true
  write: false
  custom_tool: true
permission:
  '*': ask
  bash: allow
  edit:
    '*': deny
    '*.rs': allow
hidden: true
disabled: false
steps: 12
color: "#ff6b6b"
request:
  headers:
    x-agent: native
custom_flag: retained
---

Review carefully.
"##,
    );

    let agents = discover_custom_agents_with_home(&ws, None);
    assert_eq!(agents.len(), 1);
    let agent = &agents[0];
    assert_eq!(agent.name, "reviewer");
    assert_eq!(agent.description.as_deref(), Some("Review staged changes"));
    assert_eq!(agent.mode, AgentMode::Subagent);
    assert_eq!(
        agent.model,
        Some(AgentModel {
            provider: "openrouter".to_owned(),
            model: "openai/gpt-5".to_owned(),
            variant: Some("high".to_owned()),
        })
    );
    assert_eq!(agent.temperature, Some(0.25));
    assert_eq!(agent.top_p, Some(0.9));
    assert_eq!(agent.prompt.as_deref(), Some("Review carefully."));
    assert_eq!(agent.tools.get("read"), Some(&true));
    assert_eq!(agent.tools.get("write"), Some(&false));
    assert_eq!(agent.tools.get("custom_tool"), Some(&true));
    assert_eq!(agent.tools.get("*"), None);
    let permission = agent.permission.as_ref().unwrap();
    assert_eq!(permission["*"], json!("ask"));
    assert_eq!(permission["bash"], json!("allow"));
    assert_eq!(permission["edit"]["*"], json!("deny"));
    assert_eq!(permission["edit"]["*.rs"], json!("allow"));
    assert!(agent.hidden);
    assert!(!agent.disabled);
    assert_eq!(agent.steps, Some(12));
    assert_eq!(agent.color.as_deref(), Some("#ff6b6b"));
    assert_eq!(agent.source.as_ref(), Some(&file));
    assert_eq!(
        agent.options.get("request"),
        Some(&json!({"headers": {"x-agent": "native"}}))
    );
    assert_eq!(agent.options.get("custom_flag"), Some(&json!("retained")));
}

#[test]
fn parses_flow_frontmatter_quoted_values_and_legacy_aliases() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let agents_dir = ws.join(".vikram/agents");
    write_file(
        &agents_dir.join("flow.md"),
        r##"---
description: 'It''s quoted # not a comment' # trailing comment
mode: all
model: { providerID: example, model: chat, variant: fast }
tools: { read: true, "*": false }
permission: { "*": allow, edit: { "*": deny, "*.rs": allow } }
disable: true
maxSteps: 4
---
Flow body.
"##,
    );
    write_file(
        &agents_dir.join("legacy-model.md"),
        r#"---
model: example/chat
variant: high
temperature: 0.5
prompt: Frontmatter prompt
maxSteps: 8
---
"#,
    );
    write_file(
        &agents_dir.join("block-prompt.md"),
        r#"---
prompt: |
  First line
  Second line
---
"#,
    );
    write_file(
        &agents_dir.join("body-wins.md"),
        "---\nprompt: Ignored prompt\n---\nBody prompt wins.\n",
    );
    write_file(
        &agents_dir.join("standalone-variant.md"),
        "---\nvariant: high\n---\nNo model.\n",
    );

    let agents = discover_custom_agents_with_home(&ws, None);
    assert_eq!(
        names(&agents),
        vec![
            "block-prompt",
            "body-wins",
            "flow",
            "legacy-model",
            "standalone-variant"
        ]
    );

    let flow = &agents[2];
    assert_eq!(
        flow.description.as_deref(),
        Some("It's quoted # not a comment")
    );
    assert_eq!(flow.mode, AgentMode::All);
    assert_eq!(flow.model.as_ref().unwrap().as_short(), "example/chat#fast");
    assert_eq!(flow.tools.get("read"), Some(&true));
    assert_eq!(flow.tools.get("*"), Some(&false));
    assert_eq!(
        flow.permission.as_ref().unwrap()["edit"]["*.rs"],
        json!("allow")
    );
    assert!(flow.disabled);
    assert_eq!(flow.steps, Some(4));
    assert_eq!(flow.prompt.as_deref(), Some("Flow body."));

    let legacy = &agents[3];
    assert_eq!(
        legacy.model.as_ref().unwrap().as_short(),
        "example/chat#high"
    );
    assert_eq!(legacy.temperature, Some(0.5));
    assert_eq!(legacy.steps, Some(8));
    assert_eq!(legacy.prompt.as_deref(), Some("Frontmatter prompt"));

    let block = &agents[0];
    assert_eq!(block.prompt.as_deref(), Some("First line\nSecond line"));

    let body_wins = &agents[1];
    assert_eq!(body_wins.prompt.as_deref(), Some("Body prompt wins."));

    let standalone = &agents[4];
    assert_eq!(standalone.model, None);
}

#[test]
fn parses_direct_markdown_with_prompt_and_errors() {
    let agent = parse_custom_agent(
        "reviewer",
        "---\nsystem: Native system\nmode: primary\n---\nMarkdown body\n",
        None,
    )
    .unwrap();
    assert_eq!(agent.name, "reviewer");
    assert_eq!(agent.prompt.as_deref(), Some("Markdown body"));
    assert_eq!(agent.mode, AgentMode::Primary);
    assert_eq!(agent.source, None);

    let no_frontmatter = parse_custom_agent("plain", "Just instructions.", None).unwrap();
    assert_eq!(no_frontmatter.prompt.as_deref(), Some("Just instructions."));
    assert_eq!(no_frontmatter.mode, AgentMode::Primary);
    assert_eq!(no_frontmatter.description, None);

    assert_eq!(
        parse_custom_agent("reviewer", "   \n", None),
        Err(AgentError::EmptyDocument)
    );
    assert_eq!(
        parse_custom_agent("reviewer", "---\ndescription: nope\nBody", None),
        Err(AgentError::UnterminatedFrontmatter)
    );
    assert!(matches!(
        parse_custom_agent("reviewer", "---\ntools: { read: true\n---\nBody", None),
        Err(AgentError::InvalidFrontmatter { .. })
    ));
    assert!(matches!(
        parse_custom_agent("reviewer", "---\nmode: banana\n---\nBody", None),
        Err(AgentError::InvalidField { field, .. }) if field == "mode"
    ));
    assert!(matches!(
        parse_custom_agent(
            "reviewer",
            "---\ntemperature: not-a-number\n---\nBody",
            None
        ),
        Err(AgentError::InvalidField { field, .. }) if field == "temperature"
    ));
    assert!(matches!(
        parse_custom_agent(
            "reviewer",
            "---\npermission:\n  bash: maybe\n---\nBody",
            None
        ),
        Err(AgentError::InvalidField { field, .. }) if field == "permission"
    ));
    assert!(matches!(
        parse_custom_agent("rev iewer", "Body", None),
        Err(AgentError::InvalidName(_))
    ));
    assert!(matches!(
        parse_custom_agent("reviewer", "---\nname: \"Bad Name\"\n---\nBody", None),
        Err(AgentError::InvalidName(_))
    ));
}

#[test]
fn discovery_precedence_nested_names_and_compat_roots() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let vikram_home = dir.path().join("vikram-home");
    let opencode_home = dir.path().join("opencode-home");

    write_file(
        &opencode_home.join("agents/shared.md"),
        "---\ndescription: opencode user\n---\nBody\n",
    );
    write_file(
        &vikram_home.join("agents/shared.md"),
        "---\ndescription: vikram user\n---\nBody\n",
    );
    write_file(
        &ws.join(".opencode/agents/shared.md"),
        "---\ndescription: opencode project\n---\nBody\n",
    );
    write_file(
        &ws.join(".vikram/agents/shared.md"),
        "---\ndescription: vikram project\n---\nBody\n",
    );
    write_file(
        &opencode_home.join("agents/opencode-user.md"),
        "---\ndescription: only opencode user\n---\nBody\n",
    );
    write_file(
        &vikram_home.join("agent/vikram-user.md"),
        "---\ndescription: only vikram user\n---\nBody\n",
    );
    write_file(
        &ws.join(".opencode/agent/opencode-project.md"),
        "---\ndescription: only opencode project\n---\nBody\n",
    );
    write_file(
        &ws.join(".vikram/agents/team/Helper Bot.md"),
        "---\ndescription: nested\n---\nBody\n",
    );

    let report =
        discover_custom_agents_report_with_roots(&ws, Some(&vikram_home), Some(&opencode_home));
    assert_eq!(
        names(&report.agents),
        vec![
            "opencode-project",
            "opencode-user",
            "shared",
            "team/helper-bot",
            "vikram-user"
        ]
    );
    let shared = report
        .agents
        .iter()
        .find(|agent| agent.name == "shared")
        .unwrap();
    assert_eq!(shared.description.as_deref(), Some("vikram project"));
    assert_eq!(
        shared.source.as_deref(),
        Some(ws.join(".vikram/agents/shared.md").as_path())
    );

    let duplicates: Vec<&AgentDiscoveryIssue> = report
        .issues
        .iter()
        .filter(|issue| issue.kind == AgentIssueKind::DuplicateName)
        .collect();
    assert_eq!(duplicates.len(), 3);
    assert!(
        duplicates
            .iter()
            .all(|issue| issue.name.as_deref() == Some("shared"))
    );

    // Explicit home stays hermetic: OpenCode user root is not read unless supplied.
    let home_only = discover_custom_agents_with_home(&ws, Some(&vikram_home));
    assert!(!home_only.iter().any(|agent| agent.name == "opencode-user"));
    assert!(
        home_only
            .iter()
            .any(|agent| agent.name == "opencode-project")
    );
    assert!(home_only.iter().any(|agent| agent.name == "vikram-user"));
    assert_eq!(
        home_only
            .iter()
            .find(|agent| agent.name == "shared")
            .unwrap()
            .description
            .as_deref(),
        Some("vikram project")
    );

    let roots_only =
        discover_custom_agents_with_roots(&ws, Some(&vikram_home), Some(&opencode_home));
    assert_eq!(names(&roots_only), names(&report.agents));
}

#[test]
fn legacy_mode_directories_force_primary() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    write_file(
        &ws.join(".vikram/modes/plan.md"),
        "---\nmode: subagent\ndescription: Plan mode\n---\nMake a plan.\n",
    );
    write_file(&ws.join(".vikram/mode/build.md"), "Build it.\n");
    write_file(
        &ws.join(".vikram/agents/all-rounder.md"),
        "---\nmode: all\n---\nAll.\n",
    );
    write_file(&ws.join(".vikram/agents/default.md"), "Default.\n");
    write_file(
        &ws.join(".vikram/agents/helper.md"),
        "---\nmode: subagent\n---\nHelp.\n",
    );

    let agents = discover_custom_agents_with_home(&ws, None);
    let by_name: BTreeMap<&str, &CustomAgent> = agents
        .iter()
        .map(|agent| (agent.name.as_str(), agent))
        .collect();
    assert_eq!(by_name["plan"].mode, AgentMode::Primary);
    assert_eq!(by_name["build"].mode, AgentMode::Primary);
    assert_eq!(by_name["default"].mode, AgentMode::Primary);
    assert_eq!(by_name["all-rounder"].mode, AgentMode::All);
    assert_eq!(by_name["helper"].mode, AgentMode::Subagent);
}

#[test]
fn malformed_files_and_invalid_names_are_reported_without_panicking() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let agents_dir = ws.join(".vikram/agents");

    write_file(&agents_dir.join("valid.md"), "Just a body.\n");
    write_file(
        &agents_dir.join("unterminated.md"),
        "---\ndescription: nope\nBody",
    );
    write_file(
        &agents_dir.join("malformed-flow.md"),
        "---\ntools: { read: true\n---\nBody",
    );
    write_file(
        &agents_dir.join("bad-mode.md"),
        "---\nmode: banana\n---\nBody",
    );
    write_file(
        &agents_dir.join("bad-permission.md"),
        "---\npermission:\n  bash: maybe\n---\nBody",
    );
    write_file(
        &agents_dir.join("invalid-name.md"),
        "---\nname: \"Bad Name\"\n---\nBody",
    );
    write_file(&agents_dir.join("empty.md"), "");
    write_file(&agents_dir.join("notes.txt"), "not markdown");
    write_file(
        &ws.join(".vikram/agents/.hidden.md"),
        "---\ndescription: hidden file name\n---\nBody\n",
    );
    write_file(
        &ws.join(".vikram/agents/node_modules/pkg/README.md"),
        "---\ndescription: dependency\n---\nBody\n",
    );

    let report = discover_custom_agents_report_with_roots(&ws, None, None);
    assert_eq!(names(&report.agents), vec!["valid"]);
    assert_eq!(report.agents[0].prompt.as_deref(), Some("Just a body."));

    let parse_errors: Vec<&AgentDiscoveryIssue> = report
        .issues
        .iter()
        .filter(|issue| issue.kind == AgentIssueKind::ParseError)
        .collect();
    assert_eq!(parse_errors.len(), 5, "issues: {:?}", report.issues);
    let invalid_names: Vec<&AgentDiscoveryIssue> = report
        .issues
        .iter()
        .filter(|issue| issue.kind == AgentIssueKind::InvalidName)
        .collect();
    assert_eq!(invalid_names.len(), 1);
    assert_eq!(invalid_names[0].name.as_deref(), Some("invalid-name"));
    assert!(report.issues.iter().all(|issue| issue.source.is_some()));
}

#[test]
fn disabled_hidden_and_registry_lists() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let vikram_home = dir.path().join("home");
    let project_agents = ws.join(".vikram/agents");

    write_file(
        &project_agents.join("visible-primary.md"),
        "---\nmode: primary\n---\nVisible.\n",
    );
    write_file(
        &project_agents.join("all-agent.md"),
        "---\nmode: all\n---\nAll.\n",
    );
    write_file(
        &project_agents.join("subagent.md"),
        "---\nmode: subagent\n---\nSub.\n",
    );
    write_file(
        &project_agents.join("hidden-subagent.md"),
        "---\nmode: subagent\nhidden: true\n---\nHidden sub.\n",
    );
    write_file(
        &project_agents.join("hidden-all.md"),
        "---\nmode: all\nhidden: true\n---\nHidden all.\n",
    );
    write_file(
        &project_agents.join("disabled.md"),
        "---\ndisabled: true\n---\nDisabled.\n",
    );
    write_file(
        &project_agents.join("legacy-disable.md"),
        "---\ndisable: true\n---\nDisabled legacy.\n",
    );
    write_file(
        &vikram_home.join("agents/shared.md"),
        "---\ndescription: user copy\n---\nUser body.\n",
    );
    write_file(
        &project_agents.join("shared.md"),
        "---\ndisabled: true\n---\nProject disables it.\n",
    );

    let report = discover_custom_agents_report_with_roots(&ws, Some(&vikram_home), None);
    let by_name: BTreeMap<&str, &CustomAgent> = report
        .agents
        .iter()
        .map(|agent| (agent.name.as_str(), agent))
        .collect();
    assert!(by_name["disabled"].disabled);
    assert!(by_name["legacy-disable"].disabled);
    assert!(by_name["shared"].disabled);
    assert!(by_name["hidden-subagent"].hidden);
    assert!(by_name["hidden-all"].hidden);

    let registry = AgentRegistry::from_agents(report.agents);
    assert!(registry.get("disabled").is_none());
    assert!(registry.get("legacy-disable").is_none());
    assert!(registry.get("shared").is_none());
    assert!(registry.resolve("hidden-subagent").is_some());
    assert!(registry.validate().is_ok());

    assert_eq!(
        names(&registry.list_all().into_iter().cloned().collect::<Vec<_>>()),
        vec![
            "all-agent",
            "hidden-all",
            "hidden-subagent",
            "subagent",
            "visible-primary"
        ]
    );
    let primary: Vec<&str> = registry
        .list_primary()
        .into_iter()
        .map(|agent| agent.name.as_str())
        .collect();
    assert_eq!(primary, vec!["all-agent", "visible-primary"]);
    let subagents: Vec<&str> = registry
        .list_subagent()
        .into_iter()
        .map(|agent| agent.name.as_str())
        .collect();
    assert_eq!(subagents, vec!["all-agent", "subagent"]);
}

#[test]
fn duplicate_names_and_name_validation_are_reported() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    write_file(
        &ws.join(".vikram/agent/reviewer.md"),
        "---\ndescription: agent dir\n---\nBody\n",
    );
    write_file(
        &ws.join(".vikram/agents/reviewer.md"),
        "---\ndescription: agents dir\n---\nBody\n",
    );

    let report = discover_custom_agents_report_with_roots(&ws, None, None);
    assert_eq!(report.agents.len(), 1);
    assert_eq!(report.agents[0].description.as_deref(), Some("agents dir"));
    assert_eq!(
        report
            .issues
            .iter()
            .filter(|issue| issue.kind == AgentIssueKind::DuplicateName)
            .count(),
        1
    );

    let first = parse_custom_agent("dup", "First body", Some(ws.join("first.md"))).unwrap();
    let second = parse_custom_agent("dup", "Second body", Some(ws.join("second.md"))).unwrap();
    let issues = validate_agents(&[first, second]);
    assert!(
        issues
            .iter()
            .any(|issue| issue.kind == AgentIssueKind::DuplicateName)
    );

    let mut invalid = parse_custom_agent("valid", "Body", None).unwrap();
    invalid.name = "bad name".to_owned();
    let issues = validate_agents(&[invalid]);
    assert!(
        issues
            .iter()
            .any(|issue| issue.kind == AgentIssueKind::InvalidName)
    );

    assert!(validate_agent_name("team/helper").is_ok());
    assert!(is_valid_agent_name("reviewer:fast"));
    assert!(!is_valid_agent_name("bad name"));
    assert!(!is_valid_agent_name("../escape"));
    assert!(!is_valid_agent_name("slash/"));

    let mut registry = AgentRegistry::new();
    let mut invalid_agent = parse_custom_agent("valid", "Body", None).unwrap();
    invalid_agent.name = "bad/../name".to_owned();
    assert!(matches!(
        registry.insert(invalid_agent),
        Err(AgentError::InvalidName(_))
    ));
    assert!(registry.agents.is_empty());
}

#[cfg(unix)]
#[test]
fn symlink_cycles_and_nested_directories_are_safe() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let agents_dir = ws.join(".vikram/agents");
    write_file(&agents_dir.join("one.md"), "One body.\n");
    write_file(
        &agents_dir.join("nested/deep/two.md"),
        "---\ndescription: nested\n---\nTwo body.\n",
    );
    write_file(&agents_dir.join(".git/config.md"), "Ignored.\n");
    std::fs::create_dir_all(agents_dir.join("node_modules/dep")).unwrap();
    write_file(
        &agents_dir.join("node_modules/dep/readme.md"),
        "Ignored dependency.\n",
    );
    symlink(&agents_dir, agents_dir.join("loop")).unwrap();
    symlink(agents_dir.join("one.md"), agents_dir.join("linked.md")).unwrap();

    let agents = discover_custom_agents_with_home(&ws, None);
    assert_eq!(names(&agents), vec!["linked", "nested/deep/two", "one"]);
    assert_eq!(agents[0].prompt.as_deref(), Some("One body."));
    assert_eq!(agents[1].prompt.as_deref(), Some("Two body."));
    assert_eq!(agents[2].prompt.as_deref(), Some("One body."));
}

#[test]
fn config_agents_parse_merge_and_override_markdown() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let vikram_home = dir.path().join("home");
    write_file(
        &ws.join(".vikram/agents/reviewer.md"),
        "---\ndescription: markdown reviewer\n---\nMarkdown body.\n",
    );
    write_file(
        &ws.join(".vikram/agents/disabled-by-config.md"),
        "---\ndescription: active markdown\n---\nBody.\n",
    );

    let config = json!({
        "agent": {
            "legacy": {
                "description": "legacy agent",
                "model": "example/chat",
                "variant": "high",
                "tools": {"edit": false},
                "disable": false,
                "permission": {"bash": "ask"}
            },
            "shared": {"description": "from legacy"}
        },
        "mode": {
            "plan": {
                "description": "legacy mode",
                "mode": "subagent"
            }
        },
        "agents": {
            "shared": {
                "description": "from native",
                "system": "Native prompt",
                "mode": "subagent",
                "hidden": true,
                "color": "#112233",
                "steps": 10,
                "temperature": 0.7,
                "permissions": [
                    {"action": "edit", "resource": "*", "effect": "deny"}
                ],
                "request": {"headers": {"x": "y"}},
                "custom": 42
            },
            "flow": {
                "model": "openai/gpt-5#high",
                "temperature": 0.5,
                "maxSteps": 5,
                "disabled": false,
                "options": {"foo": "bar"}
            },
            "reviewer": {
                "description": "config reviewer"
            },
            "disabled-by-config": {
                "disabled": true
            }
        }
    });

    let parsed = parse_config_agents(&config).unwrap();
    assert_eq!(
        names(&parsed),
        vec![
            "disabled-by-config",
            "flow",
            "legacy",
            "plan",
            "reviewer",
            "shared"
        ]
    );
    let by_name: BTreeMap<&str, &CustomAgent> = parsed
        .iter()
        .map(|agent| (agent.name.as_str(), agent))
        .collect();

    let legacy = by_name["legacy"];
    assert_eq!(legacy.description.as_deref(), Some("legacy agent"));
    assert_eq!(
        legacy.model.as_ref().unwrap().as_short(),
        "example/chat#high"
    );
    assert_eq!(legacy.tools.get("edit"), Some(&false));
    assert_eq!(legacy.permission, Some(json!({"bash": "ask"})));

    let plan = by_name["plan"];
    assert_eq!(plan.description.as_deref(), Some("legacy mode"));
    assert_eq!(plan.mode, AgentMode::Primary);

    let shared = by_name["shared"];
    assert_eq!(shared.description.as_deref(), Some("from native"));
    assert_eq!(shared.prompt.as_deref(), Some("Native prompt"));
    assert_eq!(shared.mode, AgentMode::Subagent);
    assert!(shared.hidden);
    assert_eq!(shared.color.as_deref(), Some("#112233"));
    assert_eq!(shared.steps, Some(10));
    assert_eq!(shared.temperature, Some(0.7));
    assert_eq!(
        shared.permission,
        Some(json!([{"action": "edit", "resource": "*", "effect": "deny"}]))
    );
    assert_eq!(
        shared.options.get("request"),
        Some(&json!({"headers": {"x": "y"}}))
    );
    assert_eq!(shared.options.get("custom"), Some(&json!(42)));

    let flow = by_name["flow"];
    assert_eq!(flow.model.as_ref().unwrap().as_short(), "openai/gpt-5#high");
    assert_eq!(flow.temperature, Some(0.5));
    assert_eq!(flow.steps, Some(5));
    assert_eq!(flow.options.get("foo"), Some(&json!("bar")));
    assert!(by_name["disabled-by-config"].disabled);

    let standalone = AgentRegistry::from_config_value(&config).unwrap();
    assert!(standalone.resolve("legacy").is_some());
    assert!(standalone.resolve("disabled-by-config").is_none());
    assert_eq!(
        standalone
            .resolve("reviewer")
            .unwrap()
            .description
            .as_deref(),
        Some("config reviewer")
    );

    let registry =
        discover_agent_registry_with_roots(&ws, Some(&vikram_home), None, Some(&config)).unwrap();
    assert_eq!(
        registry.resolve("reviewer").unwrap().description.as_deref(),
        Some("config reviewer")
    );
    assert!(registry.resolve("disabled-by-config").is_none());
    assert!(registry.resolve("legacy").is_some());

    let home_registry = discover_agent_registry_with_home(&ws, Some(&vikram_home));
    assert_eq!(
        home_registry
            .resolve("reviewer")
            .unwrap()
            .description
            .as_deref(),
        Some("markdown reviewer")
    );
    assert!(home_registry.resolve("disabled-by-config").is_some());
}

#[test]
fn config_errors_are_clear() {
    assert!(matches!(
        parse_config_agents(&json!([])),
        Err(AgentError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": []})),
        Err(AgentError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": {"ok": "not-object"}})),
        Err(AgentError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": {"bad name": {"description": "x"}}})),
        Err(AgentError::InvalidName(_))
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": {"ok": {"mode": "unknown"}}})),
        Err(AgentError::InvalidField { field, .. }) if field == "mode"
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": {"ok": {"steps": 0}}})),
        Err(AgentError::InvalidField { field, .. }) if field == "steps"
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": {"ok": {"model": "missing-provider"}}})),
        Err(AgentError::InvalidField { field, .. }) if field == "model"
    ));
    assert!(matches!(
        parse_config_agents(&json!({"agents": {"ok": {"permissions": [{"action": "edit"}]}}})),
        Err(AgentError::InvalidField { field, .. }) if field == "permissions"
    ));
    assert!(matches!(
        AgentRegistry::from_config_value(&json!({"agents": {"ok": {"mode": "nope"}}})),
        Err(AgentError::InvalidField { field, .. }) if field == "mode"
    ));
    assert_eq!(
        AgentError::EmptyDocument.to_string(),
        "agent markdown document is empty"
    );
    assert!(
        AgentError::InvalidName("x".into())
            .to_string()
            .contains("x")
    );
}

#[test]
fn discovery_roots_function_handles_missing_directories() {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("empty-workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let agents = discover_custom_agents_with_roots(&ws, None, None);
    assert!(agents.is_empty());
    let registry = AgentRegistry::new();
    assert!(registry.list_all().is_empty());
    assert!(registry.resolve("anything").is_none());
    assert!(registry.validate().is_ok());
    assert!(Value::Null.is_null());
}
