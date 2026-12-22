//! Default-on plugin configuration for Cactus Compute.
//!
//! Controls whether the Cactus engine is enabled, when models are downloaded
//! and loaded ([`CactusMode`]), which models are enabled, and which text model
//! is used by default.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ModelKind;

/// How Cactus manages engine readiness and model downloads/loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CactusMode {
    /// Engine auto-ready; models download and load on first use.
    #[default]
    OnDemand,
    /// Engine and all enabled models pre-downloaded and ready.
    All,
    /// Nothing auto-downloads or auto-loads.
    Off,
}

impl CactusMode {
    /// Parse a mode string (`"on_demand"`, `"all"`, `"off"`), ignoring case and surrounding whitespace.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on_demand" | "on-demand" => Some(Self::OnDemand),
            "all" => Some(Self::All),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Canonical snake_case representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OnDemand => "on_demand",
            Self::All => "all",
            Self::Off => "off",
        }
    }
}

/// Persistent configuration for the Cactus plugin (`cactus.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CactusPluginConfig {
    /// Whether the Cactus plugin is enabled (default `true`).
    pub enabled: bool,
    /// Download and loading policy (default [`CactusMode::OnDemand`]).
    pub mode: CactusMode,
    /// Per-model enablement keyed by model slug.
    pub models: BTreeMap<String, bool>,
    /// Default text model slug (default `"needle3"`).
    pub default_text_model: String,
    /// Thread count passed to the engine (`0` = engine default / auto).
    pub threads: usize,
}

impl Default for CactusPluginConfig {
    fn default() -> Self {
        let mut models = BTreeMap::new();
        for kind in ModelKind::ALL {
            models.insert(kind.slug().to_string(), true);
        }
        Self {
            enabled: true,
            mode: CactusMode::OnDemand,
            models,
            default_text_model: ModelKind::Needle3.slug().to_string(),
            threads: 0,
        }
    }
}

impl CactusPluginConfig {
    /// Path to `cactus.json` under the given home/config directory.
    pub fn config_path(home: Option<&Path>) -> Option<PathBuf> {
        home.map(|dir| dir.join("cactus.json"))
    }

    /// Load configuration from `home/cactus.json`, returning [`Default`] if missing or invalid.
    pub fn load_from_home(home: Option<&Path>) -> Self {
        Self::load_from_home_checked(home).unwrap_or_default()
    }

    /// Load configuration from `home/cactus.json`, returning [`Default`] if missing, or an error
    /// if the file exists but cannot be read or parsed.
    pub fn load_from_home_checked(home: Option<&Path>) -> std::io::Result<Self> {
        let Some(path) = Self::config_path(home) else {
            return Ok(Self::default());
        };
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        serde_json::from_str(&raw).map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))
    }

    /// Persist configuration as pretty JSON to `home/cactus.json`, creating parent directories.
    pub fn save_to_home(&self, home: Option<&Path>) -> std::io::Result<PathBuf> {
        let path = Self::config_path(home).ok_or_else(|| {
            std::io::Error::new(ErrorKind::NotFound, "no home directory configured")
        })?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))?;
        fs::write(&path, json)?;
        Ok(path)
    }

    /// Whether the plugin is both enabled and not in [`CactusMode::Off`].
    pub fn is_active(&self) -> bool {
        self.enabled && self.mode != CactusMode::Off
    }

    /// Whether a specific model slug is enabled (requires `self.enabled` to be `true`).
    pub fn is_model_enabled(&self, slug: &str) -> bool {
        self.enabled
            && self
                .models
                .get(&slug.to_ascii_lowercase())
                .copied()
                .unwrap_or(false)
    }

    /// Enable or disable a specific model by slug.
    pub fn set_model_enabled(&mut self, slug: &str, on: bool) {
        self.models.insert(slug.to_ascii_lowercase(), on);
    }

    /// Enable or disable all known models.
    pub fn set_all_models(&mut self, on: bool) {
        for kind in ModelKind::ALL {
            self.models.insert(kind.slug().to_string(), on);
        }
        for value in self.models.values_mut() {
            *value = on;
        }
    }

    /// Sorted list of enabled model slugs (empty if the plugin itself is disabled).
    pub fn enabled_model_slugs(&self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        self.models
            .iter()
            .filter(|&(_, &on)| on)
            .map(|(slug, _)| slug.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_plugin_enabled_on_demand_and_all_models_on() {
        let cfg = CactusPluginConfig::default();

        assert!(cfg.enabled);
        assert_eq!(cfg.mode, CactusMode::OnDemand);
        assert!(cfg.is_active());
        assert_eq!(cfg.default_text_model, "needle3");
        assert_eq!(cfg.threads, 0);
        assert!(cfg.is_model_enabled("whistle"));
        assert!(cfg.is_model_enabled("mirage"));
        assert!(cfg.is_model_enabled("needle3"));
        assert_eq!(
            cfg.enabled_model_slugs(),
            vec!["mirage", "needle3", "whistle"]
        );
    }

    #[test]
    fn save_and_load_roundtrip_in_tempdir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = CactusPluginConfig {
            mode: CactusMode::All,
            threads: 4,
            default_text_model: "needle3".to_string(),
            ..Default::default()
        };
        cfg.set_model_enabled("mirage", false);

        let saved_path = cfg.save_to_home(Some(dir.path())).expect("save");
        assert_eq!(saved_path, dir.path().join("cactus.json"));

        let loaded = CactusPluginConfig::load_from_home(Some(dir.path()));
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn load_from_missing_home_or_file_returns_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            CactusPluginConfig::load_from_home(Some(dir.path())),
            CactusPluginConfig::default()
        );
        assert_eq!(
            CactusPluginConfig::load_from_home(None),
            CactusPluginConfig::default()
        );
    }

    #[test]
    fn load_checked_errors_on_corrupt_json_and_fallback_returns_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("cactus.json"), "{ not valid json").expect("write");

        let checked = CactusPluginConfig::load_from_home_checked(Some(dir.path()));
        assert!(checked.is_err());

        let fallback = CactusPluginConfig::load_from_home(Some(dir.path()));
        assert_eq!(fallback, CactusPluginConfig::default());
    }

    #[test]
    fn is_model_enabled_respects_plugin_enabled_flag() {
        let mut cfg = CactusPluginConfig::default();
        assert!(cfg.is_model_enabled("WHISTLE"));

        cfg.enabled = false;
        assert!(!cfg.is_active());
        assert!(!cfg.is_model_enabled("whistle"));
        assert!(!cfg.is_model_enabled("mirage"));
        assert!(!cfg.is_model_enabled("needle3"));
        assert!(cfg.enabled_model_slugs().is_empty());
    }

    #[test]
    fn is_active_is_false_when_mode_is_off() {
        let cfg = CactusPluginConfig {
            mode: CactusMode::Off,
            ..Default::default()
        };
        assert!(!cfg.is_active());
    }

    #[test]
    fn set_all_models_toggles_every_model() {
        let mut cfg = CactusPluginConfig::default();
        cfg.set_all_models(false);
        assert!(!cfg.is_model_enabled("whistle"));
        assert!(!cfg.is_model_enabled("mirage"));
        assert!(!cfg.is_model_enabled("needle3"));
        assert!(cfg.enabled_model_slugs().is_empty());

        cfg.set_all_models(true);
        assert!(cfg.is_model_enabled("whistle"));
        assert!(cfg.is_model_enabled("mirage"));
        assert!(cfg.is_model_enabled("needle3"));
    }

    #[test]
    fn cactus_mode_parse_and_as_str() {
        assert_eq!(CactusMode::parse("on_demand"), Some(CactusMode::OnDemand));
        assert_eq!(CactusMode::parse("ON-DEMAND"), Some(CactusMode::OnDemand));
        assert_eq!(CactusMode::parse(" all "), Some(CactusMode::All));
        assert_eq!(CactusMode::parse("Off"), Some(CactusMode::Off));
        assert_eq!(CactusMode::parse("unknown"), None);

        assert_eq!(CactusMode::OnDemand.as_str(), "on_demand");
        assert_eq!(CactusMode::All.as_str(), "all");
        assert_eq!(CactusMode::Off.as_str(), "off");
    }
}
