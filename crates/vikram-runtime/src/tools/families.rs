//! Which families of tools a request is allowed to carry.
//!
//! Sending every registered schema is a fixed token tax on every request, and most sessions never
//! touch most families: a terminal session does not need the desktop tools, a repository with no
//! code index does not need symbol lookup. The gate lives here rather than in a tool file because
//! it is about the catalogue, not about any one tool.
//!
//! The decision has two halves on purpose. [`families_for`] is pure — facts in, families out — so
//! the policy is unit-testable without a display, a gateway, or a plugin on disk. [`detect`] is the
//! only part that reads the environment, and it only ever reports cheap facts.
//!
//! [`admit`] is where the ceiling actually binds. It fills a request in four buckets — the core set
//! (pinned), whatever discovery made sticky, the families the facts opened, and names this build
//! cannot classify (an MCP server's tools, an installed extension) — taking each only while both
//! ceilings still hold. Nothing is lost by being left out: `tools.search` reads the whole registry,
//! so a tool that did not ride the request is one search away, and finding it puts it in the sticky
//! bucket, which outranks every inference on the next request.

use std::collections::BTreeSet;
use std::path::Path;

use crate::tools::ToolSpec;

/// The catalogue is grouped by what a tool is *for*, not by which file it lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolFamily {
    /// Read, write, edit, list, glob, search, shell, plan, ask, verify, plus the three capabilities
    /// a turn needs in order to improvise — web research, durable memory, delegation. Always sent:
    /// a model with no way to look something up imitates the capability with `shell.run` instead.
    Core,
    /// Auxiliary file work that a core tool does not cover.
    Fs,
    /// Network research and workspace-wide search beyond the core text search.
    Search,
    /// Command running beyond `shell.run` and `verify`: PTY, build/test verbs, git writes.
    Shell,
    /// LSP, the code index, and symbol search.
    CodeIntelligence,
    /// Durable memory and recall across sessions.
    Memory,
    /// Delegation, hives, workers, bots, and the shared work board.
    Agents,
    /// Message drafting and reacting: needs a gateway that can send.
    Messaging,
    /// The plugin lifecycle and plugin-declared callables.
    Plugins,
    /// Playback of music or video.
    Media,
    /// The browser and deployment: anything that acts on a host this one does not own.
    Remote,
    /// Screenshots, synthetic input, OCR, clipboard, notifications.
    Desktop,
    /// Discovery and self-description: the ledger, the permission probe, the skill browser. Paid
    /// for only by the requests that need them; `tools.search` (which is `Core`) is the way in.
    Meta,
}

impl ToolFamily {
    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            ToolFamily::Core => "core",
            ToolFamily::Fs => "fs",
            ToolFamily::Search => "search",
            ToolFamily::Shell => "shell",
            ToolFamily::CodeIntelligence => "code-intelligence",
            ToolFamily::Memory => "memory",
            ToolFamily::Agents => "agents",
            ToolFamily::Messaging => "messaging",
            ToolFamily::Plugins => "plugins",
            ToolFamily::Media => "media",
            ToolFamily::Remote => "remote",
            ToolFamily::Desktop => "desktop",
            ToolFamily::Meta => "meta",
        }
    }
}

/// What the host can learn cheaply about this session. Every field is an observation, never a
/// guess: a fact that is absent simply leaves its family out of the request, and the model can
/// still reach it through `tools.search`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionFacts {
    /// The workspace carries a code index or a build manifest, so symbol-level work is plausible.
    pub code_index: bool,
    /// A Wayland or X display is reachable.
    pub display: bool,
    /// At least one installed plugin declares a tool.
    pub plugins: bool,
    /// `gateway.json` enables at least one platform.
    pub gateway: bool,
    /// A media player binary is on `PATH`.
    pub media: bool,
}

/// The hard ceiling a request's tool declarations must fit under. Both numbers are deliberate:
/// above forty tools the model starts forgetting what it was given, and the schema block is the one
/// part of the prompt an operator can shrink without losing the conversation.
///
/// The token ceiling is measured against the core set, not guessed: the working set plus the
/// improvisation kit costs about 3,700 tokens on its own, so a 4,000 ceiling left no room for any
/// inferred family and quietly turned every fact into decoration — a source workspace asked for
/// code intelligence and got the same eighteen tools back. Five thousand fits the core set and one
/// whole inferred family, and still refuses the rest: with every fact true the surface is 39 tools
/// at 6,159 tokens, so the ceiling is what keeps a request from growing back to the 14,461 tokens
/// this policy replaced.
pub const MAX_TOOLS: usize = 40;
pub const MAX_SCHEMA_TOKENS: u64 = 5000;

/// The families a session with these facts is sent. Pure: the same facts always give the same set,
/// which is what makes the policy testable without a machine attached.
pub fn families_for(facts: SessionFacts) -> BTreeSet<ToolFamily> {
    let mut families = BTreeSet::from([ToolFamily::Core]);
    if facts.code_index {
        families.insert(ToolFamily::CodeIntelligence);
    }
    if facts.display {
        families.insert(ToolFamily::Desktop);
    }
    if facts.plugins {
        families.insert(ToolFamily::Plugins);
    }
    if facts.gateway {
        families.insert(ToolFamily::Messaging);
        families.insert(ToolFamily::Remote);
    }
    if facts.media {
        families.insert(ToolFamily::Media);
    }
    families
}

/// The family a tool name belongs to, or `None` for a name this build does not know — a plugin's
/// callable, an extension another crate installed. An unknown name is never hidden: we cannot
/// judge what we cannot classify, and hiding it would take a capability away silently.
pub fn family_of(name: &str) -> Option<ToolFamily> {
    Some(match name {
        // The working set: a turn can do real work without asking for anything else. The last
        // group is the improvisation kit — find a file, look something up, remember it, hand a job
        // to a worker. Those are not "nice to have": their absence is what makes a model reach for
        // `shell.run` to imitate a capability it was never shown.
        "fs.read" | "fs.write" | "fs.edit" | "fs.list" | "fs.glob" | "search.text"
        | "shell.run" | "update_plan" | "ask_user" | "verify" | "git" | "tools.search"
        | "output.read" | "skill.load" => ToolFamily::Core,

        "web.search" | "memory.save" | "memory.search" | "spawn_worker" => ToolFamily::Core,

        "fs.delete" | "fs.move" | "fs.copy" | "fs.append" | "doc.read" | "db.backup" => {
            ToolFamily::Fs
        }

        // Deeper research than one `web.search`: several queries merged into one digest, and a
        // second model asked the same question. Deferred, and reachable by search.
        "research" | "cross_check" => ToolFamily::Search,

        "terminal"
        | "terminal.exec"
        | "build.run"
        | "test.run"
        | "build_check"
        | "test_run"
        | "process"
        | "task"
        | "diagnostics.collect"
        | "system.status"
        | "system.threats" => ToolFamily::Shell,

        "codeindex" | "code_search" | "code.review" => ToolFamily::CodeIntelligence,

        "relation" | "session.search" => ToolFamily::Memory,

        "worker.collect" => ToolFamily::Agents,

        // Self-description is not free: the ledger, the permission probe and the skill browser are
        // all reachable through `tools.search`, so they do not ride every request.
        "verify.status" | "permission.check" | "skill.list" | "skill.search" | "skill.read" => {
            ToolFamily::Meta
        }

        name if name.starts_with("git.") || name.starts_with("git_") => ToolFamily::Shell,
        name if name.starts_with("lsp.") => ToolFamily::CodeIntelligence,
        name if name.starts_with("memory.") => ToolFamily::Memory,
        name if name.starts_with("worker.") => ToolFamily::Agents,
        name if name.starts_with("hive.")
            || name.starts_with("bot.")
            || name.starts_with("agent.")
            || name.starts_with("kanban.") =>
        {
            ToolFamily::Agents
        }
        name if name.starts_with("message.") => ToolFamily::Messaging,
        name if name.starts_with("plugin.") => ToolFamily::Plugins,
        name if name.starts_with("media.") => ToolFamily::Media,
        "deploy.run" => ToolFamily::Remote,
        name if name.starts_with("browser.") => ToolFamily::Remote,
        name if name.starts_with("computer.") => ToolFamily::Desktop,
        _ => return None,
    })
}

/// Files whose presence says the workspace is source code, not just a directory of notes. A code
/// index is stronger evidence, but a repository that has not been indexed yet still needs the
/// symbol tools.
const BUILD_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "Makefile",
    "composer.json",
    "Gemfile",
    "mix.exs",
];

/// The directories `PATH` names, so a player can be found without spawning anything to look.
fn path_dirs() -> Vec<std::path::PathBuf> {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default()
}

fn on_path(program: &str) -> bool {
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{program}.exe"), format!("{program}.cmd")]
    } else {
        vec![program.to_owned()]
    };
    path_dirs()
        .iter()
        .any(|dir| names.iter().any(|name| dir.join(name).is_file()))
}

/// A display the desktop tools could act on. A Wayland socket is the stronger signal; `DISPLAY`
/// covers X11 and XWayland sessions.
fn display_present() -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    if std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .is_some_and(|dir| dir.join("wayland-0").exists())
}

/// Whether `gateway.json` explicitly enables at least one platform. An absent file means every
/// platform is auto and unconfigured, which is not a reason to send the messaging schemas.
fn gateway_enabled() -> bool {
    let path = crate::config::vikram_home().join("gateway.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(config) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    config
        .get("platforms")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|platforms| {
            platforms.values().any(|toggle| {
                toggle.get("enabled").and_then(serde_json::Value::as_bool) == Some(true)
            })
        })
}

/// Read the cheap facts this machine can offer. `None` means the caller has no workspace to look
/// at (a bare registry in a test), and then nothing is inferred at all.
pub fn detect(workspace: Option<&Path>) -> SessionFacts {
    let Some(workspace) = workspace else {
        return SessionFacts::default();
    };
    SessionFacts {
        code_index: workspace.join(".vikram/codeindex.db").is_file()
            || BUILD_MANIFESTS
                .iter()
                .any(|manifest| workspace.join(manifest).is_file()),
        display: display_present(),
        // Filled in by the caller that scanned the plugin registry: a plugin on disk that is not
        // installed and loaded contributes no tool, so its directory proves nothing.
        plugins: false,
        gateway: gateway_enabled(),
        media: on_path("mpv"),
    }
}

/// Families are offered to the ceiling in this order, the ones a coding turn leans on first. A
/// family is taken whole or not at all, so the model never sees half of one and concludes the rest
/// does not exist; the ones that do not fit stay one `tools.search` away.
const FAMILY_PRIORITY: [ToolFamily; 11] = [
    ToolFamily::CodeIntelligence,
    ToolFamily::Fs,
    ToolFamily::Search,
    ToolFamily::Shell,
    ToolFamily::Agents,
    ToolFamily::Memory,
    ToolFamily::Remote,
    ToolFamily::Plugins,
    ToolFamily::Desktop,
    ToolFamily::Messaging,
    ToolFamily::Media,
];

/// The only tools the ceiling cannot remove. Everything else — an optional family, a sticky tool,
/// an MCP server's tool, a name this build cannot classify — competes for the room that is left.
fn is_core(spec: &ToolSpec) -> bool {
    matches!(family_of(&spec.name), Some(ToolFamily::Core))
}

/// Indices of the specs a predicate selects, so a bucket can be moved around without copying specs.
fn indices(specs: &[ToolSpec], wanted: impl Fn(&ToolSpec) -> bool) -> Vec<usize> {
    specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| wanted(spec))
        .map(|(index, _)| index)
        .collect()
}

/// Whether adding `group` to `taken` keeps both ceilings. Measured on the exact set that would be
/// sent, because the schema block's cost includes the JSON around each declaration: adding a tool
/// costs more than its own tokens alone.
fn fits(
    specs: &[ToolSpec],
    taken: &BTreeSet<usize>,
    group: impl IntoIterator<Item = usize>,
) -> bool {
    let mut trial = taken.clone();
    trial.extend(group);
    if trial.len() > MAX_TOOLS {
        return false;
    }
    let subset: Vec<ToolSpec> = specs
        .iter()
        .enumerate()
        .filter(|(index, _)| trial.contains(index))
        .map(|(_, spec)| spec.clone())
        .collect();
    schema_tokens(&subset) <= MAX_SCHEMA_TOKENS
}

/// The specs a request carries, filled in four buckets and bounded by both ceilings.
///
/// 1. `Core`, always, and pinned: there is a test that the set fits on its own, so a request never
///    has to choose which core tool to lose.
/// 2. Sticky — a tool the model discovered through `tools.search` or called by name. It outranks
///    every inference, so telling the model a tool is now callable is a promise the ceiling keeps.
/// 3. The families the session's facts opened, whole, in [`FAMILY_PRIORITY`] order.
/// 4. Names this build cannot classify, one at a time: an MCP server's tools, an extension's.
///
/// A `Meta` tool is in none of them by design — the ledger, the permission probe and the skill
/// browser are paid for only by the requests that reached for them through `tools.search`, and a
/// discovery makes them sticky, which is bucket 2.
pub fn admit(
    specs: Vec<ToolSpec>,
    facts: SessionFacts,
    sticky: &BTreeSet<String>,
) -> Vec<ToolSpec> {
    let families = families_for(facts);
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    taken.extend(indices(&specs, is_core));

    for name in sticky {
        let found = indices(&specs, |spec| &spec.name == name);
        if fits(&specs, &taken, found.iter().copied()) {
            taken.extend(found);
        }
    }

    for family in FAMILY_PRIORITY {
        if !families.contains(&family) {
            continue;
        }
        let whole = indices(&specs, |spec| family_of(&spec.name) == Some(family));
        if fits(&specs, &taken, whole.iter().copied()) {
            taken.extend(whole);
        }
    }

    for index in indices(&specs, |spec| family_of(&spec.name).is_none()) {
        if fits(&specs, &taken, std::iter::once(index)) {
            taken.insert(index);
        }
    }

    specs
        .into_iter()
        .enumerate()
        .filter(|(index, _)| taken.contains(index))
        .map(|(_, spec)| spec)
        .collect()
}

/// What a set of declarations costs, counted exactly the way the context meter counts it.
pub fn schema_tokens(specs: &[ToolSpec]) -> u64 {
    let encoded = serde_json::to_string(specs).unwrap_or_default();
    vikram_contracts::TokenMeter::estimate(&encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn names(specs: &[ToolSpec]) -> Vec<&str> {
        specs.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn a_default_session_gets_core_and_nothing_else() {
        let families = families_for(SessionFacts::default());

        assert!(families.contains(&ToolFamily::Core));
        for deferred in [
            ToolFamily::Meta,
            ToolFamily::Desktop,
            ToolFamily::Media,
            ToolFamily::Plugins,
            ToolFamily::Messaging,
            ToolFamily::Remote,
            ToolFamily::CodeIntelligence,
            ToolFamily::Shell,
        ] {
            assert!(
                !families.contains(&deferred),
                "`{}` must be inferred, not sent by default",
                deferred.as_str()
            );
        }
    }

    #[test]
    fn each_fact_opens_only_the_family_it_describes() {
        let cases = [
            (
                SessionFacts {
                    code_index: true,
                    ..Default::default()
                },
                ToolFamily::CodeIntelligence,
            ),
            (
                SessionFacts {
                    display: true,
                    ..Default::default()
                },
                ToolFamily::Desktop,
            ),
            (
                SessionFacts {
                    plugins: true,
                    ..Default::default()
                },
                ToolFamily::Plugins,
            ),
            (
                SessionFacts {
                    media: true,
                    ..Default::default()
                },
                ToolFamily::Media,
            ),
        ];
        for (facts, expected) in cases {
            let families = families_for(facts);
            assert!(
                families.contains(&expected),
                "`{}` is missing for {facts:?}",
                expected.as_str()
            );
            let opened: Vec<&str> = families
                .iter()
                .filter(|family| **family != ToolFamily::Core && **family != expected)
                .map(|family| family.as_str())
                .collect();
            assert!(opened.is_empty(), "{facts:?} leaked {opened:?}");
        }
    }

    #[test]
    fn a_gateway_opens_messaging_and_remote() {
        let families = families_for(SessionFacts {
            gateway: true,
            ..Default::default()
        });

        assert!(families.contains(&ToolFamily::Messaging));
        assert!(families.contains(&ToolFamily::Remote));
    }

    #[test]
    fn family_of_maps_the_shipped_catalogue() {
        let cases = [
            ("fs.read", ToolFamily::Core),
            ("fs.write", ToolFamily::Core),
            ("fs.edit", ToolFamily::Core),
            ("fs.list", ToolFamily::Core),
            ("search.text", ToolFamily::Core),
            ("shell.run", ToolFamily::Core),
            ("update_plan", ToolFamily::Core),
            ("ask_user", ToolFamily::Core),
            ("verify", ToolFamily::Core),
            ("git", ToolFamily::Core),
            ("tools.search", ToolFamily::Core),
            ("output.read", ToolFamily::Core),
            ("skill.load", ToolFamily::Core),
            ("fs.delete", ToolFamily::Fs),
            ("doc.read", ToolFamily::Fs),
            ("db.backup", ToolFamily::Fs),
            ("web.search", ToolFamily::Core),
            ("fs.glob", ToolFamily::Core),
            ("memory.save", ToolFamily::Core),
            ("memory.search", ToolFamily::Core),
            ("spawn_worker", ToolFamily::Core),
            ("research", ToolFamily::Search),
            ("cross_check", ToolFamily::Search),
            ("terminal", ToolFamily::Shell),
            ("terminal.exec", ToolFamily::Shell),
            ("build.run", ToolFamily::Shell),
            ("test.run", ToolFamily::Shell),
            ("process", ToolFamily::Shell),
            ("git_commit", ToolFamily::Shell),
            ("git.status", ToolFamily::Shell),
            ("lsp.hover", ToolFamily::CodeIntelligence),
            ("codeindex", ToolFamily::CodeIntelligence),
            ("code_search", ToolFamily::CodeIntelligence),
            ("memory.list", ToolFamily::Memory),
            ("memory.note", ToolFamily::Memory),
            ("relation", ToolFamily::Memory),
            ("session.search", ToolFamily::Memory),
            ("worker.collect", ToolFamily::Agents),
            ("hive.create", ToolFamily::Agents),
            ("kanban.create", ToolFamily::Agents),
            ("message.poll", ToolFamily::Messaging),
            ("plugin.execute", ToolFamily::Plugins),
            ("plugin.send", ToolFamily::Plugins),
            ("media.play", ToolFamily::Media),
            ("browser.fetch", ToolFamily::Remote),
            ("deploy.run", ToolFamily::Remote),
            ("computer.click", ToolFamily::Desktop),
            ("verify.status", ToolFamily::Meta),
            ("system.status", ToolFamily::Shell),
        ];
        for (name, expected) in cases {
            assert_eq!(family_of(name), Some(expected), "`{name}`");
        }
    }

    #[test]
    fn a_name_this_build_does_not_know_is_unclassified() {
        assert_eq!(family_of("schedule.add"), None);
        assert_eq!(family_of("mcp.fs.read"), None);
    }

    #[test]
    fn a_name_this_build_cannot_classify_still_rides_a_request_with_room() {
        let specs = vec![spec("fs.read"), spec("schedule.add")];
        let kept = admit(specs, SessionFacts::default(), &BTreeSet::new());

        assert!(names(&kept).contains(&"schedule.add"));
    }

    #[test]
    fn an_mcp_server_with_sixty_tools_cannot_break_the_ceiling() {
        let mut specs = vec![spec("fs.read"), spec("tools.search")];
        for index in 0..60 {
            specs.push(spec(&format!("mcp.remote.tool{index}")));
        }

        let kept = admit(specs, SessionFacts::default(), &BTreeSet::new());

        assert_eq!(
            kept.len(),
            MAX_TOOLS,
            "the ceiling binds on unclassified names instead of being exempt from it: {}",
            kept.len()
        );
        assert!(schema_tokens(&kept) <= MAX_SCHEMA_TOKENS);
        assert!(names(&kept).contains(&"fs.read"), "core is pinned");
    }

    #[test]
    fn a_meta_tool_rides_a_request_only_once_discovery_made_it_sticky() {
        let specs = vec![spec("fs.read"), spec("skill.read"), spec("verify.status")];
        let nothing = admit(specs.clone(), SessionFacts::default(), &BTreeSet::new());
        assert_eq!(names(&nothing), vec!["fs.read"]);

        let discovered: BTreeSet<String> = ["skill.read".to_owned()].into_iter().collect();
        let after = admit(specs, SessionFacts::default(), &discovered);

        assert!(
            names(&after).contains(&"skill.read"),
            "discovery is the way in"
        );
        assert!(
            !names(&after).contains(&"verify.status"),
            "only what was found rides the request, not the whole family"
        );
    }

    #[test]
    fn a_deferred_family_is_left_out_until_its_fact_says_otherwise() {
        let specs = vec![spec("fs.read"), spec("computer.click"), spec("media.play")];
        let kept = admit(specs.clone(), SessionFacts::default(), &BTreeSet::new());
        assert_eq!(names(&kept), vec!["fs.read"]);

        let kept = admit(
            specs,
            SessionFacts {
                display: true,
                ..Default::default()
            },
            &BTreeSet::new(),
        );
        assert_eq!(names(&kept), vec!["fs.read", "computer.click"]);
    }

    #[test]
    fn the_ceiling_drops_whole_optional_families_and_keeps_core() {
        let mut specs = vec![spec("fs.read"), spec("tools.search")];
        for index in 0..60 {
            specs.push(spec(&format!("media.track{index}")));
        }
        let facts = families_for(SessionFacts::default());
        assert!(!facts.contains(&ToolFamily::Media), "media starts closed");
        let facts = SessionFacts {
            media: true,
            ..Default::default()
        };

        let kept = admit(specs, facts, &BTreeSet::new());

        assert!(kept.len() <= MAX_TOOLS, "{} tools admitted", kept.len());
        assert!(names(&kept).contains(&"fs.read"));
        assert!(names(&kept).contains(&"tools.search"));
        assert!(
            !names(&kept).iter().any(|name| name.starts_with("media.")),
            "the over-budget family is dropped whole"
        );
    }

    #[test]
    fn a_sticky_tool_survives_the_ceiling() {
        let mut specs = vec![spec("fs.read")];
        for index in 0..60 {
            specs.push(spec(&format!("media.track{index}")));
        }
        let sticky: BTreeSet<String> = ["media.track7".to_owned()].into_iter().collect();

        let kept = admit(
            specs,
            SessionFacts {
                media: true,
                ..Default::default()
            },
            &sticky,
        );

        assert!(names(&kept).contains(&"media.track7"));
        assert!(kept.len() <= MAX_TOOLS);
    }

    #[test]
    fn schema_tokens_grows_with_the_declaration() {
        let small = vec![spec("fs.read")];
        let mut large = small.clone();
        large[0].description = "word ".repeat(400);

        assert!(schema_tokens(&large) > schema_tokens(&small));
    }

    #[test]
    fn detect_without_a_workspace_infers_nothing() {
        assert_eq!(detect(None), SessionFacts::default());
    }

    #[test]
    fn detect_reads_a_code_index_from_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!detect(Some(dir.path())).code_index);

        std::fs::create_dir_all(dir.path().join(".vikram")).unwrap();
        std::fs::write(dir.path().join(".vikram/codeindex.db"), b"").unwrap();

        assert!(detect(Some(dir.path())).code_index);
    }
}
