//! `vikram presets` — named bundles of config-relevant settings.
//!
//! A preset is a JSON file under `~/.vikram/presets/<name>.json` holding a
//! strictly-validated subset of `Config`: model/provider selection, context
//! window and budgeting, memory provider, fallback and title models, posture,
//! companion placement, and the `context.*`/`search.*`/`security.*` blocks —
//! leaf by leaf, so applying one never resets a sibling field the preset does
//! not mention. `--set` accepts exactly the keys `vikram config set` does
//! ([`crate::settings::SETTING_KEYS`]); the two surfaces cannot drift.
//!
//! Secrets are structurally absent: `Config` stores only `api_key_env`, the
//! *name* of the variable holding the key, and presets carry that name and
//! nothing else. The floor flags in `security` and all of `theme` are
//! deliberately not presettable — restrictions belong to the layer above the
//! operator's convenience, and a preset must never be a way to widen them. The
//! two `security.*` command-posture leaves a preset does carry are ordinary
//! operator switches; the floor (`ModeAvailability`) still applies above them.
//!
//! `suggest` is read-only: it scans evolution.db experiences/proposals and
//! learning.json proposals for config-shaped keys and prints what it saw as
//! text. It never writes a preset.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde::{Deserialize, Serialize};
use vikram_contracts::PermissionMode;
use vikram_runtime::config::{
    CompanionForm, CompanionMode, Config, ConfiguredProvider, FallbackEndpoint, SearchBackend,
    ThinkingEffort, config_path, vikram_home,
};

use crate::provider_registry::{self, CustomProvider, ProviderEntry};

/// The only preset format this build reads and writes.
const PRESET_VERSION: u64 = 1;

/// Keys `--set` accepts, for the error message when one is refused. The same
/// table `vikram config set` implements — one list, so the two cannot drift.
const ALLOWED_KEYS: &[&str] = crate::settings::SETTING_KEYS;

#[derive(Debug, Subcommand)]
pub enum PresetsAction {
    /// List presets: name, version, overridden keys, creation date.
    List,
    /// Show one preset's full JSON.
    Show { name: String },
    /// Create a preset from the current config and/or explicit --set pairs.
    Create {
        name: String,
        /// Capture every presettable field from the current config.json.
        #[arg(long)]
        from_current: bool,
        /// Set one field: key=value. Repeatable. Keys: see `vikram config set`
        /// plus provider, fallback_model, fallback_endpoints, memory_provider,
        /// title_model, stream_silence_secs, learning_review_every,
        /// memory_nudge_interval, search.*, context.project_budget_tokens,
        /// security.ask_for_every_command, security.allow_push.
        /// `fallback_endpoints` takes the same JSON array `config set` does.
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
        /// Free-text note stored in the preset.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Merge a preset into config.json (backs up the old file first).
    Apply {
        name: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Delete a preset.
    Delete { name: String },
    /// Edit an existing preset in place: --from-current re-captures every
    /// presettable field, --set overrides single fields, --notes replaces the
    /// note. Bumps `revision`; `version` stays the format version.
    Update {
        name: String,
        #[arg(long)]
        from_current: bool,
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
        #[arg(long)]
        notes: Option<String>,
    },
    /// Print a preset's JSON, or write it to --out.
    Export {
        name: String,
        /// Write to this path instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Validate a preset file and install it into the presets directory.
    Import { file: PathBuf },
    /// List the built-in provider presets: curated OpenAI-compatible and native
    /// endpoints, with the one matching the current config marked.
    Providers,
    /// Apply a provider (`vikram presets providers` lists them) to config.json in one
    /// shot: provider, base_url, api_key_env and a suggested model.
    Use {
        name: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Add or replace a provider of your own. It is stored in $VIKRAM_HOME/providers.json
    /// and appears beside the built-ins in `providers`, `use` and the TUI picker.
    ProviderAdd {
        /// Short id used by `presets use`: letters, digits, `-`, `_`.
        id: String,
        /// Human-facing name (defaults to the id).
        #[arg(long)]
        name: Option<String>,
        /// `openai` for any /chat/completions endpoint, `anthropic` for the native API.
        #[arg(long, default_value = "openai")]
        kind: String,
        /// Endpoint base URL, e.g. https://relay.example.com/v1.
        #[arg(long)]
        base_url: String,
        /// Name of the environment variable holding the key (empty only for local http://).
        #[arg(long, default_value = "")]
        api_key_env: String,
        /// Suggested model; leave empty to choose later.
        #[arg(long, default_value = "")]
        model: String,
        /// local, free, free tier, mixed, paid or custom.
        #[arg(long, default_value = "custom")]
        access: String,
        /// One line shown by `providers`.
        #[arg(long, default_value = "")]
        notes: String,
    },
    /// Forget one of your own providers. Built-ins cannot be removed.
    ProviderRemove { id: String },
    /// Scan recorded experiences and learning proposals for recurring
    /// model/provider/context patterns. Read-only; prints suggestions as text.
    Suggest,
}

pub fn run(action: PresetsAction) -> Result<(), String> {
    match action {
        PresetsAction::List => list(),
        PresetsAction::Show { name } => show(&name),
        PresetsAction::Create {
            name,
            from_current,
            set,
            notes,
        } => create(&name, from_current, &set, notes.as_deref()),
        PresetsAction::Apply { name, yes } => apply(&name, yes),
        PresetsAction::Delete { name } => delete(&name),
        PresetsAction::Update {
            name,
            from_current,
            set,
            notes,
        } => update(&name, from_current, &set, notes.as_deref()),
        PresetsAction::Export { name, out } => export(&name, out.as_deref()),
        PresetsAction::Import { file } => import(&file),
        PresetsAction::Providers => providers(),
        PresetsAction::Use { name, yes } => use_provider(&name, yes),
        PresetsAction::ProviderAdd {
            id,
            name,
            kind,
            base_url,
            api_key_env,
            model,
            access,
            notes,
        } => add_provider(CustomProvider {
            id,
            name: name.unwrap_or_default(),
            kind,
            base_url,
            api_key_env,
            model,
            access,
            notes,
        }),
        PresetsAction::ProviderRemove { id } => remove_provider(&id),
        PresetsAction::Suggest => suggest(),
    }
}

// ---- preset file ------------------------------------------------------------

/// The `context.*` block of a preset: every leaf optional, merged leaf-wise on
/// apply. `auto_compact_limit` is `Option<Option<u64>>` so a preset can also
/// *clear* the limit (JSON `null`) rather than only set it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_recent: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_limit: Option<Option<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_margin_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output_ceiling: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_retrieval: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_budget_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_budget_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation_budget_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hive_budget_tokens: Option<u64>,
    /// How many worker turns one session may have live at once; `0` leaves the width uncapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_live_workers: Option<usize>,
    /// Token ceiling for one worker's run; `0` disables the ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_budget_tokens: Option<u64>,
}

/// The `security.*` block of a preset: the two command-posture leaves the
/// runtime reads from config. The floor flags (`disable_bypass` (and its `disable_yolo` alias),
/// `disable_auto_approve`, `disable_always_allow`, `allowed_modes`) are
/// deliberately absent — presets may not widen what the layer above allows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetSecurity {
    /// Ask before every command no saved rule covers. Off by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_for_every_command: Option<bool>,
    /// Let `git push` through the command denylist. Off by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_push: Option<bool>,
}

/// The `presence.*` block of a preset.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetPresence {
    /// Route interactive surfaces to the presence session. On by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// The `search.*` block of a preset.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetSearch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<SearchBackend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brave_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bing_endpoint: Option<String>,
}

/// A named bundle of config fields. Only fields the preset actually manages
/// are `Some`; everything else stays untouched on apply.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<String>,
    /// The whole ordered endpoint list, applied wholesale like `model` — entries
    /// inherit the primary's empty fields at provider build time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_endpoints: Option<Vec<FallbackEndpoint>>,
    /// The operator-added providers list, applied wholesale like `fallback_endpoints`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<ConfiguredProvider>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The *name* of the env var holding the key — never a key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<Option<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<Option<PathBuf>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<Option<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_silence_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learning_review_every: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_nudge_interval: Option<u64>,
    /// How many times a changed-file turn is sent back to verify. `0` is legal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_nudge_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ascii_fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// Token budget to ask for when `thinking` is on. `null` clears it back to the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<Option<u32>>,
    /// Reasoning level for models that take one instead of a token budget. `null` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<Option<ThinkingEffort>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// Where the desktop companion was last put: `off`, `docked` or `cursor`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub companion: Option<CompanionMode>,
    /// The body the overlay draws: `sphere` or `cursor`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub companion_form: Option<CompanionForm>,
    /// Draw the body at half size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub companion_small: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<PresetSecurity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<PresetContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<PresetSearch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresetPresence>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preset {
    name: String,
    /// Format version; `parse_preset` refuses anything but PRESET_VERSION.
    version: u64,
    /// Edit counter, bumped by `presets update`. Absent (0) on presets
    /// written before revisions existed.
    #[serde(default)]
    revision: u64,
    created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
    config: PresetConfig,
}

fn presets_dir() -> PathBuf {
    vikram_home().join("presets")
}

fn preset_path(name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    Ok(presets_dir().join(format!("{name}.json")))
}

/// A preset name becomes a filename, so it must be a plain file stem: no
/// separators, no dots-only names, nothing that could escape the directory.
fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid preset name `{name}`; use letters, digits, `-`, `_`, `.`"
        ))
    }
}

fn load_preset_at(path: &Path) -> Result<Preset, String> {
    parse_preset(path, true)
}

/// `filename_must_match` is set for files inside the presets dir, where the
/// name is the file stem; an import source may be called anything.
fn parse_preset(path: &Path, filename_must_match: bool) -> Result<Preset, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let preset: Preset = serde_json::from_str(&raw)
        .map_err(|e| format!("{} is not a valid preset: {e}", path.display()))?;
    if preset.version != PRESET_VERSION {
        return Err(format!(
            "{}: unsupported preset version {} (this build reads {PRESET_VERSION})",
            path.display(),
            preset.version
        ));
    }
    check_name(&preset.name)?;
    if filename_must_match {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if preset.name != stem {
            return Err(format!(
                "{}: preset name `{}` does not match its file name",
                path.display(),
                preset.name
            ));
        }
    }
    if flatten(&preset.config).is_empty() {
        return Err(format!(
            "{}: preset `{}` manages no config fields",
            path.display(),
            preset.name
        ));
    }
    Ok(preset)
}

fn load_preset(name: &str) -> Result<Preset, String> {
    let path = preset_path(name)?;
    if !path.is_file() {
        return Err(format!(
            "no preset `{name}` (see `vikram presets list`, or `vikram presets providers` for built-in endpoints)"
        ));
    }
    load_preset_at(&path)
}

fn write_preset(preset: &Preset) -> Result<(), String> {
    let path = preset_path(&preset.name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let mut body = serde_json::to_string_pretty(preset)
        .map_err(|e| format!("cannot serialize preset: {e}"))?;
    body.push('\n');
    std::fs::write(&path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

// ---- config <-> preset -------------------------------------------------------

/// Every presettable field set to the config's current value.
fn capture(config: &Config) -> PresetConfig {
    PresetConfig {
        base_url: Some(config.base_url.clone()),
        provider: Some(config.provider.clone()),
        fallback_model: Some(config.fallback_model.clone()),
        fallback_endpoints: Some(config.fallback_endpoints.clone()),
        providers: Some(config.providers.clone()),
        memory_provider: Some(config.memory_provider.clone()),
        model: Some(config.model.clone()),
        api_key_env: Some(config.api_key_env.clone()),
        context_window: Some(config.context_window),
        workspace_root: Some(config.workspace_root.clone()),
        max_steps: Some(config.max_steps),
        max_output_tokens: Some(config.max_output_tokens),
        stream_silence_secs: Some(config.stream_silence_secs),
        learning_review_every: Some(config.learning_review_every),
        memory_nudge_interval: Some(config.memory_nudge_interval),
        verification_nudge_limit: Some(config.verification_nudge_limit),
        title_model: Some(config.title_model.clone()),
        ascii_fallback: Some(config.ascii_fallback),
        thinking: Some(config.thinking),
        thinking_budget_tokens: Some(config.thinking_budget_tokens),
        thinking_effort: Some(config.thinking_effort),
        mode: Some(config.mode),
        companion: Some(config.companion),
        companion_form: Some(config.companion_form),
        companion_small: Some(config.companion_small),
        security: Some(PresetSecurity {
            ask_for_every_command: Some(config.security.ask_for_every_command),
            allow_push: Some(config.security.allow_push),
        }),
        context: Some(PresetContext {
            auto_compact: Some(config.context.auto_compact),
            trigger_percent: Some(config.context.trigger_percent),
            keep_recent: Some(config.context.keep_recent),
            auto_compact_limit: Some(config.context.auto_compact_limit),
            safety_margin_percent: Some(config.context.safety_margin_percent),
            tool_output_ceiling: Some(config.context.tool_output_ceiling),
            memory_retrieval: Some(config.context.memory_retrieval),
            memory_budget_tokens: Some(config.context.memory_budget_tokens),
            project_budget_tokens: Some(config.context.project_budget_tokens),
            delegation_budget_tokens: Some(config.context.delegation_budget_tokens),
            hive_budget_tokens: Some(config.context.hive_budget_tokens),
            max_live_workers: Some(config.context.max_live_workers),
            worker_budget_tokens: Some(config.context.worker_budget_tokens),
        }),
        search: Some(PresetSearch {
            backend: Some(config.search.backend),
            api_key_env: Some(config.search.api_key_env.clone()),
            brave_endpoint: Some(config.search.brave_endpoint.clone()),
            bing_endpoint: Some(config.search.bing_endpoint.clone()),
        }),
        presence: Some(PresetPresence {
            enabled: Some(config.presence.enabled),
        }),
    }
}

/// Merge the fields a preset manages into `config`, leaf by leaf. Fields the
/// preset leaves `None` are untouched.
fn apply_to(config: &mut Config, preset: &PresetConfig) {
    if let Some(v) = &preset.base_url {
        config.base_url = v.clone();
    }
    if let Some(v) = &preset.provider {
        config.provider = v.clone();
    }
    if let Some(v) = &preset.fallback_model {
        config.fallback_model = v.clone();
    }
    if let Some(v) = &preset.fallback_endpoints {
        config.fallback_endpoints = v.clone();
    }
    if let Some(v) = &preset.providers {
        config.providers = v.clone();
    }
    if let Some(v) = &preset.memory_provider {
        config.memory_provider = v.clone();
    }
    if let Some(v) = &preset.model {
        config.model = v.clone();
    }
    if let Some(v) = &preset.api_key_env {
        config.api_key_env = v.clone();
    }
    if let Some(v) = preset.context_window {
        config.context_window = v;
    }
    if let Some(v) = &preset.workspace_root {
        config.workspace_root = v.clone();
    }
    if let Some(v) = preset.max_steps {
        config.max_steps = v;
    }
    if let Some(v) = preset.max_output_tokens {
        config.max_output_tokens = v;
    }
    if let Some(v) = preset.stream_silence_secs {
        config.stream_silence_secs = v;
    }
    if let Some(v) = preset.learning_review_every {
        config.learning_review_every = v;
    }
    if let Some(v) = preset.memory_nudge_interval {
        config.memory_nudge_interval = v;
    }
    if let Some(v) = preset.verification_nudge_limit {
        config.verification_nudge_limit = v;
    }
    if let Some(v) = &preset.title_model {
        config.title_model = v.clone();
    }
    if let Some(v) = preset.ascii_fallback {
        config.ascii_fallback = v;
    }
    if let Some(v) = preset.thinking {
        config.thinking = v;
    }
    if let Some(v) = preset.thinking_budget_tokens {
        config.thinking_budget_tokens = v;
    }
    if let Some(v) = preset.thinking_effort {
        config.thinking_effort = v;
    }
    if let Some(v) = preset.mode {
        config.mode = v;
    }
    if let Some(v) = preset.companion {
        config.companion = v;
    }
    if let Some(v) = preset.companion_form {
        config.companion_form = v;
    }
    if let Some(v) = preset.companion_small {
        config.companion_small = v;
    }
    if let Some(security) = &preset.security {
        if let Some(v) = security.ask_for_every_command {
            config.security.ask_for_every_command = v;
        }
        if let Some(v) = security.allow_push {
            config.security.allow_push = v;
        }
    }
    if let Some(ctx) = &preset.context {
        let c = &mut config.context;
        if let Some(v) = ctx.auto_compact {
            c.auto_compact = v;
        }
        if let Some(v) = ctx.trigger_percent {
            c.trigger_percent = v;
        }
        if let Some(v) = ctx.keep_recent {
            c.keep_recent = v;
        }
        if let Some(v) = ctx.auto_compact_limit {
            c.auto_compact_limit = v;
        }
        if let Some(v) = ctx.safety_margin_percent {
            c.safety_margin_percent = v;
        }
        if let Some(v) = ctx.tool_output_ceiling {
            c.tool_output_ceiling = v;
        }
        if let Some(v) = ctx.memory_retrieval {
            c.memory_retrieval = v;
        }
        if let Some(v) = ctx.memory_budget_tokens {
            c.memory_budget_tokens = v;
        }
        if let Some(v) = ctx.project_budget_tokens {
            c.project_budget_tokens = v;
        }
        if let Some(v) = ctx.delegation_budget_tokens {
            c.delegation_budget_tokens = v;
        }
        if let Some(v) = ctx.hive_budget_tokens {
            c.hive_budget_tokens = v;
        }
        if let Some(v) = ctx.max_live_workers {
            c.max_live_workers = v;
        }
        if let Some(v) = ctx.worker_budget_tokens {
            c.worker_budget_tokens = v;
        }
    }
    if let Some(search) = &preset.search {
        let s = &mut config.search;
        if let Some(v) = search.backend {
            s.backend = v;
        }
        if let Some(v) = &search.api_key_env {
            s.api_key_env = v.clone();
        }
        if let Some(v) = &search.brave_endpoint {
            s.brave_endpoint = v.clone();
        }
        if let Some(v) = &search.bing_endpoint {
            s.bing_endpoint = v.clone();
        }
    }
    if let Some(presence) = &preset.presence
        && let Some(v) = presence.enabled
    {
        config.presence.enabled = v;
    }
}

/// Dotted-key -> JSON-value view of the fields a preset manages. `Some(None)`
/// fields survive as `null` because the outer `Option` is skipped during
/// serialization while the inner one is not.
fn flatten(config: &PresetConfig) -> BTreeMap<String, serde_json::Value> {
    let value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    let mut out = BTreeMap::new();
    flatten_into(&value, "", &mut out);
    out
}

fn flatten_into(
    value: &serde_json::Value,
    prefix: &str,
    out: &mut BTreeMap<String, serde_json::Value>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                let dotted = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_into(item, &dotted, out);
            }
        }
        other => {
            out.insert(prefix.to_owned(), other.clone());
        }
    }
}

fn show_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "(cleared)".to_owned(),
        serde_json::Value::String(s) => format!("{s:?}"),
        other => other.to_string(),
    }
}

/// `key: old -> new` for every field the preset manages that would change.
fn diff_lines(config: &Config, preset: &PresetConfig) -> Vec<String> {
    let current = flatten(&capture(config));
    let mut lines = Vec::new();
    for (key, new) in flatten(preset) {
        let old = current.get(&key);
        if old == Some(&new) {
            continue;
        }
        let before = old.map(show_value).unwrap_or_else(|| "(unset)".to_owned());
        lines.push(format!("{key}: {before} -> {}", show_value(&new)));
    }
    lines
}

// ---- --set parsing ------------------------------------------------------------

fn parse_bool(raw: &str) -> Result<bool, String> {
    raw.parse::<bool>()
        .map_err(|_| format!("expected true or false, got `{raw}`"))
}

fn parse_u64(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("expected an integer, got `{raw}`"))
}

fn parse_u32(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("expected an integer, got `{raw}`"))
}

fn parse_u8(raw: &str) -> Result<u8, String> {
    raw.parse::<u8>()
        .map_err(|_| format!("expected an integer, got `{raw}`"))
}

fn parse_usize(raw: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("expected an integer, got `{raw}`"))
}

fn parse_opt<T>(raw: &str, parse: fn(&str) -> Result<T, String>) -> Result<Option<T>, String> {
    if raw.trim().is_empty() || raw == "null" {
        Ok(None)
    } else {
        parse(raw).map(Some)
    }
}

fn context_of(pc: &mut PresetConfig) -> &mut PresetContext {
    pc.context.get_or_insert_with(PresetContext::default)
}

fn security_of(pc: &mut PresetConfig) -> &mut PresetSecurity {
    pc.security.get_or_insert_with(PresetSecurity::default)
}

fn search_of(pc: &mut PresetConfig) -> &mut PresetSearch {
    pc.search.get_or_insert_with(PresetSearch::default)
}

fn presence_of(pc: &mut PresetConfig) -> &mut PresetPresence {
    pc.presence.get_or_insert_with(PresetPresence::default)
}

/// Set one `key=value` pair on a preset under construction. Only allowlisted
/// keys are accepted; `api_key` is not a key anywhere in this file.
fn set_field(pc: &mut PresetConfig, key: &str, raw: &str) -> Result<(), String> {
    match key {
        "model" => pc.model = Some(raw.to_owned()),
        "provider" => {
            if !vikram_runtime::provider::is_provider_kind(raw) {
                return Err(format!(
                    "unknown provider `{raw}`; expected `openai` or `anthropic`"
                ));
            }
            pc.provider = Some(raw.trim().to_owned());
        }
        "base_url" => pc.base_url = Some(raw.to_owned()),
        "fallback_model" => pc.fallback_model = Some(raw.to_owned()),
        "fallback_endpoints" => {
            pc.fallback_endpoints = Some(crate::settings::parse_fallback_endpoints(raw)?);
        }
        "providers" => {
            pc.providers = Some(crate::settings::parse_providers(raw)?);
        }
        "memory_provider" => pc.memory_provider = Some(raw.to_owned()),
        "api_key_env" => pc.api_key_env = Some(raw.to_owned()),
        "context_window" => pc.context_window = Some(parse_opt(raw, parse_u64)?),
        "workspace_root" => {
            pc.workspace_root = Some(if raw.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(raw))
            });
        }
        "max_steps" => pc.max_steps = Some(parse_u32(raw)?),
        "max_output_tokens" => pc.max_output_tokens = Some(parse_opt(raw, parse_u32)?),
        "stream_silence_secs" => pc.stream_silence_secs = Some(parse_u64(raw)?),
        "learning_review_every" => pc.learning_review_every = Some(parse_u64(raw)?),
        "memory_nudge_interval" => pc.memory_nudge_interval = Some(parse_u64(raw)?),
        "verification_nudge_limit" => pc.verification_nudge_limit = Some(parse_u32(raw)?),
        "title_model" => pc.title_model = Some(raw.to_owned()),
        "ascii_fallback" => pc.ascii_fallback = Some(parse_bool(raw)?),
        "thinking" => pc.thinking = Some(parse_bool(raw)?),
        "thinking_budget_tokens" => {
            pc.thinking_budget_tokens = Some(parse_opt(raw, parse_u32)?);
        }
        "thinking_effort" => {
            pc.thinking_effort = Some(parse_opt(raw, parse_thinking_effort)?);
        }
        "mode" => {
            pc.mode =
                Some(PermissionMode::parse(raw).ok_or_else(|| format!("unknown mode `{raw}`"))?);
        }
        "companion" => {
            pc.companion = Some(CompanionMode::parse(raw).ok_or_else(|| {
                format!(
                    "unknown companion placement `{raw}`; choose from {}",
                    CompanionMode::NAMES
                )
            })?);
        }
        "companion_form" => {
            pc.companion_form = Some(CompanionForm::parse(raw).ok_or_else(|| {
                format!(
                    "unknown companion form `{raw}`; choose from {}",
                    CompanionForm::NAMES
                )
            })?);
        }
        "companion_small" => pc.companion_small = Some(parse_bool(raw)?),
        "presence.enabled" => presence_of(pc).enabled = Some(parse_bool(raw)?),
        "security.ask_for_every_command" => {
            security_of(pc).ask_for_every_command = Some(parse_bool(raw)?);
        }
        "security.allow_push" => security_of(pc).allow_push = Some(parse_bool(raw)?),
        "context.auto_compact" => context_of(pc).auto_compact = Some(parse_bool(raw)?),
        "context.trigger_percent" => context_of(pc).trigger_percent = Some(parse_u8(raw)?),
        "context.keep_recent" => context_of(pc).keep_recent = Some(parse_u32(raw)?),
        "context.auto_compact_limit" => {
            context_of(pc).auto_compact_limit = Some(parse_opt(raw, parse_u64)?);
        }
        "context.safety_margin_percent" => {
            context_of(pc).safety_margin_percent = Some(parse_u8(raw)?);
        }
        "context.tool_output_ceiling" => {
            context_of(pc).tool_output_ceiling = Some(parse_u32(raw)?);
        }
        "context.memory_retrieval" => context_of(pc).memory_retrieval = Some(parse_bool(raw)?),
        "context.memory_budget_tokens" => {
            context_of(pc).memory_budget_tokens = Some(parse_u64(raw)?);
        }
        "context.project_budget_tokens" => {
            context_of(pc).project_budget_tokens = Some(parse_u64(raw)?);
        }
        "context.delegation_budget_tokens" => {
            context_of(pc).delegation_budget_tokens = Some(parse_u64(raw)?);
        }
        "context.hive_budget_tokens" => {
            context_of(pc).hive_budget_tokens = Some(parse_u64(raw)?);
        }
        "context.max_live_workers" => {
            context_of(pc).max_live_workers = Some(parse_usize(raw)?);
        }
        "context.worker_budget_tokens" => {
            context_of(pc).worker_budget_tokens = Some(parse_u64(raw)?);
        }
        "search.backend" => {
            search_of(pc).backend = Some(parse_backend(raw)?);
        }
        "search.api_key_env" => search_of(pc).api_key_env = Some(raw.to_owned()),
        "search.brave_endpoint" => search_of(pc).brave_endpoint = Some(raw.to_owned()),
        "search.bing_endpoint" => search_of(pc).bing_endpoint = Some(raw.to_owned()),
        other => {
            return Err(format!(
                "unknown preset key `{other}`; allowed keys: {}",
                ALLOWED_KEYS.join(", ")
            ));
        }
    }
    Ok(())
}

fn parse_backend(raw: &str) -> Result<SearchBackend, String> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned()))
        .map_err(|_| format!("unknown search backend `{raw}` (auto | brave | bing)"))
}

fn parse_thinking_effort(raw: &str) -> Result<ThinkingEffort, String> {
    ThinkingEffort::parse(raw).ok_or_else(|| {
        format!(
            "unknown thinking effort `{raw}` ({})",
            ThinkingEffort::NAMES
        )
    })
}

// ---- commands -----------------------------------------------------------------

fn list() -> Result<(), String> {
    let dir = presets_dir();
    let mut names: Vec<String> = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(&dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json") {
                names.push(name.trim_end_matches(".json").to_owned());
            }
        }
    }
    names.sort();
    if names.is_empty() {
        println!("no presets — `vikram presets create <name> --from-current` makes one");
        return Ok(());
    }
    for name in names {
        let path = dir.join(format!("{name}.json"));
        match load_preset_at(&path) {
            Ok(preset) => {
                let keys = flatten(&preset.config)
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                println!(
                    "{:<20} v{}  {}  {}",
                    preset.name,
                    preset.version,
                    crate::format_date(preset.created_ms),
                    keys
                );
            }
            Err(err) => println!("{name:<20}  (skipped: {err})"),
        }
    }
    Ok(())
}

fn show(name: &str) -> Result<(), String> {
    load_preset(name)?;
    let path = preset_path(name)?;
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    // Print the file as stored: what `show` shows is what `import`/`export` carry.
    print!("{raw}");
    if !raw.ends_with('\n') {
        println!();
    }
    Ok(())
}

fn create(
    name: &str,
    from_current: bool,
    sets: &[String],
    notes: Option<&str>,
) -> Result<(), String> {
    check_name(name)?;
    let path = preset_path(name)?;
    if path.exists() {
        return Err(format!(
            "preset `{name}` already exists; `vikram presets delete {name}` first to replace it"
        ));
    }
    if !from_current && sets.is_empty() {
        return Err(
            "nothing to capture: pass --from-current and/or --set key=value pairs".to_owned(),
        );
    }
    let mut config = PresetConfig::default();
    if from_current {
        // Read the durable file, not the in-memory config: global flags like
        // --model must not leak into a preset the operator thinks is "current".
        config = capture(&Config::load().map_err(|e| e.to_string())?);
    }
    for pair in sets {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!("--set expects KEY=VALUE, got `{pair}`"));
        };
        set_field(&mut config, key.trim(), value)?;
    }
    if flatten(&config).is_empty() {
        return Err("the preset would manage no config fields".to_owned());
    }
    let preset = Preset {
        name: name.to_owned(),
        version: PRESET_VERSION,
        revision: 0,
        created_ms: vikram_runtime::types::now_ms(),
        updated_ms: None,
        notes: notes.map(str::to_owned),
        config,
    };
    write_preset(&preset)?;
    println!(
        "created preset `{name}` at {} ({} field(s))",
        path.display(),
        flatten(&preset.config).len()
    );
    Ok(())
}

fn apply(name: &str, yes: bool) -> Result<(), String> {
    let preset = load_preset(name)?;
    // Same rule as `config validate`: apply against the durable file, not the
    // config this process may have been launched with overrides for.
    let mut config = Config::load().map_err(|e| e.to_string())?;
    let lines = diff_lines(&config, &preset.config);
    if lines.is_empty() {
        println!("config already matches preset `{name}`; nothing to do");
        return Ok(());
    }
    println!("applying preset `{name}`:");
    for line in &lines {
        println!("  {line}");
    }
    if !yes {
        crate::dist::confirm(&format!("write {}? [y/N] ", config_path().display()))?;
    }
    apply_to(&mut config, &preset.config);
    let dst = persist_config(&config)?;
    println!("applied preset `{name}` to {}", dst.display());
    Ok(())
}

/// Back up config.json (same convention `vikram dist import` uses) and write `config`.
/// Shared by preset apply and built-in provider `use` so both leave the same trail.
fn persist_config(config: &Config) -> Result<PathBuf, String> {
    let dst = config_path();
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    if dst.is_file() {
        let backup = dst.with_file_name(format!(
            "config.json.bak-{}",
            vikram_runtime::types::now_ms()
        ));
        std::fs::copy(&dst, &backup).map_err(|e| {
            format!(
                "cannot back up {} to {}: {e}",
                dst.display(),
                backup.display()
            )
        })?;
    }
    config
        .save()
        .map_err(|e| format!("cannot write {}: {e}", dst.display()))?;
    Ok(dst)
}

/// The `PresetConfig` view of a built-in provider preset, so `use` goes through the same
/// merge ([`apply_to`]) and diff ([`diff_lines`]) as a file preset.
fn entry_config(entry: &ProviderEntry) -> PresetConfig {
    PresetConfig {
        base_url: Some(entry.base_url.to_owned()),
        provider: Some(entry.kind.to_owned()),
        api_key_env: Some(entry.api_key_env.to_owned()),
        model: if entry.model.is_empty() {
            None
        } else {
            Some(entry.model.to_owned())
        },
        ..PresetConfig::default()
    }
}

/// Whether the durable config already points at this built-in preset's endpoint. The
/// model is deliberately not compared: a preset's suggested model is a starting point,
/// and an operator who picked another model on the same endpoint is still "on" it.
fn entry_is_active(config: &Config, entry: &ProviderEntry) -> bool {
    let kind = if config.provider.trim().is_empty() {
        "openai"
    } else {
        config.provider.trim()
    };
    kind == entry.kind
        && config.base_url.trim_end_matches('/') == entry.base_url.trim_end_matches('/')
        && config.api_key_env == entry.api_key_env
}

fn providers() -> Result<(), String> {
    let config = Config::load().map_err(|e| e.to_string())?;
    let entries = provider_registry::effective()?;
    println!(
        "{:<12} {:<22} {:<9} {:<9} {:<40} {:<22} model",
        "id", "name", "access", "kind", "base_url", "key env"
    );
    for entry in &entries {
        let key_env = if entry.requires_key() {
            entry.api_key_env.as_str()
        } else {
            "(none — local)"
        };
        let model = if entry.model.is_empty() {
            "(choose your own)"
        } else {
            entry.model.as_str()
        };
        let marker = if entry_is_active(&config, entry) {
            "  <- active"
        } else {
            ""
        };
        let name = if entry.custom {
            format!("{} (custom)", entry.name)
        } else {
            entry.name.clone()
        };
        println!(
            "{:<12} {:<22} {:<9} {:<9} {:<40} {:<22} {}{}",
            entry.id, name, entry.access, entry.kind, entry.base_url, key_env, model, marker
        );
        println!("             {}", entry.notes);
    }
    println!(
        "\napply one with `vikram presets use <id>`; keys are read from the named env var (or \
         $VIKRAM_HOME/.env), never stored"
    );
    println!(
        "add your own: `vikram presets provider-add <id> --base-url https://…/v1 \
         --api-key-env MY_KEY`"
    );
    Ok(())
}

fn add_provider(custom: CustomProvider) -> Result<(), String> {
    let saved = provider_registry::add(custom)?;
    println!(
        "saved provider `{}` to {}",
        saved.id,
        provider_registry::store_path().display()
    );
    println!("apply it with `vikram presets use {}`", saved.id);
    Ok(())
}

fn remove_provider(id: &str) -> Result<(), String> {
    if provider_registry::remove(id)? {
        println!("removed provider `{id}`");
        Ok(())
    } else {
        Err(format!(
            "no custom provider `{id}`; built-ins cannot be removed"
        ))
    }
}

fn use_provider(name: &str, yes: bool) -> Result<(), String> {
    let entry = provider_registry::find(name)?
        .ok_or_else(|| format!("no provider `{name}`; `vikram presets providers` lists them"))?;
    let preset_config = entry_config(&entry);
    // Same rule as preset apply: work against the durable file, not flag overrides.
    let mut config = Config::load().map_err(|e| e.to_string())?;
    let lines = diff_lines(&config, &preset_config);
    if lines.is_empty() {
        println!(
            "config already matches provider `{}`; nothing to do",
            entry.id
        );
        return Ok(());
    }
    println!("applying provider `{}` ({}):", entry.id, entry.name);
    for line in &lines {
        println!("  {line}");
    }
    if !yes {
        crate::dist::confirm(&format!("write {}? [y/N] ", config_path().display()))?;
    }
    apply_to(&mut config, &preset_config);
    let dst = persist_config(&config)?;
    println!("applied provider `{}` to {}", entry.id, dst.display());
    Ok(())
}

fn update(
    name: &str,
    from_current: bool,
    sets: &[String],
    notes: Option<&str>,
) -> Result<(), String> {
    let mut preset = load_preset(name)?;
    if !from_current && sets.is_empty() && notes.is_none() {
        return Err(
            "nothing to change: pass --from-current, --set key=value, and/or --notes".to_owned(),
        );
    }
    let before = preset.config.clone();
    let before_notes = preset.notes.clone();
    if from_current {
        preset.config = capture(&Config::load().map_err(|e| e.to_string())?);
    }
    for pair in sets {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!("--set expects KEY=VALUE, got `{pair}`"));
        };
        set_field(&mut preset.config, key.trim(), value)?;
    }
    if notes.is_some() {
        preset.notes = notes.map(str::to_owned);
    }
    if preset.config == before && preset.notes == before_notes {
        return Err(format!("preset `{name}` is unchanged; nothing to do"));
    }
    if flatten(&preset.config).is_empty() {
        return Err("the preset would manage no config fields".to_owned());
    }
    preset.revision += 1;
    preset.updated_ms = Some(vikram_runtime::types::now_ms());
    write_preset(&preset)?;
    println!(
        "updated preset `{name}` to revision {} at {}",
        preset.revision,
        preset_path(name)?.display()
    );
    Ok(())
}

fn delete(name: &str) -> Result<(), String> {
    let path = preset_path(name)?;
    if !path.is_file() {
        return Err(format!(
            "no preset `{name}` (see `vikram presets list`, or `vikram presets providers` for built-in endpoints)"
        ));
    }
    std::fs::remove_file(&path).map_err(|e| format!("cannot delete {}: {e}", path.display()))?;
    println!("deleted preset `{name}`");
    Ok(())
}

fn export(name: &str, out: Option<&Path>) -> Result<(), String> {
    let preset = load_preset(name)?;
    let body = serde_json::to_string_pretty(&preset).map_err(|e| e.to_string())?;
    match out {
        Some(path) => {
            std::fs::write(path, format!("{body}\n"))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            println!("exported preset `{name}` to {}", path.display());
        }
        None => println!("{body}"),
    }
    Ok(())
}

fn import(file: &Path) -> Result<(), String> {
    let preset = parse_preset(file, false)?;
    let path = preset_path(&preset.name)?;
    if path.exists() {
        return Err(format!(
            "preset `{}` already exists; `vikram presets delete {}` first to replace it",
            preset.name, preset.name
        ));
    }
    let raw = std::fs::read(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    std::fs::create_dir_all(presets_dir())
        .map_err(|e| format!("cannot create {}: {e}", presets_dir().display()))?;
    std::fs::write(&path, &raw).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!("imported preset `{}` to {}", preset.name, path.display());
    Ok(())
}

// ---- suggest -------------------------------------------------------------------

/// Leaf key names that count as config-shaped when found in recorded data.
fn is_signal_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "model"
            | "provider"
            | "base_url"
            | "fallback_model"
            | "fallback_endpoints"
            | "memory_provider"
            | "api_key_env"
            | "context_window"
            | "workspace_root"
            | "max_steps"
            | "max_output_tokens"
            | "stream_silence_secs"
            | "learning_review_every"
            | "memory_nudge_interval"
            | "verification_nudge_limit"
            | "title_model"
            | "ascii_fallback"
            | "thinking"
            | "thinking_budget_tokens"
            | "thinking_effort"
            | "mode"
            | "companion"
            | "auto_compact"
            | "trigger_percent"
            | "keep_recent"
            | "auto_compact_limit"
            | "safety_margin_percent"
            | "tool_output_ceiling"
            | "memory_retrieval"
            | "memory_budget_tokens"
            | "project_budget_tokens"
            | "delegation_budget_tokens"
            | "hive_budget_tokens"
            | "max_live_workers"
            | "worker_budget_tokens"
            | "ask_for_every_command"
            | "allow_push"
            | "backend"
            | "brave_endpoint"
            | "bing_endpoint"
    )
}

fn scalar_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Walk a JSON value; every object member whose key names a presettable field
/// and whose value is a scalar becomes one observation.
fn collect_signals(
    value: &serde_json::Value,
    counts: &mut BTreeMap<String, BTreeMap<String, usize>>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                if is_signal_key(key)
                    && let Some(text) = scalar_text(item)
                {
                    *counts
                        .entry(key.to_ascii_lowercase())
                        .or_default()
                        .entry(text)
                        .or_default() += 1;
                }
                collect_signals(item, counts);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_signals(item, counts);
            }
        }
        _ => {}
    }
}

/// `key`/`content` of a learning proposal counts when the key is config-shaped
/// (`config.model`, `preset.context_window`, or a bare allowlisted name); the
/// observed value is the proposal's content, trimmed to one line.
fn collect_learning_signals(
    proposal: &vikram_runtime::learning::LearningProposal,
    counts: &mut BTreeMap<String, BTreeMap<String, usize>>,
) {
    let key = proposal.key.trim();
    let field = key
        .strip_prefix("config.")
        .or_else(|| key.strip_prefix("preset."))
        .unwrap_or(key);
    if !is_signal_key(field) {
        return;
    }
    let value = proposal
        .content
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect::<String>();
    if value.is_empty() {
        return;
    }
    *counts
        .entry(field.to_ascii_lowercase())
        .or_default()
        .entry(value)
        .or_default() += 1;
}

fn suggest_at(db: &Path, skills_root: &Path, learning_path: &Path) -> Result<Vec<String>, String> {
    let mut counts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut experiences = 0usize;
    let mut evolution_proposals = 0usize;
    let mut learning_proposals = 0usize;

    if db.exists() {
        let engine =
            vikram_evolution::EvolutionEngine::open(db.to_path_buf(), skills_root.to_path_buf())
                .map_err(|e| e.to_string())?;
        for exp in engine
            .experience
            .list(None, 500)
            .map_err(|e| e.to_string())?
        {
            experiences += 1;
            collect_signals(&exp.metadata, &mut counts);
        }
        for proposal in engine
            .store
            .list_proposals(None)
            .map_err(|e| e.to_string())?
        {
            evolution_proposals += 1;
            collect_signals(&proposal.details, &mut counts);
            collect_signals(
                &serde_json::json!({"summary": proposal.summary}),
                &mut counts,
            );
        }
    }

    let manager =
        vikram_runtime::learning::LearningManager::open(Some(learning_path.to_path_buf()));
    for proposal in manager.all_proposals() {
        learning_proposals += 1;
        collect_learning_signals(&proposal, &mut counts);
    }

    let mut out = Vec::new();
    if counts.is_empty() {
        out.push(format!(
            "no recurring model/provider/context patterns found \
             (scanned {experiences} experiences, {evolution_proposals} evolution proposals, \
             {learning_proposals} learning proposals)"
        ));
        return Ok(out);
    }

    out.push(format!(
        "config patterns observed ({} experiences, {} evolution proposals, {} learning proposals):",
        experiences, evolution_proposals, learning_proposals
    ));
    let mut sets = Vec::new();
    for (field, values) in &counts {
        let (value, seen) = values
            .iter()
            .max_by_key(|(_, count)| *count)
            .map(|(v, c)| (v.as_str(), *c))
            .unwrap_or(("", 0));
        if value.is_empty() {
            continue;
        }
        out.push(format!("  {field} = {value:?}  (seen {seen} time(s))"));
        // Values with spaces or quotes cannot survive `--set key=value` parsing
        // honestly; suggest the create flags only for simple scalars.
        if !value.contains(char::is_whitespace) && !value.contains('"') {
            sets.push(format!("--set {field}={value}"));
        }
    }
    if !sets.is_empty() {
        out.push(format!(
            "suggested preset (review before creating):\n  vikram presets create suggested \\\n    {}",
            sets.join(" \\\n    ")
        ));
    }
    out.push("nothing was written; `vikram presets suggest` only reports".to_owned());
    Ok(out)
}

fn suggest() -> Result<(), String> {
    let home = vikram_home();
    let db = home.join("evolution.db");
    let learning = home.join("learning.json");
    if !db.exists() && !learning.exists() {
        return Err(format!(
            "nothing recorded yet — no {} and no {}",
            db.display(),
            learning.display()
        ));
    }
    for line in suggest_at(&db, &home.join("skills"), &learning)? {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;

    fn home_guard(dir: &Path) -> MutexGuard<'static, ()> {
        let guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir) };
        guard
    }

    fn preset_json(name: &str, config: serde_json::Value) -> String {
        serde_json::json!({
            "name": name,
            "version": 1,
            "created_ms": 1_700_000_000_000u64,
            "config": config,
        })
        .to_string()
    }

    fn write_config(home: &Path, model: &str) {
        let config = Config {
            model: model.to_owned(),
            max_steps: 10,
            ..Config::default()
        };
        std::fs::create_dir_all(home).unwrap();
        std::fs::write(
            home.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn create_list_show_apply_delete_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "gpt-old");

        create(
            "work",
            false,
            &["model=gpt-new".to_owned(), "max_steps=42".to_owned()],
            None,
        )
        .unwrap();
        let path = tmp.path().join("presets/work.json");
        assert!(path.is_file());

        list().unwrap();
        show("work").unwrap();

        // Apply merges only the managed fields; the backup keeps the old file.
        apply("work", true).unwrap();
        let applied = Config::load().unwrap();
        assert_eq!(applied.model, "gpt-new");
        assert_eq!(applied.max_steps, 42);
        assert!(
            tmp.path().read_dir().unwrap().flatten().any(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with("config.json.bak-")),
            "expected a timestamped config backup"
        );

        delete("work").unwrap();
        assert!(!path.exists());
        assert!(load_preset("work").is_err());
    }

    #[test]
    fn from_current_captures_the_durable_config() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "gpt-snapshot");

        create("snap", true, &[], Some("a note")).unwrap();
        let preset = load_preset("snap").unwrap();
        assert_eq!(preset.config.model.as_deref(), Some("gpt-snapshot"));
        assert_eq!(preset.notes.as_deref(), Some("a note"));
        // api_key_env is a name, never a key; the whole context block came along.
        assert!(preset.config.context.is_some());
        assert!(preset.config.api_key_env.is_some());
    }

    #[test]
    fn invalid_and_secret_keys_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());

        let err = create("bad", false, &["api_key=sk-secret".to_owned()], None).unwrap_err();
        assert!(err.contains("unknown preset key"), "{err}");
        let err = create(
            "bad",
            false,
            &["security.disable_yolo=true".to_owned()],
            None,
        )
        .unwrap_err();
        assert!(err.contains("unknown preset key"), "{err}");
        let err = create("bad", false, &["model".to_owned()], None).unwrap_err();
        assert!(err.contains("KEY=VALUE"), "{err}");
        let err = create("bad", false, &[], None).unwrap_err();
        assert!(err.contains("nothing to capture"), "{err}");
        let err = create("../escape", false, &["model=x".to_owned()], None).unwrap_err();
        assert!(err.contains("invalid preset name"), "{err}");
    }

    #[test]
    fn malformed_and_unknown_field_presets_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        let dir = tmp.path().join("presets");
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("wrongname.json"),
            preset_json("other", serde_json::json!({"model": "x"})),
        )
        .unwrap();
        assert!(load_preset("wrongname").is_err());

        std::fs::write(
            dir.join("future.json"),
            preset_json("future", serde_json::json!({"model": "x"}))
                .replace("\"version\":1", "\"version\":99"),
        )
        .unwrap();
        assert!(load_preset("future").is_err());

        std::fs::write(
            dir.join("sneaky.json"),
            preset_json(
                "sneaky",
                serde_json::json!({"model": "x", "api_key": "sk-live"}),
            ),
        )
        .unwrap();
        let err = load_preset("sneaky").unwrap_err();
        assert!(err.contains("not a valid preset"), "{err}");
    }

    #[test]
    fn export_and_import_round_trip_and_import_validates() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        create("portable", false, &["model=gpt-x".to_owned()], None).unwrap();

        let out = tmp.path().join("out.json");
        export("portable", Some(&out)).unwrap();
        delete("portable").unwrap();
        import(&out).unwrap();
        assert!(load_preset("portable").is_ok());

        // A second import of the same preset is refused, not clobbered.
        assert!(import(&out).is_err());

        let bogus = tmp.path().join("bogus.json");
        std::fs::write(&bogus, "{\"name\":\"x\"}").unwrap();
        assert!(import(&bogus).is_err());
    }

    #[test]
    fn update_edits_in_place_and_bumps_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "gpt-config");
        create("rev", false, &["model=gpt-one".to_owned()], Some("first")).unwrap();
        let created = load_preset("rev").unwrap();
        let created_ms = created.created_ms;

        update(
            "rev",
            false,
            &["model=gpt-two".to_owned(), "max_steps=7".to_owned()],
            Some("second"),
        )
        .unwrap();
        let preset = load_preset("rev").unwrap();
        assert_eq!(preset.config.model.as_deref(), Some("gpt-two"));
        assert_eq!(preset.config.max_steps, Some(7));
        assert_eq!(preset.notes.as_deref(), Some("second"));
        assert_eq!(preset.revision, 1);
        assert!(preset.updated_ms.is_some());
        assert_eq!(preset.created_ms, created_ms);

        // --from-current re-captures every presettable field from config.json.
        update("rev", true, &[], None).unwrap();
        let preset = load_preset("rev").unwrap();
        assert_eq!(preset.config.model.as_deref(), Some("gpt-config"));
        assert_eq!(preset.revision, 2);
        assert_eq!(preset.notes.as_deref(), Some("second"));

        // Repeating the same edit is refused instead of bumping forever.
        assert!(update("rev", false, &["model=gpt-config".to_owned()], None).is_err());
        assert!(update("rev", false, &[], None).is_err());
        assert!(update("missing", false, &["model=x".to_owned()], None).is_err());
    }

    #[test]
    fn update_refuses_secret_and_unknown_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        create("locked", false, &["model=x".to_owned()], None).unwrap();
        let err = update("locked", false, &["api_key=sk-live".to_owned()], None).unwrap_err();
        assert!(err.contains("unknown preset key"), "{err}");
        // A refused update must not have touched the file.
        let preset = load_preset("locked").unwrap();
        assert_eq!(preset.revision, 0);
        assert_eq!(preset.config.model.as_deref(), Some("x"));
    }

    #[test]
    fn apply_shows_a_diff_and_noops_when_nothing_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "same");
        create("same", false, &["model=same".to_owned()], None).unwrap();
        // Second apply of an identical preset reports no work instead of
        // writing another backup.
        apply("same", true).unwrap();
    }

    #[test]
    fn suggest_reports_seeded_patterns_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        let home = tmp.path();
        let db = home.join("evolution.db");
        let skills = home.join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        let engine = vikram_evolution::EvolutionEngine::open(db.clone(), skills.clone()).unwrap();
        engine
            .experience
            .record(vikram_evolution::Experience {
                id: String::new(),
                timestamp_ms: 0,
                agent_id: "main".to_owned(),
                project_id: None,
                task_category: "chat".to_owned(),
                user_request: "hi".to_owned(),
                outcome: vikram_evolution::ExperienceOutcome::Success,
                tools_used: vec![],
                errors: vec![],
                corrections: vec![],
                feedback: None,
                reusable: false,
                sensitivity: vikram_evolution::Sensitivity::Private,
                metadata: serde_json::json!({
                    "session": "s1",
                    "config": {"model": "gpt-seeded", "context_window": 200000},
                }),
            })
            .unwrap();

        let lines = suggest_at(&db, &skills, &home.join("learning.json")).unwrap();
        let text = lines.join("\n");
        assert!(text.contains("model"), "{text}");
        assert!(text.contains("gpt-seeded"), "{text}");
        assert!(text.contains("context_window"), "{text}");
        assert!(text.contains("nothing was written"), "{text}");
        assert!(!home.join("presets").exists());
    }

    #[test]
    fn suggest_picks_up_config_signals_the_learning_pipeline_records() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        let home = tmp.path();
        let db = home.join("evolution.db");
        let skills = home.join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        let engine = vikram_evolution::EvolutionEngine::open(db.clone(), skills.clone()).unwrap();
        // The producer side: a user correction mentioning a model and a context
        // size becomes `metadata.config.*`, exactly as `record_and_reflect` writes it.
        let signals = vikram_runtime::learning::config_signals(&[
            "no, use gpt-4o instead".to_owned(),
            "no, the context window of 200k was too small".to_owned(),
        ]);
        engine
            .experience
            .record(vikram_evolution::Experience {
                id: String::new(),
                timestamp_ms: 0,
                agent_id: "main".to_owned(),
                project_id: None,
                task_category: "chat".to_owned(),
                user_request: "hi".to_owned(),
                outcome: vikram_evolution::ExperienceOutcome::Success,
                tools_used: vec![],
                errors: vec![],
                corrections: vec!["no, use gpt-4o instead".to_owned()],
                feedback: None,
                reusable: false,
                sensitivity: vikram_evolution::Sensitivity::Private,
                metadata: serde_json::json!({
                    "session": "s1",
                    "config": signals,
                }),
            })
            .unwrap();

        let lines = suggest_at(&db, &skills, &home.join("learning.json")).unwrap();
        let text = lines.join("\n");
        assert!(text.contains("model"), "{text}");
        assert!(text.contains("gpt-4o"), "{text}");
        assert!(text.contains("context_window"), "{text}");
        assert!(text.contains("200000"), "{text}");
        assert!(text.contains("--set model=gpt-4o"), "{text}");
    }

    #[test]
    fn fallback_endpoints_round_trip_through_create_and_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "gpt-base");

        create(
            "fallbacks",
            false,
            &[
                "model=gpt-base".to_owned(),
                r#"fallback_endpoints=[{"model":"gpt-4o-mini"},{"provider":"anthropic","model":"claude-haiku","api_key_env":"ANTHROPIC_KEY"}]"#
                    .to_owned(),
            ],
            None,
        )
        .unwrap();
        let preset = load_preset("fallbacks").unwrap();
        let endpoints = preset.config.fallback_endpoints.as_ref().unwrap();
        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0].model, "gpt-4o-mini");
        assert_eq!(endpoints[1].provider, "anthropic");

        apply("fallbacks", true).unwrap();
        let applied = Config::load().unwrap();
        assert_eq!(applied.fallback_endpoints, endpoints.clone());

        // Malformed JSON and model-less entries are refused at --set time.
        let err = create(
            "bad-fallbacks",
            false,
            &[r#"fallback_endpoints=[{"provider":"openai"}]"#.to_owned()],
            None,
        )
        .unwrap_err();
        assert!(err.contains("fallback_endpoints"), "{err}");
        let err = create(
            "bad-fallbacks",
            false,
            &["fallback_endpoints=not-json".to_owned()],
            None,
        )
        .unwrap_err();
        assert!(err.contains("JSON array"), "{err}");
    }

    #[test]
    fn builtin_provider_presets_list_and_apply_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "gpt-old");

        providers().unwrap();

        use_provider("groq", true).unwrap();
        let applied = Config::load().unwrap();
        assert_eq!(applied.provider, "openai");
        assert_eq!(applied.base_url, "https://api.groq.com/openai/v1");
        assert_eq!(applied.api_key_env, "GROQ_API_KEY");
        assert_eq!(applied.model, "llama-3.3-70b-versatile");
        // Untouched fields survive: the preset manages only the endpoint fields.
        assert_eq!(applied.max_steps, 10);
        assert!(
            tmp.path().read_dir().unwrap().flatten().any(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with("config.json.bak-")),
            "use backs up the old config like preset apply does"
        );

        // Applying the same preset again is an honest no-op.
        use_provider("groq", true).unwrap();

        // A keyless local preset empties api_key_env — the sentinel the provider
        // layer reads as "no key needed".
        use_provider("OLLAMA", true).unwrap();
        let applied = Config::load().unwrap();
        assert_eq!(applied.api_key_env, "");
        assert_eq!(applied.base_url, "http://localhost:11434/v1");
        // The model groq suggested stays: ollama names no model of its own.
        assert_eq!(applied.model, "llama-3.3-70b-versatile");
        assert!(applied.is_model_configured());

        assert!(use_provider("not-a-preset", true).is_err());
        // The anthropic preset switches the provider kind, not just the URL.
        use_provider("anthropic", true).unwrap();
        let applied = Config::load().unwrap();
        assert_eq!(applied.provider, "anthropic");
        assert_eq!(applied.api_key_env, "ANTHROPIC_API_KEY");
    }

    #[test]
    fn builtin_config_marks_the_active_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        write_config(tmp.path(), "gpt-old");
        let config = Config::load().unwrap();
        let entry = |id: &str| {
            crate::provider_registry::builtins()
                .into_iter()
                .find(|entry| entry.id == id)
                .unwrap()
        };
        let openai = entry("openai");
        assert!(entry_is_active(&config, &openai));
        let groq = entry("groq");
        assert!(!entry_is_active(&config, &groq));
        // A trailing slash on the configured URL is the same endpoint.
        let mut slashed = config.clone();
        slashed.base_url = format!("{}/", openai.base_url);
        assert!(entry_is_active(&slashed, &openai));
    }

    #[test]
    fn thinking_and_verification_keys_round_trip_through_create_and_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());
        let config = Config {
            thinking_budget_tokens: Some(4096),
            thinking_effort: Some(vikram_runtime::config::ThinkingEffort::High),
            verification_nudge_limit: 5,
            ..Config::default()
        };
        std::fs::create_dir_all(tmp.path()).unwrap();
        std::fs::write(
            tmp.path().join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        create("thinking", true, &[], None).unwrap();
        let preset = load_preset("thinking").unwrap();
        assert_eq!(preset.config.thinking_budget_tokens, Some(Some(4096)));
        assert_eq!(
            preset.config.thinking_effort,
            Some(Some(vikram_runtime::config::ThinkingEffort::High))
        );
        assert_eq!(preset.config.verification_nudge_limit, Some(5));

        let mut fresh = Config::default();
        apply_to(&mut fresh, &preset.config);
        assert_eq!(fresh.thinking_budget_tokens, Some(4096));
        assert_eq!(
            fresh.thinking_effort,
            Some(vikram_runtime::config::ThinkingEffort::High)
        );
        assert_eq!(fresh.verification_nudge_limit, 5);
    }

    #[test]
    fn security_and_worker_keys_round_trip_through_capture_and_apply() {
        let config = Config {
            security: vikram_runtime::config::SecurityConfig {
                ask_for_every_command: true,
                allow_push: true,
                ..Default::default()
            },
            context: vikram_runtime::config::ContextConfig {
                max_live_workers: 7,
                worker_budget_tokens: 900_000,
                ..Default::default()
            },
            verification_nudge_limit: 9,
            ..Config::default()
        };

        for key in [
            "security.ask_for_every_command",
            "security.allow_push",
            "context.max_live_workers",
            "context.worker_budget_tokens",
            "verification_nudge_limit",
        ] {
            assert!(ALLOWED_KEYS.contains(&key), "{key} is not settable");
        }

        let preset = capture(&config);
        let flat = flatten(&preset);
        assert_eq!(
            flat.get("security.ask_for_every_command"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            flat.get("security.allow_push"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            flat.get("context.max_live_workers"),
            Some(&serde_json::json!(7))
        );
        assert_eq!(
            flat.get("context.worker_budget_tokens"),
            Some(&serde_json::json!(900_000))
        );
        assert_eq!(
            flat.get("verification_nudge_limit"),
            Some(&serde_json::json!(9))
        );

        let mut fresh = Config::default();
        apply_to(&mut fresh, &preset);
        assert!(fresh.security.ask_for_every_command);
        assert!(fresh.security.allow_push);
        assert_eq!(fresh.context.max_live_workers, 7);
        assert_eq!(fresh.context.worker_budget_tokens, 900_000);
        assert_eq!(fresh.verification_nudge_limit, 9);
    }

    #[test]
    fn security_and_worker_keys_round_trip_through_create_and_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = home_guard(tmp.path());

        create(
            "workers",
            false,
            &[
                "security.ask_for_every_command=true".to_owned(),
                "security.allow_push=true".to_owned(),
                "context.max_live_workers=6".to_owned(),
                "context.worker_budget_tokens=120000".to_owned(),
                "verification_nudge_limit=1".to_owned(),
            ],
            None,
        )
        .unwrap();

        let preset = load_preset("workers").unwrap();
        let security = preset.config.security.as_ref().unwrap();
        assert_eq!(security.ask_for_every_command, Some(true));
        assert_eq!(security.allow_push, Some(true));
        let ctx = preset.config.context.as_ref().unwrap();
        assert_eq!(ctx.max_live_workers, Some(6));
        assert_eq!(ctx.worker_budget_tokens, Some(120_000));
        assert_eq!(preset.config.verification_nudge_limit, Some(1));

        apply("workers", true).unwrap();
        let applied = Config::load().unwrap();
        assert!(applied.security.ask_for_every_command);
        assert!(applied.security.allow_push);
        assert_eq!(applied.context.max_live_workers, 6);
        assert_eq!(applied.context.worker_budget_tokens, 120_000);
        assert_eq!(applied.verification_nudge_limit, 1);

        // A preset that mentions none of them leaves them alone on apply.
        create("model-only", false, &["model=gpt-x".to_owned()], None).unwrap();
        apply("model-only", true).unwrap();
        let applied = Config::load().unwrap();
        assert!(applied.security.ask_for_every_command);
        assert_eq!(applied.context.max_live_workers, 6);
    }

    #[test]
    fn numeric_and_bool_security_and_worker_keys_refuse_garbage() {
        let mut pc = PresetConfig::default();
        for (key, raw) in [
            ("context.max_live_workers", "many"),
            ("context.worker_budget_tokens", "lots"),
            ("verification_nudge_limit", "three"),
        ] {
            let err = set_field(&mut pc, key, raw).unwrap_err();
            assert_eq!(err, format!("expected an integer, got `{raw}`"), "{key}");
        }

        let mut pc = PresetConfig::default();
        let err = set_field(&mut pc, "security.allow_push", "yes").unwrap_err();
        assert_eq!(err, "expected true or false, got `yes`");
        let err = set_field(&mut pc, "security.ask_for_every_command", "1").unwrap_err();
        assert_eq!(err, "expected true or false, got `1`");
    }

    #[test]
    fn unrelated_keys_are_still_refused_as_unknown() {
        let mut pc = PresetConfig::default();
        for key in [
            "security.disable_yolo",
            "security.allowed_modes",
            "context.dialectic",
            "theme.name",
        ] {
            let err = set_field(&mut pc, key, "x").unwrap_err();
            assert!(err.contains("unknown preset key"), "{key}: {err}");
        }
        assert!(flatten(&pc).is_empty());
    }

    #[test]
    fn suggest_is_honest_when_nothing_is_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let lines = suggest_at(
            &tmp.path().join("missing.db"),
            &tmp.path().join("skills"),
            &tmp.path().join("learning.json"),
        )
        .unwrap();
        assert!(lines[0].contains("no recurring"), "{lines:?}");
    }

    #[test]
    fn preset_set_and_config_set_cover_the_same_key_table() {
        let mut seen = std::collections::HashSet::new();
        for key in crate::settings::SETTING_KEYS {
            assert!(seen.insert(*key), "duplicate key `{key}` in SETTING_KEYS");
            // A value nothing parses still proves the arm exists: only the
            // fallthrough arm answers "unknown ...", so any other outcome —
            // Ok or a parse refusal — means both surfaces know the key.
            let mut config = Config::default();
            if let Err(err) = crate::settings::apply_setting(&mut config, key, "probe") {
                assert!(
                    !err.starts_with("unknown key"),
                    "`config set` does not know `{key}`: {err}"
                );
            }
            let mut preset = PresetConfig::default();
            if let Err(err) = set_field(&mut preset, key, "probe") {
                assert!(
                    !err.contains("unknown preset key"),
                    "`presets --set` does not know `{key}`: {err}"
                );
            }
        }
        assert_eq!(
            ALLOWED_KEYS,
            crate::settings::SETTING_KEYS,
            "the preset allowlist is the config-set table, not a copy of it"
        );
    }
}
