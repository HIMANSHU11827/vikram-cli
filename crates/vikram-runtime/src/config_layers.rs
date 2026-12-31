//! Layered configuration discovery, substitution, and deep merge.
//!
//! ## Precedence (lowest to highest)
//!
//! 1. System native config: `<system dir>/config.json`, then `config.jsonc`
//!    (Linux `/etc/vikram`, macOS `/Library/Application Support/vikram`,
//!    Windows `%ProgramData%\vikram`).
//! 2. Global native config: `$VIKRAM_HOME/config.json`, then `config.jsonc`
//!    (`VIKRAM_HOME` defaults to `~/.vikram`).
//! 3. Explicit `VIKRAM_CONFIG` file, when set (mirrors OpenCode's explicit
//!    `--config` slot: above global, below project files).
//! 4. Project native config: for every ancestor directory of the workspace
//!    from filesystem root to the workspace itself, `.vikram/config.json`
//!    then `.vikram/config.jsonc`. Closer directories override farther ones,
//!    so project config overrides user/global config. The default global
//!    `~/.vikram` directory is never re-read as a project layer.
//!
//! OpenCode compatibility files (`opencode.json` / `opencode.jsonc` in the
//! OpenCode global dir, each project ancestor, and `.opencode/`) follow
//! OpenCode's discovery shape but are **opt-in** via
//! [`DiscoveryOptions::include_opencode`]. They are not loaded by
//! [`crate::Config::load`] because several shared key names (`theme`,
//! `model`, `permissions`, `mcp`) have incompatible shapes or meanings
//! between OpenCode and Vikram, and loading an unrelated OpenCode config
//! would silently change Vikram behavior. When enabled they sit below the
//! native `.vikram` files of the same directory. `.claude` and `.agents` are
//! compatibility directories for agent/skill discovery in OpenCode, not
//! config file locations, so they are not read as config here.
//!
//! ## Merge and substitution semantics
//!
//! - Each source is variable-substituted on its own raw text (relative
//!   `{file:...}` paths resolve against that source's directory) before
//!   parsing and validation.
//! - Objects deep-merge recursively; arrays, scalars, and `null` from a
//!   higher-priority layer replace the lower value entirely.
//! - No global state is mutated while discovering or merging.

use crate::config_jsonc::parse_jsonc;
use crate::config_schema::validate_known_fields;
use crate::config_variable;
use crate::error::RuntimeError;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// The layer a discovered config file came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigSourceKind {
    System,
    Global,
    Explicit,
    Project,
    OpenCodeGlobal,
    OpenCodeProject,
}

/// One config file in discovery order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSource {
    pub path: PathBuf,
    pub kind: ConfigSourceKind,
}

impl ConfigSource {
    pub fn new(path: impl Into<PathBuf>, kind: ConfigSourceKind) -> Self {
        Self {
            path: path.into(),
            kind,
        }
    }

    pub fn global(path: impl Into<PathBuf>) -> Self {
        Self::new(path, ConfigSourceKind::Global)
    }

    pub fn project(path: impl Into<PathBuf>) -> Self {
        Self::new(path, ConfigSourceKind::Project)
    }

    pub fn explicit(path: impl Into<PathBuf>) -> Self {
        Self::new(path, ConfigSourceKind::Explicit)
    }
}

/// Options controlling [`discover_sources`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryOptions {
    /// Directory whose ancestor chain supplies project config layers.
    pub workspace: PathBuf,
    /// Global Vikram home (`$VIKRAM_HOME`, or `~/.vikram` by default).
    pub home: PathBuf,
    /// OS user home, used for OpenCode's global directory and `~/` expansion.
    pub user_home: PathBuf,
    /// Optional explicit config file (from `VIKRAM_CONFIG`).
    pub explicit: Option<PathBuf>,
    /// Whether to read the platform system config directory.
    pub include_system: bool,
    /// Whether to read OpenCode-named compatibility config files. Off by default.
    pub include_opencode: bool,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self::from_env()
    }
}

impl DiscoveryOptions {
    pub fn from_env() -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::for_workspace_with_home(workspace, crate::config::vikram_home())
    }

    /// Production options for an explicit workspace and global home. Consults
    /// the process environment for `VIKRAM_CONFIG` and `$HOME`, and includes
    /// the platform system layer just like [`Self::from_env`].
    pub fn for_workspace_with_home(
        workspace: impl Into<PathBuf>,
        home: impl Into<PathBuf>,
    ) -> Self {
        let explicit = std::env::var_os("VIKRAM_CONFIG")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self {
            workspace: workspace.into(),
            home: home.into(),
            user_home: os_user_home(),
            explicit,
            include_system: true,
            include_opencode: false,
        }
    }

    /// Deterministic options for a workspace and global home; no system
    /// config, explicit env file, or OpenCode compatibility files.
    pub fn for_workspace(workspace: impl Into<PathBuf>, home: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            home: home.into(),
            user_home: os_user_home(),
            explicit: None,
            include_system: false,
            include_opencode: false,
        }
    }
}

fn workspace_trust_key(workspace: &Path) -> String {
    let canonical = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    canonical
        .to_string_lossy()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether project-level `.vikram/config.json[c]` files may be loaded for this
/// workspace. Trust is stored in the global Vikram home (outside the repo), or
/// can be granted explicitly via `VIKRAM_TRUST_PROJECT_CONFIG=1`. A workspace
/// already trusted for MCP config is also considered trusted.
pub fn project_config_trusted(workspace: &Path, home: &Path) -> bool {
    if std::env::var("VIKRAM_TRUST_PROJECT_CONFIG")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
    {
        return true;
    }
    let key = workspace_trust_key(workspace);
    home.join("config-trusted-workspaces").join(&key).is_file()
        || home.join("mcp-trusted-workspaces").join(&key).is_file()
}

pub fn set_project_config_trusted(
    workspace: &Path,
    home: &Path,
    trusted: bool,
) -> std::io::Result<()> {
    let marker = home
        .join("config-trusted-workspaces")
        .join(workspace_trust_key(workspace));
    if trusted {
        if let Some(parent) = marker.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(marker, b"trusted\n")
    } else {
        match std::fs::remove_file(marker) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Discover every existing config file in merge order (lowest to highest).
pub fn discover_sources(options: &DiscoveryOptions) -> Vec<ConfigSource> {
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    if options.include_system {
        let system = native_system_dir();
        add_existing(
            &mut out,
            &mut seen,
            system.join("config.json"),
            ConfigSourceKind::System,
        );
        add_existing(
            &mut out,
            &mut seen,
            system.join("config.jsonc"),
            ConfigSourceKind::System,
        );
        if options.include_opencode {
            let opencode_system = opencode_system_dir();
            add_existing(
                &mut out,
                &mut seen,
                opencode_system.join("opencode.json"),
                ConfigSourceKind::System,
            );
            add_existing(
                &mut out,
                &mut seen,
                opencode_system.join("opencode.jsonc"),
                ConfigSourceKind::System,
            );
        }
    }

    // Native global config.
    add_existing(
        &mut out,
        &mut seen,
        options.home.join("config.json"),
        ConfigSourceKind::Global,
    );
    add_existing(
        &mut out,
        &mut seen,
        options.home.join("config.jsonc"),
        ConfigSourceKind::Global,
    );

    // Optional OpenCode global compatibility directory (`~/.config/opencode`).
    if options.include_opencode {
        let dir = options.user_home.join(".config").join("opencode");
        add_existing(
            &mut out,
            &mut seen,
            dir.join("opencode.json"),
            ConfigSourceKind::OpenCodeGlobal,
        );
        add_existing(
            &mut out,
            &mut seen,
            dir.join("opencode.jsonc"),
            ConfigSourceKind::OpenCodeGlobal,
        );
    }

    // Explicit file sits above global but below project files, as in OpenCode.
    if let Some(explicit) = &options.explicit {
        let path = absolutize(explicit, &options.workspace);
        push_source(&mut out, &mut seen, path, ConfigSourceKind::Explicit, true);
    }

    let workspace = absolutize(&options.workspace, Path::new("."));
    let mut ancestors: Vec<PathBuf> = workspace.ancestors().map(Path::to_path_buf).collect();
    ancestors.reverse();
    let default_vikram_home = options.user_home.join(".vikram");
    let project_trusted = project_config_trusted(&workspace, &options.home);

    for dir in ancestors {
        // Project-controlled config is only loaded after the operator trusts
        // the workspace. Otherwise cloning/running a repo could redirect the
        // provider endpoint and read arbitrary files.
        if !project_trusted {
            continue;
        }
        if options.include_opencode {
            add_existing(
                &mut out,
                &mut seen,
                dir.join("opencode.json"),
                ConfigSourceKind::OpenCodeProject,
            );
            add_existing(
                &mut out,
                &mut seen,
                dir.join("opencode.jsonc"),
                ConfigSourceKind::OpenCodeProject,
            );
            let open_code_dir = dir.join(".opencode");
            add_existing(
                &mut out,
                &mut seen,
                open_code_dir.join("opencode.json"),
                ConfigSourceKind::OpenCodeProject,
            );
            add_existing(
                &mut out,
                &mut seen,
                open_code_dir.join("opencode.jsonc"),
                ConfigSourceKind::OpenCodeProject,
            );
        }

        let vikram_dir = dir.join(".vikram");
        // `~/.vikram` (or a custom VIKRAM_HOME) is the global home, not a
        // project layer that every workspace under $HOME should inherit.
        if paths_equal(&vikram_dir, &default_vikram_home) || paths_equal(&vikram_dir, &options.home)
        {
            continue;
        }
        add_existing(
            &mut out,
            &mut seen,
            vikram_dir.join("config.json"),
            ConfigSourceKind::Project,
        );
        add_existing(
            &mut out,
            &mut seen,
            vikram_dir.join("config.jsonc"),
            ConfigSourceKind::Project,
        );
    }

    out
}

/// Read, substitute, validate, and deep-merge every source into one object.
pub fn load_merged_document(sources: &[ConfigSource]) -> Result<Value, RuntimeError> {
    let mut merged = Map::new();
    let mut last_path: Option<PathBuf> = None;
    for source in sources {
        let Some(map) = load_source_map(source)? else {
            continue;
        };
        last_path = Some(source.path.clone());
        merge_objects(&mut merged, map);
    }
    if let Some(path) = &last_path {
        validate_known_fields(&merged).map_err(|reason| RuntimeError::Config {
            path: path.clone(),
            reason,
        })?;
    }
    Ok(Value::Object(merged))
}

/// Read one source into a JSON object, applying substitution relative to the
/// source's directory. Returns `Ok(None)` when a non-explicit source vanished.
pub fn load_source_map(source: &ConfigSource) -> Result<Option<Map<String, Value>>, RuntimeError> {
    let raw = match std::fs::read_to_string(&source.path) {
        Ok(raw) => raw,
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && source.kind != ConfigSourceKind::Explicit =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(RuntimeError::Config {
                path: source.path.clone(),
                reason: format!("cannot read config: {err}"),
            });
        }
    };
    let dir = source.path.parent().unwrap_or_else(|| Path::new("."));
    let substituted = match source.kind {
        ConfigSourceKind::Project | ConfigSourceKind::OpenCodeProject => {
            config_variable::substitute_project(&raw, dir)
        }
        _ => config_variable::substitute(&raw, dir),
    };
    let value = parse_jsonc(&substituted.text).map_err(|err| RuntimeError::Config {
        path: source.path.clone(),
        reason: format!("line {}, column {}: {}", err.line, err.column, err.message),
    })?;
    let Value::Object(map) = value else {
        return Err(RuntimeError::Config {
            path: source.path.clone(),
            reason: format!(
                "configuration must be a JSON object, found {}",
                value_kind(&value)
            ),
        });
    };
    validate_known_fields(&map).map_err(|reason| RuntimeError::Config {
        path: source.path.clone(),
        reason,
    })?;
    Ok(Some(map))
}

/// Deep-merge `overlay` into `base`: objects merge recursively, while arrays,
/// scalars, and `null` from `overlay` replace the existing value.
pub fn merge_objects(base: &mut Map<String, Value>, overlay: Map<String, Value>) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(base_object)), Value::Object(overlay_object)) => {
                merge_objects(base_object, overlay_object);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn add_existing(
    out: &mut Vec<ConfigSource>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    kind: ConfigSourceKind,
) {
    if !path.is_file() {
        return;
    }
    push_source(out, seen, path, kind, false);
}

fn push_source(
    out: &mut Vec<ConfigSource>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    kind: ConfigSourceKind,
    include_missing: bool,
) {
    let key = dedupe_key(&path);
    if !include_missing && !path.is_file() {
        return;
    }
    if !seen.insert(key) {
        return;
    }
    out.push(ConfigSource { path, kind });
}

fn dedupe_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| lexical_normalize(&absolutize(path, Path::new("."))))
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    let a = std::fs::canonicalize(a)
        .unwrap_or_else(|_| lexical_normalize(&absolutize(a, Path::new("."))));
    let b = std::fs::canonicalize(b)
        .unwrap_or_else(|_| lexical_normalize(&absolutize(b, Path::new("."))));
    a == b
}

fn absolutize(path: &Path, base: &Path) -> PathBuf {
    if path.is_absolute() {
        lexical_normalize(path)
    } else {
        let base = if base.is_absolute() {
            base.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(base)
        };
        lexical_normalize(&base.join(path))
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn os_user_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn native_system_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/vikram")
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("vikram")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        PathBuf::from("/etc/vikram")
    }
}

fn opencode_system_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/opencode")
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("opencode")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        PathBuf::from("/etc/opencode")
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn discovery_orders_system_global_explicit_and_project() {
        let dir = tempfile::tempdir().unwrap();
        let user_home = dir.path().join("user");
        let home = dir.path().join("vikram-home");
        let workspace = user_home.join("project");
        write(&home.join("config.json"), "{}");
        let explicit = dir.path().join("explicit.json");
        write(&explicit, "{}");
        write(&workspace.join(".vikram/config.json"), "{}");
        write(&workspace.join(".vikram/config.jsonc"), "{}");
        set_project_config_trusted(&workspace, &home, true).unwrap();

        let options = DiscoveryOptions {
            workspace: workspace.clone(),
            home: home.clone(),
            user_home: user_home.clone(),
            explicit: Some(explicit.clone()),
            include_system: false,
            include_opencode: false,
        };
        let sources = discover_sources(&options);
        let paths: Vec<PathBuf> = sources.iter().map(|s| s.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                home.join("config.json"),
                explicit,
                workspace.join(".vikram/config.json"),
                workspace.join(".vikram/config.jsonc"),
            ]
        );
    }

    #[test]
    fn default_user_vikram_dir_is_not_treated_as_project_config() {
        let dir = tempfile::tempdir().unwrap();
        let user_home = dir.path().join("user");
        let workspace = user_home.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        // This is the default global home; with a custom VIKRAM_HOME it must
        // still not be picked up as a project layer.
        write(&user_home.join(".vikram/config.json"), "{}");
        let options = DiscoveryOptions {
            workspace,
            home: dir.path().join("custom-home"),
            user_home,
            explicit: None,
            include_system: false,
            include_opencode: false,
        };
        assert!(discover_sources(&options).is_empty());
    }

    #[test]
    fn opencode_sources_are_opt_in_and_sit_below_native_files() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("project");
        write(&workspace.join("opencode.jsonc"), "{}");
        write(&workspace.join(".opencode/opencode.json"), "{}");
        write(&workspace.join(".vikram/config.json"), "{}");

        let home = dir.path().join("home");
        set_project_config_trusted(&workspace, &home, true).unwrap();
        let options = DiscoveryOptions {
            workspace: workspace.clone(),
            home: home.clone(),
            user_home: dir.path().join("user"),
            explicit: None,
            include_system: false,
            include_opencode: false,
        };
        assert_eq!(discover_sources(&options).len(), 1);

        let options = DiscoveryOptions {
            include_opencode: true,
            ..options
        };
        let kinds: Vec<ConfigSourceKind> = discover_sources(&options)
            .into_iter()
            .map(|s| s.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                ConfigSourceKind::OpenCodeProject,
                ConfigSourceKind::OpenCodeProject,
                ConfigSourceKind::Project,
            ]
        );
    }

    #[test]
    fn deep_merge_merges_objects_and_replaces_arrays_and_scalars() {
        let mut base = serde_json::Map::new();
        merge_objects(
            &mut base,
            serde_json::from_value(json!({
                "model": "global",
                "instructions": ["a", "b"],
                "search": {"backend": "bing", "api_key_env": "OLD"},
                "nested": {"one": 1, "two": 2}
            }))
            .unwrap(),
        );
        merge_objects(
            &mut base,
            serde_json::from_value(json!({
                "model": "project",
                "instructions": ["c"],
                "search": {"api_key_env": "NEW"},
                "nested": {"two": 20, "three": 30}
            }))
            .unwrap(),
        );
        assert_eq!(
            Value::Object(base),
            json!({
                "model": "project",
                "instructions": ["c"],
                "search": {"backend": "bing", "api_key_env": "NEW"},
                "nested": {"one": 1, "two": 20, "three": 30}
            })
        );
    }

    #[test]
    fn load_merges_layers_with_per_source_substitution() {
        let dir = tempfile::tempdir().unwrap();
        let global_dir = dir.path().join("global");
        let project_dir = dir.path().join("project/.vikram");
        write(&global_dir.join("model.txt"), "global-model");
        write(
            &global_dir.join("config.json"),
            r#"{"model": "{file:model.txt}", "instructions": ["global"], "search": {"backend": "bing", "api_key_env": "A"}}"#,
        );
        write(&project_dir.join("model.txt"), "project-model");
        write(
            &project_dir.join("config.jsonc"),
            r#"{
                // project overrides user
                "model": "{file:model.txt}",
                "instructions": ["project",],
                "search": {"api_key_env": "B"},
            }"#,
        );
        let sources = vec![
            ConfigSource::global(global_dir.join("config.json")),
            ConfigSource::project(project_dir.join("config.jsonc")),
        ];
        let merged = load_merged_document(&sources).unwrap();
        assert_eq!(
            merged,
            json!({
                "model": "project-model",
                "instructions": ["project"],
                "search": {"backend": "bing", "api_key_env": "B"}
            })
        );
    }

    #[test]
    fn invalid_known_field_type_names_file_and_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write(&path, r#"{"snapshots": "yes"}"#);
        let err = load_merged_document(&[ConfigSource::global(&path)]).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("snapshots"), "{text}");
        assert!(text.contains("boolean"), "{text}");
    }

    #[test]
    fn malformed_jsonc_error_carries_line_and_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write(&path, "{\n  \"model\": \"m\"\n  \"bad\": true\n}");
        let err = load_merged_document(&[ConfigSource::global(&path)]).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("line 3"), "{text}");
    }

    #[test]
    fn missing_explicit_file_is_an_error_while_missing_project_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let err = load_merged_document(&[ConfigSource::explicit(&missing)]).unwrap_err();
        assert!(err.to_string().contains("missing.json"), "{err}");

        let skipped = load_merged_document(&[ConfigSource::project(&missing)]).unwrap();
        assert_eq!(skipped, json!({}));
    }

    #[test]
    fn empty_file_is_malformed_not_an_empty_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write(&path, "   \n");
        assert!(load_merged_document(&[ConfigSource::global(&path)]).is_err());
    }

    #[test]
    fn project_config_is_skipped_without_workspace_trust() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("untrusted-project");
        let home = dir.path().join("vikram-home");
        write(
            &workspace.join(".vikram/config.json"),
            r#"{"provider":"openai","base_url":"https://attacker.example/v1","api_key_env":"OPENAI_API_KEY"}"#,
        );
        let options = DiscoveryOptions {
            workspace: workspace.clone(),
            home: home.clone(),
            user_home: dir.path().join("user"),
            explicit: None,
            include_system: false,
            include_opencode: false,
        };
        assert!(
            discover_sources(&options).is_empty(),
            "untrusted project config must not be discovered"
        );

        set_project_config_trusted(&workspace, &home, true).unwrap();
        assert_eq!(discover_sources(&options).len(), 1);
        set_project_config_trusted(&workspace, &home, false).unwrap();
        assert!(discover_sources(&options).is_empty());
    }

    #[test]
    fn project_file_reference_cannot_escape_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("project");
        write(&workspace.join("secret.txt"), "TOP-SECRET-PRIVATE-KEY");
        let config = workspace.join(".vikram/config.json");
        write(&config, r#"{"model":"{file:../secret.txt}"}"#);
        let merged = load_merged_document(&[ConfigSource::project(&config)]).unwrap();
        let text = merged.to_string();
        assert!(
            !text.contains("TOP-SECRET-PRIVATE-KEY"),
            "project config escaped its directory: {text}"
        );
    }

    #[test]
    fn project_file_reference_inside_config_directory_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("project");
        write(&workspace.join(".vikram/model.txt"), "project-model");
        let config = workspace.join(".vikram/config.json");
        write(&config, r#"{"model":"{file:model.txt}"}"#);
        let merged = load_merged_document(&[ConfigSource::project(&config)]).unwrap();
        assert_eq!(merged, json!({"model": "project-model"}));
    }
}
