# `vikram-skills` public API contract

> Verified against `101895d` on 2026-11-27.

The crate is `crates/vikram-skills`. This file describes the surface that exists today.
Anything not listed here is private. Where an earlier version of this contract described
behaviour the code does not have, the Resolutions section records the difference explicitly
instead of describing the intent as fact.

## Crate layout

```text
crates/vikram-skills/
├── Cargo.toml            # deps: vikram-contracts, serde, serde_json, thiserror; dev: tempfile
├── builtin/              # two SKILL.md files, include_str!-ed
├── examples/bench.rs     # std::time based benchmark
├── src/
│   ├── lib.rs            # module wiring + re-exports
│   ├── error.rs          # SkillError, Result
│   ├── frontmatter.rs    # YAML subset parser, round-trip preserving
│   ├── metadata.rs       # SkillMetadata, VikramExtension, validation
│   ├── skill.rs          # SkillId, Scope, Compat, TrustLevel, SkillSummary, Skill
│   ├── paths.rs          # home/skills/bundles dirs, safe path resolution
│   ├── trust.rs          # TrustPolicy, permission mapping
│   ├── discovery.rs      # DiscoveryOptions, Catalog
│   ├── loader.rs         # Loader, LoadedSkill, Budget
│   ├── activation.rs     # Activation, ActivationSet, Selector (unwired)
│   ├── manager.rs        # Manager: mutate the user root
│   ├── bundle.rs         # Bundle, BundleIndex
│   ├── install.rs        # Installer, InstallSource
│   ├── history.rs        # Manifest, History, hash_dir
│   ├── lint.rs           # budget lint used by validate
│   └── builtin.rs        # the compiled-in skills
└── tests/                # 4 integration files + 5 fixtures
```

## error.rs

```rust
pub type Result<T> = std::result::Result<T, SkillError>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillError {
    NotFound { name: String, sources: usize },
    InvalidName { name: String, reason: String },
    Io { path: PathBuf, reason: String },
    Frontmatter { path: PathBuf, reason: String },
    MissingField { path: PathBuf, field: &'static str },
    PathEscape { path: PathBuf },
    Disabled { name: String },
    AlreadyExists { name: String, path: PathBuf },
    MissingDependency { owner: String, name: String },
    CircularDependency { chain: String },
    UntrustedScript { name: String, level: TrustLevel },
    TooLarge { what: String, size: usize, limit: usize },
    MissingResource { name: String, rel: String },
    UpdateConflict { name: String, path: PathBuf },
    InvalidBundle { path: PathBuf, reason: String },
    Install(String),
    Unsupported { what: String },
    Denied { reason: String },
}

impl SkillError { pub fn is_content_error(&self) -> bool; }
```

`CircularDependency` is declared and never constructed.

## frontmatter.rs

```rust
pub enum Yaml { Null, Bool(bool), Int(i64), Str(String), List(Vec<Yaml>), Map(Vec<(String, Yaml)>) }

pub struct Frontmatter {
    pub entries: Vec<(String, Yaml)>,
    pub body: String,
    pub raw: String,
}

impl Frontmatter {
    pub fn parse(text: &str) -> Result<Frontmatter>;
    pub fn get(&self, key: &str) -> Option<&Yaml>;
    pub fn to_yaml(&self) -> String;
    pub fn with(&self, key: &str, value: Yaml) -> Frontmatter;
}

impl Yaml {
    pub fn as_str(&self) -> Option<&str>;
    pub fn as_i64(&self) -> Option<i64>;
    pub fn as_bool(&self) -> Option<bool>;
    pub fn as_list(&self) -> Option<&[Yaml]>;
    pub fn as_map(&self) -> Option<&[(String, Yaml)]>;
    pub fn strings(&self) -> Vec<String>;
    pub fn is_null(&self) -> bool;
}
```

Accepted subset: plain/`'`/`"` scalars with escapes, `|` and `>` blocks with `-`/`+`
chomping, inline `[a, b]`, indented maps and `- item` lists, `#` comments, booleans,
integers, `~`/`null`. Duplicate keys, tabs in indentation, and a top-level sequence are
errors. Unknown keys survive `parse` → `to_yaml`.

`raw` is the text **between** the delimiters. `with()` rebuilds it from `to_yaml()`, so after
a mutation it is the canonical re-emit; never hash `raw`.

## metadata.rs

```rust
pub enum ActivationPolicy { Auto, Suggested, Manual }   // default Suggested

pub struct VikramExtension {
    pub version: Option<String>,
    pub min_vikram: Option<String>,
    pub categories: Vec<String>,
    pub tags: Vec<String>,
    pub requires: Vec<String>,
    pub recommends: Vec<String>,
    pub permissions: Vec<String>,
    pub activation: ActivationPolicy,
    pub author: Option<String>,
    pub source: Option<String>,
    pub tests: Vec<String>,
}

pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub allowed_tools: Vec<String>,
    pub metadata: Vec<(String, String)>,
    pub vikram: VikramExtension,
    pub unknown: Vec<(String, Yaml)>,
}

pub const NAME_MAX: usize = 64;
pub const DESCRIPTION_MAX: usize = 1024;
pub const DESCRIPTION_WARN: usize = 400;

impl SkillMetadata {
    pub fn new(name: &str, description: &str) -> SkillMetadata;
    pub fn from_frontmatter(fm: &Frontmatter, dir_name: &str) -> Result<(SkillMetadata, Vec<String>)>;
    pub fn validate_name(name: &str) -> Result<()>;
    pub fn to_frontmatter(&self, body: &str) -> Frontmatter;
}

impl VikramExtension {
    pub fn dependency_name(spec: &str) -> &str;
    pub fn required_names(&self) -> Vec<String>;
    pub fn is_empty(&self) -> bool;
}
```

Warnings returned by `from_frontmatter`: missing `name`, non-string `name`,
name/directory mismatch, description over 400 bytes, unknown activation policy. Errors:
invalid name, empty description, description over 1024 bytes.

Extension resolution reads the `vikram:` map, with dotted fallbacks from `metadata:` for
`version`, `tags`, `categories`, `activation` and `author`. Per field, the explicit map
wins; there is no union.

`tests` is interpreted by `Manager::validate` as a list of relative paths and each missing
one is a warning. Nothing else reads it.

## skill.rs

```rust
pub struct SkillId(String);      // validated via SkillMetadata::validate_name

pub enum Scope { Persona, Builtin, User, Project, Imported, External }
impl Scope {
    pub fn precedence(self) -> u8;   // 60, 50, 40, 30, 20, 10 in the order above
    pub fn label(self) -> &'static str;
}

pub enum PersonaKind { MainAgent, Agent, Bot }   // folders main-agents, agents, bots

pub enum SkillSource { Builtin, User, Project, Imported, External, Persona { kind, slug } }

pub enum Compat { Native, AgentsSkills, Claude, Codex, OpenCode, Hermes }
impl Compat { pub fn label(self) -> &'static str; }

pub enum TrustLevel { Builtin, Verified, UserTrusted, ProjectTrusted, Community, Untrusted }
impl TrustLevel {
    pub fn label(self) -> &'static str;
    pub fn allows_scripts(self) -> bool;
    pub fn allows_activation(self) -> bool;   // false only for Untrusted
}

pub struct SkillSummary {
    pub name: SkillId,
    pub description: String,
    pub dir: PathBuf,
    pub scope: Scope,
    pub compat: Compat,
    pub trust: TrustLevel,
    pub enabled: bool,
    pub valid: bool,
    pub version: Option<String>,
    pub categories: Vec<String>,
    pub tags: Vec<String>,
    pub source: SkillSource,
}

pub enum ResourceKind { Script, Reference, Asset, Template, AgentConfig, Other }
pub struct Resource { pub rel: String, pub kind: ResourceKind, pub bytes: u64 }

pub struct Skill {
    pub summary: SkillSummary,
    pub metadata: SkillMetadata,
    pub instructions: String,
    pub frontmatter: Frontmatter,
    pub resources: Vec<Resource>,
}
```

## paths.rs

```rust
pub const HOME_ENV: &str = "VIKRAM_HOME";

pub fn home() -> PathBuf;                      // VIKRAM_HOME, $HOME/.vikram, $USERPROFILE/.vikram, ./.vikram
pub fn user_skills_dir() -> PathBuf;           // <home>/skills
pub fn user_skill_dirs() -> Vec<(Scope, Compat, PathBuf)>;
pub fn bundles_dir() -> PathBuf;               // <home>/bundles
pub fn state_dir() -> PathBuf;                 // <home>/skills/.vikram
pub fn disabled_path() -> PathBuf;             // <state_dir>/disabled.json
pub fn history_dir(name: &str) -> PathBuf;     // <state_dir>/history/<name>
pub fn provenance_path() -> PathBuf;           // <state_dir>/provenance.json — nothing writes it
pub fn persona_skill_dirs(home: &Path, slug: &str, kind: PersonaKind) -> Vec<(Scope, Compat, PathBuf)>;
pub fn project_skill_dirs(workspace: &Path) -> Vec<(Scope, Compat, PathBuf)>;
pub fn default_excludes() -> Vec<String>;
pub fn compat_subdirs() -> Vec<String>;
pub fn resolve_within(root: &Path, rel: &str) -> Result<PathBuf>;
pub fn resolve_checked(root: &Path, rel: &str, follow_symlinks: bool) -> Result<PathBuf>;
```

Root orders are in `discovery-and-precedence.md`.

## trust.rs

```rust
pub struct TrustPolicy {
    pub project_trusted: bool,
    pub trusted_sources: Vec<String>,
    pub deny: Vec<String>,
}

impl TrustPolicy {
    pub fn load() -> TrustPolicy;                  // <state_dir>/trust.json
    pub fn load_in(state_dir: &Path) -> TrustPolicy;
    pub fn save(&self) -> Result<()>;
    pub fn save_in(&self, state_dir: &Path) -> Result<()>;
    pub fn level_for(&self, scope: Scope, compat: Compat, dir: &Path) -> TrustLevel;
    pub fn permission_request(name: &SkillId, perm: &str) -> Result<PermissionRequest>;
    pub fn permission_requests(name: &SkillId, perms: &[String]) -> Result<Vec<PermissionRequest>>;
}
```

`level_for` order: deny → Builtin → Persona (compat) → User (compat) → Project (compat +
`project_trusted`) → Imported (`trusted_sources`) → External. Full table in `trust-model.md`.

## discovery.rs

```rust
pub struct DiscoveryOptions {
    pub workspace: Option<PathBuf>,
    pub include_user: bool,        // default true
    pub include_builtin: bool,     // default true
    pub include_compat: bool,      // default true
    pub extra: Vec<(Scope, Compat, PathBuf)>,
    pub max_depth: usize,          // default 3, 0 = unlimited
    pub follow_symlinks: bool,     // default false
    pub exclude: Vec<String>,      // default_excludes()
    pub state_dir: Option<PathBuf>,
    pub trust: Option<TrustPolicy>,
    pub home: Option<PathBuf>,
    pub persona: Option<PersonaSource>,
}

pub struct PersonaSource { pub home: PathBuf, pub kind: PersonaKind, pub slug: String }

pub enum DiagnosticLevel { Info, Warning, Error }
pub struct Diagnostic { pub level: DiagnosticLevel, pub path: PathBuf, pub message: String }

pub struct CatalogStats {
    pub sources: usize, pub dirs_scanned: usize, pub skills: usize,
    pub duplicates: usize, pub invalid: usize, pub disabled: usize,
}

pub struct Catalog {
    pub entries: BTreeMap<SkillId, Vec<SkillSummary>>,   // best first
    pub diagnostics: Vec<Diagnostic>,
    pub stats: CatalogStats,
    // private: policies, disabled_names
}

impl Catalog {
    pub fn discover(opts: &DiscoveryOptions) -> Catalog;
    pub fn for_workspace_and_persona(workspace: &Path, home: &Path, persona: Option<(&str, PersonaKind)>) -> Catalog;
    pub fn resolve(&self, name: &str) -> Option<&SkillSummary>;
    pub fn list(&self) -> Vec<&SkillSummary>;
    pub fn search(&self, query: &str) -> Vec<&SkillSummary>;
    pub fn activation_policy(&self, name: &SkillId) -> ActivationPolicy;
}
```

Rules: a skill is a directory containing `SKILL.md`/`skill.md` within `max_depth`; the
directory name is the identity; an invalid directory name is an `Error` diagnostic and the
directory is skipped; a broken frontmatter is kept with `valid: false`; symlinks are skipped
unless allowed; a corrupt `disabled.json` disables everything.

## loader.rs

```rust
pub struct Budget {
    pub catalog_bytes: usize,       // 16_000
    pub instruction_bytes: usize,   // 24_000
    pub total_skill_bytes: usize,   // 48_000
    pub resource_bytes: usize,      // 12_000
    pub max_resources: usize,       // 32
}

pub struct LoadedSkill {
    pub skill: Skill,
    pub instructions: String,
    pub truncated: bool,
    pub instructions_bytes: usize,
    pub omitted: Vec<String>,
}

pub struct Loader { pub budget: Budget }
impl Loader {
    pub fn new(budget: Budget) -> Loader;
    pub fn load(&self, summary: &SkillSummary) -> Result<LoadedSkill>;
    pub fn read_resource(&self, skill: &Skill, rel: &str) -> Result<String>;
    pub fn catalog_listing(&self, summaries: &[&SkillSummary]) -> (String, bool);
}
```

Truncation markers are literal: `… (truncated at N bytes; read <notice> for the rest)` and
`… (catalog truncated at N bytes)`.

## activation.rs

```rust
pub enum ActivationSource { Explicit, Automatic, Bundle(String), Role(String), Pinned }

pub struct Activation {
    pub name: SkillId, pub source: ActivationSource, pub reason: String,
    pub at_ms: u64, pub agent: Option<String>, pub scope: Scope,
    pub loaded_resources: Vec<String>,
}

pub struct ActivationSet { pub active: Vec<Activation> }

pub struct SelectionInput<'a> {
    pub task: &'a str,
    pub project: Option<&'a str>,
    pub agent_role: Option<&'a str>,
    pub pinned: Vec<SkillId>,
    pub exclude: Vec<SkillId>,
    pub limit: usize,               // default 3, 0 means default
}

pub struct Selection { pub name: SkillId, pub score: f32, pub reason: String }
pub struct Selector { pub min_score: f32 }   // default 1.0

impl Selector {
    pub fn new(min_score: f32) -> Selector;
    pub fn select(&self, catalog: &Catalog, input: &SelectionInput<'_>) -> Vec<Selection>;
}
```

Scoring and filters are in `activation-selectors.md`. **No caller outside the crate uses
these types**; the runtime does not run the selector.

## manager.rs

```rust
pub struct Manager { pub root: PathBuf }     // default root = user_skills_dir()
impl Manager {
    pub fn new() -> Manager;
    pub fn at(root: PathBuf) -> Manager;
    pub fn create(&self, name: &str, description: &str, body: &str) -> Result<PathBuf>;
    pub fn create_from(&self, name: &str, source_dir: &Path) -> Result<PathBuf>;
    pub fn edit(&self, name: &str, body: &str) -> Result<()>;
    pub fn delete(&self, name: &str) -> Result<()>;
    pub fn enable(&self, name: &str) -> Result<()>;
    pub fn disable(&self, name: &str) -> Result<()>;
    pub fn duplicate(&self, name: &str, as_name: &str) -> Result<PathBuf>;
    pub fn export(&self, name: &str, dest: &Path) -> Result<PathBuf>;
    pub fn import(&self, src: &Path) -> Result<SkillId>;
    pub fn validate(&self, dir: &Path) -> Result<Vec<Diagnostic>>;
}
```

Mutations are staged and renamed. `delete` moves to `<root>/.vikram/trash/`. `create`,
`create_from`, `duplicate`, `import` and `export` refuse an existing target with
`AlreadyExists`. `validate` runs frontmatter validation, the `tests` path check and the lint
budget checks.

## bundle.rs

```rust
pub struct Bundle {
    pub name: String, pub description: String,
    pub skills: Vec<SkillId>, pub optional: Vec<SkillId>, pub path: PathBuf,
}
pub struct BundleIndex { pub bundles: BTreeMap<String, Bundle>, pub diagnostics: Vec<Diagnostic> }

impl BundleIndex {
    pub fn load() -> BundleIndex;                          // <home>/bundles/*.{yaml,yml,json}
    pub fn load_in(dir: &Path) -> BundleIndex;
    pub fn resolve(&self, name: &str) -> Result<Vec<SkillId>>;
    pub fn resolve_in(&self, name: &str, catalog: &Catalog) -> Result<Vec<SkillId>>;
}
```

## install.rs

```rust
pub enum InstallSource {
    Directory(PathBuf),
    Git { url: String, rev: Option<String>, subdir: Option<String> },
}
pub struct InstallOutcome {
    pub name: SkillId, pub path: PathBuf, pub source: String,
    pub rev: Option<String>, pub content_hash: String, pub replaced: bool,
}
pub struct Installer { pub manager: Manager, pub allow_network: bool }
impl Installer {
    pub fn new(manager: Manager) -> Installer;
    pub fn install(&self, source: &InstallSource) -> Result<InstallOutcome>;
}
```

`Installer::new` sets `allow_network = false`. Git clones with `--depth 1 --branch <rev>`
and `GIT_TERMINAL_PROMPT=0` into `<state_dir>/staging`. An existing target is moved to trash
and `replaced` is true. A manifest and snapshot are recorded.

## history.rs

```rust
pub const HISTORY_KEEP: usize = 20;

pub struct Manifest {
    pub name: SkillId, pub version: Option<String>, pub content_hash: String,
    pub source: Option<String>, pub rev: Option<String>, pub installed_ms: u64,
    pub files: Vec<(String, String)>,
}
pub struct History { pub name: SkillId /* entries and state_dir are private */ }

pub fn hash_dir(dir: &Path) -> Result<String>;    // FNV-1a 64, 16 lowercase hex

impl History {
    pub fn load(name: &SkillId) -> Result<History>;
    pub fn load_in(state_dir: &Path, name: &SkillId) -> Result<History>;
    pub fn entries(&self) -> &[Manifest];
    pub fn record(&self, manifest: Manifest) -> Result<()>;
    pub fn latest(&self) -> Option<Manifest>;
    pub fn previous(&self) -> Option<&Manifest>;
    pub fn detect_local_changes(&self, dir: &Path) -> Result<bool>;
    pub fn snapshot(&self, dir: &Path, at_ms: u64) -> Result<Vec<(String, String)>>;
    pub fn rollback(&self, dir: &Path) -> Result<Manifest>;
}
```

## Re-exports (`lib.rs`)

`Activation`, `ActivationSet`, `ActivationSource`, `Selection`, `SelectionInput`,
`Selector`, `Bundle`, `BundleIndex`, `Catalog`, `CatalogStats`, `Diagnostic`,
`DiagnosticLevel`, `DiscoveryOptions`, `PersonaSource`, `Result`, `SkillError`,
`Frontmatter`, `Yaml`, `History`, `Manifest`, `hash_dir`, `InstallOutcome`, `InstallSource`,
`Installer`, `LintIssue`, `REFERENCE_SPRAWL`, `Severity`, `SkillLint`, `lint`, `lint_parts`,
`Budget`, `LoadedSkill`, `Loader`, `Manager`, `ActivationPolicy`,
`DESCRIPTION_MAX`, `NAME_MAX`, `SkillMetadata`, `VikramExtension`, `bundles_dir`,
`disabled_path`, `history_dir`, `home`, `persona_skill_dirs`, `project_skill_dirs`,
`provenance_path`, `resolve_within`, `state_dir`, `user_skill_dirs`, `user_skills_dir`,
`Compat`, `PersonaKind`, `Resource`, `ResourceKind`, `Scope`, `Skill`, `SkillId`,
`SkillSource`, `SkillSummary`, `TrustLevel`, `TrustPolicy`.

`paths::resolve_checked`, `paths::default_excludes`, `paths::compat_subdirs` and
`paths::HOME_ENV` are public in the `paths` module but not re-exported at the crate root.

## Non-negotiables

1. No `unwrap`/`expect`/`panic!`/`todo!` outside `#[cfg(test)]`; `lib.rs` denies them, and
   `Cargo.toml` sets `unsafe_code = "forbid"`.
2. No third-party dependency beyond serde, serde_json, thiserror (dev: tempfile). Hashing is
   FNV-1a in-tree.
3. Every module has `#[cfg(test)] mod tests`.
4. `cargo test -p vikram-skills` and
   `cargo clippy -p vikram-skills --all-targets -- -D warnings` pass before "done".

## Resolutions — contract intent vs code

The earlier Resolutions (R1–R9) described decisions taken before implementation. This table
records what the code actually does, so the two cannot be read as contradictory.

| Was | Code today |
| - | - |
| R1 `raw` is the inner block | true; `with()` makes it the canonical re-emit |
| R2 extra items promoted to contract | true for `as_i64`, `is_null`, `is_content_error`, `user_skill_dirs`; `Diagnostic::new` stayed `pub(crate)` |
| R3 permission based, then Builtin, compat never changes the level | **not as written**. Deny is first, but compat does change the level: non-native → `Community` for Persona/User/Project |
| R3 deny entries: source id, canonical path, name | **not as written**. No source-id form; matching is name / exact path / `<path>/<entry>` suffix / raw string prefix |
| R4 mismatch warns, install prevents it | true |
| R5 `<home>/skills/imported` root, `provenance.json` written by import | **not implemented**. No such root; no provenance writer; `import` targets the user root |
| R6 `allowed-tools`/`allowed_tools`, `min_vikram`/`min-vikram` aliases | true |
| R7 `Yaml::strings` map arm | true |
| R8 warnings for non-scalar `metadata`, unknown `vikram:` keys, tag union | **not implemented**. No warnings, no union; the explicit `vikram:` field wins |
| R9 code changes to match | partly; the four gaps are R3's wording, R5, R8 |


## Unified OS skill service (v2 path)

`crates/vikram-os/src/skills_service.rs` is the single active skill service.
It merges filesystem discovery (workspace and home skill directories, using the
`vikram-skills` catalog/trust/budgets) with plugin-registered skills from v2
plugins (`SkillService::new(workspace, home, plugin_host)`).

- Refresh and file watching: `SkillService::refresh` rescans; `spawn_watcher`
  polls file fingerprints and refreshes on change. `SkillsDiffHook` (a
  `LoopHook`) injects a compact available-skills list on the first step of a
  session and afterwards only added/changed/removed entries.
- Skill loading is fail-closed: quarantined or untrusted skills never appear in
  prompt notes or tool output. `SkillService::load` applies the
  `vikram_skills::Budget` byte cap and returns content plus the skill's file
  list.
- `skill` tool (`crates/vikram-os/src/skills_service.rs::SkillTool`): input
  `id` (or alias `name`), optional `file`, or `uri: skill://<id>/<file>`.
  Address resolution is path-safe (no `..`/absolute escapes, must stay inside
  the skill directory). Returns JSON `{id, content, files}`. It is registered
  deferred with source tag `Skill`; `skills.list` / `skills.read` keep working
  for filesystem skills as aliases.
- MCP-served skills are not bridged yet (documented gap).
