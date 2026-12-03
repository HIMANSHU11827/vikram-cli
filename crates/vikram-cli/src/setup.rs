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

    let base_url = ask("Provider base URL", &defaults.base_url)?;
    let model = ask("Model", &defaults.model)?;
    let api_key_env = ask("API key environment variable", &defaults.api_key_env)?;
    let answers = Answers {
        base_url,
        model,
        api_key_env,
    };
    let saved = answers.apply(config);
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
        let mut config = Config::default();
        config.max_steps = 7;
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
        let mut config = Config::default();
        config.base_url = "https://api.example/v1".into();
        config.model = "m".into();
        config.api_key_env = "K".into();
        let answers = Answers::from_config(&config);
        let expected_key = config.api_key_env.clone();
        assert_eq!(answers.apply(config.clone()).base_url, config.base_url);
        assert_eq!(answers.apply(config.clone()).model, config.model);
        assert_eq!(answers.apply(config).api_key_env, expected_key);
    }
}
