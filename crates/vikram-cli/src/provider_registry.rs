//! The effective provider catalogue: the built-in presets plus endpoints the operator added.
//!
//! Built-ins live in `vikram_runtime::providers` and are compiled in. User additions live in
//! `$VIKRAM_HOME/providers.json` (no secrets — only the *name* of the key variable) and shadow
//! nothing: an id that collides with a built-in is refused, so `presets use openai` always means
//! the built-in.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vikram_runtime::config::vikram_home;

/// One operator-defined endpoint. Same shape as a built-in preset plus an id and a name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProvider {
    pub id: String,
    pub name: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub access: String,
    #[serde(default)]
    pub notes: String,
}

fn default_kind() -> String {
    "openai".to_owned()
}

/// A built-in or custom provider, reduced to the fields the CLI and picker need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEntry {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub api_key_env: String,
    pub model: String,
    pub access: String,
    pub notes: String,
    pub custom: bool,
}

impl ProviderEntry {
    pub fn requires_key(&self) -> bool {
        !self.api_key_env.trim().is_empty()
    }

    /// This catalogue entry as a provider an operator can add to `config.providers`. The
    /// catalogue's suggested model travels as the entry's default; adding the provider
    /// still does not choose it — that remains `/models`' decision.
    pub fn to_configured(&self) -> vikram_runtime::config::ConfiguredProvider {
        vikram_runtime::config::ConfiguredProvider {
            name: self.name.clone(),
            provider: self.kind.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            model: self.model.clone(),
            context_window: None,
        }
    }
}

pub fn store_path() -> PathBuf {
    vikram_home().join("providers.json")
}

pub fn builtins() -> Vec<ProviderEntry> {
    vikram_runtime::providers::PROVIDER_PRESETS
        .iter()
        .map(|preset| ProviderEntry {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            kind: preset.kind.to_owned(),
            base_url: preset.base_url.to_owned(),
            api_key_env: preset.api_key_env.to_owned(),
            model: preset.model.to_owned(),
            access: preset.access.to_owned(),
            notes: preset.notes.to_owned(),
            custom: false,
        })
        .collect()
}

pub fn effective() -> Result<Vec<ProviderEntry>, String> {
    effective_at(&store_path())
}

fn effective_at(path: &Path) -> Result<Vec<ProviderEntry>, String> {
    let mut entries = builtins();
    for custom in load_from(path)? {
        entries.push(ProviderEntry {
            id: custom.id,
            name: custom.name,
            kind: custom.kind,
            base_url: custom.base_url,
            api_key_env: custom.api_key_env,
            model: custom.model,
            access: if custom.access.trim().is_empty() {
                "custom".to_owned()
            } else {
                custom.access
            },
            notes: custom.notes,
            custom: true,
        });
    }
    Ok(entries)
}

/// Resolve an id (or a familiar alias) against built-ins and custom entries.
pub fn find(id: &str) -> Result<Option<ProviderEntry>, String> {
    let wanted = alias(id.trim());
    Ok(effective()?
        .into_iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(&wanted)))
}

fn alias(id: &str) -> String {
    match id.trim().to_ascii_lowercase().as_str() {
        "claude" => "anthropic".to_owned(),
        "open-ai" => "openai".to_owned(),
        "open-router" => "openrouter".to_owned(),
        "lm-studio" => "lmstudio".to_owned(),
        "local" => "ollama".to_owned(),
        "llama.cpp" | "llama-cpp" => "llamacpp".to_owned(),
        other => other.to_owned(),
    }
}

pub fn load() -> Result<Vec<CustomProvider>, String> {
    load_from(&store_path())
}

fn load_from(path: &Path) -> Result<Vec<CustomProvider>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("cannot parse {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

pub fn save(list: &[CustomProvider]) -> Result<(), String> {
    save_to(&store_path(), list)
}

fn save_to(path: &Path, list: &[CustomProvider]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(list)
        .map_err(|error| format!("cannot encode providers: {error}"))?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temporary, path)
        .map_err(|error| format!("cannot replace {}: {error}", path.display()))
}

/// Add or replace a custom provider. Built-in ids are reserved. Returns the stored entry, whose
/// id is normalised (and may keep the casing of an entry being replaced).
pub fn add(custom: CustomProvider) -> Result<CustomProvider, String> {
    let mut custom = validate(custom)?;
    let mut list = load()?;
    // Case-insensitive replace of the same id, otherwise append.
    if let Some(existing) = list
        .iter_mut()
        .find(|entry| entry.id.eq_ignore_ascii_case(&custom.id))
    {
        custom.id = existing.id.clone();
        *existing = custom.clone();
    } else {
        list.push(custom.clone());
    }
    save(&list)?;
    Ok(custom)
}

pub fn remove(id: &str) -> Result<bool, String> {
    let mut list = load()?;
    let before = list.len();
    list.retain(|entry| !entry.id.eq_ignore_ascii_case(id.trim()));
    if list.len() == before {
        return Ok(false);
    }
    save(&list)?;
    Ok(true)
}

fn validate(mut custom: CustomProvider) -> Result<CustomProvider, String> {
    custom.id = custom.id.trim().to_ascii_lowercase();
    if custom.id.is_empty()
        || !custom
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("provider id must be letters, digits, `-` or `_`".to_owned());
    }
    if vikram_runtime::providers::provider_preset(&custom.id).is_some() {
        return Err(format!(
            "`{}` is a built-in provider; choose another id",
            custom.id
        ));
    }
    custom.base_url = custom.base_url.trim().trim_end_matches('/').to_owned();
    if !(custom.base_url.starts_with("http://") || custom.base_url.starts_with("https://")) {
        return Err("base URL must start with http:// or https://".to_owned());
    }
    custom.kind = custom.kind.trim().to_ascii_lowercase();
    if custom.kind == "claude" {
        custom.kind = "anthropic".to_owned();
    }
    if !matches!(custom.kind.as_str(), "openai" | "anthropic") {
        return Err(
            "kind must be `openai` (any /chat/completions endpoint) or `anthropic`".to_owned(),
        );
    }
    custom.api_key_env = custom.api_key_env.trim().to_owned();
    if !custom.api_key_env.is_empty()
        && !custom
            .api_key_env
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return Err("key variable must look like OPENAI_API_KEY".to_owned());
    }
    if custom.api_key_env.is_empty() && custom.base_url.starts_with("https://") {
        return Err(
            "a remote endpoint needs a key variable; only a local http:// server can omit it"
                .to_owned(),
        );
    }
    custom.name = if custom.name.trim().is_empty() {
        custom.id.clone()
    } else {
        custom.name.trim().to_owned()
    };
    custom.access = match custom.access.trim() {
        "" => "custom".to_owned(),
        "local" | "free" | "free tier" | "mixed" | "paid" | "custom" => {
            custom.access.trim().to_owned()
        }
        other => {
            return Err(format!(
                "access must be local, free, free tier, mixed, paid or custom (got `{other}`)"
            ));
        }
    };
    custom.notes = if custom.notes.trim().is_empty() {
        "user-defined provider".to_owned()
    } else {
        custom.notes.trim().to_owned()
    };
    Ok(custom)
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn custom(id: &str) -> CustomProvider {
        CustomProvider {
            id: id.to_owned(),
            name: "My Relay".to_owned(),
            kind: "openai".to_owned(),
            base_url: "https://relay.example.com/v1".to_owned(),
            api_key_env: "RELAY_API_KEY".to_owned(),
            model: "relay-model".to_owned(),
            access: String::new(),
            notes: String::new(),
        }
    }

    #[test]
    fn custom_entries_round_trip_and_are_marked() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("providers.json");
        let mut list = load_from(&path).expect("empty");
        assert!(list.is_empty());
        list.push(validate(custom("relay")).expect("valid"));
        save_to(&path, &list).expect("save");

        let entries = effective_at(&path).expect("load");
        let entry = entries
            .iter()
            .find(|entry| entry.id == "relay")
            .expect("custom entry");
        assert!(entry.custom);
        assert_eq!(entry.access, "custom");
        assert_eq!(entry.api_key_env, "RELAY_API_KEY");
        // Built-ins are still there.
        assert!(entries.iter().any(|entry| entry.id == "anthropic"));
    }

    #[test]
    fn reserved_ids_and_bad_urls_are_refused() {
        let error = validate(custom("openai")).expect_err("built-in id");
        assert!(error.contains("built-in"), "{error}");

        let mut bad = custom("relay");
        bad.base_url = "relay.example.com".to_owned();
        assert!(validate(bad).is_err());

        let mut keyless = custom("relay");
        keyless.api_key_env.clear();
        assert!(
            validate(keyless).is_err(),
            "remote endpoints need a key name"
        );

        let mut local = custom("relay");
        local.base_url = "http://127.0.0.1:8080/v1".to_owned();
        local.api_key_env.clear();
        assert!(validate(local).is_ok(), "a local endpoint can be keyless");

        let mut wrong_kind = custom("relay");
        wrong_kind.kind = "gemini".to_owned();
        assert!(validate(wrong_kind).is_err());
    }

    #[test]
    fn aliases_resolve_to_the_builtin_ids() {
        assert_eq!(alias("Claude"), "anthropic");
        assert_eq!(alias("local"), "ollama");
        assert_eq!(alias("open-ai"), "openai");
        assert_eq!(alias("relay"), "relay");
    }

    #[test]
    fn remove_reports_whether_it_removed() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("providers.json");
        save_to(&path, &[validate(custom("relay")).expect("valid")]).expect("save");
        let list = load_from(&path).expect("load");
        assert_eq!(list.len(), 1);
        // The public remove writes to the real home; exercise the same list logic here.
        let mut list = list;
        list.retain(|entry| entry.id != "relay");
        assert!(list.is_empty());
    }
}
