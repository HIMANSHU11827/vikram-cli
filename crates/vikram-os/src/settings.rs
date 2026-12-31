//! Durable home settings stored in `$VIKRAM_HOME/config.json`.
//!
//! The confinement mode decides what every shell command, git call, test run, language
//! server, and MCP server is allowed to touch, so it is treated as a setting the operator
//! must consciously make:
//!
//! 1. **asked once** — `vikram setup` (or `init`), or the first run that would execute
//!    commands;
//! 2. **persisted** — so the answer survives restarts instead of resetting to a default;
//! 3. **switchable** — `vikram config set confinement <none|sandbox|docker>` any time;
//!
//! The permission posture — whether an action is put to the operator before it runs — gets
//! exactly the same treatment under its own key. The two axes are independent: neither
//! answer is ever derived from the other.
//! 4. **never silently defaulted when asking was possible** — a non-interactive run states
//!    which default it used and how to change it.
//!
//! Writers here preserve keys they do not own. The provider catalog stores `provider`,
//! `provider_id`, `base_url`, `api_key_env`, and `model` in the same object, so a blind
//! overwrite would reset the provider every time the confinement mode changed.

use crate::runtime::{parse_confinement, parse_sandbox_profile};
use serde_json::{Map, Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use vikram_loop::{PermissionPosture, ReasoningMode};
use vikram_runtime::config::normalize_config_document;
use vikram_runtime::config_jsonc::parse_jsonc;
use vikram_runtime::config_layers::{
    ConfigSource, DiscoveryOptions, discover_sources, load_merged_document,
};
use vikram_runtime::config_schema::validate_known_fields;
use vikram_sandbox::ConfinementMode;

/// Key holding the confinement mode in `config.json`.
pub const CONFINEMENT_KEY: &str = "confinement";

/// Key holding the sandbox profile (`off` | `build` | `strict`) in `config.json`.
pub const SANDBOX_KEY: &str = "sandbox";

/// Environment override, consulted after `--confinement` and before `config.json`.
pub const CONFINEMENT_ENV: &str = "VIKRAM_CONFINEMENT";

/// Key holding the permission posture in `config.json`.
pub const PERMISSIONS_KEY: &str = "permission_posture";

/// Legacy key that used to hold the posture string; now OpenCode's ordered
/// permission rules array. Kept for read/write compatibility.
const LEGACY_PERMISSIONS_KEY: &str = "permissions";

/// Key holding the thinking / reasoning effort in `config.json`.
pub const THINKING_KEY: &str = "thinking";

/// Environment override for the posture, consulted after `--permissions`.
pub const PERMISSIONS_ENV: &str = "VIKRAM_PERMISSIONS";

/// The keys `vikram config set` will write. Anything else is a typo, not an extension point.
pub const KNOWN_KEYS: &[&str] = &[
    CONFINEMENT_KEY,
    SANDBOX_KEY,
    PERMISSIONS_KEY,
    THINKING_KEY,
    LEGACY_PERMISSIONS_KEY,
    "permission",
    "agents",
    "commands",
    "instructions",
    "skills",
    "formatter",
    "lsp",
    "snapshots",
    "watcher",
    "worktree",
    "websearch",
    "compaction",
    "provider",
    "provider_id",
    "base_url",
    "api_key_env",
    "model",
    "pricing",
    "context_window",
];

/// String-valued settings accepted as a raw command-line string.
const STRING_KEYS: &[&str] = &[
    "provider",
    "provider_id",
    "base_url",
    "api_key_env",
    "model",
    PERMISSIONS_KEY,
];

/// Structured settings that must be valid JSON and pass runtime schema validation.
const JSON_KEYS: &[&str] = &[
    "permission",
    LEGACY_PERMISSIONS_KEY,
    "agents",
    "commands",
    "instructions",
    "skills",
    "formatter",
    "lsp",
    "snapshots",
    "watcher",
    "worktree",
    "websearch",
    "compaction",
    "pricing",
    "context_window",
];

/// Default context window shown by TUI/sidebar when `context_window` is not configured.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

/// Reads the normalized `pricing` map from `config.json`.
///
/// Malformed or negative entries are skipped by [`vikram_kernel::parse_pricing_map`] so a bad
/// entry leaves its model unpriced rather than silently free.
pub fn pricing(
    home: &Path,
) -> Result<std::collections::HashMap<String, vikram_kernel::TokenPrice>, String> {
    let doc = read_document(home)?;
    Ok(vikram_kernel::parse_pricing_map(doc.get("pricing")))
}

/// Reads the configured active model name, if one is stored in `config.json`.
pub fn configured_model(home: &Path) -> Result<Option<String>, String> {
    let doc = read_document(home)?;
    Ok(doc
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned))
}

/// Reads the configured context window in tokens (default [`DEFAULT_CONTEXT_WINDOW`]).
pub fn context_window(home: &Path) -> Result<u64, String> {
    let doc = read_document(home)?;
    Ok(doc
        .get("context_window")
        .and_then(Value::as_u64)
        .filter(|window| *window > 0)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW))
}

/// Every posture name, for error messages.
const POSTURE_NAMES: &str = "ask|accept edit|plan|auto|unattended|bypass|allow list";

/// Whether the Docker backend exists in this build.
///
/// Offering a mode that cannot run would be a lie, and selecting it would fail closed in a
/// way the operator cannot fix. Flip this to `true` in the same commit that lands the
/// container backend.
pub const DOCKER_IMPLEMENTED: bool = false;

/// Where the effective confinement mode came from.
///
/// Surfaced so a user can tell "I chose this" from "this is the built-in default".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `--confinement <mode>` on the command line.
    Flag,
    /// `VIKRAM_CONFINEMENT` in the environment.
    Env,
    /// `confinement` in `$VIKRAM_HOME/config.json`.
    Config,
    /// Answered at the one-time prompt and saved.
    Prompt,
    /// Nothing was configured, so the safe built-in default applies.
    Default,
}

impl Source {
    pub fn label(self, flag: &'static str, env: &'static str) -> &'static str {
        match self {
            Source::Flag => flag,
            Source::Env => env,
            Source::Config => "config.json",
            Source::Prompt => "your answer (saved to config.json)",
            Source::Default => "built-in default",
        }
    }
}

/// The mode this process will use, and the reason it is that mode.
#[derive(Clone, Copy, Debug)]
pub struct Resolution {
    pub mode: ConfinementMode,
    pub source: Source,
}

pub fn config_path(home: &Path) -> PathBuf {
    home.join("config.json")
}

fn merge_sources(sources: &[ConfigSource]) -> Result<Map<String, Value>, String> {
    let value = load_merged_document(sources).map_err(|err| err.to_string())?;
    match value {
        Value::Object(map) => Ok(map),
        other => Err(format!(
            "configuration must be a JSON object, found {other}"
        )),
    }
}

fn read_home_layers(home: &Path) -> Result<Map<String, Value>, String> {
    let sources = [
        ConfigSource::global(config_path(home)),
        ConfigSource::global(home.join("config.jsonc")),
    ];
    merge_sources(&sources)
}

/// Discovers, substitutes, validates, and merges the layers described by `options`.
pub fn read_document_with_options(
    options: &DiscoveryOptions,
) -> Result<Map<String, Value>, String> {
    let sources = discover_sources(options);
    merge_sources(&sources)
}

/// Reads the merged config for `workspace`: system native, global `$VIKRAM_HOME`,
/// explicit `VIKRAM_CONFIG`, then project `.vikram/config.json[c]` ancestors.
///
/// A missing file yields an empty map; malformed JSONC, substitution errors, or
/// invalid known field types are hard errors with the offending path (and
/// line/column when available).
pub fn read_document_in_workspace(
    home: &Path,
    workspace: &Path,
) -> Result<Map<String, Value>, String> {
    #[cfg(test)]
    let options = DiscoveryOptions {
        workspace: workspace.to_path_buf(),
        home: home.to_path_buf(),
        user_home: home.to_path_buf(),
        explicit: None,
        include_system: false,
        include_opencode: false,
    };
    #[cfg(not(test))]
    let options = DiscoveryOptions::for_workspace_with_home(workspace, home);
    read_document_with_options(&options)
}

/// Reads the effective config document for the current directory's workspace,
/// overlaying `$VIKRAM_HOME` layers. Falls back to the home layers alone when the
/// current directory is unavailable.
#[cfg(not(test))]
pub fn read_document(home: &Path) -> Result<Map<String, Value>, String> {
    match std::env::current_dir() {
        Ok(workspace) => read_document_in_workspace(home, &workspace),
        Err(_) => read_home_layers(home),
    }
}

/// Unit tests read only the supplied temporary home so they never pick up a
/// developer's project config, `VIKRAM_CONFIG`, or `/etc/vikram`.
#[cfg(test)]
pub fn read_document(home: &Path) -> Result<Map<String, Value>, String> {
    read_home_layers(home)
}

/// Reads `$VIKRAM_HOME/config.json` itself (JSONC-aware, without substitution
/// or merged layers) for read-modify-write updates, so project overrides are
/// never copied into the user's home config.
fn read_home_document(home: &Path) -> Result<Map<String, Value>, String> {
    let path = config_path(home);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(err) => return Err(format!("failed reading {}: {err}", path.display())),
    };
    if raw.trim().is_empty() {
        return Err(format!(
            "configuration at `{}` is invalid: empty config file",
            path.display()
        ));
    }
    let value =
        parse_jsonc(&raw).map_err(|err| format!("failed parsing {}: {err}", path.display()))?;
    let Value::Object(map) = value else {
        return Err(format!(
            "{} must contain a JSON object, found {value}",
            path.display()
        ));
    };
    validate_known_fields(&map)
        .map_err(|reason| format!("configuration at `{}` is invalid: {reason}", path.display()))?;
    Ok(map)
}

/// Writes `config.json` atomically: temp file, `0600`, then rename.
fn write_document(home: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    std::fs::create_dir_all(home)
        .map_err(|err| format!("failed creating {}: {err}", home.display()))?;
    let path = config_path(home);
    let tmp = home.join(".config.json.tmp");
    let mut text = serde_json::to_string_pretty(&Value::Object(doc.clone()))
        .map_err(|err| format!("failed serializing config.json: {err}"))?;
    text.push('\n');
    std::fs::write(&tmp, text).map_err(|err| format!("failed writing {}: {err}", tmp.display()))?;
    restrict_permissions(&tmp)?;
    std::fs::rename(&tmp, &path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed replacing {}: {err}", path.display())
    })
}

fn restrict_permissions(path: &Path) -> Result<(), String> {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed setting permissions on {}: {err}", path.display()))?;
    }
    Ok(())
}

/// The persisted confinement mode, if one was chosen.
///
/// An invalid persisted value is a hard error, not a fallback: silently running with a
/// different mode than the one written would be exactly the kind of quiet downgrade this
/// setting exists to prevent.
pub fn configured_confinement(home: &Path) -> Result<Option<ConfinementMode>, String> {
    let doc = read_document(home)?;
    match doc.get(CONFINEMENT_KEY) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) if raw.trim().is_empty() => Ok(None),
        Some(Value::String(raw)) => {
            let mode = parse_confinement(raw.trim()).map_err(|err| {
                format!(
                    "invalid `{CONFINEMENT_KEY}` in {}: {err}. Fix it with \
                     `vikram config set confinement <none|sandbox|docker>`.",
                    config_path(home).display()
                )
            })?;
            ensure_supported(mode)?;
            Ok(Some(mode))
        }
        Some(other) => Err(format!(
            "`{CONFINEMENT_KEY}` in {} must be a string, found {other}",
            config_path(home).display()
        )),
    }
}

fn parse_posture_setting(
    home: &Path,
    key: &str,
    raw: &str,
) -> Result<Option<PermissionPosture>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    PermissionPosture::parse(raw).map(Some).ok_or_else(|| {
        format!(
            "invalid `{key}` value `{raw}` in {} (expected one of {POSTURE_NAMES}). Fix it \
             with `vikram config set permission_posture <{POSTURE_NAMES}>` (legacy alias: \
             `vikram config set permissions <{POSTURE_NAMES}>`).",
            config_path(home).display()
        )
    })
}

/// The persisted permission posture, if one was chosen.
///
/// Reads canonical `permission_posture` first and falls back to the legacy
/// `permissions` key only when that value is a posture string. An ordered
/// `permissions` rules array is OpenCode permission rules, not a posture, and
/// is left for the runtime policy loader. An invalid persisted value is a
/// hard error with the fix named, never a silent fallback.
pub fn configured_permissions(home: &Path) -> Result<Option<PermissionPosture>, String> {
    let doc = read_document(home)?;
    match doc.get(PERMISSIONS_KEY) {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) => return parse_posture_setting(home, PERMISSIONS_KEY, raw),
        Some(other) => {
            return Err(format!(
                "`{PERMISSIONS_KEY}` in {} must be a string, found {other}",
                config_path(home).display()
            ));
        }
    }
    match doc.get(LEGACY_PERMISSIONS_KEY) {
        None | Some(Value::Null) | Some(Value::Array(_)) => Ok(None),
        Some(Value::String(raw)) => parse_posture_setting(home, LEGACY_PERMISSIONS_KEY, raw),
        Some(other) => Err(format!(
            "`{LEGACY_PERMISSIONS_KEY}` in {} must be an array of permission rules or a \
             posture string, found {other}",
            config_path(home).display()
        )),
    }
}

/// The persisted thinking / reasoning effort. Absent means provider default.
pub fn configured_thinking(home: &Path) -> Result<ReasoningMode, String> {
    let doc = read_document(home)?;
    match doc.get(THINKING_KEY) {
        None | Some(Value::Null) => Ok(ReasoningMode::Default),
        Some(Value::String(raw)) if raw.trim().is_empty() => Ok(ReasoningMode::Default),
        Some(Value::String(raw)) => ReasoningMode::parse(raw).ok_or_else(|| {
            format!(
                "invalid `{THINKING_KEY}` value `{raw}` in {} (expected one of \
                 default|off|low|medium|high|max). Fix it with `vikram config set thinking \
                 <default|off|low|medium|high|max>`.",
                config_path(home).display()
            )
        }),
        // Older builds wrote a boolean; `false` means thinking off, `true` the default.
        Some(Value::Bool(false)) => Ok(ReasoningMode::Off),
        Some(Value::Bool(true)) => Ok(ReasoningMode::Default),
        Some(other) => Err(format!(
            "`{THINKING_KEY}` in {} must be a string, found {other}",
            config_path(home).display()
        )),
    }
}

/// Saves a thinking / reasoning choice, preserving unrelated keys.
pub fn persist_thinking(home: &Path, mode: ReasoningMode) -> Result<(), String> {
    let mut doc = read_home_document(home)?;
    doc.insert(THINKING_KEY.to_owned(), json!(mode.as_str()));
    write_document(home, &doc)
}

/// Rejects a mode this build cannot honour instead of accepting it and failing later.
fn ensure_supported(mode: ConfinementMode) -> Result<(), String> {
    if mode == ConfinementMode::Docker && !DOCKER_IMPLEMENTED {
        return Err(
            "confinement `docker` is designed but not implemented in this build: it refuses to \
             run rather than degrade to an unconfined host process. Use `sandbox` until the \
             container backend ships."
                .to_owned(),
        );
    }
    Ok(())
}

/// Persists one known setting, preserving every key this module does not own.
pub fn set(home: &Path, key: &str, raw_value: &str) -> Result<Value, String> {
    let key = key.trim();
    let (storage_key, value) = match key {
        CONFINEMENT_KEY => {
            let mode = parse_confinement(raw_value.trim()).map_err(|err| err.to_string())?;
            ensure_supported(mode)?;
            (key, json!(mode.as_str()))
        }
        SANDBOX_KEY => {
            let profile = parse_sandbox_profile(raw_value.trim()).map_err(|err| err.to_string())?;
            (key, json!(profile.as_str()))
        }
        PERMISSIONS_KEY => {
            let posture = PermissionPosture::parse(raw_value).ok_or_else(|| {
                format!(
                    "invalid permission_posture value `{raw_value}` (expected one of \
                     {POSTURE_NAMES})"
                )
            })?;
            (PERMISSIONS_KEY, json!(posture.as_str()))
        }
        LEGACY_PERMISSIONS_KEY => {
            if raw_value.trim_start().starts_with('[') {
                let value = serde_json::from_str::<Value>(raw_value).map_err(|err| {
                    format!(
                        "invalid JSON value for `{LEGACY_PERMISSIONS_KEY}` in {}: {err}",
                        config_path(home).display()
                    )
                })?;
                if !value.is_array() {
                    return Err(format!(
                        "invalid `{LEGACY_PERMISSIONS_KEY}` for {}: expected a JSON array \
                         of permission rules",
                        config_path(home).display()
                    ));
                }
                (LEGACY_PERMISSIONS_KEY, value)
            } else {
                let posture = PermissionPosture::parse(raw_value).ok_or_else(|| {
                    format!(
                        "invalid permissions value `{raw_value}` (expected one of \
                         {POSTURE_NAMES})"
                    )
                })?;
                (PERMISSIONS_KEY, json!(posture.as_str()))
            }
        }
        THINKING_KEY => {
            let mode = ReasoningMode::parse(raw_value).ok_or_else(|| {
                format!(
                    "invalid thinking value `{raw_value}` (expected one of \
                     default|off|low|medium|high|max)"
                )
            })?;
            (key, json!(mode.as_str()))
        }
        key if STRING_KEYS.contains(&key) => (key, json!(raw_value)),
        key if JSON_KEYS.contains(&key) => {
            let value = serde_json::from_str::<Value>(raw_value).map_err(|err| {
                format!(
                    "invalid JSON value for `{key}` in {}: {err}",
                    config_path(home).display()
                )
            })?;
            (key, value)
        }
        other => {
            return Err(format!(
                "unknown setting `{other}` (known settings: {})",
                KNOWN_KEYS.join(", ")
            ));
        }
    };
    validate_setting_value(home, storage_key, &value)?;
    let mut doc = read_home_document(home)?;
    doc.insert(storage_key.to_owned(), value.clone());
    if storage_key == PERMISSIONS_KEY
        && doc
            .get(LEGACY_PERMISSIONS_KEY)
            .is_some_and(Value::is_string)
    {
        doc.remove(LEGACY_PERMISSIONS_KEY);
    }
    write_document(home, &doc)?;
    Ok(value)
}

/// Validates one changed value the same way the runtime reads the shared key:
/// first the known-field type check (clear field names), then typed
/// deserialization for the individual key so nested schema errors fail at
/// `config set` time instead of the next run.
fn validate_setting_value(home: &Path, key: &str, value: &Value) -> Result<(), String> {
    let mut single = Map::new();
    single.insert(key.to_owned(), value.clone());
    validate_known_fields(&single).map_err(|reason| {
        format!(
            "invalid `{key}` for {}: {reason}",
            config_path(home).display()
        )
    })?;
    if key == THINKING_KEY {
        // The CLI stores the reasoning mode name here while the runtime's
        // `thinking` field is a boolean switch; `set` already validated the
        // mode name, so typed runtime deserialization does not apply.
        return Ok(());
    }
    normalize_config_document(&mut single);
    serde_json::from_value::<vikram_runtime::Config>(Value::Object(single))
        .map_err(|err| format!("invalid `{key}` for {}: {err}", config_path(home).display()))?;
    Ok(())
}

/// Reads one setting. Absent keys are `None`, not an error.
///
/// `permissions` keeps working as a read alias for legacy callers: it returns
/// a stored rules array when present, or the canonical `permission_posture`
/// value when only the posture is configured.
pub fn get(home: &Path, key: &str) -> Result<Option<Value>, String> {
    let doc = read_document(home)?;
    let key = key.trim();
    if key == LEGACY_PERMISSIONS_KEY {
        if let Some(value) = doc.get(LEGACY_PERMISSIONS_KEY).filter(|v| !v.is_null()) {
            return Ok(Some(value.clone()));
        }
        return Ok(doc.get(PERMISSIONS_KEY).filter(|v| v.is_string()).cloned());
    }
    Ok(doc.get(key).filter(|v| !v.is_null()).cloned())
}

/// Every setting currently in `config.json`, sorted by key.
pub fn entries(home: &Path) -> Result<Vec<(String, Value)>, String> {
    let doc = read_document(home)?;
    let mut pairs: Vec<(String, Value)> = doc.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(pairs)
}

/// Resolves the confinement mode for this process.
///
/// Order: `--confinement`, `VIKRAM_CONFINEMENT`, `config.json`, the one-time prompt (only
/// when `allow_prompt` and both stdin and stdout are terminals), then the safe default.
pub fn resolve(
    flag: Option<&str>,
    home: Option<&Path>,
    allow_prompt: bool,
) -> Result<Resolution, String> {
    resolve_with(
        flag,
        non_empty_env(CONFINEMENT_ENV).as_deref(),
        home,
        allow_prompt,
    )
}

/// [`resolve`] with the environment value injected, so precedence is testable without
/// mutating the test process's environment.
pub fn resolve_with(
    flag: Option<&str>,
    env: Option<&str>,
    home: Option<&Path>,
    allow_prompt: bool,
) -> Result<Resolution, String> {
    if let Some(raw) = flag.map(str::trim).filter(|raw| !raw.is_empty()) {
        let mode = parse_confinement(raw).map_err(|err| err.to_string())?;
        ensure_supported(mode)?;
        return Ok(Resolution {
            mode,
            source: Source::Flag,
        });
    }
    if let Some(raw) = env.map(str::trim).filter(|raw| !raw.is_empty()) {
        let mode = parse_confinement(raw)
            .map_err(|err| format!("invalid {CONFINEMENT_ENV} value `{raw}`: {err}"))?;
        ensure_supported(mode)?;
        return Ok(Resolution {
            mode,
            source: Source::Env,
        });
    }
    if let Some(home) = home
        && let Some(mode) = configured_confinement(home)?
    {
        return Ok(Resolution {
            mode,
            source: Source::Config,
        });
    }
    if allow_prompt
        && interactive()
        && let Some(mode) = prompt_interactive_tui().map_err(|err| err.to_string())?
    {
        if let Some(home) = home
            && let Err(err) = persist(home, mode)
        {
            eprintln!("warning: could not save the choice: {err}");
        }
        return Ok(Resolution {
            mode,
            source: Source::Prompt,
        });
    }
    Ok(default_resolution())
}

fn default_resolution() -> Resolution {
    Resolution {
        mode: ConfinementMode::Sandbox,
        source: Source::Default,
    }
}

/// Saves a mode the user just chose, preserving unrelated keys.
pub fn persist(home: &Path, mode: ConfinementMode) -> Result<(), String> {
    let mut doc = read_home_document(home)?;
    doc.insert(CONFINEMENT_KEY.to_owned(), json!(mode.as_str()));
    write_document(home, &doc)
}

/// One-line note so `Source::Default` is never silently applied.
pub fn announce_default(resolution: &Resolution) {
    if resolution.source != Source::Default {
        return;
    }
    eprintln!(
        "note: no confinement mode is configured — using `{}` (built-in default). \
         Choose with `vikram config set confinement <none|sandbox|docker>`.",
        resolution.mode.as_str()
    );
}

/// The posture this process will use, and the reason it is that posture.
#[derive(Clone, Copy, Debug)]
pub struct PermissionResolution {
    pub posture: PermissionPosture,
    pub source: Source,
}

/// Resolves the permission posture for this process.
///
/// Order: `--permissions`, `VIKRAM_PERMISSIONS`, `config.json`, the one-time prompt (only
/// when `allow_prompt` and both streams are terminals), then the default. Independent of
/// confinement by construction: nothing here reads the confinement resolution.
pub fn resolve_permissions(
    flag: Option<&str>,
    home: Option<&Path>,
    allow_prompt: bool,
) -> Result<PermissionResolution, String> {
    resolve_permissions_with(
        flag,
        non_empty_env(PERMISSIONS_ENV).as_deref(),
        home,
        allow_prompt,
    )
}

/// [`resolve_permissions`] with the environment value injected, so precedence is testable
/// without mutating the test process's environment.
pub fn resolve_permissions_with(
    flag: Option<&str>,
    env: Option<&str>,
    home: Option<&Path>,
    allow_prompt: bool,
) -> Result<PermissionResolution, String> {
    if let Some(raw) = flag.map(str::trim).filter(|raw| !raw.is_empty()) {
        let posture = PermissionPosture::parse(raw).ok_or_else(|| {
            format!("invalid --permissions value `{raw}` (expected one of {POSTURE_NAMES})")
        })?;
        return Ok(PermissionResolution {
            posture,
            source: Source::Flag,
        });
    }
    if let Some(raw) = env.map(str::trim).filter(|raw| !raw.is_empty()) {
        let posture = PermissionPosture::parse(raw).ok_or_else(|| {
            format!("invalid {PERMISSIONS_ENV} value `{raw}` (expected one of {POSTURE_NAMES})")
        })?;
        return Ok(PermissionResolution {
            posture,
            source: Source::Env,
        });
    }
    if let Some(home) = home
        && let Some(posture) = configured_permissions(home)?
    {
        return Ok(PermissionResolution {
            posture,
            source: Source::Config,
        });
    }
    if allow_prompt && interactive() {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut input = stdin.lock();
        let mut out = stdout.lock();
        if let Some(posture) =
            prompt_permissions(&mut input, &mut out).map_err(|err| err.to_string())?
        {
            if let Some(home) = home
                && let Err(err) = persist_permissions(home, posture)
            {
                let _ = writeln!(out, "warning: could not save the choice: {err}");
            }
            return Ok(PermissionResolution {
                posture,
                source: Source::Prompt,
            });
        }
    }
    Ok(PermissionResolution {
        posture: PermissionPosture::default(),
        source: Source::Default,
    })
}

/// Saves a posture the user just chose, preserving unrelated keys.
///
/// Migrates a legacy `permissions` posture string to `permission_posture`, but
/// leaves an OpenCode `permissions` rules array untouched.
pub fn persist_permissions(home: &Path, posture: PermissionPosture) -> Result<(), String> {
    let mut doc = read_home_document(home)?;
    doc.insert(PERMISSIONS_KEY.to_owned(), json!(posture.as_str()));
    if doc
        .get(LEGACY_PERMISSIONS_KEY)
        .is_some_and(Value::is_string)
    {
        doc.remove(LEGACY_PERMISSIONS_KEY);
    }
    write_document(home, &doc)
}

/// One-line note so a defaulted posture is never silently applied.
pub fn announce_default_permissions(resolution: &PermissionResolution) {
    if resolution.source != Source::Default {
        return;
    }
    eprintln!(
        "note: no permission posture is configured — using `{}` (built-in default). \
         Choose with `vikram config set permissions <{POSTURE_NAMES}>`.",
        resolution.posture.as_str()
    );
}

fn interactive() -> bool {
    !cfg!(test) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn prompt_interactive_tui() -> std::io::Result<Option<ConfinementMode>> {
    loop {
        let Some(choice) = vikram_tui_v2::run_confinement_onboarding_tui(DOCKER_IMPLEMENTED)?
        else {
            return Ok(None);
        };
        let mode = match choice {
            vikram_tui_v2::ConfinementOption::Sandbox => ConfinementMode::Sandbox,
            vikram_tui_v2::ConfinementOption::Docker => ConfinementMode::Docker,
            vikram_tui_v2::ConfinementOption::None => ConfinementMode::None,
        };
        if ensure_supported(mode).is_ok() {
            return Ok(Some(mode));
        }
    }
}

/// The one-time question: three modes, a plain-language warning, and the manual entry point.
///
/// Returns `Ok(None)` on end of input, so a pipe that closes early falls back to the default
/// instead of hanging or looping forever.
pub fn prompt(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> std::io::Result<Option<ConfinementMode>> {
    writeln!(
        out,
        "Vikram runs shell commands, git, tests, language servers, and MCP servers on this\n\
         machine. Choose how those processes are confined:\n"
    )?;
    writeln!(
        out,
        "  1) sandbox  (recommended)\n\
         \x20    Kernel-enforced: writes stay in the workspace, most of the rest of the\n\
         \x20    filesystem is read-only or hidden, and network access is off unless a\n\
         \x20    build profile needs it. Requires bubblewrap (`bwrap`) on Linux.\n"
    )?;
    writeln!(
        out,
        "  2) docker\n\
         \x20    Every command runs in a container with its own root filesystem, dropped\n\
         \x20    capabilities, no host docker socket, and no network.{}\n",
        if DOCKER_IMPLEMENTED {
            ""
        } else {
            " (not available in this build yet)"
        }
    )?;
    writeln!(
        out,
        "  3) none\n\
         \x20    No confinement. Commands run with your full user privileges: they can\n\
         \x20    read ~/.ssh, your cloud credentials, and anything else you can read.\n"
    )?;
    writeln!(
        out,
        "Warning: with `none`, a mistaken or prompt-injected command can copy secrets out\n\
         or delete files outside the project. Pick it only if you accept that risk.\n"
    )?;
    writeln!(
        out,
        "You can change this later with `vikram config set confinement <none|sandbox|docker>`.\n"
    )?;

    loop {
        write!(
            out,
            "Confinement mode [1=sandbox, 2=docker, 3=none] (default 1): "
        )?;
        out.flush()?;
        let Some(answer) = read_line(input)? else {
            return Ok(None);
        };
        let choice = answer.trim().to_ascii_lowercase();
        let mode = match choice.as_str() {
            "" | "1" | "s" | "sandbox" => Some(ConfinementMode::Sandbox),
            "2" | "d" | "docker" => Some(ConfinementMode::Docker),
            "3" | "n" | "none" => Some(ConfinementMode::None),
            _ => None,
        };
        match mode {
            None => {
                writeln!(
                    out,
                    "`{}` is not one of the three modes; enter 1, 2, 3, sandbox, docker, or none.",
                    answer.trim()
                )?;
            }
            Some(ConfinementMode::Docker) if !DOCKER_IMPLEMENTED => {
                writeln!(
                    out,
                    "docker confinement is not implemented in this build yet; it would refuse \
                     to run rather than fall back to the host. Choose sandbox for now."
                )?;
            }
            Some(mode) if mode == ConfinementMode::None => {
                writeln!(
                    out,
                    "\nThis disables the only technical boundary between the agent and your\n\
                     files. Type `none` to confirm, or press Enter to go back:"
                )?;
                let Some(confirm) = read_line(input)? else {
                    return Ok(None);
                };
                if confirm.trim().eq_ignore_ascii_case("none") {
                    return Ok(Some(mode));
                }
                writeln!(out, "not confirmed — nothing changed.\n")?;
            }
            Some(mode) => return Ok(Some(mode)),
        }
    }
}

fn read_line(input: &mut dyn BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) => Ok(None),
        Ok(_) => Ok(Some(line)),
        Err(err) => Err(err),
    }
}

/// The one-time posture question: seven postures in plain language, with `bypass`
/// requiring the word typed back, like `none` in [`prompt`].
///
/// Returns `Ok(None)` on end of input, so a pipe that closes early falls back to the
/// default instead of hanging or looping forever.
fn prompt_permissions_interactive_tui() -> std::io::Result<Option<PermissionPosture>> {
    let Some(choice) = vikram_tui_v2::run_permissions_onboarding_tui()? else {
        return Ok(None);
    };
    let posture = match choice {
        vikram_tui_v2::PermissionOption::Ask => PermissionPosture::Ask,
        vikram_tui_v2::PermissionOption::AcceptEdits => PermissionPosture::AcceptEdits,
        vikram_tui_v2::PermissionOption::Plan => PermissionPosture::Plan,
        vikram_tui_v2::PermissionOption::Auto => PermissionPosture::Auto,
        vikram_tui_v2::PermissionOption::Unattended => PermissionPosture::Unattended,
        vikram_tui_v2::PermissionOption::Bypass => PermissionPosture::Bypass,
        vikram_tui_v2::PermissionOption::AllowList => PermissionPosture::AllowList,
    };
    Ok(Some(posture))
}

pub fn prompt_permissions(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> std::io::Result<Option<PermissionPosture>> {
    if interactive() {
        return prompt_permissions_interactive_tui();
    }
    writeln!(
        out,
        "Vikram also asks before acting. Choose its permission posture — how often it must\n\
         check with you before edits, commands, and delegating work:\n"
    )?;
    writeln!(
        out,
        "  1) ask\n\
         \x20    Reads run freely. Everything else waits for your decision.\n\
         \x20  2) accept edit  (recommended)\n\
         \x20    File edits run without asking; shell commands and delegating\n\
         \x20    to sub-agents still wait for your decision.\n\
         \x20  3) plan\n\
         \x20    Read-only: edits and commands are refused outright, not deferred.\n\
         \x20  4) auto\n\
         \x20    Nothing asks — except destructive commands (`rm -rf`, `git push`, …),\n\
         \x20    which always stop for a decision first.\n\
         \x20  5) unattended\n\
         \x20    For cron and CI: anything that would need a human is refused.\n\
         \x20  6) bypass\n\
         \x20    Never ask, destructive commands included. Only the hardline floor\n\
         \x20    (`rm -rf /`, `mkfs`, fork bombs) is refused. Throwaway setups only.\n\
         \x20  7) allow list\n\
         \x20    Ask for everything, even reads, until a saved rule covers it.\n"
    )?;
    writeln!(
        out,
        "This is independent of confinement: confinement decides where commands may run,\n\
         the posture decides whether they are put to you first. Change either later with\n\
         `vikram config set permissions <{POSTURE_NAMES}>`.\n"
    )?;

    loop {
        write!(
            out,
            "Permission posture [1-7 or name] (default 2=accept edit): "
        )?;
        out.flush()?;
        let Some(answer) = read_line(input)? else {
            return Ok(None);
        };
        let choice = answer.trim().to_ascii_lowercase();
        let posture = if choice.is_empty() {
            Some(PermissionPosture::AcceptEdits)
        } else if let Ok(index) = choice.parse::<usize>() {
            PermissionPosture::ALL.get(index.wrapping_sub(1)).copied()
        } else {
            PermissionPosture::parse(&choice)
        };
        match posture {
            None => {
                writeln!(
                    out,
                    "`{}` is not one of the seven postures; enter a number 1-7 or a name \
                     ({POSTURE_NAMES}).",
                    answer.trim()
                )?;
            }
            Some(PermissionPosture::Bypass) => {
                writeln!(
                    out,
                    "\n`bypass` approves everything without asking, including destructive\n\
                     commands. Type `bypass` to confirm, or press Enter to go back:"
                )?;
                let Some(confirm) = read_line(input)? else {
                    return Ok(None);
                };
                if confirm.trim().eq_ignore_ascii_case("bypass") {
                    return Ok(Some(PermissionPosture::Bypass));
                }
                writeln!(out, "not confirmed — nothing changed.\n")?;
            }
            Some(posture) => return Ok(Some(posture)),
        }
    }
}

/// Entry point for the posture half of `vikram setup`/`init`.
///
/// Mirrors [`onboard`]: reports an existing choice instead of asking again, saves an
/// explicit `--permissions`/`VIKRAM_PERMISSIONS` answer, and only asks when nothing is
/// configured and a human is present.
pub fn onboard_permissions(
    flag: Option<&str>,
    home: Option<&Path>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<PermissionResolution, String> {
    if let Some(home) = home
        && let Some(posture) = configured_permissions(home)?
    {
        writeln!(
            out,
            "\npermissions: `{}` (from {}). Change it with \
             `vikram config set permissions <{POSTURE_NAMES}>`.",
            posture.as_str(),
            Source::Config.label("--permissions", PERMISSIONS_ENV)
        )
        .map_err(|err| err.to_string())?;
        return Ok(PermissionResolution {
            posture,
            source: Source::Config,
        });
    }

    let explicit = flag
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env(PERMISSIONS_ENV));
    if let Some(raw) = explicit {
        let posture = PermissionPosture::parse(&raw).ok_or_else(|| {
            format!("invalid permissions value `{raw}` (expected one of {POSTURE_NAMES})")
        })?;
        if let Some(home) = home {
            persist_permissions(home, posture)
                .map_err(|err| format!("failed saving permissions: {err}"))?;
        }
        writeln!(
            out,
            "\npermissions: `{}` (saved to config.json). Change it with \
             `vikram config set permissions <{POSTURE_NAMES}>`.",
            posture.as_str()
        )
        .map_err(|err| err.to_string())?;
        return Ok(PermissionResolution {
            posture,
            source: Source::Flag,
        });
    }

    if interactive()
        && let Some(posture) = prompt_permissions(input, out).map_err(|err| err.to_string())?
    {
        if let Some(home) = home {
            persist_permissions(home, posture)
                .map_err(|err| format!("failed saving permissions: {err}"))?;
        }
        writeln!(
            out,
            "\npermissions: `{}` (saved to config.json). Change it with \
             `vikram config set permissions <{POSTURE_NAMES}>`.",
            posture.as_str()
        )
        .map_err(|err| err.to_string())?;
        return Ok(PermissionResolution {
            posture,
            source: Source::Prompt,
        });
    }

    let resolution = PermissionResolution {
        posture: PermissionPosture::default(),
        source: Source::Default,
    };
    writeln!(
        out,
        "\npermissions: `{}` (built-in default; nothing was saved because no terminal was \
         available to ask). Set it with `vikram config set permissions <{POSTURE_NAMES}>`.",
        resolution.posture.as_str()
    )
    .map_err(|err| err.to_string())?;
    Ok(resolution)
}

/// `vikram setup`: (re)configure confinement and permissions interactively.
///
/// Unlike [`onboard`]/[`onboard_permissions`], existing `config.json` values do not end the
/// flow — `setup` is the explicit "change my settings" command, so each axis is offered
/// again with its current value as the default. Explicit `--confinement`/`--permissions`
/// flags still win and are persisted. Without a terminal it only reports current values.
pub fn setup_menu(
    confinement_flag: Option<&str>,
    permissions_flag: Option<&str>,
    home: Option<&Path>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<(), String> {
    let Some(home) = home else {
        return Err("cannot determine VIKRAM_HOME directory; set VIKRAM_HOME".to_owned());
    };

    let current_mode = configured_confinement(home)?.unwrap_or_else(|| default_resolution().mode);
    if let Some(raw) = confinement_flag.map(str::trim).filter(|s| !s.is_empty()) {
        let mode = parse_confinement(raw).map_err(|err| err.to_string())?;
        ensure_supported(mode)?;
        persist(home, mode)?;
        writeln!(
            out,
            "confinement: `{}` (saved to config.json).",
            mode.as_str()
        )
        .map_err(|err| err.to_string())?;
    } else if interactive() {
        match prompt_confinement_change(input, out, current_mode).map_err(|err| err.to_string())? {
            Some(mode) => {
                persist(home, mode)?;
                writeln!(
                    out,
                    "confinement: `{}` (saved to config.json).",
                    mode.as_str()
                )
                .map_err(|err| err.to_string())?;
            }
            None => {
                writeln!(out, "confinement: `{}` (unchanged).", current_mode.as_str())
                    .map_err(|err| err.to_string())?;
            }
        }
    } else {
        writeln!(
            out,
            "confinement: `{}` (current). Change it with \
             `vikram config set confinement <none|sandbox|docker>`.",
            current_mode.as_str()
        )
        .map_err(|err| err.to_string())?;
    }

    let current_posture = configured_permissions(home)?.unwrap_or_else(PermissionPosture::default);
    if let Some(raw) = permissions_flag.map(str::trim).filter(|s| !s.is_empty()) {
        let posture = PermissionPosture::parse(raw).ok_or_else(|| {
            format!("invalid permissions value `{raw}` (expected one of {POSTURE_NAMES})")
        })?;
        persist_permissions(home, posture)?;
        writeln!(
            out,
            "permissions: `{}` (saved to config.json).",
            posture.as_str()
        )
        .map_err(|err| err.to_string())?;
    } else if interactive() {
        match prompt_permissions_change(input, out, current_posture)
            .map_err(|err| err.to_string())?
        {
            Some(posture) => {
                persist_permissions(home, posture)?;
                writeln!(
                    out,
                    "permissions: `{}` (saved to config.json).",
                    posture.as_str()
                )
                .map_err(|err| err.to_string())?;
            }
            None => {
                writeln!(
                    out,
                    "permissions: `{}` (unchanged).",
                    current_posture.as_str()
                )
                .map_err(|err| err.to_string())?;
            }
        }
    } else {
        writeln!(
            out,
            "permissions: `{}` (current). Change it with \
             `vikram config set permissions <{POSTURE_NAMES}>`.",
            current_posture.as_str()
        )
        .map_err(|err| err.to_string())?;
    }

    let doc = read_document(home)?;
    let provider = doc
        .get("provider_id")
        .or_else(|| doc.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or("(env/default)");
    let model = doc
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("(default)");
    writeln!(
        out,
        "\nprovider: `{provider}` · model: `{model}`\n\
         Manage providers with `vikram provider list|add|auth|use|models`."
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

/// Compact re-ask for [`setup_menu`]: Enter keeps `current`, otherwise pick a mode.
/// `none` still requires typing the word back, like [`prompt`].
pub fn prompt_confinement_change(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    current: ConfinementMode,
) -> std::io::Result<Option<ConfinementMode>> {
    writeln!(
        out,
        "confinement decides where commands may run. Current: `{}`.\n\
         \x20  1) sandbox (recommended)\n\
         \x20  2) docker (not available in this build)\n\
         \x20  3) none — full host access, no boundary",
        current.as_str()
    )?;
    loop {
        write!(
            out,
            "Confinement [Enter=keep {}, 1=sandbox, 2=docker, 3=none]: ",
            current.as_str()
        )?;
        out.flush()?;
        let Some(answer) = read_line(input)? else {
            return Ok(None);
        };
        let choice = answer.trim().to_ascii_lowercase();
        let mode = match choice.as_str() {
            "" => return Ok(None),
            "1" | "s" | "sandbox" => Some(ConfinementMode::Sandbox),
            "2" | "d" | "docker" => Some(ConfinementMode::Docker),
            "3" | "n" | "none" => Some(ConfinementMode::None),
            _ => None,
        };
        match mode {
            None => {
                writeln!(
                    out,
                    "`{}` is not one of the three modes; enter 1, 2, 3, or press Enter to keep.",
                    answer.trim()
                )?;
            }
            Some(ConfinementMode::Docker) => {
                writeln!(
                    out,
                    "docker confinement is not implemented in this build yet; choose sandbox."
                )?;
            }
            Some(ConfinementMode::None) => {
                writeln!(
                    out,
                    "\n`none` removes every boundary — commands get your full user privileges.\n\
                     Type `none` to confirm, or press Enter to keep `{}`:",
                    current.as_str()
                )?;
                let Some(confirm) = read_line(input)? else {
                    return Ok(None);
                };
                if confirm.trim().eq_ignore_ascii_case("none") {
                    return Ok(Some(ConfinementMode::None));
                }
                writeln!(out, "not confirmed — keeping `{}`.\n", current.as_str())?;
            }
            Some(mode) => return Ok(Some(mode)),
        }
    }
}

/// Compact re-ask for [`setup_menu`]: Enter keeps `current`, otherwise pick a posture.
/// `bypass` still requires typing the word back, like [`prompt_permissions`].
pub fn prompt_permissions_change(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    current: PermissionPosture,
) -> std::io::Result<Option<PermissionPosture>> {
    writeln!(
        out,
        "permissions decide how often the agent checks with you. Current: `{}`.\n\
         \x20  1) ask\n\
         \x20  2) accept edit\n\
         \x20  3) plan\n\
         \x20  4) auto\n\
         \x20  5) unattended\n\
         \x20  6) bypass — never ask, destructive commands included\n\
         \x20  7) allow list",
        current.as_str()
    )?;
    loop {
        write!(
            out,
            "Permissions [Enter=keep {}, 1-7 or name]: ",
            current.as_str()
        )?;
        out.flush()?;
        let Some(answer) = read_line(input)? else {
            return Ok(None);
        };
        let choice = answer.trim().to_ascii_lowercase();
        let posture = if choice.is_empty() {
            return Ok(None);
        } else if let Ok(index) = choice.parse::<usize>() {
            PermissionPosture::ALL.get(index.wrapping_sub(1)).copied()
        } else {
            PermissionPosture::parse(&choice)
        };
        match posture {
            None => {
                writeln!(
                    out,
                    "`{}` is not one of the seven postures; enter 1-7 or a name \
                     ({POSTURE_NAMES}), or press Enter to keep.",
                    answer.trim()
                )?;
            }
            Some(PermissionPosture::Bypass) => {
                writeln!(
                    out,
                    "\n`bypass` approves everything without asking, including destructive\n\
                     commands. Type `bypass` to confirm, or press Enter to keep `{}`:",
                    current.as_str()
                )?;
                let Some(confirm) = read_line(input)? else {
                    return Ok(None);
                };
                if confirm.trim().eq_ignore_ascii_case("bypass") {
                    return Ok(Some(PermissionPosture::Bypass));
                }
                writeln!(out, "not confirmed — keeping `{}`.\n", current.as_str())?;
            }
            Some(posture) => return Ok(Some(posture)),
        }
    }
}

/// Entry point for `vikram init`.
///
/// Reports an existing choice instead of asking again, persists an explicit
/// `--confinement`/`VIKRAM_CONFINEMENT` answer, and only asks when nothing is configured
/// and a human is present.
pub fn onboard(
    flag: Option<&str>,
    home: Option<&Path>,
    _input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<Resolution, String> {
    if let Some(home) = home
        && let Some(mode) = configured_confinement(home)?
    {
        writeln!(
            out,
            "\nconfinement: `{}` (from {}). Change it with \
             `vikram config set confinement <none|sandbox|docker>`.",
            mode.as_str(),
            Source::Config.label("--confinement", CONFINEMENT_ENV)
        )
        .map_err(|err| err.to_string())?;
        return Ok(Resolution {
            mode,
            source: Source::Config,
        });
    }

    // An explicit flag or environment value is an answer: save it so the next run inherits it.
    let explicit = flag
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env(CONFINEMENT_ENV));
    if let Some(raw) = explicit {
        let mode = parse_confinement(&raw).map_err(|err| err.to_string())?;
        ensure_supported(mode)?;
        if let Some(home) = home {
            persist(home, mode).map_err(|err| format!("failed saving confinement: {err}"))?;
        }
        writeln!(
            out,
            "\nconfinement: `{}` (saved to config.json). Change it with \
             `vikram config set confinement <none|sandbox|docker>`.",
            mode.as_str()
        )
        .map_err(|err| err.to_string())?;
        return Ok(Resolution {
            mode,
            source: Source::Flag,
        });
    }

    if interactive()
        && let Some(mode) = prompt_interactive_tui().map_err(|err| err.to_string())?
    {
        if let Some(home) = home {
            persist(home, mode).map_err(|err| format!("failed saving confinement: {err}"))?;
        }
        writeln!(
            out,
            "\nconfinement: `{}` (saved to config.json). Change it with \
             `vikram config set confinement <none|sandbox|docker>`.",
            mode.as_str()
        )
        .map_err(|err| err.to_string())?;
        return Ok(Resolution {
            mode,
            source: Source::Prompt,
        });
    }

    let resolution = default_resolution();
    writeln!(
        out,
        "\nconfinement: `{}` (built-in default; nothing was saved because no terminal was \
         available to ask). Set it with `vikram config set confinement <none|sandbox|docker>`.",
        resolution.mode.as_str()
    )
    .map_err(|err| err.to_string())?;
    Ok(resolution)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::TempDir;

    fn home_with(contents: &str) -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("config.json"), contents).unwrap();
        dir
    }

    #[test]
    fn missing_config_is_an_empty_document() {
        let dir = TempDir::new().unwrap();
        assert!(read_document(dir.path()).unwrap().is_empty());
        assert_eq!(configured_confinement(dir.path()).unwrap(), None);
    }

    #[test]
    fn setting_confinement_preserves_provider_keys() {
        let dir = home_with(
            r#"{
                "provider": "anthropic",
                "model": "claude-sonnet-4-20250514",
                "unknown_future_key": {"nested": true}
            }"#,
        );
        set(dir.path(), CONFINEMENT_KEY, "sandbox").unwrap();

        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc["confinement"], json!("sandbox"));
        assert_eq!(doc["provider"], json!("anthropic"));
        assert_eq!(doc["model"], json!("claude-sonnet-4-20250514"));
        assert_eq!(doc["unknown_future_key"], json!({"nested": true}));
    }

    #[test]
    fn jsonc_settings_parse_and_writes_preserve_foreign_keys() {
        let dir = home_with(
            r#"{
                // shared runtime config is JSONC
                "confinement": "sandbox", /* inline */
                "permissions": "ask",
                "provider": "anthropic",
                "base_url": "https://example.test/v1", // keep foreign key
                "note": "https://example.test/a//b",
                "future_key": {"nested": [1, 2, 3],},
            }"#,
        );
        assert_eq!(
            configured_confinement(dir.path()).unwrap(),
            Some(ConfinementMode::Sandbox)
        );
        set(dir.path(), SANDBOX_KEY, "off").unwrap();
        set(dir.path(), THINKING_KEY, "high").unwrap();

        let raw = std::fs::read_to_string(config_path(dir.path())).unwrap();
        // Writes stay plain strict JSON, and every key the settings module does
        // not own survives the rewrite.
        let doc: Value = serde_json::from_str(&raw).expect("written settings are strict JSON");
        assert_eq!(doc["confinement"], json!("sandbox"));
        assert_eq!(doc["permissions"], json!("ask"));
        assert_eq!(doc["sandbox"], json!("off"));
        assert_eq!(doc["thinking"], json!("high"));
        assert_eq!(doc["provider"], json!("anthropic"));
        assert_eq!(doc["base_url"], json!("https://example.test/v1"));
        assert_eq!(doc["note"], json!("https://example.test/a//b"));
        assert_eq!(doc["future_key"], json!({"nested": [1, 2, 3]}));
    }

    #[test]
    fn setting_a_second_key_preserves_the_first() {
        let dir = TempDir::new().unwrap();
        set(dir.path(), CONFINEMENT_KEY, "none").unwrap();
        set(dir.path(), SANDBOX_KEY, "off").unwrap();

        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc["confinement"], json!("none"));
        assert_eq!(doc["sandbox"], json!("off"));
    }

    #[test]
    fn unknown_settings_are_rejected_with_the_known_list() {
        let dir = TempDir::new().unwrap();
        let err = set(dir.path(), "confinment", "sandbox").unwrap_err();
        assert!(err.contains("unknown setting `confinment`"), "{err}");
        assert!(err.contains("confinement"), "{err}");
    }

    #[test]
    fn config_file_is_private() {
        let dir = TempDir::new().unwrap();
        set(dir.path(), CONFINEMENT_KEY, "sandbox").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(config_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_typo_in_the_config_is_an_error_not_a_silent_default() {
        let dir = home_with(r#"{"confinement": "sanbox"}"#);
        let err = configured_confinement(dir.path()).unwrap_err();
        assert!(err.contains("invalid `confinement`"), "{err}");
        assert!(err.contains("config set confinement"), "{err}");

        let err = resolve(None, Some(dir.path()), false).unwrap_err();
        assert!(err.contains("invalid `confinement`"), "{err}");
    }

    #[test]
    fn resolve_prefers_flag_then_env_then_config() {
        let dir = home_with(r#"{"confinement": "none"}"#);
        let from_env = resolve_with(None, Some("sandbox"), Some(dir.path()), false).unwrap();
        assert_eq!(from_env.mode, ConfinementMode::Sandbox);
        assert_eq!(from_env.source, Source::Env);

        let from_flag =
            resolve_with(Some("none"), Some("sandbox"), Some(dir.path()), false).unwrap();
        assert_eq!(from_flag.mode, ConfinementMode::None);
        assert_eq!(from_flag.source, Source::Flag);

        let from_config = resolve_with(None, None, Some(dir.path()), false).unwrap();
        assert_eq!(from_config.mode, ConfinementMode::None);
        assert_eq!(from_config.source, Source::Config);
    }

    #[test]
    fn an_invalid_environment_value_is_an_error_not_a_fallback() {
        let dir = TempDir::new().unwrap();
        let err = resolve_with(None, Some("yolo"), Some(dir.path()), false).unwrap_err();
        assert!(err.contains("VIKRAM_CONFINEMENT"), "{err}");
    }

    #[test]
    fn an_unconfigured_non_interactive_run_uses_the_safe_default() {
        let dir = TempDir::new().unwrap();
        let resolution = resolve(None, Some(dir.path()), false).unwrap();
        assert_eq!(resolution.mode, ConfinementMode::Sandbox);
        assert_eq!(resolution.source, Source::Default);
        // Nothing was written: the next interactive run must still get the chance to ask.
        assert!(!config_path(dir.path()).exists());
    }

    #[test]
    fn docker_is_refused_while_the_backend_is_missing() {
        let dir = TempDir::new().unwrap();
        let err = resolve(Some("docker"), Some(dir.path()), false).unwrap_err();
        assert!(err.contains("not implemented"), "{err}");
        let err = set(dir.path(), CONFINEMENT_KEY, "docker").unwrap_err();
        assert!(err.contains("not implemented"), "{err}");
    }

    #[test]
    fn prompt_accepts_numbers_words_and_the_default() {
        for (input, expected) in [
            ("\n", ConfinementMode::Sandbox),
            ("1\n", ConfinementMode::Sandbox),
            ("sandbox\n", ConfinementMode::Sandbox),
            ("3\nnone\n", ConfinementMode::None),
            ("none\nnone\n", ConfinementMode::None),
        ] {
            let mut input = Cursor::new(input.as_bytes().to_vec());
            let mut out = Vec::new();
            let mode = prompt(&mut input, &mut out).unwrap();
            assert_eq!(mode, Some(expected), "input {input:?}");
        }
    }

    #[test]
    fn prompt_says_none_is_unconfirmed_until_typed() {
        let mut input = Cursor::new(b"3\nno\n1\n".to_vec());
        let mut out = Vec::new();
        let mode = prompt(&mut input, &mut out).unwrap();
        assert_eq!(mode, Some(ConfinementMode::Sandbox));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Type `none` to confirm"), "{text}");
        assert!(text.contains("not confirmed"), "{text}");
    }

    #[test]
    fn prompt_refuses_an_unavailable_docker_and_asks_again() {
        let mut input = Cursor::new(b"2\n1\n".to_vec());
        let mut out = Vec::new();
        let mode = prompt(&mut input, &mut out).unwrap();
        assert_eq!(mode, Some(ConfinementMode::Sandbox));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("not implemented in this build"), "{text}");
    }

    #[test]
    fn prompt_rejects_an_unknown_answer_without_leaving_the_question() {
        let mut input = Cursor::new(b"maybe\n1\n".to_vec());
        let mut out = Vec::new();
        let mode = prompt(&mut input, &mut out).unwrap();
        assert_eq!(mode, Some(ConfinementMode::Sandbox));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("`maybe` is not one of the three modes"),
            "{text}"
        );
    }

    #[test]
    fn closed_input_returns_none_instead_of_hanging() {
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        assert_eq!(prompt(&mut input, &mut out).unwrap(), None);
    }

    #[test]
    fn onboard_reports_an_existing_choice_without_asking() {
        let dir = home_with(r#"{"confinement": "sandbox"}"#);
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        let resolution = onboard(None, Some(dir.path()), &mut input, &mut out).unwrap();
        assert_eq!(resolution.source, Source::Config);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("confinement: `sandbox`"), "{text}");
    }

    #[test]
    fn onboard_saves_an_explicit_flag() {
        let dir = TempDir::new().unwrap();
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        onboard(Some("none"), Some(dir.path()), &mut input, &mut out).unwrap();
        assert_eq!(
            configured_confinement(dir.path()).unwrap(),
            Some(ConfinementMode::None)
        );
    }

    #[test]
    fn onboard_does_not_persist_a_default_when_no_terminal_exists() {
        let dir = TempDir::new().unwrap();
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        // Tests run without a TTY, so `onboard` must take the non-blocking branch.
        let resolution = onboard(None, Some(dir.path()), &mut input, &mut out).unwrap();
        assert_eq!(resolution.source, Source::Default);
        assert!(!config_path(dir.path()).exists());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("built-in default"), "{text}");
    }

    #[test]
    fn setting_permissions_preserves_confinement_and_provider() {
        let dir = home_with(
            r#"{
                "confinement": "sandbox",
                "provider": "anthropic",
                "model": "claude-sonnet-4-20250514"
            }"#,
        );
        let value = set(dir.path(), PERMISSIONS_KEY, "accept edit").unwrap();
        assert_eq!(value, json!("accept edit"));

        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc["permission_posture"], json!("accept edit"));
        assert!(doc.get("permissions").is_none());
        assert_eq!(doc["confinement"], json!("sandbox"));
        assert_eq!(doc["provider"], json!("anthropic"));
        assert_eq!(doc["model"], json!("claude-sonnet-4-20250514"));
    }

    #[test]
    fn thinking_config_round_trips_and_rejects_unknown_values() {
        let dir = home_with(r#"{"provider": "anthropic"}"#);
        assert_eq!(
            configured_thinking(dir.path()).unwrap(),
            ReasoningMode::Default
        );
        let value = set(dir.path(), THINKING_KEY, "high").unwrap();
        assert_eq!(value, json!("high"));
        assert_eq!(
            configured_thinking(dir.path()).unwrap(),
            ReasoningMode::High
        );
        assert_eq!(
            read_document(dir.path()).unwrap()["provider"],
            json!("anthropic")
        );

        let err = set(dir.path(), THINKING_KEY, "turbo").unwrap_err();
        assert!(err.contains("invalid thinking value"), "{err}");

        let bad = home_with(r#"{"thinking": "turbo"}"#);
        let err = configured_thinking(bad.path()).unwrap_err();
        assert!(err.contains("invalid `thinking`"), "{err}");
        assert!(err.contains("config set thinking"), "{err}");

        // Legacy boolean values from older builds keep working.
        let legacy_off = home_with(r#"{"thinking": false}"#);
        assert_eq!(
            configured_thinking(legacy_off.path()).unwrap(),
            ReasoningMode::Off
        );
        let legacy_on = home_with(r#"{"thinking": true}"#);
        assert_eq!(
            configured_thinking(legacy_on.path()).unwrap(),
            ReasoningMode::Default
        );
    }

    #[test]
    fn a_typo_in_the_permissions_config_is_an_error_not_a_silent_default() {
        let dir = home_with(r#"{"permissions": "yolo!"}"#);
        let err = configured_permissions(dir.path()).unwrap_err();
        assert!(err.contains("invalid `permissions`"), "{err}");
        assert!(err.contains("config set permissions"), "{err}");

        let err = resolve_permissions(None, Some(dir.path()), false).unwrap_err();
        assert!(err.contains("invalid `permissions`"), "{err}");
    }

    #[test]
    fn permission_posture_is_canonical_and_legacy_string_still_resolves() {
        let canonical = home_with(r#"{"permission_posture": "plan"}"#);
        assert_eq!(
            configured_permissions(canonical.path()).unwrap(),
            Some(PermissionPosture::Plan)
        );

        let legacy = home_with(r#"{"permissions": "auto"}"#);
        assert_eq!(
            configured_permissions(legacy.path()).unwrap(),
            Some(PermissionPosture::Auto)
        );

        let both = home_with(r#"{"permission_posture": "plan", "permissions": "auto"}"#);
        assert_eq!(
            configured_permissions(both.path()).unwrap(),
            Some(PermissionPosture::Plan),
            "canonical permission_posture wins over the legacy string"
        );

        let bad = home_with(r#"{"permission_posture": "yolo!"}"#);
        let err = configured_permissions(bad.path()).unwrap_err();
        assert!(err.contains("invalid `permission_posture`"), "{err}");
        assert!(err.contains("config set permission_posture"), "{err}");

        let non_string = home_with(r#"{"permission_posture": 42}"#);
        let err = configured_permissions(non_string.path()).unwrap_err();
        assert!(err.contains("`permission_posture`"), "{err}");
        assert!(err.contains("string"), "{err}");
    }

    #[test]
    fn permissions_rules_array_is_not_a_posture_and_persist_does_not_clobber_it() {
        let rules = r#"[{"action":"bash","resource":"*","effect":"ask"}]"#;
        let dir = home_with(&format!(r#"{{"permissions": {rules}}}"#));
        assert_eq!(configured_permissions(dir.path()).unwrap(), None);

        persist_permissions(dir.path(), PermissionPosture::Auto).unwrap();
        let doc: Value =
            serde_json::from_str(&std::fs::read_to_string(config_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(doc["permission_posture"], json!("auto"));
        assert_eq!(
            doc["permissions"],
            json!([{"action": "bash", "resource": "*", "effect": "ask"}])
        );

        let legacy = home_with(r#"{"permissions": "ask", "keep": true}"#);
        persist_permissions(legacy.path(), PermissionPosture::Plan).unwrap();
        let doc: Value =
            serde_json::from_str(&std::fs::read_to_string(config_path(legacy.path())).unwrap())
                .unwrap();
        assert_eq!(doc["permission_posture"], json!("plan"));
        assert!(doc.get("permissions").is_none());
        assert_eq!(doc["keep"], json!(true));
    }

    #[test]
    fn config_set_permissions_accepts_posture_words_and_rules_arrays() {
        let dir = TempDir::new().unwrap();
        let written = set(dir.path(), "permissions", "plan").unwrap();
        assert_eq!(written, json!("plan"));
        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc[PERMISSIONS_KEY], json!("plan"));
        assert!(doc.get(LEGACY_PERMISSIONS_KEY).is_none());

        let rules = r#"[{"action":"bash","resource":"git *","effect":"deny"}]"#;
        let written = set(dir.path(), "permissions", rules).unwrap();
        assert_eq!(
            written,
            json!([{"action": "bash", "resource": "git *", "effect": "deny"}])
        );
        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc[PERMISSIONS_KEY], json!("plan"));
        assert_eq!(
            doc[LEGACY_PERMISSIONS_KEY],
            json!([{"action": "bash", "resource": "git *", "effect": "deny"}])
        );

        let written = set(dir.path(), PERMISSIONS_KEY, "auto").unwrap();
        assert_eq!(written, json!("auto"));
        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc[PERMISSIONS_KEY], json!("auto"));
        assert_eq!(
            doc[LEGACY_PERMISSIONS_KEY],
            json!([{"action": "bash", "resource": "git *", "effect": "deny"}]),
            "setting a posture preserves the rules array"
        );

        assert_eq!(
            get(dir.path(), "permissions").unwrap(),
            Some(json!([{"action": "bash", "resource": "git *", "effect": "deny"}]))
        );
        let posture_only = TempDir::new().unwrap();
        set(posture_only.path(), "permissions", "plan").unwrap();
        assert_eq!(
            get(posture_only.path(), "permissions").unwrap(),
            Some(json!("plan"))
        );

        let err = set(
            dir.path(),
            "permissions",
            r#"[{"action":"bash","resource":"*","effect":"perhaps"}]"#,
        )
        .unwrap_err();
        assert!(err.contains("permissions[0]"), "{err}");
    }

    #[test]
    fn resolve_permissions_prefers_flag_then_env_then_config() {
        let dir = home_with(r#"{"permissions": "plan"}"#);
        let from_env =
            resolve_permissions_with(None, Some("auto"), Some(dir.path()), false).unwrap();
        assert_eq!(from_env.posture, PermissionPosture::Auto);
        assert_eq!(from_env.source, Source::Env);

        let from_flag =
            resolve_permissions_with(Some("ask"), Some("auto"), Some(dir.path()), false).unwrap();
        assert_eq!(from_flag.posture, PermissionPosture::Ask);
        assert_eq!(from_flag.source, Source::Flag);

        let from_config = resolve_permissions_with(None, None, Some(dir.path()), false).unwrap();
        assert_eq!(from_config.posture, PermissionPosture::Plan);
        assert_eq!(from_config.source, Source::Config);
    }

    #[test]
    fn an_invalid_permissions_environment_value_is_an_error_not_a_fallback() {
        let dir = TempDir::new().unwrap();
        let err =
            resolve_permissions_with(None, Some("sometimes"), Some(dir.path()), false).unwrap_err();
        assert!(err.contains("VIKRAM_PERMISSIONS"), "{err}");
    }

    #[test]
    fn unconfigured_permissions_use_accept_edit_without_persisting() {
        let dir = TempDir::new().unwrap();
        let resolution = resolve_permissions(None, Some(dir.path()), false).unwrap();
        assert_eq!(resolution.posture, PermissionPosture::AcceptEdits);
        assert_eq!(resolution.source, Source::Default);
        // Nothing was written: the next interactive run must still get the chance to ask.
        assert!(!config_path(dir.path()).exists());
    }

    #[test]
    fn the_permissions_axes_do_not_interfere() {
        // Choosing a confinement mode never implies a posture, and vice versa.
        let dir = home_with(r#"{"confinement": "none", "permissions": "plan"}"#);
        assert_eq!(
            configured_confinement(dir.path()).unwrap(),
            Some(ConfinementMode::None)
        );
        assert_eq!(
            configured_permissions(dir.path()).unwrap(),
            Some(PermissionPosture::Plan)
        );
    }

    #[test]
    fn prompt_permissions_accepts_numbers_names_and_the_default() {
        for (input, expected) in [
            ("\n", PermissionPosture::AcceptEdits),
            ("1\n", PermissionPosture::Ask),
            ("3\n", PermissionPosture::Plan),
            ("allow list\n", PermissionPosture::AllowList),
            ("6\nbypass\n", PermissionPosture::Bypass),
            ("accept-edit\n", PermissionPosture::AcceptEdits),
        ] {
            let mut input = Cursor::new(input.as_bytes().to_vec());
            let mut out = Vec::new();
            let posture = prompt_permissions(&mut input, &mut out).unwrap();
            assert_eq!(posture, Some(expected), "input {input:?}");
        }
    }

    #[test]
    fn prompt_permissions_requires_the_word_bypass_typed_back() {
        let mut input = Cursor::new(b"6\nno\n4\n".to_vec());
        let mut out = Vec::new();
        let posture = prompt_permissions(&mut input, &mut out).unwrap();
        assert_eq!(posture, Some(PermissionPosture::Auto));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Type `bypass` to confirm"), "{text}");
        assert!(text.contains("not confirmed"), "{text}");
    }

    #[test]
    fn prompt_permissions_rejects_an_unknown_answer_without_leaving_the_question() {
        let mut input = Cursor::new(b"maybe\n1\n".to_vec());
        let mut out = Vec::new();
        let posture = prompt_permissions(&mut input, &mut out).unwrap();
        assert_eq!(posture, Some(PermissionPosture::Ask));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("`maybe` is not one of the seven postures"),
            "{text}"
        );
    }

    #[test]
    fn permissions_prompt_closed_input_returns_none() {
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        assert_eq!(prompt_permissions(&mut input, &mut out).unwrap(), None);
    }

    #[test]
    fn onboard_permissions_reports_an_existing_choice_without_asking() {
        let dir = home_with(r#"{"permissions": "auto"}"#);
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        let resolution = onboard_permissions(None, Some(dir.path()), &mut input, &mut out).unwrap();
        assert_eq!(resolution.source, Source::Config);
        assert_eq!(resolution.posture, PermissionPosture::Auto);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("permissions: `auto`"), "{text}");
    }

    #[test]
    fn onboard_permissions_saves_an_explicit_flag() {
        let dir = TempDir::new().unwrap();
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        onboard_permissions(Some("plan"), Some(dir.path()), &mut input, &mut out).unwrap();
        assert_eq!(
            configured_permissions(dir.path()).unwrap(),
            Some(PermissionPosture::Plan)
        );
    }

    #[test]
    fn read_document_applies_jsonc_file_substitution_and_validation() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("model.txt"), "claude-from-file\n").unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{
                // comments and trailing commas are shared with the runtime layer
                "model": "{file:model.txt}",
                "instructions": ["AGENTS.md", "docs/rules.md",],
                "snapshots": false,
            }"#,
        )
        .unwrap();
        assert_eq!(
            configured_model(dir.path()).unwrap().as_deref(),
            Some("claude-from-file")
        );
        let doc = read_document(dir.path()).unwrap();
        assert_eq!(doc["instructions"], json!(["AGENTS.md", "docs/rules.md"]));
        assert_eq!(doc["snapshots"], json!(false));

        let invalid = home_with(r#"{"snapshots": "yes"}"#);
        let err = read_document(invalid.path()).unwrap_err();
        assert!(err.contains("snapshots"), "{err}");
        assert!(err.contains("boolean"), "{err}");
        assert!(err.contains("config.json"), "{err}");

        let malformed = home_with("{\n  \"model\": \"m\"\n  \"missing_comma\": true\n}");
        let err = read_document(malformed.path()).unwrap_err();
        assert!(err.contains("config.json"), "{err}");
        assert!(err.contains("line 3"), "{err}");
    }

    #[test]
    fn read_document_in_workspace_merges_global_and_project_layers() {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        let workspace = project.join("nested");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(project.join(".vikram")).unwrap();
        std::fs::create_dir_all(workspace.join(".vikram")).unwrap();
        vikram_runtime::config_layers::set_project_config_trusted(&workspace, &home, true).unwrap();
        std::fs::write(
            home.join("config.json"),
            r#"{
                "model": "global-model",
                "instructions": ["global-a", "global-b"],
                "search": {"backend": "bing", "api_key_env": "GLOBAL_KEY"},
                "provider": "global-provider",
            }"#,
        )
        .unwrap();
        std::fs::write(
            project.join(".vikram").join("config.json"),
            r#"{
                "model": "parent-model",
                "search": {"api_key_env": "PARENT_KEY"},
            }"#,
        )
        .unwrap();
        std::fs::write(
            workspace.join(".vikram").join("config.jsonc"),
            r#"{
                // closer project layer wins
                "model": "project-model",
                "instructions": ["project-only",],
                "search": {"backend": "exa",},
            }"#,
        )
        .unwrap();
        let doc = read_document_in_workspace(&home, &workspace).unwrap();
        assert_eq!(doc["model"], json!("project-model"));
        assert_eq!(doc["provider"], json!("global-provider"));
        assert_eq!(doc["instructions"], json!(["project-only"]));
        assert_eq!(
            doc["search"],
            json!({"backend": "exa", "api_key_env": "PARENT_KEY"})
        );

        // The global home's own `.vikram` directory is never re-read as a
        // project layer for a workspace below it.
        let nested_workspace = home.join("workspace");
        std::fs::create_dir_all(&nested_workspace).unwrap();
        vikram_runtime::config_layers::set_project_config_trusted(&nested_workspace, &home, true)
            .unwrap();
        std::fs::create_dir_all(home.join(".vikram")).unwrap();
        std::fs::write(
            home.join(".vikram").join("config.json"),
            r#"{"model": "nested-home-layer"}"#,
        )
        .unwrap();
        let doc = read_document_in_workspace(&home, &nested_workspace).unwrap();
        assert_eq!(doc["model"], json!("global-model"));
    }

    #[test]
    fn writes_update_only_home_config_and_never_copy_project_overrides() {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let workspace = root.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(workspace.join(".vikram")).unwrap();
        vikram_runtime::config_layers::set_project_config_trusted(&workspace, &home, true).unwrap();
        std::fs::write(
            home.join("config.json"),
            r#"{
                // home JSONC is rewritten as strict JSON
                "provider": "anthropic",
                "base_url": "https://home.example/v1",
                "permissions": "ask",
                "future_key": {"keep": true},
            }"#,
        )
        .unwrap();
        std::fs::write(
            workspace.join(".vikram").join("config.json"),
            r#"{
                "model": "project-model",
                "instructions": ["project-only"],
                "permissions": "plan",
                "confinement": "none",
            }"#,
        )
        .unwrap();

        set(&home, SANDBOX_KEY, "off").unwrap();
        persist_thinking(&home, ReasoningMode::High).unwrap();
        persist_permissions(&home, PermissionPosture::Auto).unwrap();

        let raw = std::fs::read_to_string(config_path(&home)).unwrap();
        let home_doc: Value = serde_json::from_str(&raw).expect("home write is strict JSON");
        assert_eq!(home_doc["provider"], json!("anthropic"));
        assert_eq!(home_doc["base_url"], json!("https://home.example/v1"));
        assert_eq!(home_doc["future_key"], json!({"keep": true}));
        assert_eq!(home_doc["sandbox"], json!("off"));
        assert_eq!(home_doc["thinking"], json!("high"));
        assert_eq!(home_doc["permission_posture"], json!("auto"));
        assert!(home_doc.get("permissions").is_none());
        assert!(home_doc.get("model").is_none());
        assert!(home_doc.get("instructions").is_none());
        assert!(home_doc.get("confinement").is_none());

        let merged = read_document_in_workspace(&home, &workspace).unwrap();
        assert_eq!(merged["model"], json!("project-model"));
        assert_eq!(merged["instructions"], json!(["project-only"]));
        assert_eq!(merged["permissions"], json!("plan"));
        assert_eq!(merged["permission_posture"], json!("auto"));
        assert_eq!(merged["confinement"], json!("none"));
        assert_eq!(merged["sandbox"], json!("off"));
    }

    #[test]
    fn config_set_round_trips_structured_and_provider_keys() {
        let dir = TempDir::new().unwrap();
        let permission = r#"[{"action":"bash","resource":"*","effect":"ask"}]"#;
        assert_eq!(
            set(dir.path(), "permission", permission).unwrap(),
            json!([{"action": "bash", "resource": "*", "effect": "ask"}])
        );
        set(
            dir.path(),
            "instructions",
            r#"["AGENTS.md","docs/rules.md"]"#,
        )
        .unwrap();
        set(dir.path(), "skills", r#"["./skills"]"#).unwrap();
        set(
            dir.path(),
            "agents",
            r#"{"build":{"mode":"primary","steps":20},"review":{"mode":"subagent"}}"#,
        )
        .unwrap();
        set(dir.path(), "snapshots", "false").unwrap();
        set(dir.path(), "formatter", "false").unwrap();
        set(
            dir.path(),
            "lsp",
            r#"{"rust":{"command":["rust-analyzer"]}}"#,
        )
        .unwrap();
        set(dir.path(), "watcher", r#"{"ignore":["target/"]}"#).unwrap();
        set(dir.path(), "worktree", r#"{"directory":"../worktrees"}"#).unwrap();
        set(
            dir.path(),
            "compaction",
            r#"{"auto":true,"keep":{"tokens":4000},"buffer":"20%"}"#,
        )
        .unwrap();
        set(dir.path(), "websearch", r#"{"provider":"exa"}"#).unwrap();
        set(
            dir.path(),
            "pricing",
            r#"{"gpt-4o":{"input_per_mtok":2.5,"output_per_mtok":10.0}}"#,
        )
        .unwrap();
        set(dir.path(), "context_window", "200000").unwrap();
        set(dir.path(), "provider", "openai").unwrap();
        set(dir.path(), "model", "gpt-4o").unwrap();
        set(dir.path(), "base_url", "https://example.test/v1").unwrap();
        set(dir.path(), "api_key_env", "OPENAI_API_KEY").unwrap();

        assert_eq!(
            get(dir.path(), "instructions").unwrap(),
            Some(json!(["AGENTS.md", "docs/rules.md"]))
        );
        assert_eq!(get(dir.path(), "snapshots").unwrap(), Some(json!(false)));
        assert_eq!(context_window(dir.path()).unwrap(), 200_000);
        assert_eq!(
            configured_model(dir.path()).unwrap().as_deref(),
            Some("gpt-4o")
        );
        assert!(pricing(dir.path()).unwrap().contains_key("gpt-4o"));
        let entries = entries(dir.path()).unwrap();
        let keys: Vec<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
        for expected in [
            "permission",
            "instructions",
            "skills",
            "agents",
            "formatter",
            "lsp",
            "snapshots",
            "watcher",
            "worktree",
            "websearch",
            "compaction",
            "provider",
            "model",
            "pricing",
            "context_window",
        ] {
            assert!(keys.contains(&expected), "missing {expected} in {keys:?}");
        }

        let before = std::fs::read_to_string(config_path(dir.path())).unwrap();
        let err = set(dir.path(), "instructions", "not-json").unwrap_err();
        assert!(err.contains("instructions"), "{err}");
        assert!(err.contains("JSON"), "{err}");
        assert!(
            err.contains(&config_path(dir.path()).display().to_string()),
            "{err}"
        );
        for (key, raw, needle) in [
            ("snapshots", r#""yes""#, "boolean"),
            ("agents", "[]", "object"),
            ("permission", r#"[{"action":"bash"}]"#, "permission"),
            ("instructions", r#"["ok", 2]"#, "instructions[1]"),
            ("websearch", "true", "websearch"),
            ("compaction", r#"{"buffer":"100%"}"#, "compaction"),
        ] {
            let err = set(dir.path(), key, raw).unwrap_err();
            assert!(err.contains(key), "{key}: {err}");
            assert!(err.contains(needle), "{key}: {err}");
            assert!(
                err.contains(&config_path(dir.path()).display().to_string()),
                "{key}: {err}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(config_path(dir.path())).unwrap(),
            before
        );
    }

    #[test]
    fn known_keys_include_typed_schema_and_provider_keys() {
        for key in [
            "permission",
            "agents",
            "instructions",
            "skills",
            "formatter",
            "lsp",
            "snapshots",
            "watcher",
            "worktree",
            "websearch",
            "compaction",
            "provider",
            "provider_id",
            "base_url",
            "api_key_env",
            "model",
            "pricing",
            "context_window",
        ] {
            assert!(KNOWN_KEYS.contains(&key), "missing {key}");
        }
    }

    #[test]
    fn missing_layers_are_empty_but_missing_explicit_config_is_an_error() {
        let dir = TempDir::new().unwrap();
        let options = DiscoveryOptions {
            workspace: dir.path().join("workspace"),
            home: dir.path().join("home"),
            user_home: dir.path().join("user"),
            explicit: Some(dir.path().join("missing.json")),
            include_system: false,
            include_opencode: false,
        };
        let err = read_document_with_options(&options).unwrap_err();
        assert!(err.contains("missing.json"), "{err}");
        let empty = read_document_with_options(&DiscoveryOptions {
            explicit: None,
            ..options
        })
        .unwrap();
        assert!(empty.is_empty());
    }
}
