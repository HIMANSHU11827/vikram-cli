//! Current-facing docs must agree with the code they describe.
//!
//! Every count below has drifted at least once: the docs said 160 tools with 179 registered, 13
//! default tools with 23 in `Core`, 42 commands with 50 in the table, 14 hooks with 17 wired, and
//! 23 crates with 24 members. Nothing failed when they drifted, because prose does not compile.
//! This test is the alarm: it computes each number from the same source the product reads and
//! fails on the phrase that quotes a stale one.
//!
//! Historical documents — a roadmap verified against an old commit, a release note — are
//! deliberately excluded. They are allowed to describe the tree as it was.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root is reachable from the crate")
}

fn read(relative: &str) -> String {
    std::fs::read_to_string(root().join(relative))
        .unwrap_or_else(|err| panic!("read {relative}: {err}"))
}

fn assert_has(doc: &str, relative: &str, needle: &str) {
    // Line wrapping is not a content change: a sentence that reflows still says the same thing.
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        squeeze(doc).contains(&squeeze(needle)),
        "{relative} no longer says `{needle}`; the count drifted from the code"
    );
}

fn registered_tools() -> usize {
    vikram_runtime::tools::ToolRegistry::with_builtins()
        .names()
        .len()
}

fn core_tools() -> usize {
    vikram_runtime::tools::ToolRegistry::with_builtins()
        .names()
        .iter()
        .filter(|name| {
            vikram_runtime::tools::family_of(name) == Some(vikram_runtime::tools::ToolFamily::Core)
        })
        .count()
}

/// The number of entries between `members = [` and the closing `]` in the root manifest.
fn workspace_crates() -> usize {
    let manifest = read("Cargo.toml");
    let (_, rest) = manifest
        .split_once("members = [")
        .expect("the workspace lists its members");
    let (members, _) = rest.split_once(']').expect("the member list is closed");
    members
        .lines()
        .filter(|line| line.trim_start().starts_with('"'))
        .count()
}

#[test]
fn the_counts_the_docs_quote_are_the_counts_the_code_holds() {
    let tools = registered_tools();
    let core = core_tools();
    let commands = vikram_tui::commands::COMMANDS.len();
    let hooks = vikram_runtime::hooks::HookPoint::ALL.len();
    let stages = vikram_runtime::pipeline::StagePoint::ALL.len();
    let crates = workspace_crates();
    let schema_tokens = vikram_runtime::tools::MAX_SCHEMA_TOKENS;
    let schema_prose = format_tokens(schema_tokens);
    let schema_literal = format_tokens_underscore(schema_tokens);

    // The room this test protects. If one of these ever reads as a surprise, the count came from
    // the code and the prose below is what needs to move.
    assert_eq!(
        tools, 179,
        "the registry count changed; update the docs with it"
    );
    assert_eq!(
        core, 23,
        "the Core catalogue changed; update the docs with it"
    );
    assert_eq!(
        commands, 50,
        "the command table changed; update docs/tui.md"
    );
    assert_eq!(hooks, 17, "a hook point was added or removed");
    assert_eq!(stages, 10, "a stage point was added or removed");
    assert_eq!(crates, 23, "a workspace crate was added or removed");

    let readme = read("README.md");
    assert_has(
        &readme,
        "README.md",
        &format!("{tools} built-in tools are registered"),
    );
    assert_has(
        &readme,
        "README.md",
        &format!("carries **{core}** by default"),
    );
    assert_has(
        &readme,
        "README.md",
        &format!("capped at 40 tools and {schema_prose} schema tokens"),
    );
    assert_has(&readme, "README.md", &format!("{commands} slash commands"));

    let harness = read("HARNESS.md");
    assert_has(
        &harness,
        "HARNESS.md",
        &format!("workspace of {crates} crates"),
    );
    assert_has(&harness, "HARNESS.md", &format!("{hooks} hook points"));
    assert_has(
        &harness,
        "HARNESS.md",
        &format!("{tools} tools are registered; a request carries {core} by default"),
    );
    assert_has(
        &harness,
        "HARNESS.md",
        &format!("40 tools / {schema_prose} schema tokens"),
    );

    let tools_doc = read("docs/tools.md");
    assert_has(
        &tools_doc,
        "docs/tools.md",
        &format!("**{tools} built-in tools are registered**"),
    );
    assert_has(
        &tools_doc,
        "docs/tools.md",
        &format!("**A request carries {core} by default.**"),
    );
    assert_has(
        &tools_doc,
        "docs/tools.md",
        &format!("MAX_SCHEMA_TOKENS = {schema_literal}"),
    );

    let runtime_doc = read("docs/runtime.md");
    assert_has(
        &runtime_doc,
        "docs/runtime.md",
        &format!("{tools} built-ins are registered"),
    );
    assert_has(
        &runtime_doc,
        "docs/runtime.md",
        &format!("MAX_SCHEMA_TOKENS = {schema_literal}"),
    );
    assert_has(
        &runtime_doc,
        "docs/runtime.md",
        &format!("`Core` is {core}"),
    );

    let tui_doc = read("docs/tui.md");
    assert_has(
        &tui_doc,
        "docs/tui.md",
        &format!("That is {commands} commands in `COMMANDS`"),
    );

    let modular = read("docs/modular-platform.md");
    assert_has(
        &modular,
        "docs/modular-platform.md",
        &format!("{stages} stage points, {hooks} hook points"),
    );
    assert_has(
        &modular,
        "docs/modular-platform.md",
        &format!("**done**: {hooks} hook points"),
    );
    assert_has(
        &modular,
        "docs/modular-platform.md",
        &format!("**largely done**: {hooks} hook points"),
    );

    let evolution = read("docs/evolution-architecture.md");
    assert_has(
        &evolution,
        "docs/evolution-architecture.md",
        &format!("| {hooks} hook points |"),
    );

    let surfaces = read("docs/extension-surfaces.md");
    assert_has(
        &surfaces,
        "docs/extension-surfaces.md",
        &format!("{stages} stage points and {hooks} hook events"),
    );

    let companion = read("docs/companion-class.md");
    assert_has(
        &companion,
        "docs/companion-class.md",
        &format!("working tree with {crates} crates"),
    );

    let install = read("docs/install.md");
    assert_has(
        &install,
        "docs/install.md",
        &format!("compiles all {crates} crates"),
    );

    let roadmap = read("docs/roadmap.md");
    assert_has(
        &roadmap,
        "docs/roadmap.md",
        &format!("{core} tools by default, {tools} registered"),
    );

    let port_plan = read("docs/gateway-port-plan.md");
    assert_has(
        &port_plan,
        "docs/gateway-port-plan.md",
        &format!("{crates} crates"),
    );
}

/// `14800` -> `14,800`, the shape prose uses.
fn format_tokens(tokens: u64) -> String {
    let digits = tokens.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `14800` -> `14_800`, the shape a Rust literal uses.
fn format_tokens_underscore(tokens: u64) -> String {
    let digits = tokens.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('_');
        }
        out.push(ch);
    }
    out
}
