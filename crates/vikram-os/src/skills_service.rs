//! Unified skill service for the v2 OS path.
//!
//! Folds together the legacy `SkillLoader` discovery, the staged
//! `vikram-skills` catalog/loader (budgets, metadata, trust), plugin-served
//! skills, and a lightweight file watcher. Prompt injection uses a compact
//! add/change/remove diff per session instead of repeating the whole list.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use vikram_loop::{
    HookDecision, LoopError, LoopHook, Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput,
};
use vikram_memory::MemoryFabric;
use vikram_tools::{SkillLoader, SkillSummary, WasmPluginHost};

/// One skill visible to the model, from a file, a plugin, or an MCP server.
#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub globs: Vec<String>,
    pub activation: String,
    /// `workspace`, `configured`, `home`, `remote`, `plugin`, or `mcp`.
    pub source: String,
    pub dir: Option<PathBuf>,
    pub path: Option<PathBuf>,
    pub plugin_body: Option<String>,
    pub fingerprint: u64,
}

impl SkillEntry {
    fn fingerprint_of(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.name.hash(&mut hasher);
        self.description.hash(&mut hasher);
        self.activation.hash(&mut hasher);
        self.source.hash(&mut hasher);
        self.dir.hash(&mut hasher);
        self.fingerprint.hash(&mut hasher);
        hasher.finish()
    }
}

fn file_fingerprint(path: &Path) -> u64 {
    let meta = std::fs::metadata(path).ok();
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let len = meta.map(|m| m.len()).unwrap_or(0);
    mtime.wrapping_mul(31).wrapping_add(len)
}

/// Discovers file-backed skill summaries from the standard workspace/home roots plus
/// configured local sources and cached remote sources.
///
/// Precedence matches [`SkillService::discover`] for file-backed skills: workspace
/// roots first, then configured local sources in config order, then home skills, then
/// configured remote cache roots. Plugin-registered and staged-catalog skills stay in
/// `SkillService::discover` because callers of this helper (for example the
/// `skills.list` tool) only have a workspace and home path.
pub fn discover_skill_summaries(
    workspace_root: &Path,
    vikram_home: Option<&Path>,
) -> Vec<SkillSummary> {
    let configured = match vikram_runtime::config::Config::load_in_workspace(workspace_root) {
        Ok(config) => parse_configured_sources(&config.skills, workspace_root),
        Err(err) => {
            tracing::debug!(
                workspace = %workspace_root.display(),
                error = %err,
                "ignoring unreadable skill configuration"
            );
            Vec::new()
        }
    };
    let trust = match vikram_home {
        Some(home) => vikram_skills::TrustPolicy::load_in(&home.join("skills").join(".vikram")),
        None => vikram_skills::TrustPolicy::load(),
    };
    let cache_base = vikram_home
        .map(Path::to_path_buf)
        .unwrap_or_else(vikram_skills::paths::home)
        .join("cache")
        .join("skills");
    let mut roots: Vec<(PathBuf, bool)> = vec![
        (workspace_root.join("skills"), false),
        (workspace_root.join(".vikram").join("skills"), false),
    ];
    for source in &configured {
        if let ConfiguredSource::Local(path) = source {
            roots.push((path.clone(), false));
        }
    }
    if let Some(home) = vikram_home {
        roots.push((home.join("skills"), false));
    }
    for source in &configured {
        if let ConfiguredSource::Remote(base) = source {
            roots.push((cache_base.join(stable_hash_hex(base)), true));
        }
    }

    let mut by_name: HashMap<String, SkillSummary> = HashMap::new();
    for (root, remote) in roots {
        let found = if root.is_file() {
            if is_skill_markdown_file(&root) {
                SkillLoader::parse_frontmatter(&root)
                    .ok()
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            }
        } else if root.is_dir() {
            SkillLoader::discover(&root).unwrap_or_default()
        } else {
            Vec::new()
        };
        for summary in found {
            if !root_allows(&trust, remote, &summary.name, &summary.path) {
                continue;
            }
            by_name.entry(summary.name.clone()).or_insert(summary);
        }
    }
    let mut skills: Vec<SkillSummary> = by_name.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// The single active skill service.
pub struct SkillService {
    workspace_root: PathBuf,
    home: Option<PathBuf>,
    plugin_host: Arc<WasmPluginHost>,
    snapshot: Mutex<Vec<SkillEntry>>,
    injected: Mutex<HashMap<String, BTreeMap<String, u64>>>,
    generation: Mutex<u64>,
    /// Workspace-relative paths excluded from watcher change detection
    /// (`watcher.ignore` config, using OpenCode's path-prefix semantics).
    watcher_ignore: Vec<String>,
}

impl SkillService {
    pub fn new(
        workspace_root: PathBuf,
        home: Option<PathBuf>,
        plugin_host: Arc<WasmPluginHost>,
    ) -> Self {
        Self {
            workspace_root,
            home,
            plugin_host,
            snapshot: Mutex::new(Vec::new()),
            injected: Mutex::new(HashMap::new()),
            generation: Mutex::new(0),
            watcher_ignore: Vec::new(),
        }
    }

    /// Configures workspace-relative path prefixes ignored by the skill watcher.
    pub fn with_watcher_ignore(mut self, ignore: Vec<String>) -> Self {
        self.watcher_ignore = ignore
            .into_iter()
            .map(|entry| entry.trim().to_owned())
            .filter(|entry| !entry.is_empty())
            .collect();
        self
    }

    fn ignored_by_watcher(&self, path: &Path) -> bool {
        !path_is_watched(&self.workspace_root, path, &self.watcher_ignore)
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Scans all skill sources and returns the merged, deduplicated list.
    ///
    /// Precedence is deterministic: workspace roots, then configured local
    /// sources in config order, then home roots, then remote cache roots,
    /// then the staged catalog, then plugin skills fill gaps.
    pub fn discover(&self) -> Vec<SkillEntry> {
        let configured = self.configured_sources();
        self.discover_with_configured(&configured)
    }

    fn discover_with_configured(&self, configured: &[ConfiguredSource]) -> Vec<SkillEntry> {
        let mut by_name: BTreeMap<String, SkillEntry> = BTreeMap::new();
        let trust = self
            .home
            .as_deref()
            .map(|home| vikram_skills::TrustPolicy::load_in(&home.join("skills").join(".vikram")))
            .unwrap_or_else(vikram_skills::TrustPolicy::load);

        for root in self.file_roots(configured) {
            let found = if root.path.is_file() {
                if is_skill_markdown_file(&root.path) {
                    SkillLoader::parse_frontmatter(&root.path)
                        .ok()
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                }
            } else if root.path.is_dir() {
                SkillLoader::discover(&root.path).unwrap_or_default()
            } else {
                Vec::new()
            };
            for summary in found {
                if !root_allows(&trust, root.remote, &summary.name, &summary.path) {
                    continue;
                }
                let entry = SkillEntry {
                    fingerprint: file_fingerprint(&summary.path),
                    name: summary.name.clone(),
                    description: summary.description.clone(),
                    globs: summary.globs.clone(),
                    activation: summary.activation.clone(),
                    source: root.source.to_owned(),
                    dir: summary.path.parent().map(Path::to_path_buf),
                    path: Some(summary.path.clone()),
                    plugin_body: None,
                };
                by_name.entry(summary.name).or_insert(entry);
            }
        }

        // Staged catalog from `vikram-skills`: adds standard project/user roots
        // and richer metadata/trust filtering.
        let mut opts = vikram_skills::DiscoveryOptions {
            workspace: Some(self.workspace_root.clone()),
            include_builtin: false,
            include_compat: false,
            ..Default::default()
        };
        if let Some(home) = &self.home {
            opts.home = Some(home.clone());
        }
        let catalog = vikram_skills::Catalog::discover(&opts);
        for skill in catalog.list() {
            let name = skill.name.as_str().to_owned();
            if by_name.contains_key(&name) {
                continue;
            }
            if !skill.enabled || !skill.valid || skill.trust == vikram_skills::TrustLevel::Untrusted
            {
                continue;
            }
            let candidate = skill.dir.join("SKILL.md");
            let path = candidate.is_file().then_some(candidate);
            let entry = SkillEntry {
                fingerprint: path.as_deref().map(file_fingerprint).unwrap_or(0),
                name: name.clone(),
                description: skill.description.clone(),
                globs: Vec::new(),
                activation: "suggested".to_owned(),
                source: match skill.scope {
                    vikram_skills::Scope::Project => "workspace".to_owned(),
                    _ => "home".to_owned(),
                },
                dir: Some(skill.dir.clone()),
                path,
                plugin_body: None,
            };
            by_name.insert(name, entry);
        }

        // Plugin-registered skills.
        for (plugin_name, v2) in self.plugin_host.catalog().v2_registrations() {
            for skill in v2.skill_registrations() {
                let name = if skill.name.starts_with(&format!("{plugin_name}:")) {
                    skill.name.clone()
                } else {
                    format!("{plugin_name}:{}", skill.name)
                };
                let path = skill.path.as_ref().map(|p| {
                    let candidate = PathBuf::from(p);
                    if candidate.is_absolute() {
                        candidate
                    } else {
                        self.workspace_root.join(p)
                    }
                });
                by_name.entry(name.clone()).or_insert(SkillEntry {
                    fingerprint: path.as_deref().map(file_fingerprint).unwrap_or(0),
                    name,
                    description: skill.description.clone(),
                    globs: Vec::new(),
                    activation: "suggested".to_owned(),
                    source: "plugin".to_owned(),
                    dir: path
                        .as_ref()
                        .and_then(|p| p.parent().map(Path::to_path_buf)),
                    path,
                    plugin_body: None,
                });
            }
        }

        by_name.into_values().collect()
    }

    fn file_roots(&self, configured: &[ConfiguredSource]) -> Vec<FileRoot> {
        let mut roots = vec![
            FileRoot {
                source: "workspace",
                path: self.workspace_root.join("skills"),
                remote: false,
            },
            FileRoot {
                source: "workspace",
                path: self.workspace_root.join(".vikram").join("skills"),
                remote: false,
            },
        ];
        for source in configured {
            if let ConfiguredSource::Local(path) = source {
                roots.push(FileRoot {
                    source: "configured",
                    path: path.clone(),
                    remote: false,
                });
            }
        }
        if let Some(home) = &self.home {
            roots.push(FileRoot {
                source: "home",
                path: home.join("skills"),
                remote: false,
            });
        }
        for source in configured {
            if let ConfiguredSource::Remote(base) = source {
                roots.push(FileRoot {
                    source: "remote",
                    path: self.remote_source_root(base),
                    remote: true,
                });
            }
        }
        roots
    }

    fn configured_sources(&self) -> Vec<ConfiguredSource> {
        match vikram_runtime::config::Config::load_in_workspace(&self.workspace_root) {
            Ok(config) => parse_configured_sources(&config.skills, &self.workspace_root),
            Err(err) => {
                tracing::debug!(
                    workspace = %self.workspace_root.display(),
                    error = %err,
                    "ignoring unreadable skill configuration"
                );
                Vec::new()
            }
        }
    }

    fn cache_base_dir(&self) -> PathBuf {
        let home = self.home.clone().unwrap_or_else(vikram_skills::paths::home);
        home.join("cache").join("skills")
    }

    fn remote_source_root(&self, base: &str) -> PathBuf {
        self.cache_base_dir().join(stable_hash_hex(base))
    }

    /// Refreshes every configured remote skill source into its local cache.
    ///
    /// Failures are logged and never propagate: a missing network or bad index
    /// leaves any previously cached skills in place. `discover()` only scans the
    /// cache, so this is safe to run on a slow cadence off the watcher hot path.
    pub async fn refresh_remote_sources(&self) {
        let configured = self.configured_sources();
        self.refresh_remote_sources_for(&configured).await;
    }

    async fn refresh_remote_sources_for(&self, configured: &[ConfiguredSource]) {
        let mut client: Option<reqwest::Client> = None;
        for source in configured {
            let ConfiguredSource::Remote(base) = source else {
                continue;
            };
            if client.is_none() {
                match build_remote_client() {
                    Ok(built) => client = Some(built),
                    Err(err) => {
                        tracing::warn!(error = %err, "cannot create HTTP client for skill sources");
                        return;
                    }
                }
            }
            let Some(client) = client.as_ref() else {
                continue;
            };
            if let Err(err) = self.pull_remote_source(client, base).await {
                tracing::warn!(
                    source = %base,
                    error = %err,
                    "failed to refresh remote skill source"
                );
            }
        }
    }

    /// Rescans, updates the cached snapshot, and returns it. Bumps the
    /// generation counter when the set changed.
    pub fn refresh(&self) -> Vec<SkillEntry> {
        let entries = self.discover();
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let fingerprints: Vec<(String, u64)> = entries
            .iter()
            .map(|e| (e.name.clone(), e.fingerprint_of()))
            .collect();
        let previous: Vec<(String, u64)> = snapshot
            .iter()
            .map(|e| (e.name.clone(), e.fingerprint_of()))
            .collect();
        if fingerprints != previous {
            *snapshot = entries.clone();
            let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
            *generation += 1;
        }
        snapshot.clone()
    }

    pub fn cached(&self) -> Vec<SkillEntry> {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Spawns a background watcher that rescans local skill files every 750ms
    /// and refreshes configured remote sources on a separate 60s cadence, so
    /// network I/O never blocks local discovery.
    pub fn spawn_watcher(self: &Arc<Self>, cancel: CancellationToken) {
        let service = Arc::clone(self);
        let local_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut last: Vec<(String, u64)> = Vec::new();
            loop {
                let entries = service.discover();
                let current: Vec<(String, u64)> = entries
                    .iter()
                    .filter(|entry| {
                        entry
                            .path
                            .as_deref()
                            .is_none_or(|path| !service.ignored_by_watcher(path))
                    })
                    .map(|e| (e.name.clone(), e.fingerprint_of()))
                    .collect();
                if current != last {
                    last = current;
                    service.refresh();
                }
                tokio::select! {
                    _ = local_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(750)) => {}
                }
            }
        });

        let remote_service = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                remote_service.refresh_remote_sources().await;
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(REMOTE_REFRESH_INTERVAL) => {}
                }
            }
        });
    }

    /// Builds the prompt note for one session: first call sends the compact
    /// available-skills list; later calls send only add/change/remove diffs.
    pub fn prompt_note_for_session(
        &self,
        session_id: &str,
        entries: &[SkillEntry],
    ) -> Option<String> {
        let current: BTreeMap<String, u64> = entries
            .iter()
            .map(|e| (e.name.clone(), e.fingerprint_of()))
            .collect();
        let mut injected = self.injected.lock().unwrap_or_else(|e| e.into_inner());
        let previous = injected.get(session_id).cloned();
        let note = match previous {
            None => {
                if entries.is_empty() {
                    None
                } else {
                    let mut lines = vec![
                        "Available skills (call `skill` with `id` to load instructions):"
                            .to_owned(),
                    ];
                    for entry in entries {
                        if entry.description.is_empty() {
                            lines.push(format!("- {}", entry.name));
                        } else {
                            lines.push(format!("- {}: {}", entry.name, entry.description));
                        }
                    }
                    let mut text = lines.join("\n");
                    if text.chars().count() > 1400 {
                        text = text.chars().take(1400).collect();
                    }
                    Some(text)
                }
            }
            Some(previous) => {
                let mut added = Vec::new();
                let mut changed = Vec::new();
                let mut removed = Vec::new();
                for (name, fp) in &current {
                    match previous.get(name) {
                        None => added.push(name.clone()),
                        Some(old) if old != fp => changed.push(name.clone()),
                        _ => {}
                    }
                }
                for name in previous.keys() {
                    if !current.contains_key(name) {
                        removed.push(name.clone());
                    }
                }
                if added.is_empty() && changed.is_empty() && removed.is_empty() {
                    None
                } else {
                    let mut lines = vec!["Skill catalog changed:".to_owned()];
                    if !added.is_empty() {
                        lines.push(format!("+ added: {}", added.join(", ")));
                    }
                    if !changed.is_empty() {
                        lines.push(format!("~ changed: {}", changed.join(", ")));
                    }
                    if !removed.is_empty() {
                        lines.push(format!("- removed: {}", removed.join(", ")));
                    }
                    Some(lines.join("\n"))
                }
            }
        };
        injected.insert(session_id.to_owned(), current);
        note
    }

    /// Loads one skill's content and resource list. Returns `(content, files)`.
    pub fn load(&self, name: &str) -> Result<(String, Vec<String>, SkillEntry), String> {
        let entries = self.refresh();
        let entry = entries
            .into_iter()
            .find(|e| e.name == name)
            .ok_or_else(|| format!("unknown skill `{name}`"))?;
        let budget = vikram_skills::Budget::default();
        let content = if let Some(body) = &entry.plugin_body {
            body.clone()
        } else if let Some(path) = &entry.path {
            let summary = vikram_tools::SkillSummary {
                name: entry.name.clone(),
                description: entry.description.clone(),
                globs: entry.globs.clone(),
                path: path.clone(),
                activation: entry.activation.clone(),
            };
            let doc = SkillLoader::load_body(&summary)
                .map_err(|e| format!("failed loading skill: {e}"))?;
            let mut text = doc.body;
            if text.len() > budget.instruction_bytes {
                text.truncate(budget.instruction_bytes);
                text.push_str("\n... [truncated by skill instruction budget]");
            }
            text
        } else {
            entry.description.clone()
        };
        let files = entry
            .dir
            .as_ref()
            .map(|dir| list_skill_files(dir))
            .unwrap_or_default();
        Ok((content, files, entry))
    }

    /// Reads a resource addressed by `skill://<id>/<file>` or by `id` + `file`.
    pub fn read_resource(&self, id: &str, file: &str) -> Result<String, String> {
        let entries = self.refresh();
        let entry = entries
            .into_iter()
            .find(|e| e.name == id)
            .ok_or_else(|| format!("unknown skill `{id}`"))?;
        if file.trim().is_empty() {
            return Err("resource file must not be empty".to_owned());
        }
        if Path::new(file).is_absolute()
            || Path::new(file)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("unsafe skill resource path `{file}`"));
        }
        let Some(dir) = &entry.dir else {
            return Err(format!("skill `{id}` has no readable files"));
        };
        let root = std::fs::canonicalize(dir).map_err(|e| format!("skill path error: {e}"))?;
        let target = std::fs::canonicalize(root.join(file))
            .map_err(|e| format!("skill resource `{file}` not found: {e}"))?;
        if !target.starts_with(&root) {
            return Err(format!(
                "skill resource `{file}` escapes the skill directory"
            ));
        }
        let meta = std::fs::metadata(&target).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err(format!("skill resource `{file}` is not a file"));
        }
        if meta.len() as usize > 256 * 1024 {
            return Err(format!("skill resource `{file}` is too large"));
        }
        std::fs::read_to_string(&target).map_err(|e| e.to_string())
    }
}

const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const REMOTE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const CACHE_VERSION_FILE: &str = ".vikram-version";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfiguredSource {
    Local(PathBuf),
    Remote(String),
}

#[derive(Clone, Debug)]
struct FileRoot {
    source: &'static str,
    path: PathBuf,
    remote: bool,
}

#[derive(Debug, Deserialize)]
struct RemoteIndex {
    skills: Vec<RemoteIndexSkill>,
}

#[derive(Debug, Deserialize)]
struct RemoteIndexSkill {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Debug)]
struct RemoteFile {
    file: String,
    url: Url,
}

/// Returns false when `path` lies inside the workspace and matches one of the
/// configured `watcher.ignore` path prefixes (OpenCode resolves each entry
/// relative to the watched project root and skips that subtree).
fn path_is_watched(workspace_root: &Path, path: &Path, ignore: &[String]) -> bool {
    if ignore.is_empty() {
        return true;
    }
    let relative = path.strip_prefix(workspace_root).ok();
    for raw in ignore {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if Path::new(trimmed).is_absolute() {
            if path.starts_with(trimmed) {
                return false;
            }
            continue;
        }
        let Some(relative) = relative else {
            continue;
        };
        let normalized = trimmed
            .trim_start_matches("./")
            .trim_end_matches('/')
            .replace('\\', "/");
        let relative = relative.to_string_lossy().replace('\\', "/");
        if relative == normalized || relative.starts_with(&format!("{normalized}/")) {
            return false;
        }
    }
    true
}

fn parse_configured_sources(entries: &[String], workspace_root: &Path) -> Vec<ConfiguredSource> {
    let mut out = Vec::new();
    for raw in entries {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if let Ok(url) = Url::parse(entry)
            && matches!(url.scheme(), "http" | "https")
        {
            if let Some(base) = normalize_remote_base(&url) {
                out.push(ConfiguredSource::Remote(base));
            }
            continue;
        }
        if let Some(path) = resolve_configured_local_path(entry, workspace_root) {
            out.push(ConfiguredSource::Local(path));
        }
    }
    out
}

fn normalize_remote_base(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let mut base = url.clone();
    base.set_query(None);
    base.set_fragment(None);
    let path = base.path().to_owned();
    if !path.ends_with('/') {
        base.set_path(&format!("{path}/"));
    }
    Some(base.to_string())
}

fn resolve_configured_local_path(entry: &str, workspace_root: &Path) -> Option<PathBuf> {
    if entry == "~" || entry.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))?;
        let home = PathBuf::from(home);
        return Some(match entry.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => home,
        });
    }
    let path = PathBuf::from(entry);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(workspace_root.join(path))
    }
}

fn is_skill_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

fn root_allows(policy: &vikram_skills::TrustPolicy, remote: bool, name: &str, path: &Path) -> bool {
    if is_denied_by_trust(policy, name, path) {
        return false;
    }
    if remote {
        let dir = path.parent().unwrap_or(path);
        if policy.level_for(
            vikram_skills::Scope::External,
            vikram_skills::Compat::Native,
            dir,
        ) == vikram_skills::TrustLevel::Untrusted
        {
            return false;
        }
    }
    true
}

fn stable_hash_hex(value: &str) -> String {
    fn fnv1a(bytes: &[u8], seed: u64) -> u64 {
        let mut hash = seed;
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
    format!(
        "{:016x}{:016x}",
        fnv1a(value.as_bytes(), 0xcbf2_9ce4_8422_2325),
        fnv1a(value.as_bytes(), 0x8422_2325_cbf2_9ce4)
    )
}

fn next_temp_token() -> String {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{millis}-{}-{n}", std::process::id())
}

fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

fn is_safe_relative_path(value: &str) -> bool {
    if value.is_empty()
        || value.contains('\\')
        || value.contains('\0')
        || value.contains('?')
        || value.contains('#')
    {
        return false;
    }
    if value.starts_with('/') || Url::parse(value).is_ok() {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    value
        .split('/')
        .all(|segment| percent_decode(segment).is_some_and(|decoded| is_safe_segment(&decoded)))
}

fn percent_decode(input: &str) -> Option<String> {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).and_then(|b| hex_value(*b))?;
            let lo = bytes.get(i + 2).and_then(|b| hex_value(*b))?;
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn encode_url_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn plan_remote_files(base: &Url, root: &Path, skill: &RemoteIndexSkill) -> Option<Vec<RemoteFile>> {
    let skill_base = base
        .join(&format!("{}/", encode_url_segment(&skill.name)))
        .ok()?;
    if skill_base.origin() != base.origin() {
        return None;
    }
    let mut files = Vec::with_capacity(skill.files.len());
    for file in &skill.files {
        if !is_safe_relative_path(file) {
            return None;
        }
        let url = skill_base.join(file).ok()?;
        if url.origin() != base.origin() || !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let destination = vikram_skills::paths::resolve_within(root, file).ok()?;
        if destination == root || !destination.starts_with(root) {
            return None;
        }
        files.push(RemoteFile {
            file: file.clone(),
            url,
        });
    }
    Some(files)
}

fn build_remote_client() -> std::result::Result<reqwest::Client, String> {
    // reqwest is built with `rustls-no-provider` in this workspace; match the
    // other HTTP clients (attach.rs, mcp_client.rs) and install ring first.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .timeout(REMOTE_REQUEST_TIMEOUT)
        .connect_timeout(REMOTE_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            let same_origin = attempt
                .previous()
                .first()
                .is_some_and(|first| first.origin() == attempt.url().origin());
            if same_origin {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|err| err.to_string())
}

async fn fetch_remote_bytes(
    client: &reqwest::Client,
    url: &Url,
) -> std::result::Result<Vec<u8>, String> {
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|err| format!("request failed: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    if let Some(length) = response.content_length()
        && length > REMOTE_MAX_BODY_BYTES as u64
    {
        return Err(format!(
            "response is {length} bytes, over the {REMOTE_MAX_BODY_BYTES} byte cap"
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("failed reading response body: {err}"))?
    {
        if body.len().saturating_add(chunk.len()) > REMOTE_MAX_BODY_BYTES {
            return Err(format!(
                "response exceeds the {REMOTE_MAX_BODY_BYTES} byte cap"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl SkillService {
    async fn pull_remote_source(
        &self,
        client: &reqwest::Client,
        base_str: &str,
    ) -> std::result::Result<(), String> {
        let base = Url::parse(base_str)
            .map_err(|err| format!("invalid remote skill source URL: {err}"))?;
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            return Err("remote skill sources must be http(s) URLs".to_owned());
        }
        let index_url = base
            .join("index.json")
            .map_err(|err| format!("cannot resolve index.json: {err}"))?;
        let bytes = fetch_remote_bytes(client, &index_url).await?;
        let index: RemoteIndex =
            serde_json::from_slice(&bytes).map_err(|err| format!("invalid skill index: {err}"))?;

        let cache_base = self.cache_base_dir();
        let source_root = self.remote_source_root(base_str);
        fs::create_dir_all(&source_root)
            .map_err(|err| format!("cannot create skill cache {}: {err}", source_root.display()))?;
        let mut valid_names = std::collections::BTreeSet::new();

        for skill in index.skills {
            if !is_safe_segment(&skill.name) {
                tracing::warn!(skill = %skill.name, "ignoring remote skill with unsafe name");
                continue;
            }
            let has_entry_file = skill
                .files
                .iter()
                .any(|file| file == "SKILL.md" || file == &format!("{}.md", skill.name));
            if !has_entry_file {
                tracing::warn!(
                    skill = %skill.name,
                    "ignoring remote skill without SKILL.md or <name>.md"
                );
                continue;
            }
            let root = source_root.join(&skill.name);
            if root == source_root || !root.starts_with(&source_root) {
                continue;
            }
            let Some(files) = plan_remote_files(&base, &root, &skill) else {
                tracing::warn!(
                    skill = %skill.name,
                    "ignoring remote skill with unsafe file paths"
                );
                continue;
            };
            valid_names.insert(skill.name.clone());
            if let Err(err) = self
                .sync_remote_skill(client, &cache_base, &source_root, &root, &skill, &files)
                .await
            {
                tracing::warn!(
                    skill = %skill.name,
                    source = %base_str,
                    error = %err,
                    "failed to cache remote skill"
                );
            }
        }

        cleanup_stale_cached_skills(&source_root, &valid_names);
        Ok(())
    }

    async fn sync_remote_skill(
        &self,
        client: &reqwest::Client,
        cache_base: &Path,
        source_root: &Path,
        root: &Path,
        skill: &RemoteIndexSkill,
        files: &[RemoteFile],
    ) -> std::result::Result<(), String> {
        let expected_version = skill.version.as_deref();
        let version_path = root.join(CACHE_VERSION_FILE);
        let cached_entry_file =
            root.join("SKILL.md").is_file() || root.join(format!("{}.md", skill.name)).is_file();
        if expected_version.is_some_and(|version| {
            fs::read_to_string(&version_path)
                .map(|current| current == version)
                .unwrap_or(false)
        }) && cached_entry_file
        {
            return Ok(());
        }

        let token = next_temp_token();
        let staging = cache_base.join(format!(".vikram-skill-tmp-{token}"));
        let backup = cache_base.join(format!(".vikram-skill-old-{token}"));
        let result = async {
            let _ = fs::remove_dir_all(&staging);
            fs::create_dir_all(&staging).map_err(|err| {
                format!(
                    "cannot create staging directory {}: {err}",
                    staging.display()
                )
            })?;
            for file in files {
                let destination = vikram_skills::paths::resolve_within(&staging, &file.file)
                    .map_err(|err| format!("unsafe staged path `{}`: {err}", file.file))?;
                let bytes = fetch_remote_bytes(client, &file.url).await?;
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
                }
                fs::write(&destination, &bytes)
                    .map_err(|err| format!("cannot write {}: {err}", destination.display()))?;
            }
            let staged_entry = staging.join("SKILL.md").is_file()
                || staging.join(format!("{}.md", skill.name)).is_file();
            if !staged_entry {
                return Err("downloaded skill has no SKILL.md or <name>.md".to_owned());
            }
            if let Some(version) = expected_version {
                fs::write(staging.join(CACHE_VERSION_FILE), version)
                    .map_err(|err| format!("cannot write version file: {err}"))?;
            }
            if root.is_dir() && staged_matches_existing(&staging, root, files) {
                if let Some(version) = expected_version {
                    write_version_file(&version_path, version)?;
                }
                return Ok(());
            }
            fs::create_dir_all(source_root).map_err(|err| {
                format!(
                    "cannot create skill cache root {}: {err}",
                    source_root.display()
                )
            })?;
            install_staged_skill(&staging, root, &backup)
        }
        .await;
        let _ = fs::remove_dir_all(&staging);
        result
    }
}

fn write_version_file(path: &Path, version: &str) -> std::result::Result<(), String> {
    let tmp = path.with_file_name(format!(".{CACHE_VERSION_FILE}.tmp-{}", next_temp_token()));
    fs::write(&tmp, version).map_err(|err| format!("cannot write version file: {err}"))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot replace version file: {err}"));
    }
    Ok(())
}

fn visible_file_count(dir: &Path) -> usize {
    fn walk(current: &Path, depth: usize) -> usize {
        if depth > 8 {
            return 0;
        }
        let Ok(entries) = fs::read_dir(current) else {
            return 0;
        };
        let mut count = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                count += walk(&path, depth + 1);
            } else if path.is_file() {
                count += 1;
            }
        }
        count
    }
    walk(dir, 0)
}

fn staged_matches_existing(staging: &Path, root: &Path, files: &[RemoteFile]) -> bool {
    if visible_file_count(staging) != visible_file_count(root) {
        return false;
    }
    files.iter().all(|file| {
        let staged = vikram_skills::paths::resolve_within(staging, &file.file).ok();
        let existing = vikram_skills::paths::resolve_within(root, &file.file).ok();
        match (
            staged.and_then(|p| fs::read(p).ok()),
            existing.and_then(|p| fs::read(p).ok()),
        ) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        }
    })
}

fn install_staged_skill(
    staging: &Path,
    root: &Path,
    backup: &Path,
) -> std::result::Result<(), String> {
    let had_old = root.exists();
    if had_old {
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
        fs::rename(root, backup)
            .map_err(|err| format!("cannot move existing skill {} aside: {err}", root.display()))?;
    } else if let Some(parent) = root.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    match fs::rename(staging, root) {
        Ok(()) => {
            if had_old {
                let _ = remove_path(backup);
            }
            Ok(())
        }
        Err(err) => {
            if had_old {
                let _ = fs::rename(backup, root);
            }
            Err(format!("cannot install skill {}: {err}", root.display()))
        }
    }
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn cleanup_stale_cached_skills(
    source_root: &Path,
    valid_names: &std::collections::BTreeSet<String>,
) {
    let Ok(entries) = fs::read_dir(source_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || valid_names.contains(name_str.as_ref()) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn is_denied_by_trust(policy: &vikram_skills::TrustPolicy, name: &str, path: &Path) -> bool {
    if policy.deny.iter().any(|deny| deny == name) {
        return true;
    }
    let path_str = path.to_string_lossy();
    policy
        .deny
        .iter()
        .any(|deny| !deny.is_empty() && path_str.contains(deny.as_str()))
}

fn list_skill_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(root: &Path, current: &Path, depth: usize, out: &mut Vec<String>) {
        if depth > 3 || out.len() >= 64 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, depth + 1, out);
            } else if path.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel != "SKILL.md" {
                    out.push(rel);
                }
            }
        }
    }
    walk(dir, dir, 0, &mut out);
    out.sort();
    out
}

/// Parses `skill://<id>/<file>` URIs.
pub fn parse_skill_uri(uri: &str) -> Option<(String, Option<String>)> {
    let rest = uri.strip_prefix("skill://")?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        Some((id, file)) => {
            let id = id.trim();
            if id.is_empty() {
                None
            } else {
                Some((id.to_owned(), Some(file.to_owned())))
            }
        }
        None => Some((rest.trim().to_owned(), None)),
    }
}

/// The unified `skill` tool (`skills.list` / `skills.read` remain aliases).
#[derive(Clone)]
pub struct SkillTool {
    pub service: Arc<SkillService>,
    pub memory: Option<MemoryFabric>,
}

impl SkillTool {
    fn resolve_id(input: &Value) -> Result<(String, Option<String>), ToolError> {
        if let Some(uri) = input.get("uri").and_then(Value::as_str) {
            let (id, file) = parse_skill_uri(uri)
                .ok_or_else(|| ToolError::InvalidArguments(format!("invalid skill URI `{uri}`")))?;
            let file = input
                .get("file")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(file);
            return Ok((id, file));
        }
        let id = input
            .get("id")
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments(
                    "missing string field `id` (or `uri` like skill://id/file)".to_owned(),
                )
            })?;
        Ok((
            id.to_owned(),
            input.get("file").and_then(Value::as_str).map(str::to_owned),
        ))
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> &str {
        "Load a discovered skill by `id`, or read one of its resources with `uri: skill://id/file`. Use when a skill's description matches the task; list skills with `skills.list` when you need ids."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Skill id" },
                "name": { "type": "string", "description": "Alias for `id`" },
                "file": { "type": "string", "description": "Resource file relative to the skill directory" },
                "uri": { "type": "string", "description": "skill://<id>[/<file>] reference" }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (id, file) = Self::resolve_id(&input)?;
        if let Some(memory) = &self.memory {
            match memory.is_skill_quarantined(&id).await {
                Ok(true) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "skill `{id}` is quarantined due to repeated failures and cannot be loaded"
                    )));
                }
                Ok(false) => {}
                Err(err) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed checking quarantine for skill `{id}`: {err}"
                    )));
                }
            }
        }
        if let Some(file) = file {
            let content = self
                .service
                .read_resource(&id, &file)
                .map_err(ToolError::ExecutionFailed)?;
            let body = serde_json::to_string_pretty(&json!({
                "id": id,
                "file": file,
                "content": content,
            }))
            .unwrap_or_default();
            return Ok(ToolOutput::ok(body));
        }
        let (content, files, entry) = self.service.load(&id).map_err(|err| {
            if err.starts_with("unknown skill") {
                ToolError::NotFound(err)
            } else {
                ToolError::ExecutionFailed(err)
            }
        })?;
        let body = serde_json::to_string_pretty(&json!({
            "id": entry.name,
            "description": entry.description,
            "source": entry.source,
            "content": content,
            "files": files,
        }))
        .unwrap_or_default();
        Ok(ToolOutput::ok(body))
    }
}

/// Injects the available-skills list once per session, then only diffs.
pub struct SkillsDiffHook {
    pub service: Arc<SkillService>,
}

#[async_trait]
impl LoopHook for SkillsDiffHook {
    async fn on_pre_request(
        &self,
        session_id: &str,
        _step_num: u32,
        _request: &mut vikram_loop::CompletionRequest,
    ) -> Result<HookDecision, LoopError> {
        let entries = self.service.refresh();
        match self.service.prompt_note_for_session(session_id, &entries) {
            Some(note) => Ok(HookDecision::ModifyText(note)),
            None => Ok(HookDecision::Continue),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_service() -> (tempfile::TempDir, Arc<SkillService>) {
        let dir = tempfile::TempDir::new().unwrap();
        let host = Arc::new(WasmPluginHost::new());
        let service = Arc::new(SkillService::new(dir.path().to_path_buf(), None, host));
        (dir, service)
    }

    fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
        let dir = root.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
    }

    #[test]
    fn prompt_diff_emits_full_list_then_only_changes() {
        let (_dir, service) = temp_service();
        let ws = service.workspace_root().to_path_buf();
        write_skill(&ws, "alpha", "Alpha skill", "ALPHA BODY");
        let entries = service.refresh();
        let first = service.prompt_note_for_session("s1", &entries).unwrap();
        assert!(first.contains("alpha: Alpha skill"));
        assert!(service.prompt_note_for_session("s1", &entries).is_none());

        write_skill(&ws, "beta", "Beta skill", "BETA BODY");
        std::fs::remove_dir_all(ws.join("skills").join("alpha")).unwrap();
        let entries = service.refresh();
        let diff = service.prompt_note_for_session("s1", &entries).unwrap();
        assert!(diff.contains("+ added: beta"), "{diff}");
        assert!(diff.contains("- removed: alpha"), "{diff}");
        assert!(!diff.contains("ALPHA BODY"));
    }

    #[test]
    fn skill_uri_resource_addressing_is_path_safe() {
        let (_dir, service) = temp_service();
        let ws = service.workspace_root().to_path_buf();
        write_skill(&ws, "alpha", "Alpha", "BODY");
        std::fs::create_dir_all(ws.join("skills").join("alpha").join("references")).unwrap();
        std::fs::write(
            ws.join("skills")
                .join("alpha")
                .join("references")
                .join("notes.md"),
            "NOTES",
        )
        .unwrap();
        assert_eq!(
            parse_skill_uri("skill://alpha/references/notes.md"),
            Some(("alpha".into(), Some("references/notes.md".into())))
        );
        let text = service
            .read_resource("alpha", "references/notes.md")
            .unwrap();
        assert_eq!(text, "NOTES");
        assert!(service.read_resource("alpha", "../other/SKILL.md").is_err());
        assert!(service.read_resource("alpha", "/etc/passwd").is_err());
    }

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    fn write_skill_at(skill_dir: &Path, name: &str, description: &str, body: &str) {
        std::fs::create_dir_all(skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
    }

    struct TestServer {
        base: String,
        responses: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start(initial: BTreeMap<String, Vec<u8>>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let responses = Arc::new(Mutex::new(initial));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_responses = Arc::clone(&responses);
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let request = String::from_utf8_lossy(&buf[..n]);
                            let path = request
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let response = thread_responses.lock().unwrap().get(path).cloned();
                            let (status, body) = match response {
                                Some(body) => ("200 OK", body),
                                None => ("404 Not Found", b"not found".to_vec()),
                            };
                            let head = format!(
                                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base: format!("http://{addr}"),
                responses,
                stop,
                handle: Some(handle),
            }
        }

        fn set(&self, path: &str, body: impl Into<Vec<u8>>) {
            self.responses
                .lock()
                .unwrap()
                .insert(path.to_owned(), body.into());
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn configured_source_parsing_resolves_relative_tilde_absolute_and_urls() {
        let ws = Path::new("/tmp/workspace/project");
        let sources = parse_configured_sources(
            &[
                "  extra-skills  ".to_owned(),
                "/opt/shared/skills".to_owned(),
                "https://example.com/index".to_owned(),
                "http://localhost:8080/skills/".to_owned(),
                "ftp://example.com/not-http".to_owned(),
                "~/my-skills".to_owned(),
                String::new(),
            ],
            ws,
        );
        assert!(sources.contains(&ConfiguredSource::Local(ws.join("extra-skills"))));
        assert!(sources.contains(&ConfiguredSource::Local(PathBuf::from(
            "/opt/shared/skills"
        ))));
        assert!(sources.contains(&ConfiguredSource::Remote(
            "https://example.com/index/".to_owned()
        )));
        assert!(sources.contains(&ConfiguredSource::Remote(
            "http://localhost:8080/skills/".to_owned()
        )));
        // Non-http URL-looking entries are treated as paths, never as remote sources.
        assert!(!sources.iter().any(
            |source| matches!(source, ConfiguredSource::Remote(base) if base.starts_with("ftp:"))
        ));
        if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            assert!(sources.contains(&ConfiguredSource::Local(
                PathBuf::from(home).join("my-skills")
            )));
        }
    }

    #[test]
    fn safe_path_validation_rejects_traversal_absolute_and_encoded_escapes() {
        for good in [
            "SKILL.md",
            "alpha.md",
            "references/api.md",
            "references/file%20name.md",
            "a/b/c.txt",
        ] {
            assert!(is_safe_relative_path(good), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../escape.md",
            "a/../../escape.md",
            "a//b.md",
            "a/./b.md",
            "a\\b.md",
            "https://evil.example/x.md",
            "a/b.md?x=1",
            "a/b.md#frag",
            "C:/windows/x.md",
            "a/%2e%2e/b.md",
            "a/%2Fb.md",
            "a/%00b.md",
            "%ZZ",
            "dir/",
        ] {
            assert!(!is_safe_relative_path(bad), "{bad}");
        }
        for bad_name in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(!is_safe_segment(bad_name), "{bad_name:?}");
        }
        assert!(is_safe_segment("alpha-skill"));
    }

    #[test]
    fn configured_local_sources_merge_with_documented_precedence_and_individual_files() {
        let root = tempfile::TempDir::new().unwrap();
        let workspace = root.path().join("ws");
        let home = root.path().join("home");
        let configured_dir = root.path().join("configured");
        write_skill_at(
            &workspace.join("skills/alpha"),
            "alpha",
            "workspace alpha",
            "ws",
        );
        write_skill_at(
            &configured_dir.join("alpha"),
            "alpha",
            "configured alpha",
            "cfg",
        );
        write_skill_at(
            &configured_dir.join("beta"),
            "beta",
            "configured beta",
            "cfg",
        );
        write_skill_at(&home.join("skills/beta"), "beta", "home beta", "home");
        write_skill_at(&home.join("skills/gamma"), "gamma", "home gamma", "home");
        write_skill_at(&home.join("skills/delta"), "delta", "home delta", "home");

        let remote_base = "https://skills.example/index/".to_owned();
        let host = Arc::new(WasmPluginHost::new());
        let service = Arc::new(SkillService::new(
            workspace.clone(),
            Some(home.clone()),
            host,
        ));
        let remote_root = service.remote_source_root(&remote_base);
        write_skill_at(
            &remote_root.join("gamma"),
            "gamma",
            "remote gamma",
            "remote",
        );
        write_skill_at(
            &remote_root.join("delta"),
            "delta",
            "remote delta",
            "remote",
        );
        write_skill_at(
            &remote_root.join("epsilon"),
            "epsilon",
            "remote epsilon",
            "remote",
        );

        let single_file = root.path().join("single-omega.md");
        std::fs::write(
            &single_file,
            "---\nname: omega\ndescription: single file omega\n---\nBODY",
        )
        .unwrap();

        let configured = vec![
            ConfiguredSource::Local(configured_dir),
            ConfiguredSource::Local(single_file),
            ConfiguredSource::Remote(remote_base),
        ];
        let entries = service.discover_with_configured(&configured);
        let by_name: BTreeMap<&str, &SkillEntry> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry))
            .collect();

        assert_eq!(by_name["alpha"].source, "workspace");
        assert_eq!(by_name["beta"].source, "configured");
        assert_eq!(by_name["gamma"].source, "home");
        assert_eq!(by_name["delta"].source, "home");
        assert_eq!(by_name["epsilon"].source, "remote");
        assert_eq!(by_name["omega"].source, "configured");
        assert_eq!(by_name.len(), 6, "{:?}", by_name.keys().collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn remote_source_caches_index_skills_with_versioning_and_safe_paths() {
        let root = tempfile::TempDir::new().unwrap();
        let workspace = root.path().join("ws");
        let home = root.path().join("home");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut responses = BTreeMap::new();
        responses.insert(
            "/index.json".to_owned(),
            serde_json::json!({
                "skills": [
                    {"name": "alpha", "version": "1", "files": ["SKILL.md", "references/note.md"]},
                    {"name": "../escape", "files": ["SKILL.md"]},
                    {"name": "no-entry", "files": ["readme.txt"]},
                    {"name": "bad-file", "files": ["SKILL.md", "../evil.md"]}
                ]
            })
            .to_string()
            .into_bytes(),
        );
        responses.insert(
            "/alpha/SKILL.md".to_owned(),
            b"---\nname: alpha\ndescription: v1\n---\nv1 body".to_vec(),
        );
        responses.insert("/alpha/references/note.md".to_owned(), b"note v1".to_vec());
        let server = TestServer::start(responses);
        let base = server.base.clone();
        let host = Arc::new(WasmPluginHost::new());
        let service = Arc::new(SkillService::new(
            workspace.clone(),
            Some(home.clone()),
            host,
        ));
        let configured = parse_configured_sources(&[base.clone()], &workspace);
        service.refresh_remote_sources_for(&configured).await;

        let entries = service.discover_with_configured(&configured);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["alpha"]);
        assert_eq!(entries[0].source, "remote");

        let normalized = match &configured[0] {
            ConfiguredSource::Remote(base) => base.clone(),
            other => panic!("expected remote source, got {other:?}"),
        };
        let skill_root = service.remote_source_root(&normalized).join("alpha");
        assert!(
            std::fs::read_to_string(skill_root.join("SKILL.md"))
                .unwrap()
                .contains("v1 body")
        );
        assert_eq!(
            std::fs::read_to_string(skill_root.join(".vikram-version")).unwrap(),
            "1"
        );
        assert_eq!(
            std::fs::read_to_string(skill_root.join("references/note.md")).unwrap(),
            "note v1"
        );
        assert!(
            !service
                .remote_source_root(&normalized)
                .join("../escape")
                .exists()
        );
        assert!(
            !service
                .remote_source_root(&normalized)
                .join("no-entry")
                .exists()
        );
        assert!(
            !service
                .remote_source_root(&normalized)
                .join("bad-file")
                .exists()
        );

        // A bumped version replaces the cached skill content atomically.
        server.set(
            "/index.json",
            serde_json::json!({
                "skills": [
                    {"name": "alpha", "version": "2", "files": ["SKILL.md", "references/note.md"]}
                ]
            })
            .to_string(),
        );
        server.set(
            "/alpha/SKILL.md",
            b"---\nname: alpha\ndescription: v2\n---\nv2 body".to_vec(),
        );
        server.set("/alpha/references/note.md", b"note v2".to_vec());
        let client = build_remote_client().unwrap();
        service
            .pull_remote_source(&client, &normalized)
            .await
            .unwrap();
        assert!(
            std::fs::read_to_string(skill_root.join("SKILL.md"))
                .unwrap()
                .contains("v2 body")
        );
        assert_eq!(
            std::fs::read_to_string(skill_root.join(".vikram-version")).unwrap(),
            "2"
        );

        // A failed index refresh is non-fatal and leaves the cached skill available.
        server.set("/index.json", b"{not json".to_vec());
        assert!(
            service
                .pull_remote_source(&client, &normalized)
                .await
                .is_err()
        );
        let entries = service.discover_with_configured(&configured);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].path.as_ref().unwrap().is_file());

        // Trust-policy deny entries still exclude remote cached skills.
        let trust_dir = home.join("skills").join(".vikram");
        std::fs::create_dir_all(&trust_dir).unwrap();
        std::fs::write(trust_dir.join("trust.json"), r#"{"deny":["alpha"]}"#).unwrap();
        let entries = service.discover_with_configured(&configured);
        assert!(entries.is_empty());
    }

    #[test]
    fn watcher_ignore_paths_skip_matching_workspace_prefixes() {
        let workspace = Path::new("/workspace");
        assert!(path_is_watched(
            workspace,
            Path::new("/workspace/skills/alpha/SKILL.md"),
            &[]
        ));
        assert!(path_is_watched(
            workspace,
            Path::new("/workspace/vendorish/alpha/SKILL.md"),
            &["vendor".to_owned()]
        ));
        assert!(!path_is_watched(
            workspace,
            Path::new("/workspace/vendor/alpha/SKILL.md"),
            &["vendor".to_owned()]
        ));
        assert!(!path_is_watched(
            workspace,
            Path::new("/workspace/generated/skills/a/SKILL.md"),
            &["./generated/".to_owned()]
        ));
        assert!(!path_is_watched(
            workspace,
            Path::new("/workspace/skills/a/SKILL.md"),
            &["/workspace/skills".to_owned()]
        ));
        // Paths outside the workspace are not matched by workspace-relative ignores.
        assert!(path_is_watched(
            workspace,
            Path::new("/home/user/.vikram/skills/a/SKILL.md"),
            &["skills".to_owned()]
        ));
    }

    #[tokio::test]
    async fn skill_tool_loads_content_and_files() {
        let (_dir, service) = temp_service();
        let ws = service.workspace_root().to_path_buf();
        write_skill(&ws, "alpha", "Alpha", "ALPHA BODY");
        std::fs::create_dir_all(ws.join("skills").join("alpha")).unwrap();
        std::fs::write(ws.join("skills").join("alpha").join("extra.txt"), "EXTRA").unwrap();
        let tool = SkillTool {
            service,
            memory: None,
        };
        let store = vikram_kernel::KernelStore::open_in_memory().await.unwrap();
        let now = vikram_kernel::now_ms();
        let ctx = ToolContext {
            session_id: "s".into(),
            step_seq: 1,
            workspace_root: ws.clone(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(vikram_loop::PathLockTable::new()),
            stamps: Arc::new(vikram_loop::FileStampTracker::new()),
            lease: vikram_kernel::CapabilityLease::new_root(
                now,
                now + 60_000,
                None,
                vec![],
                false,
                1,
            ),
            pre_approved: true,
        };
        let out = tool.execute(json!({"id":"alpha"}), ctx).await.unwrap();
        assert!(out.text.contains("ALPHA BODY"), "{}", out.text);
        assert!(out.text.contains("extra.txt"), "{}", out.text);
    }
}
