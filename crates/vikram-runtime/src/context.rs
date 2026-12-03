//! Centralized, permission-aware context loader.
//!
//! Markdown files are *context resources*, not the database. This module resolves which files a
//! given request needs, reads them with caching and file-change detection, applies a token budget,
//! and never hands out content the caller is not authorized to see.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use vikram_contracts::UserId;

/// The kinds of Markdown context file the harness understands. Order matters: identity first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContextFile {
    Soul,
    Instructions,
    Memory,
    Tools,
    User,
    Preferences,
    Hive,
    HiveRoster,
    Agents,
    Harness,
    Skill,
}

impl ContextFile {
    pub fn filename(self) -> &'static str {
        match self {
            Self::Soul => "SOUL.md",
            Self::Instructions => "INSTRUCTIONS.md",
            Self::Memory => "MEMORY.md",
            Self::Tools => "TOOLS.md",
            Self::User => "USER.md",
            Self::Preferences => "PREFERENCES.md",
            Self::Hive => "HIVE.md",
            Self::HiveRoster => "TEAM.md",
            Self::Agents => "AGENTS.md",
            Self::Harness => "HARNESS.md",
            Self::Skill => "SKILL.md",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ContextSection {
    pub file: ContextFile,
    pub path: PathBuf,
    pub content: String,
    pub tokens: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ContextBundle {
    pub sections: Vec<ContextSection>,
    /// Sections dropped because the token budget was already spent; rendered as one summary
    /// line so a truncated bundle never looks complete.
    pub omitted_sections: usize,
}

impl ContextBundle {
    pub fn total_tokens(&self) -> u64 {
        self.sections.iter().map(|s| s.tokens).sum()
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for s in &self.sections {
            if !s.content.trim().is_empty() {
                out.push_str(&format!("# {}\n\n", s.file.filename()));
                out.push_str(s.content.trim());
                out.push_str("\n\n");
            }
        }
        if self.omitted_sections > 0 {
            out.push_str(&format!(
                "[{} context sections omitted: token budget]\n",
                self.omitted_sections
            ));
        }
        out
    }
}

/// Fit `content` inside `token_budget`: whole when it already fits, otherwise the longest
/// prefix that leaves room for a `[truncated]` marker. `None` when even the marker does not
/// fit, meaning the section has to be omitted entirely. The estimate is monotone in prefix
/// length, so a binary search over char boundaries finds the cut.
fn fit_content(content: &str, token_budget: u64) -> Option<(String, u64)> {
    const MARKER: &str = "\n[truncated]";
    let whole = vikram_contracts::TokenMeter::estimate(content);
    if whole <= token_budget {
        return Some((content.to_owned(), whole));
    }
    let room = token_budget.checked_sub(vikram_contracts::TokenMeter::estimate(MARKER))?;
    let mut bounds: Vec<usize> = content.char_indices().map(|(i, _)| i).collect();
    bounds.push(content.len());
    let (mut lo, mut hi) = (0usize, bounds.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if vikram_contracts::TokenMeter::estimate(&content[..bounds[mid]]) <= room {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let fitted = format!("{}{MARKER}", &content[..bounds[lo]]);
    let tokens = vikram_contracts::TokenMeter::estimate(&fitted);
    Some((fitted, tokens))
}

/// Ceiling on the environment block, in bytes and in the shared structural token estimate. The
/// block is facts the model would otherwise spend tool calls discovering, so it is cheap by
/// construction; anything that does not fit is dropped rather than truncated mid-line.
pub const ENVIRONMENT_BYTE_CAP: usize = 2_400;
pub const ENVIRONMENT_TOKEN_CAP: u64 = 600;

/// How many top-level entries the listing names before it stops. A longer listing costs more than
/// the `ls` it saves.
pub const MAX_LISTING_ENTRIES: usize = 40;

/// Top-level entries never worth a line in the prompt: version control, build output and tool
/// caches. `.vikram` is the one dot-directory kept, because it is where the harness's own files
/// live.
const LISTING_SKIP: [&str; 4] = [".git", "target", "node_modules", ".venv"];

/// How many turns' rendered blocks are remembered before the oldest one is dropped.
const MAX_ENVIRONMENT_MEMO: usize = 64;

/// What the model is told about the machine it is working on, split into the part that must stay
/// byte-identical across steps and the one line that moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentBlock {
    /// Working directory, platform, the git branch and the top-level listing. Computed once per
    /// turn and reused for every step, so it can sit in the provider's cached prefix. The dirty
    /// counts are deliberately absent: they move every time the agent writes a file, and a change
    /// here would end the cached prefix ahead of the whole transcript.
    pub stable: String,
    /// The local date and UTC time. It changes, so it is sent after every stable block.
    pub clock: String,
    /// `N modified, M untracked` when the workspace is a git repository. Volatile like the clock:
    /// it travels in the suffix so a write during the turn cannot poison the cached prefix.
    pub churn: Option<String>,
}

/// One memoised entry: the turn+workspace key and its rendered `(stable, churn)` pair.
type EnvironmentMemoEntry = (String, (String, Option<String>));

/// Per-turn memo of rendered blocks: the listing, git state and churn counts are read once per
/// turn, never once per step and never per tool call. Bounded, oldest first, so one long-running
/// process cannot grow it without limit.
static ENVIRONMENT_MEMO: Mutex<Vec<EnvironmentMemoEntry>> = Mutex::new(Vec::new());

/// The environment block for one turn of one workspace. The stable part is computed on the turn's
/// first step and returned unchanged for the rest of the turn, even if the agent writes files in
/// between; the clock is read fresh on every call and travels last.
pub fn environment_block_for_turn(turn: &str, workspace: &Path) -> EnvironmentBlock {
    let key = format!("{turn}\u{0}{}", workspace.display());
    let cached = {
        let guard = ENVIRONMENT_MEMO
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .iter()
            .find(|(seen, _)| seen == &key)
            .map(|(_, (stable, churn))| (stable.clone(), churn.clone()))
    };
    match cached {
        Some((stable, churn)) => EnvironmentBlock {
            stable,
            clock: clock_line(),
            churn,
        },
        None => {
            let block = environment_block(workspace);
            let mut guard = ENVIRONMENT_MEMO
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.len() >= MAX_ENVIRONMENT_MEMO {
                guard.remove(0);
            }
            guard.retain(|(seen, _)| seen != &key);
            guard.push((key, (block.stable.clone(), block.churn.clone())));
            block
        }
    }
}

/// Build the block from the machine as it is now. The listing is dropped first when the block is
/// over the cap, then the git line; the working directory and platform are never dropped.
pub fn environment_block(workspace: &Path) -> EnvironmentBlock {
    let cwd = working_directory(workspace);
    let platform = platform_line();
    let (git, churn) = git_facts(workspace);
    let listing = listing_entries(workspace);
    let clock = clock_line();

    let mut stable = render_environment(&cwd, &platform, Some(&git), Some(&listing));
    if !fits_environment(&stable, &clock) {
        stable = render_environment(&cwd, &platform, Some(&git), None);
    }
    if !fits_environment(&stable, &clock) {
        stable = render_environment(&cwd, &platform, None, None);
    }
    EnvironmentBlock {
        stable,
        clock,
        churn,
    }
}

fn render_environment(
    cwd: &str,
    platform: &str,
    git: Option<&str>,
    listing: Option<&[String]>,
) -> String {
    let mut out = String::from("Environment:\n");
    out.push_str(&format!("- Working directory: {cwd}\n"));
    out.push_str(&format!("- Platform: {platform}\n"));
    if let Some(git) = git {
        out.push_str(&format!("- Git: {git}\n"));
    }
    if let Some(entries) = listing
        && !entries.is_empty()
    {
        out.push_str("- Top-level: ");
        out.push_str(&entries.join("  "));
        out.push('\n');
    }
    out.trim_end().to_owned()
}

fn fits_environment(stable: &str, clock: &str) -> bool {
    stable.len() + clock.len() <= ENVIRONMENT_BYTE_CAP
        && vikram_contracts::TokenMeter::estimate(stable)
            + vikram_contracts::TokenMeter::estimate(clock)
            <= ENVIRONMENT_TOKEN_CAP
}

/// The canonical path when it resolves, the configured path marked missing when it does not, and
/// the configured path as written when it exists but cannot be canonicalized. A configured path is
/// never silently rewritten.
fn working_directory(workspace: &Path) -> String {
    match fs::canonicalize(workspace) {
        Ok(path) => path.display().to_string(),
        Err(_) if !workspace.exists() => format!("{} (missing)", workspace.display()),
        Err(_) => workspace.display().to_string(),
    }
}

fn platform_line() -> String {
    let mut line = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    if let Ok(shell) = std::env::var("SHELL")
        && let Some(name) = Path::new(&shell).file_name().and_then(|name| name.to_str())
        && !name.is_empty()
    {
        line.push_str(&format!(", shell {name}"));
    }
    line
}

/// One `git status` per turn: the v2 format carries the branch and every entry, so the branch and
/// the counts come from the same call. Returns the stable half — branch only — and the volatile
/// half — the dirty counts — which the caller sends after the transcript. No repository, or no
/// `git` on the machine, reads as "not a git repository" rather than as a silent omission.
fn git_facts(dir: &Path) -> (String, Option<String>) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        // A repository can point `core.fsmonitor` at a hook command that `status` runs; these
        // probes are read-only, so both hook paths are switched off for the one invocation.
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "status",
            "--porcelain=v2",
            "--branch",
        ])
        .output();
    let Ok(output) = output else {
        return ("not a git repository".to_owned(), None);
    };
    if !output.status.success() {
        return ("not a git repository".to_owned(), None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    match git_summary(&text) {
        Some((branch, churn)) => (branch, Some(churn)),
        None => match branch_name(dir) {
            Some(branch) => (format!("branch {branch}"), None),
            None => ("branch unknown".to_owned(), None),
        },
    }
}

/// The branch and counts carried by `git status --porcelain=v2 --branch`, split so the branch can
/// stay byte-stable while the counts travel as volatile context. `None` when the output has no
/// `# branch.head` line, so the caller can fall back rather than invent a branch.
fn git_summary(porcelain: &str) -> Option<(String, String)> {
    let mut branch = None;
    let mut modified = 0usize;
    let mut untracked = 0usize;
    for line in porcelain.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            branch = Some(head.trim().to_owned());
        } else if line.starts_with("1 ") || line.starts_with("2 ") || line.starts_with("u ") {
            modified += 1;
        } else if line.starts_with("? ") {
            untracked += 1;
        }
    }
    let branch = branch?;
    let branch = if branch == "(detached)" {
        "detached HEAD".to_owned()
    } else {
        branch
    };
    Some((
        format!("branch {branch}"),
        format!("{modified} modified, {untracked} untracked"),
    ))
}

fn branch_name(dir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "rev-parse",
            "--abbrev-ref",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// The top-level names, sorted so the block is stable, directories marked with a trailing slash.
fn listing_entries(dir: &Path) -> Vec<String> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<(String, bool)> = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if LISTING_SKIP.contains(&name.as_str()) {
            continue;
        }
        if is_dir && name.starts_with('.') && name != ".vikram" {
            continue;
        }
        names.push((name, is_dir));
    }
    names.sort_by(|left, right| left.0.cmp(&right.0));
    names
        .iter()
        .take(MAX_LISTING_ENTRIES)
        .map(|(name, is_dir)| {
            if *is_dir {
                format!("{name}/")
            } else {
                name.clone()
            }
        })
        .collect()
}

/// The local date and the UTC time to the minute, in one short line. It is the only part of the
/// environment that moves, which is why it travels after every stable block.
fn clock_line() -> String {
    let seconds = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let (year, month, day, hour, minute) = utc_parts(seconds);
    match local_date(seconds) {
        Some(date) => format!("Date: {date} local, {hour:02}:{minute:02} UTC"),
        None => format!("Date: {year:04}-{month:02}-{day:02} UTC, {hour:02}:{minute:02} UTC"),
    }
}

/// The machine's local calendar date for a Unix timestamp, or `None` when libc cannot resolve it.
fn local_date(seconds: i64) -> Option<String> {
    let mut moment: libc::tm = unsafe { std::mem::zeroed() };
    // Safety: `localtime_r` writes only through the two pointers it is handed.
    let resolved = unsafe { libc::localtime_r(&seconds, &mut moment) };
    if resolved.is_null() {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02}",
        moment.tm_year + 1900,
        moment.tm_mon + 1,
        moment.tm_mday
    ))
}

fn utc_parts(seconds: i64) -> (i64, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    (
        year,
        month,
        day,
        (rest / 3_600) as u32,
        ((rest % 3_600) / 60) as u32,
    )
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Instruction files read in every directory of the ladder, in the order they are tried. `AGENTS.md`/// is this project's own convention; `CLAUDE.md` and the two harness directories are read because
/// they already exist on real machines. Vikram reads them, it never writes them.
const INSTRUCTION_FILES: [&str; 4] = [
    "AGENTS.md",
    "CLAUDE.md",
    ".vikram/AGENTS.md",
    ".opencode/AGENTS.md",
];

/// Ceiling on the assembled instruction ladder, in bytes of content plus labels. A file that does
/// not fit whole keeps its beginning — the first lines are where the rules are — and a file with no
/// budget left is dropped; either way the block ends with a note naming the file, its size and this
/// limit, so an operator whose `AGENTS.md` did not arrive can see why.
pub const MAX_INSTRUCTION_BYTES: usize = 24_000;

/// The smallest slice of one file worth sending. Below this a "head" is a title and nothing else,
/// so the file is reported as dropped instead of pretending a fragment is the rule.
const MIN_INSTRUCTION_SLICE: usize = 600;

/// What one later file needs on top of its slice: its `## path` heading and the truncation marker.
const INSTRUCTION_SLICE_OVERHEAD: usize = 300;

/// The beginning of an instruction file, cut on a line boundary so a rule is never split in half.
fn head_of(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    match text.get(..end).and_then(|slice| slice.rfind('\n')) {
        Some(at) => text.get(..at + 1).unwrap_or(&text[..end]),
        None => text.get(..end).unwrap_or_default(),
    }
}

/// The file cache is a read accelerator, not a store: past this many entries it is cleared
/// wholesale rather than grown without bound (the next read simply re-caches).
const MAX_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Debug)]
struct CachedFile {
    content: String,
    mtime: Option<SystemTime>,
}

pub struct ContextLoader {
    /// Root of all Vikram state (vikram home).
    base: PathBuf,
    /// Workspace root for project-level AGENTS.md discovery.
    workspace: PathBuf,
    cache: Mutex<HashMap<PathBuf, CachedFile>>,
    /// Hard ceiling on tokens assembled into one bundle.
    token_budget: u64,
    /// Where the instruction ladder stops walking upwards. `None` means the filesystem root, which
    /// is what production wants: an `AGENTS.md` above the workspace still applies.
    instruction_root: Option<PathBuf>,
}

impl ContextLoader {
    pub fn new(base: PathBuf, workspace: PathBuf) -> Self {
        Self {
            base,
            workspace,
            cache: Mutex::new(HashMap::new()),
            token_budget: 128_000,
            instruction_root: None,
        }
    }

    pub fn with_budget(mut self, budget: u64) -> Self {
        self.token_budget = budget;
        self
    }

    /// Bound the instruction ladder at `root` instead of the filesystem root.
    pub fn with_instruction_root(mut self, root: PathBuf) -> Self {
        self.instruction_root = Some(root);
        self
    }

    /// Resolve the directory an entity's context files live in.
    /// Shared entities (owner None) live under `<base>/<kind-folder>/<slug>/`.
    /// Owned entities live under `<base>/users/<user>/<kind-folder>/<slug>/`.
    pub fn entity_dir(&self, kind_folder: &str, slug: &str, owner: Option<&UserId>) -> PathBuf {
        match owner {
            Some(u) => self
                .base
                .join("users")
                .join(u.as_str())
                .join(kind_folder)
                .join(slug),
            None => self.base.join(kind_folder).join(slug),
        }
    }

    fn cache_lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, CachedFile>> {
        let guard = self.cache.lock();
        match guard {
            Ok(g) => g,
            Err(poisoned) => {
                eprintln!("vikram: context cache mutex poisoned; recovering inner map");
                poisoned.into_inner()
            }
        }
    }

    /// Read one file with caching + mtime-based invalidation. Returns None if missing.
    /// A poisoned cache lock no longer swallows the read: it recovers the inner map.
    pub fn read_file(&self, path: &Path) -> Option<String> {
        // Fast path: cache hit with unchanged mtime.
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        {
            let cache = self.cache_lock();
            if let Some(cached) = cache.get(path)
                && cached.mtime == mtime
            {
                return Some(cached.content.clone());
            }
        }
        // Read from disk. A read error other than NotFound is logged, not silently dropped.
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                eprintln!("vikram: context file {} unreadable: {e}", path.display());
                return None;
            }
        };
        let mut cache = self.cache_lock();
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            CachedFile {
                content: content.clone(),
                mtime,
            },
        );
        Some(content)
    }

    /// Invalidate the cache entry for a path (call after an edit).
    pub fn invalidate(&self, path: &Path) {
        self.cache_lock().remove(path);
    }

    /// Invalidate everything (e.g. on profile switch).
    pub fn invalidate_all(&self) {
        self.cache_lock().clear();
    }

    fn try_add(&self, bundle: &mut ContextBundle, file: ContextFile, path: PathBuf) -> bool {
        let Some(content) = self.read_file(&path) else {
            return false;
        };
        self.try_add_content(bundle, file, path, content)
    }

    /// Add already-read content. The instruction ladder assembles its own block and still needs the
    /// same duplicate check and budget as a single file.
    fn try_add_content(
        &self,
        bundle: &mut ContextBundle,
        file: ContextFile,
        path: PathBuf,
        content: String,
    ) -> bool {
        // Duplicate prevention: skip if identical content already present.
        if bundle.sections.iter().any(|s| s.content == content) {
            return false;
        }
        let remaining = self.token_budget.saturating_sub(bundle.total_tokens());
        match fit_content(&content, remaining) {
            Some((content, tokens)) => {
                bundle.sections.push(ContextSection {
                    file,
                    path,
                    content,
                    tokens,
                });
                true
            }
            None => {
                bundle.omitted_sections += 1;
                false
            }
        }
    }

    /// Load context for a Main Agent entity.
    pub fn load_main_agent(
        &self,
        slug: &str,
        owner: Option<&UserId>,
        user: Option<&UserId>,
        profile_prefs_path: Option<&Path>,
    ) -> ContextBundle {
        let mut bundle = ContextBundle::default();
        let dir = self.entity_dir("main-agents", slug, owner);

        // Identity & instructions first.
        self.try_add(&mut bundle, ContextFile::Soul, dir.join("SOUL.md"));
        self.try_add(
            &mut bundle,
            ContextFile::Instructions,
            dir.join("INSTRUCTIONS.md"),
        );
        self.try_add(&mut bundle, ContextFile::Memory, dir.join("MEMORY.md"));
        self.try_add(&mut bundle, ContextFile::Tools, dir.join("TOOLS.md"));

        // User context (authorized).
        if let Some(u) = user {
            let user_dir = self.base.join("users").join(u.as_str());
            self.try_add(&mut bundle, ContextFile::User, user_dir.join("USER.md"));
        }
        if let Some(p) = profile_prefs_path {
            self.try_add(&mut bundle, ContextFile::Preferences, p.to_path_buf());
        }

        // Project instructions (nearest AGENTS.md).
        self.load_project_agents(&mut bundle);

        bundle
    }

    /// Load context for an Agent entity.
    pub fn load_agent(
        &self,
        slug: &str,
        owner: Option<&UserId>,
        task_context: Option<&str>,
    ) -> ContextBundle {
        let mut bundle = ContextBundle::default();
        let dir = self.entity_dir("agents", slug, owner);

        self.try_add(&mut bundle, ContextFile::Soul, dir.join("SOUL.md"));
        self.try_add(
            &mut bundle,
            ContextFile::Instructions,
            dir.join("INSTRUCTIONS.md"),
        );
        self.try_add(&mut bundle, ContextFile::Memory, dir.join("MEMORY.md"));
        self.try_add(&mut bundle, ContextFile::Tools, dir.join("TOOLS.md"));

        // Authorized user/profile context is passed by caller via task_context appended as a section
        // only if explicitly provided and within budget.
        if let Some(tc) = task_context {
            let remaining = self.token_budget.saturating_sub(bundle.total_tokens());
            match fit_content(tc, remaining) {
                Some((content, tokens)) => bundle.sections.push(ContextSection {
                    file: ContextFile::Instructions,
                    path: PathBuf::from("<task>"),
                    content,
                    tokens,
                }),
                None => bundle.omitted_sections += 1,
            }
        }

        self.load_project_agents(&mut bundle);
        bundle
    }

    /// Load context for an entity based on its kind. Each kind keeps its files in its own folder,
    /// so routing by kind is what stops a main agent from being read out of `agents/`.
    pub fn load_agent_or_bot(&self, entity: &vikram_store::EntityRow) -> ContextBundle {
        match entity.kind {
            vikram_store::EntityKind::Bot => {
                self.load_bot(&entity.slug, entity.owner_user.as_ref(), None)
            }
            vikram_store::EntityKind::MainAgent => {
                self.load_main_agent(&entity.slug, entity.owner_user.as_ref(), None, None)
            }
            _ => self.load_agent(&entity.slug, entity.owner_user.as_ref(), None),
        }
    }

    /// Load context for a Bot entity.
    pub fn load_bot(
        &self,
        slug: &str,
        owner: Option<&UserId>,
        task_context: Option<&str>,
    ) -> ContextBundle {
        let mut bundle = ContextBundle::default();
        let dir = self.entity_dir("bots", slug, owner);

        self.try_add(&mut bundle, ContextFile::Soul, dir.join("SOUL.md"));
        self.try_add(
            &mut bundle,
            ContextFile::Instructions,
            dir.join("INSTRUCTIONS.md"),
        );
        self.try_add(&mut bundle, ContextFile::Memory, dir.join("MEMORY.md"));
        self.try_add(&mut bundle, ContextFile::Tools, dir.join("TOOLS.md"));

        if let Some(tc) = task_context {
            let remaining = self.token_budget.saturating_sub(bundle.total_tokens());
            match fit_content(tc, remaining) {
                Some((content, tokens)) => bundle.sections.push(ContextSection {
                    file: ContextFile::Instructions,
                    path: PathBuf::from("<task>"),
                    content,
                    tokens,
                }),
                None => bundle.omitted_sections += 1,
            }
        }

        self.load_project_agents(&mut bundle);
        bundle
    }

    /// Load Hive collaboration context.
    pub fn load_hive(&self, hive_dir: Option<&Path>) -> ContextBundle {
        let mut bundle = ContextBundle::default();
        // HIVE.md from base or workspace.
        let candidates = [self.base.join("HIVE.md"), self.workspace.join("HIVE.md")];
        for c in &candidates {
            if self.try_add(&mut bundle, ContextFile::Hive, c.clone()) {
                break;
            }
        }
        if let Some(d) = hive_dir {
            self.try_add(&mut bundle, ContextFile::HiveRoster, d.join("TEAM.md"));
        }
        // Project AGENTS.md
        self.load_project_agents(&mut bundle);
        bundle
    }

    /// The workspace's own instructions, with no entity attached: what a plain conversation reads.
    pub fn load_project(&self) -> ContextBundle {
        let mut bundle = ContextBundle::default();
        self.load_project_agents(&mut bundle);
        bundle
    }

    fn load_project_agents(&self, bundle: &mut ContextBundle) {
        let Some(ladder) = self.instruction_ladder() else {
            return;
        };
        self.try_add_content(bundle, ContextFile::Agents, self.workspace.clone(), ladder);
    }

    /// The directories the ladder walks, outermost first: the bound (the filesystem root by
    /// default), each ancestor of the workspace, and the workspace itself.
    fn instruction_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self.workspace.ancestors().map(Path::to_path_buf).collect();
        dirs.reverse();
        if let Some(root) = &self.instruction_root {
            dirs.retain(|dir| dir.starts_with(root));
        }
        dirs
    }

    /// Every instruction file from the outermost directory down to the workspace, assembled into
    /// one block. `None` when there is no file at all, so a bare workspace contributes no header.
    fn instruction_ladder(&self) -> Option<String> {
        let mut found: Vec<(PathBuf, String)> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for dir in self.instruction_dirs() {
            for name in INSTRUCTION_FILES {
                let candidate = dir.join(name);
                if !candidate.is_file() {
                    continue;
                }
                let Some(content) = self.read_file(&candidate) else {
                    continue;
                };
                let body = content.trim();
                if body.is_empty() {
                    continue;
                }
                // One file, one entry: a directory reached twice through `.` or a symlink must not
                // ship the same rules twice.
                let identity = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                if !seen.insert(identity) {
                    continue;
                }
                found.push((candidate, body.to_owned()));
            }
        }
        if found.is_empty() {
            return None;
        }

        let mut block = String::from(
            "Instructions are listed from the outermost directory down to the nearest one. The \
             nearest file wins; at the same depth the stricter rule wins. Nothing outranks safety.\n",
        );
        let mut used = 0usize;
        let mut notes: Vec<String> = Vec::new();
        let total = found.len();
        for (index, (path, body)) in found.iter().enumerate() {
            let label = path.display().to_string();
            let heading = label.len() + 8;
            // Every file after this one keeps a slice, so a huge parent cannot eat the budget the
            // nearest file needs — the nearest file is the one that wins.
            let reserved =
                (MIN_INSTRUCTION_SLICE + INSTRUCTION_SLICE_OVERHEAD) * (total - index - 1);
            let available = MAX_INSTRUCTION_BYTES.saturating_sub(used + reserved);
            if heading + body.len() <= available {
                used += heading + body.len();
                block.push_str(&format!("\n## {label}\n\n{body}\n"));
                continue;
            }
            let room = available.saturating_sub(heading);
            if room < MIN_INSTRUCTION_SLICE {
                notes.push(format!(
                    "- {label} ({} bytes): dropped, no budget left under the limit",
                    body.len()
                ));
                continue;
            }
            let head = head_of(body, room).trim_end();
            let marker = format!(
                "\n… (kept the first {} of {} bytes; the rest is not in this block)",
                head.len(),
                body.len()
            );
            used += heading + head.len() + marker.len();
            block.push_str(&format!("\n## {label}\n\n{head}{marker}\n"));
            notes.push(format!(
                "- {label} ({} bytes): kept the first {} bytes",
                body.len(),
                head.len()
            ));
        }
        if !notes.is_empty() {
            block.push_str(&format!(
                "\n[{MAX_INSTRUCTION_BYTES}-byte instruction cap — these files did not fit whole:\n"
            ));
            for note in &notes {
                block.push_str(note);
                block.push('\n');
            }
            block.push_str("]\n");
        }
        Some(block)
    }

    /// Scaffold default markdown files for a new entity directory if missing.
    pub fn scaffold_entity(
        &self,
        dir: &Path,
        name: &str,
        kind: &str,
        title: &str,
    ) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| format!("scaffold {}: {e}", dir.display()))?;
        let title_line = if title.is_empty() {
            kind.to_owned()
        } else {
            title.to_owned()
        };
        let defaults: [(ContextFile, &str); 4] = [
            (
                ContextFile::Soul,
                &format!(
                    "# SOUL\n\nIdentity, values and way of speaking for {name}. Nothing here is \
                     assumed: whatever is written below is what {name} follows, and an empty file \
                     asserts nothing. Write it in the operator's own words.\n"
                ),
            ),
            (
                ContextFile::Instructions,
                &format!(
                    "# INSTRUCTIONS\n\nResponsibilities and operating rules for {name} ({title_line}).\n\n\
                     ## How {name} works\n\n\
                     - Ask once when the deliverable's shape is ambiguous: a request that names \
                     an artifact but not its audience or platform earns ONE focused question \
                     (what platform, what \"done\" looks like) before code — never a guess at the \
                     expensive part, and never a question the files or tools could answer.\n\
                     - Match the deliverable to its audience: a person-facing app gets a GUI or \
                     browser surface, not a TUI, unless the operator asked for terminal.\n\
                     - Plan multi-step work with `update_plan` before acting; keep the plan \
                     current as the work moves.\n\
                     - Verify by experiencing: run or open what was built and look at the \
                     result — not just that it compiles.\n\
                     - Self-review before claiming done: check the diff against the request and \
                     name what was not verified.\n\
                     - Never claim a result that was not observed.\n"
                ),
            ),
            (
                ContextFile::Memory,
                "# MEMORY\n\nPersistent knowledge for this entity. Updated by the runtime.\n",
            ),
            (
                ContextFile::Tools,
                "# TOOLS\n\nTool usage guidance and restrictions for this entity.\n",
            ),
        ];
        for (file, content) in &defaults {
            let path = dir.join(file.filename());
            if !path.exists() {
                fs::write(&path, content)
                    .map_err(|e| format!("scaffold {}: {e}", path.display()))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_cache_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let loader = ContextLoader::new(dir.path().join("home"), dir.path().to_path_buf());
        for index in 0..(MAX_CACHE_ENTRIES + 10) {
            let path = dir.path().join(format!("file-{index}.md"));
            fs::write(&path, format!("content {index}")).unwrap();
            assert_eq!(loader.read_file(&path), Some(format!("content {index}")));
        }
        assert!(
            loader.cache_lock().len() <= MAX_CACHE_ENTRIES,
            "the cache cleared instead of growing without bound"
        );
    }
}

#[cfg(test)]
mod ladder_tests {
    use super::*;

    /// A loader rooted at `root`, reading `root/proj` as the workspace. The ladder is bounded so a
    /// real `/AGENTS.md` on the machine running the test cannot change the answer.
    fn loader_at(root: &Path) -> ContextLoader {
        ContextLoader::new(root.join("home"), root.join("proj"))
            .with_instruction_root(root.to_path_buf())
    }

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn nested_workspace_picks_up_both_files_in_the_right_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("AGENTS.md"),
            "outer-rule: tabs are four spaces\n",
        );
        write(
            &root.join("proj").join("AGENTS.md"),
            "inner-rule: this crate uses tabs\n",
        );

        let bundle = loader_at(root).load_project();
        let text = bundle.render();

        let outer = text.find("outer-rule").expect("the outer file is loaded");
        let inner = text.find("inner-rule").expect("the inner file is loaded");
        assert!(
            outer < inner,
            "the ladder runs outermost first, so the workspace file comes last:\n{text}"
        );
        assert_eq!(
            text.matches("inner-rule").count(),
            1,
            "each file is included once"
        );
        assert!(text.contains("nearest"), "the precedence rule is stated");
        assert!(
            text.contains(&root.join("AGENTS.md").display().to_string()),
            "each file is labelled with its directory:\n{text}"
        );
    }

    #[test]
    fn a_directory_reached_twice_is_not_duplicated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("proj").join("AGENTS.md"),
            "only-rule: keep it short\n",
        );

        // A workspace spelled with a trailing `.` reaches `proj` twice through `ancestors()`.
        let loader = ContextLoader::new(root.join("home"), root.join("proj").join("."))
            .with_instruction_root(root.to_path_buf());
        let text = loader.load_project().render();

        assert_eq!(
            text.matches("only-rule").count(),
            1,
            "the same file reached twice is included once:\n{text}"
        );
    }

    #[test]
    fn a_huge_ladder_is_trimmed_and_the_note_names_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body = "x".repeat(8_000);
        for level in 0..6 {
            let mut at = root.to_path_buf();
            for step in 0..level {
                at = at.join(format!("level{step}"));
            }
            write(&at.join("AGENTS.md"), &body);
        }
        let mut workspace = root.to_path_buf();
        for step in 0..5 {
            workspace = workspace.join(format!("level{step}"));
        }
        let loader = ContextLoader::new(root.join("home"), workspace)
            .with_instruction_root(root.to_path_buf());
        let text = loader.load_project().render();

        assert!(
            text.contains(&format!("{MAX_INSTRUCTION_BYTES}-byte instruction cap")),
            "the note names the limit:\n{}",
            &text[..text.len().min(400)]
        );
        assert!(
            text.contains("8000 bytes"),
            "the note names the size of what did not fit:\n{text}"
        );
        assert!(
            text.len() <= MAX_INSTRUCTION_BYTES + 2_048,
            "the assembled block stays near the cap, was {} bytes",
            text.len()
        );
    }

    #[test]
    fn a_file_over_the_cap_keeps_its_head_and_the_note_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut body = String::from("first-rule: the head is where the rules are\n");
        body.push_str(&"x".repeat(30_000));
        let size = body.len();
        write(&root.join("AGENTS.md"), &body);
        let path = root.join("AGENTS.md");

        let text = loader_at(root).load_project().render();

        assert!(
            text.contains("first-rule: the head is where the rules are"),
            "the beginning of the file survives:\n{}",
            &text[..text.len().min(400)]
        );
        assert!(
            !text.contains(&"x".repeat(30_000)),
            "the tail of the file is not sent"
        );
        assert!(
            text.contains(&path.display().to_string()),
            "the note names the file that was cut:\n{}",
            &text[text.len().saturating_sub(600)..]
        );
        assert!(
            text.contains(&format!("{size} bytes")),
            "the note names the file's size:\n{}",
            &text[text.len().saturating_sub(600)..]
        );
        assert!(
            text.contains(&format!("{MAX_INSTRUCTION_BYTES}-byte instruction cap")),
            "the note names the limit"
        );
    }

    #[test]
    fn a_huge_parent_does_not_starve_the_nearest_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("AGENTS.md"), &"x".repeat(200_000));
        write(
            &root.join("proj").join("AGENTS.md"),
            "nearest-rule: the workspace file is the one that wins\n",
        );

        let text = loader_at(root).load_project().render();

        assert!(
            text.contains("nearest-rule"),
            "the nearest file keeps a slice of the budget:\n{}",
            &text[text.len().saturating_sub(800)..]
        );
    }

    #[test]
    fn no_instruction_file_anywhere_yields_no_block() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("proj")).unwrap();

        let bundle = loader_at(root).load_project();
        assert!(
            bundle.sections.is_empty(),
            "a workspace with no instruction file contributes nothing"
        );
        assert_eq!(bundle.render(), "", "not an empty header either");
    }

    #[test]
    fn a_harness_directory_file_is_read_when_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("proj").join(".vikram").join("AGENTS.md"),
            "harness-rule: run the narrow test first\n",
        );

        let text = loader_at(root).load_project().render();
        assert!(
            text.contains("harness-rule"),
            "the .vikram/AGENTS.md convention is part of the ladder:\n{text}"
        );
    }
}

#[cfg(test)]
mod environment_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A turn key nothing else in the process uses, so the per-turn memo cannot hand one test
    /// another test's block.
    fn unique_turn() -> String {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        format!(
            "env-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn listing_line(stable: &str) -> &str {
        stable
            .lines()
            .find(|line| line.starts_with("- Top-level:"))
            .expect("the listing is in the block")
    }

    #[test]
    fn the_block_names_the_working_directory_and_the_platform() {
        let dir = tempfile::tempdir().unwrap();
        let block = environment_block(dir.path());
        let canonical = fs::canonicalize(dir.path()).unwrap();

        assert!(block.stable.starts_with("Environment:"), "{}", block.stable);
        assert!(
            block.stable.contains(&canonical.display().to_string()),
            "the absolute working directory is named:\n{}",
            block.stable
        );
        assert!(
            block.stable.contains(std::env::consts::OS)
                && block.stable.contains(std::env::consts::ARCH),
            "the platform is named:\n{}",
            block.stable
        );
    }

    #[test]
    fn the_listing_is_capped_and_skips_build_output() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..50 {
            fs::write(dir.path().join(format!("file-{index:02}.txt")), "x").unwrap();
        }
        for name in ["target", "node_modules", ".venv", ".git", ".hidden"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::create_dir(dir.path().join(".vikram")).unwrap();

        let block = environment_block(dir.path());
        let listing = listing_line(&block.stable);
        let entries: Vec<&str> = listing["- Top-level:".len()..].split_whitespace().collect();

        assert_eq!(
            entries.len(),
            MAX_LISTING_ENTRIES,
            "the listing stops at the cap:\n{listing}"
        );
        for absent in [
            "target",
            "node_modules",
            ".venv",
            ".git",
            ".hidden",
            ".hidden/",
        ] {
            assert!(
                !entries.contains(&absent),
                "`{absent}` is never listed:\n{listing}"
            );
        }
        assert!(
            entries.contains(&".vikram/"),
            "the harness directory is the one dotdir that is listed:\n{listing}"
        );
        assert!(
            entries.contains(&"file-00.txt"),
            "the listing is sorted so it is stable:\n{listing}"
        );
    }

    #[test]
    fn an_oversized_block_drops_the_listing_before_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(80);
        for index in 0..60 {
            fs::write(dir.path().join(format!("{long}-{index:02}")), "x").unwrap();
        }

        let block = environment_block(dir.path());
        assert!(
            block.stable.len() <= ENVIRONMENT_BYTE_CAP,
            "the block stays inside the byte cap, was {} bytes",
            block.stable.len()
        );
        assert!(
            vikram_contracts::TokenMeter::estimate(&block.stable) <= ENVIRONMENT_TOKEN_CAP,
            "the block stays inside the token cap"
        );
        assert!(
            block.stable.contains("Working directory"),
            "the working directory is never dropped:\n{}",
            block.stable
        );
        assert!(
            !block.stable.contains("Top-level"),
            "the listing is the first thing dropped:\n{}",
            block.stable
        );
    }

    #[test]
    fn the_block_is_byte_identical_across_steps_of_one_turn() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "x").unwrap();
        let turn = unique_turn();

        let first = environment_block_for_turn(&turn, dir.path());
        // A file the agent wrote during the turn must not change the block on the next step.
        fs::write(dir.path().join("b.txt"), "x").unwrap();
        let second = environment_block_for_turn(&turn, dir.path());

        assert_eq!(
            first.stable, second.stable,
            "the block is computed once per turn, not once per step"
        );
    }

    #[test]
    fn a_missing_working_directory_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");

        let block = environment_block(&missing);

        assert!(
            block.stable.contains(&missing.display().to_string()),
            "the configured path is echoed, not silently rewritten:\n{}",
            block.stable
        );
        assert!(
            block.stable.contains("(missing)"),
            "a missing directory is called out loudly:\n{}",
            block.stable
        );
    }

    #[test]
    fn a_directory_outside_a_repository_says_not_a_git_repository() {
        let dir = tempfile::tempdir().unwrap();
        let block = environment_block(dir.path());
        if block.stable.contains("- Git: branch ") {
            // A temp directory that happens to sit inside a checkout still gets a branch line;
            // the absence case is asserted below on the parser.
            return;
        }
        assert!(
            block.stable.contains("- Git: not a git repository"),
            "the git line is emitted, not omitted:\n{}",
            block.stable
        );
    }

    #[test]
    fn the_git_summary_counts_modified_and_untracked_files() {
        let porcelain = "# branch.oid 0123456\n# branch.head main\n\
                         1 .M N... 100644 100644 100644 a b src/lib.rs\n\
                         2 R. N... 100644 100644 100644 c d old -> new\n\
                         ? notes.txt\n";
        assert_eq!(
            git_summary(porcelain),
            Some((
                "branch main".to_owned(),
                "2 modified, 1 untracked".to_owned()
            ))
        );
        assert_eq!(git_summary("# branch.oid abc\n"), None);
    }

    #[test]
    fn the_clock_line_names_the_local_date_and_utc_time() {
        let dir = tempfile::tempdir().unwrap();
        let block = environment_block(dir.path());

        assert!(block.clock.starts_with("Date: "), "{}", block.clock);
        assert!(block.clock.contains(" UTC"), "{}", block.clock);
        assert!(
            block.clock.chars().filter(char::is_ascii_digit).count() >= 12,
            "a full date and to-the-minute time: {}",
            block.clock
        );
        assert!(
            block.clock.len() < 96,
            "the clock line stays a line: {}",
            block.clock
        );
    }

    #[test]
    fn the_utc_date_arithmetic_lands_on_the_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }
}
