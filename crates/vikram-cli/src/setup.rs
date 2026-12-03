//! First-run setup: the one command a new install should run after `vikram doctor`.
//!
//! It writes exactly three things: endpoint, model and the name of the environment
//! variable that holds the key. Secrets are never read from the terminal into the
//! config; the operator is pointed at `$VIKRAM_HOME/.env` (0600) instead.

use std::io::{IsTerminal, Write};

use vikram_runtime::config::{Config, vikram_home};

/// What the operator chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answers {
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
}

impl Answers {
    pub fn from_config(config: &Config) -> Self {
        Self {
            base_url: config.base_url.clone(),
            model: config.model.clone(),
            api_key_env: config.api_key_env.clone(),
        }
    }

    /// Apply the answers to a config without touching anything else.
    pub fn apply(&self, mut config: Config) -> Config {
        config.base_url = self.base_url.trim().to_owned();
        config.model = self.model.trim().to_owned();
        config.api_key_env = self.api_key_env.trim().to_owned();
        config
    }
}

pub fn run(
    non_interactive: bool,
    base_url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
) -> Result<(), String> {
    let config = Config::load().map_err(|error| error.to_string())?;
    let defaults = Answers::from_config(&config);
    let has_flags = base_url.is_some() || model.is_some() || api_key_env.is_some();

    if non_interactive || !std::io::stdin().is_terminal() || has_flags {
        if has_flags {
            let answers = Answers {
                base_url: base_url.unwrap_or(defaults.base_url),
                model: model.unwrap_or(defaults.model),
                api_key_env: api_key_env.unwrap_or(defaults.api_key_env),
            };
            answers
                .apply(config)
                .save()
                .map_err(|error| error.to_string())?;
            println!(
                "saved: base_url={} model={} api_key_env={}",
                answers.base_url, answers.model, answers.api_key_env
            );
            println!(
                "next: export {}=<key>  (or add it to {})",
                answers.api_key_env,
                vikram_home().join(".env").display()
            );
            return Ok(());
        }
        let home = vikram_home();
        println!("Non-interactive setup. Choose a provider with flags or environment:");
        println!();
        println!("  vikram setup --base-url https://api.openai.com/v1 \\");
        println!("      --model gpt-4o-mini --api-key-env OPENAI_API_KEY");
        println!();
        println!("Or configure by hand:");
        println!("  vikram config set base_url {}", defaults.base_url);
        println!("  vikram config set model <model>");
        println!("  vikram config set api_key_env <VAR>");
        println!();
        println!(
            "Secrets belong in {} (mode 0600), never in config.json.",
            home.join(".env").display()
        );
        return Ok(());
    }

    println!("Vikram setup");
    println!("============");
    println!(
        "Config file: {}",
        vikram_runtime::config::config_path().display()
    );
    println!("Secrets file: {}", vikram_home().join(".env").display());
    println!("Press Enter to keep the value in brackets. Ctrl+C leaves everything unchanged.");
    println!();

    let entries = crate::provider_registry::effective()?;
    println!("Providers:");
    for entry in &entries {
        println!(
            "  {:<12} {:<9} {}{}",
            entry.id,
            entry.access,
            entry.name,
            if entry.custom { " (custom)" } else { "" }
        );
    }
    println!("  custom       —         type your own base URL");
    println!();
    let current_id = entries
        .iter()
        .find(|entry| {
            entry.base_url.trim_end_matches('/') == defaults.base_url.trim_end_matches('/')
        })
        .map(|entry| entry.id.as_str())
        .unwrap_or("openai");
    let preset_name = ask("Provider id (or custom)", current_id)?;
    let entry = if preset_name.eq_ignore_ascii_case("custom") {
        None
    } else {
        Some(
            crate::provider_registry::find(&preset_name)?.ok_or_else(|| {
                format!("unknown provider `{preset_name}`; `vikram presets providers` lists them")
            })?,
        )
    };
    let kind = entry
        .as_ref()
        .map(|entry| entry.kind.as_str())
        .unwrap_or("openai");
    let default_url = entry
        .as_ref()
        .map(|entry| entry.base_url.as_str())
        .filter(|url| !url.is_empty())
        .unwrap_or(defaults.base_url.as_str());
    let default_model = entry
        .as_ref()
        .map(|entry| entry.model.as_str())
        .filter(|model| !model.is_empty())
        .unwrap_or(defaults.model.as_str());
    let default_key = entry
        .as_ref()
        .map(|entry| entry.api_key_env.as_str())
        .unwrap_or(defaults.api_key_env.as_str());
    let base_url = ask("Provider base URL", default_url)?;
    let model = ask("Model", default_model)?;
    let api_key_env = ask("API key environment variable", default_key)?;
    let answers = Answers {
        base_url,
        model,
        api_key_env,
    };
    let mut saved = answers.apply(config);
    saved.provider = kind.to_string();
    saved.save().map_err(|error| error.to_string())?;

    let env_path = vikram_home().join(".env");
    let key_set = std::env::var(&answers.api_key_env)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if key_set {
        println!();
        println!(
            "{} is set in this shell; no secret was written.",
            answers.api_key_env
        );
    } else {
        println!();
        println!("{} is not set in this shell.", answers.api_key_env);
        println!(
            "Add this line to {} (the file is chmod 0600):",
            env_path.display()
        );
        println!();
        println!("    {}=your-key-here", answers.api_key_env);
        ensure_env_file(&env_path)?;
    }

    println!();
    println!(
        "Saved: base_url={} model={}",
        answers.base_url, answers.model
    );
    println!("Next: vikram doctor     then: vikram chat \"reply with OK\"");
    Ok(())
}

fn ask(label: &str, default: &str) -> Result<String, String> {
    let fallback = if default.trim().is_empty() {
        "(none)".to_owned()
    } else {
        default.to_owned()
    };
    print!("{label} [{fallback}]: ");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    let answer = line.trim();
    if answer.is_empty() {
        Ok(default.to_owned())
    } else {
        Ok(answer.to_owned())
    }
}

/// Create the secrets file with 0600 when it does not exist. Never truncates.
fn ensure_env_file(path: &std::path::Path) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(
        path,
        "# VIKRAM secrets — one KEY=VALUE per line, never commit this file.\n",
    )
    .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_change_only_the_three_provider_fields() {
        let config = Config {
            max_steps: 7,
            ..Config::default()
        };
        let answers = Answers {
            base_url: " https://example.test/v1 ".into(),
            model: " test-model ".into(),
            api_key_env: " TEST_KEY ".into(),
        };
        let applied = answers.apply(config);
        assert_eq!(applied.base_url, "https://example.test/v1");
        assert_eq!(applied.model, "test-model");
        assert_eq!(applied.api_key_env, "TEST_KEY");
        assert_eq!(applied.max_steps, 7, "unrelated settings are preserved");
    }

    #[test]
    fn defaults_round_trip_from_a_config() {
        let config = Config {
            base_url: "https://api.example/v1".into(),
            model: "m".into(),
            api_key_env: "K".into(),
            ..Config::default()
        };
        let answers = Answers::from_config(&config);
        let expected_key = config.api_key_env.clone();
        assert_eq!(answers.apply(config.clone()).base_url, config.base_url);
        assert_eq!(answers.apply(config.clone()).model, config.model);
        assert_eq!(answers.apply(config).api_key_env, expected_key);
    }
}

/// Apply a provider by id (a built-in or one from `$VIKRAM_HOME/providers.json`).
/// Empty overrides keep the provider's value; `custom` needs a base URL.
pub fn configure_provider(
    id: &str,
    base_url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
) -> Result<(), String> {
    let entry = if id.eq_ignore_ascii_case("custom") {
        None
    } else {
        Some(crate::provider_registry::find(id)?.ok_or_else(|| {
            format!("unknown provider `{id}`; `vikram presets providers` lists them")
        })?)
    };
    let base_url = base_url
        .filter(|value| !value.trim().is_empty())
        .or_else(|| entry.as_ref().map(|entry| entry.base_url.clone()))
        .unwrap_or_default();
    if base_url.trim().is_empty() {
        return Err("custom provider needs --url http(s)://host/v1".to_owned());
    }
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Err(format!("base URL must be http(s)://… (got `{base_url}`)"));
    }
    let kind = entry
        .as_ref()
        .map(|entry| entry.kind.clone())
        .unwrap_or_else(|| "openai".to_owned());
    let model = model
        .filter(|value| !value.trim().is_empty())
        .or_else(|| entry.as_ref().map(|entry| entry.model.clone()))
        .unwrap_or_default();
    let api_key_env = api_key_env
        .filter(|value| !value.trim().is_empty())
        .or_else(|| entry.as_ref().map(|entry| entry.api_key_env.clone()))
        .unwrap_or_default();

    let mut config = Config::load().map_err(|error| error.to_string())?;
    config.provider = kind.clone();
    config.base_url = base_url.clone();
    config.model = model;
    config.api_key_env = api_key_env.clone();
    config.save().map_err(|error| error.to_string())?;
    println!(
        "saved: provider={kind} base_url={base_url} model={} key_env={}",
        config.model, config.api_key_env
    );
    if config.api_key_env.trim().is_empty() {
        println!("local endpoint: no API key required; start the server before chatting");
    } else {
        println!(
            "next: export {}=<key>  (or add it to {})",
            config.api_key_env,
            vikram_home().join(".env").display()
        );
    }
    Ok(())
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod provider_tests {
    #[test]
    fn every_builtin_id_resolves_and_answers() {
        for preset in vikram_runtime::providers::PROVIDER_PRESETS {
            assert!(
                crate::provider_registry::builtins()
                    .iter()
                    .any(|entry| entry.id == preset.id),
                "{} is missing from the registry",
                preset.id
            );
            assert!(preset.kind == "openai" || preset.kind == "anthropic");
        }
    }
}
