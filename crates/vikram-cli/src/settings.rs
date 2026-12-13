//! What can be changed, what each thing is called on disk, and what Enter does to it.
//!
//! There is one table, not two. `vikram config set <key> <value>` and the terminal's `/settings`
//! both go through [`apply_setting`], so a key the command accepts is a key the panel can write,
//! and a value the command refuses is refused by the panel in the same words.
//!
//! [`rows`] is the panel's view of that list: the label, the group it is drawn under, and the
//! value in force now. [`flip`] is the decision Enter makes, kept apart from the writing it needs
//! so the list can be tested without a runtime, a microphone or a desktop.
//!
//! The companion is the one row that is not a value in a file: it is a process this binary owns.
//! It is started here — its own link server on an ephemeral port, then the overlay binary next to
//! this one — and stopped here, so nothing else in the interface has to know how a sphere is
//! delivered.

use std::path::{Path, PathBuf};
use std::process::Command;

use vikram_contracts::PermissionMode;
use vikram_runtime::RuntimeHandle;
use vikram_runtime::config::{
    CompanionForm, CompanionMode, Config, ConfiguredProvider, FallbackEndpoint, ModeAvailability,
    ThinkingEffort,
};
use vikram_runtime::provider::is_provider_kind;
use vikram_voice::VoiceConfig;

/// Every key [`apply_setting`] accepts, spelled out once so `presets --set` offers the same
/// set and a test can prove the two tables never drift. The match below is the behaviour;
/// this list is the contract `config set`, the settings panel's docs and the preset allowlist
/// all quote.
pub(crate) const SETTING_KEYS: &[&str] = &[
    "model",
    "base_url",
    "api_key_env",
    "provider",
    "fallback_model",
    "memory_provider",
    "stream_silence_secs",
    "learning_review_every",
    "memory_nudge_interval",
    "verification_nudge_limit",
    "fallback_endpoints",
    "providers",
    "context_window",
    "workspace_root",
    "max_steps",
    "max_output_tokens",
    "ascii_fallback",
    "mode",
    "thinking",
    "thinking_budget_tokens",
    "thinking_effort",
    "title_model",
    "security.ask_for_every_command",
    "security.allow_push",
    "context.auto_compact",
    "context.trigger_percent",
    "context.keep_recent",
    "context.auto_compact_limit",
    "context.safety_margin_percent",
    "context.tool_output_ceiling",
    "context.memory_retrieval",
    "context.memory_budget_tokens",
    "context.delegation_budget_tokens",
    "context.hive_budget_tokens",
    "context.max_live_workers",
    "context.worker_budget_tokens",
    "context.project_budget_tokens",
    "search.backend",
    "search.api_key_env",
    "search.brave_endpoint",
    "search.bing_endpoint",
    "companion",
    "companion_form",
    "companion_small",
    "presence.enabled",
];

/// Whether `value` clears an optional field: an empty value or `null` writes `None`, the same
/// sentinel `presets --set`'s `parse_opt` honours, so `config set` can clear what it can set.
fn cleared(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || value == "null"
}

/// Apply one `key = value` to a configuration in memory.
///
/// This is the whole key table. The caller persists — `vikram config set` and the settings panel
/// both call `save()` afterwards, and neither has a second list of names to keep in step.
///
/// The error strings are the ones the command has always printed; the caller prefixes them with
/// `vikram: `, so `config set` output is unchanged. `mode` is the one key whose refusal names
/// where the decision came from rather than what the value should have been.
pub fn apply_setting(config: &mut Config, key: &str, value: &str) -> Result<(), String> {
    match key {
        "model" => {
            config.model = value.to_owned();
            sync_active_model(config);
            Ok(())
        }
        "base_url" => {
            let before = active_triple(config);
            config.base_url = value.to_owned();
            retarget_active_provider(config, &before);
            Ok(())
        }
        "api_key_env" => {
            let before = active_triple(config);
            config.api_key_env = value.to_owned();
            retarget_active_provider(config, &before);
            Ok(())
        }
        "provider" => {
            let kind = value.trim();
            if !is_provider_kind(kind) {
                return Err(format!(
                    "unknown provider `{value}`; expected `openai` or `anthropic`"
                ));
            }
            let before = active_triple(config);
            config.provider = if kind.is_empty() {
                "openai".to_owned()
            } else {
                kind.to_owned()
            };
            retarget_active_provider(config, &before);
            Ok(())
        }
        "fallback_model" => {
            config.fallback_model = value.to_owned();
            Ok(())
        }
        "memory_provider" => {
            config.memory_provider = value.to_owned();
            Ok(())
        }
        "stream_silence_secs" => value
            .parse::<u64>()
            .map(|v| config.stream_silence_secs = v)
            .map_err(|_| "expected an integer".to_owned()),
        "learning_review_every" => value
            .parse::<u64>()
            .map(|v| config.learning_review_every = v)
            .map_err(|_| "expected an integer".to_owned()),
        "memory_nudge_interval" => value
            .parse::<u64>()
            .map(|v| config.memory_nudge_interval = v)
            .map_err(|_| "expected an integer".to_owned()),
        "verification_nudge_limit" => value
            .parse::<u32>()
            .map(|v| config.verification_nudge_limit = v)
            .map_err(|_| "expected an integer".to_owned()),
        "fallback_endpoints" => {
            config.fallback_endpoints = parse_fallback_endpoints(value)?;
            // A materialized providers list stays the catalogue `/models` reads, so a
            // failover endpoint named here joins it now rather than at some later edit.
            // A still-legacy file is left alone: its fallbacks are derived on read.
            if !config.providers.is_empty() {
                config.materialize_providers();
            }
            Ok(())
        }
        "providers" => {
            config.providers = parse_providers(value)?;
            Ok(())
        }
        "context_window" => {
            if cleared(value) {
                config.context_window = None;
                Ok(())
            } else {
                value
                    .parse::<u64>()
                    .map(|v| config.context_window = Some(v))
                    .map_err(|_| "expected an integer".to_owned())
            }
        }
        "workspace_root" => {
            config.workspace_root = if cleared(value) {
                None
            } else {
                Some(PathBuf::from(value))
            };
            Ok(())
        }
        "max_steps" => value
            .parse::<u32>()
            .map(|v| config.max_steps = v)
            .map_err(|_| "expected an integer".to_owned()),
        "max_output_tokens" => {
            if cleared(value) {
                config.max_output_tokens = None;
                Ok(())
            } else {
                value
                    .parse::<u32>()
                    .map(|v| config.max_output_tokens = Some(v))
                    .map_err(|_| "expected an integer".to_owned())
            }
        }
        "ascii_fallback" => value
            .parse::<bool>()
            .map(|v| config.ascii_fallback = v)
            .map_err(|_| "expected true or false".to_owned()),
        "mode" => match PermissionMode::parse(value) {
            Some(mode) => {
                if let Some((rule, layer)) =
                    ModeAvailability::resolve(&config.security).refusal(mode)
                {
                    return Err(format!(
                        "mode `{}` is refused by {layer}: {rule}",
                        mode.as_str()
                    ));
                }
                config.mode = mode;
                Ok(())
            }
            None => Err(format!(
                "unknown mode `{value}`; choose from {}",
                ModeAvailability::resolve(&config.security)
                    .available()
                    .iter()
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
        "thinking" => value
            .parse::<bool>()
            .map(|v| config.thinking = v)
            .map_err(|_| "expected true or false".to_owned()),
        "thinking_budget_tokens" => {
            if cleared(value) {
                config.thinking_budget_tokens = None;
                Ok(())
            } else {
                value
                    .parse::<u32>()
                    .map(|v| config.thinking_budget_tokens = Some(v))
                    .map_err(|_| "expected an integer".to_owned())
            }
        }
        "thinking_effort" => {
            if cleared(value) {
                config.thinking_effort = None;
                Ok(())
            } else {
                ThinkingEffort::parse(value)
                    .map(|v| config.thinking_effort = Some(v))
                    .ok_or_else(|| {
                        format!(
                            "unknown thinking effort `{value}` ({})",
                            ThinkingEffort::NAMES
                        )
                    })
            }
        }
        "title_model" => {
            config.title_model = value.to_owned();
            Ok(())
        }
        "context.auto_compact" => value
            .parse::<bool>()
            .map(|v| config.context.auto_compact = v)
            .map_err(|_| "expected true or false".to_owned()),
        "context.trigger_percent" => value
            .parse::<u8>()
            .map(|v| config.context.trigger_percent = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.keep_recent" => value
            .parse::<u32>()
            .map(|v| config.context.keep_recent = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.auto_compact_limit" => {
            if cleared(value) {
                config.context.auto_compact_limit = None;
                Ok(())
            } else {
                value
                    .parse::<u64>()
                    .map(|v| config.context.auto_compact_limit = Some(v))
                    .map_err(|_| "expected an integer".to_owned())
            }
        }
        "context.safety_margin_percent" => value
            .parse::<u8>()
            .map(|v| config.context.safety_margin_percent = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.tool_output_ceiling" => value
            .parse::<u32>()
            .map(|v| config.context.tool_output_ceiling = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.memory_retrieval" => value
            .parse::<bool>()
            .map(|v| config.context.memory_retrieval = v)
            .map_err(|_| "expected true or false".to_owned()),
        "context.memory_budget_tokens" => value
            .parse::<u64>()
            .map(|v| config.context.memory_budget_tokens = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.delegation_budget_tokens" => value
            .parse::<u64>()
            .map(|v| config.context.delegation_budget_tokens = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.hive_budget_tokens" => value
            .parse::<u64>()
            .map(|v| config.context.hive_budget_tokens = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.max_live_workers" => value
            .parse::<usize>()
            .map(|v| config.context.max_live_workers = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.worker_budget_tokens" => value
            .parse::<u64>()
            .map(|v| config.context.worker_budget_tokens = v)
            .map_err(|_| "expected an integer".to_owned()),
        "context.project_budget_tokens" => value
            .parse::<u64>()
            .map(|v| config.context.project_budget_tokens = v)
            .map_err(|_| "expected an integer".to_owned()),
        "search.backend" => serde_json::from_value::<vikram_runtime::config::SearchBackend>(
            serde_json::Value::String(value.to_owned()),
        )
        .map(|v| config.search.backend = v)
        .map_err(|_| "unknown search backend (auto | brave | bing)".to_owned()),
        "search.api_key_env" => {
            config.search.api_key_env = value.to_owned();
            Ok(())
        }
        "search.brave_endpoint" => {
            config.search.brave_endpoint = value.to_owned();
            Ok(())
        }
        "search.bing_endpoint" => {
            config.search.bing_endpoint = value.to_owned();
            Ok(())
        }
        "security.ask_for_every_command" => value
            .parse::<bool>()
            .map(|v| config.security.ask_for_every_command = v)
            .map_err(|_| "expected true or false".to_owned()),
        "security.allow_push" => value
            .parse::<bool>()
            .map(|v| config.security.allow_push = v)
            .map_err(|_| "expected true or false".to_owned()),
        "presence.enabled" => value
            .parse::<bool>()
            .map(|v| config.presence.enabled = v)
            .map_err(|_| "expected true or false".to_owned()),
        "companion" => match CompanionMode::parse(value) {
            Some(mode) => {
                config.companion = mode;
                Ok(())
            }
            None => Err(format!(
                "unknown companion placement `{value}`; choose from {}",
                CompanionMode::NAMES
            )),
        },
        "companion_form" => match CompanionForm::parse(value) {
            Some(form) => {
                config.companion_form = form;
                Ok(())
            }
            None => Err(format!(
                "unknown companion form `{value}`; choose from {}",
                CompanionForm::NAMES
            )),
        },
        "companion_small" => value
            .parse::<bool>()
            .map(|v| config.companion_small = v)
            .map_err(|_| "expected true or false".to_owned()),
        other => Err(format!("unknown key `{other}`")),
    }
}

/// Parse the `fallback_endpoints` JSON array `config set` (and `presets --set`) accepts.
///
/// Every entry must name a `model`: provider, `base_url` and `api_key_env` inherit the primary
/// when empty, so the model is the one field that cannot be guessed — the provider layer skips
/// a model-less entry silently, which would leave the operator thinking a fallback exists when
/// none does. `provider`, when given, must be a kind the runtime can build. `[]` clears the
/// list.
pub(crate) fn parse_fallback_endpoints(value: &str) -> Result<Vec<FallbackEndpoint>, String> {
    let endpoints: Vec<FallbackEndpoint> = serde_json::from_str(value.trim()).map_err(|err| {
        format!("fallback_endpoints must be a JSON array of endpoint objects: {err}")
    })?;
    for (index, endpoint) in endpoints.iter().enumerate() {
        if endpoint.model.trim().is_empty() {
            return Err(format!(
                "fallback_endpoints[{index}]: `model` is required; `provider`, `base_url` and \
                 `api_key_env` inherit the primary when empty"
            ));
        }
        if !is_provider_kind(&endpoint.provider) {
            return Err(format!(
                "fallback_endpoints[{index}]: unknown provider `{}`; expected `openai` or \
                 `anthropic`",
                endpoint.provider
            ));
        }
    }
    Ok(endpoints)
}

/// The endpoint triple `config set` is about to move, as a provider entry to match against.
fn active_triple(config: &Config) -> ConfiguredProvider {
    ConfiguredProvider {
        name: String::new(),
        provider: config.provider.clone(),
        base_url: config.base_url.clone(),
        api_key_env: config.api_key_env.clone(),
        model: String::new(),
        context_window: None,
    }
}

/// Keep the listed copy of the active provider in step when its model is set directly:
/// the single-provider fields and the providers list are two spellings of one choice, and
/// letting them disagree would list the active endpoint twice under `/models`.
fn sync_active_model(config: &mut Config) {
    if config.providers.is_empty() {
        return;
    }
    let active = active_triple(config);
    match config
        .providers
        .iter_mut()
        .find(|entry| entry.same_endpoint(&active))
    {
        Some(entry) => entry.model = config.model.clone(),
        None => config.materialize_providers(),
    }
}

/// The endpoint-field twin of [`sync_active_model`]: when `base_url`, `provider` or
/// `api_key_env` moves the active endpoint, the listed entry that named the old endpoint
/// moves with it instead of staying behind as a stale second provider.
fn retarget_active_provider(config: &mut Config, before: &ConfiguredProvider) {
    if config.providers.is_empty() {
        return;
    }
    match config
        .providers
        .iter_mut()
        .find(|entry| entry.same_endpoint(before))
    {
        Some(entry) => {
            entry.provider = config.provider.clone();
            entry.base_url = config.base_url.clone();
            entry.api_key_env = config.api_key_env.clone();
        }
        None => config.materialize_providers(),
    }
}

/// Parse the `providers` JSON array `config set` accepts: the operator-added providers
/// `/provider` manages and `/models` aggregates over. Every entry must name a `base_url`
/// and a buildable provider kind; `[]` clears the list back to the legacy single-provider
/// reading, exactly as `fallback_endpoints` clears its own.
pub(crate) fn parse_providers(value: &str) -> Result<Vec<ConfiguredProvider>, String> {
    let providers: Vec<ConfiguredProvider> = serde_json::from_str(value.trim())
        .map_err(|err| format!("providers must be a JSON array of provider objects: {err}"))?;
    for (index, provider) in providers.iter().enumerate() {
        if provider.base_url.trim().is_empty() {
            return Err(format!(
                "providers[{index}]: `base_url` is required; `name` defaults to the endpoint's name"
            ));
        }
        if !is_provider_kind(&provider.provider) {
            return Err(format!(
                "providers[{index}]: unknown provider `{}`; expected `openai` or `anthropic`",
                provider.provider
            ));
        }
    }
    Ok(providers
        .into_iter()
        .map(ConfiguredProvider::normalized)
        .collect())
}

/// The spelling the config keys use for a boolean. One place, so a voice row and a config row
/// cannot disagree about what `true` looks like.
pub fn bool_text(on: bool) -> &'static str {
    if on { "true" } else { "false" }
}

/// The group a row is drawn under. The note names them in this order, so the panel's shape is
/// stated once instead of guessed at from the row order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Interface,
    Voice,
    Runtime,
    Companion,
}

impl Section {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interface => "interface",
            Self::Voice => "voice",
            Self::Runtime => "runtime",
            Self::Companion => "companion",
        }
    }
}

/// One line of the panel: what it is called, what it currently is, and the id Enter hands back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingRow {
    pub section: Section,
    pub label: &'static str,
    /// The value in force *now* — the live one for anything the interface owns, the saved one for
    /// anything the file owns. A row that shows a default instead of the current value is a row
    /// that cannot be trusted with the next press.
    pub detail: String,
    pub id: &'static str,
}

/// What only the running interface knows. The rest of the panel reads the same files the command
/// reads; these three are choices this process holds in memory.
#[derive(Clone, Copy, Debug)]
pub struct Live {
    pub ascii: bool,
    pub show_bots: bool,
    pub mode: PermissionMode,
}

/// The panel's rows, in the order they are drawn: four groups, no header rows.
pub fn rows(config: &Config, voice: &VoiceConfig, live: &Live) -> Vec<SettingRow> {
    let switch = |on: bool| if on { "on" } else { "off" }.to_owned();
    // A transcription or speech stage is inert while voice itself is off, and saying only `on`
    // there would promise a microphone that will never open.
    let stage = |on: bool| {
        if voice.enabled {
            switch(on)
        } else {
            format!("{} · voice off", switch(on))
        }
    };
    vec![
        SettingRow {
            section: Section::Interface,
            label: "glyphs",
            detail: if live.ascii { "ascii" } else { "unicode" }.to_owned(),
            id: "glyphs",
        },
        SettingRow {
            section: Section::Interface,
            label: "bots pane",
            detail: if live.show_bots { "shown" } else { "hidden" }.to_owned(),
            id: "bots",
        },
        SettingRow {
            section: Section::Voice,
            label: "voice",
            detail: switch(voice.enabled),
            id: "voice",
        },
        SettingRow {
            section: Section::Voice,
            label: "stt",
            detail: stage(voice.stt_enabled),
            id: "stt",
        },
        SettingRow {
            section: Section::Voice,
            label: "tts",
            detail: stage(voice.tts_enabled),
            id: "tts",
        },
        SettingRow {
            section: Section::Runtime,
            label: "approval mode",
            detail: live.mode.as_str().to_owned(),
            id: "mode",
        },
        SettingRow {
            section: Section::Runtime,
            label: "thinking",
            detail: switch(config.thinking),
            id: "thinking",
        },
        SettingRow {
            section: Section::Runtime,
            label: "auto-compact",
            detail: switch(config.context.auto_compact),
            id: "auto-compact",
        },
        SettingRow {
            section: Section::Runtime,
            label: "memory retrieval",
            detail: switch(config.context.memory_retrieval),
            id: "memory-retrieval",
        },
        SettingRow {
            section: Section::Runtime,
            label: "presence",
            detail: switch(config.presence.enabled),
            id: "presence",
        },
        SettingRow {
            section: Section::Companion,
            label: "companion",
            // The process, not the file: a saved `docked` with nothing on screen reads `off`,
            // because that is what is true.
            detail: state().as_str().to_owned(),
            id: "companion",
        },
        SettingRow {
            section: Section::Companion,
            label: "companion form",
            detail: config.companion_form.as_str().to_owned(),
            id: "companion-form",
        },
        SettingRow {
            section: Section::Companion,
            label: "companion small",
            detail: switch(config.companion_small),
            id: "companion-small",
        },
    ]
}

/// The note above the rows: the four groups and where the values are kept. Both files live in the
/// same home, so one directory is the honest answer and the paths never need a phantom row.
pub fn note() -> String {
    let sections = [
        Section::Interface,
        Section::Voice,
        Section::Runtime,
        Section::Companion,
    ]
    .iter()
    .map(|section| section.as_str())
    .collect::<Vec<_>>()
    .join(" · ");
    format!(
        "{sections} — saved in {}",
        home_short(&vikram_runtime::config::vikram_home())
    )
}

/// A path with the operator's home written as `~`, so the note stays one line in a panel that
/// clips it.
fn home_short(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

/// What Enter does to one row, decided but not yet done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// This run only: the terminal's own glyph set.
    Glyphs(bool),
    /// This run only: whether the bots pane is drawn.
    Bots(bool),
    /// A voice key, written through `voice.json`.
    Voice {
        label: &'static str,
        key: &'static str,
        value: bool,
    },
    /// A config key, written through [`apply_setting`] and `Config::save`.
    Config {
        label: &'static str,
        key: &'static str,
        value: String,
    },
    /// A posture step, written by the runtime's own persisting setter.
    Mode(PermissionMode),
    /// The desktop companion's next placement.
    Companion(CompanionMode),
}

/// Decide what one press of Enter changes. Nothing is written here, so an unknown row can be
/// proven to change nothing rather than merely claimed to.
pub fn flip(id: &str, config: &Config, voice: &VoiceConfig, live: &Live) -> Result<Change, String> {
    match id {
        "glyphs" => Ok(Change::Glyphs(!live.ascii)),
        "bots" => Ok(Change::Bots(!live.show_bots)),
        "voice" => Ok(Change::Voice {
            label: "voice",
            key: "enabled",
            value: !voice.enabled,
        }),
        "stt" => Ok(Change::Voice {
            label: "stt",
            key: "stt_enabled",
            value: !voice.stt_enabled,
        }),
        "tts" => Ok(Change::Voice {
            label: "tts",
            key: "tts_enabled",
            value: !voice.tts_enabled,
        }),
        "mode" => Ok(Change::Mode(next_mode(
            live.mode,
            &ModeAvailability::resolve(&config.security).available(),
        ))),
        "thinking" => Ok(Change::Config {
            label: "thinking",
            key: "thinking",
            value: (!config.thinking).to_string(),
        }),
        "auto-compact" => Ok(Change::Config {
            label: "auto-compact",
            key: "context.auto_compact",
            value: (!config.context.auto_compact).to_string(),
        }),
        "memory-retrieval" => Ok(Change::Config {
            label: "memory retrieval",
            key: "context.memory_retrieval",
            value: (!config.context.memory_retrieval).to_string(),
        }),
        "presence" => Ok(Change::Config {
            label: "presence",
            key: "presence.enabled",
            value: (!config.presence.enabled).to_string(),
        }),
        "companion" => Ok(Change::Companion(state().next())),
        "companion-form" => Ok(Change::Config {
            label: "companion form",
            key: "companion_form",
            value: config.companion_form.next().as_str().to_owned(),
        }),
        "companion-small" => Ok(Change::Config {
            label: "companion small",
            key: "companion_small",
            value: (!config.companion_small).to_string(),
        }),
        other => Err(format!("no setting `{other}`")),
    }
}

/// One step around the postures this machine permits, wrapping at the end.
///
/// A posture in force that a layer has since refused is not in the list, so the step lands on the
/// first permitted one instead of pretending the refusal is a member of the cycle.
pub fn next_mode(current: PermissionMode, available: &[PermissionMode]) -> PermissionMode {
    match available.iter().position(|mode| *mode == current) {
        Some(index) => available[(index + 1) % available.len()],
        None => available.first().copied().unwrap_or(current),
    }
}

/// Write one voice key to `voice.json`, and hand back the file it landed in.
///
/// The key table is [`crate::voice::apply_setting`]'s, not a copy: a voice key `vikram voice set`
/// accepts is a key the panel can flip. The file is validated before it is written, so the panel
/// cannot leave a configuration the voice stage will refuse at startup.
pub fn write_voice_setting(key: &str, value: &str) -> Result<PathBuf, String> {
    let mut voice = VoiceConfig::load().map_err(|err| err.to_string())?;
    crate::voice::apply_setting(&mut voice, key, value)?;
    voice.validate().map_err(|err| err.to_string())?;
    voice.save().map_err(|err| err.to_string())
}

/// Write one config key to the durable file, and hand back the file it landed in.
///
/// The file is read first so the write is the one `vikram config set` makes; nothing about the
/// running process changes, because the runtime reads its configuration once.
pub fn write_config_setting(key: &str, value: &str) -> Result<PathBuf, String> {
    let mut config = Config::load().map_err(|err| err.to_string())?;
    apply_setting(&mut config, key, value)?;
    config.save().map_err(|err| err.to_string())?;
    Ok(vikram_runtime::config::config_path())
}

/// Put the companion in `mode` and say, in one sentence, what is true afterwards.
///
/// `true` means a sphere is on screen in that mode. `false` means nothing is running and the text
/// names the real cause — a missing binary, a socket that refused, a child that exited at once.
/// The saved placement follows the process, never the other way round: a failed start writes
/// `off`, so the next launch does not try to bring back something that was never there.
pub fn set_companion(handle: &RuntimeHandle, mode: CompanionMode) -> (bool, String) {
    if !mode.is_on() {
        deactivate();
        return match remember(handle, CompanionMode::Off) {
            Ok(()) => (true, "companion: off".to_owned()),
            Err(err) => (false, format!("companion: off — {err}")),
        };
    }
    let tokio = match tokio::runtime::Handle::try_current() {
        Ok(tokio) => tokio,
        Err(err) => {
            return (
                false,
                format!("companion: off — its feed needs an async runtime: {err}"),
            );
        }
    };
    match activate(handle, tokio, mode) {
        Ok(url) => {
            // This overlay is a separate process with no runtime of its own, so it has no
            // voice: the sphere it draws is sight only. Voice for a TUI-launched companion
            // comes from the terminal's claimed voice worker (see /companion wiring in
            // terminal.rs); the standalone `vikram companion` process carries its own.
            let text = format!(
                "companion: {} — overlay on {url} (voice via the TUI voice stack)",
                mode.as_str()
            );
            match remember(handle, mode) {
                Ok(()) => (true, text),
                Err(err) => (
                    true,
                    format!("{text} (the choice could not be saved: {err})"),
                ),
            }
        }
        Err(err) => {
            // Nothing is on screen, so the file must not keep claiming a placement.
            let _ = remember(handle, CompanionMode::Off);
            (false, format!("companion: off — {err}"))
        }
    }
}

/// Whether a written config `key` should bring a running overlay back at `running`.
///
/// Only the form and small keys change what a running overlay drew, so only they earn a
/// respawn; the placement key (`companion`) already respawns through its own change, and a
/// flip while nothing is running — or while off — persists only and draws nothing.
pub(crate) fn respawn_after(key: &str, running: Option<CompanionMode>) -> Option<CompanionMode> {
    match running {
        Some(mode) if mode.is_on() && matches!(key, "companion_form" | "companion_small") => {
            Some(mode)
        }
        _ => None,
    }
}

/// The placement actually on screen, if any: the overlay this process started, else a recorded
/// one at the placement the file last saved. `Off` in the file means nothing is drawn, however
/// stale a record may look.
fn running_placement(handle: &RuntimeHandle) -> Option<CompanionMode> {
    let owned = state();
    if owned.is_on() {
        return Some(owned);
    }
    recorded()?;
    let saved = Config::load().unwrap_or_else(|_| handle.config());
    saved.companion.is_on().then_some(saved.companion)
}

/// After a config write in this process, bring a running overlay back up when the written key
/// changed how it draws ([`respawn_after`]). [`set_companion`] reads the form and small back
/// from the file and [`activate`] stops the old surface when they differ, so no spawn logic is
/// repeated here. `None` means nothing was respawned; `Some` is `set_companion`'s own outcome.
pub(crate) fn respawn_after_config_change(
    handle: &RuntimeHandle,
    key: &str,
) -> Option<(bool, String)> {
    let mode = respawn_after(key, running_placement(handle))?;
    Some(set_companion(handle, mode))
}

/// Record the placement in the config file. Nothing live reads it: the next launch does.
fn remember(handle: &RuntimeHandle, mode: CompanionMode) -> Result<(), String> {
    let mut config = Config::load().unwrap_or_else(|_| handle.config());
    apply_setting(&mut config, "companion", mode.as_str())?;
    config.save().map_err(|err| err.to_string())
}

/// The URL the overlay follows: this process's own link server, loopback only.
///
/// Port is the whole variable, and the token is deliberately not in it — the child reads
/// `VIKRAM_LINK_TOKEN` from its environment, so a URL that gets printed, logged or read out of
/// `ps` never carries a secret.
pub fn connect_url(port: u16) -> String {
    format!("ws://127.0.0.1:{port}/events")
}

/// The command line for one overlay. Pure, so the argv and the environment can be asserted on
/// without starting a process on somebody's desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionProgram {
    pub path: PathBuf,
    /// True when `path` is this `vikram`, which hosts the overlay behind a hidden subcommand.
    pub subcommand: bool,
}

fn overlay_command(
    program: &CompanionProgram,
    mode: CompanionMode,
    form: CompanionForm,
    small: bool,
    url: &str,
    token: &str,
) -> Command {
    let mut command = Command::new(&program.path);
    if program.subcommand {
        command.arg("companion-overlay");
    }
    command
        .arg("--mode")
        .arg(mode.as_str())
        .arg("--connect")
        .arg(url)
        .arg("--form")
        .arg(form.as_str());
    if small {
        command.arg("--small");
    }
    command
        .env("VIKRAM_LINK_TOKEN", token)
        // The overlay draws on its own surface; its own chatter on our terminal would paint over
        // the interface it was started from.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

/// The overlay next to this executable, in the one place an install puts it.
fn overlay_binary_in(directory: &Path) -> Result<PathBuf, String> {
    let name = if cfg!(windows) {
        "vikram-companion-overlay.exe"
    } else {
        "vikram-companion-overlay"
    };
    let candidate = directory.join(name);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "there is no {name} next to this vikram ({}), so nothing was started",
            directory.display()
        ))
    }
}

/// The overlay belonging to this build, or the reason there is none.
pub fn companion_binary() -> Result<CompanionProgram, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("cannot tell where this vikram lives: {err}"))?;
    let directory = exe
        .parent()
        .ok_or_else(|| format!("{} has no directory", exe.display()))?;
    match overlay_binary_in(directory) {
        Ok(path) => Ok(CompanionProgram {
            path,
            subcommand: false,
        }),
        // One binary install: the same executable answers `companion-overlay`.
        Err(_) => Ok(CompanionProgram {
            path: exe,
            subcommand: true,
        }),
    }
}

/// An overlay this process started: the child, the server feeding it, and where it connects.
struct Running {
    child: std::process::Child,
    shutdown: vikram_link::Shutdown,
    thread: Option<std::thread::JoinHandle<()>>,
    url: String,
    mode: CompanionMode,
    form: CompanionForm,
    small: bool,
}

impl Running {
    /// Stop the child, then the server. Nothing here touches an overlay this process did not
    /// start: the pid came from `spawn`, so it is ours whatever else is on the desktop.
    fn stop(mut self) {
        shutdown_child(&mut self.child);
        // Wake the accept loop, which returns as soon as it has seen the flag; the join handle is
        // dropped rather than waited on, because the thread owns nothing else we need and a
        // blocked `accept` on a listener we already stopped is not worth hanging the interface for.
        self.shutdown.stop();
        self.thread.take();
    }
}

/// Ask the child to leave. SIGTERM first — the sphere owns a Wayland surface and shutting down
/// politely lets it destroy its own window — then a bounded wait, then force, so a wedged overlay
/// cannot outlive the interface that started it.
#[cfg(unix)]
fn shutdown_child(child: &mut std::process::Child) {
    let pid = child.id();
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    // The pid is the one `spawn` handed us, so signalling it cannot reach a stranger's process.
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn shutdown_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The one overlay this process owns. A process-wide slot because the interface, the settings
/// panel and the shutdown all have to mean the same sphere; nothing here is per-session.
fn slot() -> std::sync::MutexGuard<'static, Option<Running>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<Running>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What is on screen now. A child that left on its own is reaped here, so the row stops claiming
/// a sphere after the desktop closed it.
pub fn state() -> CompanionMode {
    let mut slot = slot();
    let exited = slot
        .as_mut()
        .is_some_and(|run| matches!(run.child.try_wait(), Ok(Some(_))));
    if !exited {
        return slot.as_ref().map_or(CompanionMode::Off, |run| run.mode);
    }
    if let Some(run) = slot.take() {
        run.stop();
    }
    CompanionMode::Off
}

/// Stop the overlay if this process is running one, and any sphere another process left on the
/// desktop. Turning off what is already off is not an error and says nothing.
pub fn deactivate() -> bool {
    let owned = match slot().take() {
        Some(run) => {
            run.stop();
            true
        }
        None => false,
    };
    // The slot only knows children this process spawned. A sphere started by a previous terminal,
    // by `vikram companion`, or by hand is recorded on disk instead, so switching the row off means
    // off rather than "not mine to touch".
    let recorded = stop_recorded().is_some();
    owned || recorded
}

/// The pid of a sphere this process did not start, when one is alive. The overlay records its
/// own pid at `$VIKRAM_HOME/companion/pid` ([`vikram_companion_overlay::instance`]); this side
/// only reads it, so any interface can stop a sphere it did not start.
pub fn recorded() -> Option<u32> {
    let pid = vikram_companion_overlay::instance::read()?;
    (pid != std::process::id() && vikram_companion_overlay::instance::live(pid)).then_some(pid)
}

/// Whether any sphere is on screen, whoever started it.
pub fn on_screen() -> bool {
    state().is_on() || recorded().is_some()
}

/// Stop the sphere recorded on disk, whoever started it.
///
/// SIGTERM first so the overlay destroys its own Wayland surface, a bounded wait, then SIGKILL: an
/// overlay that ignores the polite signal must not outlive the switch that turned it off. The
/// record is removed either way, so a stale pid cannot make the next read claim a sphere.
pub fn stop_recorded() -> Option<u32> {
    use vikram_companion_overlay::instance;
    let pid = match recorded() {
        Some(pid) => pid,
        None => {
            let _ = instance::clear();
            return None;
        }
    };
    #[cfg(unix)]
    // SAFETY: a plain signal to a pid just checked to be our own overlay binary.
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline && instance::live(pid) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if instance::live(pid) {
        #[cfg(unix)]
        // SAFETY: as above; the polite request was ignored, so the surface is being taken down.
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    let _ = instance::clear();
    Some(pid)
}

/// Put the companion on screen in `mode`, and hand back the URL it follows.
///
/// Everything that can fail is checked before anything is left behind: the binary, the token, the
/// socket, the thread, the child. A failure returns the real reason and leaves nothing running,
/// so the caller can say `companion: off — …` and mean it.
pub fn activate(
    handle: &RuntimeHandle,
    tokio: tokio::runtime::Handle,
    mode: CompanionMode,
) -> Result<String, String> {
    if !mode.is_on() {
        deactivate();
        return Ok(String::new());
    }
    // The form and size are read from the file, not the handle's boot snapshot: the settings
    // rows write them there in this process, and a sphere started afterwards must draw what
    // the rows now say. `remember` reads the same way.
    let saved = Config::load().unwrap_or_else(|_| handle.config());
    let (form, small) = (saved.companion_form, saved.companion_small);
    // Already up in the mode and form asked for: hand back where it connects instead of closing
    // a window the operator is looking at and drawing it again.
    {
        let mut slot = slot();
        if let Some(run) = slot.as_mut() {
            let gone = matches!(run.child.try_wait(), Ok(Some(_)));
            if !gone && run.mode == mode && run.form == form && run.small == small {
                return Ok(run.url.clone());
            }
        }
    }
    // A different mode or form is a different surface: stop first, so two spheres never share
    // the corner.
    deactivate();

    let program = companion_binary()?;
    let token = vikram_link::new_secret()?;
    // Port 0: the kernel picks a free port, so two vikrams — or a `vikram link serve` already on
    // 7717 — never fight over one. The secret is the server's bootstrap for this run only; it is
    // never written to the token store.
    let server = vikram_link::Server::bind(vikram_link::ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tls_cert: None,
        tls_key: None,
        env_token: Some(token.clone()),
    })?;
    let url = connect_url(server.local_addr().port());
    let shutdown = server.shutdown();
    let thread = {
        let serving = shutdown.clone();
        let runtime = handle.clone();
        match std::thread::Builder::new()
            .name("vikram-companion-link".to_owned())
            .spawn(move || {
                // The loop reports its own accept errors and keeps serving; there is no screen on
                // this thread to put a notice on.
                let _ = server.serve_until(runtime, tokio, serving);
            }) {
            Ok(thread) => thread,
            Err(err) => {
                shutdown.stop();
                return Err(format!("cannot start the companion's link thread: {err}"));
            }
        }
    };

    let mut command = overlay_command(&program, mode, form, small, &url, &token);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            shutdown.stop();
            return Err(format!("cannot start {}: {err}", program.path.display()));
        }
    };
    // A binary that exists but cannot open a window — no Wayland socket, no seat — exits within
    // milliseconds. Waiting briefly is the difference between an honest "it is not running" and
    // a notice claiming a sphere that never appeared.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                shutdown.stop();
                return Err(format!(
                    "{} exited at once ({status}), so nothing was started",
                    program.path.display()
                ));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(_) => break,
        }
    }

    let mut slot = slot();
    *slot = Some(Running {
        child,
        shutdown,
        thread: Some(thread),
        url: url.clone(),
        mode,
        form,
        small,
    });
    Ok(url)
}

/// What [`restore`] did with the companion a previous session left on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restore {
    /// Nothing was due: the file says off, this is a `vikram companion --with-tui` run, or the
    /// sphere is already on screen.
    Nothing,
    /// A saved sphere is on screen because of this call.
    Started,
    /// The saved sphere could not be brought back, for the caller to say in its own words.
    Failed(String),
}

/// Bring back the companion a previous session left on.
///
/// The caller needs to know whether *this* call put a sphere on screen: a `--with-tui` run and
/// an already-present overlay both answer [`Restore::Nothing`], and neither may claim the voice
/// worker a freshly started sphere brings up.
pub fn restore(handle: &RuntimeHandle) -> Restore {
    // `vikram companion --with-tui` already put a sphere on screen from this process; resuming
    // the saved one as well would be two of them for one interface.
    if std::env::args().nth(1).as_deref() == Some("companion") {
        return Restore::Nothing;
    }
    let wanted = handle.config().companion;
    if !wanted.is_on() || state() == wanted {
        return Restore::Nothing;
    }
    let tokio = match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle,
        Err(err) => {
            return Restore::Failed(format!("the companion cannot be resumed here: {err}"));
        }
    };
    match activate(handle, tokio, wanted) {
        Ok(_) => Restore::Started,
        Err(err) => Restore::Failed(err),
    }
}

/// Stop the overlay this process started, if any: the interface calls this on the way out so a
/// sphere cannot outlive the window that opened it.
pub fn shutdown() {
    deactivate();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> Config {
        Config {
            model: "test-model".to_owned(),
            ..Config::default()
        }
    }

    fn live() -> Live {
        Live {
            ascii: false,
            show_bots: true,
            mode: PermissionMode::Ask,
        }
    }

    fn row<'a>(rows: &'a [SettingRow], id: &str) -> &'a SettingRow {
        rows.iter()
            .find(|row| row.id == id)
            .unwrap_or_else(|| panic!("the panel has a `{id}` row"))
    }

    #[test]
    fn every_row_shows_the_value_in_force_rather_than_a_default() {
        let mut config = base_config();
        config.thinking = true;
        config.context.auto_compact = false;
        config.context.memory_retrieval = true;
        config.companion_form = CompanionForm::Cursor;
        config.companion_small = true;
        let voice = VoiceConfig {
            enabled: true,
            stt_enabled: false,
            tts_enabled: true,
            ..VoiceConfig::default()
        };
        let live = Live {
            ascii: true,
            show_bots: false,
            mode: PermissionMode::Plan,
        };
        let rows = rows(&config, &voice, &live);
        assert_eq!(row(&rows, "glyphs").detail, "ascii", "glyphs shown");
        assert_eq!(row(&rows, "bots").detail, "hidden", "bots pane shown");
        assert_eq!(row(&rows, "voice").detail, "on", "voice");
        assert_eq!(row(&rows, "stt").detail, "off", "stt");
        assert_eq!(row(&rows, "tts").detail, "on", "tts");
        assert_eq!(row(&rows, "mode").detail, "plan", "approval mode");
        assert_eq!(row(&rows, "thinking").detail, "on", "thinking");
        assert_eq!(row(&rows, "auto-compact").detail, "off", "auto-compact");
        assert_eq!(
            row(&rows, "memory-retrieval").detail,
            "on",
            "memory retrieval"
        );
        assert_eq!(row(&rows, "companion").detail, "off", "companion");
        assert_eq!(
            row(&rows, "companion-form").detail,
            "cursor",
            "companion form"
        );
        assert_eq!(
            row(&rows, "companion-small").detail,
            "on",
            "companion small"
        );
        let sections: Vec<Section> = rows.iter().map(|row| row.section).collect();
        assert_eq!(
            sections,
            vec![
                Section::Interface,
                Section::Interface,
                Section::Voice,
                Section::Voice,
                Section::Voice,
                Section::Runtime,
                Section::Runtime,
                Section::Runtime,
                Section::Runtime,
                Section::Runtime,
                Section::Companion,
                Section::Companion,
                Section::Companion,
            ],
            "four groups, in the order the note names them: {sections:?}"
        );
    }

    #[test]
    fn a_voice_stage_says_so_when_voice_itself_is_off() {
        let voice = VoiceConfig {
            enabled: false,
            stt_enabled: true,
            ..VoiceConfig::default()
        };
        let rows = rows(&base_config(), &voice, &live());
        assert_eq!(
            row(&rows, "stt").detail,
            "on · voice off",
            "a stage that cannot run does not read as working: {:?}",
            row(&rows, "stt").detail
        );
    }

    #[test]
    fn an_unknown_row_warns_and_changes_nothing() {
        let config = base_config();
        let voice = VoiceConfig::default();
        let error = flip("nope", &config, &voice, &live()).unwrap_err();
        assert_eq!(
            error, "no setting `nope`",
            "the panel names the row it does not have: {error:?}"
        );
        assert_eq!(
            config,
            base_config(),
            "an unknown row changed the configuration"
        );
        assert!(!voice.enabled, "an unknown row changed the voice file");
    }

    #[test]
    fn flipping_a_boolean_row_writes_and_reloads_to_the_new_value() {
        let tmp = tempfile::tempdir().expect("a temporary home");
        let _guard = vikram_runtime::config::lock_security_env();
        // SAFETY: the guard serialises this test against every other test that moves VIKRAM_HOME.
        unsafe { std::env::set_var("VIKRAM_HOME", tmp.path()) };

        let mut config = base_config();
        config.thinking = false;
        let voice = VoiceConfig::default();
        let change = flip("thinking", &config, &voice, &live()).expect("thinking is a row");
        let Change::Config { key, value, .. } = change else {
            panic!("thinking is a config row, got {change:?}");
        };
        apply_setting(&mut config, key, &value).expect("`true` is a boolean");
        config.save().expect("the config is written");
        let reloaded = Config::load().expect("the config is read back");
        assert!(
            reloaded.thinking,
            "thinking survived the write: {reloaded:?}"
        );

        // And the row the operator sees next time is the value just written.
        let rows = rows(&reloaded, &voice, &live());
        assert_eq!(row(&rows, "thinking").detail, "on", "the row caught up");
    }

    #[test]
    fn every_config_row_the_panel_offers_is_a_key_the_command_accepts() {
        let config = base_config();
        let voice = VoiceConfig::default();
        for id in [
            "thinking",
            "auto-compact",
            "memory-retrieval",
            "presence",
            "companion-form",
            "companion-small",
        ] {
            let Ok(Change::Config { key, value, .. }) = flip(id, &config, &voice, &live()) else {
                panic!("`{id}` is a config row");
            };
            let mut target = config.clone();
            assert!(
                apply_setting(&mut target, key, &value).is_ok(),
                "`{key}` is a key `config set` accepts"
            );
        }
    }

    #[test]
    fn the_delegation_limits_are_keys_the_command_accepts() {
        let mut config = base_config();
        apply_setting(&mut config, "context.max_live_workers", "6").expect("a worker count");
        apply_setting(&mut config, "context.worker_budget_tokens", "120000")
            .expect("a token ceiling");
        assert_eq!(config.context.max_live_workers, 6);
        assert_eq!(config.context.worker_budget_tokens, 120_000);
    }

    #[test]
    fn optional_fields_set_and_clear_like_the_preset_table() {
        let mut config = base_config();
        config.context_window = Some(8192);
        config.workspace_root = Some(PathBuf::from("/tmp"));
        config.max_output_tokens = Some(4096);
        config.context.auto_compact_limit = Some(1_000);
        config.thinking_budget_tokens = Some(2_048);
        config.thinking_effort = Some(ThinkingEffort::High);

        apply_setting(&mut config, "thinking_effort", "low").expect("a named effort");
        assert_eq!(config.thinking_effort, Some(ThinkingEffort::Low));

        // Empty and `null` are the same sentinel `presets --set` honours: both write `None`.
        for key in [
            "context_window",
            "workspace_root",
            "max_output_tokens",
            "context.auto_compact_limit",
            "thinking_budget_tokens",
            "thinking_effort",
        ] {
            apply_setting(&mut config, key, "").expect("empty clears the field");
        }
        assert_eq!(config.context_window, None);
        assert_eq!(config.workspace_root, None);
        assert_eq!(config.max_output_tokens, None);
        assert_eq!(config.context.auto_compact_limit, None);
        assert_eq!(config.thinking_budget_tokens, None);
        assert_eq!(config.thinking_effort, None);

        config.context_window = Some(8192);
        apply_setting(&mut config, "context_window", "null").expect("null clears too");
        assert_eq!(config.context_window, None);

        // The preset-side keys `config set` used to refuse now land on the same fields.
        apply_setting(&mut config, "verification_nudge_limit", "5").expect("a nudge limit");
        apply_setting(&mut config, "security.ask_for_every_command", "true")
            .expect("a posture switch");
        apply_setting(&mut config, "security.allow_push", "true").expect("a posture switch");
        assert_eq!(config.verification_nudge_limit, 5);
        assert!(config.security.ask_for_every_command);
        assert!(config.security.allow_push);
    }

    #[test]
    fn a_voice_row_writes_the_voice_file_and_reads_back_on() {
        let tmp = tempfile::tempdir().expect("a temporary home");
        let _guard = vikram_runtime::config::lock_security_env();
        // SAFETY: the guard serialises this test against every other test that moves VIKRAM_HOME.
        unsafe { std::env::set_var("VIKRAM_HOME", tmp.path()) };

        // The panel writes the same key `vikram voice set` writes, into the same file.
        let path = write_voice_setting("enabled", "true").expect("`true` is a boolean");
        assert_eq!(
            path,
            tmp.path().join("voice.json"),
            "the notice names this file"
        );
        let reloaded = VoiceConfig::load().expect("the voice file is read back");
        assert!(reloaded.enabled, "voice survived the write: {reloaded:?}");

        // And the row the operator sees next time is the value just written.
        let rows = rows(&base_config(), &reloaded, &live());
        assert_eq!(row(&rows, "voice").detail, "on", "the row caught up");

        // A key the voice command does not know is refused, and the file keeps its value.
        assert!(
            write_voice_setting("nonsense", "true").is_err(),
            "an unknown voice key is refused"
        );
        let after = VoiceConfig::load().expect("the voice file still parses");
        assert!(after.enabled, "the refused key changed nothing: {after:?}");
    }

    #[test]
    fn a_mode_cycle_advances_one_step_and_wraps() {
        let available = vec![
            PermissionMode::Plan,
            PermissionMode::Ask,
            PermissionMode::AcceptEdits,
        ];
        assert_eq!(
            next_mode(PermissionMode::Plan, &available),
            PermissionMode::Ask,
            "one step, not two"
        );
        assert_eq!(
            next_mode(PermissionMode::Ask, &available),
            PermissionMode::AcceptEdits,
            "one step, not two"
        );
        assert_eq!(
            next_mode(PermissionMode::AcceptEdits, &available),
            PermissionMode::Plan,
            "the last posture wraps to the first"
        );
    }

    #[test]
    fn a_posture_a_layer_refused_is_not_a_step_in_its_own_cycle() {
        let available = vec![PermissionMode::Plan, PermissionMode::Ask];
        assert_eq!(
            next_mode(PermissionMode::Bypass, &available),
            PermissionMode::Plan,
            "the list, not the current value, decides what is reachable"
        );
        assert_eq!(
            next_mode(PermissionMode::Plan, &[]),
            PermissionMode::Plan,
            "an empty list leaves the posture alone instead of panicking"
        );
    }

    #[test]
    fn the_companion_cycle_is_off_docked_cursor_and_back() {
        assert_eq!(
            CompanionMode::Off.next(),
            CompanionMode::Docked,
            "off -> docked"
        );
        assert_eq!(
            CompanionMode::Docked.next(),
            CompanionMode::Cursor,
            "docked -> cursor"
        );
        assert_eq!(
            CompanionMode::Cursor.next(),
            CompanionMode::Off,
            "cursor -> off"
        );
        assert_eq!(
            CompanionMode::parse("Cursor"),
            Some(CompanionMode::Cursor),
            "the file accepts what the panel writes"
        );
        assert_eq!(CompanionMode::parse("beside"), None, "and nothing else");
    }

    #[test]
    fn the_companion_setting_survives_a_write_and_a_reload() {
        let tmp = tempfile::tempdir().expect("a temporary home");
        let _guard = vikram_runtime::config::lock_security_env();
        // SAFETY: the guard serialises this test against every other test that moves VIKRAM_HOME.
        unsafe { std::env::set_var("VIKRAM_HOME", tmp.path()) };

        let mut config = base_config();
        apply_setting(&mut config, "companion", "docked").expect("docked is a placement");
        config.save().expect("the config is written");
        let reloaded = Config::load().expect("the config is read back");
        assert_eq!(
            reloaded.companion,
            CompanionMode::Docked,
            "the placement is remembered"
        );

        let error = apply_setting(&mut config, "companion", "beside").unwrap_err();
        assert!(
            error.contains("off, docked, cursor"),
            "the refusal names the placements: {error:?}"
        );
        assert_eq!(
            config.companion,
            CompanionMode::Docked,
            "a refused value left the configuration alone"
        );
    }

    #[test]
    fn flipping_companion_form_and_small_cycles_and_persists() {
        let tmp = tempfile::tempdir().expect("a temporary home");
        let _guard = vikram_runtime::config::lock_security_env();
        // SAFETY: the guard serialises this test against every other test that moves VIKRAM_HOME.
        unsafe { std::env::set_var("VIKRAM_HOME", tmp.path()) };

        let mut config = base_config();
        assert_eq!(config.companion_form, CompanionForm::Sphere);
        assert!(!config.companion_small);
        let voice = VoiceConfig::default();

        // Form cycles sphere -> cursor -> sphere through the config machinery.
        let change = flip("companion-form", &config, &voice, &live()).expect("a form row");
        assert_eq!(
            change,
            Change::Config {
                label: "companion form",
                key: "companion_form",
                value: "cursor".to_owned(),
            }
        );
        let Change::Config { key, value, .. } = &change else {
            panic!("companion form is a config row, got {change:?}");
        };
        apply_setting(&mut config, key, value).expect("`cursor` is a form");
        assert_eq!(config.companion_form, CompanionForm::Cursor);

        let change = flip("companion-form", &config, &voice, &live()).expect("a form row");
        let Change::Config { key, value, .. } = &change else {
            panic!("companion form is a config row, got {change:?}");
        };
        apply_setting(&mut config, key, value).expect("`sphere` is a form");
        assert_eq!(config.companion_form, CompanionForm::Sphere);

        // Small toggles on -> off through the same machinery.
        let change = flip("companion-small", &config, &voice, &live()).expect("a small row");
        assert_eq!(
            change,
            Change::Config {
                label: "companion small",
                key: "companion_small",
                value: "true".to_owned(),
            }
        );
        let Change::Config { key, value, .. } = &change else {
            panic!("companion small is a config row, got {change:?}");
        };
        apply_setting(&mut config, key, value).expect("`true` is a boolean");
        assert!(config.companion_small);

        let change = flip("companion-small", &config, &voice, &live()).expect("a small row");
        let Change::Config { key, value, .. } = &change else {
            panic!("companion small is a config row, got {change:?}");
        };
        apply_setting(&mut config, key, value).expect("`false` is a boolean");
        assert!(!config.companion_small);

        // The persisted choices survive a write and a reload, and the rows catch up.
        apply_setting(&mut config, "companion_form", "cursor").expect("`cursor` is a form");
        apply_setting(&mut config, "companion_small", "true").expect("`true` is a boolean");
        config.save().expect("the config is written");
        let reloaded = Config::load().expect("the config is read back");
        assert_eq!(reloaded.companion_form, CompanionForm::Cursor);
        assert!(reloaded.companion_small);
        let rows = rows(&reloaded, &voice, &live());
        assert_eq!(
            row(&rows, "companion-form").detail,
            "cursor",
            "form row caught up"
        );
        assert_eq!(
            row(&rows, "companion-small").detail,
            "on",
            "small row caught up"
        );

        // Refusals name the choices and change nothing.
        let error = apply_setting(&mut config, "companion_form", "globe").unwrap_err();
        assert!(
            error.contains("sphere, cursor"),
            "the refusal names the forms: {error:?}"
        );
        assert_eq!(config.companion_form, CompanionForm::Cursor);
        assert!(apply_setting(&mut config, "companion_small", "yes").is_err());
        assert!(config.companion_small);
    }

    #[test]
    fn respawn_after_form_or_small_only_when_a_placement_is_running() {
        assert_eq!(
            respawn_after("companion_form", Some(CompanionMode::Docked)),
            Some(CompanionMode::Docked),
            "a form flip while docked respawns docked"
        );
        assert_eq!(
            respawn_after("companion_small", Some(CompanionMode::Cursor)),
            Some(CompanionMode::Cursor),
            "a small flip while a cursor is running respawns cursor"
        );
        assert_eq!(
            respawn_after("companion_form", None),
            None,
            "a form flip with nothing running persists only"
        );
        assert_eq!(
            respawn_after("companion_form", Some(CompanionMode::Off)),
            None,
            "a form flip while off persists only"
        );
        assert_eq!(
            respawn_after("thinking", Some(CompanionMode::Docked)),
            None,
            "an unrelated key never respawns the companion"
        );
        assert_eq!(
            respawn_after("companion", Some(CompanionMode::Docked)),
            None,
            "the placement key respawns through its own change, not twice"
        );
    }

    #[test]
    fn an_old_config_file_loads_without_the_companion_key() {
        let tmp = tempfile::tempdir().expect("a temporary home");
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"model":"old","max_steps":4}"#).expect("an old config");
        let text = std::fs::read_to_string(&path).expect("read back");
        let loaded: Config = serde_json::from_str(&text).expect("an old file still parses");
        assert_eq!(loaded.model, "old", "the file it was written from");
        assert_eq!(
            loaded.companion,
            CompanionMode::Off,
            "a missing key means the companion was never turned on"
        );
    }

    #[test]
    fn the_overlay_command_keeps_the_token_out_of_its_arguments() {
        let token = "vlink_0123456789abcdef";
        let url = connect_url(4711);
        let command = overlay_command(
            &CompanionProgram {
                path: PathBuf::from("/opt/vikram/vikram-companion-overlay"),
                subcommand: false,
            },
            CompanionMode::Cursor,
            CompanionForm::Sphere,
            false,
            &url,
            token,
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let printed = args.join(" ");
        assert!(
            !printed.contains(token),
            "the token is never an argument: {printed:?}"
        );
        assert!(
            !printed.contains("token="),
            "and never a query parameter: {printed:?}"
        );
        assert_eq!(
            args,
            vec![
                "--mode",
                "cursor",
                "--connect",
                "ws://127.0.0.1:4711/events",
                "--form",
                "sphere"
            ],
            "the argv is the one an operator would type"
        );
        assert_eq!(
            url, "ws://127.0.0.1:4711/events",
            "the URL carries the port and the route, nothing else"
        );
        let env: Vec<String> = command
            .get_envs()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    key.to_string_lossy(),
                    value.unwrap_or_default().to_string_lossy()
                )
            })
            .collect();
        assert_eq!(
            env,
            vec![format!("VIKRAM_LINK_TOKEN={token}")],
            "the secret rides in the child's environment, which is the only place it is written"
        );
    }

    #[test]
    fn a_single_binary_spawns_itself_with_the_overlay_subcommand() {
        let command = overlay_command(
            &CompanionProgram {
                path: PathBuf::from("/opt/vikram/vikram"),
                subcommand: true,
            },
            CompanionMode::Docked,
            CompanionForm::Sphere,
            false,
            "ws://127.0.0.1:4711/events",
            "secret",
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args.first().map(String::as_str),
            Some("companion-overlay"),
            "the same binary answers the hidden subcommand"
        );
        assert_eq!(args.get(1).map(String::as_str), Some("--mode"));
    }

    #[test]
    fn the_overlay_command_carries_the_form_and_small_choices() {
        let args_of = |command: &Command| {
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<String>>()
        };
        let url = "ws://127.0.0.1:4711/events";

        // The standalone binary with the cursor form at half scale.
        let command = overlay_command(
            &CompanionProgram {
                path: PathBuf::from("/opt/vikram/vikram-companion-overlay"),
                subcommand: false,
            },
            CompanionMode::Docked,
            CompanionForm::Cursor,
            true,
            url,
            "secret",
        );
        assert_eq!(
            args_of(&command),
            vec![
                "--mode",
                "docked",
                "--connect",
                url,
                "--form",
                "cursor",
                "--small"
            ],
            "the chosen form and the small flag ride the spawn"
        );

        // The single-binary spelling carries the same tail behind its subcommand.
        let command = overlay_command(
            &CompanionProgram {
                path: PathBuf::from("/opt/vikram/vikram"),
                subcommand: true,
            },
            CompanionMode::Docked,
            CompanionForm::Cursor,
            true,
            url,
            "secret",
        );
        assert_eq!(
            args_of(&command),
            vec![
                "companion-overlay",
                "--mode",
                "docked",
                "--connect",
                url,
                "--form",
                "cursor",
                "--small"
            ],
            "both spawn paths name the same form and size"
        );

        // Full size names the form and omits --small rather than passing a false flag.
        let command = overlay_command(
            &CompanionProgram {
                path: PathBuf::from("/opt/vikram/vikram-companion-overlay"),
                subcommand: false,
            },
            CompanionMode::Cursor,
            CompanionForm::Sphere,
            false,
            url,
            "secret",
        );
        let args = args_of(&command);
        assert_eq!(
            args,
            vec!["--mode", "cursor", "--connect", url, "--form", "sphere"]
        );
        assert!(!args.iter().any(|arg| arg == "--small"));
    }

    #[test]
    fn turning_the_companion_on_without_a_binary_refuses_and_leaves_it_off() {
        let tmp = tempfile::tempdir().expect("a temporary directory");
        let error = overlay_binary_in(tmp.path()).unwrap_err();
        assert!(
            error.contains("vikram-companion-overlay"),
            "the refusal names the binary it looked for: {error:?}"
        );
        assert!(
            error.contains(&tmp.path().display().to_string()),
            "and the directory it looked in: {error:?}"
        );
        assert_eq!(
            state(),
            CompanionMode::Off,
            "nothing was started, so nothing claims to be"
        );
        // The refusal the panel would meet on a build that has no overlay beside it.
        if companion_binary().is_err() {
            assert_eq!(
                state(),
                CompanionMode::Off,
                "the check runs before anything is bound or spawned"
            );
        }
    }

    #[test]
    fn turning_the_companion_off_when_it_is_off_is_a_no_op() {
        assert!(
            !deactivate(),
            "there was nothing to stop, and that is not a failure"
        );
        assert_eq!(state(), CompanionMode::Off, "still off");
        assert!(!deactivate(), "twice is the same as once");
    }

    #[test]
    fn a_saved_companion_never_claims_a_sphere_that_is_not_running() {
        let mut config = base_config();
        apply_setting(&mut config, "companion", "docked").expect("docked is a placement");
        let rows = rows(&config, &VoiceConfig::default(), &live());
        assert_eq!(
            row(&rows, "companion").detail,
            "off",
            "the row reports the process, not the file"
        );
    }

    #[test]
    fn fallback_endpoints_accepts_a_json_array_and_keeps_inheritance() {
        let mut config = base_config();
        apply_setting(
            &mut config,
            "fallback_endpoints",
            r#"[{"model":"gpt-4o-mini"},{"provider":"anthropic","model":"claude-haiku","api_key_env":"ANTHROPIC_KEY","context_window":200000}]"#,
        )
        .expect("a JSON array of endpoints is a valid value");
        assert_eq!(config.fallback_endpoints.len(), 2);
        let first = &config.fallback_endpoints[0];
        assert_eq!(first.model, "gpt-4o-mini");
        assert!(
            first.provider.is_empty() && first.base_url.is_empty() && first.api_key_env.is_empty(),
            "empty fields stay empty so the provider layer inherits the primary: {first:?}"
        );
        let second = &config.fallback_endpoints[1];
        assert_eq!(second.provider, "anthropic");
        assert_eq!(second.api_key_env, "ANTHROPIC_KEY");
        assert_eq!(second.context_window, Some(200_000));
    }

    #[test]
    fn fallback_endpoints_rejects_malformed_and_model_less_entries() {
        let mut config = base_config();
        for bad in [
            "not json",
            r#"{"model":"x"}"#,
            r#"[{"provider":"openai"}]"#,
            r#"[{"model":"  "}]"#,
            r#"[{"model":"x","provider":"gemini"}]"#,
            r#"[{"model":"x","context_window":"big"}]"#,
        ] {
            let error = apply_setting(&mut config, "fallback_endpoints", bad).unwrap_err();
            assert!(
                error.contains("fallback_endpoints"),
                "the refusal names the key: {error:?}"
            );
        }
        assert!(
            config.fallback_endpoints.is_empty(),
            "a refused value left the configuration alone"
        );
    }

    #[test]
    fn fallback_endpoints_empty_array_clears_the_list() {
        let mut config = base_config();
        apply_setting(
            &mut config,
            "fallback_endpoints",
            r#"[{"model":"gpt-4o-mini"}]"#,
        )
        .unwrap();
        apply_setting(&mut config, "fallback_endpoints", "[]").unwrap();
        assert!(config.fallback_endpoints.is_empty());
    }

    #[test]
    fn providers_key_sets_the_list_and_active_edits_stay_in_step() {
        let mut config = base_config();
        apply_setting(
            &mut config,
            "providers",
            r#"[{"name":"OpenCode Go","provider":"openai","base_url":"https://opencode.ai/inference/go/openai/v1","api_key_env":"OPENCODE_API_KEY","model":"glm-5.3-flash"},{"name":"NVIDIA NIM","base_url":"https://integrate.api.nvidia.com/v1","api_key_env":"NVIDIA_API_KEY"}]"#,
        )
        .expect("a JSON array of providers is a valid value");
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.providers[1].provider, "openai", "the kind defaults");
        assert_eq!(config.providers[1].name, "NVIDIA NIM");

        for bad in [
            "not json",
            r#"{"base_url":"https://x.example.com/v1"}"#,
            r#"[{"name":"No URL"}]"#,
            r#"[{"base_url":"https://x.example.com/v1","provider":"gemini"}]"#,
        ] {
            let error = apply_setting(&mut config, "providers", bad).unwrap_err();
            assert!(
                error.contains("providers"),
                "the refusal names the key: {error:?}"
            );
        }
        assert_eq!(config.providers.len(), 2, "refusals changed nothing");

        // `config set model` moves the listed copy of the active provider with it. The
        // base config runs on the OpenAI default endpoint, which is not listed yet, so the
        // first sync materializes the list with the active entry included.
        apply_setting(&mut config, "model", "gpt-4o").unwrap();
        let active = config
            .configured_providers()
            .into_iter()
            .find(|entry| config.is_active_provider(entry))
            .expect("the active provider is listed");
        assert_eq!(active.model, "gpt-4o");
        assert!(
            config
                .configured_providers()
                .iter()
                .filter(|entry| config.is_active_provider(entry))
                .count()
                == 1,
            "the active endpoint is listed exactly once"
        );
    }

    #[test]
    fn provider_and_preset_shaped_keys_round_trip() {
        let mut config = base_config();
        apply_setting(&mut config, "provider", "anthropic").unwrap();
        assert_eq!(config.provider, "anthropic");
        apply_setting(&mut config, "provider", "openai").unwrap();
        assert_eq!(config.provider, "openai");
        // An empty value normalizes to the default kind rather than storing "".
        apply_setting(&mut config, "provider", "  ").unwrap();
        assert_eq!(config.provider, "openai");
        for bad in ["gemini", "openai-compat", "claude"] {
            assert!(
                apply_setting(&mut config, "provider", bad).is_err(),
                "`{bad}` is not a kind the provider layer can build"
            );
        }

        apply_setting(&mut config, "fallback_model", "gpt-4o-mini").unwrap();
        assert_eq!(config.fallback_model, "gpt-4o-mini");
        apply_setting(&mut config, "memory_provider", "builtin").unwrap();
        assert_eq!(config.memory_provider, "builtin");
        apply_setting(&mut config, "stream_silence_secs", "90").unwrap();
        assert_eq!(config.stream_silence_secs, 90);
        apply_setting(&mut config, "memory_nudge_interval", "5").unwrap();
        assert_eq!(config.memory_nudge_interval, 5);
        apply_setting(&mut config, "context.project_budget_tokens", "4000").unwrap();
        assert_eq!(config.context.project_budget_tokens, 4000);
        apply_setting(&mut config, "search.backend", "brave").unwrap();
        assert_eq!(
            config.search.backend,
            vikram_runtime::config::SearchBackend::Brave
        );
        apply_setting(&mut config, "search.api_key_env", "VIKRAM_SEARCH_KEY").unwrap();
        assert_eq!(config.search.api_key_env, "VIKRAM_SEARCH_KEY");
        apply_setting(
            &mut config,
            "search.brave_endpoint",
            "https://example.test/search",
        )
        .unwrap();
        assert_eq!(config.search.brave_endpoint, "https://example.test/search");
        assert!(
            apply_setting(&mut config, "search.backend", "google").is_err(),
            "an unknown backend is refused like the presets path refuses it"
        );
    }

    #[test]
    fn keyless_local_endpoint_counts_as_configured() {
        let mut config = base_config();
        config.model = "qwen3:32b".to_owned();
        // Named-but-unset variable: not configured.
        config.api_key_env = "VIKRAM_DEFINITELY_UNSET_KEY".to_owned();
        assert!(!config.is_model_configured());
        // Empty name on the openai kind: a local server needs no key.
        config.api_key_env = String::new();
        assert!(config.is_model_configured());
        // The anthropic kind still needs a real key even when the name is empty.
        config.provider = "anthropic".to_owned();
        assert!(!config.is_model_configured());
    }
}
