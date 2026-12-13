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

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use vikram_contracts::ActionKind;

use crate::tools::ToolSpec;
use crate::tools::core::ToolGate;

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
    /// The browser: driving pages in the Chromium session the host can launch.
    Browser,
    /// Deployment to a host this one does not own.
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
            ToolFamily::Browser => "browser",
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
    /// A Chromium-family browser binary is on `PATH` or at a well-known location.
    pub browser: bool,
}

/// The hard ceiling a request's tool declarations must fit under. Both numbers are deliberate:
/// above forty tools the model starts forgetting what it was given, and the schema block is the one
/// part of the prompt an operator can shrink without losing the conversation.
///
/// The token figure is measured through the one estimator that prices schema blocks at all
/// ([`crate::context_engine::tool_schema_tokens`], pinned at the top of its calibration clamp), not
/// guessed. The core set is priced by the admission test itself; facts no longer add whole families,
/// only the one entry point that makes a capability worth advertising. The ceiling therefore stops
/// being the thing that keeps a request lean — admission is — and stays a backstop for the buckets
/// the core cannot predict: a run of sticky discoveries and a flood of unclassified MCP names.
///
/// Re-measure with the `surface_tests` prints in `core.rs` when a schema changes and update this
/// constant (and the figures above) in the same change, or admission starts trimming a family to
/// pay for a sentence.
pub const MAX_TOOLS: usize = 40;
pub const MAX_SCHEMA_TOKENS: u64 = 14_800;

/// The families a session's facts open, used only to pick each family's entry point. Pure: the same
/// facts always give the same set, which is what makes the policy testable without a machine
/// attached. A family here is not admitted wholesale; see [`admit`].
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
    if facts.browser {
        families.insert(ToolFamily::Browser);
    }
    families
}

/// One row of the catalogue: a family, the gate every tool in the row shares, and the registered
/// names it covers.
///
/// The family and the gate sit in the same row because they classify the same name. Two tables over
/// one name is how a tool came to be classified for a posture and unclassified for a family with
/// nothing failing; one row per registered name is the shape that cannot drift, and the invariant
/// test below walks the real registry to keep it that way.
struct Class {
    family: ToolFamily,
    gate: ToolGate,
    names: &'static [&'static str],
}

const fn class(
    family: ToolFamily,
    action: ActionKind,
    destructive: bool,
    interactive: bool,
    names: &'static [&'static str],
) -> Class {
    Class {
        family,
        gate: ToolGate {
            action,
            destructive,
            interactive,
        },
        names,
    }
}

/// Every registered tool, exactly once. `family_of` and `core::gate_for` are two views of this one
/// table: the family decides which schema set a request carries, the gate decides whether the
/// posture may see it. A name this build does not register — an extension family, a plugin
/// callable, an MCP server's tool — is not in here, and each view falls back to its prefix rule.
const CATALOGUE: &[Class] = &[
    // The working set: a turn can do real work without asking for anything else. `update_plan` is
    // the one write-shaped name that keeps the Read gate — its permission is `Write` with no side
    // effect, and a read-only posture still needs it to say what it is doing.
    class(
        ToolFamily::Core,
        ActionKind::Read,
        false,
        false,
        &[
            "fs.glob",
            "fs.list",
            "fs.read",
            "fs.stat",
            "git",
            "memory.search",
            "output.read",
            "output.list",
            "search.text",
            "skill.load",
            "tools.search",
            "update_plan",
            "worker.collect",
            "worker.status",
        ],
    ),
    class(
        ToolFamily::Core,
        ActionKind::Write,
        false,
        false,
        &["fs.edit", "fs.patch", "fs.write", "memory.save"],
    ),
    class(
        ToolFamily::Core,
        ActionKind::Execute,
        false,
        false,
        &["shell.run", "verify"],
    ),
    // The improvisation kit: look something up, remember it, hand a job to a worker. Not "nice to
    // have" — their absence is what makes a model reach for `shell.run` to imitate a capability it
    // was never shown.
    class(
        ToolFamily::Core,
        ActionKind::Network,
        false,
        false,
        &["web.search"],
    ),
    class(
        ToolFamily::Core,
        ActionKind::Delegate,
        false,
        false,
        &["spawn_worker"],
    ),
    // Needs a human at the keyboard: an unattended run cannot answer, so the schema is dead.
    class(
        ToolFamily::Core,
        ActionKind::Read,
        false,
        true,
        &["ask_user"],
    ),
    // Auxiliary file work a core tool does not cover. `fs.delete` is the irreversible one; a move,
    // copy or append is an ordinary write whose arguments policy judges per call.
    class(
        ToolFamily::Fs,
        ActionKind::Read,
        false,
        false,
        &["db.query", "doc.read"],
    ),
    class(
        ToolFamily::Fs,
        ActionKind::Write,
        false,
        false,
        &["db.backup", "fs.append", "fs.copy", "fs.move"],
    ),
    class(
        ToolFamily::Fs,
        ActionKind::Write,
        true,
        false,
        &["fs.delete"],
    ),
    // Deeper research than one `web.search`: several queries merged into one digest, and a second
    // model asked the same question. Deferred, and reachable by search.
    class(
        ToolFamily::Search,
        ActionKind::Network,
        false,
        false,
        &["cross_check", "research"],
    ),
    // Command running beyond `shell.run` and `verify`: PTY, build/test verbs, git writes. The
    // read-only git verbs and the system probes stay readable in plan mode; `task` writes runtime
    // state; the rest run something.
    class(
        ToolFamily::Shell,
        ActionKind::Read,
        false,
        false,
        &[
            "git.diff",
            "git.log",
            "git.remote",
            "git.status",
            "git_diff",
            "git_log",
            "git_remote",
            "git_status",
            "system.status",
            "system.threats",
        ],
    ),
    class(
        ToolFamily::Shell,
        ActionKind::Write,
        false,
        false,
        &["task"],
    ),
    class(
        ToolFamily::Shell,
        ActionKind::Execute,
        false,
        false,
        &[
            "build.run",
            "build_check",
            "diagnostics.collect",
            "git.branch",
            "git.checkout",
            "git.commit",
            "git.fetch",
            "git.merge",
            "git.pull",
            "git.stash",
            "git.tag",
            "git_branch",
            "git_checkout",
            "git_commit",
            "git_fetch",
            "git_merge",
            "git_pull",
            "git_stash",
            "git_tag",
            "process",
            "process.start",
            "terminal",
            "terminal.exec",
            "test.run",
            "test_run",
        ],
    ),
    // `process.restart` and `process.signal` always terminate a pid, so they are destructive
    // outright rather than per-argument. `git.push` reports `Network` because it publishes to a
    // remote — the posture's network-write ask is what gates it.
    class(
        ToolFamily::Shell,
        ActionKind::Execute,
        true,
        false,
        &["process.restart", "process.signal"],
    ),
    class(
        ToolFamily::Shell,
        ActionKind::Network,
        false,
        false,
        &["git.push", "git_push"],
    ),
    // LSP, the code index, and symbol search. Building the index writes; reading through it does
    // not.
    class(
        ToolFamily::CodeIntelligence,
        ActionKind::Read,
        false,
        false,
        &[
            "code.review",
            "code_search",
            "lsp.definition",
            "lsp.diagnostics",
            "lsp.hover",
            "lsp.references",
            "lsp.symbols",
        ],
    ),
    class(
        ToolFamily::CodeIntelligence,
        ActionKind::Write,
        false,
        false,
        &["codeindex"],
    ),
    // Durable memory and recall across sessions. Deleting a memory or a relation is irreversible.
    class(
        ToolFamily::Memory,
        ActionKind::Read,
        false,
        false,
        &["memory.list", "session.read", "session.search"],
    ),
    class(
        ToolFamily::Memory,
        ActionKind::Write,
        false,
        false,
        &["memory.consolidate", "memory.note"],
    ),
    class(
        ToolFamily::Memory,
        ActionKind::Write,
        true,
        false,
        &["memory.delete", "relation"],
    ),
    // Delegation, hives, workers, bots, and the shared work board.
    class(
        ToolFamily::Agents,
        ActionKind::Read,
        false,
        false,
        &[
            "bot.list",
            "bot.show",
            "hive.list",
            "hive.show",
            "kanban.list",
            "kanban.show",
            "ticket.assignments",
            "ticket.list",
            "ticket.show",
            "worker.list",
        ],
    ),
    class(
        ToolFamily::Agents,
        ActionKind::Write,
        false,
        false,
        &[
            "bot.create",
            "hive.add_member",
            "hive.create",
            "hive.remove_member",
            "kanban.claim",
            "kanban.create",
            "kanban.update",
            "ticket.add_participant",
            "ticket.assign",
            "ticket.create",
            "ticket.message",
            "ticket.remove_participant",
        ],
    ),
    class(
        ToolFamily::Agents,
        ActionKind::Delegate,
        false,
        false,
        &[
            "bot.run",
            "hive.delegate",
            "worker.cancel",
            "worker.note",
            "worker.notes",
            "worker.resume",
            "worker.stop",
        ],
    ),
    class(
        ToolFamily::Agents,
        ActionKind::Write,
        true,
        false,
        &["hive.delete"],
    ),
    // Message drafting and reacting: needs a gateway that can send, and a human to answer.
    class(
        ToolFamily::Messaging,
        ActionKind::Read,
        false,
        true,
        &[
            "message.card",
            "message.draft",
            "message.poll",
            "message.react",
        ],
    ),
    // The plugin lifecycle. The read-only verbs keep the Read gate; running a plugin executes;
    // enabling one writes; installing or removing one is irreversible.
    class(
        ToolFamily::Plugins,
        ActionKind::Read,
        false,
        false,
        &[
            "plugin.deps",
            "plugin.inspect",
            "plugin.list",
            "plugin.validate",
        ],
    ),
    class(
        ToolFamily::Plugins,
        ActionKind::Write,
        false,
        false,
        &["plugin.disable", "plugin.enable"],
    ),
    class(
        ToolFamily::Plugins,
        ActionKind::Execute,
        false,
        false,
        &["plugin.execute"],
    ),
    class(
        ToolFamily::Plugins,
        ActionKind::Write,
        true,
        false,
        &["plugin.install", "plugin.uninstall"],
    ),
    // Playback of music or video.
    class(
        ToolFamily::Media,
        ActionKind::Read,
        false,
        false,
        &["media.status"],
    ),
    class(
        ToolFamily::Media,
        ActionKind::Execute,
        false,
        false,
        &["media.play", "media.stop"],
    ),
    // The browser: driving pages in the Chromium session the host can launch. Fetching a page is
    // a network read; driving one runs something on the page.
    class(
        ToolFamily::Browser,
        ActionKind::Read,
        false,
        false,
        &[
            "browser.sessions",
            "browser.text",
            "browser.tabs",
            "browser.find",
            "browser.a11y",
            "browser.console",
            "browser.network",
            "browser.perf",
            "browser.heap",
        ],
    ),
    class(
        ToolFamily::Browser,
        ActionKind::Network,
        false,
        false,
        &[
            "browser.dom",
            "browser.fetch",
            "browser.links",
            "browser.navigate",
            "browser.open",
            "browser.screenshot",
            "browser.tab.open",
            "browser.lighthouse",
        ],
    ),
    class(
        ToolFamily::Browser,
        ActionKind::Execute,
        false,
        false,
        &[
            "browser.click",
            "browser.close",
            "browser.eval",
            "browser.scroll",
            "browser.select",
            "browser.submit",
            "browser.tab.close",
            "browser.tab.switch",
            "browser.type",
            "browser.upload",
        ],
    ),
    // Deployment runs something on a host this one does not own.
    class(
        ToolFamily::Remote,
        ActionKind::Execute,
        false,
        false,
        &["deploy.run"],
    ),
    // Screenshots, synthetic input, OCR, clipboard, notifications, overlay marks. `draw` keeps
    // the Read gate with the read-only desktop verbs: it renders nothing itself and runs no
    // command — it only returns validated points for the surface to draw.
    class(
        ToolFamily::Desktop,
        ActionKind::Read,
        false,
        false,
        &[
            "draw",
            "computer.clipboard_read",
            "computer.look",
            "computer.ocr",
            "computer.read_screen",
            "computer.status",
            "computer.windows",
        ],
    ),
    class(
        ToolFamily::Desktop,
        ActionKind::Write,
        false,
        false,
        &["computer.clipboard_write", "computer.screenshot"],
    ),
    class(
        ToolFamily::Desktop,
        ActionKind::Execute,
        false,
        false,
        &[
            "computer.click",
            "computer.key",
            "computer.notify",
            "computer.scroll",
            "computer.type",
        ],
    ),
    // Self-description is not free: the ledger, the permission probe and the skill browser are all
    // reachable through `tools.search`, so they do not ride every request.
    class(
        ToolFamily::Meta,
        ActionKind::Read,
        false,
        false,
        &[
            "permission.check",
            "skill.list",
            "skill.read",
            "skill.search",
            "verify.status",
        ],
    ),
];

/// The row that classifies `name`, if this build registers it.
fn row_of(name: &str) -> Option<&'static Class> {
    CATALOGUE.iter().find(|class| class.names.contains(&name))
}

/// Every name the catalogue classifies, for the invariant test that walks the registry.
#[cfg(test)]
fn catalogue_names() -> impl Iterator<Item = &'static str> {
    CATALOGUE
        .iter()
        .flat_map(|class| class.names.iter().copied())
}

/// The gate for a registered tool, for `core::gate_for` to read. `None` means the catalogue does not
/// know the name; `gate_for` decides what an unregistered name falls back to.
pub(crate) fn gate_of_registered(name: &str) -> Option<ToolGate> {
    row_of(name).map(|class| class.gate)
}

/// The family a tool name belongs to, or `None` for a name this build does not know — a plugin's
/// callable, an extension another crate installed. An unknown name is never hidden: we cannot
/// judge what we cannot classify, and hiding it would take a capability away silently.
///
/// A registered name is answered by `CATALOGUE`; the prefixes only classify names this build does
/// not register, so an extension family or a plugin callable still rides a request.
pub fn family_of(name: &str) -> Option<ToolFamily> {
    if let Some(class) = row_of(name) {
        return Some(class.family);
    }
    Some(match name {
        name if name.starts_with("git.") || name.starts_with("git_") => ToolFamily::Shell,
        name if name.starts_with("lsp.") => ToolFamily::CodeIntelligence,
        name if name.starts_with("memory.") => ToolFamily::Memory,
        name if name.starts_with("worker.") => ToolFamily::Agents,
        // `agent.` is a reserved prefix with no builtin tools: `bot.*`, `worker.*` and `hive.*`
        // are the shipped surface, and `agent.list`/`agent.show` were removed as exact
        // duplicates of `bot.list`/`bot.show` (see `tools::tests`). The prefix stays so a
        // plugin callable or extension that claims it still classifies into Agents instead of
        // falling through unclassified.
        name if name.starts_with("hive.")
            || name.starts_with("bot.")
            || name.starts_with("agent.")
            || name.starts_with("kanban.")
            || name.starts_with("ticket.") =>
        {
            ToolFamily::Agents
        }
        name if name.starts_with("message.") => ToolFamily::Messaging,
        name if name.starts_with("plugin.") => ToolFamily::Plugins,
        name if name.starts_with("media.") => ToolFamily::Media,
        name if name.starts_with("browser.") => ToolFamily::Browser,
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
        browser: crate::browser::discovery::available().is_some(),
    }
}

/// Families are offered to the ceiling in this order, the ones a coding turn leans on first. A
/// family is taken whole or not at all, so the model never sees half of one and concludes the rest
/// does not exist; the ones that do not fit stay one `tools.search` away.
const FAMILY_PRIORITY: [ToolFamily; 12] = [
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
    ToolFamily::Browser,
];

/// The tool a family must advertise for its fact to mean anything. The rest of the family is
/// optional when the schema budget is tight; this one is not. `tools.search` still reaches the
/// rest by name, so a partial family is a smaller surface, not a lost capability.
fn entry_points(family: ToolFamily) -> &'static [&'static str] {
    match family {
        ToolFamily::CodeIntelligence => &["code_search"],
        _ => &[],
    }
}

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

/// Registered names that spell a capability a sibling name already carries — the underscore
/// spellings kept for callers that learned them before the dotted convention, and the fixed
/// `test_run`/`build_check` runners that `test.run`/`build.run` cover with framework detection.
/// Every alias stays registered and callable: a call by name still runs and still goes sticky.
/// What changes is advertisement — a request never carries both spellings of one capability, so
/// the model does not learn there are two tools where there is one.
const ALIASES: &[(&str, &str)] = &[
    // (canonical, alias)
    ("git.status", "git_status"),
    ("git.diff", "git_diff"),
    ("git.log", "git_log"),
    ("git.commit", "git_commit"),
    ("git.branch", "git_branch"),
    ("git.stash", "git_stash"),
    ("git.push", "git_push"),
    ("git.pull", "git_pull"),
    ("git.fetch", "git_fetch"),
    ("git.checkout", "git_checkout"),
    ("git.tag", "git_tag"),
    ("git.merge", "git_merge"),
    ("git.remote", "git_remote"),
    ("test.run", "test_run"),
    ("build.run", "build_check"),
    ("worker.stop", "worker.cancel"),
];

/// The canonical spelling of an alias, if `name` is one.
pub(crate) fn alias_canonical(name: &str) -> Option<&'static str> {
    ALIASES
        .iter()
        .find(|(_, alias)| *alias == name)
        .map(|(canonical, _)| *canonical)
}

/// The specs a request carries, filled in four buckets and bounded by both ceilings.
///
/// 1. `Core`, always, and pinned: there is a test that the set fits on its own, so a request never
///    has to choose which core tool to lose.
/// 2. Sticky — a tool the model discovered through `tools.search` or called by name. It outranks
///    every inference, so telling the model a tool is now callable is a promise the ceiling keeps.
/// 3. The entry point a session fact buys, one tool at most per family, in [`FAMILY_PRIORITY`]
///    order. The rest of the family is not advertised: a tool the model actually needs is found
///    through `tools.search`, which makes it sticky. Eagerly advertising whole families is what
///    turned a machine with a display, a browser and an index into forty schemas of noise.
/// 4. Names this build cannot classify, one at a time: an MCP server's tools, an extension's.
///
/// A `Meta` tool is in none of them by design — the ledger, the permission probe and the skill
/// browser are paid for only by the requests that reached for them through `tools.search`, and a
/// discovery makes them sticky, which is bucket 2.
/// How many admission rounds a sticky tool may sit unused before it drops back
/// to normal family admission. Core tools are exempt (bucket 1 pins them anyway);
/// a demoted tool stays registered and `tools.search` makes it sticky again.
pub const STICKY_MAX_IDLE_ROUNDS: u64 = 25;

pub fn admit(
    specs: Vec<ToolSpec>,
    facts: SessionFacts,
    sticky: &BTreeMap<String, u64>,
    round: u64,
) -> Vec<ToolSpec> {
    let families = families_for(facts);
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    taken.extend(indices(&specs, is_core));

    for (name, last_used) in sticky {
        let found = indices(&specs, |spec| &spec.name == name);
        if found.is_empty() {
            continue;
        }
        let core = found.iter().any(|index| is_core(&specs[*index]));
        if !core && round.saturating_sub(*last_used) > STICKY_MAX_IDLE_ROUNDS {
            continue;
        }
        if fits(&specs, &taken, found.iter().copied()) {
            taken.extend(found);
        }
    }

    // A fact buys its family's entry point, never the whole family. The entry point is the one
    // tool that makes the capability worth advertising (a code index without `code_search` is an
    // index nobody uses); everything past it is discovered through `tools.search` and rides
    // sticky. Without this rule, growing the core surface silently turns a true fact (a display
    // exists, a browser is installed) into a request full of schemas the task does not need.
    for family in FAMILY_PRIORITY {
        if !families.contains(&family) {
            continue;
        }
        for name in entry_points(family) {
            let found = indices(&specs, |spec| spec.name == *name);
            if fits(&specs, &taken, found.iter().copied()) {
                taken.extend(found);
            }
        }
    }

    for index in indices(&specs, |spec| family_of(&spec.name).is_none()) {
        if fits(&specs, &taken, std::iter::once(index)) {
            taken.insert(index);
        }
    }

    // One capability, one advertised spelling: an alias is dropped whenever its canonical name
    // also made the request. An alias discovered alone still rides — it is the only spelling
    // the session has seen, and hiding it would break the sticky promise.
    let advertised: BTreeSet<&str> = specs
        .iter()
        .enumerate()
        .filter(|(index, _)| taken.contains(index))
        .map(|(_, spec)| spec.name.as_str())
        .collect();
    taken.retain(|index| match alias_canonical(&specs[*index].name) {
        Some(canonical) => !advertised.contains(canonical),
        None => true,
    });

    specs
        .into_iter()
        .enumerate()
        .filter(|(index, _)| taken.contains(index))
        .map(|(_, spec)| spec)
        .collect()
}

/// What a set of declarations costs. Delegates to the context engine so this ceiling and the context
/// budget price the same array with the same estimator: one quantity, one unit, one owner.
pub fn schema_tokens(specs: &[ToolSpec]) -> u64 {
    crate::context_engine::tool_schema_tokens(specs)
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
            ToolFamily::Browser,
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
            (
                SessionFacts {
                    browser: true,
                    ..Default::default()
                },
                ToolFamily::Browser,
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
            ("fs.patch", ToolFamily::Core),
            ("fs.list", ToolFamily::Core),
            ("fs.stat", ToolFamily::Core),
            ("search.text", ToolFamily::Core),
            ("shell.run", ToolFamily::Core),
            ("update_plan", ToolFamily::Core),
            ("ask_user", ToolFamily::Core),
            ("verify", ToolFamily::Core),
            ("git", ToolFamily::Core),
            ("tools.search", ToolFamily::Core),
            ("output.read", ToolFamily::Core),
            ("output.list", ToolFamily::Core),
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
            ("worker.collect", ToolFamily::Core),
            ("worker.status", ToolFamily::Core),
            ("worker.list", ToolFamily::Agents),
            ("hive.create", ToolFamily::Agents),
            ("kanban.create", ToolFamily::Agents),
            ("ticket.create", ToolFamily::Agents),
            ("ticket.assign", ToolFamily::Agents),
            ("message.poll", ToolFamily::Messaging),
            ("plugin.execute", ToolFamily::Plugins),
            ("plugin.send", ToolFamily::Plugins),
            ("media.play", ToolFamily::Media),
            ("browser.fetch", ToolFamily::Browser),
            ("deploy.run", ToolFamily::Remote),
            ("computer.click", ToolFamily::Desktop),
            ("draw", ToolFamily::Desktop),
            ("verify.status", ToolFamily::Meta),
            ("system.status", ToolFamily::Shell),
        ];
        for (name, expected) in cases {
            assert_eq!(family_of(name), Some(expected), "`{name}`");
        }
    }

    /// One name, one table. This is the seam named in the master architecture (§14, "one name, two
    /// tables"): `gate_for` and `family_of` used to be two hand-kept tables over the same 133 names,
    /// and only one of them was checked against the registry, so a tool could be classified for a
    /// posture and unclassified for a family with nothing failing.
    #[test]
    fn every_registered_tool_has_exactly_one_catalogue_entry() {
        let registered: BTreeSet<String> =
            crate::tools::ToolRegistry::with_builtins_ignoring_home()
                .names()
                .into_iter()
                .collect();

        let mut catalogued: BTreeSet<&'static str> = BTreeSet::new();
        let mut duplicates: Vec<&'static str> = Vec::new();
        for name in catalogue_names() {
            if !catalogued.insert(name) {
                duplicates.push(name);
            }
        }

        let unclassified: Vec<&String> = registered
            .iter()
            .filter(|name| !catalogued.contains(name.as_str()))
            .collect();
        assert!(
            unclassified.is_empty(),
            "registered but missing from the catalogue: {unclassified:?}; add a row carrying the \
             family and the gate so no posture or family can silently hide it"
        );

        let stale: Vec<&&str> = catalogued
            .iter()
            .filter(|name| !registered.contains(**name))
            .collect();
        assert!(
            stale.is_empty(),
            "catalogued but not registered: {stale:?}; a row nothing can call is a claim the \
             registry does not keep"
        );

        assert!(
            duplicates.is_empty(),
            "in the catalogue more than once: {duplicates:?}"
        );

        for class in CATALOGUE {
            for name in class.names {
                assert_eq!(family_of(name), Some(class.family), "`{name}` family");
                assert_eq!(
                    crate::tools::core::gate_for(name),
                    Some(class.gate),
                    "`{name}` gate"
                );
            }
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
        let kept = admit(specs, SessionFacts::default(), &BTreeMap::new(), 0);

        assert!(names(&kept).contains(&"schedule.add"));
    }

    #[test]
    fn an_mcp_server_with_sixty_tools_cannot_break_the_ceiling() {
        let mut specs = vec![spec("fs.read"), spec("tools.search")];
        for index in 0..60 {
            specs.push(spec(&format!("mcp.remote.tool{index}")));
        }

        let kept = admit(specs, SessionFacts::default(), &BTreeMap::new(), 0);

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
        let nothing = admit(specs.clone(), SessionFacts::default(), &BTreeMap::new(), 0);
        assert_eq!(names(&nothing), vec!["fs.read"]);

        let discovered: BTreeMap<String, u64> =
            [("skill.read".to_owned(), 0)].into_iter().collect();
        let after = admit(specs, SessionFacts::default(), &discovered, 0);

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
    fn a_fact_admits_an_entry_point_not_a_whole_family() {
        let specs = vec![spec("fs.read"), spec("computer.click"), spec("media.play")];
        let kept = admit(specs.clone(), SessionFacts::default(), &BTreeMap::new(), 0);
        assert_eq!(names(&kept), vec!["fs.read"]);

        // The display fact opens the desktop family but does not spend a schema on every tool in
        // it; `computer.click` is found through `tools.search`, which makes it sticky.
        let kept = admit(
            specs.clone(),
            SessionFacts {
                display: true,
                ..Default::default()
            },
            &BTreeMap::new(),
            0,
        );
        assert_eq!(names(&kept), vec!["fs.read"]);

        let sticky: BTreeMap<String, u64> =
            [("computer.click".to_owned(), 0)].into_iter().collect();
        let kept = admit(specs, SessionFacts::default(), &sticky, 0);
        assert_eq!(names(&kept), vec!["fs.read", "computer.click"]);
    }

    #[test]
    fn a_fact_that_has_an_entry_point_advertises_exactly_that() {
        let specs = vec![
            spec("fs.read"),
            spec("code_search"),
            spec("codeindex"),
            spec("lsp.hover"),
        ];
        let kept = admit(
            specs,
            SessionFacts {
                code_index: true,
                ..Default::default()
            },
            &BTreeMap::new(),
            0,
        );
        assert_eq!(
            names(&kept),
            vec!["fs.read", "code_search"],
            "the one tool that makes the index useful is advertised; the rest wait for discovery"
        );
    }

    #[test]
    fn an_optional_family_stays_out_even_when_its_fact_is_true() {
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

        let kept = admit(specs, facts, &BTreeMap::new(), 0);

        assert!(kept.len() <= MAX_TOOLS, "{} tools admitted", kept.len());
        assert!(names(&kept).contains(&"fs.read"));
        assert!(names(&kept).contains(&"tools.search"));
        assert!(
            !names(&kept).iter().any(|name| name.starts_with("media.")),
            "a true fact no longer spends the request on a family nobody asked for"
        );
    }

    #[test]
    fn a_sticky_tool_survives_the_ceiling() {
        let mut specs = vec![spec("fs.read")];
        for index in 0..60 {
            specs.push(spec(&format!("media.track{index}")));
        }
        let sticky: BTreeMap<String, u64> = [("media.track7".to_owned(), 0)].into_iter().collect();

        let kept = admit(
            specs,
            SessionFacts {
                media: true,
                ..Default::default()
            },
            &sticky,
            0,
        );

        assert!(names(&kept).contains(&"media.track7"));
        assert!(kept.len() <= MAX_TOOLS);
    }

    #[test]
    fn a_stale_sticky_tool_is_demoted_after_the_idle_budget() {
        let specs = vec![spec("fs.read"), spec("media.play"), spec("skill.read")];
        let at = |round: u64, last_used: u64| {
            let sticky: BTreeMap<String, u64> =
                [("media.play".to_owned(), last_used)].into_iter().collect();
            admit(specs.clone(), SessionFacts::default(), &sticky, round)
                .iter()
                .any(|spec| spec.name == "media.play")
        };
        // Just-used and at-the-budget sticky tools ride; past it, demoted.
        assert!(at(10, 10), "just used");
        assert!(
            at(STICKY_MAX_IDLE_ROUNDS, 0),
            "idle exactly the budget is still sticky"
        );
        assert!(
            !at(STICKY_MAX_IDLE_ROUNDS + 1, 0),
            "idle past the budget drops back to family admission"
        );
        // Core never demotes, however old its stamp.
        let core_sticky: BTreeMap<String, u64> = [("fs.read".to_owned(), 0)].into_iter().collect();
        let kept = admit(specs.clone(), SessionFacts::default(), &core_sticky, 10_000);
        assert!(
            names(&kept).contains(&"fs.read"),
            "core is pinned: {:?}",
            names(&kept)
        );
    }

    #[test]
    fn an_alias_never_rides_beside_its_canonical_spelling() {
        let specs = vec![
            spec("fs.read"),
            spec("git.commit"),
            spec("git_commit"),
            spec("test.run"),
            spec("test_run"),
        ];
        let sticky: BTreeMap<String, u64> = ["git.commit", "git_commit", "test.run", "test_run"]
            .iter()
            .map(|name| (name.to_string(), 0))
            .collect();

        let kept = admit(specs.clone(), SessionFacts::default(), &sticky, 0);
        let names = names(&kept);

        assert!(names.contains(&"git.commit"), "{names:?}");
        assert!(names.contains(&"test.run"), "{names:?}");
        assert!(
            !names.contains(&"git_commit") && !names.contains(&"test_run"),
            "two spellings of one capability must not both be advertised: {names:?}"
        );
    }

    #[test]
    fn an_alias_discovered_alone_still_rides_the_request() {
        let specs = vec![spec("fs.read"), spec("git.commit"), spec("git_commit")];
        let sticky: BTreeMap<String, u64> = [("git_commit".to_owned(), 0)].into_iter().collect();

        let kept = admit(specs, SessionFacts::default(), &sticky, 0);

        assert!(
            names(&kept).contains(&"git_commit"),
            "the alias is the only spelling the session found, so hiding it would break the \
             sticky promise"
        );
    }

    #[test]
    fn schema_tokens_grows_with_the_declaration() {
        let small = vec![spec("fs.read")];
        let mut large = small.clone();
        large[0].description = "word ".repeat(400);

        assert!(schema_tokens(&large) > schema_tokens(&small));
    }

    /// Admission and the context budget must price the same array with the same function: the
    /// defect this guards against had a surface admitted as 5,000 tokens and reported as 12,000.
    #[test]
    fn admission_and_budgeting_price_a_schema_set_identically() {
        let registry = crate::tools::ToolRegistry::with_builtins_ignoring_home();
        for mode in [
            vikram_contracts::PermissionMode::Ask,
            vikram_contracts::PermissionMode::Plan,
        ] {
            let specs = registry.specs_for_mode(mode);
            assert_eq!(
                schema_tokens(&specs),
                crate::context_engine::tool_schema_tokens(&specs),
                "the admission ceiling and the context budget priced the same surface differently"
            );
        }
    }

    #[test]
    fn the_default_surface_fits_and_a_sixty_tool_flood_is_trimmed() {
        let registry = crate::tools::ToolRegistry::with_builtins_ignoring_home();
        let default = registry.specs_for_mode(vikram_contracts::PermissionMode::Ask);
        assert!(
            default.len() <= MAX_TOOLS,
            "{} tools in the default surface",
            default.len()
        );
        assert!(
            schema_tokens(&default) <= MAX_SCHEMA_TOKENS,
            "the default surface alone costs {} tokens, more than the {} it must fit",
            schema_tokens(&default),
            MAX_SCHEMA_TOKENS
        );
        assert!(
            names(&default).contains(&"tools.search"),
            "discovery is core"
        );

        // A fact must still buy something, or the ceiling has turned every observation into
        // decoration again.
        let indexed = crate::tools::ToolRegistry::with_session_facts(SessionFacts {
            code_index: true,
            ..Default::default()
        })
        .specs_for_mode(vikram_contracts::PermissionMode::Ask);
        assert!(
            names(&indexed).contains(&"code_search"),
            "a code index must admit the code-intelligence family: {indexed:?}",
            indexed = names(&indexed)
        );

        let mut flood = default.clone();
        for index in 0..60 {
            flood.push(spec(&format!("mcp.remote.tool{index}")));
        }
        let kept = admit(flood, SessionFacts::default(), &BTreeMap::new(), 0);
        assert!(kept.len() <= MAX_TOOLS, "{} tools admitted", kept.len());
        assert!(schema_tokens(&kept) <= MAX_SCHEMA_TOKENS);
        assert!(names(&kept).contains(&"fs.read"), "core is pinned");
    }

    /// `spawn_worker`'s success output names `worker.collect`, and `worker.status` is how a
    /// parent watches the worker it just started — a core tool may not advertise a deferred one.
    #[test]
    fn the_worker_result_tools_ride_every_request() {
        let advertised = crate::tools::ToolRegistry::with_builtins_ignoring_home()
            .specs_for_mode(vikram_contracts::PermissionMode::Ask);
        let names = names(&advertised);

        assert!(names.contains(&"worker.collect"), "{names:?}");
        assert!(names.contains(&"worker.status"), "{names:?}");
        assert!(
            !names.contains(&"worker.list"),
            "the rest of the agents family stays deferred: {names:?}"
        );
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
