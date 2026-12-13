use serde_json::{Value, json};
#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vikram_contracts::{
    ActionKind, PermissionMode, PermissionRequest, SideEffect, Trust, VikramError,
};

use crate::config::resolve_within;
use crate::tools::families::SessionFacts;

use crate::tools::*;

/// Output larger than this is elided with an explicit marker rather than silently cut. The head
/// and the tail both survive — the head for ordering context, the tail because a build or a test
/// run puts its reason for existing at the end.
pub const MAX_TOOL_OUTPUT: usize = 20_000;
const TRUNCATION_HEAD: usize = 15_000;
const TRUNCATION_TAIL: usize = 4_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub ok: bool,
}

/// What a file looked like when the session last read or wrote it. Size plus modification time is
/// cheap to capture and catches the change that matters: content edited by a shell, a worker, or
/// the operator between the read and the edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(metadata) => Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            },
            Err(_) => Self {
                len: 0,
                modified: None,
            },
        }
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    /// OS-level isolation for commands this tool spawns. Policy still gates both.
    pub sandbox: crate::sandbox::Sandbox,
    /// Where this session's oversized tool results were spooled, and how `output.read` reaches them.
    pub spill: crate::spill::Spill,
    /// The live runtime, for tools whose subject is the running system rather than a file:
    /// delegation spawns sessions. Absent when a tool runs outside a session (a direct CLI call).
    pub(crate) runtime: Option<Arc<crate::runtime::RuntimeInner>>,
    /// The session the call is being made from, so a delegation can record its parent and depth.
    pub session: Option<vikram_contracts::SessionId>,
    /// The agent identity the call runs as, when the turn belongs to a background agent.
    pub agent: Option<String>,
    /// The bot whose session this call comes from, when it comes from one. A bot keeps its notes in
    /// its own memory scope, so knowing which bot is speaking is what stops two bots sharing a brain.
    pub bot: Option<String>,
    /// Cancellation handle for the turn. Blocking tools that honor it can stop early;
    /// the host still enforces cancellation by aborting the spawn_blocking task.
    pub cancel: Option<vikram_contracts::CancellationToken>,
}

impl Default for ToolContext {
    fn default() -> Self {
        Self {
            workspace_root: PathBuf::new(),
            sandbox: crate::sandbox::Sandbox::disabled("default"),
            spill: crate::spill::Spill::disabled(),
            runtime: None,
            session: None,
            agent: None,
            bot: None,
            cancel: None,
        }
    }
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolContext")
            .field("workspace_root", &self.workspace_root)
            .field("sandbox", &self.sandbox)
            .field("spill", &self.spill)
            .field("runtime", &self.runtime.as_ref().map(|_| "runtime"))
            .field("session", &self.session)
            .field("agent", &self.agent)
            .field("bot", &self.bot)
            .field("cancel", &self.cancel.as_ref().map(|_| "token"))
            .finish()
    }
}

impl ToolContext {
    /// The on-by-default context: sandbox resolved from the caller's settings, no spool, no runtime.
    pub fn new(workspace_root: PathBuf, settings: &crate::config::SandboxSettings) -> Self {
        let sandbox = if settings.enabled {
            crate::sandbox::Sandbox::detect_with_profile(
                settings.profile,
                settings.allow_network,
                settings.read_only_paths.clone(),
            )
        } else {
            crate::sandbox::Sandbox::disabled("disabled in config")
        };
        Self {
            workspace_root,
            sandbox,
            spill: crate::spill::Spill::disabled(),
            runtime: None,
            session: None,
            agent: None,
            bot: None,
            cancel: None,
        }
    }
}

/// Read back a slice of a tool result that was too large to stay in the transcript.
///
/// The digest the host journaled names the handle; this is the only way to get at the middle of an
/// elided result, and it can only address the spool belonging to the session making the call.
pub(crate) struct OutputRead;

impl Tool for OutputRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "output.read".into(),
            description: "Read a spooled result, or grep it with `find`.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "spool handle"},
                    "offset": {"type": "integer", "description": "character offset; not with `find`"},
                    "limit": {"type": "integer", "description": "characters; not with `find`"},
                    "find": {"type": "string", "description": "matching lines with two lines of context"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("output")
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "output.read",
            format!("spool/{id}"),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = arg_str(args, "id")?;
        let find = match args.get("find") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(other) => {
                return Err(VikramError::ToolInput(format!(
                    "argument `find` must be a string, not {}",
                    json_kind(other)
                )));
            }
        };
        if let Some(find) = find {
            if matches!(args.get("offset"), Some(value) if !value.is_null())
                || matches!(args.get("limit"), Some(value) if !value.is_null())
            {
                return Ok(ToolOutput {
                    content: "`find` and `offset`/`limit` are mutually exclusive: `find` returns \
                              matching lines with context, so it has no page to offset"
                        .into(),
                    ok: false,
                });
            }
            let read = ctx.spill.find(&id, &find);
            return Ok(match read {
                Ok(content) => ToolOutput { content, ok: true },
                Err(error) => ToolOutput {
                    content: error,
                    ok: false,
                },
            });
        }
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(crate::spill::SPILL_READ_LIMIT as u64) as usize;
        let read = ctx.spill.read(&id, offset, limit);
        Ok(match read {
            Ok(content) => ToolOutput { content, ok: true },
            Err(error) => ToolOutput {
                content: error,
                ok: false,
            },
        })
    }
}

/// Enumerate the handles this session has spooled, so a model can find a result it remembers
/// seeing without the original marker.
pub(crate) struct OutputList;

impl Tool for OutputList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "output.list".into(),
            description: "List this session's spooled output handles with their size.".into(),
            schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "output.list",
            "spool",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        Ok(match ctx.spill.list() {
            Ok(entries) if entries.is_empty() => ToolOutput {
                content: "no spooled output in this session".into(),
                ok: true,
            },
            Ok(entries) => ToolOutput {
                content: entries
                    .iter()
                    .map(|entry| {
                        format!(
                            "{}: {} bytes, {} characters written",
                            entry.id, entry.bytes, entry.characters
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                ok: true,
            },
            Err(error) => ToolOutput {
                content: error,
                ok: false,
            },
        })
    }
}

pub use crate::provider::ToolSpec;

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// How the host should describe this call to policy.
    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError>;
    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError>;
    /// What the operator will see change if this call is approved. The default is no preview: a
    /// tool that cannot describe its effect opts out instead of showing a guess. The context is the
    /// same one `run` gets, because a preview of a path needs the workspace root to resolve it.
    fn preview(
        &self,
        _call: &vikram_contracts::ToolCall,
        _ctx: &ToolContext,
    ) -> Option<crate::types::ApprovalPreview> {
        None
    }
}

/// What a tool needs from the posture before its schema is worth sending.
///
/// This is the schema gate, never the permission gate. A hidden tool is still registered and still
/// callable; a shown tool still has to pass policy on every call. The gate exists because 103 schemas
/// on every request is context the transcript needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolGate {
    /// The strongest action the tool reports to policy. `Read` is the only action a read-only
    /// posture runs, which is what keeps writes and commands out of plan mode.
    pub action: ActionKind,
    /// The tool's own permission is `SideEffect::Destructive`: it exists to remove something.
    /// Tools that are only *sometimes* destructive because of their arguments (`shell.run`,
    /// `terminal`, `process`) are not flagged: the arguments decide, and policy gates each call.
    pub destructive: bool,
    /// The tool cannot succeed unless a human answers.
    pub interactive: bool,
}

const fn gate(action: ActionKind, destructive: bool, interactive: bool) -> ToolGate {
    ToolGate {
        action,
        destructive,
        interactive,
    }
}

/// The posture in force, plus whether its policy can let an irreversible call run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolSurface {
    pub mode: PermissionMode,
    /// Widen this when the rule book already covers a destructive verb. The surface is a context
    /// budget, so a tool the operator allowed must not disappear from the model's list.
    pub destructive_allowed: bool,
}

impl ToolSurface {
    /// The posture's own answer. `plan` is read-only and `unattended` cannot ask, so neither can
    /// let a destructive call run; every other posture either asks a human or auto-approves.
    pub fn for_mode(mode: PermissionMode) -> Self {
        Self {
            mode,
            destructive_allowed: !matches!(mode, PermissionMode::Plan | PermissionMode::Unattended),
        }
    }

    pub fn admits(&self, gate: ToolGate) -> bool {
        if gate.interactive && self.mode == PermissionMode::Unattended {
            return false;
        }
        if gate.destructive && !self.destructive_allowed {
            return false;
        }
        if self.mode == PermissionMode::Plan {
            // Exactly the posture's own test for a read: `PermissionMode::resolve` refuses every
            // non-read in plan mode, so advertising one would spend a schema on a refusal.
            return gate.action == ActionKind::Read;
        }
        true
    }
}

/// The gate for one tool, keyed by the name the model calls. `None` for a name the catalogue does
/// not know — MCP servers, the daemon's scheduler — which `gate_of` keeps visible everywhere.
///
/// The table lives in `families::CATALOGUE`, beside the family, so one row classifies a tool for
/// both questions. The classification follows each tool's own `permission`: a tool that can report
/// `ActionKind::Write` is a write tool even when one subcommand only reads, because the schema is a
/// promise about what the tool can do.
pub(crate) fn gate_for(name: &str) -> Option<ToolGate> {
    if let Some(gate) = crate::tools::families::gate_of_registered(name) {
        return Some(gate);
    }
    // A callable a plugin declared for itself. Every one of them runs the plugin's entry, so it
    // gates like `plugin.execute`; the read-only lifecycle verbs are catalogue rows and were
    // answered above, which is why this arm cannot swallow them.
    if name.starts_with("plugin.") {
        return Some(gate(ActionKind::Execute, false, false));
    }
    None
}

/// The gate for a tool, including families this table does not know. An unknown family stays
/// visible in every posture: hiding a tool we cannot classify would take away a capability, and a
/// read-only posture refuses the call anyway.
pub fn gate_of(name: &str) -> ToolGate {
    gate_for(name).unwrap_or(gate(ActionKind::Read, false, false))
}

/// The schemas a request in `mode` carries.
pub fn schemas_for_mode(mode: PermissionMode, specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
    schemas_for_surface(ToolSurface::for_mode(mode), specs)
}

/// The schemas a request carries under an explicit surface.
pub fn schemas_for_surface(surface: ToolSurface, specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
    specs
        .into_iter()
        .filter(|spec| surface.admits(gate_of(&spec.name)))
        .collect()
}

/// Extra tool families that the host installs at startup.
///
/// The runtime cannot depend on the crates that own some families — the daemon owns the scheduler
/// and already depends on the runtime — so it offers one seam instead: a family registers a
/// factory once, and every registry this process builds calls it.
type Extension = fn(&ToolRegistry);

fn extensions() -> &'static std::sync::Mutex<Vec<Extension>> {
    static EXTENSIONS: std::sync::OnceLock<std::sync::Mutex<Vec<Extension>>> =
        std::sync::OnceLock::new();
    EXTENSIONS.get_or_init(Default::default)
}

/// Install a family. Calling it twice with the same factory is a no-op, so a host that installs
/// and a registry that is built later cannot produce two tools with one name.
pub fn install_extension(factory: Extension) {
    let mut list = extensions().lock().expect("extensions lock");
    if !list.iter().any(|known| *known as usize == factory as usize) {
        list.push(factory);
    }
}

/// One path's lock state: a taken flag plus the condvar that wakes the next writer. A flag and a
/// condvar rather than `std::sync::Mutex<()>`, because a `MutexGuard` cannot be stored beside the
/// `Arc` it borrows from — the guard below has to own both the state and the holding of it.
struct PathLockState {
    taken: std::sync::Mutex<bool>,
    available: std::sync::Condvar,
}

impl PathLockState {
    fn new() -> Self {
        Self {
            taken: std::sync::Mutex::new(false),
            available: std::sync::Condvar::new(),
        }
    }

    fn acquire(&self) {
        let mut taken = self
            .taken
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *taken {
            taken = self
                .available
                .wait(taken)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *taken = true;
    }

    fn release(&self) {
        {
            let mut taken = self
                .taken
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *taken = false;
        }
        self.available.notify_one();
    }
}

/// The per-path locks `fs.write`/`fs.edit`/`fs.patch` serialize their stamp-check-plus-write
/// critical section on, keyed by the canonical path [`canonical_resource`] resolved. Process-wide
/// on purpose: the file is a process-global resource and writers arrive through contexts of three
/// shapes — a turn's session (which carries `Arc<RuntimeInner>`), a direct CLI/MCP call (which
/// carries no runtime, so no registry is reachable through the context), and tests. A registry on
/// `ToolRegistry` would miss the second shape entirely; this one covers all of them because the
/// key is the path itself.
fn path_lock_registry() -> &'static std::sync::Mutex<HashMap<PathBuf, Arc<PathLockState>>> {
    static LOCKS: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, Arc<PathLockState>>>> =
        std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

/// Backstop bound for [`path_lock_registry`]: entries are pruned as their last holder drops (see
/// [`PathLockGuard`]), so this only fires if holders somehow accumulate — and then only idle
/// entries (held by the map alone) are dropped, which costs the next writer one fresh lock.
const PATH_LOCK_CAP: usize = 4096;

/// Holding one path's lock. Dropping it releases the path and then prunes the registry entry when
/// nobody else holds or waits on it: at that point the map and this guard are the only `Arc`s
/// (`strong_count == 2`), because every holder and every waiter clones one before blocking.
/// Releasing before the prune check is what makes removal safe — a writer that clones the state
/// after an entry was removed makes a fresh one and enters an already-released path, while a
/// writer that cloned before removal has raised the count past 2 and keeps the entry (and the
/// state it is about to wait on) alive.
pub(crate) struct PathLockGuard {
    path: PathBuf,
    state: Arc<PathLockState>,
}

impl Drop for PathLockGuard {
    fn drop(&mut self) {
        self.state.release();
        let mut locks = path_lock_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if locks
            .get(&self.path)
            .is_some_and(|state| Arc::ptr_eq(state, &self.state) && Arc::strong_count(state) == 2)
        {
            locks.remove(&self.path);
        }
    }
}

/// Take `path`'s write lock. Tools run on `spawn_blocking`, so blocking the thread here is the
/// ordinary cost of a same-path writer finishing first; unrelated paths never wait on each other.
pub(crate) fn lock_path(path: &Path) -> PathLockGuard {
    let state = {
        let mut locks = path_lock_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if locks.len() >= PATH_LOCK_CAP {
            locks.retain(|_, state| Arc::strong_count(state) > 1);
        }
        locks
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(PathLockState::new()))
            .clone()
    };
    state.acquire();
    PathLockGuard {
        path: path.to_path_buf(),
        state,
    }
}

/// Take several paths' locks in sorted, deduplicated order, so two multi-file writers (patches)
/// cannot deadlock by taking the same paths in opposite orders.
pub(crate) fn lock_paths(paths: &[PathBuf]) -> Vec<PathLockGuard> {
    let mut unique: Vec<PathBuf> = paths.to_vec();
    unique.sort();
    unique.dedup();
    unique.iter().map(|path| lock_path(path)).collect()
}

pub struct ToolRegistry {
    tools: Arc<std::sync::Mutex<BTreeMap<String, Arc<dyn Tool>>>>,
    disabled: Arc<std::sync::Mutex<HashSet<String>>>,
    /// Tools the model has already been told about — by calling them, or by asking `tools.search` —
    /// stamped with the admission round they were last found or called in. Sticky within the idle
    /// budget (`families::STICKY_MAX_IDLE_ROUNDS`): a tool that was callable a moment ago must not
    /// vanish from the list and leave the model believing it hallucinated the capability, but one
    /// untouched for dozens of rounds demotes back to family admission.
    sticky: Arc<std::sync::Mutex<BTreeMap<String, u64>>>,
    /// Admission rounds computed (one per `specs_for_mode` call): the clock the
    /// sticky stamps above are measured against.
    admission_rounds: Arc<AtomicU64>,
    /// Workspace files each session has already seen — read, or written by the session itself —
    /// keyed by session so one session's reads never excuse another's blind edit. Process-local
    /// like `sticky`: a restart starts the memory over, which only ever costs one extra `fs.read`.
    seen: Arc<std::sync::Mutex<HashMap<vikram_contracts::SessionId, HashMap<PathBuf, FileStamp>>>>,
    facts: SessionFacts,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::empty(SessionFacts::default())
    }

    fn empty(facts: SessionFacts) -> Self {
        let home = crate::config::vikram_home();
        let path = home.join("disabled_tools.json");
        let disabled = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();
        Self {
            tools: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
            disabled: Arc::new(std::sync::Mutex::new(disabled)),
            sticky: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
            admission_rounds: Arc::new(AtomicU64::new(0)),
            seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
            facts,
        }
    }

    /// A registry with the shipped catalogue and the facts a workspace can offer.
    ///
    /// The factory is where inference starts: `with_plugins` is the production path and the only
    /// one that looks at the machine. A bare registry (`with_builtins`) is deliberately fact-free,
    /// so a test's answer never depends on whether the machine running it has a display.
    pub fn with_plugins(workspace: &std::path::Path) -> Self {
        let mut declared: Vec<(String, crate::plugins::PluginTool)> = Vec::new();
        for plugin in crate::PluginRegistry::for_workspace(workspace).plugins() {
            if !plugin.installed || !plugin.loaded {
                continue;
            }
            let Ok(manifest) = crate::plugins::PluginManifest::from_dir(&plugin.path) else {
                continue;
            };
            for tool in manifest.tools {
                declared.push((plugin.id(), tool));
            }
        }
        let mut facts = crate::tools::families::detect(Some(workspace));
        facts.plugins = !declared.is_empty();
        let registry = Self::with_builtins_and(facts);
        for (plugin, tool) in declared {
            let name = format!("plugin.{}", tool.name);
            if registry.contains(&name) {
                eprintln!(
                    "vikram: plugin `{plugin}` declares tool `{}`, but `{name}` is already \
                     registered; the plugin callable was skipped",
                    tool.name
                );
                continue;
            }
            registry.register(Box::new(crate::tools::plugins::PluginToolCall::new(
                plugin, tool,
            )));
        }
        registry
    }

    pub fn with_builtins() -> Self {
        Self::with_builtins_and(SessionFacts::default())
    }

    fn with_builtins_and(facts: SessionFacts) -> Self {
        let registry = Self::empty(facts);
        registry.register(Box::new(ToolSearch::new(
            Arc::clone(&registry.tools),
            Arc::clone(&registry.disabled),
            Arc::clone(&registry.sticky),
            Arc::clone(&registry.admission_rounds),
        )));
        registry.register(Box::new(ReadFile));
        registry.register(Box::new(StatEntry));
        registry.register(Box::new(ListDir));
        registry.register(Box::new(DocRead));
        registry.register(Box::new(DbBackup));
        registry.register(Box::new(DbQuery));
        registry.register(Box::new(DeployRun));
        registry.register(Box::new(WriteFile));
        registry.register(Box::new(EditFile));
        registry.register(Box::new(PatchFiles));
        registry.register(Box::new(DeleteFile));
        registry.register(Box::new(GlobFiles));
        registry.register(Box::new(MoveEntry));
        registry.register(Box::new(CopyEntry));
        registry.register(Box::new(AppendFile));
        registry.register(Box::new(SearchText));
        registry.register(Box::new(RunShell));
        registry.register(Box::new(TerminalExec));
        registry.register(Box::new(Git));
        registry.register(Box::new(GitStatus));
        registry.register(Box::new(GitDiff));
        registry.register(Box::new(GitLog));
        registry.register(Box::new(GitCommit));
        registry.register(Box::new(GitBranch));
        registry.register(Box::new(GitStash));
        registry.register(Box::new(GitPush));
        registry.register(Box::new(GitPull));
        registry.register(Box::new(GitFetch));
        registry.register(Box::new(GitCheckout));
        registry.register(Box::new(GitTag));
        registry.register(Box::new(GitMerge));
        registry.register(Box::new(GitRemote));
        registry.register(Box::new(GitStatusTool));
        registry.register(Box::new(GitDiffTool));
        registry.register(Box::new(GitLogTool));
        registry.register(Box::new(GitCommitTool));
        registry.register(Box::new(GitBranchTool));
        registry.register(Box::new(GitStashTool));
        registry.register(Box::new(GitPushTool));
        registry.register(Box::new(GitPullTool));
        registry.register(Box::new(GitFetchTool));
        registry.register(Box::new(GitCheckoutTool));
        registry.register(Box::new(GitTagTool));
        registry.register(Box::new(GitMergeTool));
        registry.register(Box::new(GitRemoteTool));
        registry.register(Box::new(BuildRun));
        registry.register(Box::new(TestRun));
        registry.register(Box::new(VerifyRun));
        registry.register(Box::new(VerifyStatus));
        registry.register(Box::new(TestRunTool));
        registry.register(Box::new(BuildCheck));
        registry.register(Box::new(MemorySave));
        registry.register(Box::new(MemorySearch));
        registry.register(Box::new(MemoryList));
        registry.register(Box::new(MemoryDelete));
        registry.register(Box::new(MemoryNote));
        registry.register(Box::new(MemoryConsolidate));
        registry.register(Box::new(Relation));
        registry.register(Box::new(SessionSearch));
        registry.register(Box::new(SessionRead));
        registry.register(Box::new(WebSearch));
        registry.register(Box::new(Research));
        registry.register(Box::new(CrossCheck));
        registry.register(Box::new(HiveCreate));
        registry.register(Box::new(HiveList));
        registry.register(Box::new(HiveShow));
        registry.register(Box::new(HiveDelegate));
        registry.register(Box::new(HiveAddMember));
        registry.register(Box::new(HiveRemoveMember));
        registry.register(Box::new(HiveDelete));
        registry.register(Box::new(crate::orchestrator::SpawnWorker));
        registry.register(Box::new(crate::orchestrator::WorkerCollect));
        registry.register(Box::new(WorkerNote));
        registry.register(Box::new(WorkerNotes));
        registry.register(Box::new(WorkerResume));
        registry.register(Box::new(WorkerCancel));
        registry.register(Box::new(WorkerList));
        registry.register(Box::new(WorkerInspect));
        registry.register(Box::new(WorkerStop));
        registry.register(Box::new(BotList));
        registry.register(Box::new(BotShow));
        registry.register(Box::new(BotCreate));
        registry.register(Box::new(BotRun));
        registry.register(Box::new(SkillList));
        registry.register(Box::new(SkillLoad));
        registry.register(Box::new(SkillSearch));
        registry.register(Box::new(SkillRead));
        registry.register(Box::new(Diagnostics));
        registry.register(Box::new(SystemStatus));
        registry.register(Box::new(SystemThreats));
        registry.register(Box::new(Process));
        registry.register(Box::new(ProcessStart));
        registry.register(Box::new(ProcessRestart));
        registry.register(Box::new(ProcessSignal));
        registry.register(Box::new(Task));
        registry.register(Box::new(UpdatePlan));
        registry.register(Box::new(AskUser));
        registry.register(Box::new(Draw));
        registry.register(Box::new(MessagePoll));
        registry.register(Box::new(MessageCard));
        registry.register(Box::new(MessageDraft));
        registry.register(Box::new(MessageReact));
        registry.register(Box::new(PermissionCheck));
        registry.register(Box::new(BrowserFetch));
        registry.register(Box::new(BrowserDom));
        registry.register(Box::new(BrowserLinks));
        registry.register(Box::new(BrowserScreenshot));
        registry.register(Box::new(BrowserOpen));
        registry.register(Box::new(BrowserNavigate));
        registry.register(Box::new(BrowserEval));
        registry.register(Box::new(BrowserClick));
        registry.register(Box::new(BrowserType));
        registry.register(Box::new(BrowserScroll));
        registry.register(Box::new(BrowserText));
        registry.register(Box::new(BrowserClose));
        registry.register(Box::new(BrowserSessions));
        registry.register(Box::new(BrowserTabs));
        registry.register(Box::new(BrowserTabOpen));
        registry.register(Box::new(BrowserTabClose));
        registry.register(Box::new(BrowserTabSwitch));
        registry.register(Box::new(BrowserFind));
        registry.register(Box::new(BrowserA11y));
        registry.register(Box::new(BrowserSelect));
        registry.register(Box::new(BrowserSubmit));
        registry.register(Box::new(BrowserUpload));
        registry.register(Box::new(BrowserConsole));
        registry.register(Box::new(BrowserNetwork));
        registry.register(Box::new(BrowserPerf));
        registry.register(Box::new(BrowserHeap));
        registry.register(Box::new(BrowserLighthouse));
        registry.register(Box::new(MediaPlay));
        registry.register(Box::new(MediaStop));
        registry.register(Box::new(MediaStatus));
        registry.register(Box::new(CodeReview));
        registry.register(Box::new(LspHover));
        registry.register(Box::new(LspDefinition));
        registry.register(Box::new(LspReferences));
        registry.register(Box::new(LspSymbols));
        registry.register(Box::new(LspDiagnostics));
        registry.register(Box::new(CodeIndexTool));
        registry.register(Box::new(CodeSearch));
        registry.register(Box::new(KanbanCreate));
        registry.register(Box::new(KanbanList));
        registry.register(Box::new(KanbanClaim));
        registry.register(Box::new(KanbanUpdate));
        registry.register(Box::new(KanbanShow));
        registry.register(Box::new(TicketCreate));
        registry.register(Box::new(TicketList));
        registry.register(Box::new(TicketShow));
        registry.register(Box::new(TicketMessage));
        registry.register(Box::new(TicketAddParticipant));
        registry.register(Box::new(TicketRemoveParticipant));
        registry.register(Box::new(TicketAssign));
        registry.register(Box::new(TicketAssignments));
        registry.register(Box::new(PluginExecute));
        registry.register(Box::new(PluginList));
        registry.register(Box::new(PluginInstall));
        registry.register(Box::new(PluginUninstall));
        registry.register(Box::new(PluginEnable));
        registry.register(Box::new(PluginDisable));
        registry.register(Box::new(PluginValidate));
        registry.register(Box::new(PluginInspect));
        registry.register(Box::new(PluginDeps));
        registry.register(Box::new(TerminalTool));
        registry.register(Box::new(OutputRead));
        registry.register(Box::new(OutputList));
        crate::computer::register(&registry);
        for factory in extensions().lock().expect("extensions lock").iter() {
            factory(&registry);
        }
        registry
    }

    pub fn register(&self, tool: Box<dyn Tool>) {
        self.tools
            .lock()
            .expect("tools lock")
            .insert(tool.spec().name, Arc::from(tool));
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.tools.lock().expect("tools lock").contains_key(name)
    }

    /// Cloned handle so a tool can be moved into a blocking task.
    ///
    /// Reading a tool is what makes it sticky: the execution path resolves every call through this
    /// method, so a deferred tool that gets called anyway is in the next request's catalogue rather
    /// than silently callable-but-unlisted.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let tool = self.tools.lock().expect("tools lock").get(name).cloned();
        if tool.is_some() {
            self.sticky.lock().expect("sticky lock").insert(
                name.to_owned(),
                self.admission_rounds.load(Ordering::Relaxed),
            );
        }
        tool
    }

    /// The discovery bridge over this registry's own maps, so it sees plugin callables and
    /// extension families registered after it.
    #[cfg(test)]
    pub(crate) fn searcher(&self) -> ToolSearch {
        ToolSearch::new(
            Arc::clone(&self.tools),
            Arc::clone(&self.disabled),
            Arc::clone(&self.sticky),
            Arc::clone(&self.admission_rounds),
        )
    }

    #[cfg(test)]
    pub(crate) fn sticky_names(&self) -> BTreeSet<String> {
        self.sticky
            .lock()
            .expect("sticky lock")
            .keys()
            .cloned()
            .collect()
    }

    /// A registry with explicit facts, so a test can ask what a display or an index would buy
    /// without owning either.
    #[cfg(test)]
    pub(crate) fn with_session_facts(facts: SessionFacts) -> Self {
        Self::with_builtins_and(facts)
    }

    /// A registry that ignores this machine's `disabled_tools.json`. The operator's own choices
    /// must not decide whether a test passes.
    #[cfg(test)]
    pub(crate) fn with_builtins_ignoring_home() -> Self {
        let registry = Self::with_builtins_and(SessionFacts::default());
        registry.disabled.lock().expect("disabled lock").clear();
        registry
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let disabled = self.disabled.lock().expect("disabled lock").clone();
        self.tools
            .lock()
            .expect("tools lock")
            .values()
            .filter(|t| !disabled.contains(&t.spec().name))
            .map(|t| crate::tools::catalogue::refine(t.spec()))
            .collect()
    }

    /// The schemas to send with a request in `mode`: the posture's gate, then the families this
    /// session needs, then the hard ceiling. What the model is told exists — not what the host will
    /// run: every tool stays registered, and every call still passes policy.
    pub fn specs_for_mode(&self, mode: PermissionMode) -> Vec<ToolSpec> {
        let specs = schemas_for_mode(mode, self.specs());
        let round = self.admission_rounds.fetch_add(1, Ordering::Relaxed) + 1;
        let mut sticky = self.sticky.lock().expect("sticky lock").clone();
        // Prune long-unused non-core stamps so a later search re-stamps fresh
        // and the map cannot grow without bound; `admit` applies the same rule.
        sticky.retain(|name, last_used| {
            round.saturating_sub(*last_used) <= crate::tools::families::STICKY_MAX_IDLE_ROUNDS
                || crate::tools::families::family_of(name)
                    == Some(crate::tools::families::ToolFamily::Core)
        });
        *self.sticky.lock().expect("sticky lock") = sticky.clone();
        crate::tools::families::admit(specs, self.facts, &sticky, round)
    }

    /// Record that `session` has seen `path` — read it, or written it — so a later `fs.edit` or
    /// overwrite is not blind. Canonical paths only: every caller resolves through
    /// `canonical_resource` first, so `./a.txt` and `a.txt` land on the same entry.
    pub(crate) fn note_file_seen(&self, session: &vikram_contracts::SessionId, path: &Path) {
        self.seen
            .lock()
            .expect("seen lock")
            .entry(session.clone())
            .or_default()
            .insert(path.to_path_buf(), FileStamp::of(path));
    }

    /// Whether `session` has seen `path` since this registry was built.
    pub(crate) fn file_seen(&self, session: &vikram_contracts::SessionId, path: &Path) -> bool {
        self.seen
            .lock()
            .expect("seen lock")
            .get(session)
            .is_some_and(|seen| seen.contains_key(path))
    }

    /// Whether `path` still looks like it did when this session saw it. `false` when the file was
    /// never seen, so callers check [`Self::file_seen`] first.
    pub(crate) fn file_unchanged(
        &self,
        session: &vikram_contracts::SessionId,
        path: &Path,
    ) -> bool {
        self.seen
            .lock()
            .expect("seen lock")
            .get(session)
            .and_then(|seen| seen.get(path))
            .is_some_and(|stamp| *stamp == FileStamp::of(path))
    }

    pub fn names(&self) -> Vec<String> {
        self.tools
            .lock()
            .expect("tools lock")
            .keys()
            .cloned()
            .collect()
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        !self.disabled.lock().expect("disabled lock").contains(name)
    }

    pub fn tool_enable(&self, name: &str) {
        self.disabled.lock().expect("disabled lock").remove(name);
        self.persist_disabled();
    }

    pub fn tool_disable(&self, name: &str) {
        self.disabled
            .lock()
            .expect("disabled lock")
            .insert(name.to_owned());
        self.persist_disabled();
    }

    fn persist_disabled(&self) {
        let disabled: Vec<String> = self
            .disabled
            .lock()
            .expect("disabled lock")
            .iter()
            .cloned()
            .collect();
        let path = crate::config::vikram_home().join("disabled_tools.json");
        let _ = std::fs::create_dir_all(crate::config::vikram_home());
        let _ = std::fs::write(&path, serde_json::to_string(&disabled).unwrap_or_default());
    }

    /// Iterate over registered tools (snapshot of Arcs).
    pub fn all(&self) -> Vec<Arc<dyn Tool>> {
        self.tools
            .lock()
            .expect("tools lock")
            .values()
            .cloned()
            .collect()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// The last resort for a result that nothing can hold: the head, the tail, and a marker where the
/// middle was.
///
/// A tool running inside a session must not call this first: it goes through `carried`, which
/// stores the original before cutting. `truncated` is that funnel's fallback, for the runs where
/// there is no spool to store to (a direct CLI call, or a failed write). Cutting first is only safe
/// when nothing else could have held the body — which is how a model came to be told it had a build
/// log whose error had already been removed. The marker it writes is now literal: the span it names
/// is gone.
pub(crate) fn truncated(text: String) -> String {
    if text.len() <= MAX_TOOL_OUTPUT {
        return text;
    }
    let (head_cut, tail_start) = cut_span(&text);
    let dropped = tail_start - head_cut;
    head_and_tail(
        &text,
        head_cut,
        tail_start,
        &format!(
            "\n… [{dropped} {} — this result was reduced to its head and tail before it reached any spool; the span named here is gone, not recoverable]\n",
            crate::spill::ELIDED_MARKER
        ),
    )
}

/// The funnel every oversized tool result goes through: store the original, then cut the preview.
///
/// The order is the whole point. `truncated` cuts first, so a result spooled afterwards is a cut
/// result and the handle it advertises cannot return the middle. Here the original is written
/// before anything is dropped, so the head and tail the transcript carries are a preview of a body
/// that still exists on disk, and the block says so. When there is no spool — or the write fails —
/// the honest cut is what remains: it names the span as gone rather than pointing at a file.
pub(crate) fn carried(text: String, ctx: &ToolContext) -> String {
    if text.len() <= MAX_TOOL_OUTPUT {
        return text;
    }
    let Some(handle) = ctx.spill.store(&text) else {
        return truncated(text);
    };
    let (head_cut, tail_start) = cut_span(&text);
    let omitted = tail_start - head_cut;
    let mut preview = head_and_tail(
        &text,
        head_cut,
        tail_start,
        &crate::spill::carried_seam(&handle, omitted),
    );
    // The block sits after the first line, not before it: a tool's first line is the one other code
    // reads (the verify verdict, the message markers), and it stays first. It is also inside the
    // head, which is the half a later digest keeps, so the handle is not the first thing dropped.
    let block = crate::spill::carried_pointer(&handle, text.len(), omitted);
    match preview.find('\n') {
        Some(at) => preview.insert_str(at + 1, &block),
        None => preview.insert_str(0, &block),
    }
    preview
}

/// The byte span of the head and the tail, cut on character boundaries so the preview never splits
/// a character in half.
fn cut_span(text: &str) -> (usize, usize) {
    (
        floor_boundary(text, TRUNCATION_HEAD),
        ceil_boundary(text, text.len() - TRUNCATION_TAIL),
    )
}

fn head_and_tail(text: &str, head_cut: usize, tail_start: usize, seam: &str) -> String {
    let mut out = String::with_capacity(head_cut + (text.len() - tail_start) + seam.len());
    out.push_str(&text[..head_cut]);
    out.push_str(seam);
    out.push_str(&text[tail_start..]);
    out
}

/// The largest char boundary at or below `target`, so a slice cut never splits a character.
fn floor_boundary(text: &str, target: usize) -> usize {
    let mut cut = target.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// The smallest char boundary at or above `target`.
fn ceil_boundary(text: &str, target: usize) -> usize {
    let mut cut = target.min(text.len());
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    cut
}

pub(crate) fn arg_str(args: &Value, key: &str) -> Result<String, VikramError> {
    match args.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(other) => Err(VikramError::ToolInput(format!(
            "argument `{key}` must be a string, not {}",
            json_kind(other)
        ))),
        None => Err(VikramError::ToolInput(format!(
            "missing required argument `{key}` (expected a string)"
        ))),
    }
}

pub(crate) fn arg_u64(args: &Value, key: &str) -> Result<u64, VikramError> {
    match args.get(key) {
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
            VikramError::ToolInput(format!(
                "argument `{key}` must be a non-negative integer, not {number}"
            ))
        }),
        Some(other) => Err(VikramError::ToolInput(format!(
            "argument `{key}` must be an integer, not {}",
            json_kind(other)
        ))),
        None => Err(VikramError::ToolInput(format!(
            "missing required argument `{key}` (expected an integer)"
        ))),
    }
}

pub(crate) fn arg_i64(args: &Value, key: &str) -> Result<i64, VikramError> {
    match args.get(key) {
        Some(Value::Number(number)) => number.as_i64().ok_or_else(|| {
            VikramError::ToolInput(format!(
                "argument `{key}` must be a whole number, not {number}"
            ))
        }),
        Some(other) => Err(VikramError::ToolInput(format!(
            "argument `{key}` must be an integer, not {}",
            json_kind(other)
        ))),
        None => Err(VikramError::ToolInput(format!(
            "missing required argument `{key}` (expected an integer)"
        ))),
    }
}

pub(crate) fn arg_array(args: &Value, key: &str) -> Result<Vec<Value>, VikramError> {
    match args.get(key) {
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(other) => Err(VikramError::ToolInput(format!(
            "argument `{key}` must be an array, not {}",
            json_kind(other)
        ))),
        None => Err(VikramError::ToolInput(format!(
            "missing required argument `{key}` (expected an array)"
        ))),
    }
}

/// One short line for a refused call: the schema's required arguments and a minimal example
/// object with placeholder values. `None` when the tool has no required arguments, because an
/// empty hint would cost context without telling the model what to add.
pub(crate) fn tool_input_hint(spec: &ToolSpec) -> Option<String> {
    let required: Vec<&str> = spec
        .schema
        .get("required")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if required.is_empty() {
        return None;
    }
    let properties = spec.schema.get("properties").and_then(Value::as_object);
    let mut example = serde_json::Map::new();
    for name in &required {
        let value = properties
            .and_then(|properties| properties.get(*name))
            .and_then(placeholder_for)
            .unwrap_or_else(|| Value::String("<value>".into()));
        example.insert((*name).to_owned(), value);
    }
    let list = serde_json::to_string(&required).unwrap_or_else(|_| "[]".into());
    Some(clip_chars(
        &format!("required: {list}; example {}", Value::Object(example)),
        200,
    ))
}

/// The value a schema's `type` suggests for an example object, so the model sees the shape rather
/// than a string where an integer belongs.
fn placeholder_for(schema: &Value) -> Option<Value> {
    match schema.get("type").and_then(Value::as_str)? {
        "string" => Some(Value::String("<string>".into())),
        "integer" => Some(Value::from(1)),
        "number" => Some(Value::from(1.0)),
        "boolean" => Some(Value::Bool(false)),
        "array" => Some(Value::Array(Vec::new())),
        "object" => Some(Value::Object(Default::default())),
        _ => Some(Value::String("<value>".into())),
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// What a value is, in words, for an error that says what arrived instead of what was wanted.
pub(crate) fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

pub(crate) fn canonical_resource(root: &Path, raw: &str) -> Result<(PathBuf, String), VikramError> {
    let resolved =
        resolve_within(root, Path::new(raw)).ok_or_else(|| VikramError::PolicyDenied {
            reason: format!("`{raw}` is outside the workspace root `{}`", root.display()),
        })?;
    let display = resolved.to_string_lossy().into_owned();
    Ok((resolved, display))
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            schema: json!({"type": "object"}),
        }
    }

    fn builtins() -> ToolRegistry {
        ToolRegistry::with_builtins()
    }

    /// Names advertised in `mode`, taken from every registered spec so a machine with tools
    /// disabled in `disabled_tools.json` cannot change the answer.
    fn names_in(mode: vikram_contracts::PermissionMode) -> Vec<String> {
        let all: Vec<ToolSpec> = builtins()
            .all()
            .into_iter()
            .map(|tool| tool.spec())
            .collect();
        schemas_for_mode(mode, all)
            .into_iter()
            .map(|spec| spec.name)
            .collect()
    }

    fn has(names: &[String], name: &str) -> bool {
        names.iter().any(|n| n == name)
    }

    fn with_a_declared_plugin_tool() -> ToolRegistry {
        let registry = ToolRegistry::with_builtins();
        registry.register(Box::new(crate::tools::plugins::PluginToolCall::new(
            "demo",
            crate::plugins::PluginTool {
                name: "send".into(),
                description: "Send a message into a channel".into(),
                params: [("channel".to_owned(), "Where the message goes".to_owned())]
                    .into_iter()
                    .collect(),
                required: vec!["channel".into()],
            },
        )));
        registry
    }

    #[test]
    fn a_declared_plugin_tool_is_advertised_under_its_own_name() {
        let registry = with_a_declared_plugin_tool();
        let spec = registry
            .get("plugin.send")
            .expect("the declared tool is registered")
            .spec();

        assert_eq!(spec.name, "plugin.send");
        assert_eq!(spec.schema["required"][0], "channel");
        assert_eq!(spec.schema["properties"]["channel"]["type"], "string");
        assert_eq!(
            spec.schema["properties"]["channel"]["description"],
            "Where the message goes"
        );
    }

    #[test]
    fn a_declared_plugin_tool_is_hidden_in_plan_and_offered_unattended() {
        let registry = with_a_declared_plugin_tool();
        let all: Vec<ToolSpec> = registry.all().into_iter().map(|tool| tool.spec()).collect();
        let plan: Vec<String> =
            schemas_for_mode(vikram_contracts::PermissionMode::Plan, all.clone())
                .into_iter()
                .map(|spec| spec.name)
                .collect();
        let unattended: Vec<String> =
            schemas_for_mode(vikram_contracts::PermissionMode::Unattended, all)
                .into_iter()
                .map(|spec| spec.name)
                .collect();

        assert!(!has(&plan, "plugin.send"));
        assert!(has(&unattended, "plugin.send"));
        assert!(
            has(&plan, "plugin.list"),
            "the read-only plugin verbs stay visible in plan"
        );
    }

    #[test]
    fn read_only_mode_omits_write_and_execute_tools() {
        let names = names_in(vikram_contracts::PermissionMode::Plan);

        for hidden in [
            "fs.write",
            "fs.edit",
            "fs.patch",
            "fs.delete",
            "shell.run",
            "terminal",
            "terminal.exec",
        ] {
            assert!(
                !has(&names, hidden),
                "plan mode must not advertise `{hidden}`"
            );
        }
        for kept in ["fs.read", "fs.list", "search.text", "update_plan"] {
            assert!(has(&names, kept), "plan mode still needs `{kept}`");
        }
        assert!(
            names.len() < builtins().all().len(),
            "the gate actually removes something"
        );
    }

    #[test]
    fn edit_mode_includes_write_and_execute_tools() {
        let names = names_in(vikram_contracts::PermissionMode::AcceptEdits);

        for kept in [
            "fs.write",
            "fs.edit",
            "fs.patch",
            "shell.run",
            "test.run",
            "update_plan",
        ] {
            assert!(has(&names, kept), "accept edit must advertise `{kept}`");
        }
    }

    #[test]
    fn destructive_tools_need_a_policy_that_allows_them() {
        let specs = vec![spec("fs.read"), spec("fs.write"), spec("fs.delete")];

        let asked = schemas_for_mode(vikram_contracts::PermissionMode::Ask, specs.clone());
        assert!(asked.iter().any(|s| s.name == "fs.delete"));

        let held = schemas_for_surface(
            ToolSurface {
                mode: vikram_contracts::PermissionMode::Ask,
                destructive_allowed: false,
            },
            specs.clone(),
        );
        let names: Vec<&str> = held.iter().map(|s| s.name.as_str()).collect();
        assert!(!names.contains(&"fs.delete"), "a held policy hides deletes");
        assert!(
            names.contains(&"fs.write"),
            "it does not hide ordinary writes"
        );

        let unattended = names_in(vikram_contracts::PermissionMode::Unattended);
        assert!(!has(&unattended, "fs.delete"));
        assert!(
            has(&unattended, "fs.write"),
            "an allow rule can still cover a write"
        );
    }

    #[test]
    fn unattended_mode_hides_tools_that_need_a_human() {
        let names = names_in(vikram_contracts::PermissionMode::Unattended);
        for hidden in ["ask_user", "message.poll", "message.card"] {
            assert!(
                !has(&names, hidden),
                "nobody can answer `{hidden}` in an unattended run"
            );
        }
        assert!(has(&names, "update_plan"));
    }

    #[test]
    fn update_plan_is_advertised_in_every_mode() {
        for mode in vikram_contracts::PermissionMode::all() {
            let names = names_in(mode);
            assert!(
                has(&names, "update_plan"),
                "`{}` must keep the plan tool",
                mode.as_str()
            );
            assert!(
                has(&names, "fs.read"),
                "`{}` must keep the read tools",
                mode.as_str()
            );
        }
    }

    #[test]
    fn the_gated_surface_is_pinned_per_mode() {
        // Counted off every registered spec, so a machine with tools disabled in
        // `disabled_tools.json` cannot change the answer. A new tool, or a gate that stops biting,
        // moves one of these numbers and fails here on purpose.
        let all: Vec<ToolSpec> = builtins()
            .all()
            .into_iter()
            .map(|tool| tool.spec())
            .collect();
        let counts: Vec<(&str, usize)> = vikram_contracts::PermissionMode::all()
            .into_iter()
            .map(|mode| (mode.as_str(), schemas_for_mode(mode, all.clone()).len()))
            .collect();
        assert_eq!(
            counts,
            vec![
                ("ask", 180),
                ("accept edit", 180),
                ("allow list", 180),
                ("auto", 180),
                ("auto safe", 180),
                ("unattended", 167),
                ("bypass", 180),
                ("plan", 77),
            ]
        );
    }

    #[test]
    fn every_builtin_tool_is_classified_and_the_count_is_pinned() {
        let names = builtins().names();
        let unknown: Vec<&String> = names
            .iter()
            .filter(|name| gate_for(name).is_none())
            .collect();
        assert!(unknown.is_empty(), "unclassified tools: {unknown:?}");
        assert_eq!(
            names.len(),
            180,
            "the builtin tool surface changed; classify the new tool in `gate_for` and update this \
             number only when the change is deliberate"
        );
        for name in &names {
            assert!(
                gate_for(name).is_some(),
                "`{name}` has no gate; add it to `gate_for` so a mode cannot silently hide it"
            );
        }
    }
}

#[cfg(test)]
mod surface_tests {
    use super::*;
    use crate::tools::families::schema_tokens;
    use vikram_contracts::PermissionMode;

    fn names(specs: &[ToolSpec]) -> Vec<&str> {
        specs.iter().map(|spec| spec.name.as_str()).collect()
    }

    fn contains(names: &[&str], name: &str) -> bool {
        names.contains(&name)
    }

    #[test]
    fn the_default_request_fits_the_ceiling() {
        let registry = ToolRegistry::with_builtins();
        let specs = registry.specs_for_mode(PermissionMode::Ask);
        let tokens = schema_tokens(&specs);
        println!(
            "default surface: {} tools, {tokens} schema tokens",
            specs.len()
        );
        let names = names(&specs);

        assert!(
            specs.len() <= crate::tools::families::MAX_TOOLS,
            "{} tools admitted: {names:?}",
            specs.len()
        );
        assert!(
            tokens <= crate::tools::families::MAX_SCHEMA_TOKENS,
            "{tokens} schema tokens admitted"
        );
        for kept in [
            "fs.read",
            "fs.write",
            "fs.edit",
            "fs.patch",
            "fs.list",
            "search.text",
            "shell.run",
            "update_plan",
            "ask_user",
            "verify",
            "git",
            "tools.search",
            // The improvisation kit: lookup, remember, delegate. These are core on purpose —
            // without them the only way to "play music" is to imitate it with `shell.run`, which
            // is the behaviour this surface exists to stop.
            "web.search",
            "memory.save",
            "memory.search",
            "spawn_worker",
        ] {
            assert!(contains(&names, kept), "the default surface lost `{kept}`");
        }
        // `fs.glob` arrives with its own registration, so ask the registry rather than assume it.
        if registry.names().iter().any(|name| name == "fs.glob") {
            assert!(
                contains(&names, "fs.glob"),
                "a registered `fs.glob` must ride the default surface"
            );
        }
        for deferred in [
            "media.play",
            "computer.click",
            "terminal",
            "plugin.execute",
            "lsp.hover",
            "browser.fetch",
            "message.poll",
            "research",
        ] {
            assert!(
                !contains(&names, deferred),
                "`{deferred}` is deferred and must not cost schema tokens in a default request"
            );
        }
    }

    #[test]
    fn a_plan_request_is_still_a_bounded_read_only_surface() {
        let specs = ToolRegistry::with_builtins().specs_for_mode(PermissionMode::Plan);
        let names = names(&specs);

        assert!(
            specs.len() <= crate::tools::families::MAX_TOOLS,
            "{} tools in plan",
            specs.len()
        );
        assert!(contains(&names, "fs.read"));
        assert!(contains(&names, "tools.search"));
        assert!(!contains(&names, "shell.run"), "plan cannot execute");
    }

    #[test]
    fn every_fact_at_once_still_fits_the_ceiling() {
        let registry = ToolRegistry::with_session_facts(SessionFacts {
            code_index: true,
            display: true,
            plugins: true,
            gateway: true,
            media: true,
            browser: true,
        });
        let specs = registry.specs_for_mode(PermissionMode::Ask);
        let tokens = schema_tokens(&specs);
        println!(
            "everything-on surface: {} tools, {tokens} schema tokens",
            specs.len()
        );

        assert!(
            specs.len() <= crate::tools::families::MAX_TOOLS,
            "{} tools admitted with every family open",
            specs.len()
        );
        assert!(
            tokens <= crate::tools::families::MAX_SCHEMA_TOKENS,
            "{tokens} schema tokens with every family open"
        );
        assert!(
            names(&specs).contains(&"tools.search"),
            "discovery survives the ceiling"
        );
    }

    #[test]
    fn an_inferred_family_advertises_only_its_entry_point() {
        let registry = ToolRegistry::with_session_facts(SessionFacts {
            code_index: true,
            ..Default::default()
        });
        let in_mode = |mode| {
            registry
                .specs_for_mode(mode)
                .into_iter()
                .map(|spec| spec.name)
                .collect::<Vec<String>>()
        };

        let has = |names: &[String], name: &str| names.iter().any(|known| known == name);

        // The index fact buys the one tool that makes it useful rather than the whole family, so
        // a source workspace does not spend its request on symbol schemas nobody reached for.
        let plan = in_mode(PermissionMode::Plan);
        assert!(has(&plan, "code_search"), "{plan:?}");
        assert!(
            !has(&plan, "lsp.hover"),
            "the rest of the family waits for discovery: {plan:?}"
        );

        // No display fact, so the desktop family stays shut in either posture.
        assert!(!has(&plan, "computer.click"));
        assert!(!has(&in_mode(PermissionMode::Ask), "computer.click"));
        assert!(
            registry.sticky_names().is_empty(),
            "a family the facts opened is not a discovery, and must not be sticky"
        );

        // Calling a deferred tool is the way in: it rides the next request by name.
        registry
            .get("lsp.hover")
            .expect("the registry knows the tool");
        assert!(registry.sticky_names().contains("lsp.hover"));
        assert!(has(&in_mode(PermissionMode::Plan), "lsp.hover"));
    }

    #[test]
    fn the_core_set_leaves_room_for_the_ceiling_to_spend() {
        let registry = ToolRegistry::with_builtins();
        let core: Vec<ToolSpec> = registry
            .specs()
            .into_iter()
            .filter(|spec| {
                crate::tools::families::family_of(&spec.name)
                    == Some(crate::tools::families::ToolFamily::Core)
            })
            .collect();
        let tokens = schema_tokens(&core);
        println!(
            "core set: {} tools, {tokens} of {} schema tokens",
            core.len(),
            crate::tools::families::MAX_SCHEMA_TOKENS
        );

        assert!(tokens <= crate::tools::families::MAX_SCHEMA_TOKENS);
        // A ceiling is worth nothing if the pinned set spends all of it: no room would be left for
        // an inferred family or an MCP tool, and `tools.search` would be the only route to every
        // optional capability. Keep a slice of the budget unspent on purpose.
        assert!(
            tokens <= crate::tools::families::MAX_SCHEMA_TOKENS * 95 / 100,
            "{tokens} tokens of core prose spend more than 95% of the schema budget; shorten a \
             description in `catalogue.rs` rather than leaving no room for the ceiling to spend"
        );
    }

    struct Stub(ToolSpec);

    impl Tool for Stub {
        fn spec(&self) -> ToolSpec {
            self.0.clone()
        }

        fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
            Ok(PermissionRequest::new(
                ActionKind::Read,
                "stub.call",
                "stub",
                SideEffect::None,
                Trust::Model,
            ))
        }

        fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
            Ok(ToolOutput {
                content: "stub".into(),
                ok: true,
            })
        }
    }

    #[test]
    fn sixty_mcp_tools_cannot_break_the_ceiling() {
        let registry = ToolRegistry::with_builtins();
        for index in 0..60 {
            registry.register(Box::new(Stub(ToolSpec {
                name: format!("mcp.remote.tool{index}"),
                description: format!("Remote tool {index}, with a description a server wrote"),
                schema: json!({
                    "type": "object",
                    "properties": {"input": {"type": "string", "description": "the request"}},
                    "required": ["input"]
                }),
            })));
        }

        let specs = registry.specs_for_mode(PermissionMode::Ask);
        let tokens = schema_tokens(&specs);
        println!(
            "sixty MCP tools: {} tools admitted, {tokens} tokens",
            specs.len()
        );
        let names = names(&specs);

        assert!(
            specs.len() <= crate::tools::families::MAX_TOOLS,
            "{} tools admitted with sixty remote tools registered: the ceiling must bind",
            specs.len()
        );
        assert!(
            tokens <= crate::tools::families::MAX_SCHEMA_TOKENS,
            "{tokens} schema tokens admitted"
        );
        assert!(contains(&names, "fs.read"), "core survives the truncation");

        // What did not fit is still one search away.
        let output = registry
            .searcher()
            .run(
                &json!({"query": "mcp.remote.tool59"}),
                &ToolContext::default(),
            )
            .expect("discovery runs");
        assert!(
            output.content.contains("mcp.remote.tool59"),
            "an unadmitted tool must still be discoverable: {}",
            output.content
        );
    }
}

#[cfg(test)]
mod argument_tests {
    use super::*;

    #[test]
    fn a_missing_argument_is_a_tool_error_not_a_provider_rejection() {
        let err = arg_str(&json!({"content": "x"}), "path").expect_err("`path` is absent");
        assert!(
            matches!(err, VikramError::ToolInput(_)),
            "a malformed call is the model's mistake, not the endpoint's: {err:?}"
        );
        assert!(err.to_string().contains("`path`"), "{err}");
        assert!(
            !err.to_string().contains("provider"),
            "this must never blame the provider: {err}"
        );
    }

    #[test]
    fn a_non_string_argument_says_it_is_the_wrong_type_rather_than_missing() {
        let err = arg_str(&json!({"path": 3}), "path").expect_err("3 is not a string");
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`path`"), "{err}");
        assert!(err.to_string().contains("number"), "{err}");
    }

    #[test]
    fn a_missing_or_mistyped_integer_argument_is_a_tool_input_error() {
        let err = arg_u64(&json!({"limit": 12}), "offset").expect_err("`offset` is absent");
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`offset`"), "{err}");
        assert!(err.to_string().contains("integer"), "{err}");

        let err = arg_u64(&json!({"offset": -1}), "offset").expect_err("-1 is not a count");
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`offset`"), "{err}");

        let err = arg_i64(&json!({"pid": "12"}), "pid").expect_err("a string is not an integer");
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`pid`"), "{err}");
        assert!(err.to_string().contains("string"), "{err}");
    }

    #[test]
    fn a_missing_or_mistyped_array_argument_says_what_it_wanted_and_what_arrived() {
        let err = arg_array(&json!({}), "steps").expect_err("`steps` is absent");
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`steps`"), "{err}");
        assert!(err.to_string().contains("array"), "{err}");

        let err = arg_array(&json!({"steps": "one"}), "steps").expect_err("a string is not a list");
        assert!(matches!(err, VikramError::ToolInput(_)), "{err:?}");
        assert!(err.to_string().contains("`steps`"), "{err}");
        assert!(err.to_string().contains("string"), "{err}");
    }

    #[test]
    fn a_tool_input_hint_names_required_arguments_and_a_usable_example() {
        let registry = ToolRegistry::with_builtins_ignoring_home();
        let tool = registry.get("fs.read").expect("fs.read is registered");
        let hint = tool_input_hint(&tool.spec()).expect("fs.read requires `path`");
        assert!(hint.contains(r#"required: ["path"]"#), "{hint}");
        assert!(hint.contains(r#"{"path":"<string>"}"#), "{hint}");
        assert!(
            hint.chars().count() <= 200,
            "the hint stays one short line: {hint}"
        );
    }
}

#[cfg(test)]
mod carried_tests {
    use super::*;

    /// A body of just over a megabyte with a marker buried in the middle: the span every pre-spool
    /// cut destroyed, and the only proof that the handle returns what the preview omitted.
    const BURIED: &str = "MIDDLE-SENTINEL-7f2a: the failure the log exists to show";

    fn oversized() -> String {
        format!(
            "verify: FAIL step=build kind=compile_error\n{}{BURIED}\n{}\nTAIL",
            "a".repeat(500_000),
            "b".repeat(500_000)
        )
    }

    fn ctx_with(home: &std::path::Path) -> ToolContext {
        ToolContext {
            spill: crate::spill::Spill::for_session(home, &vikram_contracts::SessionId::generate()),
            ..ToolContext::default()
        }
    }

    fn handle_in(preview: &str) -> String {
        let start = preview.find("id=\"").expect("the preview names a handle") + 4;
        preview[start..]
            .split('"')
            .next()
            .expect("the handle is closed")
            .to_owned()
    }

    #[test]
    fn a_carried_body_is_stored_whole_and_its_middle_reads_back() {
        let home = tempfile::tempdir().unwrap();
        let ctx = ctx_with(home.path());
        let original = oversized();

        let preview = carried(original.clone(), &ctx);

        assert!(
            !preview.contains(BURIED),
            "the middle is not carried inline: {}",
            preview.len()
        );
        assert_eq!(
            preview.lines().next(),
            Some("verify: FAIL step=build kind=compile_error"),
            "the first line, which other code reads, stays first: {preview}"
        );
        assert!(
            preview.contains("on disk, not lost"),
            "the preview says the middle survived on disk: {preview}"
        );
        let handle = handle_in(&preview);
        assert!(
            preview.contains(&format!("output.read(id=\"{handle}\"")),
            "the preview names the exact paging call: {preview}"
        );
        assert!(
            preview.len() <= MAX_TOOL_OUTPUT + 400,
            "a preview must not become a second copy: {} bytes",
            preview.len()
        );

        let at = original.find(BURIED).unwrap();
        let read = ctx.spill.read(&handle, at.saturating_sub(20), 200).unwrap();
        assert!(
            read.contains(BURIED),
            "the bytes the preview dropped are recoverable from the spool: {read}"
        );
        assert!(
            !read.contains("already cut"),
            "the stored copy is the original, so it is not flagged as cut: {read}"
        );
    }

    #[test]
    fn a_carried_body_without_a_spool_is_named_gone_not_pointed_at() {
        let ctx = ToolContext::default();
        assert!(!ctx.spill.enabled());

        let preview = carried(oversized(), &ctx);

        assert!(
            preview.contains(crate::spill::ELIDED_MARKER),
            "the cut still names what was dropped: {preview}"
        );
        assert!(
            preview.contains("gone, not recoverable"),
            "with nothing stored the marker must not promise a handle: {preview}"
        );
        assert!(
            !preview.contains("output.read(id="),
            "a preview that points at a spool it never wrote is a lie: {preview}"
        );
    }

    #[test]
    fn a_body_inside_the_budget_is_returned_untouched() {
        let home = tempfile::tempdir().unwrap();
        let ctx = ctx_with(home.path());
        let small = "a normal result".to_string();
        assert_eq!(carried(small.clone(), &ctx), small);
        assert_eq!(carried(small.clone(), &ToolContext::default()), small);
    }

    #[test]
    fn output_read_find_greps_a_spooled_log_with_context() {
        let home = tempfile::tempdir().unwrap();
        let ctx = ctx_with(home.path());
        let path = ctx.spill.store_path("log").expect("a store exists");
        std::fs::write(&path, "head\nbefore\nBUILD FAILED: boom\nafter\ntail\n").unwrap();

        let out = OutputRead
            .run(&json!({"id": "log", "find": "BUILD FAILED"}), &ctx)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("3: BUILD FAILED: boom"),
            "{}",
            out.content
        );
        assert!(out.content.contains("2- before"), "{}", out.content);
        assert!(out.content.contains("4- after"), "{}", out.content);

        let conflict = OutputRead
            .run(&json!({"id": "log", "find": "BUILD", "offset": 0}), &ctx)
            .unwrap();
        assert!(!conflict.ok, "{}", conflict.content);
        assert!(
            conflict.content.contains("mutually exclusive"),
            "{}",
            conflict.content
        );
    }

    #[test]
    fn output_list_names_the_session_spool_or_says_it_is_empty() {
        let home = tempfile::tempdir().unwrap();
        let ctx = ctx_with(home.path());
        let empty = OutputList.run(&json!({}), &ctx).unwrap();
        assert_eq!(empty.content, "no spooled output in this session");

        ctx.spill.write("call-1", "hello").unwrap();
        let listed = OutputList.run(&json!({}), &ctx).unwrap();
        assert!(listed.ok, "{}", listed.content);
        assert!(
            listed.content.contains("call-1: 5 bytes"),
            "{}",
            listed.content
        );
    }
}
